//! Client orchestration shared by desktop (Tauri) and Android (via UniFFI):
//! identity, pairing, the computer list, and the client session driver.
//! Platform shells provide: video decode + render (WebCodecs / MediaCodec),
//! local input capture (DOM / Android events), clipboard access.
//!
//! The shell talks to `Client` through commands and receives `ClientEvent`s;
//! during a session it exchanges raw decoded-frame notifications and input
//! events through the `SessionIo` handle — designed so no protocol type leaks
//! into UI code.

pub mod client;
pub mod pairing;
pub mod session;

pub use client::{Client, ClientCommand, ClientConfig, ClientEvent, ComputerView};
pub use session::{CursorOut, SessionControl, SessionIo, SessionStats, VideoFrameOut};

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("svc: {0}")]
    Svc(#[from] stream_svc::SvcError),
    #[error("crypto: {0}")]
    Crypto(#[from] stream_crypto::CryptoError),
    #[error("pairing: {0}")]
    Pairing(#[from] stream_pairing::PairingError),
    #[error("transport: {0}")]
    Transport(#[from] stream_transport::TransportError),
    #[error("protocol: {0}")]
    Protocol(#[from] stream_protocol::ProtocolError),
    #[error("{0}")]
    Other(String),
}
pub type Result<T> = std::result::Result<T, ClientError>;
