//! The `Host` orchestrator: owns identity, paired-device store, the presence
//! connection, pairing flows, and active sessions.

use crate::pairing::{run_host_enrollment, run_host_pairing};
use crate::session::{HostSession, SessionHandle};
use crate::{HostError, Result};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use stream_crypto::Identity;
use stream_pairing::{JsonPairedStore, PairedDevice, PairedStore, PeerRole};
use stream_protocol::control::Capabilities;
use stream_protocol::DeviceId;
use stream_svc::{ApiClient, DeviceKind, PresenceMsg, RegisterRequest};
use tokio::sync::mpsc;

#[derive(Clone)]
pub struct HostConfig {
    pub api_base: String,
    pub device_name: String,
    pub data_dir: PathBuf,
    /// Show a local approval prompt before completing a pairing.
    pub require_pairing_approval: bool,
    /// Address the peer-link UDP socket binds to. `0.0.0.0:0` (the default)
    /// uses every interface and advertises them all as direct candidates; a
    /// specific address restricts both the socket and the candidates to it.
    pub bind: std::net::SocketAddr,
    /// Attempt direct (hole-punched) links. `false` = relay only: no local
    /// addresses are advertised and no punching happens — for networks where
    /// revealing interface addresses is unwanted or punching is known futile.
    pub allow_direct: bool,
    /// STUN servers asked, on the peer socket itself, for the address this
    /// host's NAT presents it at. Without one, only local interface addresses
    /// are advertised and nothing off the LAN can punch to us. Empty disables
    /// the probe — for an air-gapped or LAN-only deployment, or to keep the
    /// host's public address off a third party's logs.
    pub stun_servers: Vec<String>,
}

impl HostConfig {
    /// The default peer-link bind: every interface, ephemeral port.
    pub fn default_bind() -> std::net::SocketAddr {
        "0.0.0.0:0".parse().unwrap()
    }
    /// The default STUN servers. Two operators, so that agreeing answers say
    /// something about the NAT rather than about one server.
    pub fn default_stun_servers() -> Vec<String> {
        stream_transport::stun::DEFAULT_STUN_SERVERS.iter().map(|s| s.to_string()).collect()
    }
    pub fn platform() -> &'static str {
        if cfg!(target_os = "macos") {
            "macos"
        } else if cfg!(target_os = "windows") {
            "windows"
        } else {
            "linux"
        }
    }
}

/// Commands from the shell (UI / tray / CLI).
#[derive(Debug)]
pub enum HostCommand {
    /// Generate & display a pairing code.
    StartPairing,
    /// Claim the enrollment code this host was installed with, pairing it to
    /// the client that issued it. No local approval prompt: running the
    /// install command was the decision.
    ClaimEnrollment { code: String },
    CancelPairing,
    /// Approve/decline the pending pairing prompt.
    ResolvePairing { approve: bool },
    /// Revoke a paired client.
    Revoke(DeviceId),
    /// Disconnect an active session.
    Disconnect(DeviceId),
    Shutdown,
}

/// A pairing waiting for local approval.
#[derive(Debug, Clone)]
pub struct PairingPrompt {
    pub name: String,
    pub platform: String,
    pub device_id: DeviceId,
}

/// Events to the shell.
#[derive(Debug, Clone)]
pub enum HostEvent {
    Registered { device_id: DeviceId },
    PresenceUp,
    PresenceDown,
    /// Show this code to the user.
    PairingCode { code: String, expires_in_secs: u64 },
    PairingPrompt(PairingPrompt),
    Paired(PairedDevice),
    PairingFailed(String),
    /// An enrollment code was accepted and the identity exchange has started.
    /// The name is what the claiming client reported and is not yet verified.
    Enrolling { name: String, platform: String },
    /// The enrollment did not complete. `retryable` distinguishes "the network
    /// was not there yet" from "this code is spent" — the daemon keeps a code
    /// worth retrying and discards one that can never work again.
    EnrollmentFailed { message: String, retryable: bool },
    PairedListChanged(Vec<PairedDevice>),
    SessionStarted { client: DeviceId, name: String },
    SessionEnded { client: DeviceId, reason: String },
    PermissionMissing { what: &'static str },
    Error(String),
}

pub struct Host {
    pub identity: Identity,
    pub api: ApiClient,
    pub store: Arc<dyn PairedStore>,
    pub config: HostConfig,
    events: mpsc::Sender<HostEvent>,
    sessions: Arc<Mutex<HashMap<DeviceId, SessionHandle>>>,
    pairing_cancel: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    approval_tx: Mutex<Option<tokio::sync::oneshot::Sender<bool>>>,
}

impl Host {
    /// Load identity from the OS keystore (or create), open the paired store.
    pub fn new(config: HostConfig, events: mpsc::Sender<HostEvent>) -> Result<Arc<Self>> {
        let ks = stream_crypto::keystore::default_keystore("stream-host");
        let identity = stream_crypto::keystore::Keystore::load_or_create(ks.as_ref())?;
        Ok(Self::with_identity(config, identity, events)?)
    }

    /// Build a host from an identity seed instead of the OS keystore. Used by
    /// headless deployments that manage their own key material, and by tests —
    /// which must never prompt for Keychain access.
    pub fn with_seed(config: HostConfig, seed: [u8; 32], events: mpsc::Sender<HostEvent>) -> Result<Arc<Self>> {
        Self::with_identity(config, Identity::from_seed(seed), events)
    }

    fn with_identity(config: HostConfig, identity: Identity, events: mpsc::Sender<HostEvent>) -> Result<Arc<Self>> {
        let store: Arc<dyn PairedStore> =
            Arc::new(JsonPairedStore::open(config.data_dir.join("paired.json")).map_err(HostError::Pairing)?);
        let api = ApiClient::new(config.api_base.clone(), identity.clone());
        Ok(Arc::new(Self {
            identity,
            api,
            store,
            config,
            events,
            sessions: Arc::new(Mutex::new(HashMap::new())),
            pairing_cancel: Mutex::new(None),
            approval_tx: Mutex::new(None),
        }))
    }

    pub fn device_id(&self) -> DeviceId {
        self.identity.device_id()
    }

    pub fn capabilities() -> Capabilities {
        use stream_protocol::codec::{AudioCodec, DesktopMode, VideoCodec};
        Capabilities {
            video_codecs: vec![VideoCodec::H264],
            audio_codecs: vec![AudioCodec::Opus],
            desktop_modes: vec![DesktopMode::Display, DesktopMode::Window, DesktopMode::Application],
            window_streaming: true,
            app_launch: true,
            audio: false, // flipped on when the platform audio capture lands
            clipboard: true,
            file_transfer: true,
            diagnostics: true,
            client_cursor: true,
            dynamic_resolution: false,
            ..Default::default()
        }
    }

    async fn emit(&self, ev: HostEvent) {
        let _ = self.events.send(ev).await;
    }

    /// Main loop: register, hold presence, answer offers, execute commands.
    /// Runs until `Shutdown`.
    pub async fn run(self: Arc<Self>, mut commands: mpsc::Receiver<HostCommand>) {
        // Register (retry with backoff).
        let mut backoff = Duration::from_secs(1);
        loop {
            match self
                .api
                .register(&RegisterRequest {
                    name: self.config.device_name.clone(),
                    platform: HostConfig::platform().into(),
                    kind: DeviceKind::Host,
                    version: env!("CARGO_PKG_VERSION").into(),
                })
                .await
            {
                Ok(_) => {
                    self.emit(HostEvent::Registered { device_id: self.device_id() }).await;
                    break;
                }
                Err(e) => {
                    self.emit(HostEvent::Error(format!("register: {e}"))).await;
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(Duration::from_secs(60));
                }
            }
        }
        self.emit(HostEvent::PairedListChanged(self.store.list())).await;

        // Presence + command loop; presence reconnects forever.
        loop {
            let sock = match stream_svc::presence::presence_connect(&self.api).await {
                Ok(s) => s,
                Err(e) => {
                    self.emit(HostEvent::Error(format!("presence: {e}"))).await;
                    self.emit(HostEvent::PresenceDown).await;
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_secs(5)) => continue,
                        cmd = commands.recv() => {
                            if self.handle_command(cmd, None).await { return; }
                            continue;
                        }
                    }
                }
            };
            self.emit(HostEvent::PresenceUp).await;
            let stream_svc::presence::PresenceSocket { tx, mut rx, closed } = sock;
            let _ = tx
                .send(PresenceMsg::Hello {
                    name: self.config.device_name.clone(),
                    platform: HostConfig::platform().into(),
                    caps: serde_json::to_value(Self::capabilities()).unwrap_or_default(),
                    candidates: Default::default(),
                })
                .await;
            let mut ping = tokio::time::interval(Duration::from_secs(20));
            ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            tokio::pin!(closed);
            loop {
                tokio::select! {
                    _ = ping.tick() => {
                        if tx.send(PresenceMsg::Ping).await.is_err() { break; }
                    }
                    _ = &mut closed => break,
                    msg = rx.recv() => match msg {
                        Some(PresenceMsg::Offer { session_id, client, candidates, relay, grant }) => {
                            // Spawned, never awaited here: session setup waits on
                            // the client, and the client is waiting on the answer
                            // that this very loop has to flush to the socket.
                            // Awaiting would deadlock the two against each other.
                            let this = Arc::clone(&self);
                            let tx = tx.clone();
                            tokio::spawn(async move {
                                this.handle_offer(tx, session_id, client, candidates, relay, grant).await;
                            });
                        }
                        Some(_) => {}
                        None => break,
                    },
                    cmd = commands.recv() => {
                        if self.handle_command(cmd, Some(&tx)).await { return; }
                    }
                }
            }
            self.emit(HostEvent::PresenceDown).await;
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }

    /// Returns true on shutdown.
    async fn handle_command(self: &Arc<Self>, cmd: Option<HostCommand>, presence: Option<&mpsc::Sender<PresenceMsg>>) -> bool {
        match cmd {
            None | Some(HostCommand::Shutdown) => {
                for (_, s) in self.sessions.lock().drain() {
                    s.close("host shutting down");
                }
                true
            }
            Some(HostCommand::StartPairing) => {
                // cancel any previous pairing flow
                if let Some(c) = self.pairing_cancel.lock().take() {
                    let _ = c.send(());
                }
                let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();
                *self.pairing_cancel.lock() = Some(cancel_tx);
                match self.api.pair_start().await {
                    Ok(reply) => {
                        self.emit(HostEvent::PairingCode { code: reply.code.clone(), expires_in_secs: reply.expires_in_secs }).await;
                        let this = Arc::clone(self);
                        tokio::spawn(async move {
                            run_host_pairing(this, reply, cancel_rx).await;
                        });
                    }
                    Err(e) => self.emit(HostEvent::PairingFailed(e.to_string())).await,
                }
                false
            }
            Some(HostCommand::ClaimEnrollment { code }) => {
                // Shares the pairing-cancel slot: a host runs one pairing
                // transaction at a time whichever flow opened it.
                if let Some(c) = self.pairing_cancel.lock().take() {
                    let _ = c.send(());
                }
                let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();
                *self.pairing_cancel.lock() = Some(cancel_tx);
                let this = Arc::clone(self);
                tokio::spawn(async move {
                    run_host_enrollment(this, code, cancel_rx).await;
                });
                false
            }
            Some(HostCommand::CancelPairing) => {
                if let Some(c) = self.pairing_cancel.lock().take() {
                    let _ = c.send(());
                }
                false
            }
            Some(HostCommand::ResolvePairing { approve }) => {
                if let Some(tx) = self.approval_tx.lock().take() {
                    let _ = tx.send(approve);
                }
                false
            }
            Some(HostCommand::Revoke(id)) => {
                if let Err(e) = self.store.remove(&id) {
                    self.emit(HostEvent::Error(format!("revoke: {e}"))).await;
                }
                // Kill any live session for that device.
                if let Some(s) = self.sessions.lock().remove(&id) {
                    s.close("device revoked");
                }
                if let Some(tx) = presence {
                    let _ = tx.send(PresenceMsg::Revoke { device_id: id.to_hex() }).await;
                }
                self.emit(HostEvent::PairedListChanged(self.store.list())).await;
                false
            }
            Some(HostCommand::Disconnect(id)) => {
                if let Some(s) = self.sessions.lock().remove(&id) {
                    s.close("disconnected by host");
                }
                false
            }
        }
    }

    async fn handle_offer(
        self: Arc<Self>,
        presence_tx: mpsc::Sender<PresenceMsg>,
        session_id: String,
        client: stream_svc::PeerSummary,
        client_candidates: stream_transport::Candidates,
        relay: Option<stream_svc::RelayInfo>,
        grant_b64: Option<String>,
    ) {
        // Authorization gate: only paired, non-revoked devices may connect.
        let Some(client_id) = DeviceId::from_hex(&client.device_id) else {
            return;
        };
        let Some(paired) = self.store.get(&client_id).filter(|d| !d.revoked) else {
            let _ = presence_tx.send(PresenceMsg::Answer { session_id, accept: false, candidates: None }).await;
            return;
        };
        if self.sessions.lock().contains_key(&client_id) {
            // Replace: the old session is stale (client reconnecting).
            if let Some(s) = self.sessions.lock().remove(&client_id) {
                s.close("superseded by new session");
            }
        }
        match HostSession::start(self.clone(), presence_tx, session_id, paired.clone(), client_candidates, relay, grant_b64).await {
            Ok(handle) => {
                let _ = self.store.touch(&client_id, unix_now());
                self.emit(HostEvent::SessionStarted { client: client_id, name: paired.name.clone() }).await;
                self.sessions.lock().insert(client_id, handle);
            }
            Err(e) => {
                tracing::warn!("session setup failed: {e}");
                self.emit(HostEvent::Error(format!("session: {e}"))).await;
            }
        }
    }

    /// Record a completed pairing.
    pub async fn record_pairing(&self, peer: stream_crypto::pake::PeerIdentity) {
        let d = PairedDevice {
            id: peer.public.device_id(),
            public: peer.public,
            name: peer.name,
            platform: peer.platform,
            role: PeerRole::Client,
            paired_at: unix_now(),
            last_seen: 0,
            revoked: false,
        };
        if let Err(e) = self.store.upsert(d.clone()) {
            self.emit(HostEvent::Error(format!("store: {e}"))).await;
            return;
        }
        self.emit(HostEvent::Paired(d)).await;
        self.emit(HostEvent::PairedListChanged(self.store.list())).await;
    }

    /// Ask the user to approve a pairing; resolves via `ResolvePairing`.
    pub async fn request_approval(&self, prompt: PairingPrompt) -> tokio::sync::oneshot::Receiver<bool> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        *self.approval_tx.lock() = Some(tx);
        self.emit(HostEvent::PairingPrompt(prompt)).await;
        rx
    }

    pub async fn emit_event(&self, ev: HostEvent) {
        self.emit(ev).await;
    }

    pub fn session_ended(&self, client: DeviceId) {
        self.sessions.lock().remove(&client);
    }
}

pub(crate) fn unix_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs()
}
