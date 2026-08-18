//! Keyframe / repair scheduling. Decides *when* the encoder must emit a
//! keyframe or a repair, decoupled from *how* (the encoder's capability).
//!
//! Principles (docs/streaming.md): no periodic keyframe timer at steady state;
//! keyframes are sent on session start, resolution change, and repair
//! requests. Repair requests are budgeted so a lossy link cannot trap the
//! session in keyframe storms — excess requests are answered by intra-refresh
//! (if the encoder supports it) or coalesced.

use std::time::{Duration, Instant};
use stream_protocol::video::RepairReason;
use stream_protocol::FrameId;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepairAction {
    /// Emit a full keyframe now.
    Keyframe,
    /// Ask the encoder for an intra-refresh cycle (partial recovery).
    IntraRefresh,
    /// Nothing (budget exhausted; a refresh/keyframe is already in flight).
    None,
}

pub struct RepairPolicy {
    /// Minimum spacing between full keyframes under repair pressure.
    min_keyframe_gap: Duration,
    last_keyframe: Option<Instant>,
    /// A repair answered but not yet confirmed (client delivered a later frame).
    outstanding: Option<FrameId>,
    encoder_supports_intra_refresh: bool,
    pub keyframes_sent: u64,
    pub refreshes_sent: u64,
    pub coalesced: u64,
}

impl RepairPolicy {
    pub fn new(encoder_supports_intra_refresh: bool) -> Self {
        Self {
            min_keyframe_gap: Duration::from_millis(700),
            last_keyframe: None,
            outstanding: None,
            encoder_supports_intra_refresh,
            keyframes_sent: 0,
            refreshes_sent: 0,
            coalesced: 0,
        }
    }

    /// Session start / codec reset / resolution change: unconditional keyframe.
    pub fn force_keyframe(&mut self, now: Instant) {
        self.last_keyframe = Some(now);
        self.keyframes_sent += 1;
        self.outstanding = None;
    }

    /// A repair request arrived from the client.
    pub fn on_repair_request(&mut self, _last_good: FrameId, reason: RepairReason, next_frame: FrameId, now: Instant) -> RepairAction {
        // Already answering? Coalesce until the answer had a chance to land.
        if let Some(out) = self.outstanding {
            if next_frame.0.saturating_sub(out.0) < 30 {
                self.coalesced += 1;
                return RepairAction::None;
            }
        }
        let key_ok = self.last_keyframe.map(|t| now.duration_since(t) >= self.min_keyframe_gap).unwrap_or(true);
        let action = match reason {
            // Decoder reset / resume: references are gone entirely — only a keyframe helps.
            RepairReason::DecoderReset | RepairReason::Resume => {
                if key_ok {
                    RepairAction::Keyframe
                } else {
                    RepairAction::None
                }
            }
            // Loss / decode error: prefer partial recovery.
            RepairReason::PacketLoss | RepairReason::DecodeError => {
                if self.encoder_supports_intra_refresh {
                    RepairAction::IntraRefresh
                } else if key_ok {
                    RepairAction::Keyframe
                } else {
                    RepairAction::None
                }
            }
        };
        match action {
            RepairAction::Keyframe => {
                self.last_keyframe = Some(now);
                self.keyframes_sent += 1;
                self.outstanding = Some(next_frame);
            }
            RepairAction::IntraRefresh => {
                self.refreshes_sent += 1;
                self.outstanding = Some(next_frame);
            }
            RepairAction::None => {
                self.coalesced += 1;
            }
        }
        action
    }

    /// The client acknowledged (decoded/presented) a frame at or beyond the
    /// outstanding repair — recovery confirmed.
    pub fn on_client_progress(&mut self, frame: FrameId) {
        if let Some(out) = self.outstanding {
            if frame.0 >= out.0 {
                self.outstanding = None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loss_prefers_intra_refresh() {
        let mut p = RepairPolicy::new(true);
        let now = Instant::now();
        assert_eq!(p.on_repair_request(FrameId(10), RepairReason::PacketLoss, FrameId(12), now), RepairAction::IntraRefresh);
        // storm of further requests coalesces
        assert_eq!(p.on_repair_request(FrameId(10), RepairReason::PacketLoss, FrameId(13), now), RepairAction::None);
        assert_eq!(p.coalesced, 1);
        // client progressed past the repair → next request acts again
        p.on_client_progress(FrameId(14));
        assert_eq!(p.on_repair_request(FrameId(14), RepairReason::PacketLoss, FrameId(15), now), RepairAction::IntraRefresh);
    }

    #[test]
    fn keyframe_rate_limited_without_intra_refresh() {
        let mut p = RepairPolicy::new(false);
        let t0 = Instant::now();
        assert_eq!(p.on_repair_request(FrameId(1), RepairReason::PacketLoss, FrameId(2), t0), RepairAction::Keyframe);
        p.on_client_progress(FrameId(40));
        // still inside min gap → suppressed
        assert_eq!(p.on_repair_request(FrameId(40), RepairReason::PacketLoss, FrameId(41), t0 + Duration::from_millis(100)), RepairAction::None);
        // after the gap → allowed
        assert_eq!(p.on_repair_request(FrameId(40), RepairReason::PacketLoss, FrameId(80), t0 + Duration::from_millis(800)), RepairAction::Keyframe);
    }

    #[test]
    fn decoder_reset_needs_keyframe_even_with_refresh_support() {
        let mut p = RepairPolicy::new(true);
        let now = Instant::now();
        assert_eq!(p.on_repair_request(FrameId(0), RepairReason::DecoderReset, FrameId(1), now), RepairAction::Keyframe);
    }
}
