//! Host orchestration: identity, registration, presence, pairing, sessions.
//! The UI shell (Tauri app or headless daemon) drives `Host` through commands
//! and renders `HostEvent`s. All protocol/session logic lives below in the
//! shared crates; all platform capture/inject behind `stream-capture` traits.

pub mod host;
pub mod pairing;
pub mod session;
pub mod audio;

pub use host::{Host, HostCommand, HostConfig, HostEvent, PairingPrompt};

#[derive(Debug, thiserror::Error)]
pub enum HostError {
    #[error("svc: {0}")]
    Svc(#[from] stream_svc::SvcError),
    #[error("crypto: {0}")]
    Crypto(#[from] stream_crypto::CryptoError),
    #[error("pairing: {0}")]
    Pairing(#[from] stream_pairing::PairingError),
    #[error("transport: {0}")]
    Transport(#[from] stream_transport::TransportError),
    #[error("capture: {0}")]
    Capture(#[from] stream_capture::CaptureError),
    #[error("video: {0}")]
    Video(#[from] stream_video::VideoError),
    #[error("protocol: {0}")]
    Protocol(#[from] stream_protocol::ProtocolError),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Other(String),
}
pub type Result<T> = std::result::Result<T, HostError>;
