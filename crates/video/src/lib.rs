//! Video pipeline pieces that are platform-independent: the encoder/decoder
//! traits every platform implements, frame packetization for datagram
//! transport, and the keyframe/repair scheduling policy.
//!
//! Platform encoder implementations live with their platform code:
//! * macOS: `stream-capture` (VideoToolbox)
//! * Android: `MediaCodec` in the Kotlin shell (decode)
//! * Desktop clients: WebCodecs in the Tauri UI layer (decode)

pub mod convert;
pub mod h264;
pub mod packetize;
pub mod policy;

pub use packetize::packetize;
pub use policy::{RepairPolicy, RepairAction};

use bytes::Bytes;
use stream_protocol::codec::VideoCodec;
use stream_protocol::{EventId, FrameId};

#[derive(Debug, thiserror::Error)]
pub enum VideoError {
    #[error("encoder: {0}")]
    Encoder(String),
    #[error("unsupported: {0}")]
    Unsupported(&'static str),
}
pub type Result<T> = std::result::Result<T, VideoError>;

/// A frame delivered by a capturer, ready for encoding. Platform capture code
/// hands the encoder an opaque native surface handle to keep zero-copy paths
/// (macOS: a retained `CVPixelBufferRef`); `Raw` exists for tests and software
/// paths.
pub enum CaptureFrame {
    /// Retained platform surface. Producer retains before constructing;
    /// `NativeSurface` releases on drop via the provided fn.
    Native(NativeSurface),
    Raw { width: u32, height: u32, bgra: Bytes },
}

/// Owned, retained native pixel surface (e.g. CVPixelBufferRef). Send-safe:
/// the underlying platform objects are reference-counted and thread-safe to
/// retain/release.
pub struct NativeSurface {
    ptr: *mut std::ffi::c_void,
    release: unsafe fn(*mut std::ffi::c_void),
}
unsafe impl Send for NativeSurface {}
impl NativeSurface {
    /// Safety: `ptr` must be retained (ownership transfers here) and `release`
    /// must be safe to call once from any thread.
    pub unsafe fn from_retained(ptr: *mut std::ffi::c_void, release: unsafe fn(*mut std::ffi::c_void)) -> Self {
        Self { ptr, release }
    }
    pub fn as_ptr(&self) -> *mut std::ffi::c_void {
        self.ptr
    }
}
impl Drop for NativeSurface {
    fn drop(&mut self) {
        unsafe { (self.release)(self.ptr) }
    }
}

/// An encoded frame out of the encoder.
pub struct EncodedFrame {
    pub frame_id: FrameId,
    pub keyframe: bool,
    pub discardable: bool,
    pub echo: EventId,
    pub capture_ts_us: u32,
    pub width: u16,
    pub height: u16,
    /// Annex-B or length-prefixed per `CodecConfig.annex_b`.
    pub data: Bytes,
    pub encode_us: u32,
}

/// Settings the adaptive controller pushes into a running encoder.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EncoderSettings {
    pub codec: VideoCodec,
    pub width: u16,
    pub height: u16,
    pub bitrate_bps: u64,
    pub fps: u16,
}

/// Platform video encoder. Implementations must be hardware-backed where the
/// platform offers it and report `Unsupported` otherwise — never silently
/// software-encode 4K.
pub trait Encoder: Send {
    /// Reconfigure without dropping the session (bitrate/fps live-apply;
    /// resolution change may reset the codec and force a keyframe).
    fn reconfigure(&mut self, settings: EncoderSettings) -> Result<()>;
    /// Encode one frame. `force_keyframe` per the repair policy.
    fn encode(&mut self, frame: CaptureFrame, frame_id: FrameId, echo: EventId, capture_ts_us: u32, force_keyframe: bool) -> Result<Option<EncodedFrame>>;
    /// Out-of-band codec config (avcC etc.), available after the first encode.
    fn config(&self) -> Option<stream_protocol::video::CodecConfig>;
}
