//! Host audio capture → Opus → Audio datagrams.
//!
//! Status: the pipeline slot exists (channel, packet format, negotiation flag)
//! but platform system-audio capture is not yet implemented on any host OS —
//! macOS requires a CoreAudio tap (ScreenCaptureKit audio or an audio-server
//! plugin), which is tracked in docs/platform-notes.md. The host advertises
//! `audio: false` in its capabilities until this lands, so clients never
//! expect an audio stream that cannot arrive. No fake silence is generated.

pub const AUDIO_IMPLEMENTED: bool = false;
