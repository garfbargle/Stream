//! Keyboard/mouse/touch injection through CGEvent.
//!
//! Coordinates arrive normalized (0..=65535) to the streamed surface; we map
//! them into the target's global bounds — display frame for a display session,
//! the window's current frame for a window/application session — so a remote
//! app session lands its clicks in the right place even as the window moves.

use crate::{CaptureError, Result, Target};
use objc2_core_graphics::{
    CGEvent, CGEventFlags, CGEventTapLocation, CGEventType, CGMouseButton, CGScrollEventUnit,
};
use objc2_core_foundation::CGPoint;
use parking_lot::Mutex;
use std::ffi::c_void;
use stream_input::hid;
use stream_input::PressedState;
use stream_protocol::input::{InputEvent, Modifiers, MouseButton};
use stream_protocol::SurfaceId;

pub struct CgInjector {
    state: Mutex<InjectState>,
}

struct InjectState {
    pressed: PressedState,
    /// Last absolute pointer position in global coordinates, so relative moves
    /// and drags have somewhere to start from.
    cursor: CGPoint,
    buttons_down: u8,
    mods: CGEventFlags,
}

impl Default for InjectState {
    fn default() -> Self {
        Self { pressed: PressedState::new(), cursor: current_cursor(), buttons_down: 0, mods: CGEventFlags(0) }
    }
}

impl CgInjector {
    pub fn new() -> Self {
        Self { state: Mutex::new(InjectState::default()) }
    }
}

impl crate::Injector for CgInjector {
    fn inject(&self, ev: &InputEvent, target: Target) -> Result<()> {
        let mut st = self.state.lock();
        st.pressed.observe(ev);
        match ev {
            InputEvent::MouseMove { x, y } => {
                let p = to_global(*x, *y, target)?;
                st.cursor = p;
                let ty = drag_type(st.buttons_down);
                post_mouse(ty, p, primary_button(st.buttons_down), st.mods);
            }
            InputEvent::MouseRel { dx, dy } => {
                let bounds = target_bounds(target)?;
                let p = CGPoint {
                    x: (st.cursor.x + *dx as f64).clamp(bounds.0, bounds.0 + bounds.2 - 1.0),
                    y: (st.cursor.y + *dy as f64).clamp(bounds.1, bounds.1 + bounds.3 - 1.0),
                };
                st.cursor = p;
                let ty = drag_type(st.buttons_down);
                post_mouse(ty, p, primary_button(st.buttons_down), st.mods);
            }
            InputEvent::MouseButton { button, down } => {
                let bit = 1u8 << (*button as u8);
                if *down {
                    st.buttons_down |= bit;
                } else {
                    st.buttons_down &= !bit;
                }
                let (ty, cg) = button_event(*button, *down);
                post_mouse(ty, st.cursor, cg, st.mods);
            }
            InputEvent::Wheel { dx, dy, precise } => {
                // Protocol units are 1/120 detents (or pixels when precise).
                let unit = if *precise { CGScrollEventUnit::Pixel } else { CGScrollEventUnit::Line };
                let (sx, sy) = if *precise { (*dx as i32, *dy as i32) } else { (*dx as i32 / 120, *dy as i32 / 120) };
                if sx != 0 || sy != 0 {
                    post_scroll(unit, sy, sx, st.mods);
                }
            }
            InputEvent::Key { code, down, .. } => {
                let Some(vk) = hid::to_macos_vk(*code) else {
                    return Ok(()); // unmapped key: ignore rather than mis-type
                };
                st.mods = flags_for(&st.pressed);
                post_key(vk, *down, st.mods);
            }
            InputEvent::Text { text } => {
                post_text(text);
            }
            InputEvent::Touch { phase, x, y, .. } => {
                // macOS has no public touch injection; map direct touch to the
                // pointer so touch clients remain usable (documented in
                // docs/platform-notes.md).
                let p = to_global(*x, *y, target)?;
                st.cursor = p;
                match phase {
                    stream_protocol::input::TouchPhase::Down => {
                        st.buttons_down |= 1;
                        post_mouse(CGEventType::LeftMouseDown, p, CGMouseButton::Left, st.mods);
                    }
                    stream_protocol::input::TouchPhase::Move => {
                        post_mouse(CGEventType::LeftMouseDragged, p, CGMouseButton::Left, st.mods);
                    }
                    stream_protocol::input::TouchPhase::Up | stream_protocol::input::TouchPhase::Cancel => {
                        st.buttons_down &= !1;
                        post_mouse(CGEventType::LeftMouseUp, p, CGMouseButton::Left, st.mods);
                    }
                }
            }
            InputEvent::ReleaseAll => {
                for r in st.pressed.release_all() {
                    match r {
                        InputEvent::Key { code, .. } => {
                            if let Some(vk) = hid::to_macos_vk(code) {
                                post_key(vk, false, CGEventFlags(0));
                            }
                        }
                        InputEvent::MouseButton { button, .. } => {
                            let (ty, cg) = button_event(button, false);
                            post_mouse(ty, st.cursor, cg, CGEventFlags(0));
                        }
                        _ => {}
                    }
                }
                st.buttons_down = 0;
                st.mods = CGEventFlags(0);
            }
        }
        Ok(())
    }

    fn permission_granted(&self) -> bool {
        // SAFETY: AXIsProcessTrusted has no preconditions.
        unsafe { AXIsProcessTrusted() }
    }

    fn request_permission(&self) {
        // SAFETY: passing the documented prompt option key.
        unsafe {
            let key = objc2_core_foundation::CFString::from_str("AXTrustedCheckOptionPrompt");
            let keys = [objc2_core_foundation::CFRetained::as_ptr(&key).as_ptr() as *const c_void];
            let vals = [kCFBooleanTrue];
            let dict = CFDictionaryCreate(
                std::ptr::null(),
                keys.as_ptr(),
                vals.as_ptr(),
                1,
                &kCFTypeDictionaryKeyCallBacks as *const _ as *const c_void,
                &kCFTypeDictionaryValueCallBacks as *const _ as *const c_void,
            );
            AXIsProcessTrustedWithOptions(dict);
            if !dict.is_null() {
                CFRelease(dict as *mut c_void);
            }
        }
    }
}

// ---------------------------------------------------------------- geometry

/// (x, y, width, height) of the injection target in global display coordinates.
fn target_bounds(target: Target) -> Result<(f64, f64, f64, f64)> {
    match target {
        Target::Display(SurfaceId(id)) => {
            // SAFETY: CGDisplayBounds accepts any id; invalid ids yield a zero rect.
            let r = unsafe { CGDisplayBounds(id as u32) };
            #[allow(clippy::let_and_return)]
            if r.size.width <= 0.0 {
                return Err(CaptureError::NotFound);
            }
            Ok((r.origin.x, r.origin.y, r.size.width, r.size.height))
        }
        Target::Window(SurfaceId(id)) => super::surfaces::window_bounds(id).ok_or(CaptureError::NotFound),
        Target::Application { pid } => super::surfaces::app_front_window_bounds(pid).ok_or(CaptureError::NotFound),
    }
}

fn to_global(nx: u16, ny: u16, target: Target) -> Result<CGPoint> {
    let (x, y, w, h) = target_bounds(target)?;
    Ok(CGPoint {
        x: x + (nx as f64 / 65535.0) * (w - 1.0).max(0.0),
        y: y + (ny as f64 / 65535.0) * (h - 1.0).max(0.0),
    })
}

fn current_cursor() -> CGPoint {
    match CGEvent::new(None) {
        Some(e) => CGEvent::location(Some(&e)),
        None => CGPoint { x: 0.0, y: 0.0 },
    }
}

// ---------------------------------------------------------------- posting

fn drag_type(buttons: u8) -> CGEventType {
    if buttons & 1 != 0 {
        CGEventType::LeftMouseDragged
    } else if buttons & 2 != 0 {
        CGEventType::RightMouseDragged
    } else if buttons != 0 {
        CGEventType::OtherMouseDragged
    } else {
        CGEventType::MouseMoved
    }
}

fn primary_button(buttons: u8) -> CGMouseButton {
    if buttons & 2 != 0 {
        CGMouseButton::Right
    } else if buttons & 4 != 0 {
        CGMouseButton::Center
    } else {
        CGMouseButton::Left
    }
}

fn button_event(b: MouseButton, down: bool) -> (CGEventType, CGMouseButton) {
    match b {
        MouseButton::Left => (if down { CGEventType::LeftMouseDown } else { CGEventType::LeftMouseUp }, CGMouseButton::Left),
        MouseButton::Right => (if down { CGEventType::RightMouseDown } else { CGEventType::RightMouseUp }, CGMouseButton::Right),
        MouseButton::Middle => (if down { CGEventType::OtherMouseDown } else { CGEventType::OtherMouseUp }, CGMouseButton::Center),
        // Back/forward map to CGMouseButton 3/4 via OtherMouse events.
        MouseButton::Back => (if down { CGEventType::OtherMouseDown } else { CGEventType::OtherMouseUp }, CGMouseButton(3)),
        MouseButton::Forward => (if down { CGEventType::OtherMouseDown } else { CGEventType::OtherMouseUp }, CGMouseButton(4)),
    }
}

fn post_mouse(ty: CGEventType, p: CGPoint, button: CGMouseButton, flags: CGEventFlags) {
    if let Some(e) = CGEvent::new_mouse_event(None, ty, p, button) {
        CGEvent::set_flags(Some(&e), flags);
        CGEvent::post(CGEventTapLocation::HIDEventTap, Some(&e));
    }
}

fn post_scroll(unit: CGScrollEventUnit, vertical: i32, horizontal: i32, flags: CGEventFlags) {
    if let Some(e) = CGEvent::new_scroll_wheel_event2(None, unit, 2, vertical, horizontal, 0) {
        CGEvent::set_flags(Some(&e), flags);
        CGEvent::post(CGEventTapLocation::HIDEventTap, Some(&e));
    }
}

fn post_key(vk: u16, down: bool, flags: CGEventFlags) {
    if let Some(e) = CGEvent::new_keyboard_event(None, vk, down) {
        CGEvent::set_flags(Some(&e), flags);
        CGEvent::post(CGEventTapLocation::HIDEventTap, Some(&e));
    }
}

/// Commit Unicode text (IME output, software keyboards) as a keypress pair
/// carrying the string, which is how macOS accepts synthetic text.
fn post_text(text: &str) {
    let utf16: Vec<u16> = text.encode_utf16().collect();
    if utf16.is_empty() {
        return;
    }
    for down in [true, false] {
        if let Some(e) = CGEvent::new_keyboard_event(None, 0, down) {
            // SAFETY: the UTF-16 buffer outlives the call and its length matches.
            unsafe { CGEvent::keyboard_set_unicode_string(Some(&e), utf16.len() as u64, utf16.as_ptr()) };
            CGEvent::post(CGEventTapLocation::HIDEventTap, Some(&e));
        }
    }
}

/// Rebuild CGEventFlags from the keys the client currently holds, so modified
/// clicks and shortcuts see consistent state.
fn flags_for(pressed: &PressedState) -> CGEventFlags {
    let mut f = CGEventFlags(0);
    for code in pressed.pressed_keys() {
        f = CGEventFlags(
            f.0 | match code {
                hid::LEFT_SHIFT | hid::RIGHT_SHIFT => CGEventFlags::MaskShift.0,
                hid::LEFT_CTRL | hid::RIGHT_CTRL => CGEventFlags::MaskControl.0,
                hid::LEFT_ALT | hid::RIGHT_ALT => CGEventFlags::MaskAlternate.0,
                hid::LEFT_META | hid::RIGHT_META => CGEventFlags::MaskCommand.0,
                hid::CAPS_LOCK => CGEventFlags::MaskAlphaShift.0,
                _ => 0,
            },
        );
    }
    f
}

#[allow(dead_code)]
fn modifiers_to_flags(m: Modifiers) -> CGEventFlags {
    let mut f = 0u64;
    if m.has(Modifiers::SHIFT) {
        f |= CGEventFlags::MaskShift.0;
    }
    if m.has(Modifiers::CTRL) {
        f |= CGEventFlags::MaskControl.0;
    }
    if m.has(Modifiers::ALT) {
        f |= CGEventFlags::MaskAlternate.0;
    }
    if m.has(Modifiers::META) {
        f |= CGEventFlags::MaskCommand.0;
    }
    CGEventFlags(f)
}

extern "C" {
    fn AXIsProcessTrusted() -> bool;
    fn AXIsProcessTrustedWithOptions(options: *const c_void) -> bool;
    fn CGDisplayBounds(display: u32) -> objc2_core_foundation::CGRect;
    fn CFDictionaryCreate(
        allocator: *const c_void,
        keys: *const *const c_void,
        values: *const *const c_void,
        num_values: isize,
        key_callbacks: *const c_void,
        value_callbacks: *const c_void,
    ) -> *const c_void;
    fn CFRelease(cf: *mut c_void);
    static kCFTypeDictionaryKeyCallBacks: c_void;
    static kCFTypeDictionaryValueCallBacks: c_void;
    static kCFBooleanTrue: *const c_void;
}
