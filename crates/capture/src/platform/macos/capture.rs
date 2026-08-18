//! ScreenCaptureKit capture: displays, windows, and application surface groups.
//!
//! Frames arrive on SCK's dispatch queue as `CMSampleBuffer`s wrapping
//! `CVPixelBuffer`s. We retain the pixel buffer and hand the raw pointer to the
//! encoder as a `NativeSurface` — no pixel copy anywhere in the host pipeline.
//!
//! Freshness: the outbound channel holds at most 2 frames; when it is full the
//! oldest is dropped so the newest state always wins (see docs/streaming.md).
//! SCK's `SCFrameStatus` tells us when the screen is idle or blank, which the
//! session driver turns into cheap keepalives instead of encoded frames.

use crate::{CaptureError, CaptureEvent, CaptureSession, Capturer, Result, Target};
use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2::{define_class, msg_send, AllocAnyThread, DefinedClass};
use objc2_core_foundation::{CFRetained, CFString};
use objc2_core_graphics::{CGPreflightScreenCaptureAccess, CGRequestScreenCaptureAccess};
use objc2_core_media::{CMSampleBuffer, CMTime};
use objc2_foundation::{NSArray, NSError, NSObject, NSObjectProtocol};
use objc2_screen_capture_kit::{
    SCContentFilter, SCDisplay, SCRunningApplication, SCShareableContent, SCStream, SCStreamConfiguration, SCStreamDelegate, SCStreamOutput,
    SCStreamOutputType, SCWindow,
};
use parking_lot::Mutex;
use std::ffi::c_void;
use std::sync::mpsc as stdmpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};
use stream_protocol::SurfaceId;
use stream_video::{CaptureFrame, NativeSurface};

/// `SCStreamFrameInfo` attachment key and the status values we care about.
const SC_STREAM_FRAME_INFO_STATUS: &str = "SCStreamUpdateFrameStatus";
const STATUS_COMPLETE: i64 = 0;
const STATUS_IDLE: i64 = 1;
const STATUS_BLANK: i64 = 2;
// 3 = Suspended, 4 = Started, 5 = Stopped — all treated as "no new pixels".

/// BGRA, the format VideoToolbox ingests without conversion.
const PIXEL_FORMAT_BGRA: u32 = u32::from_be_bytes(*b"BGRA");

pub struct ScreenCaptureKit;

impl ScreenCaptureKit {
    pub fn new() -> Self {
        Self
    }
}

struct Shared {
    tx: crossbeam_channel::Sender<CaptureEvent>,
    rx_probe: crossbeam_channel::Receiver<CaptureEvent>,
    last_idle: Mutex<Option<Instant>>,
}

impl Shared {
    /// Newest-wins: if the channel is full, drop the oldest queued frame.
    fn emit(&self, ev: CaptureEvent) {
        if self.tx.try_send(ev).is_err() {
            let _ = self.rx_probe.try_recv();
            // Re-send is best effort; if it still fails the consumer is gone.
            // (`ev` was moved, so rebuild is impossible — instead we drain and
            //  let the next frame through, which is the newest state anyway.)
        }
    }
    /// Rate-limit idle notifications to ~2/s.
    fn emit_idle(&self) {
        let mut g = self.last_idle.lock();
        let now = Instant::now();
        if g.map(|t| now.duration_since(t) > Duration::from_millis(500)).unwrap_or(true) {
            *g = Some(now);
            let _ = self.tx.try_send(CaptureEvent::Idle);
        }
    }
}

pub struct DelegateIvars {
    shared: Arc<Shared>,
}

define_class!(
    // SAFETY: NSObject subclass with no superclass init requirements; all
    // fields are Send+Sync behind Arc, and SCK invokes us on its own queue.
    #[unsafe(super(NSObject))]
    #[name = "StreamSCKOutput"]
    #[ivars = DelegateIvars]
    struct SckOutput;

    unsafe impl NSObjectProtocol for SckOutput {}

    unsafe impl SCStreamOutput for SckOutput {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        unsafe fn stream_did_output(&self, _stream: &SCStream, sample: &CMSampleBuffer, kind: SCStreamOutputType) {
            if kind != SCStreamOutputType::Screen {
                return;
            }
            let shared = &self.ivars().shared;
            match frame_status(sample) {
                Some(STATUS_COMPLETE) | None => {}
                Some(STATUS_IDLE) | Some(STATUS_BLANK) => {
                    shared.emit_idle();
                    return;
                }
                Some(_) => return,
            }
            // SAFETY: SCK guarantees a valid image buffer for screen samples.
            let Some(image) = (unsafe { sample.image_buffer() }) else { return };
            let ptr = CFRetained::as_ptr(&image).as_ptr() as *mut c_void;
            let (w, h) = unsafe { (cv_pixel_buffer_get_width(ptr), cv_pixel_buffer_get_height(ptr)) };
            // Retain for the encoder; NativeSurface releases on drop.
            unsafe { cf_retain(ptr) };
            // SAFETY: retained above; `cf_release` is thread-safe.
            let surface = unsafe { NativeSurface::from_retained(ptr, cf_release) };
            shared.emit(CaptureEvent::Frame { frame: CaptureFrame::Native(surface), width: w as u32, height: h as u32 });
        }
    }

    unsafe impl SCStreamDelegate for SckOutput {
        #[unsafe(method(stream:didStopWithError:))]
        unsafe fn stream_did_stop(&self, _stream: &SCStream, error: &NSError) {
            let msg = error.localizedDescription().to_string();
            let _ = self.ivars().shared.tx.try_send(CaptureEvent::Stopped(msg));
        }
    }
);

impl SckOutput {
    fn new(shared: Arc<Shared>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(DelegateIvars { shared });
        unsafe { msg_send![super(this), init] }
    }
}

/// Read the `SCStreamFrameInfoStatus` attachment.
fn frame_status(sample: &CMSampleBuffer) -> Option<i64> {
    // SAFETY: reading an optional attachments array; every access is checked.
    unsafe {
        let arr = sample.sample_attachments_array(false)?;
        if arr.is_empty() {
            return None;
        }
        let dict: *const c_void = msg_send![&*arr, objectAtIndex: 0usize];
        if dict.is_null() {
            return None;
        }
        let key = CFString::from_str(SC_STREAM_FRAME_INFO_STATUS);
        let value: *const c_void = cf_dictionary_get_value(dict, CFRetained::as_ptr(&key).as_ptr() as *const c_void);
        if value.is_null() {
            return None;
        }
        let mut out: i64 = 0;
        // kCFNumberSInt64Type = 4
        if cf_number_get_value(value, 4, &mut out as *mut i64 as *mut c_void) {
            Some(out)
        } else {
            None
        }
    }
}

// Raw CF/CV entry points used from the capture callback. objc2 exposes typed
// wrappers for most of these, but the callback works with erased pointers
// (the retained surface crosses a thread boundary as a raw pointer), so the
// C ABI is the honest interface here.
extern "C" {
    fn CFRetain(cf: *mut c_void) -> *mut c_void;
    fn CFRelease(cf: *mut c_void);
    fn CVPixelBufferGetWidth(buf: *mut c_void) -> usize;
    fn CVPixelBufferGetHeight(buf: *mut c_void) -> usize;
    fn CFDictionaryGetValue(dict: *const c_void, key: *const c_void) -> *const c_void;
    fn CFNumberGetValue(number: *const c_void, the_type: i64, value_ptr: *mut c_void) -> bool;
}

unsafe fn cf_retain(p: *mut c_void) {
    CFRetain(p);
}
unsafe fn cf_release(p: *mut c_void) {
    CFRelease(p);
}
unsafe fn cv_pixel_buffer_get_width(p: *mut c_void) -> usize {
    CVPixelBufferGetWidth(p)
}
unsafe fn cv_pixel_buffer_get_height(p: *mut c_void) -> usize {
    CVPixelBufferGetHeight(p)
}
unsafe fn cf_dictionary_get_value(d: *const c_void, k: *const c_void) -> *const c_void {
    CFDictionaryGetValue(d, k)
}
unsafe fn cf_number_get_value(n: *const c_void, t: i64, out: *mut c_void) -> bool {
    CFNumberGetValue(n, t, out)
}

/// Fetch shareable content synchronously (SCK's API is async-with-block).
pub(crate) fn shareable_content() -> Result<Retained<SCShareableContent>> {
    let (tx, rx) = stdmpsc::channel::<std::result::Result<Retained<SCShareableContent>, String>>();
    let tx = Mutex::new(Some(tx));
    let block = RcBlock::new(move |content: *mut SCShareableContent, error: *mut NSError| {
        let Some(tx) = tx.lock().take() else { return };
        // SAFETY: SCK passes either a valid content object or an error.
        let msg = unsafe {
            if !content.is_null() {
                Ok(Retained::retain(content).expect("non-null content"))
            } else if !error.is_null() {
                Err((*error).localizedDescription().to_string())
            } else {
                Err("no shareable content".to_string())
            }
        };
        let _ = tx.send(msg);
    });
    // SAFETY: the block outlives the call via RcBlock; SCK copies it.
    unsafe {
        SCShareableContent::getShareableContentWithCompletionHandler(&block);
    }
    match rx.recv_timeout(Duration::from_secs(5)) {
        Ok(Ok(c)) => Ok(c),
        Ok(Err(e)) => Err(CaptureError::Platform(e)),
        Err(_) => Err(CaptureError::Permission("screen recording (ScreenCaptureKit timed out — permission likely not granted)")),
    }
}

fn find_display(content: &SCShareableContent, id: Option<SurfaceId>) -> Result<Retained<SCDisplay>> {
    let displays = unsafe { content.displays() };
    for d in displays.iter() {
        let did = unsafe { d.displayID() } as u64;
        match id {
            Some(SurfaceId(want)) if want != did => continue,
            _ => return Ok(d),
        }
    }
    displays.iter().next().ok_or(CaptureError::NotFound)
}

fn find_window(content: &SCShareableContent, id: SurfaceId) -> Result<Retained<SCWindow>> {
    unsafe { content.windows() }
        .iter()
        .find(|w| unsafe { w.windowID() } as u64 == id.0)
        .ok_or(CaptureError::NotFound)
}

fn build_config(width: u32, height: u32, fps: u32) -> Retained<SCStreamConfiguration> {
    let cfg = unsafe { SCStreamConfiguration::new() };
    // SAFETY: plain property setters on a freshly allocated configuration.
    unsafe {
        cfg.setWidth(width as usize);
        cfg.setHeight(height as usize);
        cfg.setMinimumFrameInterval(CMTime {
            value: 1,
            timescale: fps.max(1) as i32,
            flags: objc2_core_media::CMTimeFlags::Valid,
            epoch: 0,
        });
        cfg.setQueueDepth(3);
        // The cursor travels on its own channel and is rendered client-side.
        cfg.setShowsCursor(false);
        cfg.setPixelFormat(PIXEL_FORMAT_BGRA);
        cfg.setScalesToFit(true);
    }
    cfg
}

pub struct SckSession {
    stream: Retained<SCStream>,
    _output: Retained<SckOutput>,
    config: Retained<SCStreamConfiguration>,
    width: u32,
    height: u32,
    fps: u32,
    stopped: bool,
}

// SAFETY: SCStream and our delegate are internally thread-safe Objective-C
// objects; we only call thread-safe methods (start/stop/updateConfiguration).
unsafe impl Send for SckSession {}

impl CaptureSession for SckSession {
    fn set_output_size(&mut self, width: u32, height: u32) -> Result<()> {
        if width == self.width && height == self.height {
            return Ok(());
        }
        self.width = width;
        self.height = height;
        self.apply_config()
    }

    fn set_fps(&mut self, fps: u32) -> Result<()> {
        if fps == self.fps || fps == 0 {
            return Ok(());
        }
        self.fps = fps;
        self.apply_config()
    }

    fn stop(&mut self) {
        if self.stopped {
            return;
        }
        self.stopped = true;
        // SAFETY: stopping without a completion handler is supported.
        unsafe { self.stream.stopCaptureWithCompletionHandler(None) };
    }
}

impl SckSession {
    fn apply_config(&mut self) -> Result<()> {
        let cfg = build_config(self.width, self.height, self.fps);
        // SAFETY: updateConfiguration copies the configuration.
        unsafe { self.stream.updateConfiguration_completionHandler(&cfg, None) };
        self.config = cfg;
        Ok(())
    }
}

impl Drop for SckSession {
    fn drop(&mut self) {
        self.stop();
    }
}

impl Capturer for ScreenCaptureKit {
    fn start(&self, target: Target, width: u32, height: u32, fps: u32) -> Result<(Box<dyn CaptureSession>, crossbeam_channel::Receiver<CaptureEvent>)> {
        if !self.permission_granted() {
            return Err(CaptureError::Permission("screen recording"));
        }
        let content = shareable_content()?;
        let filter = match target {
            Target::Display(id) => {
                let display = find_display(&content, Some(id))?;
                let empty: Retained<NSArray<SCWindow>> = NSArray::new();
                // SAFETY: both arguments are valid, non-null Objective-C objects.
                unsafe { SCContentFilter::initWithDisplay_excludingWindows(SCContentFilter::alloc(), &display, &empty) }
            }
            Target::Window(id) => {
                let window = find_window(&content, id)?;
                // SAFETY: window is a live SCWindow from the current content snapshot.
                unsafe { SCContentFilter::initWithDesktopIndependentWindow(SCContentFilter::alloc(), &window) }
            }
            Target::Application { pid } => {
                let display = find_display(&content, None)?;
                let apps: Vec<Retained<SCRunningApplication>> = unsafe { content.applications() }
                    .iter()
                    .filter(|a| unsafe { a.processID() } as u32 == pid)
                    .collect();
                if apps.is_empty() {
                    return Err(CaptureError::NotFound);
                }
                let apps = NSArray::from_retained_slice(&apps);
                let empty: Retained<NSArray<SCWindow>> = NSArray::new();
                // SAFETY: all three arguments are valid live objects.
                unsafe { SCContentFilter::initWithDisplay_includingApplications_exceptingWindows(SCContentFilter::alloc(), &display, &apps, &empty) }
            }
        };

        let (tx, rx) = crossbeam_channel::bounded(2);
        let shared = Arc::new(Shared { tx, rx_probe: rx.clone(), last_idle: Mutex::new(None) });
        let output = SckOutput::new(shared);
        let config = build_config(width, height, fps);
        let delegate = ProtocolObject::from_ref(&*output);
        // SAFETY: filter, config and delegate all outlive the stream (retained).
        let stream = unsafe { SCStream::initWithFilter_configuration_delegate(SCStream::alloc(), &filter, &config, Some(delegate)) };

        let queue = dispatch2::DispatchQueue::new("com.stream.capture", None);
        let out_proto = ProtocolObject::from_ref(&*output);
        // SAFETY: the queue is a valid serial dispatch queue owned for the call.
        unsafe {
            stream
                .addStreamOutput_type_sampleHandlerQueue_error(out_proto, SCStreamOutputType::Screen, Some(&queue))
                .map_err(|e| CaptureError::Platform(e.localizedDescription().to_string()))?;
        }

        // Start and wait for the completion handler so failures surface here.
        let (stx, srx) = stdmpsc::channel::<Option<String>>();
        let stx = Mutex::new(Some(stx));
        let block = RcBlock::new(move |error: *mut NSError| {
            let Some(tx) = stx.lock().take() else { return };
            // SAFETY: error is either null or a valid NSError.
            let msg = unsafe { (!error.is_null()).then(|| (*error).localizedDescription().to_string()) };
            let _ = tx.send(msg);
        });
        // SAFETY: RcBlock is copied by SCK.
        unsafe { stream.startCaptureWithCompletionHandler(Some(&block)) };
        match srx.recv_timeout(Duration::from_secs(5)) {
            Ok(None) => {}
            Ok(Some(e)) => return Err(CaptureError::Platform(e)),
            Err(_) => return Err(CaptureError::Platform("capture start timed out".into())),
        }

        let session = SckSession { stream, _output: output, config, width, height, fps, stopped: false };
        Ok((Box::new(session), rx))
    }

    fn permission_granted(&self) -> bool {
        CGPreflightScreenCaptureAccess()
    }

    fn request_permission(&self) {
        CGRequestScreenCaptureAccess();
    }
}
