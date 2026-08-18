//! Control channel messages (CBOR). Negotiation, session setup, display and
//! window enumeration, remote-app surfaces, keepalives.

use crate::audio::AudioConfig;
use crate::codec::{AudioCodec, DesktopMode, VideoCodec};
use crate::{DeviceId, SurfaceId};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Capabilities {
    pub video_codecs: Vec<VideoCodec>,
    pub audio_codecs: Vec<AudioCodec>,
    pub desktop_modes: Vec<DesktopMode>,
    #[serde(default)]
    pub input: InputCapabilities,
    #[serde(default)]
    pub window_streaming: bool,
    #[serde(default)]
    pub app_launch: bool,
    #[serde(default)]
    pub audio: bool,
    #[serde(default)]
    pub microphone: bool,
    #[serde(default)]
    pub clipboard: bool,
    #[serde(default)]
    pub file_transfer: bool,
    #[serde(default)]
    pub diagnostics: bool,
    #[serde(default)]
    pub client_cursor: bool,
    #[serde(default)]
    pub dynamic_resolution: bool,
    #[serde(default)]
    pub max_width: u16,
    #[serde(default)]
    pub max_height: u16,
    /// Free-form feature flags for forward-compatible extensions.
    #[serde(default)]
    pub extensions: Vec<String>,
}

impl Default for Capabilities {
    fn default() -> Self {
        Self {
            video_codecs: vec![VideoCodec::H264],
            audio_codecs: vec![AudioCodec::Opus],
            desktop_modes: vec![DesktopMode::Display],
            input: InputCapabilities::default(),
            window_streaming: false,
            app_launch: false,
            audio: false,
            microphone: false,
            clipboard: true,
            file_transfer: false,
            diagnostics: true,
            client_cursor: true,
            dynamic_resolution: false,
            max_width: 0,
            max_height: 0,
            extensions: vec![],
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InputCapabilities {
    #[serde(default = "t")]
    pub keyboard: bool,
    #[serde(default = "t")]
    pub mouse_absolute: bool,
    #[serde(default = "t")]
    pub mouse_relative: bool,
    #[serde(default)]
    pub touch: bool,
    #[serde(default = "t")]
    pub text: bool,
    #[serde(default = "t")]
    pub horizontal_scroll: bool,
    #[serde(default)]
    pub extra_buttons: bool,
}
fn t() -> bool {
    true
}
impl Default for InputCapabilities {
    fn default() -> Self {
        Self { keyboard: true, mouse_absolute: true, mouse_relative: true, touch: false, text: true, horizontal_scroll: true, extra_buttons: true }
    }
}

/// Result of negotiation, sent by the host in `HelloAck`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Negotiated {
    pub version: u16,
    pub video_codec: VideoCodec,
    pub audio_codec: Option<AudioCodec>,
    pub desktop_modes: Vec<DesktopMode>,
    #[serde(default)]
    pub audio: bool,
    #[serde(default)]
    pub clipboard: bool,
    #[serde(default)]
    pub file_transfer: bool,
    #[serde(default)]
    pub client_cursor: bool,
    #[serde(default)]
    pub window_streaming: bool,
    #[serde(default)]
    pub extensions: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DisplayInfo {
    pub id: SurfaceId,
    pub name: String,
    pub width: u32,
    pub height: u32,
    /// Position in the host's virtual desktop, points.
    pub x: i32,
    pub y: i32,
    pub scale: f32,
    pub refresh_hz: u16,
    pub primary: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WindowInfo {
    pub id: SurfaceId,
    pub app: AppRef,
    pub title: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub visible: bool,
    pub minimized: bool,
    #[serde(default)]
    pub layer: i32,
    #[serde(default)]
    pub display: Option<SurfaceId>,
    /// Owning top-level window for transient surfaces (menus, sheets, dialogs).
    #[serde(default)]
    pub parent: Option<SurfaceId>,
    #[serde(default)]
    pub kind: WindowKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum WindowKind {
    #[default]
    Normal,
    Dialog,
    Sheet,
    Popup,
    Menu,
    Tooltip,
    Utility,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AppRef {
    /// Stable application identifier (bundle id, exe path, desktop-file id).
    pub app_id: String,
    pub pid: u32,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AppInfo {
    pub app_id: String,
    pub name: String,
    #[serde(default, with = "serde_bytes")]
    pub icon_png: Vec<u8>,
    /// Running instances.
    #[serde(default)]
    pub pids: Vec<u32>,
    #[serde(default)]
    pub launchable: bool,
    #[serde(default)]
    pub window_count: u32,
}

/// What the client wants streamed and how large.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DesktopRequest {
    pub mode: DesktopMode,
    /// Display / window / application root surface.
    pub target: Option<SurfaceId>,
    /// Client's available area in device pixels; the host fits the surface
    /// inside this box preserving aspect ratio.
    pub max_width: u16,
    pub max_height: u16,
    /// Preferred fps ceiling.
    #[serde(default)]
    pub max_fps: u16,
    /// Ask the host to change its actual display resolution to match (opt-in).
    #[serde(default)]
    pub dynamic_resolution: bool,
    #[serde(default)]
    pub client_cursor: bool,
    #[serde(default)]
    pub audio: bool,
}

/// Session-level control messages.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ControlMessage {
    // --- negotiation ---
    Hello { version: u16, min_version: u16, device: DeviceId, caps: Capabilities, name: String },
    HelloAck { negotiated: Negotiated, name: String, host_caps: Capabilities },
    Reject { reason: String },

    // --- enumeration ---
    ListDisplays,
    Displays(Vec<DisplayInfo>),
    ListWindows,
    Windows(Vec<WindowInfo>),
    ListApps,
    Apps(Vec<AppInfo>),
    /// Host pushes surface graph changes for the active app/window session.
    WindowChanged(WindowInfo),
    WindowClosed(SurfaceId),

    // --- desktop / app sessions ---
    StartDesktop(DesktopRequest),
    /// Host confirms; carries actual stream size and the surface's host bounds.
    DesktopStarted { width: u16, height: u16, surface: SurfaceId, host_width: u32, host_height: u32 },
    StopDesktop,
    /// Client's viewport changed (window resized, monitor changed).
    Resize { max_width: u16, max_height: u16 },
    /// Switch to another display/window without tearing down the session.
    SwitchTarget { mode: DesktopMode, target: Option<SurfaceId> },
    LaunchApp { app_id: String },
    /// Client focus for remote-app sessions with several surfaces.
    FocusSurface(SurfaceId),

    // --- audio ---
    AudioStart(AudioConfig),
    AudioStop,
    SetVolume { volume: u8, muted: bool },

    // --- liveness ---
    Ping { id: u32, ts_us: u32 },
    Pong { id: u32, ts_us: u32 },
    /// Host: nothing changed; sent instead of frames while the desktop is static.
    Idle { since_frame: u32 },
    KeepAlive,

    // --- lifecycle ---
    /// Client will drop the link but intends to reconnect (network handoff, sleep).
    Suspend,
    Close { reason: String },
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cbor_forward_compat_ignores_unknown_fields() {
        // Encode a superset map by hand: DesktopRequest + unknown "future" key.
        let mut v = std::collections::BTreeMap::new();
        v.insert("mode", ciborium::Value::Text("Display".into()));
        v.insert("target", ciborium::Value::Null);
        v.insert("max_width", ciborium::Value::Integer(1920.into()));
        v.insert("max_height", ciborium::Value::Integer(1080.into()));
        v.insert("future_thing", ciborium::Value::Bool(true));
        let bytes = crate::to_cbor(&v);
        let d: DesktopRequest = crate::from_cbor(&bytes).unwrap();
        assert_eq!(d.max_width, 1920);
        assert!(!d.audio);
    }
    #[test]
    fn hello_roundtrip() {
        let m = ControlMessage::Hello { version: 1, min_version: 1, device: DeviceId([9; 32]), caps: Capabilities::default(), name: "Fold".into() };
        let b = crate::to_cbor(&m);
        let d: ControlMessage = crate::from_cbor(&b).unwrap();
        assert_eq!(m, d);
    }
}
