//! Diagnostics snapshots exchanged over the Diagnostics channel and rendered by
//! the client overlay. All fields optional so either side may omit what it
//! cannot measure.

use crate::codec::VideoCodec;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LinkKind {
    Direct,
    Relayed,
}

/// Host-side stats sent to the client ~2×/s.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct HostStats {
    #[serde(default)]
    pub capture_fps: f32,
    #[serde(default)]
    pub encode_fps: f32,
    #[serde(default)]
    pub encode_ms: f32,
    #[serde(default)]
    pub capture_to_encode_ms: f32,
    #[serde(default)]
    pub encoder_queue: u16,
    #[serde(default)]
    pub bitrate_kbps: u32,
    #[serde(default)]
    pub target_bitrate_kbps: u32,
    #[serde(default)]
    pub frames_dropped_stale: u32,
    #[serde(default)]
    pub input_inject_ms: f32,
    #[serde(default)]
    pub input_queue: u16,
    #[serde(default)]
    pub width: u16,
    #[serde(default)]
    pub height: u16,
    #[serde(default)]
    pub display_refresh_hz: u16,
    #[serde(default)]
    pub codec: Option<VideoCodec>,
    #[serde(default)]
    pub hardware_encoder: bool,
    #[serde(default)]
    pub audio_capture_ms: f32,
    #[serde(default)]
    pub idle: bool,
}

/// Client-side stats (kept locally, optionally reported for telemetry).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ClientStats {
    #[serde(default)]
    pub rtt_ms: f32,
    #[serde(default)]
    pub interaction_ms: f32,
    #[serde(default)]
    pub decode_fps: f32,
    #[serde(default)]
    pub render_fps: f32,
    #[serde(default)]
    pub decode_ms: f32,
    #[serde(default)]
    pub decoder_queue: u16,
    #[serde(default)]
    pub frames_dropped_stale: u32,
    #[serde(default)]
    pub frames_incomplete: u32,
    #[serde(default)]
    pub packet_loss_pct: f32,
    #[serde(default)]
    pub recv_bitrate_kbps: u32,
    #[serde(default)]
    pub est_bandwidth_kbps: u32,
    #[serde(default)]
    pub audio_latency_ms: f32,
    #[serde(default)]
    pub link: Option<LinkKind>,
    #[serde(default)]
    pub transport: String,
    #[serde(default)]
    pub reconnects: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum DiagnosticsMessage {
    Host(HostStats),
    Client(ClientStats),
}
