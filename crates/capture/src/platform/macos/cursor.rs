//! Cursor position and shape, so the client can render the pointer locally
//! (zero video-pipeline latency for pointer feedback).
//!
//! Position is polled at 120 Hz and only emitted on change; the shape is
//! checked at 10 Hz and emitted when the image bytes change. Both are cheap:
//! a static desktop with a still pointer produces no traffic at all.

use crate::{CursorEvent, CursorSource, Result};
use objc2_app_kit::{NSBitmapImageRep, NSCursor};
use objc2_core_foundation::CGPoint;
use std::time::Duration;
use stream_protocol::cursor::CursorShape;

pub struct MacCursor;

impl CursorSource for MacCursor {
    fn start(&self) -> Result<crossbeam_channel::Receiver<CursorEvent>> {
        let (tx, rx) = crossbeam_channel::bounded(64);
        std::thread::Builder::new()
            .name("stream-cursor".into())
            .spawn(move || {
                let mut last_pos = CGPoint { x: -1.0, y: -1.0 };
                let mut last_visible = true;
                let mut last_shape_hash = 0u64;
                let mut shape_countdown = 0u8;
                loop {
                    let (p, visible) = position_and_visibility();
                    if (p.x - last_pos.x).abs() > 0.4 || (p.y - last_pos.y).abs() > 0.4 || visible != last_visible {
                        last_pos = p;
                        last_visible = visible;
                        // Positions are freshness data: a full channel means the
                        // consumer is behind and this update is already stale.
                        if let Err(crossbeam_channel::TrySendError::Disconnected(_)) =
                            tx.try_send(CursorEvent::Moved { x: p.x, y: p.y, visible })
                        {
                            return;
                        }
                    }
                    if shape_countdown == 0 {
                        shape_countdown = 12; // ~10 Hz at an 8 ms tick
                        if let Some((hash, shape)) = current_shape() {
                            if hash != last_shape_hash {
                                last_shape_hash = hash;
                                if let Err(crossbeam_channel::TrySendError::Disconnected(_)) =
                                    tx.try_send(CursorEvent::ShapeChanged(shape))
                                {
                                    return;
                                }
                            }
                        }
                    } else {
                        shape_countdown -= 1;
                    }
                    std::thread::sleep(Duration::from_millis(8));
                }
            })
            .map_err(|e| crate::CaptureError::Platform(e.to_string()))?;
        Ok(rx)
    }
}

/// Global cursor position (top-left origin, matching display coordinates).
fn position_and_visibility() -> (CGPoint, bool) {
    let p = match objc2_core_graphics::CGEvent::new(None) {
        Some(e) => objc2_core_graphics::CGEvent::location(Some(&e)),
        None => CGPoint { x: 0.0, y: 0.0 },
    };
    // SAFETY: CGCursorIsVisible has no preconditions.
    (p, unsafe { CGCursorIsVisible() })
}

/// Current system cursor as RGBA + hotspot, with a content hash for dedupe.
fn current_shape() -> Option<(u64, CursorShape)> {
    // SAFETY: NSCursor's current-system cursor and its image are immutable
    // snapshots; the bitmap rep is read-only.
    unsafe {
        // `currentSystemCursor` is deprecated in favour of capturing the
        // cursor into the video, which is exactly what we avoid doing: the
        // pointer is rendered client-side for latency. No replacement API
        // exposes the system cursor image, so we keep using it.
        #[allow(deprecated)]
        let cursor = NSCursor::currentSystemCursor().unwrap_or_else(NSCursor::arrowCursor);
        let image = cursor.image();
        let hotspot = cursor.hotSpot();
        let tiff = image.TIFFRepresentation()?;
        let rep = NSBitmapImageRep::imageRepWithData(&tiff)?;
        let w = rep.pixelsWide() as usize;
        let h = rep.pixelsHigh() as usize;
        if w == 0 || h == 0 || w > 256 || h > 256 {
            return None;
        }
        let bytes_per_row = rep.bytesPerRow() as usize;
        let spp = rep.samplesPerPixel() as usize;
        let base = rep.bitmapData();
        if base.is_null() || spp < 3 {
            return None;
        }
        let mut rgba = vec![0u8; w * h * 4];
        for y in 0..h {
            for x in 0..w {
                let src = base.add(y * bytes_per_row + x * spp);
                let dst = (y * w + x) * 4;
                rgba[dst] = *src;
                rgba[dst + 1] = *src.add(1);
                rgba[dst + 2] = *src.add(2);
                rgba[dst + 3] = if spp >= 4 { *src.add(3) } else { 255 };
            }
        }
        let mut hash = 1469598103934665603u64;
        for b in rgba.iter().step_by(7) {
            hash ^= *b as u64;
            hash = hash.wrapping_mul(1099511628211);
        }
        Some((
            hash,
            CursorShape {
                id: 0, // assigned by the session driver
                width: w as u16,
                height: h as u16,
                hotspot_x: hotspot.x as u16,
                hotspot_y: hotspot.y as u16,
                rgba,
            },
        ))
    }
}

extern "C" {
    fn CGCursorIsVisible() -> bool;
}
