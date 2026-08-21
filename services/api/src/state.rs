//! Shared service state. Device records and pairings persist to a JSON file;
//! presence and pairing sessions are in-memory by definition (they describe
//! live connections). One process, no external database — see docs/service-api.md.

use crate::error::ApiError;
use dashmap::DashMap;
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use stream_crypto::Identity;
use stream_pairing::PairingRegistry;
use stream_svc::{DeviceKind, PresenceMsg};
use stream_transport::Candidates;
use tokio::sync::{broadcast, mpsc};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceRecord {
    pub id: String,
    pub name: String,
    pub platform: String,
    pub kind: DeviceKind,
    pub version: String,
    pub registered_at: u64,
    pub last_seen: u64,
}

/// A `(client, host)` pairing, written when both sides report success.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PairingRow {
    pub client: String,
    pub host: String,
    pub created_at: u64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Db {
    devices: Vec<DeviceRecord>,
    pairings: Vec<PairingRow>,
}

/// A connected host's presence socket.
pub struct PresenceEntry {
    pub tx: mpsc::Sender<PresenceMsg>,
    pub name: String,
    pub platform: String,
    pub caps: serde_json::Value,
    pub candidates: Candidates,
    pub remote_ip: Option<String>,
}

/// A signaling session between a client and a host.
#[derive(Debug, Clone)]
pub struct SignalSession {
    pub id: String,
    pub client: String,
    pub host: String,
    pub client_candidates: Candidates,
    pub host_candidates: Option<Candidates>,
    pub accepted: Option<bool>,
    pub created: Instant,
}

pub struct AppState {
    pub identity: Identity,
    /// Public origin the host install command is fetched from, e.g.
    /// `https://stream.c0di.com`. Composed into every enrollment reply so the
    /// installed app never has to know it.
    pub install_base: String,
    pub relay_addr: String,
    pub relay_server_name: String,
    pub relay_cert_pin_b64: Option<String>,
    db_path: PathBuf,
    db: RwLock<Db>,
    /// Replay guard for `DeviceAuth` nonces.
    nonces: Mutex<HashSet<[u8; 16]>>,
    nonce_swept: Mutex<Instant>,
    pub pairing: PairingRegistry,
    /// Live pairing mailboxes: session id → the two role sockets.
    pub mailboxes: DashMap<String, Arc<Mailbox>>,
    pub presence: DashMap<String, Arc<PresenceEntry>>,
    /// Presence changes, so `/v1/computers?wait=` can return early.
    pub presence_changed: broadcast::Sender<()>,
    pub sessions: DashMap<String, SignalSession>,
    /// Signaling answers, so `/v1/sessions/{id}?wait=` can return early.
    pub session_changed: broadcast::Sender<String>,
    /// Enrollment claims, so `/v1/enroll/{id}?wait=` can return early. Carries
    /// the enrollment id that changed.
    pub enroll_changed: broadcast::Sender<String>,
}

/// One pairing transaction's message plumbing. The service is a dumb mailbox:
/// it moves opaque `PairMsg` bytes between the two roles and never inspects
/// their contents beyond the enum tag needed to know when to tear down.
///
/// Both device slots are optional because either end can be the one that
/// claims: in the six-digit flow the host is known first and the client fills
/// in on claim, and in the enrollment flow it is the other way round. A slot
/// stays `None` until its device is known, and an unknown slot authorizes
/// nobody.
pub struct Mailbox {
    pub host_tx: broadcast::Sender<Vec<u8>>,
    pub client_tx: broadcast::Sender<Vec<u8>>,
    pub host_device: parking_lot::Mutex<Option<String>>,
    pub client_device: parking_lot::Mutex<Option<String>>,
    /// Frames that arrived for a role before that role attached. A mailbox
    /// that only forwards to whoever is currently listening is not a mailbox,
    /// and the two flows attach in opposite orders: with a host code the host
    /// is waiting long before the client claims, but an enrolling client
    /// learns of the claim by polling and can send its first PAKE message
    /// while the host is still opening its socket.
    pub host_pending: parking_lot::Mutex<Vec<Vec<u8>>>,
    pub client_pending: parking_lot::Mutex<Vec<Vec<u8>>>,
    /// Set once each side reports completion; the pairing row lands when both do.
    pub host_done: parking_lot::Mutex<bool>,
    pub client_done: parking_lot::Mutex<bool>,
}

impl Mailbox {
    /// A fresh mailbox with whichever side is already known filled in.
    pub fn new(host: Option<String>, client: Option<String>) -> Self {
        Self {
            host_tx: broadcast::channel(32).0,
            client_tx: broadcast::channel(32).0,
            host_device: parking_lot::Mutex::new(host),
            client_device: parking_lot::Mutex::new(client),
            host_pending: parking_lot::Mutex::new(Vec::new()),
            client_pending: parking_lot::Mutex::new(Vec::new()),
            host_done: parking_lot::Mutex::new(false),
            client_done: parking_lot::Mutex::new(false),
        }
    }

    /// Whether `device` may attach as `role`. An unset slot means the peer has
    /// not claimed yet, so nobody is authorized for it.
    pub fn authorizes(&self, device: &str, is_host: bool) -> bool {
        let slot = if is_host { &self.host_device } else { &self.client_device };
        slot.lock().as_deref() == Some(device)
    }

    pub fn is_participant(&self, device: &str) -> bool {
        self.authorizes(device, true) || self.authorizes(device, false)
    }
}

pub fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

impl AppState {
    pub fn new(
        data_dir: PathBuf,
        identity: Identity,
        install_base: String,
        relay_addr: String,
        relay_server_name: String,
        relay_cert_pin_b64: Option<String>,
    ) -> std::io::Result<Arc<Self>> {
        std::fs::create_dir_all(&data_dir)?;
        let db_path = data_dir.join("db.json");
        let db = match std::fs::read(&db_path) {
            Ok(b) => serde_json::from_slice(&b).unwrap_or_default(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Db::default(),
            Err(e) => return Err(e),
        };
        let (presence_changed, _) = broadcast::channel(64);
        let (session_changed, _) = broadcast::channel(64);
        let (enroll_changed, _) = broadcast::channel(64);
        Ok(Arc::new(Self {
            identity,
            install_base: install_base.trim_end_matches('/').to_string(),
            relay_addr,
            relay_server_name,
            relay_cert_pin_b64,
            db_path,
            db: RwLock::new(db),
            nonces: Mutex::new(HashSet::new()),
            nonce_swept: Mutex::new(Instant::now()),
            pairing: PairingRegistry::new(),
            mailboxes: DashMap::new(),
            presence: DashMap::new(),
            presence_changed,
            sessions: DashMap::new(),
            session_changed,
            enroll_changed,
        }))
    }

    fn persist(&self) {
        let db = self.db.read();
        if let Ok(bytes) = serde_json::to_vec_pretty(&*db) {
            let tmp = self.db_path.with_extension("json.tmp");
            if std::fs::write(&tmp, bytes).is_ok() {
                let _ = std::fs::rename(&tmp, &self.db_path);
            }
        }
    }

    // ---------------------------------------------------------- devices

    pub fn upsert_device(&self, rec: DeviceRecord) {
        {
            let mut db = self.db.write();
            match db.devices.iter_mut().find(|d| d.id == rec.id) {
                Some(existing) => {
                    existing.name = rec.name;
                    existing.platform = rec.platform;
                    existing.kind = rec.kind;
                    existing.version = rec.version;
                    existing.last_seen = rec.last_seen;
                }
                None => db.devices.push(rec),
            }
        }
        self.persist();
    }

    pub fn device(&self, id: &str) -> Option<DeviceRecord> {
        self.db.read().devices.iter().find(|d| d.id == id).cloned()
    }

    pub fn remove_device(&self, id: &str) {
        {
            let mut db = self.db.write();
            db.devices.retain(|d| d.id != id);
            db.pairings.retain(|p| p.client != id && p.host != id);
        }
        self.persist();
    }

    pub fn touch_device(&self, id: &str) {
        {
            let mut db = self.db.write();
            if let Some(d) = db.devices.iter_mut().find(|d| d.id == id) {
                d.last_seen = unix_now();
            }
        }
        // Deliberately not persisted on every request; `upsert_device` and
        // shutdown flushes carry it. Keeps registration cheap under polling.
    }

    // ---------------------------------------------------------- pairings

    pub fn add_pairing(&self, client: String, host: String) {
        {
            let mut db = self.db.write();
            if !db.pairings.iter().any(|p| p.client == client && p.host == host) {
                db.pairings.push(PairingRow { client, host, created_at: unix_now() });
            }
        }
        self.persist();
    }

    pub fn is_paired(&self, client: &str, host: &str) -> bool {
        self.db.read().pairings.iter().any(|p| p.client == client && p.host == host)
    }

    pub fn remove_pairing(&self, client: &str, host: &str) {
        {
            let mut db = self.db.write();
            db.pairings.retain(|p| !(p.client == client && p.host == host));
        }
        self.persist();
    }

    /// Hosts paired with this client, with live presence merged in.
    pub fn computers_for(&self, client: &str) -> Vec<stream_svc::Computer> {
        let db = self.db.read();
        db.pairings
            .iter()
            .filter(|p| p.client == client)
            .filter_map(|p| {
                let rec = db.devices.iter().find(|d| d.id == p.host);
                let presence = self.presence.get(&p.host);
                let (name, platform) = match (&rec, &presence) {
                    (_, Some(e)) => (e.name.clone(), e.platform.clone()),
                    (Some(r), None) => (r.name.clone(), r.platform.clone()),
                    (None, None) => return None,
                };
                Some(stream_svc::Computer {
                    device_id: p.host.clone(),
                    name,
                    platform,
                    online: presence.is_some(),
                    last_seen: rec.map(|r| r.last_seen).unwrap_or(0),
                    caps: presence.map(|e| e.caps.clone()).unwrap_or(serde_json::Value::Null),
                })
            })
            .collect()
    }

    // ---------------------------------------------------------- nonces

    /// Reject a replayed `DeviceAuth` nonce. Entries are swept wholesale every
    /// 5 minutes, which is well inside the ±60 s timestamp window.
    pub fn check_nonce(&self, nonce: [u8; 16]) -> Result<(), ApiError> {
        let mut swept = self.nonce_swept.lock();
        let mut set = self.nonces.lock();
        if swept.elapsed() > Duration::from_secs(300) {
            set.clear();
            *swept = Instant::now();
        }
        if !set.insert(nonce) {
            return Err(ApiError::unauthorized("replayed authentication nonce"));
        }
        Ok(())
    }

    /// The commands that install a host and hand it `code`.
    pub fn install_commands(&self, code: &str) -> stream_svc::InstallCommands {
        stream_svc::InstallCommands {
            unix: format!("curl -fsSL {}/i | sh -s -- {}", self.install_base, code),
            // No Windows host backend exists yet (`crates/capture` returns
            // Unsupported), so there is no command to offer.
            windows: None,
        }
    }

    pub fn notify_enroll(&self, enroll_id: &str) {
        let _ = self.enroll_changed.send(enroll_id.to_string());
    }

    pub fn notify_presence(&self) {
        let _ = self.presence_changed.send(());
    }
}
