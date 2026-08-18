//! Adaptive streaming controller. Pure: feed observations, get targets.
//!
//! Priorities, in order: interaction latency, then frame rate, then quality.
//! Congestion signals (any of): rising in-flight frames, client decode queue
//! growth, packet loss, RTT inflation over baseline. Response: cut bitrate
//! first (fast), then capture fps, then resolution (slow, disruptive).
//! Recovery is multiplicative-increase-with-dwell: slow, and only when every
//! signal is clean.

use std::time::Duration;

#[derive(Debug, Clone, Copy)]
pub struct AdaptInput {
    pub rtt: Duration,
    /// Smoothed minimum RTT observed this session (baseline).
    pub base_rtt: Duration,
    pub loss_pct: f32,
    /// Host-side frames in flight (sent, unconsumed).
    pub in_flight: usize,
    pub client_decode_queue: u8,
    /// Client-reported decode time per frame.
    pub client_decode: Duration,
    /// Measured interaction latency.
    pub interaction: Duration,
    /// Host encode time per frame.
    pub encode: Duration,
    /// Estimated available bandwidth (0 = unknown), bits/s.
    pub est_bandwidth_bps: u64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AdaptOutput {
    pub bitrate_bps: u64,
    pub fps: u16,
    /// Fraction of the native fitted resolution (1.0, 0.75, 0.5).
    pub scale: f32,
    /// The controller wants a fresh keyframe/repair budget check.
    pub congested: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct AdaptConfig {
    pub min_bitrate_bps: u64,
    pub max_bitrate_bps: u64,
    pub start_bitrate_bps: u64,
    pub max_fps: u16,
    pub min_fps: u16,
}

impl Default for AdaptConfig {
    fn default() -> Self {
        Self {
            min_bitrate_bps: 500_000,
            max_bitrate_bps: 40_000_000,
            start_bitrate_bps: 8_000_000,
            max_fps: 60,
            min_fps: 15,
        }
    }
}

pub struct AdaptiveController {
    cfg: AdaptConfig,
    bitrate: u64,
    fps: u16,
    scale_idx: usize, // index into SCALES
    /// Ticks since last change, for dwell.
    clean_ticks: u32,
    congested_ticks: u32,
}

const SCALES: [f32; 3] = [1.0, 0.75, 0.5];

impl AdaptiveController {
    pub fn new(cfg: AdaptConfig) -> Self {
        Self { bitrate: cfg.start_bitrate_bps, fps: cfg.max_fps, scale_idx: 0, clean_ticks: 0, congested_ticks: 0, cfg }
    }

    pub fn current(&self) -> AdaptOutput {
        AdaptOutput { bitrate_bps: self.bitrate, fps: self.fps, scale: SCALES[self.scale_idx], congested: false }
    }

    /// Call ~4×/second with fresh observations.
    pub fn tick(&mut self, i: AdaptInput) -> AdaptOutput {
        let rtt_inflation = i.rtt.saturating_sub(i.base_rtt);
        let congested = i.in_flight > 3
            || i.client_decode_queue > 2
            || i.loss_pct > 2.0
            || rtt_inflation > Duration::from_millis(50)
            || i.interaction > Duration::from_millis(250);
        let mild = i.in_flight > 2 || i.client_decode_queue > 1 || i.loss_pct > 0.5 || rtt_inflation > Duration::from_millis(25);

        if congested {
            self.congested_ticks += 1;
            self.clean_ticks = 0;
            // Fast multiplicative decrease.
            self.bitrate = (self.bitrate * 6 / 10).max(self.cfg.min_bitrate_bps);
            // Persisting congestion: reduce work, not just bits.
            if self.congested_ticks >= 4 && self.fps > self.cfg.min_fps {
                self.fps = (self.fps * 2 / 3).max(self.cfg.min_fps);
                self.congested_ticks = 0;
            } else if self.congested_ticks >= 8 && self.scale_idx + 1 < SCALES.len() {
                self.scale_idx += 1;
                self.congested_ticks = 0;
            }
        } else if mild {
            self.clean_ticks = 0;
            self.congested_ticks = 0;
            self.bitrate = (self.bitrate * 9 / 10).max(self.cfg.min_bitrate_bps);
        } else {
            self.congested_ticks = 0;
            self.clean_ticks += 1;
            // Decoder-bound? Don't raise fps beyond what the client can decode.
            let decode_bound_fps = if i.client_decode > Duration::ZERO {
                (Duration::from_secs(1).as_micros() / i.client_decode.as_micros().max(1)) as u16
            } else {
                u16::MAX
            };
            if self.clean_ticks >= 8 {
                self.clean_ticks = 0;
                // Restore in reverse order: scale → fps → bitrate headroom.
                if self.scale_idx > 0 {
                    self.scale_idx -= 1;
                } else if self.fps < self.cfg.max_fps.min(decode_bound_fps) {
                    self.fps = (self.fps + self.fps / 2).min(self.cfg.max_fps.min(decode_bound_fps));
                } else {
                    let cap = if i.est_bandwidth_bps > 0 { (i.est_bandwidth_bps * 8 / 10).min(self.cfg.max_bitrate_bps) } else { self.cfg.max_bitrate_bps };
                    self.bitrate = (self.bitrate * 12 / 10).min(cap.max(self.cfg.min_bitrate_bps));
                }
            }
        }
        AdaptOutput { bitrate_bps: self.bitrate, fps: self.fps, scale: SCALES[self.scale_idx], congested }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clean() -> AdaptInput {
        AdaptInput {
            rtt: Duration::from_millis(20),
            base_rtt: Duration::from_millis(18),
            loss_pct: 0.0,
            in_flight: 1,
            client_decode_queue: 0,
            client_decode: Duration::from_millis(3),
            interaction: Duration::from_millis(45),
            encode: Duration::from_millis(3),
            est_bandwidth_bps: 50_000_000,
        }
    }

    #[test]
    fn congestion_cuts_bitrate_fast_then_fps() {
        let mut c = AdaptiveController::new(AdaptConfig::default());
        let start = c.current().bitrate_bps;
        let mut i = clean();
        i.loss_pct = 5.0;
        i.in_flight = 6;
        let o = c.tick(i);
        assert!(o.congested);
        assert!(o.bitrate_bps < start);
        assert_eq!(o.fps, 60, "fps not touched immediately");
        for _ in 0..4 {
            c.tick(i);
        }
        assert!(c.current().fps < 60, "persistent congestion reduces fps");
    }

    #[test]
    fn recovery_is_slow_and_ordered() {
        let mut c = AdaptiveController::new(AdaptConfig::default());
        let mut i = clean();
        i.loss_pct = 5.0;
        i.in_flight = 6;
        for _ in 0..20 {
            c.tick(i);
        }
        let degraded = c.current();
        assert!(degraded.scale < 1.0 || degraded.fps < 60);
        let low_bitrate = degraded.bitrate_bps;
        // now clean for a while
        let i = clean();
        let mut restored_scale = false;
        for _ in 0..200 {
            let o = c.tick(i);
            if o.scale == 1.0 {
                restored_scale = true;
            }
        }
        assert!(restored_scale, "scale restores first");
        assert_eq!(c.current().fps, 60);
        assert!(c.current().bitrate_bps > low_bitrate);
    }

    #[test]
    fn decode_bound_client_caps_fps() {
        let mut c = AdaptiveController::new(AdaptConfig::default());
        // client takes 40ms to decode a frame → ~25fps ceiling
        let mut i = clean();
        i.client_decode = Duration::from_millis(40);
        i.client_decode_queue = 3; // congested by decoder
        for _ in 0..12 {
            c.tick(i);
        }
        assert!(c.current().fps < 60);
        // recovery must not push fps beyond decode capability
        i.client_decode_queue = 0;
        for _ in 0..300 {
            c.tick(i);
        }
        assert!(c.current().fps <= 25, "fps {} exceeds decoder capability", c.current().fps);
    }

    #[test]
    fn bitrate_stays_within_bounds() {
        let cfg = AdaptConfig::default();
        let mut c = AdaptiveController::new(cfg);
        let mut i = clean();
        i.loss_pct = 10.0;
        for _ in 0..100 {
            c.tick(i);
        }
        assert!(c.current().bitrate_bps >= cfg.min_bitrate_bps);
        let i = clean();
        for _ in 0..1000 {
            c.tick(i);
        }
        assert!(c.current().bitrate_bps <= cfg.max_bitrate_bps);
    }
}
