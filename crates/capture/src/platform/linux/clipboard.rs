//! Host clipboard, through the portal's Clipboard interface.
//!
//! The clipboard rides on the same RemoteDesktop session as capture and input,
//! and is granted by the same consent. When it was not granted — or when the
//! session is ScreenCast-only — every read reports an empty clipboard and
//! every write is dropped, rather than pretending to have synced.
//!
//! `change_count` is fed by the portal's `SelectionOwnerChanged` signal, so the
//! session driver polls a counter instead of the clipboard contents. That
//! matters: reading the selection is a round trip plus a pipe transfer, which
//! is not something to do at poll frequency.

use bytes::Bytes;

use super::portal::{portal, MIME_PNG, MIME_TEXT};
use crate::{Clipboard, Result};

pub struct PortalClipboard;

impl PortalClipboard {
    pub fn new() -> Self {
        Self
    }
}

impl Clipboard for PortalClipboard {
    fn read_text(&self) -> Result<Option<String>> {
        let Some(bytes) = portal().read_clipboard(MIME_TEXT)? else { return Ok(None) };
        // Clipboard text from other applications is not guaranteed to be valid
        // UTF-8 even when it claims to be; lossy is better than dropping it.
        Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
    }

    fn write_text(&self, s: &str) -> Result<()> {
        portal().offer_clipboard(MIME_TEXT, s.as_bytes().to_vec());
        Ok(())
    }

    fn read_image_png(&self) -> Result<Option<Bytes>> {
        Ok(portal().read_clipboard(MIME_PNG)?.map(Bytes::from))
    }

    fn write_image_png(&self, png: &[u8]) -> Result<()> {
        portal().offer_clipboard(MIME_PNG, png.to_vec());
        Ok(())
    }

    fn change_count(&self) -> u64 {
        portal().clipboard_change_count()
    }
}
