//! The `Client` orchestrator: identity, pairing, computers list, sessions.

use crate::pairing::{run_client_enrollment, run_client_pairing};
use crate::session::{ClientSession, SessionIo};
use crate::{ClientError, Result};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use stream_crypto::Identity;
use stream_pairing::{JsonPairedStore, PairedDevice, PairedStore};
use stream_protocol::DeviceId;
use stream_svc::{ApiClient, DeviceKind, RegisterRequest};
use tokio::sync::mpsc;

#[derive(Clone)]
pub struct ClientConfig {
    pub api_base: String,
    pub device_name: String,
    pub data_dir: PathBuf,
    /// Address the peer-link UDP socket binds to. `0.0.0.0:0` (the default)
    /// uses every interface and advertises them all as direct candidates; a
    /// specific address restricts both the socket and the candidates to it.
    pub bind: std::net::SocketAddr,
    /// Attempt direct (hole-punched) links. `false` = relay only: no local
    /// addresses are advertised and no punching happens.
    pub allow_direct: bool,
    /// STUN servers asked, on the peer socket itself, for the address this
    /// client's NAT presents it at — the address a host on another network
    /// punches toward. Empty disables the probe.
    pub stun_servers: Vec<String>,
}

impl ClientConfig {
    /// The default peer-link bind: every interface, ephemeral port.
    pub fn default_bind() -> std::net::SocketAddr {
        "0.0.0.0:0".parse().unwrap()
    }
    /// The default STUN servers. Two operators, so that agreeing answers say
    /// something about the NAT rather than about one server.
    pub fn default_stun_servers() -> Vec<String> {
        stream_transport::stun::DEFAULT_STUN_SERVERS.iter().map(|s| s.to_string()).collect()
    }
}

/// A computer as shown in the UI: pairing info merged with presence.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ComputerView {
    pub device_id: String,
    pub name: String,
    pub platform: String,
    pub online: bool,
    pub last_seen: u64,
    pub paired: bool,
}

#[derive(Debug)]
pub enum ClientCommand {
    /// Pair with the six-digit code the host shows.
    Pair { code: String },
    /// Set up a computer that has no host on it yet: ask the service for an
    /// enrollment, surface the install command, and wait for the computer to
    /// run it. Replaces any enrollment already in flight.
    StartEnrollment,
    /// Abandon the enrollment in flight, voiding the command on screen.
    CancelEnrollment,
    /// Connect to a paired computer; the shell receives a `SessionReady` event
    /// carrying the `SessionIo` it drives.
    Connect { device_id: String, max_width: u16, max_height: u16 },
    /// Forget a host (local removal; the host revokes independently).
    Forget { device_id: String },
    RefreshComputers,
    Shutdown,
}

pub enum ClientEvent {
    Registered { device_id: DeviceId },
    Computers(Vec<ComputerView>),
    Paired { host: PairedDevice },
    PairingFailed(String),
    /// An enrollment is open: show `install` and wait. `code` is the secret
    /// already embedded in those commands, for the user who would rather type
    /// it than paste a pipeline.
    EnrollmentOpened {
        enroll_id: String,
        code: String,
        install: stream_svc::InstallCommands,
        expires_in_secs: u64,
    },
    /// A computer ran the command and claimed the code. The name is what that
    /// computer reported about itself and is not yet verified — the PAKE that
    /// follows is what decides whether the pairing stands.
    EnrollmentClaimed { name: String, platform: String },
    EnrollmentFailed(String),
    /// The session established; drive it via the `SessionIo`.
    SessionReady { device_id: String, io: SessionIo },
    SessionState { device_id: String, state: String },
    SessionEnded { device_id: String, reason: String },
    Error(String),
}

impl std::fmt::Debug for ClientEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ClientEvent::SessionReady { device_id, .. } => write!(f, "SessionReady({device_id})"),
            ClientEvent::Registered { device_id } => write!(f, "Registered({device_id:?})"),
            ClientEvent::Computers(c) => write!(f, "Computers({})", c.len()),
            ClientEvent::Paired { host } => write!(f, "Paired({})", host.name),
            ClientEvent::PairingFailed(e) => write!(f, "PairingFailed({e})"),
            ClientEvent::EnrollmentOpened { enroll_id, .. } => write!(f, "EnrollmentOpened({enroll_id})"),
            ClientEvent::EnrollmentClaimed { name, .. } => write!(f, "EnrollmentClaimed({name})"),
            ClientEvent::EnrollmentFailed(e) => write!(f, "EnrollmentFailed({e})"),
            ClientEvent::SessionState { device_id, state } => write!(f, "SessionState({device_id},{state})"),
            ClientEvent::SessionEnded { device_id, reason } => write!(f, "SessionEnded({device_id},{reason})"),
            ClientEvent::Error(e) => write!(f, "Error({e})"),
        }
    }
}

pub struct Client {
    pub identity: Identity,
    pub api: ApiClient,
    pub store: Arc<dyn PairedStore>,
    pub config: ClientConfig,
    events: mpsc::Sender<ClientEvent>,
    /// Cancels the enrollment currently in flight, if any.
    enroll_cancel: parking_lot::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
}

impl Client {
    pub fn new(config: ClientConfig, events: mpsc::Sender<ClientEvent>) -> Result<Arc<Self>> {
        let ks = stream_crypto::keystore::default_keystore("stream-client");
        let identity = stream_crypto::keystore::Keystore::load_or_create(ks.as_ref())?;
        let store: Arc<dyn PairedStore> =
            Arc::new(JsonPairedStore::open(config.data_dir.join("hosts.json")).map_err(ClientError::Pairing)?);
        let api = ApiClient::new(config.api_base.clone(), identity.clone());
        Ok(Arc::new(Self { identity, api, store, config, events, enroll_cancel: parking_lot::Mutex::new(None) }))
    }

    /// Android path: construct with an externally-stored identity seed
    /// (wrapped by Android Keystore in the Kotlin layer).
    pub fn with_seed(config: ClientConfig, seed: [u8; 32], events: mpsc::Sender<ClientEvent>) -> Result<Arc<Self>> {
        let identity = Identity::from_seed(seed);
        let store: Arc<dyn PairedStore> =
            Arc::new(JsonPairedStore::open(config.data_dir.join("hosts.json")).map_err(ClientError::Pairing)?);
        let api = ApiClient::new(config.api_base.clone(), identity.clone());
        Ok(Arc::new(Self { identity, api, store, config, events, enroll_cancel: parking_lot::Mutex::new(None) }))
    }

    pub fn device_id(&self) -> DeviceId {
        self.identity.device_id()
    }

    async fn emit(&self, ev: ClientEvent) {
        let _ = self.events.send(ev).await;
    }

    pub fn platform() -> &'static str {
        if cfg!(target_os = "android") {
            "android"
        } else if cfg!(target_os = "macos") {
            "macos"
        } else if cfg!(target_os = "windows") {
            "windows"
        } else {
            "linux"
        }
    }

    /// Main loop. Registers, serves commands, long-polls presence.
    pub async fn run(self: Arc<Self>, mut commands: mpsc::Receiver<ClientCommand>) {
        let mut backoff = Duration::from_secs(1);
        loop {
            match self
                .api
                .register(&RegisterRequest {
                    name: self.config.device_name.clone(),
                    platform: Self::platform().into(),
                    kind: DeviceKind::Client,
                    version: env!("CARGO_PKG_VERSION").into(),
                })
                .await
            {
                Ok(_) => {
                    self.emit(ClientEvent::Registered { device_id: self.device_id() }).await;
                    break;
                }
                Err(e) => {
                    self.emit(ClientEvent::Error(format!("register: {e}"))).await;
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(Duration::from_secs(60));
                }
            }
        }
        self.push_computers(None).await;

        // Presence long-poll task.
        let poller = {
            let this = self.clone();
            tokio::spawn(async move {
                loop {
                    this.push_computers(Some(25)).await;
                }
            })
        };

        while let Some(cmd) = commands.recv().await {
            match cmd {
                ClientCommand::Pair { code } => {
                    let this = self.clone();
                    tokio::spawn(async move {
                        run_client_pairing(this, code).await;
                    });
                }
                ClientCommand::Connect { device_id, max_width, max_height } => {
                    let this = self.clone();
                    tokio::spawn(async move {
                        match ClientSession::connect(this.clone(), &device_id, max_width, max_height).await {
                            Ok(io) => this.emit(ClientEvent::SessionReady { device_id, io }).await,
                            Err(e) => this.emit(ClientEvent::SessionEnded { device_id, reason: e.to_string() }).await,
                        }
                    });
                }
                ClientCommand::StartEnrollment => {
                    let (tx, rx) = tokio::sync::oneshot::channel();
                    // Dropping the previous sender cancels the previous run, so
                    // only the command currently on screen stays live.
                    *self.enroll_cancel.lock() = Some(tx);
                    let this = self.clone();
                    tokio::spawn(async move {
                        run_client_enrollment(this, rx).await;
                    });
                }
                ClientCommand::CancelEnrollment => {
                    if let Some(tx) = self.enroll_cancel.lock().take() {
                        let _ = tx.send(());
                    }
                }
                ClientCommand::Forget { device_id } => {
                    if let Some(id) = DeviceId::from_hex(&device_id) {
                        let _ = self.store.remove(&id);
                    }
                    self.push_computers(None).await;
                }
                ClientCommand::RefreshComputers => self.push_computers(None).await,
                ClientCommand::Shutdown => break,
            }
        }
        poller.abort();
    }

    async fn push_computers(&self, wait: Option<u32>) {
        match self.api.computers(wait).await {
            Ok(reply) => {
                let paired = self.store.list();
                let list = reply
                    .computers
                    .into_iter()
                    .map(|c| {
                        let is_paired = paired.iter().any(|p| p.id.to_hex() == c.device_id && !p.revoked);
                        ComputerView { device_id: c.device_id, name: c.name, platform: c.platform, online: c.online, last_seen: c.last_seen, paired: is_paired }
                    })
                    .collect();
                self.emit(ClientEvent::Computers(list)).await;
            }
            Err(e) => {
                if wait.is_none() {
                    self.emit(ClientEvent::Error(format!("computers: {e}"))).await;
                } else {
                    tokio::time::sleep(Duration::from_secs(3)).await;
                }
            }
        }
    }

    pub async fn emit_event(&self, ev: ClientEvent) {
        self.emit(ev).await;
    }

    pub(crate) async fn record_host(&self, peer: stream_crypto::pake::PeerIdentity) -> Option<PairedDevice> {
        let d = PairedDevice {
            id: peer.public.device_id(),
            public: peer.public,
            name: peer.name,
            platform: peer.platform,
            role: stream_pairing::PeerRole::Host,
            paired_at: std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs(),
            last_seen: 0,
            revoked: false,
        };
        match self.store.upsert(d.clone()) {
            Ok(()) => Some(d),
            Err(e) => {
                self.emit(ClientEvent::Error(format!("store: {e}"))).await;
                None
            }
        }
    }
}
