//! Linux host backend: xdg-desktop-portal ScreenCast capture over PipeWire,
//! VA-API H.264 encode, portal RemoteDesktop injection with XTest and uinput
//! fallbacks, `.desktop`/X11 enumeration, and portal clipboard.
//!
//! The organising decision is that **one portal session backs everything**.
//! `RemoteDesktop.CreateSession` plus `ScreenCast.SelectSources` on the same
//! handle yields capture, input and clipboard from a single consent dialog,
//! and its restore token makes every later start silent — which is what a host
//! that must survive a reboot unattended needs. `portal.rs` owns that session;
//! every other module here is a consumer of it.
//!
//! Where a capability genuinely does not exist on a platform, it is reported
//! rather than faked: Wayland has no window enumeration for third-party
//! clients, no way to raise another client's window, and no text injection
//! outside the portal's keysym call. Each of those returns `Unsupported` with
//! the reason, and docs/platform-notes.md says the same in prose.

mod capture;
mod clipboard;
mod cursor;
mod encoder;
mod input;
mod portal;
mod pw;
mod surfaces;
mod uinput;
mod x11;

use crate::{HostPlatform, Result};

pub fn host_platform() -> Result<HostPlatform> {
    Ok(HostPlatform {
        capturer: Box::new(capture::PortalCapturer::new()),
        injector: Box::new(input::LinuxInjector::new()),
        surfaces: Box::new(surfaces::LinuxSurfaces),
        cursor: Box::new(cursor::LinuxCursor),
        clipboard: Box::new(clipboard::PortalClipboard::new()),
        new_encoder: encoder::new_encoder,
    })
}

/// Unicode scalar → X keysym, per the keysym encoding rules: Latin-1 maps
/// directly, everything else is `0x01000000 + codepoint`. Used by both the
/// portal's keysym injection and XTest's scratch-keycode typing.
pub(crate) fn keysym_for_char(ch: char) -> u32 {
    let c = ch as u32;
    if (0x20..=0xff).contains(&c) {
        c
    } else {
        0x0100_0000 + c
    }
}

/// `CaptureError::Unsupported` and `Permission` carry `&'static str`, but the
/// reason a backend is missing is only known at runtime. One small leak per
/// host process, and only on a failure path.
pub(crate) fn leak_static(s: String) -> &'static str {
    Box::leak(s.into_boxed_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keysyms_follow_the_x_encoding() {
        assert_eq!(keysym_for_char('a'), 0x61, "Latin-1 maps directly");
        assert_eq!(keysym_for_char('~'), 0x7e);
        assert_eq!(keysym_for_char('é'), 0xe9, "still Latin-1");
        assert_eq!(keysym_for_char('€'), 0x0100_20ac, "beyond Latin-1 gets the Unicode offset");
        assert_eq!(keysym_for_char('🙂'), 0x0101_f642);
    }
}
