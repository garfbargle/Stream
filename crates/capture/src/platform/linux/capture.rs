//! The `Capturer` implementation: portal consent, then a PipeWire stream.
//!
//! Choosing *what* to capture works differently here than on macOS. There is
//! no API to point a Wayland capture at an arbitrary window — the portal's own
//! picker is the permission model, and the user's choice in that dialog is the
//! target. So `Target` selects among the streams the portal already granted
//! rather than asking for a new one, and a request the session cannot satisfy
//! is reported as `NotFound` instead of silently capturing the wrong screen.

use crate::{CaptureError, CaptureEvent, CaptureSession, Capturer, Result, Target};

use super::portal::portal;
use super::pw;

pub struct PortalCapturer;

impl PortalCapturer {
    pub fn new() -> Self {
        Self
    }
}

struct PortalSession {
    stream: pw::PwStream,
}

impl CaptureSession for PortalSession {
    fn set_output_size(&mut self, width: u32, height: u32) -> Result<()> {
        self.stream.set_size(width, height);
        Ok(())
    }

    fn set_fps(&mut self, fps: u32) -> Result<()> {
        if fps == 0 {
            return Ok(());
        }
        self.stream.set_fps(fps);
        Ok(())
    }

    fn stop(&mut self) {
        self.stream.stop();
    }
}

impl Capturer for PortalCapturer {
    fn start(
        &self,
        target: Target,
        width: u32,
        height: u32,
        fps: u32,
    ) -> Result<(Box<dyn CaptureSession>, crossbeam_channel::Receiver<CaptureEvent>)> {
        let p = portal();
        let info = p.ensure()?;

        // Match the requested target against what the user actually shared.
        // `SurfaceId` on Linux is the PipeWire node id, which is what the
        // enumeration in `surfaces.rs` reports, so the two always agree.
        let stream = match target {
            Target::Display(id) | Target::Window(id) => info
                .streams
                .iter()
                .find(|s| s.node_id as u64 == id.0)
                // A session that shared exactly one thing is unambiguous, so
                // an id we do not recognise still resolves rather than failing
                // a first connection for a stale surface list.
                .or_else(|| (info.streams.len() == 1).then(|| &info.streams[0]))
                .ok_or(CaptureError::NotFound)?,
            Target::Application { .. } => info.streams.first().ok_or(CaptureError::NotFound)?,
        };

        let fd = p.open_pipewire()?;
        let (pw_stream, rx) = pw::start(fd, stream.node_id, width, height, fps.max(1))?;
        Ok((Box::new(PortalSession { stream: pw_stream }), rx))
    }

    fn permission_granted(&self) -> bool {
        // A saved restore token is what makes a start silent, so "granted"
        // means exactly that: we can start without putting a dialog in front
        // of someone who may not be at the machine.
        super::portal::has_restore_token()
    }

    fn request_permission(&self) {
        // Starting the session *is* the prompt. It blocks on the picker, so it
        // runs off the caller's thread.
        std::thread::Builder::new()
            .name("stream-portal-consent".into())
            .spawn(|| {
                if let Err(e) = portal().ensure() {
                    tracing::warn!("screen capture consent: {e}");
                }
            })
            .ok();
    }
}
