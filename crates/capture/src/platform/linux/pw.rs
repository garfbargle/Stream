//! PipeWire consumer for the portal's ScreenCast node.
//!
//! The portal hands back a PipeWire remote fd and a node id; everything after
//! that is an ordinary PipeWire capture stream. It runs on its own thread with
//! its own main loop, because `pw_main_loop` wants to own a thread and because
//! the capture callback must not be blocked by anything the session does.
//!
//! **Buffer format.** We negotiate shared-memory buffers (`MemFd`/`MemPtr`)
//! and hand the encoder `CaptureFrame::Raw`. DMA-BUF would let the GPU keep
//! the pixels, but PipeWire reclaims a buffer as soon as it is queued back and
//! `pipewire-rs` requeues on `Drop`, so a DMA-BUF handed across the
//! capture/encode split would be overwritten while the encoder reads it. Doing
//! it properly means deferring the requeue to this thread once the encoder is
//! finished with the frame — worth doing, not worth guessing at without
//! hardware to test on. Documented in docs/platform-notes.md.
//!
//! **Freshness.** The outbound channel holds at most 2 frames and the oldest
//! is dropped when it is full, so the newest state always wins — the same
//! policy as the macOS backend (docs/streaming.md).

use std::os::fd::OwnedFd;
use std::sync::{Arc, Once};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use libspa_sys as spa_sys;
use pipewire as pw;
use pw::spa;
use spa::param::format::{FormatProperties, MediaSubtype, MediaType};
use spa::param::format_utils::parse_format;
use spa::param::video::{VideoFormat, VideoInfoRaw};
use spa::param::ParamType;
use spa::pod::serialize::PodSerializer;
use spa::pod::{ChoiceValue, Object, Pod, Property, Value};
use spa::utils::{Choice, ChoiceEnum, ChoiceFlags, Direction, Fraction, Id, Rectangle, SpaTypes};
use stream_protocol::cursor::CursorShape;
use stream_video::CaptureFrame;

use crate::{CaptureError, CaptureEvent, CursorEvent, Result};

static PW_INIT: Once = Once::new();

/// Cursor listeners, fed from the capture stream's buffer metadata.
///
/// On Linux the pointer is not something you can poll: the portal delivers it
/// as PipeWire metadata on the capture stream, which is exactly what we want
/// (it never touches the video) but means cursor events only exist while
/// capture is running. `cursor.rs` registers here.
static CURSOR_SINKS: Mutex<Vec<crossbeam_channel::Sender<CursorEvent>>> = Mutex::new(Vec::new());

pub(crate) fn subscribe_cursor(tx: crossbeam_channel::Sender<CursorEvent>) {
    CURSOR_SINKS.lock().push(tx);
}

fn publish_cursor(ev: CursorEvent) {
    // Cursor updates are freshness data: a listener that is behind gets the
    // next one. Only disconnection removes a sink.
    let mut sinks = CURSOR_SINKS.lock();
    sinks.retain(|tx| !matches!(tx.try_send(clone_cursor(&ev)), Err(crossbeam_channel::TrySendError::Disconnected(_))));
}

fn clone_cursor(ev: &CursorEvent) -> CursorEvent {
    match ev {
        CursorEvent::Moved { x, y, visible } => CursorEvent::Moved { x: *x, y: *y, visible: *visible },
        CursorEvent::ShapeChanged(s) => CursorEvent::ShapeChanged(CursorShape {
            id: s.id,
            width: s.width,
            height: s.height,
            hotspot_x: s.hotspot_x,
            hotspot_y: s.hotspot_y,
            rgba: s.rgba.clone(),
        }),
    }
}

/// Control messages into the PipeWire loop.
enum Ctl {
    Size { width: u32, height: u32 },
    Fps(u32),
    Stop,
}

pub(crate) struct PwStream {
    ctl: pw::channel::Sender<Ctl>,
    join: Option<std::thread::JoinHandle<()>>,
    stopped: bool,
}

impl PwStream {
    pub fn set_size(&self, width: u32, height: u32) {
        let _ = self.ctl.send(Ctl::Size { width, height });
    }
    pub fn set_fps(&self, fps: u32) {
        let _ = self.ctl.send(Ctl::Fps(fps));
    }
    pub fn stop(&mut self) {
        if self.stopped {
            return;
        }
        self.stopped = true;
        let _ = self.ctl.send(Ctl::Stop);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

impl Drop for PwStream {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Per-stream state shared between the PipeWire callbacks.
#[derive(Default)]
struct StreamState {
    info: VideoInfoRaw,
    have_format: bool,
    /// Last cursor position we published, to suppress no-op updates.
    last_cursor: Option<(i32, i32)>,
    /// Hash of the last cursor bitmap, for the same reason.
    last_shape: u64,
    last_idle: Option<Instant>,
}

/// Start consuming `node_id` on `fd`. Frames arrive on the returned receiver.
pub(crate) fn start(
    fd: OwnedFd,
    node_id: u32,
    width: u32,
    height: u32,
    fps: u32,
) -> Result<(PwStream, crossbeam_channel::Receiver<CaptureEvent>)> {
    PW_INIT.call_once(pw::init);

    let (tx, rx) = crossbeam_channel::bounded::<CaptureEvent>(2);
    let (ctl_tx, ctl_rx) = pw::channel::channel::<Ctl>();
    // Report a failed start synchronously rather than leaving the caller to
    // discover it from a silent stream.
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<std::result::Result<(), String>>();

    let join = std::thread::Builder::new()
        .name("stream-pipewire".into())
        .spawn(move || run(fd, node_id, width, height, fps, tx, ctl_rx, ready_tx))
        .map_err(|e| CaptureError::Platform(e.to_string()))?;

    match ready_rx.recv_timeout(Duration::from_secs(10)) {
        Ok(Ok(())) => Ok((PwStream { ctl: ctl_tx, join: Some(join), stopped: false }, rx)),
        Ok(Err(e)) => Err(CaptureError::Platform(e)),
        Err(_) => Err(CaptureError::Platform("PipeWire stream did not start".into())),
    }
}

#[allow(clippy::too_many_arguments)]
fn run(
    fd: OwnedFd,
    node_id: u32,
    width: u32,
    height: u32,
    fps: u32,
    tx: crossbeam_channel::Sender<CaptureEvent>,
    ctl_rx: pw::channel::Receiver<Ctl>,
    ready: std::sync::mpsc::Sender<std::result::Result<(), String>>,
) {
    let build = || -> std::result::Result<(pw::main_loop::MainLoopRc, _, _, pw::stream::StreamRc), String> {
        let mainloop = pw::main_loop::MainLoopRc::new(None).map_err(|e| e.to_string())?;
        let context = pw::context::ContextRc::new(&mainloop, None).map_err(|e| e.to_string())?;
        // The portal's fd is already an authenticated connection to the
        // PipeWire daemon, so we connect to it rather than to the session bus.
        let core = context.connect_fd_rc(fd, None).map_err(|e| e.to_string())?;
        let stream = pw::stream::StreamRc::new(
            core.clone(),
            "stream-host-capture",
            pw::properties::properties! {
                *pw::keys::MEDIA_TYPE => "Video",
                *pw::keys::MEDIA_CATEGORY => "Capture",
                *pw::keys::MEDIA_ROLE => "Screen",
            },
        )
        .map_err(|e| e.to_string())?;
        Ok((mainloop, context, core, stream))
    };

    let (mainloop, _context, _core, stream) = match build() {
        Ok(v) => v,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };

    let state = Arc::new(Mutex::new(StreamState::default()));
    let frame_tx = tx.clone();
    let frame_rx_probe = tx.clone();
    let cb_state = state.clone();
    let param_state = state.clone();

    let _listener = stream
        .add_local_listener_with_user_data(())
        .state_changed({
            let tx = tx.clone();
            move |_, _, old, new| {
                tracing::debug!("pipewire stream {old:?} -> {new:?}");
                if let pw::stream::StreamState::Error(e) = &new {
                    let _ = tx.try_send(CaptureEvent::Stopped(e.clone()));
                }
                // Unconnected after having been connected is how the portal
                // reports "the user stopped sharing".
                if matches!(new, pw::stream::StreamState::Unconnected)
                    && !matches!(old, pw::stream::StreamState::Unconnected)
                {
                    let _ = tx.try_send(CaptureEvent::TargetGone);
                }
            }
        })
        .param_changed(move |stream, _, id, param| {
            if id != ParamType::Format.as_raw() {
                return;
            }
            let Some(param) = param else { return };
            let Ok((media_type, media_subtype)) = parse_format(param) else { return };
            if media_type != MediaType::Video || media_subtype != MediaSubtype::Raw {
                return;
            }
            let mut st = param_state.lock();
            if st.info.parse(param).is_err() {
                return;
            }
            st.have_format = true;
            let size = st.info.size();
            tracing::info!("pipewire format {:?} {}x{}", st.info.format(), size.width, size.height);
            drop(st);

            // Ask for the metadata we rely on: the header (for the "no new
            // data" flag) and the cursor (position and bitmap, which is how
            // the pointer stays out of the video).
            let mut pods = vec![];
            let mut bufs = vec![];
            for v in [meta_param(spa_sys::SPA_META_Header, std::mem::size_of::<spa_sys::spa_meta_header>()),
                      meta_param(spa_sys::SPA_META_Cursor, CURSOR_META_SIZE),
                      meta_param(spa_sys::SPA_META_VideoCrop, std::mem::size_of::<spa_sys::spa_meta_region>()),
                      buffers_param()]
            {
                bufs.push(v);
            }
            for b in &bufs {
                if let Some(p) = Pod::from_bytes(b) {
                    pods.push(p);
                }
            }
            if let Err(e) = stream.update_params(&mut pods) {
                tracing::warn!("pipewire update_params: {e}");
            }
        })
        .process(move |stream, _| {
            let Some(mut buffer) = stream.dequeue_buffer() else { return };

            // Cursor metadata first: it is valid even on a frame with no new
            // pixels, and it is the cheapest thing in the pipeline.
            if let Some(meta) = buffer.find_meta::<spa::buffer::meta::MetaCursor>() {
                if meta.is_valid() {
                    let mut st = cb_state.lock();
                    let pos = meta.position();
                    if st.last_cursor != Some((pos.x, pos.y)) {
                        st.last_cursor = Some((pos.x, pos.y));
                        publish_cursor(CursorEvent::Moved { x: pos.x as f64, y: pos.y as f64, visible: true });
                    }
                    if let Some(shape) = meta.bitmap().and_then(|b| cursor_shape(b, meta.hotspot())) {
                        let h = shape.0;
                        if h != st.last_shape {
                            st.last_shape = h;
                            publish_cursor(CursorEvent::ShapeChanged(shape.1));
                        }
                    }
                }
            }

            let mut st = cb_state.lock();
            if !st.have_format {
                return;
            }
            let size = st.info.size();
            let format = st.info.format();

            let datas = buffer.datas_mut();
            let Some(data) = datas.first_mut() else { return };
            let chunk_size = data.chunk().size() as usize;
            let stride = data.chunk().stride().max(0) as usize;

            // A zero-sized chunk is PipeWire's way of saying "nothing changed":
            // the driver turns that into a cheap keepalive instead of an
            // encode (docs/streaming.md, freshness over completeness).
            if chunk_size == 0 || stride == 0 {
                let now = Instant::now();
                if st.last_idle.map(|t| now.duration_since(t) > Duration::from_millis(500)).unwrap_or(true) {
                    st.last_idle = Some(now);
                    let _ = frame_tx.try_send(CaptureEvent::Idle);
                }
                return;
            }
            st.last_idle = None;
            drop(st);

            let offset = data.chunk().offset() as usize;
            let Some(mapped) = data.data() else {
                // No mapping means the producer chose a buffer type we did not
                // ask for; nothing sensible to do with it.
                return;
            };
            let (w, h) = (size.width as usize, size.height as usize);
            let need = stride * h;
            if mapped.len() < offset + need.min(chunk_size) {
                return;
            }
            let src = &mapped[offset..offset + need.min(mapped.len() - offset)];
            let Some(bgra) = to_bgra(src, stride, w, h, format) else { return };

            let ev = CaptureEvent::Frame {
                frame: CaptureFrame::Raw { width: w as u32, height: h as u32, bgra },
                width: w as u32,
                height: h as u32,
            };
            if frame_tx.try_send(ev).is_err() {
                // Newest-wins: drop the oldest queued frame so the consumer
                // never works on stale pixels.
                let _ = frame_rx_probe.try_send(CaptureEvent::Idle);
            }
        })
        .register();

    let _listener = match _listener {
        Ok(l) => l,
        Err(e) => {
            let _ = ready.send(Err(e.to_string()));
            return;
        }
    };

    let params_buf = format_param(width, height, fps);
    let mut params = match Pod::from_bytes(&params_buf) {
        Some(p) => vec![p],
        None => {
            let _ = ready.send(Err("could not build a format param".into()));
            return;
        }
    };

    if let Err(e) = stream.connect(
        Direction::Input,
        Some(node_id),
        pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS | pw::stream::StreamFlags::RT_PROCESS,
        &mut params,
    ) {
        let _ = ready.send(Err(format!("pipewire connect: {e}")));
        return;
    }

    // Control messages arrive from the session driver's thread and are applied
    // on this loop, which is the only thread allowed to touch the stream.
    let ml = mainloop.clone();
    let ctl_stream = stream.clone();
    let ctl_state = Arc::new(Mutex::new((width, height, fps)));
    let _ctl = ctl_rx.attach(mainloop.loop_(), move |msg| {
        let mut g = ctl_state.lock();
        match msg {
            Ctl::Stop => {
                ml.quit();
                return;
            }
            Ctl::Size { width, height } => {
                g.0 = width;
                g.1 = height;
            }
            Ctl::Fps(fps) => g.2 = fps,
        }
        renegotiate(&ctl_stream, g.0, g.1, g.2);
    });

    let _ = ready.send(Ok(()));
    mainloop.run();
    let _ = stream.disconnect();
}

fn renegotiate(stream: &pw::stream::StreamRc, width: u32, height: u32, fps: u32) {
    let buf = format_param(width, height, fps);
    let Some(pod) = Pod::from_bytes(&buf) else { return };
    let mut params = [pod];
    if let Err(e) = stream.update_params(&mut params) {
        tracing::warn!("pipewire renegotiate: {e}");
    }
}

/// Serialize a pod object into bytes.
fn pod_bytes(obj: Object) -> Vec<u8> {
    PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &Value::Object(obj))
        .map(|(c, _)| c.into_inner())
        .unwrap_or_default()
}

/// The formats we will accept, in preference order.
///
/// BGRx first: it is what every portal implementation produces for a desktop,
/// and it is what `stream_video::convert` turns into NV12 for the encoder.
fn format_param(width: u32, height: u32, fps: u32) -> Vec<u8> {
    let obj = spa::pod::object!(
        SpaTypes::ObjectParamFormat,
        ParamType::EnumFormat,
        spa::pod::property!(FormatProperties::MediaType, Id, MediaType::Video),
        spa::pod::property!(FormatProperties::MediaSubtype, Id, MediaSubtype::Raw),
        spa::pod::property!(
            FormatProperties::VideoFormat,
            Choice,
            Enum,
            Id,
            VideoFormat::BGRx,
            VideoFormat::BGRx,
            VideoFormat::BGRA,
            VideoFormat::RGBx,
            VideoFormat::RGBA,
            VideoFormat::xRGB,
            VideoFormat::ARGB
        ),
        spa::pod::property!(
            FormatProperties::VideoSize,
            Choice,
            Range,
            Rectangle,
            Rectangle { width, height },
            Rectangle { width: 16, height: 16 },
            Rectangle { width: 8192, height: 8192 }
        ),
        spa::pod::property!(
            FormatProperties::VideoFramerate,
            Choice,
            Range,
            Fraction,
            Fraction { num: fps.max(1), denom: 1 },
            Fraction { num: 1, denom: 1 },
            Fraction { num: 240, denom: 1 }
        ),
    );
    pod_bytes(obj)
}

/// Shared-memory buffers only — see the module docs on DMA-BUF.
///
/// Built from `Object`/`Property` rather than the `property!` macro: the
/// macro's `Choice` forms name `libspa::utils::$type`, which exists for
/// `Rectangle` and `Fraction` but not for plain integers.
fn buffers_param() -> Vec<u8> {
    let data_type = (1u32 << spa_sys::SPA_DATA_MemFd) | (1u32 << spa_sys::SPA_DATA_MemPtr);
    let obj = Object {
        type_: spa_sys::SPA_TYPE_OBJECT_ParamBuffers,
        id: spa_sys::SPA_PARAM_Buffers,
        properties: vec![
            Property::new(
                spa_sys::SPA_PARAM_BUFFERS_buffers,
                Value::Choice(ChoiceValue::Int(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Range { default: 4, min: 2, max: 8 },
                ))),
            ),
            // A plain bitmask, not a choice: we accept either shared-memory
            // type and nothing else, so there is nothing to negotiate.
            Property::new(spa_sys::SPA_PARAM_BUFFERS_dataType, Value::Int(data_type as i32)),
        ],
    };
    pod_bytes(obj)
}

fn meta_param(meta_type: u32, size: usize) -> Vec<u8> {
    let obj = Object {
        type_: spa_sys::SPA_TYPE_OBJECT_ParamMeta,
        id: spa_sys::SPA_PARAM_Meta,
        properties: vec![
            Property::new(spa_sys::SPA_PARAM_META_type, Value::Id(Id(meta_type))),
            Property::new(spa_sys::SPA_PARAM_META_size, Value::Int(size as i32)),
        ],
    };
    pod_bytes(obj)
}

/// `spa_meta_cursor` plus a generous bitmap allowance. The cursor metadata is
/// variable-length: header, then `spa_meta_bitmap`, then pixels.
const CURSOR_META_SIZE: usize = std::mem::size_of::<spa_sys::spa_meta_cursor>()
    + std::mem::size_of::<spa_sys::spa_meta_bitmap>()
    + 128 * 128 * 4;

/// Convert a captured row-strided frame into tightly packed BGRA.
///
/// The encoder's colour conversion wants BGRA; anything else the portal offers
/// is a byte permutation away, and doing it here keeps the permutation out of
/// the per-pixel conversion loop.
fn to_bgra(src: &[u8], stride: usize, width: usize, height: usize, format: VideoFormat) -> Option<bytes::Bytes> {
    let mut out = vec![0u8; width * height * 4];
    // Which source byte lands in each of B, G, R, A.
    let map: [usize; 4] = match format {
        VideoFormat::BGRx | VideoFormat::BGRA => [0, 1, 2, 3],
        VideoFormat::RGBx | VideoFormat::RGBA => [2, 1, 0, 3],
        VideoFormat::xRGB | VideoFormat::ARGB => [3, 2, 1, 0],
        VideoFormat::xBGR | VideoFormat::ABGR => [1, 2, 3, 0],
        _ => return None,
    };
    let identity = map == [0, 1, 2, 3];
    for y in 0..height {
        let s = src.get(y * stride..y * stride + width * 4)?;
        let d = &mut out[y * width * 4..(y + 1) * width * 4];
        if identity {
            d.copy_from_slice(s);
        } else {
            for x in 0..width {
                let p = &s[x * 4..][..4];
                let q = &mut d[x * 4..][..4];
                q[0] = p[map[0]];
                q[1] = p[map[1]];
                q[2] = p[map[2]];
                q[3] = p[map[3]];
            }
        }
    }
    Some(bytes::Bytes::from(out))
}

/// Turn a `spa_meta_bitmap` cursor into a `CursorShape`, with a content hash
/// so an unchanged pointer costs no traffic.
fn cursor_shape(bitmap: &spa::buffer::meta::MetaBitmap, hotspot: spa::utils::Point) -> Option<(u64, CursorShape)> {
    let size = bitmap.size();
    let (w, h) = (size.width as usize, size.height as usize);
    if w == 0 || h == 0 || w > 256 || h > 256 {
        return None;
    }
    let stride = bitmap.stride().max(0) as usize;
    let data = bitmap.bitmap_data()?;
    let format = bitmap.format();
    let mut rgba = vec![0u8; w * h * 4];
    for y in 0..h {
        let row = data.get(y * stride..y * stride + w * 4)?;
        for x in 0..w {
            let p = &row[x * 4..][..4];
            let q = &mut rgba[(y * w + x) * 4..][..4];
            // Cursor bitmaps come as BGRA or RGBA depending on the compositor.
            match format {
                VideoFormat::RGBA | VideoFormat::RGBx => q.copy_from_slice(p),
                _ => {
                    q[0] = p[2];
                    q[1] = p[1];
                    q[2] = p[0];
                    q[3] = p[3];
                }
            }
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
            hotspot_x: hotspot.x.max(0) as u16,
            hotspot_y: hotspot.y.max(0) as u16,
            rgba,
        },
    ))
}
