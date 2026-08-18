//! Video packets (datagrams), acknowledgements, and codec configuration.
//!
//! Everything on the Video channel carries a one-byte discriminator:
//! `VC_PACKET` (1) followed by a binary `VideoPacket`, or `VC_CONTROL` (0)
//! followed by CBOR `VideoControl`. Use `wrap_packet` / `wrap_control` /
//! `unwrap_video` — packets and control share the channel because config must
//! precede the frames that need it.

use crate::codec::VideoCodec;
use crate::wire::{Reader, Writer};
use crate::{EventId, FrameId, ProtocolError, Result};
use bytes::Bytes;
use serde::{Deserialize, Serialize};

pub const PACKET_HEADER_LEN: usize = 22;

/// Video-channel discriminator bytes.
pub const VC_CONTROL: u8 = 0;
pub const VC_PACKET: u8 = 1;

/// A parsed message from the Video channel.
pub enum VideoMessage {
    Packet(VideoPacket),
    Control(VideoControl),
}

pub fn wrap_packet(p: &VideoPacket) -> Bytes {
    let e = p.encode();
    let mut v = Vec::with_capacity(1 + e.len());
    v.push(VC_PACKET);
    v.extend_from_slice(&e);
    Bytes::from(v)
}

pub fn wrap_control(c: &VideoControl) -> Bytes {
    let e = crate::to_cbor(c);
    let mut v = Vec::with_capacity(1 + e.len());
    v.push(VC_CONTROL);
    v.extend_from_slice(&e);
    Bytes::from(v)
}

pub fn unwrap_video(b: Bytes) -> Result<VideoMessage> {
    if b.is_empty() {
        return Err(ProtocolError::Short);
    }
    match b[0] {
        VC_PACKET => Ok(VideoMessage::Packet(VideoPacket::decode(b.slice(1..))?)),
        VC_CONTROL => Ok(VideoMessage::Control(crate::from_cbor(&b[1..])?)),
        t => Err(ProtocolError::UnknownType(t)),
    }
}

/// Per-frame flags.
pub mod flags {
    pub const KEYFRAME: u8 = 1 << 0;
    /// Frame is not used as a reference; may be dropped without corrupting later frames.
    pub const DISCARDABLE: u8 = 1 << 1;
    pub const HAS_ECHO: u8 = 1 << 2;
    /// Frame carries intra-refresh slices (partial recovery).
    pub const INTRA_REFRESH: u8 = 1 << 3;
    /// Frame is a long-term reference / repair frame that references only acked LTRs.
    pub const LONG_TERM_REF: u8 = 1 << 4;
    /// Frame is a small localized repair (only changed region re-encoded as intra).
    pub const REPAIR: u8 = 1 << 5;
}

/// One packet of an encoded frame. A frame is split into `count` packets that
/// each fit a QUIC datagram. Header is fixed 22 bytes.
#[derive(Debug, Clone, PartialEq)]
pub struct VideoPacket {
    pub frame_id: FrameId,
    pub index: u16,
    pub count: u16,
    pub flags: u8,
    pub codec: VideoCodec,
    /// Most recent input event whose effect is (approximately) reflected in this frame.
    pub echo: EventId,
    /// Host monotonic capture timestamp, µs, wrapping u32.
    pub capture_ts_us: u32,
    pub width: u16,
    pub height: u16,
    pub payload: Bytes,
}

impl VideoPacket {
    pub fn encode(&self) -> Bytes {
        let mut w = Writer::with_capacity(PACKET_HEADER_LEN + self.payload.len());
        w.u32(self.frame_id.0)
            .u16(self.index)
            .u16(self.count)
            .u8(self.flags)
            .u8(self.codec as u8)
            .u32(self.echo.0)
            .u32(self.capture_ts_us)
            .u16(self.width)
            .u16(self.height)
            .bytes(&self.payload);
        w.finish()
    }
    pub fn decode(b: Bytes) -> Result<Self> {
        let mut r = Reader::new(&b);
        let frame_id = FrameId(r.u32()?);
        let index = r.u16()?;
        let count = r.u16()?;
        let flags = r.u8()?;
        let codec = VideoCodec::from_u8(r.u8()?).ok_or(ProtocolError::Invalid("codec"))?;
        let echo = EventId(r.u32()?);
        let capture_ts_us = r.u32()?;
        let width = r.u16()?;
        let height = r.u16()?;
        if count == 0 || index >= count {
            return Err(ProtocolError::Invalid("packet index"));
        }
        let payload = b.slice(PACKET_HEADER_LEN..);
        Ok(Self { frame_id, index, count, flags, codec, echo, capture_ts_us, width, height, payload })
    }
    pub fn is_keyframe(&self) -> bool {
        self.flags & flags::KEYFRAME != 0
    }
}

/// Codec parameter sets etc. Sent reliably on the video stream before the
/// first frame that needs them and whenever they change.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CodecConfig {
    pub codec: VideoCodec,
    pub width: u16,
    pub height: u16,
    /// Codec-specific out-of-band config (H.264: avcC record; H.265: hvcC; AV1: av1C).
    #[serde(with = "serde_bytes")]
    pub extradata: Vec<u8>,
    #[serde(default)]
    pub fps_target: u16,
    /// Frames are Annex-B (start codes) if true, else length-prefixed NALs.
    #[serde(default)]
    pub annex_b: bool,
}

/// Reliable messages on the video stream (host → client).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum VideoControl {
    Config(CodecConfig),
    /// Stream (re)started; client should flush its reassembly and decoder.
    Reset { first_frame: FrameId },
}

/// Client's consumption state for a frame.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AckStage {
    /// All packets arrived.
    Received = 1,
    /// Decoder accepted and produced output.
    Decoded = 2,
    /// Presented (or handed to the compositor at vsync).
    Presented = 3,
    /// Client dropped it (stale, incomplete, decoder refused).
    Dropped = 4,
}
impl AckStage {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::Received),
            2 => Some(Self::Decoded),
            3 => Some(Self::Presented),
            4 => Some(Self::Dropped),
            _ => None,
        }
    }
}

/// Client → host, on the Ack channel.
#[derive(Debug, Clone, PartialEq)]
pub enum AckMessage {
    Frame {
        frame_id: FrameId,
        stage: AckStage,
        client_ts_us: u32,
        /// Frames waiting for the decoder at the time of this ack.
        decode_queue: u8,
        /// Decode time of this frame in µs (Decoded/Presented), saturating.
        decode_us: u16,
        /// Echo carried by the frame (Presented only), so the host can close its own loop.
        echo: EventId,
    },
    /// Client cannot continue decoding from its current reference state.
    RepairRequest { last_good: FrameId, reason: RepairReason },
    /// Client confirms it holds this long-term reference frame.
    ReferenceAck { frame_id: FrameId },
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RepairReason {
    PacketLoss = 1,
    DecodeError = 2,
    DecoderReset = 3,
    Resume = 4,
}
impl RepairReason {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::PacketLoss),
            2 => Some(Self::DecodeError),
            3 => Some(Self::DecoderReset),
            4 => Some(Self::Resume),
            _ => None,
        }
    }
}

const A_FRAME: u8 = 1;
const A_REPAIR: u8 = 2;
const A_REF: u8 = 3;

impl AckMessage {
    pub fn encode(&self) -> Bytes {
        let mut w = Writer::with_capacity(20);
        match self {
            AckMessage::Frame { frame_id, stage, client_ts_us, decode_queue, decode_us, echo } => {
                w.u8(A_FRAME)
                    .u32(frame_id.0)
                    .u8(*stage as u8)
                    .u32(*client_ts_us)
                    .u8(*decode_queue)
                    .u16(*decode_us)
                    .u32(echo.0);
            }
            AckMessage::RepairRequest { last_good, reason } => {
                w.u8(A_REPAIR).u32(last_good.0).u8(*reason as u8);
            }
            AckMessage::ReferenceAck { frame_id } => {
                w.u8(A_REF).u32(frame_id.0);
            }
        }
        w.finish()
    }
    pub fn decode(b: &[u8]) -> Result<Self> {
        let mut r = Reader::new(b);
        Ok(match r.u8()? {
            A_FRAME => AckMessage::Frame {
                frame_id: FrameId(r.u32()?),
                stage: AckStage::from_u8(r.u8()?).ok_or(ProtocolError::Invalid("stage"))?,
                client_ts_us: r.u32()?,
                decode_queue: r.u8()?,
                decode_us: r.u16()?,
                echo: EventId(r.u32()?),
            },
            A_REPAIR => AckMessage::RepairRequest {
                last_good: FrameId(r.u32()?),
                reason: RepairReason::from_u8(r.u8()?).ok_or(ProtocolError::Invalid("reason"))?,
            },
            A_REF => AckMessage::ReferenceAck { frame_id: FrameId(r.u32()?) },
            t => return Err(ProtocolError::UnknownType(t)),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn packet_roundtrip() {
        let p = VideoPacket {
            frame_id: FrameId(7),
            index: 2,
            count: 5,
            flags: flags::KEYFRAME | flags::HAS_ECHO,
            codec: VideoCodec::H264,
            echo: EventId(48391),
            capture_ts_us: 123456,
            width: 2560,
            height: 1600,
            payload: Bytes::from_static(b"nal"),
        };
        let d = VideoPacket::decode(p.encode()).unwrap();
        assert_eq!(p, d);
        assert!(d.is_keyframe());
    }
    #[test]
    fn bad_index_rejected() {
        let mut p = VideoPacket {
            frame_id: FrameId(1),
            index: 5,
            count: 5,
            flags: 0,
            codec: VideoCodec::H264,
            echo: EventId(0),
            capture_ts_us: 0,
            width: 1,
            height: 1,
            payload: Bytes::new(),
        };
        assert!(VideoPacket::decode(p.encode()).is_err());
        p.index = 4;
        assert!(VideoPacket::decode(p.encode()).is_ok());
    }
    #[test]
    fn ack_roundtrip() {
        for a in [
            AckMessage::Frame { frame_id: FrameId(9), stage: AckStage::Presented, client_ts_us: 5, decode_queue: 1, decode_us: 2400, echo: EventId(3) },
            AckMessage::RepairRequest { last_good: FrameId(3), reason: RepairReason::PacketLoss },
            AckMessage::ReferenceAck { frame_id: FrameId(11) },
        ] {
            assert_eq!(AckMessage::decode(&a.encode()).unwrap(), a);
        }
    }
}
