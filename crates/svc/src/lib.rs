//! Client library for the Stream control plane (`services/api`): typed REST
//! calls with `DeviceAuth` headers, the presence/pairing WebSockets, and the
//! JSON wire types shared with the service. Used by hostcore and clientcore.

pub mod types;
pub mod client;
pub mod presence;

pub use client::ApiClient;
pub use types::*;

#[derive(Debug, thiserror::Error)]
pub enum SvcError {
    #[error("http: {0}")]
    Http(#[from] reqwest::Error),
    #[error("ws: {0}")]
    Ws(#[from] tokio_tungstenite::tungstenite::Error),
    #[error("api {status}: {code} {message}")]
    Api { status: u16, code: String, message: String },
    #[error("decode: {0}")]
    Decode(String),
    #[error("closed")]
    Closed,
}
pub type Result<T> = std::result::Result<T, SvcError>;
