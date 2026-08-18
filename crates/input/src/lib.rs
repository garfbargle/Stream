//! Input semantics shared by every client and host:
//! * USB HID usage codes as the wire key representation
//! * client-side translation tables (Android keycodes, web `KeyboardEvent.code`)
//! * host-side translation tables (macOS virtual keycodes, Windows VK, Linux evdev)
//! * configurable modifier mapping (e.g. DeX Ctrl → remote Cmd)
//! * pressed-state tracking so focus loss / disconnect releases everything

pub mod hid;
pub mod android;
pub mod web;
pub mod modmap;
pub mod pressed;

pub use modmap::{ModifierScheme, ModMap};
pub use pressed::PressedState;
