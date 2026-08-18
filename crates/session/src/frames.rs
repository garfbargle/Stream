//! Host-side frame lifecycle tracking. The host distinguishes encoded /
//! transmitted / received / decoded / presented per frame using explicit
//! client acks, and derives congestion signals from what the client actually
//! consumed — not from what we sent.

use crate::clock::diff_us;
use std::collections::VecDeque;
use stream_protocol::video::{AckMessage, AckStage};
use stream_protocol::FrameId;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameStage {
    Encoded,
    Transmitted,
    Received,
    Decoded,
    Presented,
    Dropped,
}

#[derive(Debug, Clone)]
struct Tracked {
    id: FrameId,
    stage: FrameStage,
    /// host clock µs at encode completion / at send
    encoded_us: u32,
    sent_us: u32,
    keyframe: bool,
    bytes: u32,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct FrameStats {
    /// Bytes of the freshest presented frame, for bitrate attribution.
    pub last_presented_bytes: u32,
    /// Whether the freshest presented frame was a keyframe.
    pub last_presented_keyframe: bool,
    /// Encode→presented time of the freshest presented frame (host clock, µs).
    pub encode_to_presented_us: u32,
    /// Frames the client reported presented, per the last window.
    pub presented: u32,
    pub dropped_by_client: u32,
    /// Highest presented frame.
    pub last_presented: Option<FrameId>,
    /// Client decode queue depth from the freshest ack.
    pub client_decode_queue: u8,
    /// Client decode time (µs) from the freshest ack.
    pub client_decode_us: u16,
    /// Send→presented time of the freshest presented frame (host clock, µs).
    pub transit_us: u32,
    /// Frames in flight (sent, not yet received/decoded/presented/dropped).
    pub in_flight: usize,
}

/// Bounded tracker of recent frames.
pub struct FrameTracker {
    window: VecDeque<Tracked>,
    cap: usize,
    stats: FrameStats,
    /// Newest frame id the client confirmed *holding* as a long-term reference.
    pub acked_reference: Option<FrameId>,
    repair_requested: Option<(FrameId, stream_protocol::video::RepairReason)>,
}

impl FrameTracker {
    pub fn new() -> Self {
        Self { window: VecDeque::with_capacity(256), cap: 256, stats: FrameStats::default(), acked_reference: None, repair_requested: None }
    }

    pub fn on_encoded(&mut self, id: FrameId, keyframe: bool, bytes: u32, now_us: u32) {
        if self.window.len() == self.cap {
            self.window.pop_front();
        }
        self.window.push_back(Tracked { id, stage: FrameStage::Encoded, encoded_us: now_us, sent_us: now_us, keyframe, bytes });
        self.recount();
    }

    pub fn on_sent(&mut self, id: FrameId, now_us: u32) {
        if let Some(t) = self.window.iter_mut().rev().find(|t| t.id == id) {
            t.stage = FrameStage::Transmitted;
            t.sent_us = now_us;
        }
        self.recount();
    }

    /// Feed a client ack. Returns the stage transition applied, if any.
    pub fn on_ack(&mut self, ack: &AckMessage, now_us: u32) -> Option<FrameStage> {
        match ack {
            AckMessage::Frame { frame_id, stage, decode_queue, decode_us, .. } => {
                self.stats.client_decode_queue = *decode_queue;
                if *decode_us > 0 {
                    self.stats.client_decode_us = *decode_us;
                }
                let new_stage = match stage {
                    AckStage::Received => FrameStage::Received,
                    AckStage::Decoded => FrameStage::Decoded,
                    AckStage::Presented => FrameStage::Presented,
                    AckStage::Dropped => FrameStage::Dropped,
                };
                let t = self.window.iter_mut().rev().find(|t| t.id == *frame_id)?;
                // never regress a stage
                if stage_rank(new_stage) <= stage_rank(t.stage) {
                    return None;
                }
                t.stage = new_stage;
                match new_stage {
                    FrameStage::Presented => {
                        self.stats.presented += 1;
                        self.stats.last_presented = Some(*frame_id);
                        self.stats.transit_us = diff_us(t.sent_us, now_us);
                        self.stats.encode_to_presented_us = diff_us(t.encoded_us, now_us);
                        self.stats.last_presented_bytes = t.bytes;
                        self.stats.last_presented_keyframe = t.keyframe;
                    }
                    FrameStage::Dropped => self.stats.dropped_by_client += 1,
                    _ => {}
                }
                self.recount();
                Some(new_stage)
            }
            AckMessage::ReferenceAck { frame_id } => {
                if self.acked_reference.map(|r| frame_id.0 > r.0).unwrap_or(true) {
                    self.acked_reference = Some(*frame_id);
                }
                None
            }
            AckMessage::RepairRequest { last_good, reason } => {
                self.repair_requested = Some((*last_good, *reason));
                None
            }
        }
    }

    /// Take a pending repair request (host encoder answers it).
    pub fn take_repair_request(&mut self) -> Option<(FrameId, stream_protocol::video::RepairReason)> {
        self.repair_requested.take()
    }

    pub fn stats(&self) -> FrameStats {
        self.stats
    }

    /// Frames sent but not yet consumed or dropped — the real "in flight" the
    /// pacer must bound. If this grows, the client is not keeping up, whatever
    /// the socket says.
    pub fn in_flight(&self) -> usize {
        self.stats.in_flight
    }

    fn recount(&mut self) {
        self.stats.in_flight = self
            .window
            .iter()
            .filter(|t| matches!(t.stage, FrameStage::Encoded | FrameStage::Transmitted | FrameStage::Received))
            .count();
    }

    /// Reset the per-interval counters (called by the stats reporter).
    pub fn reset_interval(&mut self) {
        self.stats.presented = 0;
        self.stats.dropped_by_client = 0;
    }
}

impl Default for FrameTracker {
    fn default() -> Self {
        Self::new()
    }
}

fn stage_rank(s: FrameStage) -> u8 {
    match s {
        FrameStage::Encoded => 0,
        FrameStage::Transmitted => 1,
        FrameStage::Received => 2,
        FrameStage::Decoded => 3,
        FrameStage::Presented => 4,
        FrameStage::Dropped => 5,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use stream_protocol::video::RepairReason;
    use stream_protocol::EventId;

    fn ack(id: u32, stage: AckStage) -> AckMessage {
        AckMessage::Frame { frame_id: FrameId(id), stage, client_ts_us: 0, decode_queue: 1, decode_us: 2000, echo: EventId(0) }
    }

    #[test]
    fn lifecycle_and_in_flight() {
        let mut t = FrameTracker::new();
        for i in 0..3 {
            t.on_encoded(FrameId(i), i == 0, 5000, 100 * i);
            t.on_sent(FrameId(i), 100 * i + 10);
        }
        assert_eq!(t.in_flight(), 3);
        t.on_ack(&ack(0, AckStage::Received), 500);
        assert_eq!(t.in_flight(), 3); // received still counts as in flight
        t.on_ack(&ack(0, AckStage::Presented), 600);
        assert_eq!(t.in_flight(), 2);
        assert_eq!(t.stats().last_presented, Some(FrameId(0)));
        assert_eq!(t.stats().transit_us, 600 - 10);
        assert_eq!(t.stats().encode_to_presented_us, 600);
        assert_eq!(t.stats().last_presented_bytes, 5000);
        assert!(t.stats().last_presented_keyframe);
        t.on_ack(&ack(1, AckStage::Dropped), 700);
        assert_eq!(t.in_flight(), 1);
        assert_eq!(t.stats().dropped_by_client, 1);
        // stage never regresses
        assert!(t.on_ack(&ack(0, AckStage::Received), 800).is_none());
    }

    #[test]
    fn reference_and_repair() {
        let mut t = FrameTracker::new();
        t.on_ack(&AckMessage::ReferenceAck { frame_id: FrameId(7) }, 0);
        t.on_ack(&AckMessage::ReferenceAck { frame_id: FrameId(5) }, 0);
        assert_eq!(t.acked_reference, Some(FrameId(7)));
        t.on_ack(&AckMessage::RepairRequest { last_good: FrameId(7), reason: RepairReason::PacketLoss }, 0);
        assert_eq!(t.take_repair_request().unwrap().0, FrameId(7));
        assert!(t.take_repair_request().is_none());
    }
}
