//! Audio packets (datagrams). Opus frames, 10–20 ms each.

use crate::codec::AudioCodec;
use crate::wire::{Reader, Writer};
use crate::{ProtocolError, Result};
use bytes::Bytes;
use serde::{Deserialize, Serialize};

pub const AUDIO_HEADER_LEN: usize = 10;

#[derive(Debug, Clone, PartialEq)]
pub struct AudioPacket {
    pub seq: u32,
    /// Sender monotonic timestamp, µs, wrapping u32.
    pub ts_us: u32,
    pub codec: AudioCodec,
    pub channels: u8,
    pub payload: Bytes,
}

impl AudioPacket {
    pub fn encode(&self) -> Bytes {
        let mut w = Writer::with_capacity(AUDIO_HEADER_LEN + self.payload.len());
        w.u32(self.seq).u32(self.ts_us).u8(self.codec as u8).u8(self.channels).bytes(&self.payload);
        w.finish()
    }
    pub fn decode(b: Bytes) -> Result<Self> {
        let mut r = Reader::new(&b);
        let seq = r.u32()?;
        let ts_us = r.u32()?;
        let codec = AudioCodec::from_u8(r.u8()?).ok_or(ProtocolError::Invalid("codec"))?;
        let channels = r.u8()?;
        Ok(Self { seq, ts_us, codec, channels, payload: b.slice(AUDIO_HEADER_LEN..) })
    }
}

/// Reliable audio control (on Control channel).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AudioConfig {
    pub codec: AudioCodec,
    pub sample_rate: u32,
    pub channels: u8,
    pub frame_ms: u8,
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn roundtrip() {
        let p = AudioPacket { seq: 3, ts_us: 9, codec: AudioCodec::Opus, channels: 2, payload: Bytes::from_static(b"op") };
        assert_eq!(AudioPacket::decode(p.encode()).unwrap(), p);
    }
}
