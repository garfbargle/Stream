//! Cursor position and shape.
//!
//! Unlike macOS, this polls nothing. The portal delivers the pointer as
//! PipeWire buffer metadata on the capture stream (`CursorMode::Metadata`),
//! which is both cheaper and exactly the property we want: the cursor is never
//! composited into the video, so pointer feedback costs no video latency and
//! the client draws it locally.
//!
//! The consequence is that cursor events only exist while capture is running.
//! That is the honest behaviour — there is no way to observe the Wayland
//! pointer otherwise — and the session driver already treats the cursor
//! channel as optional.

use crate::{CursorEvent, CursorSource, Result};

pub struct LinuxCursor;

impl CursorSource for LinuxCursor {
    fn start(&self) -> Result<crossbeam_channel::Receiver<CursorEvent>> {
        let (tx, rx) = crossbeam_channel::bounded(64);
        super::pw::subscribe_cursor(tx);
        Ok(rx)
    }
}
