//! Transport: QUIC links with independent per-channel streams/datagrams,
//! class-specific queues, E2E channel encryption, relay attach, and direct
//! hole punching. See `docs/architecture.md` § Channels.

pub mod direct;
pub mod endpoint;
pub mod link;
pub mod queue;
pub mod relay;
pub mod stun;

pub mod adopt;

pub use adopt::{adopt_by_first_message, LinkCandidate};
pub use direct::{Candidates, PunchRole};
pub use stun::{Mapping, Reflexive};
pub use link::{ExtraStream, FrameReader, FrameWriter, Link, LinkStats};
pub use queue::{PushResult, QueueStats, SendQueue};

#[derive(Debug, thiserror::Error)]
pub enum TransportError {
    #[error("connection closed")]
    Closed,
    #[error("queue full")]
    Full,
    #[error("timeout")]
    Timeout,
    #[error("no candidates")]
    NoCandidates,
    #[error("rejected: {0}")]
    Rejected(String),
    #[error("protocol: {0}")]
    Protocol(&'static str),
    #[error("tls: {0}")]
    Tls(String),
    #[error("crypto: {0}")]
    Crypto(#[from] stream_crypto::CryptoError),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("quic connect: {0}")]
    Connect(#[from] quinn::ConnectError),
    #[error("quic connection: {0}")]
    Connection(#[from] quinn::ConnectionError),
    #[error("quic write: {0}")]
    Write(#[from] quinn::WriteError),
    #[error("quic read: {0}")]
    Read(#[from] quinn::ReadError),
    #[error("quic read exact: {0}")]
    ReadExact(#[from] quinn::ReadExactError),
    #[error("quic closed stream: {0}")]
    ClosedStream(#[from] quinn::ClosedStream),
}

pub type Result<T> = std::result::Result<T, TransportError>;
