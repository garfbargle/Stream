//! Input events. Fixed binary encoding, one message per event.
//!
//! Pointer positions are *normalized* to the streamed surface (0..=65535 on
//! each axis) so the client never needs to know host pixel geometry; the host
//! maps them into the target surface's host coordinates (see `stream-input`).
//! Keys are USB HID usage codes (keyboard/keypad page 0x07) — scan-code
//! semantics independent of layout. `Text` carries committed Unicode for
//! IME / dead-key input.

use crate::wire::{Reader, Writer};
use crate::{EventId, ProtocolError, Result};
use bytes::Bytes;
use serde::{Deserialize, Serialize};

pub const NORM_MAX: u16 = u16::MAX;

/// Modifier bitfield. Meta = Command on macOS / Windows key / Super.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct Modifiers(pub u8);
impl Modifiers {
    pub const SHIFT: u8 = 1 << 0;
    pub const CTRL: u8 = 1 << 1;
    pub const ALT: u8 = 1 << 2;
    pub const META: u8 = 1 << 3;
    pub const CAPS: u8 = 1 << 4;
    pub const NUM: u8 = 1 << 5;
    pub const RIGHT_SIDE: u8 = 1 << 6; // the key itself is a right-side modifier
    pub const NONE: Modifiers = Modifiers(0);

    pub fn has(self, m: u8) -> bool {
        self.0 & m != 0
    }
    pub fn with(self, m: u8) -> Self {
        Self(self.0 | m)
    }
    pub fn without(self, m: u8) -> Self {
        Self(self.0 & !m)
    }
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MouseButton {
    Left = 0,
    Right = 1,
    Middle = 2,
    Back = 3,
    Forward = 4,
}
impl MouseButton {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Left),
            1 => Some(Self::Right),
            2 => Some(Self::Middle),
            3 => Some(Self::Back),
            4 => Some(Self::Forward),
            _ => None,
        }
    }
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TouchPhase {
    Down = 0,
    Move = 1,
    Up = 2,
    Cancel = 3,
}
impl TouchPhase {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Down),
            1 => Some(Self::Move),
            2 => Some(Self::Up),
            3 => Some(Self::Cancel),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum InputEvent {
    /// Absolute pointer position, normalized to the session surface.
    MouseMove { x: u16, y: u16 },
    /// Relative pointer motion in remote pixels (pointer-captured mode).
    MouseRel { dx: i16, dy: i16 },
    MouseButton { button: MouseButton, down: bool },
    /// Scroll deltas in 1/120 "detent" units (positive = up / left). `precise`
    /// marks trackpad-style pixel scrolling.
    Wheel { dx: i16, dy: i16, precise: bool },
    /// Physical key. `code` = USB HID usage. `mods` = modifier state *after* the event.
    Key { code: u16, down: bool, repeat: bool, mods: Modifiers },
    /// Committed text (IME, dead keys, software keyboards).
    Text { text: String },
    Touch { id: u8, phase: TouchPhase, x: u16, y: u16, pressure: u8 },
    /// Client asks host to release every pressed key/button (focus lost, disconnect).
    ReleaseAll,
}

const T_MOUSE_MOVE: u8 = 1;
const T_MOUSE_REL: u8 = 2;
const T_MOUSE_BUTTON: u8 = 3;
const T_WHEEL: u8 = 4;
const T_KEY: u8 = 5;
const T_TEXT: u8 = 6;
const T_TOUCH: u8 = 7;
const T_RELEASE_ALL: u8 = 8;

/// An input event with its monotonic id and client timestamp (µs, client clock).
#[derive(Debug, Clone, PartialEq)]
pub struct InputMessage {
    pub id: EventId,
    pub client_ts_us: u32,
    pub event: InputEvent,
}

impl InputMessage {
    pub fn encode(&self) -> Bytes {
        let mut w = Writer::with_capacity(24);
        w.u32(self.id.0).u32(self.client_ts_us);
        match &self.event {
            InputEvent::MouseMove { x, y } => {
                w.u8(T_MOUSE_MOVE).u16(*x).u16(*y);
            }
            InputEvent::MouseRel { dx, dy } => {
                w.u8(T_MOUSE_REL).i16(*dx).i16(*dy);
            }
            InputEvent::MouseButton { button, down } => {
                w.u8(T_MOUSE_BUTTON).u8(*button as u8).u8(*down as u8);
            }
            InputEvent::Wheel { dx, dy, precise } => {
                w.u8(T_WHEEL).i16(*dx).i16(*dy).u8(*precise as u8);
            }
            InputEvent::Key { code, down, repeat, mods } => {
                w.u8(T_KEY).u16(*code).u8(*down as u8).u8(*repeat as u8).u8(mods.0);
            }
            InputEvent::Text { text } => {
                w.u8(T_TEXT).str16(text);
            }
            InputEvent::Touch { id, phase, x, y, pressure } => {
                w.u8(T_TOUCH).u8(*id).u8(*phase as u8).u16(*x).u16(*y).u8(*pressure);
            }
            InputEvent::ReleaseAll => {
                w.u8(T_RELEASE_ALL);
            }
        }
        w.finish()
    }

    pub fn decode(b: &[u8]) -> Result<Self> {
        let mut r = Reader::new(b);
        let id = EventId(r.u32()?);
        let client_ts_us = r.u32()?;
        let event = match r.u8()? {
            T_MOUSE_MOVE => InputEvent::MouseMove { x: r.u16()?, y: r.u16()? },
            T_MOUSE_REL => InputEvent::MouseRel { dx: r.i16()?, dy: r.i16()? },
            T_MOUSE_BUTTON => InputEvent::MouseButton {
                button: MouseButton::from_u8(r.u8()?).ok_or(ProtocolError::Invalid("button"))?,
                down: r.u8()? != 0,
            },
            T_WHEEL => InputEvent::Wheel { dx: r.i16()?, dy: r.i16()?, precise: r.u8()? != 0 },
            T_KEY => InputEvent::Key {
                code: r.u16()?,
                down: r.u8()? != 0,
                repeat: r.u8()? != 0,
                mods: Modifiers(r.u8()?),
            },
            T_TEXT => InputEvent::Text { text: r.str16()?.to_owned() },
            T_TOUCH => InputEvent::Touch {
                id: r.u8()?,
                phase: TouchPhase::from_u8(r.u8()?).ok_or(ProtocolError::Invalid("phase"))?,
                x: r.u16()?,
                y: r.u16()?,
                pressure: r.u8()?,
            },
            T_RELEASE_ALL => InputEvent::ReleaseAll,
            t => return Err(ProtocolError::UnknownType(t)),
        };
        Ok(Self { id, client_ts_us, event })
    }

    /// Two consecutive events of these kinds may be merged (newest replaces older).
    pub fn is_coalescable(&self) -> bool {
        matches!(self.event, InputEvent::MouseMove { .. })
    }
    /// Relative motions add together when coalesced.
    pub fn is_additive(&self) -> bool {
        matches!(self.event, InputEvent::MouseRel { .. } | InputEvent::Wheel { .. })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn roundtrip_all() {
        let evs = vec![
            InputEvent::MouseMove { x: 1, y: 65535 },
            InputEvent::MouseRel { dx: -3, dy: 7 },
            InputEvent::MouseButton { button: MouseButton::Right, down: true },
            InputEvent::Wheel { dx: 0, dy: -240, precise: true },
            InputEvent::Key { code: 0x04, down: true, repeat: false, mods: Modifiers(Modifiers::CTRL | Modifiers::SHIFT) },
            InputEvent::Text { text: "héllo 👋".into() },
            InputEvent::Touch { id: 2, phase: TouchPhase::Move, x: 10, y: 20, pressure: 200 },
            InputEvent::ReleaseAll,
        ];
        for (i, e) in evs.into_iter().enumerate() {
            let m = InputMessage { id: EventId(i as u32), client_ts_us: 42, event: e };
            let d = InputMessage::decode(&m.encode()).unwrap();
            assert_eq!(m, d);
        }
    }
    #[test]
    fn short_buffer_errors() {
        assert!(matches!(InputMessage::decode(&[1, 2, 3]), Err(ProtocolError::Short)));
    }
}
