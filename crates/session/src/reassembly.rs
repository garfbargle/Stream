//! Client-side video packet reassembly with freshness policy: keep at most a
//! couple of frames in progress, deliver complete frames in order when cheap,
//! but *never* wait for an old frame when a newer complete frame exists —
//! unless the old frame is a reference the newer one needs (keyframes gate).

use bytes::{Bytes, BytesMut};
use std::collections::BTreeMap;
use stream_protocol::video::{flags, VideoPacket};
use stream_protocol::{EventId, FrameId};

pub struct ReassembledFrame {
    pub frame_id: FrameId,
    pub keyframe: bool,
    pub discardable: bool,
    pub echo: EventId,
    pub capture_ts_us: u32,
    pub width: u16,
    pub height: u16,
    pub data: Bytes,
}

struct Partial {
    count: u16,
    got: u16,
    flags: u8,
    echo: EventId,
    capture_ts_us: u32,
    width: u16,
    height: u16,
    parts: Vec<Option<Bytes>>,
    first_seen_us: u32,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReassemblyStats {
    pub delivered: u64,
    pub dropped_stale: u64,
    pub dropped_incomplete: u64,
    /// A gap was detected that requires repair (non-discardable frame lost).
    pub repair_needed: u64,
}

pub struct Reassembler {
    partials: BTreeMap<u32, Partial>,
    /// Highest frame id delivered to the decoder.
    delivered_up_to: Option<u32>,
    max_partials: usize,
    /// Drop a partial older than this (µs) once newer complete frames exist.
    stale_us: u32,
    stats: ReassemblyStats,
    /// Set when a non-discardable frame was skipped ⇒ decoder refs broken.
    needs_repair: bool,
}

impl Reassembler {
    pub fn new() -> Self {
        Self { partials: BTreeMap::new(), delivered_up_to: None, max_partials: 4, stale_us: 200_000, stats: ReassemblyStats::default(), needs_repair: false }
    }

    /// Reset on stream restart (`VideoControl::Reset`).
    pub fn reset(&mut self) {
        self.partials.clear();
        self.delivered_up_to = None;
        self.needs_repair = false;
    }

    pub fn stats(&self) -> ReassemblyStats {
        self.stats
    }

    /// True when a lost non-discardable frame broke the decode chain and the
    /// host should be asked for repair. Cleared by `clear_repair` once the
    /// request is sent (or a keyframe arrives).
    pub fn needs_repair(&self) -> bool {
        self.needs_repair
    }
    pub fn clear_repair(&mut self) {
        self.needs_repair = false;
    }
    pub fn last_delivered(&self) -> Option<FrameId> {
        self.delivered_up_to.map(FrameId)
    }

    /// Ingest one packet; returns frames now ready for the decoder (possibly
    /// several, in id order).
    pub fn ingest(&mut self, p: VideoPacket, now_us: u32) -> Vec<ReassembledFrame> {
        // Old frame we already passed? Drop instantly.
        if let Some(d) = self.delivered_up_to {
            if p.frame_id.0 <= d {
                self.stats.dropped_stale += 1;
                return vec![];
            }
        }
        let id = p.frame_id.0;
        let entry = self.partials.entry(id).or_insert_with(|| Partial {
            count: p.count,
            got: 0,
            flags: p.flags,
            echo: p.echo,
            capture_ts_us: p.capture_ts_us,
            width: p.width,
            height: p.height,
            parts: vec![None; p.count as usize],
            first_seen_us: now_us,
        });
        if (p.index as usize) < entry.parts.len() && entry.parts[p.index as usize].is_none() {
            entry.parts[p.index as usize] = Some(p.payload);
            entry.got += 1;
        }
        self.evict(now_us);
        self.drain()
    }

    /// Enforce bounds: too many partials or stale partials behind a newer
    /// complete frame are discarded (freshness beats completeness).
    fn evict(&mut self, now_us: u32) {
        // Newest complete frame id, if any.
        let newest_complete = self.partials.iter().rev().find(|(_, p)| p.got == p.count).map(|(&id, _)| id);
        let mut to_drop = vec![];
        for (&id, p) in self.partials.iter() {
            let incomplete = p.got < p.count;
            if !incomplete {
                continue;
            }
            let superseded = newest_complete.map(|n| n > id).unwrap_or(false);
            let stale = now_us.wrapping_sub(p.first_seen_us) > self.stale_us;
            if superseded && stale {
                to_drop.push(id);
            }
        }
        // Hard cap: drop oldest incomplete when over budget.
        while self.partials.len() > self.max_partials {
            if let Some((&id, p)) = self.partials.iter().find(|(_, p)| p.got < p.count) {
                if p.flags & flags::DISCARDABLE == 0 {
                    self.needs_repair = true;
                    self.stats.repair_needed += 1;
                }
                self.partials.remove(&id);
                self.stats.dropped_incomplete += 1;
            } else {
                break;
            }
        }
        for id in to_drop {
            if let Some(p) = self.partials.remove(&id) {
                if p.flags & flags::DISCARDABLE == 0 {
                    self.needs_repair = true;
                    self.stats.repair_needed += 1;
                }
                self.stats.dropped_incomplete += 1;
            }
        }
    }

    fn drain(&mut self) -> Vec<ReassembledFrame> {
        let mut out = vec![];
        loop {
            let Some((&id, p)) = self.partials.iter().next() else { break };
            let complete = p.got == p.count;
            if complete {
                let expected_next = self.delivered_up_to.map(|d| d + 1);
                let in_order = expected_next.map(|e| id == e).unwrap_or(true);
                let is_key = p.flags & flags::KEYFRAME != 0;
                // Deliver if in order, or if it's a keyframe (which re-anchors
                // the decoder regardless of gaps).
                if in_order || is_key {
                    let p = self.partials.remove(&id).unwrap();
                    let mut data = BytesMut::with_capacity(p.parts.iter().map(|x| x.as_ref().map(|b| b.len()).unwrap_or(0)).sum());
                    for part in p.parts.into_iter() {
                        data.extend_from_slice(&part.expect("complete"));
                    }
                    if is_key {
                        self.needs_repair = false;
                    } else if !in_order {
                        unreachable!()
                    }
                    // Skipping over a gap to reach a keyframe: mark skipped ids.
                    self.delivered_up_to = Some(id);
                    self.stats.delivered += 1;
                    out.push(ReassembledFrame {
                        frame_id: FrameId(id),
                        keyframe: is_key,
                        discardable: p.flags & flags::DISCARDABLE != 0,
                        echo: p.echo,
                        capture_ts_us: p.capture_ts_us,
                        width: p.width,
                        height: p.height,
                        data: data.freeze(),
                    });
                    // drop any partials at or below the delivered id (stale now)
                    let stale: Vec<u32> = self.partials.range(..=id).map(|(&k, _)| k).collect();
                    for k in stale {
                        self.partials.remove(&k);
                        self.stats.dropped_stale += 1;
                    }
                    continue;
                }
                // Complete but out of order (a predecessor is missing):
                // if the predecessor partial no longer exists, it's lost —
                // this frame depends on it (not a keyframe) so decoding it
                // would corrupt. Deliver anyway only when marked discardable-
                // safe chains are unknown; better: mark repair and deliver to
                // keep freshness (decoder tolerates or client requests repair).
                let missing_pred = expected_next.map(|e| !self.partials.contains_key(&e)).unwrap_or(false);
                if missing_pred {
                    self.needs_repair = true;
                    self.stats.repair_needed += 1;
                    let p = self.partials.remove(&id).unwrap();
                    let mut data = BytesMut::new();
                    for part in p.parts.into_iter() {
                        data.extend_from_slice(&part.expect("complete"));
                    }
                    self.delivered_up_to = Some(id);
                    self.stats.delivered += 1;
                    out.push(ReassembledFrame {
                        frame_id: FrameId(id),
                        keyframe: false,
                        discardable: p.flags & flags::DISCARDABLE != 0,
                        echo: p.echo,
                        capture_ts_us: p.capture_ts_us,
                        width: p.width,
                        height: p.height,
                        data: data.freeze(),
                    });
                    continue;
                }
                break; // predecessor still assembling; wait (bounded by evict)
            } else {
                break; // oldest is incomplete; wait (bounded by evict)
            }
        }
        out
    }
}

impl Default for Reassembler {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use stream_protocol::codec::VideoCodec;

    fn pkt(frame: u32, index: u16, count: u16, fl: u8) -> VideoPacket {
        VideoPacket {
            frame_id: FrameId(frame),
            index,
            count,
            flags: fl,
            codec: VideoCodec::H264,
            echo: EventId(frame),
            capture_ts_us: frame * 1000,
            width: 640,
            height: 480,
            payload: Bytes::from(vec![frame as u8, index as u8]),
        }
    }

    #[test]
    fn in_order_delivery() {
        let mut r = Reassembler::new();
        assert!(r.ingest(pkt(1, 0, 2, flags::KEYFRAME), 0).is_empty());
        let f = r.ingest(pkt(1, 1, 2, flags::KEYFRAME), 10);
        assert_eq!(f.len(), 1);
        assert!(f[0].keyframe);
        assert_eq!(f[0].data.len(), 4);
        let f = r.ingest(pkt(2, 0, 1, 0), 20);
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].frame_id, FrameId(2));
    }

    #[test]
    fn reordered_packets_within_frame() {
        let mut r = Reassembler::new();
        assert!(r.ingest(pkt(1, 1, 2, flags::KEYFRAME), 0).is_empty());
        let f = r.ingest(pkt(1, 0, 2, flags::KEYFRAME), 1);
        assert_eq!(f.len(), 1);
        assert_eq!(&f[0].data[..], &[1, 0, 1, 1]);
    }

    #[test]
    fn keyframe_skips_gap() {
        let mut r = Reassembler::new();
        r.ingest(pkt(1, 0, 1, flags::KEYFRAME), 0);
        // frame 2 lost entirely; keyframe 3 arrives
        let f = r.ingest(pkt(3, 0, 1, flags::KEYFRAME), 10);
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].frame_id, FrameId(3));
        assert!(!r.needs_repair());
        // late frame 2 is stale now
        assert!(r.ingest(pkt(2, 0, 1, 0), 20).is_empty());
        assert_eq!(r.stats().dropped_stale, 1);
    }

    #[test]
    fn lost_reference_triggers_repair() {
        let mut r = Reassembler::new();
        r.ingest(pkt(1, 0, 1, flags::KEYFRAME), 0);
        // frame 2 (reference) lost; frame 3 (delta, complete) arrives
        let f = r.ingest(pkt(3, 0, 1, 0), 10);
        // delivered for freshness, but repair flagged
        assert_eq!(f.len(), 1);
        assert!(r.needs_repair());
        r.clear_repair();
        // keyframe clears the condition
        let f = r.ingest(pkt(4, 0, 1, flags::KEYFRAME), 20);
        assert_eq!(f.len(), 1);
        assert!(!r.needs_repair());
    }

    #[test]
    fn stale_incomplete_dropped_when_superseded() {
        let mut r = Reassembler::new();
        r.ingest(pkt(1, 0, 1, flags::KEYFRAME), 0);
        // frame 2 partially arrives (1 of 2), then time passes and frame 3 completes
        r.ingest(pkt(2, 0, 2, 0), 1000);
        let f = r.ingest(pkt(3, 0, 1, flags::KEYFRAME), 300_000);
        assert_eq!(f.len(), 1, "newer keyframe must not wait behind stale partial");
        assert_eq!(f[0].frame_id, FrameId(3));
        assert!(r.stats().dropped_incomplete >= 1);
    }

    #[test]
    fn partial_cap_bounds_memory() {
        let mut r = Reassembler::new();
        for i in 1..=10u32 {
            r.ingest(pkt(i, 0, 2, 0), i);
        }
        assert!(r.stats().dropped_incomplete >= 6);
    }
}
