//! UniFFI surface for the Android client (and any future mobile shell).
//!
//! The Kotlin layer supplies: the identity seed (wrapped by Android Keystore),
//! a `MobileEvents` listener, and — per session — a `MobileVideoSink` fed
//! straight into `MediaCodec` and a `MobileCursorSink` for the locally
//! rendered pointer. Input flows down through `MobileSession` methods that
//! translate Android semantics into protocol events (HID usages, normalized
//! coordinates, modifier remapping for the selected scheme).

use parking_lot::Mutex;
use std::sync::Arc;
use stream_clientcore::{Client, ClientCommand, ClientConfig, ClientEvent, CursorOut, SessionControl, VideoFrameOut};
use stream_input::{ModifierScheme, ModMap};
use stream_protocol::input::{InputEvent, Modifiers, MouseButton, TouchPhase};
use tokio::sync::mpsc;

uniffi::setup_scaffolding!();

#[derive(Debug, thiserror::Error, uniffi::Error)]
pub enum MobileError {
    #[error("{msg}")]
    Failed { msg: String },
}
impl From<stream_clientcore::ClientError> for MobileError {
    fn from(e: stream_clientcore::ClientError) -> Self {
        Self::Failed { msg: e.to_string() }
    }
}
type Result<T> = std::result::Result<T, MobileError>;

/// App-wide events, JSON-encoded (same shapes as the desktop UI events).
#[uniffi::export(with_foreign)]
pub trait MobileEvents: Send + Sync {
    /// kind: registered | computers | paired | pairing_failed |
    /// enrollment_opened | enrollment_claimed | enrollment_failed |
    /// session_ready | session_ended | error. `json` carries the payload.
    fn on_event(&self, kind: String, json: String);
}

/// Encoded video for MediaCodec.
#[uniffi::export(with_foreign)]
pub trait MobileVideoSink: Send + Sync {
    /// H.264 avcC extradata (length-prefixed NALs follow the same convention).
    fn on_config(&self, width: u16, height: u16, extradata: Vec<u8>, annex_b: bool);
    fn on_frame(&self, frame_id: u32, keyframe: bool, echo: u32, data: Vec<u8>);
    fn on_reset(&self);
}

#[uniffi::export(with_foreign)]
pub trait MobileCursorSink: Send + Sync {
    fn on_position(&self, x_norm: f32, y_norm: f32, visible: bool, shape_id: u16);
    fn on_shape(&self, id: u16, width: u16, height: u16, hotspot_x: u16, hotspot_y: u16, rgba: Vec<u8>);
}

fn rt() -> &'static tokio::runtime::Runtime {
    static RT: std::sync::OnceLock<tokio::runtime::Runtime> = std::sync::OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .thread_name("stream-core")
            .build()
            .expect("tokio runtime")
    })
}

/// The app-lifetime client object.
#[derive(uniffi::Object)]
pub struct MobileClient {
    commands: mpsc::Sender<ClientCommand>,
    client: Arc<Client>,
    pending: Arc<Mutex<Option<stream_clientcore::SessionIo>>>,
}

#[uniffi::export]
impl MobileClient {
    /// `seed`: 32-byte identity seed from the Kotlin secure store.
    /// `data_dir`: app files dir. `api_base`: service URL.
    #[uniffi::constructor]
    pub fn new(api_base: String, device_name: String, data_dir: String, seed: Vec<u8>, events: Arc<dyn MobileEvents>) -> Result<Arc<Self>> {
        init_logging();
        let seed: [u8; 32] = seed.try_into().map_err(|_| MobileError::Failed { msg: "seed must be 32 bytes".into() })?;
        let _guard = rt().enter();
        let (ev_tx, mut ev_rx) = mpsc::channel(64);
        let config = ClientConfig { api_base, device_name, data_dir: data_dir.into(), bind: ClientConfig::default_bind(), allow_direct: true, stun_servers: ClientConfig::default_stun_servers() };
        let client = Client::with_seed(config, seed, ev_tx)?;
        let (cmd_tx, cmd_rx) = mpsc::channel(16);
        rt().spawn(client.clone().run(cmd_rx));
        let pending: Arc<Mutex<Option<stream_clientcore::SessionIo>>> = Arc::new(Mutex::new(None));
        let pending2 = pending.clone();
        rt().spawn(async move {
            while let Some(ev) = ev_rx.recv().await {
                let (kind, json) = match ev {
                    ClientEvent::Registered { device_id } => ("registered", serde_json::json!({"device_id": device_id.to_hex()})),
                    ClientEvent::Computers(list) => ("computers", serde_json::to_value(&list).unwrap_or_default()),
                    ClientEvent::Paired { host } => ("paired", serde_json::json!({"name": host.name, "device_id": host.id.to_hex()})),
                    ClientEvent::PairingFailed(e) => ("pairing_failed", serde_json::json!({"reason": e})),
                    ClientEvent::EnrollmentOpened { enroll_id, code, install, expires_in_secs } => (
                        "enrollment_opened",
                        serde_json::json!({
                            "enroll_id": enroll_id,
                            "code": code,
                            "install_unix": install.unix,
                            "install_windows": install.windows,
                            "expires_in_secs": expires_in_secs,
                        }),
                    ),
                    ClientEvent::EnrollmentClaimed { name, platform } => {
                        ("enrollment_claimed", serde_json::json!({"name": name, "platform": platform}))
                    }
                    ClientEvent::EnrollmentFailed(e) => ("enrollment_failed", serde_json::json!({"reason": e})),
                    ClientEvent::SessionReady { device_id, io } => {
                        *pending2.lock() = Some(io);
                        ("session_ready", serde_json::json!({"device_id": device_id}))
                    }
                    ClientEvent::SessionState { device_id, state } => ("session_state", serde_json::json!({"device_id": device_id, "state": state})),
                    ClientEvent::SessionEnded { device_id, reason } => ("session_ended", serde_json::json!({"device_id": device_id, "reason": reason})),
                    ClientEvent::Error(e) => ("error", serde_json::json!({"message": e})),
                };
                events.on_event(kind.into(), json.to_string());
            }
        });
        Ok(Arc::new(Self { commands: cmd_tx, client, pending }))
    }

    pub fn device_id(&self) -> String {
        self.client.device_id().to_hex()
    }

    pub fn pair(&self, code: String) {
        let _ = self.commands.try_send(ClientCommand::Pair { code });
    }

    /// Set up a computer that has no host on it yet. Answers with an
    /// `enrollment_opened` event carrying the command to run on that computer,
    /// then `enrollment_claimed` and finally `paired` as it proceeds.
    pub fn start_enrollment(&self) {
        let _ = self.commands.try_send(ClientCommand::StartEnrollment);
    }

    /// Abandon the enrollment in flight, voiding the command on screen.
    pub fn cancel_enrollment(&self) {
        let _ = self.commands.try_send(ClientCommand::CancelEnrollment);
    }

    pub fn connect(&self, device_id: String, max_width: u16, max_height: u16) {
        let _ = self.commands.try_send(ClientCommand::Connect { device_id, max_width, max_height });
    }

    pub fn forget(&self, device_id: String) {
        let _ = self.commands.try_send(ClientCommand::Forget { device_id });
    }

    pub fn refresh(&self) {
        let _ = self.commands.try_send(ClientCommand::RefreshComputers);
    }

    /// After `session_ready`: claim the session, attaching the sinks.
    pub fn open_session(&self, video: Arc<dyn MobileVideoSink>, cursor: Arc<dyn MobileCursorSink>) -> Result<Arc<MobileSession>> {
        let io = self.pending.lock().take().ok_or(MobileError::Failed { msg: "no pending session".into() })?;
        let (mut video_rx, mut cursor_rx, control) = io.split();
        rt().spawn(async move {
            while let Some(f) = video_rx.recv().await {
                match f {
                    VideoFrameOut::Config { width, height, extradata, annex_b, .. } => video.on_config(width, height, extradata, annex_b),
                    VideoFrameOut::Frame { frame_id, keyframe, data, echo, .. } => video.on_frame(frame_id, keyframe, echo, data.to_vec()),
                    VideoFrameOut::Reset => video.on_reset(),
                }
            }
        });
        rt().spawn(async move {
            while let Some(c) = cursor_rx.recv().await {
                match c {
                    CursorOut::Position { x_norm, y_norm, visible, shape_id } => cursor.on_position(x_norm, y_norm, visible, shape_id),
                    CursorOut::Shape { id, width, height, hotspot_x, hotspot_y, rgba } => cursor.on_shape(id, width, height, hotspot_x, hotspot_y, rgba),
                }
            }
        });
        Ok(Arc::new(MobileSession {
            control,
            modmap: Mutex::new(ModifierScheme::Identity.map()),
            origin: self.client.device_id(),
            clip_seq: std::sync::atomic::AtomicU64::new(1),
        }))
    }
}

/// One live session. All methods are non-blocking (input priority).
#[derive(uniffi::Object)]
pub struct MobileSession {
    control: SessionControl,
    modmap: Mutex<ModMap>,
    origin: stream_protocol::DeviceId,
    clip_seq: std::sync::atomic::AtomicU64,
}

/// Modifier scheme selection for the session (see `stream-input`).
#[derive(uniffi::Enum)]
pub enum MobileModScheme {
    Identity,
    PcToMac,
    MacToPc,
}

#[uniffi::export]
impl MobileSession {
    pub fn set_mod_scheme(&self, scheme: MobileModScheme) {
        let s = match scheme {
            MobileModScheme::Identity => ModifierScheme::Identity,
            MobileModScheme::PcToMac => ModifierScheme::PcToMac,
            MobileModScheme::MacToPc => ModifierScheme::MacToPc,
        };
        *self.modmap.lock() = s.map();
    }

    /// Physical key. Prefers the evdev `scanCode`; falls back to `keyCode`.
    /// Returns the event id (0 if the key could not be mapped).
    pub fn key(&self, scan_code: u32, key_code: i32, down: bool, repeat: bool, meta_shift: bool, meta_ctrl: bool, meta_alt: bool, meta_meta: bool) -> u32 {
        let hid = stream_input::android::evdev_to_hid(scan_code as u16)
            .or_else(|| stream_input::android::keycode_to_hid(key_code));
        let Some(hid) = hid else { return 0 };
        let map = *self.modmap.lock();
        let code = map.apply_key(hid);
        let mods = (meta_shift as u8 * Modifiers::SHIFT)
            | (meta_ctrl as u8 * Modifiers::CTRL)
            | (meta_alt as u8 * Modifiers::ALT)
            | (meta_meta as u8 * Modifiers::META);
        let mods = Modifiers(map.apply_mods(mods));
        self.control.send_input(InputEvent::Key { code, down, repeat, mods })
    }

    /// Committed text (IME / software keyboard).
    pub fn text(&self, text: String) -> u32 {
        self.control.send_input(InputEvent::Text { text })
    }

    /// Absolute pointer, normalized 0..=65535 within the video surface.
    pub fn mouse_move(&self, x: u16, y: u16) -> u32 {
        self.control.send_input(InputEvent::MouseMove { x, y })
    }

    /// Relative pointer motion (pointer capture), remote pixels.
    pub fn mouse_rel(&self, dx: i16, dy: i16) -> u32 {
        self.control.send_input(InputEvent::MouseRel { dx, dy })
    }

    /// button: 0 left, 1 right, 2 middle, 3 back, 4 forward.
    pub fn mouse_button(&self, button: u8, down: bool) -> u32 {
        let Some(button) = MouseButton::from_u8(button) else { return 0 };
        self.control.send_input(InputEvent::MouseButton { button, down })
    }

    /// Scroll in 1/120 detents (or precise pixel deltas).
    pub fn wheel(&self, dx: i16, dy: i16, precise: bool) -> u32 {
        self.control.send_input(InputEvent::Wheel { dx, dy, precise })
    }

    /// phase: 0 down, 1 move, 2 up, 3 cancel.
    pub fn touch(&self, id: u8, phase: u8, x: u16, y: u16, pressure: u8) -> u32 {
        let Some(phase) = TouchPhase::from_u8(phase) else { return 0 };
        self.control.send_input(InputEvent::Touch { id, phase, x, y, pressure })
    }

    pub fn release_all(&self) {
        self.control.send_input(InputEvent::ReleaseAll);
    }

    pub fn ack_decoded(&self, frame_id: u32, queue: u8, decode_us: u32) {
        self.control.ack_decoded(frame_id, queue, decode_us);
    }

    pub fn ack_presented(&self, frame_id: u32, echo: u32) {
        self.control.ack_presented(frame_id, echo);
    }

    pub fn request_repair(&self, last_good: u32) {
        self.control.request_repair(last_good);
    }

    pub fn resize(&self, max_width: u16, max_height: u16) {
        self.control.resize(max_width, max_height);
    }

    pub fn switch_display(&self, surface_id: u64) {
        self.control.switch_display(surface_id);
    }

    pub fn send_clipboard_text(&self, text: String) {
        let seq = self.clip_seq.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.control.send_clipboard_text(text, self.origin, seq);
    }

    /// JSON `SessionStats` for the diagnostics overlay.
    pub fn stats_json(&self) -> String {
        serde_json::to_string(&self.control.stats()).unwrap_or_else(|_| "{}".into())
    }

    pub fn is_closed(&self) -> bool {
        self.control.is_closed()
    }

    pub fn disconnect(&self, reason: String) {
        self.control.disconnect(&reason);
    }
}

/// Generate a fresh 32-byte identity seed (Kotlin wraps & stores it).
#[uniffi::export]
pub fn generate_seed() -> Vec<u8> {
    stream_crypto_seed()
}

fn stream_crypto_seed() -> Vec<u8> {
    use rand_seed::fill;
    let mut b = vec![0u8; 32];
    fill(&mut b);
    b
}

mod rand_seed {
    pub fn fill(b: &mut [u8]) {
        // getrandom via std: acceptable dependency-free CSPRNG source.
        use std::io::Read;
        if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
            if f.read_exact(b).is_ok() {
                return;
            }
        }
        // Fallback (non-Android dev hosts without /dev/urandom are not supported).
        panic!("no secure randomness source");
    }
}

fn init_logging() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        #[cfg(target_os = "android")]
        {
            let _ = tracing_subscriber::fmt()
                .with_env_filter("info,stream_clientcore=debug,stream_transport=debug")
                .with_ansi(false)
                .with_writer(logcat::MakeLogcat)
                .try_init();
        }
        #[cfg(not(target_os = "android"))]
        {
            let _ = tracing_subscriber::fmt().with_env_filter("info").try_init();
        }
    });
}

/// Minimal logcat sink. The `tracing-logcat` crate does not compile on current
/// Rust, and this is all we need from it: line-buffered writes to Android's
/// log with a fixed tag.
#[cfg(target_os = "android")]
mod logcat {
    use std::ffi::CString;
    use std::io::Write;

    const INFO: i32 = 4;
    const TAG: &[u8] = b"stream\0";

    extern "C" {
        fn __android_log_write(prio: i32, tag: *const std::ffi::c_char, text: *const std::ffi::c_char) -> i32;
    }

    pub struct Logcat(Vec<u8>);

    impl Write for Logcat {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.extend_from_slice(buf);
            // Emit whole lines; logcat entries are line-oriented.
            while let Some(nl) = self.0.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = self.0.drain(..=nl).take(nl).collect();
                if let Ok(text) = CString::new(line) {
                    // SAFETY: both pointers are valid NUL-terminated strings.
                    unsafe { __android_log_write(INFO, TAG.as_ptr().cast(), text.as_ptr()) };
                }
            }
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            if !self.0.is_empty() {
                if let Ok(text) = CString::new(std::mem::take(&mut self.0)) {
                    // SAFETY: as above.
                    unsafe { __android_log_write(INFO, TAG.as_ptr().cast(), text.as_ptr()) };
                }
            }
            Ok(())
        }
    }

    impl Drop for Logcat {
        fn drop(&mut self) {
            let _ = self.flush();
        }
    }

    #[derive(Clone, Copy)]
    pub struct MakeLogcat;
    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for MakeLogcat {
        type Writer = Logcat;
        fn make_writer(&'a self) -> Self::Writer {
            Logcat(Vec::with_capacity(256))
        }
    }
}
