//! Wire protocol: versions, channels, message types.
//!
//! Hot paths (input, video, audio, cursor, acks) use fixed binary encodings
//! (`wire` module). Everything else is CBOR (`control`, `clipboard`,
//! `diagnostics`). CBOR structs ignore unknown fields, so newer peers may add
//! fields freely; every struct also carries `#[serde(default)]` on optional
//! members so older peers may omit them.

pub mod channel;
pub mod control;
pub mod wire;
pub mod input;
pub mod video;
pub mod audio;
pub mod cursor;
pub mod clipboard;
pub mod diagnostics;
pub mod file;
pub mod ids;
pub mod codec;

pub use channel::ChannelId;
pub use ids::*;

/// Current protocol version spoken by this build.
pub const PROTOCOL_VERSION: u16 = 1;
/// Oldest peer version this build will talk to.
pub const MIN_PROTOCOL_VERSION: u16 = 1;

/// Application-level protocol identifier used for QUIC ALPN.
pub const ALPN_DIRECT: &[u8] = b"stream/1";
pub const ALPN_RELAY: &[u8] = b"stream-relay/1";

#[derive(Debug, thiserror::Error)]
pub enum ProtocolError {
    #[error("buffer too short")]
    Short,
    #[error("unknown message type {0}")]
    UnknownType(u8),
    #[error("invalid field: {0}")]
    Invalid(&'static str),
    #[error("cbor: {0}")]
    Cbor(String),
    #[error("version {0} not supported (min {1}, max {2})")]
    Version(u16, u16, u16),
}

pub type Result<T> = std::result::Result<T, ProtocolError>;

/// Encode any CBOR message.
pub fn to_cbor<T: serde::Serialize>(v: &T) -> Vec<u8> {
    let mut out = Vec::with_capacity(128);
    ciborium::into_writer(v, &mut out).expect("cbor encode cannot fail for in-memory writer");
    out
}

/// Decode any CBOR message.
pub fn from_cbor<T: serde::de::DeserializeOwned>(b: &[u8]) -> Result<T> {
    ciborium::from_reader(b).map_err(|e| ProtocolError::Cbor(e.to_string()))
}

/// Pick the highest version both sides support.
pub fn negotiate_version(peer_min: u16, peer_max: u16) -> Result<u16> {
    let lo = peer_min.max(MIN_PROTOCOL_VERSION);
    let hi = peer_max.min(PROTOCOL_VERSION);
    if lo > hi {
        return Err(ProtocolError::Version(peer_max, MIN_PROTOCOL_VERSION, PROTOCOL_VERSION));
    }
    Ok(hi)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn version_negotiation() {
        assert_eq!(negotiate_version(1, 1).unwrap(), 1);
        assert_eq!(negotiate_version(1, 9).unwrap(), PROTOCOL_VERSION);
        assert!(negotiate_version(5, 9).is_err());
    }
}
