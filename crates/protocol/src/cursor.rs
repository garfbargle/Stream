//! Cursor channel: position/visibility (binary, coalesced) and shapes (CBOR).
//! Lets the client render the pointer locally so pointer motion never waits
//! for a video frame, and lets the host skip encoding when only the cursor moved.

use crate::wire::{Reader, Writer};
use crate::{ProtocolError, Result};
use bytes::Bytes;
use serde::{Deserialize, Serialize};

const C_POS: u8 = 1;
const C_SHAPE: u8 = 2;

#[derive(Debug, Clone, PartialEq)]
pub enum CursorMessage {
    /// Position normalized to the streamed surface. `shape` refers to a
    /// previously sent `Shape.id`.
    Position { x: u16, y: u16, visible: bool, shape: u16 },
    Shape(CursorShape),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CursorShape {
    pub id: u16,
    pub width: u16,
    pub height: u16,
    pub hotspot_x: u16,
    pub hotspot_y: u16,
    /// Premultiplied RGBA8, row-major, `width*height*4` bytes.
    #[serde(with = "serde_bytes")]
    pub rgba: Vec<u8>,
}

impl CursorMessage {
    pub fn encode(&self) -> Bytes {
        match self {
            CursorMessage::Position { x, y, visible, shape } => {
                let mut w = Writer::with_capacity(8);
                w.u8(C_POS).u16(*x).u16(*y).u8(*visible as u8).u16(*shape);
                w.finish()
            }
            CursorMessage::Shape(s) => {
                let mut v = vec![C_SHAPE];
                v.extend(crate::to_cbor(s));
                Bytes::from(v)
            }
        }
    }
    pub fn decode(b: &[u8]) -> Result<Self> {
        let mut r = Reader::new(b);
        match r.u8()? {
            C_POS => Ok(CursorMessage::Position { x: r.u16()?, y: r.u16()?, visible: r.u8()? != 0, shape: r.u16()? }),
            C_SHAPE => Ok(CursorMessage::Shape(crate::from_cbor(r.rest())?)),
            t => Err(ProtocolError::UnknownType(t)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn roundtrip() {
        let p = CursorMessage::Position { x: 1, y: 2, visible: true, shape: 3 };
        assert_eq!(CursorMessage::decode(&p.encode()).unwrap(), p);
        let s = CursorMessage::Shape(CursorShape { id: 3, width: 1, height: 1, hotspot_x: 0, hotspot_y: 0, rgba: vec![0, 0, 0, 255] });
        assert_eq!(CursorMessage::decode(&s.encode()).unwrap(), s);
    }
}
