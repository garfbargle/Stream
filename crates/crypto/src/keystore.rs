//! Secure storage of the device identity seed.
//!
//! * macOS: Keychain, Windows: Credential Manager, Linux: Secret Service — via
//!   `keyring` (`OsKeystore`).
//! * Linux headless / CI: `FileKeystore` (0600 file); the caller decides.
//! * Android: the Kotlin shell wraps the seed with an Android Keystore AES key
//!   and hands the unwrapped seed to the Rust core at startup — see
//!   `apps/android-client` `SecureSeedStore.kt` and `crates/mobile-ffi`.

use crate::{CryptoError, Identity, Result};

pub trait Keystore: Send + Sync {
    fn load(&self) -> Result<Option<Identity>>;
    fn store(&self, id: &Identity) -> Result<()>;
    fn delete(&self) -> Result<()>;
    /// Load or create-and-persist.
    fn load_or_create(&self) -> Result<Identity> {
        if let Some(id) = self.load()? {
            return Ok(id);
        }
        let id = Identity::generate();
        self.store(&id)?;
        Ok(id)
    }
}

fn encode(seed: &[u8; 32]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(seed)
}
fn decode(s: &str) -> Result<[u8; 32]> {
    use base64::Engine;
    let b = base64::engine::general_purpose::STANDARD.decode(s.trim()).map_err(|_| CryptoError::InvalidKey)?;
    b.try_into().map_err(|_| CryptoError::InvalidKey)
}

/// In-memory keystore for tests.
#[derive(Default)]
pub struct MemoryKeystore(parking_lot::Mutex<Option<Identity>>);
impl Keystore for MemoryKeystore {
    fn load(&self) -> Result<Option<Identity>> {
        Ok(self.0.lock().clone())
    }
    fn store(&self, id: &Identity) -> Result<()> {
        *self.0.lock() = Some(id.clone());
        Ok(())
    }
    fn delete(&self) -> Result<()> {
        *self.0.lock() = None;
        Ok(())
    }
}

/// Plain file with 0600 permissions. For headless hosts without a secret service.
pub struct FileKeystore {
    pub path: std::path::PathBuf,
}
impl Keystore for FileKeystore {
    fn load(&self) -> Result<Option<Identity>> {
        match std::fs::read_to_string(&self.path) {
            Ok(s) => Ok(Some(Identity::from_seed(decode(&s)?))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(CryptoError::Keystore(e.to_string())),
        }
    }
    fn store(&self, id: &Identity) -> Result<()> {
        if let Some(p) = self.path.parent() {
            std::fs::create_dir_all(p).map_err(|e| CryptoError::Keystore(e.to_string()))?;
        }
        std::fs::write(&self.path, encode(id.seed())).map_err(|e| CryptoError::Keystore(e.to_string()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&self.path, std::fs::Permissions::from_mode(0o600));
        }
        Ok(())
    }
    fn delete(&self) -> Result<()> {
        match std::fs::remove_file(&self.path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(CryptoError::Keystore(e.to_string())),
        }
    }
}

/// OS keystore via `keyring`: Keychain / Credential Manager / Secret Service.
#[cfg(feature = "os-keystore")]
pub struct OsKeystore {
    service: String,
    account: String,
}

#[cfg(feature = "os-keystore")]
impl OsKeystore {
    /// `service` distinguishes host vs client identities on the same machine.
    pub fn new(service: &str) -> Self {
        Self { service: service.into(), account: "device-identity".into() }
    }
    fn entry(&self) -> Result<keyring::Entry> {
        keyring::Entry::new(&self.service, &self.account).map_err(|e| CryptoError::Keystore(e.to_string()))
    }
}

#[cfg(feature = "os-keystore")]
impl Keystore for OsKeystore {
    fn load(&self) -> Result<Option<Identity>> {
        match self.entry()?.get_password() {
            Ok(s) => Ok(Some(Identity::from_seed(decode(&s)?))),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(CryptoError::Keystore(e.to_string())),
        }
    }
    fn store(&self, id: &Identity) -> Result<()> {
        self.entry()?.set_password(&encode(id.seed())).map_err(|e| CryptoError::Keystore(e.to_string()))
    }
    fn delete(&self) -> Result<()> {
        match self.entry()?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(CryptoError::Keystore(e.to_string())),
        }
    }
}

/// Best available keystore for this platform. `app` is e.g. "stream-host".
#[cfg(feature = "os-keystore")]
pub fn default_keystore(app: &str) -> Box<dyn Keystore> {
    // Prefer OS keystore; on Linux without a Secret Service (headless), fall back to a file.
    let os = OsKeystore::new(app);
    match os.load() {
        Ok(_) => Box::new(os),
        Err(_) => {
            let dir = directories::ProjectDirs::from("com", "stream", app)
                .map(|d| d.data_local_dir().to_path_buf())
                .unwrap_or_else(|| std::env::temp_dir().join(app));
            Box::new(FileKeystore { path: dir.join("identity.key") })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn file_roundtrip() {
        let dir = std::env::temp_dir().join(format!("stream-ks-{}", rand::random::<u32>()));
        let ks = FileKeystore { path: dir.join("id.key") };
        assert!(ks.load().unwrap().is_none());
        let a = ks.load_or_create().unwrap();
        let b = ks.load_or_create().unwrap();
        assert_eq!(a.device_id(), b.device_id());
        ks.delete().unwrap();
        assert!(ks.load().unwrap().is_none());
        let _ = std::fs::remove_dir_all(dir);
    }
}
