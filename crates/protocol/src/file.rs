//! File transfer. One bidi QUIC stream per transfer; QUIC flow control provides
//! backpressure independently of every other channel. Messages are CBOR framed.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum FileMessage {
    /// Offer to send a file. Receiver replies Accept{offset} or Reject.
    Offer { transfer_id: u64, name: String, size: u64, #[serde(with = "serde_bytes")] blake3: Vec<u8> },
    /// Accept from `offset` (resume support).
    Accept { transfer_id: u64, offset: u64 },
    Reject { transfer_id: u64, reason: String },
    /// Raw data follows in the stream body until `len` bytes are consumed.
    Chunk { transfer_id: u64, offset: u64, len: u32 },
    Done { transfer_id: u64 },
    Cancel { transfer_id: u64 },
    /// Request a file from the remote (download).
    Request { transfer_id: u64, path: String, offset: u64 },
}
