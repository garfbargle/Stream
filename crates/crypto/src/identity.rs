//! Long-lived device identity: an Ed25519 keypair. `DeviceId` is BLAKE3 of the
//! public key. The same seed deterministically yields the X25519 static key
//! used by the Noise handshake, so a paired Ed25519 identity is enough to
//! authenticate a peer's Noise static key.

use crate::{CryptoError, Result};
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use serde::{Deserialize, Serialize};
use stream_protocol::DeviceId;
use zeroize::{Zeroize, ZeroizeOnDrop};

#[derive(Clone, Zeroize, ZeroizeOnDrop)]
pub struct Identity {
    seed: [u8; 32],
}

impl std::fmt::Debug for Identity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Identity({})", self.public().device_id().short())
    }
}

impl Identity {
    pub fn generate() -> Self {
        let mut seed = [0u8; 32];
        rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut seed);
        Self { seed }
    }
    pub fn from_seed(seed: [u8; 32]) -> Self {
        Self { seed }
    }
    pub fn seed(&self) -> &[u8; 32] {
        &self.seed
    }
    fn signing_key(&self) -> SigningKey {
        SigningKey::from_bytes(&self.seed)
    }
    pub fn public(&self) -> PublicIdentity {
        PublicIdentity(self.signing_key().verifying_key().to_bytes())
    }
    pub fn device_id(&self) -> DeviceId {
        self.public().device_id()
    }
    pub fn sign(&self, msg: &[u8]) -> [u8; 64] {
        self.signing_key().sign(msg).to_bytes()
    }
    /// X25519 static secret for Noise, derived from the Ed25519 seed the same
    /// way the public conversion works (clamped SHA-512 prefix).
    pub fn x25519_secret(&self) -> [u8; 32] {
        self.signing_key().to_scalar_bytes()
    }
    pub fn x25519_public(&self) -> [u8; 32] {
        self.public().x25519()
    }
}

/// Ed25519 public key.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PublicIdentity(#[serde(with = "serde_bytes")] pub [u8; 32]);

impl std::fmt::Debug for PublicIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "PublicIdentity({})", self.device_id().short())
    }
}

impl PublicIdentity {
    pub fn device_id(&self) -> DeviceId {
        DeviceId(*blake3::hash(&self.0).as_bytes())
    }
    pub fn verify(&self, msg: &[u8], sig: &[u8]) -> Result<()> {
        let vk = VerifyingKey::from_bytes(&self.0).map_err(|_| CryptoError::InvalidKey)?;
        let sig = Signature::from_slice(sig).map_err(|_| CryptoError::Signature)?;
        vk.verify(msg, &sig).map_err(|_| CryptoError::Signature)
    }
    /// The X25519 (Montgomery) form of this key — the peer's Noise static key.
    pub fn x25519(&self) -> [u8; 32] {
        let vk = VerifyingKey::from_bytes(&self.0).expect("validated on construction");
        vk.to_montgomery().to_bytes()
    }
    pub fn from_bytes(b: &[u8]) -> Result<Self> {
        let arr: [u8; 32] = b.try_into().map_err(|_| CryptoError::InvalidKey)?;
        VerifyingKey::from_bytes(&arr).map_err(|_| CryptoError::InvalidKey)?;
        Ok(Self(arr))
    }
    pub fn to_base64(&self) -> String {
        use base64::Engine;
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(self.0)
    }
    pub fn from_base64(s: &str) -> Result<Self> {
        use base64::Engine;
        let b = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(s).map_err(|_| CryptoError::InvalidKey)?;
        Self::from_bytes(&b)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sign_verify_and_x25519_consistency() {
        let id = Identity::generate();
        let sig = id.sign(b"hello");
        id.public().verify(b"hello", &sig).unwrap();
        assert!(id.public().verify(b"hullo", &sig).is_err());
        // Derived X25519 secret must produce the same public as conversion of Ed25519 pk.
        let sk = x25519_dalek::StaticSecret::from(id.x25519_secret());
        let pk = x25519_dalek::PublicKey::from(&sk);
        assert_eq!(pk.to_bytes(), id.public().x25519());
    }
    #[test]
    fn device_id_stable() {
        let id = Identity::from_seed([7; 32]);
        assert_eq!(id.device_id(), Identity::from_seed([7; 32]).device_id());
        assert_ne!(id.device_id(), Identity::from_seed([8; 32]).device_id());
    }
}
