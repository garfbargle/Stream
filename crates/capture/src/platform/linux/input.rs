//! Input injection, over whichever mechanism this desktop actually offers.
//!
//! Three backends, tried in this order:
//!
//! 1. **The RemoteDesktop portal.** The only way to inject into a Wayland
//!    session without root, and it shares its consent and its session with
//!    capture (`portal.rs`). Codes are evdev, which is exactly what the wire
//!    protocol's HID usages convert to.
//! 2. **XTest**, when there is an X11 display and no portal input. Codes are
//!    X keycodes, which are evdev codes plus 8.
//! 3. **uinput**, a virtual kernel device. Works anywhere — including with no
//!    desktop at all — but needs write access to `/dev/uinput`, so it is last.
//!
//! Which one is live is decided once, on the first event, and reported through
//! `permission_granted()` so the host UI can tell the user what to fix rather
//! than silently dropping their keystrokes.
//!
//! Nothing here blocks. The portal path posts onto the portal thread's queue;
//! XTest and uinput are local syscalls. `Injector::inject` sits on the
//! session's input path and must never wait on anything (docs/streaming.md).

use parking_lot::Mutex;
use std::sync::Arc;

use ashpd::desktop::remote_desktop::Axis;
use stream_input::hid;
use stream_input::PressedState;
use stream_protocol::input::{InputEvent, MouseButton, TouchPhase};

use super::portal::{portal, InputCmd, Portal, SessionInfo};
use super::uinput::UinputDevice;
use super::x11;
use crate::{CaptureError, Result, Target};

/// evdev button codes (`linux/input-event-codes.h`).
mod btn {
    pub const LEFT: i32 = 0x110;
    pub const RIGHT: i32 = 0x111;
    pub const MIDDLE: i32 = 0x112;
    pub const SIDE: i32 = 0x113;
    pub const EXTRA: i32 = 0x114;
}

fn evdev_button(b: MouseButton) -> i32 {
    match b {
        MouseButton::Left => btn::LEFT,
        MouseButton::Right => btn::RIGHT,
        MouseButton::Middle => btn::MIDDLE,
        MouseButton::Back => btn::SIDE,
        MouseButton::Forward => btn::EXTRA,
    }
}

/// X11 button numbers, which are not evdev codes: 4/5 and 6/7 are the scroll
/// wheel, and the side buttons sit above them.
fn x11_button(b: MouseButton) -> u8 {
    match b {
        MouseButton::Left => 1,
        MouseButton::Middle => 2,
        MouseButton::Right => 3,
        MouseButton::Back => 8,
        MouseButton::Forward => 9,
    }
}

enum Backend {
    Portal { portal: Arc<Portal>, info: Arc<SessionInfo> },
    // Boxed: an X11 connection is far larger than the other variants, and
    // this enum is stored inline in the injector.
    XTest(Box<x11::XTest>),
    Uinput(UinputDevice),
    /// Nothing worked; the reason is kept so the UI can show it.
    None(String),
}

pub struct LinuxInjector {
    state: Mutex<State>,
}

struct State {
    pressed: PressedState,
    backend: Option<Backend>,
    /// Last absolute pointer position in stream pixels, so relative motion and
    /// drags have somewhere to start from on the backends that need it.
    cursor: (f64, f64),
    /// Accumulated fractional scroll, in 1/120 detent units, so slow trackpad
    /// scrolling is not rounded away to nothing.
    scroll_residual: (i32, i32),
}

impl LinuxInjector {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(State {
                pressed: PressedState::new(),
                backend: None,
                cursor: (0.0, 0.0),
                scroll_residual: (0, 0),
            }),
        }
    }
}

/// Pick a backend. Called once, lazily, because the portal session may not
/// exist yet when the injector is constructed.
fn choose_backend() -> Backend {
    let p = portal();
    match p.ensure() {
        Ok(info) if info.input_via_portal => return Backend::Portal { portal: p, info },
        Ok(_) => tracing::info!("portal session grants no input devices; trying XTest, then uinput"),
        Err(e) => tracing::info!("no portal session for input ({e}); trying XTest, then uinput"),
    }
    match x11::XTest::open() {
        Ok(x) => return Backend::XTest(Box::new(x)),
        Err(e) => tracing::debug!("XTest unavailable: {e}"),
    }
    match UinputDevice::open() {
        Ok(u) => Backend::Uinput(u),
        Err(e) => Backend::None(format!(
            "no input backend: the portal granted no devices, there is no X11 display, and /dev/uinput is unusable ({e})"
        )),
    }
}

/// Normalized (0..=65535) → a fraction of the surface.
fn norm(v: u16) -> f64 {
    v as f64 / 65535.0
}

impl crate::Injector for LinuxInjector {
    fn inject(&self, ev: &InputEvent, target: Target) -> Result<()> {
        let mut guard = self.state.lock();
        // Split the borrow so the backend and the cursor/scroll state can be
        // held mutably at the same time.
        let State { pressed, backend, cursor, scroll_residual } = &mut *guard;
        pressed.observe(ev);
        if backend.is_none() {
            *backend = Some(choose_backend());
        }
        match backend.as_mut().expect("backend just set") {
            Backend::Portal { portal, info } => {
                let stream = info.streams.first();
                let node = stream.map(|s| s.node_id).unwrap_or(0);
                let (sw, sh) = stream.map(|s| (s.width.max(1) as f64, s.height.max(1) as f64)).unwrap_or((1.0, 1.0));
                // Only send what the portal actually granted. A compositor may
                // hand over the pointer but not the keyboard, and posting keys
                // it will discard would look like a dropped keystroke.
                let granted = Granted { keyboard: info.keyboard, pointer: info.pointer, touch: info.touch };
                inject_portal(portal, node, sw, sh, ev, cursor, scroll_residual, granted)
            }
            Backend::XTest(x) => inject_xtest(x, ev, target),
            Backend::Uinput(u) => inject_uinput(u, ev, cursor, scroll_residual),
            Backend::None(why) => Err(CaptureError::Permission(super::leak_static(why.clone()))),
        }
    }

    fn permission_granted(&self) -> bool {
        let mut st = self.state.lock();
        if st.backend.is_none() {
            st.backend = Some(choose_backend());
        }
        !matches!(st.backend, Some(Backend::None(_)))
    }

    fn request_permission(&self) {
        // The portal *is* the permission prompt: starting the session raises
        // the consent dialog and, once granted, persists a restore token.
        let mut st = self.state.lock();
        st.backend = Some(choose_backend());
    }
}

/// Which device classes the portal handed us for this session.
#[derive(Debug, Clone, Copy)]
struct Granted {
    keyboard: bool,
    pointer: bool,
    touch: bool,
}

#[allow(clippy::too_many_arguments)]
fn inject_portal(
    p: &Arc<Portal>,
    node: u32,
    sw: f64,
    sh: f64,
    ev: &InputEvent,
    cursor: &mut (f64, f64),
    residual: &mut (i32, i32),
    granted: Granted,
) -> Result<()> {
    let needs = match ev {
        InputEvent::Key { .. } | InputEvent::Text { .. } => granted.keyboard,
        InputEvent::Touch { .. } => granted.touch,
        InputEvent::ReleaseAll => true,
        _ => granted.pointer,
    };
    if !needs {
        return Err(CaptureError::Permission("the portal session did not grant this input device"));
    }
    match ev {
        InputEvent::MouseMove { x, y } => {
            let (px, py) = (norm(*x) * sw, norm(*y) * sh);
            *cursor = (px, py);
            p.post_input(InputCmd::MotionAbs { node_id: node, x: px, y: py });
        }
        InputEvent::MouseRel { dx, dy } => {
            cursor.0 = (cursor.0 + *dx as f64).clamp(0.0, sw - 1.0);
            cursor.1 = (cursor.1 + *dy as f64).clamp(0.0, sh - 1.0);
            p.post_input(InputCmd::MotionRel { dx: *dx as f64, dy: *dy as f64 });
        }
        InputEvent::MouseButton { button, down } => {
            p.post_input(InputCmd::Button { button: evdev_button(*button), down: *down });
        }
        InputEvent::Wheel { dx, dy, precise } => {
            if *precise {
                // Pixel scrolling maps to the continuous axis as-is.
                p.post_input(InputCmd::Axis { dx: -*dx as f64, dy: -*dy as f64 });
            } else {
                let (sx, sy) = detents(*dx, *dy, residual);
                // Protocol is positive-up/left; evdev discrete axes are
                // positive-down/right.
                if sy != 0 {
                    p.post_input(InputCmd::AxisDiscrete { axis: Axis::Vertical, steps: -sy });
                }
                if sx != 0 {
                    p.post_input(InputCmd::AxisDiscrete { axis: Axis::Horizontal, steps: -sx });
                }
            }
        }
        InputEvent::Key { code, down, .. } => {
            let Some(evdev) = hid::to_evdev(*code) else { return Ok(()) };
            p.post_input(InputCmd::Key { keycode: evdev as i32, down: *down });
        }
        InputEvent::Text { text } => {
            // The portal has no text call, but it does take keysyms, and X
            // keysyms encode any Unicode scalar as `0x01000000 + codepoint`.
            // That is the honest route for IME and dead-key output: a keycode
            // would be a guess about the remote layout.
            for ch in text.chars() {
                let keysym = super::keysym_for_char(ch) as i32;
                p.post_input(InputCmd::Keysym { keysym, down: true });
                p.post_input(InputCmd::Keysym { keysym, down: false });
            }
        }
        InputEvent::Touch { id, phase, x, y, .. } => {
            let (px, py) = (norm(*x) * sw, norm(*y) * sh);
            match phase {
                TouchPhase::Down => p.post_input(InputCmd::TouchDown { node_id: node, slot: *id as u32, x: px, y: py }),
                TouchPhase::Move => p.post_input(InputCmd::TouchMotion { node_id: node, slot: *id as u32, x: px, y: py }),
                TouchPhase::Up | TouchPhase::Cancel => p.post_input(InputCmd::TouchUp { slot: *id as u32 }),
            }
        }
        InputEvent::ReleaseAll => {}
    }
    Ok(())
}

/// Whole detents out of 1/120-unit deltas, carrying the remainder so slow
/// scrolling eventually moves rather than rounding to zero forever.
fn detents(dx: i16, dy: i16, residual: &mut (i32, i32)) -> (i32, i32) {
    residual.0 += dx as i32;
    residual.1 += dy as i32;
    let sx = residual.0 / 120;
    let sy = residual.1 / 120;
    residual.0 -= sx * 120;
    residual.1 -= sy * 120;
    (sx, sy)
}

fn inject_xtest(x: &mut x11::XTest, ev: &InputEvent, target: Target) -> Result<()> {
    let (ox, oy, w, h) = x.target_bounds(target)?;
    match ev {
        InputEvent::MouseMove { x: mx, y: my } => {
            let px = ox + (norm(*mx) * w as f64) as i32;
            let py = oy + (norm(*my) * h as f64) as i32;
            x.motion_absolute(px, py)
        }
        InputEvent::MouseRel { dx, dy } => x.motion_relative(*dx as i32, *dy as i32),
        InputEvent::MouseButton { button, down } => x.button(x11_button(*button), *down),
        InputEvent::Wheel { dx, dy, precise } => {
            let (sx, sy) = if *precise {
                // XTest has no pixel scrolling; approximate with detents.
                ((*dx as i32) / 40, (*dy as i32) / 40)
            } else {
                ((*dx as i32) / 120, (*dy as i32) / 120)
            };
            for _ in 0..sy.abs() {
                x.click(if sy > 0 { 4 } else { 5 })?;
            }
            for _ in 0..sx.abs() {
                x.click(if sx > 0 { 6 } else { 7 })?;
            }
            Ok(())
        }
        InputEvent::Key { code, down, .. } => {
            let Some(evdev) = hid::to_evdev(*code) else { return Ok(()) };
            // X keycodes are evdev codes offset by 8.
            x.key(evdev as u8 + 8, *down)
        }
        InputEvent::Text { text } => x.text(text),
        InputEvent::Touch { phase, x: tx, y: ty, .. } => {
            // X11 has no injectable touch device; map direct touch to the
            // pointer, as the macOS backend does.
            let px = ox + (norm(*tx) * w as f64) as i32;
            let py = oy + (norm(*ty) * h as f64) as i32;
            x.motion_absolute(px, py)?;
            match phase {
                TouchPhase::Down => x.button(1, true),
                TouchPhase::Up | TouchPhase::Cancel => x.button(1, false),
                TouchPhase::Move => Ok(()),
            }
        }
        InputEvent::ReleaseAll => Ok(()),
    }
}

fn inject_uinput(u: &mut UinputDevice, ev: &InputEvent, cursor: &mut (f64, f64), residual: &mut (i32, i32)) -> Result<()> {
    match ev {
        InputEvent::MouseMove { x, y } => {
            // uinput's absolute axes are normalized to the same 0..=65535
            // range the protocol uses, so this needs no display geometry —
            // which is the point, since uinput is the backend for when there
            // is no display server to ask.
            *cursor = (*x as f64, *y as f64);
            u.motion_absolute(*x, *y)
        }
        InputEvent::MouseRel { dx, dy } => u.motion_relative(*dx as i32, *dy as i32),
        InputEvent::MouseButton { button, down } => u.button(evdev_button(*button) as u16, *down),
        InputEvent::Wheel { dx, dy, precise } => {
            if *precise {
                u.scroll_high_res(-(*dx as i32), -(*dy as i32))
            } else {
                let (sx, sy) = detents(*dx, *dy, residual);
                u.scroll(-sx, -sy)
            }
        }
        InputEvent::Key { code, down, .. } => {
            let Some(evdev) = hid::to_evdev(*code) else { return Ok(()) };
            u.key(evdev, *down)
        }
        // A virtual keyboard has no way to express arbitrary text: it can only
        // press keys, and the layout that turns those into characters lives in
        // the compositor. Reporting that plainly beats typing the wrong thing.
        InputEvent::Text { .. } => Err(CaptureError::Unsupported("text injection needs the portal or X11, not uinput")),
        InputEvent::Touch { phase, x, y, .. } => {
            u.motion_absolute(*x, *y)?;
            match phase {
                TouchPhase::Down => u.button(btn::LEFT as u16, true),
                TouchPhase::Up | TouchPhase::Cancel => u.button(btn::LEFT as u16, false),
                TouchPhase::Move => Ok(()),
            }
        }
        InputEvent::ReleaseAll => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slow_scrolling_eventually_moves() {
        // 1/120-unit deltas must not round away: thirty 4-unit nudges are a
        // full detent, and the remainder has to carry across calls.
        let mut residual = (0, 0);
        let mut total = 0;
        for _ in 0..30 {
            let (_, sy) = detents(0, 4, &mut residual);
            total += sy;
        }
        assert_eq!(total, 1, "30 nudges of 4/120 should make exactly one detent");
    }

    #[test]
    fn detents_carry_sign_and_remainder() {
        let mut residual = (0, 0);
        assert_eq!(detents(0, 130, &mut residual), (0, 1));
        assert_eq!(residual.1, 10, "remainder kept");
        assert_eq!(detents(0, 110, &mut residual), (0, 1), "remainder completes the next detent");
        let mut residual = (0, 0);
        assert_eq!(detents(0, -240, &mut residual), (0, -2));
    }

    #[test]
    fn buttons_map_to_distinct_codes() {
        let all = [MouseButton::Left, MouseButton::Right, MouseButton::Middle, MouseButton::Back, MouseButton::Forward];
        let mut evdev: Vec<i32> = all.iter().map(|b| evdev_button(*b)).collect();
        evdev.sort_unstable();
        evdev.dedup();
        assert_eq!(evdev.len(), all.len(), "evdev button codes collide");
        let mut x: Vec<u8> = all.iter().map(|b| x11_button(*b)).collect();
        x.sort_unstable();
        x.dedup();
        assert_eq!(x.len(), all.len(), "X11 button numbers collide");
        // X11 reserves 4..=7 for the scroll wheel; a real button must not land there.
        assert!(all.iter().all(|b| !(4..=7).contains(&x11_button(*b))), "a button collided with the scroll wheel");
    }
}
