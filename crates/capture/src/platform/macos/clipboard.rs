//! NSPasteboard clipboard access. `change_count` lets the session driver poll
//! cheaply and only read contents when something actually changed.

use crate::{Clipboard, Result};
use bytes::Bytes;
use objc2_app_kit::{NSBitmapImageFileType, NSBitmapImageRep, NSPasteboard, NSPasteboardTypePNG, NSPasteboardTypeString, NSPasteboardTypeTIFF};
use objc2_foundation::{NSArray, NSData, NSDictionary, NSString};

pub struct MacClipboard;

impl MacClipboard {
    pub fn new() -> Self {
        Self
    }
    fn pasteboard() -> objc2::rc::Retained<NSPasteboard> {
        NSPasteboard::generalPasteboard()
    }
}

impl Clipboard for MacClipboard {
    fn read_text(&self) -> Result<Option<String>> {
        // SAFETY: reading a string type from the general pasteboard.
        unsafe {
            let pb = Self::pasteboard();
            Ok(pb.stringForType(NSPasteboardTypeString).map(|s| s.to_string()))
        }
    }

    fn write_text(&self, s: &str) -> Result<()> {
        // SAFETY: clearing then writing a string is the documented sequence.
        unsafe {
            let pb = Self::pasteboard();
            pb.clearContents();
            pb.setString_forType(&NSString::from_str(s), NSPasteboardTypeString);
        }
        Ok(())
    }

    fn read_image_png(&self) -> Result<Option<Bytes>> {
        // SAFETY: PNG first, then TIFF converted to PNG (macOS apps commonly
        // publish only TIFF).
        unsafe {
            let pb = Self::pasteboard();
            if let Some(data) = pb.dataForType(NSPasteboardTypePNG) {
                return Ok(Some(Bytes::from(data.to_vec())));
            }
            let Some(tiff) = pb.dataForType(NSPasteboardTypeTIFF) else { return Ok(None) };
            let Some(rep) = NSBitmapImageRep::imageRepWithData(&tiff) else { return Ok(None) };
            let props = NSDictionary::new();
            Ok(rep
                .representationUsingType_properties(NSBitmapImageFileType::PNG, &props)
                .map(|d| Bytes::from(d.to_vec())))
        }
    }

    fn write_image_png(&self, png: &[u8]) -> Result<()> {
        // SAFETY: writing a PNG payload under the PNG UTI.
        unsafe {
            let pb = Self::pasteboard();
            pb.clearContents();
            let data = NSData::with_bytes(png);
            pb.setData_forType(Some(&data), NSPasteboardTypePNG);
        }
        Ok(())
    }

    fn change_count(&self) -> u64 {
        Self::pasteboard().changeCount().max(0) as u64
    }
}

/// Declared so the pasteboard type list stays visible in one place.
#[allow(dead_code)]
fn declared_types() -> objc2::rc::Retained<NSArray<NSString>> {
    // SAFETY: static pasteboard type constants.
    unsafe { NSArray::from_slice(&[NSPasteboardTypeString, NSPasteboardTypePNG]) }
}
