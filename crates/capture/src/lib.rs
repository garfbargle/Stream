//! Platform capture & injection, behind common traits:
//! * `Capturer` — display/window/application video capture with idle detection
//! * `Injector` — keyboard/mouse injection
//! * `Surfaces` — display, window, and application enumeration
//! * `CursorSource` — cursor position/shape events for client-side rendering
//! * `Clipboard` — host clipboard read/write
//!
//! Implementations:
//! * macOS (`platform::macos`): ScreenCaptureKit, VideoToolbox (in
//!   `macos::encoder`), CGEvent, NSPasteboard. Fully implemented.
//! * Windows: Windows Graphics Capture + Media Foundation + SendInput —
//!   planned; the module compiles and reports `Unsupported` (see
//!   docs/platform-notes.md, no silent fakes).
//! * Linux: PipeWire/xdg-desktop-portal + VA-API, uinput/XTest — planned;
//!   reports `Unsupported` likewise.

pub mod platform;

use bytes::Bytes;
use stream_protocol::control::{AppInfo, DisplayInfo, WindowInfo};
use stream_protocol::cursor::CursorShape;
use stream_protocol::input::InputEvent;
use stream_protocol::SurfaceId;
use stream_video::CaptureFrame;

#[derive(Debug, thiserror::Error)]
pub enum CaptureError {
    #[error("permission not granted: {0}")]
    Permission(&'static str),
    #[error("surface not found")]
    NotFound,
    #[error("unsupported on this platform: {0}")]
    Unsupported(&'static str),
    #[error("platform error: {0}")]
    Platform(String),
}
pub type Result<T> = std::result::Result<T, CaptureError>;

/// What to capture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Display(SurfaceId),
    Window(SurfaceId),
    /// An application and its transient surfaces.
    Application { pid: u32 },
}

/// Capture output events.
pub enum CaptureEvent {
    /// A new frame. `content_ts_us` is the platform capture timestamp mapped
    /// to the session clock domain by the driver.
    Frame { frame: CaptureFrame, width: u32, height: u32 },
    /// The platform signalled no change since the last frame (idle): drivers
    /// stop encoding and emit `ControlMessage::Idle` keepalives instead.
    Idle,
    /// Capture target disappeared (window closed, display disconnected).
    TargetGone,
    /// Capture errored and stopped; driver decides whether to restart.
    Stopped(String),
}

/// Live capture session handle. Frames arrive on the channel returned by
/// `start`. Dropping the handle stops capture.
pub trait CaptureSession: Send {
    /// Change output pixel size (the platform scales; aspect preserved by caller).
    fn set_output_size(&mut self, width: u32, height: u32) -> Result<()>;
    /// Change max fps.
    fn set_fps(&mut self, fps: u32) -> Result<()>;
    fn stop(&mut self);
}

pub trait Capturer: Send + Sync {
    /// Start capturing `target`. Frames/events arrive on the returned receiver;
    /// the producer applies backpressure by dropping (capacity 2, newest-wins
    /// per the freshness principle).
    fn start(&self, target: Target, width: u32, height: u32, fps: u32) -> Result<(Box<dyn CaptureSession>, crossbeam_channel::Receiver<CaptureEvent>)>;
    /// Whether screen-capture permission is currently granted.
    fn permission_granted(&self) -> bool;
    /// Ask the OS to prompt (macOS: triggers the Screen Recording prompt).
    fn request_permission(&self);
}

/// Input injection into the host OS.
pub trait Injector: Send + Sync {
    /// Inject an event. Pointer coordinates arrive normalized to the given
    /// target surface; the implementation maps to global coordinates.
    fn inject(&self, ev: &InputEvent, target: Target) -> Result<()>;
    fn permission_granted(&self) -> bool;
    fn request_permission(&self);
}

/// Display / window / application enumeration.
pub trait Surfaces: Send + Sync {
    fn displays(&self) -> Result<Vec<DisplayInfo>>;
    fn windows(&self) -> Result<Vec<WindowInfo>>;
    fn apps(&self) -> Result<Vec<AppInfo>>;
    fn launch_app(&self, app_id: &str) -> Result<()>;
    /// Focus a specific window (remote-app input focus follows the session).
    fn focus_window(&self, id: SurfaceId) -> Result<()>;
}

/// Cursor events for client-side cursor rendering.
pub enum CursorEvent {
    Moved { x: f64, y: f64, visible: bool },
    ShapeChanged(CursorShape),
}

pub trait CursorSource: Send + Sync {
    /// Begin observing; events on the receiver until the sender is dropped.
    fn start(&self) -> Result<crossbeam_channel::Receiver<CursorEvent>>;
}

/// Host clipboard.
pub trait Clipboard: Send + Sync {
    fn read_text(&self) -> Result<Option<String>>;
    fn write_text(&self, s: &str) -> Result<()>;
    fn read_image_png(&self) -> Result<Option<Bytes>>;
    fn write_image_png(&self, png: &[u8]) -> Result<()>;
    /// Monotonic change counter (NSPasteboard.changeCount analog) for polling.
    fn change_count(&self) -> u64;
}

/// Everything a host platform provides, bundled.
pub struct HostPlatform {
    pub capturer: Box<dyn Capturer>,
    pub injector: Box<dyn Injector>,
    pub surfaces: Box<dyn Surfaces>,
    pub cursor: Box<dyn CursorSource>,
    pub clipboard: Box<dyn Clipboard>,
    /// Hardware encoder factory for this platform.
    pub new_encoder: fn(stream_video::EncoderSettings) -> stream_video::Result<Box<dyn stream_video::Encoder>>,
}

/// The current platform's implementation, or `Unsupported` on platforms whose
/// native backend is not yet written.
pub fn host_platform() -> Result<HostPlatform> {
    platform::host_platform()
}
