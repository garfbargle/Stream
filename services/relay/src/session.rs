//! Attach handling and session pairing.
//!
//! Wire (matches `stream_transport::relay::attach`):
//!   peer → relay, first bidi stream: `[u16 LE len][RelayGrant CBOR]`
//!   relay → peer: `0x01` accepted, then `0x02` once the other role attaches,
//!                 or `0x7f` + a UTF-8 reason.

use crate::forward;
use dashmap::DashMap;
use parking_lot::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use stream_crypto::token::{GrantRole, RelayGrant};
use stream_crypto::PublicIdentity;
use stream_protocol::SessionId;
use stream_transport::relay::{ATTACHED, PEER_READY, REJECTED};

const ATTACH_TIMEOUT: Duration = Duration::from_secs(20);
const PEER_WAIT: Duration = Duration::from_secs(30);

pub struct Registry {
    sessions: DashMap<String, Arc<Pending>>,
    per_device: DashMap<String, usize>,
    max_per_device: usize,
    pub byte_quota: u64,
}

/// A half-attached session waiting for its counterpart.
pub struct Pending {
    pub host: Mutex<Option<quinn::Connection>>,
    pub client: Mutex<Option<quinn::Connection>>,
    /// Fires when both roles are present.
    pub ready: tokio::sync::Notify,
    pub bytes: AtomicU64,
}

impl Registry {
    pub fn new(max_per_device: usize, byte_quota: u64) -> Self {
        Self { sessions: DashMap::new(), per_device: DashMap::new(), max_per_device, byte_quota }
    }

    fn claim_device_slot(&self, device: &str) -> bool {
        let mut entry = self.per_device.entry(device.to_string()).or_insert(0);
        if *entry >= self.max_per_device {
            return false;
        }
        *entry += 1;
        true
    }

    fn release_device_slot(&self, device: &str) {
        if let Some(mut e) = self.per_device.get_mut(device) {
            *e = e.saturating_sub(1);
        }
    }
}

pub async fn handle_connection(conn: quinn::Connection, registry: Arc<Registry>, service_public: PublicIdentity) -> anyhow::Result<()> {
    // The attach exchange happens on the first bidi stream.
    let (mut tx, mut rx) = tokio::time::timeout(ATTACH_TIMEOUT, conn.accept_bi()).await??;

    let mut len = [0u8; 2];
    rx.read_exact(&mut len).await?;
    let n = u16::from_le_bytes(len) as usize;
    if n == 0 || n > 4096 {
        reject(&mut tx, "malformed grant").await;
        anyhow::bail!("bad grant length");
    }
    let mut buf = vec![0u8; n];
    rx.read_exact(&mut buf).await?;

    let grant = match RelayGrant::decode(&buf) {
        Ok(g) => g,
        Err(_) => {
            reject(&mut tx, "malformed grant").await;
            anyhow::bail!("undecodable grant");
        }
    };
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_secs();
    if grant.verify(&service_public, now).is_err() {
        reject(&mut tx, "grant invalid or expired").await;
        anyhow::bail!("grant verification failed");
    }

    let session_key = SessionId(grant.session.0).to_hex();
    let device_hex = grant.device.to_hex();
    if !registry.claim_device_slot(&device_hex) {
        reject(&mut tx, "too many concurrent sessions").await;
        anyhow::bail!("device session cap reached");
    }
    struct SlotGuard(Arc<Registry>, String);
    impl Drop for SlotGuard {
        fn drop(&mut self) {
            self.0.release_device_slot(&self.1);
        }
    }
    let _slot = SlotGuard(registry.clone(), device_hex.clone());

    let pending = registry
        .sessions
        .entry(session_key.clone())
        .or_insert_with(|| {
            Arc::new(Pending {
                host: Mutex::new(None),
                client: Mutex::new(None),
                ready: tokio::sync::Notify::new(),
                bytes: AtomicU64::new(0),
            })
        })
        .clone();

    // One connection per role; a second attach in the same role is refused
    // rather than silently replacing a live peer.
    let duplicate = {
        let slot = match grant.role {
            GrantRole::Host => &pending.host,
            GrantRole::Client => &pending.client,
        };
        let mut g = slot.lock();
        if g.is_some() {
            true
        } else {
            *g = Some(conn.clone());
            false
        }
    };
    if duplicate {
        reject(&mut tx, "role already attached").await;
        anyhow::bail!("duplicate role attach");
    }
    tx.write_all(&[ATTACHED]).await?;
    tracing::debug!(session = %&session_key[..8], role = ?grant.role, "attached");

    // Wait for the counterpart. Guards are never held across an await point.
    // The `Notified` future is created *before* the check: `notify_waiters`
    // only wakes futures that already exist, so checking first would let a
    // counterpart that attaches in between go unnoticed for all of PEER_WAIT.
    let has_both = || pending.host.lock().is_some() && pending.client.lock().is_some();
    let notified = pending.ready.notified();
    tokio::pin!(notified);
    notified.as_mut().enable();
    let both_ready = if has_both() {
        pending.ready.notify_waiters();
        true
    } else {
        let waited = tokio::time::timeout(PEER_WAIT, notified).await.is_ok();
        waited || has_both()
    };
    if !both_ready {
        registry.sessions.remove(&session_key);
        reject(&mut tx, "peer did not arrive").await;
        anyhow::bail!("peer timeout");
    }

    tx.write_all(&[PEER_READY]).await?;

    // Only one side drives the forwarding tasks, so streams aren't doubled.
    if matches!(grant.role, GrantRole::Client) {
        let h = pending.host.lock().clone();
        let c = pending.client.lock().clone();
        let (host, client) = match (h, c) {
            (Some(h), Some(c)) => (h, c),
            _ => anyhow::bail!("peer vanished"),
        };
        tracing::info!(session = %&session_key[..8], "relaying");
        forward::relay_bidirectional(host, client, pending.clone(), registry.byte_quota).await;
        registry.sessions.remove(&session_key);
        tracing::info!(session = %&session_key[..8], bytes = pending.bytes.load(Ordering::Relaxed), "session closed");
    } else {
        // Host side: hold the connection open until it drops.
        conn.closed().await;
        registry.sessions.remove(&session_key);
    }
    Ok(())
}

/// Send a rejection and make sure it reaches the peer before the connection
/// goes away: `finish` only queues the FIN, so we wait for the peer to consume
/// the stream (bounded) rather than racing the connection teardown.
async fn reject(tx: &mut quinn::SendStream, reason: &str) {
    let _ = tx.write_all(&[REJECTED]).await;
    let _ = tx.write_all(reason.as_bytes()).await;
    let _ = tx.finish();
    let _ = tokio::time::timeout(Duration::from_secs(2), tx.stopped()).await;
}
