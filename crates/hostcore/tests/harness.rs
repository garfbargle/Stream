//! Runs the real control plane and relay in-process, plus a real `Host` and
//! `Client`, so the vertical-slice test exercises production code end to end.

#![allow(dead_code)]

use std::sync::Arc;
use std::time::Duration;
use stream_clientcore::{Client, ClientCommand, ClientConfig, ClientEvent, SessionIo};
use stream_crypto::Identity;
use stream_hostcore::{Host, HostCommand, HostConfig, HostEvent};
use stream_pairing::PairedDevice;
use tokio::sync::mpsc;

pub struct Harness {
    pub host: Arc<Host>,
    pub client: Arc<Client>,
    host_cmd: mpsc::Sender<HostCommand>,
    client_cmd: mpsc::Sender<ClientCommand>,
    host_events: tokio::sync::Mutex<mpsc::Receiver<HostEvent>>,
    client_events: tokio::sync::Mutex<mpsc::Receiver<ClientEvent>>,
    pub host_device_id: String,
}

/// Knobs for a harness run.
#[derive(Clone, Debug)]
pub struct Options {
    /// Let both peers try a direct (hole-punched) link. `false` forces every
    /// session through the relay.
    pub allow_direct: bool,
    /// Point the peers at a control plane that is already running instead of
    /// starting one in-process. Used to check a real deployment answers the
    /// same protocol the in-process service does.
    pub api_base: Option<String>,
    /// What both peers bind their UDP socket to. Loopback by default (see the
    /// note where it is used); reflexive discovery needs a real interface,
    /// because a socket bound to 127.0.0.1 cannot reach a STUN server at all.
    pub bind: std::net::SocketAddr,
    /// STUN servers for reflexive discovery. Empty by default: the in-process
    /// tests punch over loopback, where a probe could only ever time out and
    /// slow every test down by the STUN budget.
    pub stun_servers: Vec<String>,
}

impl Default for Options {
    fn default() -> Self {
        Self { allow_direct: true, api_base: None, bind: "127.0.0.1:0".parse().unwrap(), stun_servers: Vec::new() }
    }
}

impl Harness {
    pub async fn start() -> Self {
        Self::start_with(Options::default()).await
    }

    pub async fn start_with(opts: Options) -> Self {
        let dir = std::env::temp_dir().join(format!("stream-slice-{}", rand::random::<u64>()));
        std::fs::create_dir_all(&dir).unwrap();

        // --- control plane
        let api_base = match &opts.api_base {
            Some(base) => base.clone(),
            None => {
                let service = Identity::generate();
                let relay_addr = start_relay(service.public()).await;
                let state = stream_api::state::AppState::new(
                    dir.join("api"),
                    service,
                    "https://install.test".into(),
                    relay_addr.to_string(),
                    "stream-relay".into(),
                    Some(relay_cert_b64()),
                )
                .unwrap();
                let app = stream_api::router(state);
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let api_addr = listener.local_addr().unwrap();
                tokio::spawn(async move {
                    axum::serve(listener, app.into_make_service_with_connect_info::<std::net::SocketAddr>()).await.unwrap();
                });
                format!("http://{api_addr}")
            }
        };

        // --- host
        let (host_ev_tx, host_ev_rx) = mpsc::channel(64);
        // `with_seed`, not `new`: tests must never touch the OS keychain.
        let host = Host::with_seed(
            HostConfig {
                api_base: api_base.clone(),
                device_name: "Test Studio".into(),
                data_dir: dir.join("host"),
                require_pairing_approval: false,
                // Loopback by default, not the LAN address: on macOS a
                // content-filter network extension can hold new UDP flows
                // through the machine's own interface address for seconds (see
                // docs/platform-notes.md), which is environment, not Stream.
                bind: opts.bind,
                allow_direct: opts.allow_direct,
                stun_servers: opts.stun_servers.clone(),
            },
            rand::random(),
            host_ev_tx,
        )
        .unwrap();
        let (host_cmd, host_cmd_rx) = mpsc::channel(16);
        tokio::spawn(host.clone().run(host_cmd_rx));

        // --- client
        let (client_ev_tx, client_ev_rx) = mpsc::channel(64);
        let client = Client::with_seed(
            ClientConfig {
                api_base,
                device_name: "Test Fold".into(),
                data_dir: dir.join("client"),
                bind: opts.bind,
                allow_direct: opts.allow_direct,
                stun_servers: opts.stun_servers.clone(),
            },
            rand::random(),
            client_ev_tx,
        )
        .unwrap();
        let (client_cmd, client_cmd_rx) = mpsc::channel(16);
        tokio::spawn(client.clone().run(client_cmd_rx));

        let h = Self {
            host_device_id: host.device_id().to_hex(),
            host,
            client,
            host_cmd,
            client_cmd,
            host_events: tokio::sync::Mutex::new(host_ev_rx),
            client_events: tokio::sync::Mutex::new(client_ev_rx),
        };
        // Wait until the host is registered and its presence socket is up, so
        // signaling can find it.
        h.wait_host(Duration::from_secs(10), |e| matches!(e, HostEvent::PresenceUp)).await.expect("host presence");
        h
    }

    pub async fn host_start_pairing(&self) -> String {
        self.host_cmd.send(HostCommand::StartPairing).await.unwrap();
        match self.wait_host(Duration::from_secs(10), |e| matches!(e, HostEvent::PairingCode { .. })).await {
            Some(HostEvent::PairingCode { code, .. }) => code,
            other => panic!("expected a pairing code, got {other:?}"),
        }
    }

    pub async fn client_pair(&self, code: &str) {
        self.client_cmd.send(ClientCommand::Pair { code: code.to_string() }).await.unwrap();
        match self
            .wait_client(Duration::from_secs(20), |e| matches!(e, ClientEvent::Paired { .. } | ClientEvent::PairingFailed(_)))
            .await
        {
            Some(ClientEvent::Paired { .. }) => {}
            Some(ClientEvent::PairingFailed(r)) => panic!("pairing failed: {r}"),
            other => panic!("expected pairing result, got {other:?}"),
        }
        // The host records its side asynchronously.
        wait_for(Duration::from_secs(5), || (!self.host.store.list().is_empty()).then_some(()))
            .await
            .expect("host recorded the pairing");
        self.wait_server_pairing().await;
    }

    /// Open an enrollment from the client, as the phone's "Add computer" does.
    /// Returns `(setup code, the install command the user would be shown)`.
    pub async fn client_start_enrollment(&self) -> (String, String) {
        self.client_cmd.send(ClientCommand::StartEnrollment).await.unwrap();
        match self.wait_client(Duration::from_secs(10), |e| matches!(e, ClientEvent::EnrollmentOpened { .. } | ClientEvent::EnrollmentFailed(_))).await {
            Some(ClientEvent::EnrollmentOpened { code, install, .. }) => (code, install.unix),
            Some(ClientEvent::EnrollmentFailed(r)) => panic!("enrollment failed to open: {r}"),
            other => panic!("expected an enrollment, got {other:?}"),
        }
    }

    /// Stand in for the installed `stream-hostd` claiming the code it was
    /// handed, and wait for both sides to record the pairing.
    pub async fn host_claim_enrollment(&self, code: &str) {
        self.host_cmd.send(HostCommand::ClaimEnrollment { code: code.to_string() }).await.unwrap();
        match self
            .wait_client(Duration::from_secs(20), |e| matches!(e, ClientEvent::Paired { .. } | ClientEvent::EnrollmentFailed(_)))
            .await
        {
            Some(ClientEvent::Paired { .. }) => {}
            Some(ClientEvent::EnrollmentFailed(r)) => panic!("enrollment failed: {r}"),
            other => panic!("expected an enrollment result, got {other:?}"),
        }
        // Consume the host's own result too. Asserting it is the point, but it
        // also leaves the host queue empty, so a later claim in the same test
        // cannot read this pairing's event and think it succeeded.
        match self.wait_host(Duration::from_secs(5), |e| matches!(e, HostEvent::Paired(_) | HostEvent::EnrollmentFailed { .. })).await {
            Some(HostEvent::Paired(_)) => {}
            other => panic!("host did not record the pairing: {other:?}"),
        }
        self.wait_server_pairing().await;
    }

    /// Claim a code expecting it to be refused; returns the reason.
    pub async fn host_claim_enrollment_expecting_failure(&self, code: &str) -> String {
        self.host_cmd.send(HostCommand::ClaimEnrollment { code: code.to_string() }).await.unwrap();
        match self.wait_host(Duration::from_secs(20), |e| matches!(e, HostEvent::EnrollmentFailed { .. } | HostEvent::Paired(_))).await {
            Some(HostEvent::EnrollmentFailed { message, .. }) => message,
            other => panic!("expected the claim to be refused, got {other:?}"),
        }
    }

    /// Wait until the *service* has recorded the pairing, not merely both
    /// peers. The two are not the same moment: each peer records its side as
    /// soon as the PAKE settles, while the service's row lands when the second
    /// `Done` reaches the mailbox. `/v1/sessions` answers 403 until it has, so
    /// connecting straight after a local `Paired` is a race — one this harness
    /// used to lose whenever the machine was busy.
    pub async fn wait_server_pairing(&self) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        loop {
            if let Ok(reply) = self.client.api.computers(None).await {
                if reply.computers.iter().any(|c| c.device_id == self.host_device_id) {
                    return;
                }
            }
            assert!(tokio::time::Instant::now() < deadline, "the service never recorded the pairing");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Stop both peers and let their sockets close.
    ///
    /// In-process tests can skip this — the service dies with the test binary.
    /// Against a *shared* deployment it matters: nothing else ends a harness,
    /// so a finished test would otherwise leave a host holding a presence
    /// WebSocket and a client long-polling `/v1/computers` for the rest of the
    /// run, competing with every test that follows for the same Durable Object.
    pub async fn shutdown(&self) {
        let _ = self.client_cmd.send(ClientCommand::Shutdown).await;
        let _ = self.host_cmd.send(HostCommand::Shutdown).await;
        // Long enough for both run loops to drop their sockets, short enough
        // not to be felt.
        tokio::time::sleep(Duration::from_millis(250)).await;
    }

    pub fn host_paired_devices(&self) -> Vec<PairedDevice> {
        self.host.store.list()
    }
    pub fn client_known_hosts(&self) -> Vec<PairedDevice> {
        self.client.store.list()
    }

    /// Connect and take ownership of the session the core publishes.
    pub async fn client_connect(&self) -> SessionIo {
        self.client_cmd
            .send(ClientCommand::Connect { device_id: self.host_device_id.clone(), max_width: 1280, max_height: 800 })
            .await
            .unwrap();
        let ev = self
            .wait_client(Duration::from_secs(25), |e| matches!(e, ClientEvent::SessionReady { .. } | ClientEvent::SessionEnded { .. }))
            .await
            .expect("session ready");
        match ev {
            ClientEvent::SessionReady { io, .. } => io,
            ClientEvent::SessionEnded { reason, .. } => panic!("connect failed: {reason}"),
            other => panic!("unexpected event: {other:?}"),
        }
    }

    /// Wait for a host event matching `pred`, returning it by value.
    async fn wait_host(&self, timeout: Duration, pred: impl Fn(&HostEvent) -> bool) -> Option<HostEvent> {
        let deadline = tokio::time::Instant::now() + timeout;
        let mut rx = self.host_events.lock().await;
        loop {
            let ev = tokio::time::timeout_at(deadline, rx.recv()).await.ok()??;
            if pred(&ev) {
                return Some(ev);
            }
        }
    }

    /// Wait for a client event matching `pred`, returning it by value.
    async fn wait_client(&self, timeout: Duration, pred: impl Fn(&ClientEvent) -> bool) -> Option<ClientEvent> {
        let deadline = tokio::time::Instant::now() + timeout;
        let mut rx = self.client_events.lock().await;
        loop {
            let ev = tokio::time::timeout_at(deadline, rx.recv()).await.ok()??;
            if pred(&ev) {
                return Some(ev);
            }
        }
    }
}

/// Poll a condition until it yields a value or the deadline passes.
pub async fn wait_for<T>(timeout: Duration, mut f: impl FnMut() -> Option<T>) -> Option<T> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if let Some(v) = f() {
            return Some(v);
        }
        if tokio::time::Instant::now() >= deadline {
            return None;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

// ------------------------------------------------------------ relay

static RELAY_CERT: std::sync::OnceLock<(Vec<u8>, Vec<u8>)> = std::sync::OnceLock::new();

fn relay_cert() -> &'static (Vec<u8>, Vec<u8>) {
    RELAY_CERT.get_or_init(|| {
        let g = rcgen::generate_simple_self_signed(vec!["stream-relay".to_string()]).unwrap();
        (g.cert.der().to_vec(), g.key_pair.serialize_der())
    })
}

fn relay_cert_b64() -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(&relay_cert().0)
}

async fn start_relay(service_public: stream_crypto::PublicIdentity) -> std::net::SocketAddr {
    let (cert, key) = relay_cert();
    let cert = rustls_pki_types::CertificateDer::from(cert.clone());
    let key = rustls_pki_types::PrivateKeyDer::try_from(key.clone()).unwrap();
    let cfg = stream_transport::endpoint::relay_server_config(cert, key).unwrap();
    let ep = quinn::Endpoint::server(cfg, "127.0.0.1:0".parse().unwrap()).unwrap();
    let addr = ep.local_addr().unwrap();
    let registry = Arc::new(stream_relay::session::Registry::new(8, 0));
    tokio::spawn(async move {
        while let Some(inc) = ep.accept().await {
            let registry = registry.clone();
            tokio::spawn(async move {
                if let Ok(conn) = inc.await {
                    let _ = stream_relay::session::handle_connection(conn, registry, service_public).await;
                }
            });
        }
    });
    addr
}
