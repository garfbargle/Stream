//! Device identity, session handshake (Noise XX bound to device identities),
//! per-channel AEAD with replay protection, pairing PAKE, and secure storage.
//!
//! See `docs/security.md` for the trust model.

pub mod identity;
pub mod handshake;
pub mod channel;
pub mod pake;
pub mod keystore;
pub mod token;

pub use identity::{Identity, PublicIdentity};
pub use handshake::{Handshake, HandshakeRole, SessionKeys};
pub use channel::{ChannelCipher, ChannelKeys, ReplayWindow};
pub use pake::{PairingPake, PakeRole};

#[derive(Debug, thiserror::Error)]
pub enum CryptoError {
    #[error("handshake failed: {0}")]
    Handshake(String),
    #[error("peer identity mismatch")]
    IdentityMismatch,
    #[error("decryption failed")]
    Decrypt,
    #[error("replayed or out-of-window message")]
    Replay,
    #[error("invalid key material")]
    InvalidKey,
    #[error("signature invalid")]
    Signature,
    #[error("keystore: {0}")]
    Keystore(String),
    #[error("pake: {0}")]
    Pake(String),
}

pub type Result<T> = std::result::Result<T, CryptoError>;
