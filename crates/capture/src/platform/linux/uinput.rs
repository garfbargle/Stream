//! A virtual input device via `/dev/uinput`.
//!
//! The last-resort injection backend: it needs no display server at all, which
//! makes it the only option for a headless or kiosk host, but it needs write
//! access to `/dev/uinput`, which is not granted by default on any desktop
//! distribution. When it cannot open the node the error says so, and
//! `input.rs` surfaces that instead of dropping events silently.
//!
//! The device advertises a keyboard, a mouse and an absolute pointer at once.
//! Absolute coordinates use the protocol's own 0..=65535 range as the axis
//! range, so no display geometry is needed to place the pointer — which is the
//! whole point of this backend.

use std::fs::OpenOptions;
use std::os::fd::OwnedFd;

use input_linux::sys as isys;
use input_linux::{
    AbsoluteAxis, AbsoluteInfo, AbsoluteInfoSetup, EventKind, InputId, Key, RelativeAxis, UInputHandle,
};

use crate::{CaptureError, Result};

/// Matches the protocol's normalized pointer range, so `MouseMove` values pass
/// straight through.
const ABS_MAX: i32 = 65535;

pub struct UinputDevice {
    handle: UInputHandle<OwnedFd>,
}

impl UinputDevice {
    pub fn open() -> Result<Self> {
        let file = OpenOptions::new()
            .write(true)
            .open("/dev/uinput")
            .map_err(|e| CaptureError::Platform(format!("/dev/uinput: {e}")))?;
        let handle = UInputHandle::new(OwnedFd::from(file));

        let io = |e: std::io::Error| CaptureError::Platform(format!("uinput setup: {e}"));
        handle.set_evbit(EventKind::Key).map_err(io)?;
        handle.set_evbit(EventKind::Relative).map_err(io)?;
        handle.set_evbit(EventKind::Absolute).map_err(io)?;
        handle.set_evbit(EventKind::Synchronize).map_err(io)?;

        // Every key the evdev tables can produce, plus the mouse buttons.
        for code in 1u16..=0x2ff {
            if let Ok(key) = Key::from_code(code) {
                let _ = handle.set_keybit(key);
            }
        }
        for axis in [RelativeAxis::X, RelativeAxis::Y, RelativeAxis::Wheel, RelativeAxis::HorizontalWheel] {
            handle.set_relbit(axis).map_err(io)?;
        }
        for axis in [AbsoluteAxis::X, AbsoluteAxis::Y] {
            handle.set_absbit(axis).map_err(io)?;
        }

        let abs = |axis| AbsoluteInfoSetup {
            axis,
            info: AbsoluteInfo { value: 0, minimum: 0, maximum: ABS_MAX, fuzz: 0, flat: 0, resolution: 0 },
        };
        handle
            .create(
                &InputId { bustype: 0x03 /* BUS_USB */, vendor: 0x1d6b, product: 0x0001, version: 1 },
                b"Stream virtual input",
                0,
                &[abs(AbsoluteAxis::X), abs(AbsoluteAxis::Y)],
            )
            .map_err(io)?;

        Ok(Self { handle })
    }

    fn emit(&self, events: &[(u16, u16, i32)]) -> Result<()> {
        let mut raw: Vec<isys::input_event> = Vec::with_capacity(events.len() + 1);
        for &(kind, code, value) in events {
            raw.push(event(kind, code, value));
        }
        // One report per logical event: evdev consumers act on SYN_REPORT, so
        // batching a press and its release into one report would lose the
        // press entirely.
        raw.push(event(isys::EV_SYN as u16, isys::SYN_REPORT as u16, 0));
        self.handle
            .write(&raw)
            .map(|_| ())
            .map_err(|e| CaptureError::Platform(format!("uinput write: {e}")))
    }

    pub fn key(&mut self, evdev_code: u16, down: bool) -> Result<()> {
        self.emit(&[(isys::EV_KEY as u16, evdev_code, down as i32)])
    }

    pub fn button(&mut self, evdev_code: u16, down: bool) -> Result<()> {
        self.emit(&[(isys::EV_KEY as u16, evdev_code, down as i32)])
    }

    pub fn motion_absolute(&mut self, x: u16, y: u16) -> Result<()> {
        self.emit(&[
            (isys::EV_ABS as u16, isys::ABS_X as u16, x as i32),
            (isys::EV_ABS as u16, isys::ABS_Y as u16, y as i32),
        ])
    }

    pub fn motion_relative(&mut self, dx: i32, dy: i32) -> Result<()> {
        let mut evs = vec![];
        if dx != 0 {
            evs.push((isys::EV_REL as u16, isys::REL_X as u16, dx));
        }
        if dy != 0 {
            evs.push((isys::EV_REL as u16, isys::REL_Y as u16, dy));
        }
        if evs.is_empty() {
            return Ok(());
        }
        self.emit(&evs)
    }

    /// Detented scroll, in whole steps.
    pub fn scroll(&mut self, dx: i32, dy: i32) -> Result<()> {
        let mut evs = vec![];
        if dy != 0 {
            evs.push((isys::EV_REL as u16, isys::REL_WHEEL as u16, dy));
        }
        if dx != 0 {
            evs.push((isys::EV_REL as u16, isys::REL_HWHEEL as u16, dx));
        }
        if evs.is_empty() {
            return Ok(());
        }
        self.emit(&evs)
    }

    /// Pixel-precise scroll. The high-resolution axes are in 1/120 of a
    /// detent, which is exactly the protocol's unit — so trackpad scrolling
    /// survives the trip without being quantised.
    pub fn scroll_high_res(&mut self, dx: i32, dy: i32) -> Result<()> {
        let mut evs = vec![];
        if dy != 0 {
            evs.push((isys::EV_REL as u16, isys::REL_WHEEL_HI_RES as u16, dy));
        }
        if dx != 0 {
            evs.push((isys::EV_REL as u16, isys::REL_HWHEEL_HI_RES as u16, dx));
        }
        if evs.is_empty() {
            return Ok(());
        }
        self.emit(&evs)
    }
}

fn event(kind: u16, code: u16, value: i32) -> isys::input_event {
    // The kernel fills the timestamp for uinput writes, so a zero time is
    // correct here rather than merely convenient.
    isys::input_event {
        time: isys::timeval { tv_sec: 0, tv_usec: 0 },
        type_: kind,
        code,
        value,
    }
}
