//! Persistent list of paired peers. Hosts store authorized clients; clients
//! store known hosts. JSON file behind a trait so apps can swap storage.

use crate::{PairingError, Result};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use stream_crypto::PublicIdentity;
use stream_protocol::DeviceId;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PeerRole {
    Host,
    Client,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairedDevice {
    pub id: DeviceId,
    pub public: PublicIdentity,
    pub name: String,
    pub platform: String,
    pub role: PeerRole,
    /// Unix seconds.
    pub paired_at: u64,
    #[serde(default)]
    pub last_seen: u64,
    #[serde(default)]
    pub revoked: bool,
}

pub trait PairedStore: Send + Sync {
    fn list(&self) -> Vec<PairedDevice>;
    fn get(&self, id: &DeviceId) -> Option<PairedDevice>;
    fn upsert(&self, d: PairedDevice) -> Result<()>;
    /// Revocation is a hard delete plus a tombstone-free semantic: a revoked
    /// device must pair again to regain access.
    fn remove(&self, id: &DeviceId) -> Result<()>;
    fn is_authorized(&self, id: &DeviceId) -> bool {
        self.get(id).map(|d| !d.revoked).unwrap_or(false)
    }
    fn touch(&self, id: &DeviceId, now: u64) -> Result<()> {
        if let Some(mut d) = self.get(id) {
            d.last_seen = now;
            self.upsert(d)?;
        }
        Ok(())
    }
}

/// JSON file store. Writes are atomic (temp + rename).
pub struct JsonPairedStore {
    path: PathBuf,
    cache: RwLock<Vec<PairedDevice>>,
}

impl JsonPairedStore {
    pub fn open(path: PathBuf) -> Result<Self> {
        let cache = match std::fs::read(&path) {
            Ok(b) => serde_json::from_slice(&b).map_err(|e| PairingError::Store(e.to_string()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => vec![],
            Err(e) => return Err(PairingError::Store(e.to_string())),
        };
        Ok(Self { path, cache: RwLock::new(cache) })
    }
    fn flush(&self, v: &[PairedDevice]) -> Result<()> {
        if let Some(p) = self.path.parent() {
            std::fs::create_dir_all(p).map_err(|e| PairingError::Store(e.to_string()))?;
        }
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(v).map_err(|e| PairingError::Store(e.to_string()))?)
            .map_err(|e| PairingError::Store(e.to_string()))?;
        std::fs::rename(&tmp, &self.path).map_err(|e| PairingError::Store(e.to_string()))
    }
}

impl PairedStore for JsonPairedStore {
    fn list(&self) -> Vec<PairedDevice> {
        self.cache.read().clone()
    }
    fn get(&self, id: &DeviceId) -> Option<PairedDevice> {
        self.cache.read().iter().find(|d| &d.id == id).cloned()
    }
    fn upsert(&self, d: PairedDevice) -> Result<()> {
        let mut g = self.cache.write();
        if let Some(e) = g.iter_mut().find(|e| e.id == d.id) {
            *e = d;
        } else {
            g.push(d);
        }
        self.flush(&g)
    }
    fn remove(&self, id: &DeviceId) -> Result<()> {
        let mut g = self.cache.write();
        g.retain(|d| &d.id != id);
        self.flush(&g)
    }
}

/// In-memory store for tests.
#[derive(Default)]
pub struct MemoryPairedStore(RwLock<Vec<PairedDevice>>);
impl PairedStore for MemoryPairedStore {
    fn list(&self) -> Vec<PairedDevice> {
        self.0.read().clone()
    }
    fn get(&self, id: &DeviceId) -> Option<PairedDevice> {
        self.0.read().iter().find(|d| &d.id == id).cloned()
    }
    fn upsert(&self, d: PairedDevice) -> Result<()> {
        let mut g = self.0.write();
        g.retain(|e| e.id != d.id);
        g.push(d);
        Ok(())
    }
    fn remove(&self, id: &DeviceId) -> Result<()> {
        self.0.write().retain(|d| &d.id != id);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use stream_crypto::Identity;

    #[test]
    fn revoke_removes_authorization() {
        let dir = std::env::temp_dir().join(format!("stream-ps-{}", rand::random::<u32>()));
        let s = JsonPairedStore::open(dir.join("paired.json")).unwrap();
        let c = Identity::generate();
        s.upsert(PairedDevice { id: c.device_id(), public: c.public(), name: "Fold".into(), platform: "android".into(), role: PeerRole::Client, paired_at: 1, last_seen: 0, revoked: false }).unwrap();
        assert!(s.is_authorized(&c.device_id()));
        // reopen from disk
        let s2 = JsonPairedStore::open(dir.join("paired.json")).unwrap();
        assert!(s2.is_authorized(&c.device_id()));
        s2.remove(&c.device_id()).unwrap();
        assert!(!s2.is_authorized(&c.device_id()));
        let s3 = JsonPairedStore::open(dir.join("paired.json")).unwrap();
        assert!(!s3.is_authorized(&c.device_id()));
        let _ = std::fs::remove_dir_all(dir);
    }
}
