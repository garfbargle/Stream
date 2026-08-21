//! Pairing: six-digit single-use codes, the service-side pairing session
//! registry, and the client/host pairing transaction. Independent of any
//! desktop transport.
//!
//! Sequence (service is a mailbox that relays opaque `PairMsg`s):
//!
//! ```text
//! Host                         Service                        Client
//!  │ start(code) ───────────────▶ │                              │
//!  │  ◀─ session_id, code         │                              │
//!  │  (shows code)                │  ◀──────── claim(code) ───── │  code consumed
//!  │                              │  session_id ───────────────▶ │
//!  │  ◀── PakeA ──────────────────│◀──────────── PakeA ───────── │
//!  │ ── PakeB ───────────────────▶│───────────── PakeB ────────▶ │
//!  │  ◀── IdentityBox(client) ────│◀───────────────────────────  │
//!  │  [local approval prompt]     │                              │
//!  │ ── IdentityBox(host) ───────▶│────────────────────────────▶ │
//!  │ ── Done ────────────────────▶│────────────────────────────▶ │
//!  │  session destroyed           │                              │
//! ```

pub mod code;
pub mod registry;
pub mod transaction;
pub mod store;

pub use code::{EnrollCode, PairingCode};
pub use registry::{ClaimError, Flow, PairingRegistry, PairingSession};
pub use transaction::{ClientPairing, HostPairing, PairMsg, PairingOutcome, PairingStep};
pub use store::{JsonPairedStore, MemoryPairedStore, PairedDevice, PairedStore, PeerRole};

#[derive(Debug, thiserror::Error)]
pub enum PairingError {
    #[error("crypto: {0}")]
    Crypto(#[from] stream_crypto::CryptoError),
    #[error("protocol: {0}")]
    Protocol(#[from] stream_protocol::ProtocolError),
    #[error("unexpected message in state {0}")]
    UnexpectedMessage(&'static str),
    #[error("pairing rejected: {0}")]
    Rejected(String),
    #[error("store: {0}")]
    Store(String),
}
pub type Result<T> = std::result::Result<T, PairingError>;
