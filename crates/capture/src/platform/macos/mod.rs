//! macOS host backend: ScreenCaptureKit capture, VideoToolbox H.264 encode,
//! CGEvent injection, CoreGraphics/AppKit enumeration, NSPasteboard clipboard.

mod capture;
mod clipboard;
mod cursor;
mod encoder;
mod input;
mod surfaces;

use crate::{HostPlatform, Result};

pub fn host_platform() -> Result<HostPlatform> {
    Ok(HostPlatform {
        capturer: Box::new(capture::ScreenCaptureKit::new()),
        injector: Box::new(input::CgInjector::new()),
        surfaces: Box::new(surfaces::MacSurfaces),
        cursor: Box::new(cursor::MacCursor),
        clipboard: Box::new(clipboard::MacClipboard::new()),
        new_encoder: encoder::new_encoder,
    })
}
