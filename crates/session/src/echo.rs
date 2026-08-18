//! Interaction latency: input creation → network → host inject → capture →
//! encode → transmit → decode → present.
//!
//! Host side (`EchoStamper`): remembers the newest injected input event id.
//! Every encoded frame carries that id (`echo`), meaning "this frame was
//! captured after that event was injected".
//!
//! Client side (`InteractionLatency`): remembers send timestamps of recent
//! input events; when a frame with `echo = id` is *presented*, the elapsed
//! time since that event was created is the end-to-end interaction latency.

use crate::clock::diff_us;
use std::collections::VecDeque;
use stream_protocol::EventId;

/// Host: stamps outgoing frames with the newest injected event.
#[derive(Debug, Default)]
pub struct EchoStamper {
    newest_injected: Option<EventId>,
    /// Event injected but not yet reflected in any capture (set at inject,
    /// consumed by the next captured frame).
    pending_since_capture: Option<EventId>,
}

impl EchoStamper {
    pub fn new() -> Self {
        Self::default()
    }
    /// Call when an input event has been injected into the OS.
    pub fn on_injected(&mut self, id: EventId) {
        self.newest_injected = Some(id);
        self.pending_since_capture = Some(id);
    }
    /// Call when a new frame is captured; returns the echo id to attach to it.
    /// A frame reflects everything injected before its capture, so we attach
    /// the newest injected id at capture time.
    pub fn on_capture(&mut self) -> EventId {
        self.pending_since_capture = None;
        self.newest_injected.unwrap_or(EventId(0))
    }
}

/// Client: matches presented echo ids back to event creation times.
pub struct InteractionLatency {
    /// (event id, created_us) — bounded ring.
    sent: VecDeque<(EventId, u32)>,
    cap: usize,
    /// Exponentially-weighted interaction latency, µs.
    ewma_us: f32,
    last_us: u32,
    samples: u64,
}

impl InteractionLatency {
    pub fn new() -> Self {
        Self { sent: VecDeque::with_capacity(512), cap: 512, ewma_us: 0.0, last_us: 0, samples: 0 }
    }

    /// Record an input event at creation time (client clock µs).
    pub fn on_input(&mut self, id: EventId, created_us: u32) {
        if self.sent.len() == self.cap {
            self.sent.pop_front();
        }
        self.sent.push_back((id, created_us));
    }

    /// A frame carrying `echo` was presented at `now_us`. Returns the sample.
    /// The echo covers *all* events up to and including `echo`; older entries
    /// are pruned so each event is measured once against its first reflection.
    pub fn on_presented(&mut self, echo: EventId, now_us: u32) -> Option<u32> {
        if echo == EventId(0) {
            return None;
        }
        // find the exact event; prune everything older
        let mut found = None;
        while let Some(&(id, ts)) = self.sent.front() {
            if id.0 <= echo.0 {
                self.sent.pop_front();
                if id == echo {
                    found = Some(ts);
                }
            } else {
                break;
            }
        }
        let created = found?;
        let sample = diff_us(created, now_us);
        self.last_us = sample;
        self.samples += 1;
        let a = 0.2f32;
        self.ewma_us = if self.samples == 1 { sample as f32 } else { self.ewma_us * (1.0 - a) + sample as f32 * a };
        Some(sample)
    }

    pub fn latency_ms(&self) -> f32 {
        self.ewma_us / 1000.0
    }
    pub fn last_ms(&self) -> f32 {
        self.last_us as f32 / 1000.0
    }
    pub fn samples(&self) -> u64 {
        self.samples
    }
}

impl Default for InteractionLatency {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_stamps_newest_injected() {
        let mut e = EchoStamper::new();
        assert_eq!(e.on_capture(), EventId(0));
        e.on_injected(EventId(5));
        e.on_injected(EventId(9));
        assert_eq!(e.on_capture(), EventId(9));
        // later captures with no new input still carry the newest id
        assert_eq!(e.on_capture(), EventId(9));
    }

    #[test]
    fn client_measures_end_to_end() {
        let mut l = InteractionLatency::new();
        l.on_input(EventId(1), 1_000);
        l.on_input(EventId(2), 2_000);
        l.on_input(EventId(3), 3_000);
        // frame reflects event 2 at t=44_000 → 42ms
        assert_eq!(l.on_presented(EventId(2), 44_000), Some(42_000));
        // events 1 and 2 are consumed; a repeat echo yields nothing
        assert_eq!(l.on_presented(EventId(2), 50_000), None);
        // event 3 still measurable
        assert_eq!(l.on_presented(EventId(3), 40_000), Some(37_000));
        assert!(l.latency_ms() > 0.0);
    }

    #[test]
    fn zero_echo_ignored() {
        let mut l = InteractionLatency::new();
        assert_eq!(l.on_presented(EventId(0), 1000), None);
    }
}
