//! Session diagnostics: cheap counters and rate/latency estimators feeding the
//! stats overlay and telemetry. No desktop contents, keystrokes, or clipboard
//! data ever pass through here — only numbers.

use parking_lot::Mutex;
use serde::Serialize;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Events-per-second estimator over a sliding window.
pub struct RateCounter {
    window: Duration,
    inner: Mutex<RateInner>,
}
struct RateInner {
    samples: std::collections::VecDeque<Instant>,
}

impl RateCounter {
    pub fn new(window: Duration) -> Self {
        Self { window, inner: Mutex::new(RateInner { samples: Default::default() }) }
    }
    pub fn tick(&self) {
        self.tick_at(Instant::now());
    }
    pub fn tick_at(&self, now: Instant) {
        let mut g = self.inner.lock();
        g.samples.push_back(now);
        while g.samples.len() > 512 {
            g.samples.pop_front();
        }
    }
    pub fn rate(&self) -> f32 {
        self.rate_at(Instant::now())
    }
    pub fn rate_at(&self, now: Instant) -> f32 {
        let mut g = self.inner.lock();
        while let Some(&front) = g.samples.front() {
            if now.duration_since(front) > self.window {
                g.samples.pop_front();
            } else {
                break;
            }
        }
        g.samples.len() as f32 / self.window.as_secs_f32()
    }
}

/// Bytes-per-second (bitrate) estimator.
pub struct Throughput {
    window: Duration,
    inner: Mutex<std::collections::VecDeque<(Instant, u64)>>,
}
impl Throughput {
    pub fn new(window: Duration) -> Self {
        Self { window, inner: Mutex::new(Default::default()) }
    }
    pub fn add(&self, bytes: u64) {
        self.add_at(Instant::now(), bytes)
    }
    pub fn add_at(&self, now: Instant, bytes: u64) {
        let mut g = self.inner.lock();
        g.push_back((now, bytes));
        while g.len() > 2048 {
            g.pop_front();
        }
    }
    pub fn bps(&self) -> u64 {
        self.bps_at(Instant::now())
    }
    pub fn bps_at(&self, now: Instant) -> u64 {
        let mut g = self.inner.lock();
        while let Some(&(t, _)) = g.front() {
            if now.duration_since(t) > self.window {
                g.pop_front();
            } else {
                break;
            }
        }
        let total: u64 = g.iter().map(|&(_, b)| b).sum();
        (total as f64 * 8.0 / self.window.as_secs_f64()) as u64
    }
}

/// EWMA duration estimator (encode/decode times etc.).
pub struct Ewma {
    us: AtomicU64,
}
impl Ewma {
    pub fn new() -> Self {
        Self { us: AtomicU64::new(0) }
    }
    pub fn update(&self, sample: Duration) {
        let s = sample.as_micros() as u64;
        let old = self.us.load(Ordering::Relaxed);
        let new = if old == 0 { s } else { (old * 8 + s * 2) / 10 };
        self.us.store(new, Ordering::Relaxed);
    }
    pub fn get(&self) -> Duration {
        Duration::from_micros(self.us.load(Ordering::Relaxed))
    }
    pub fn ms(&self) -> f32 {
        self.us.load(Ordering::Relaxed) as f32 / 1000.0
    }
}
impl Default for Ewma {
    fn default() -> Self {
        Self::new()
    }
}

/// Telemetry summary emitted at session end (user-approved; anonymized).
#[derive(Debug, Clone, Default, Serialize)]
pub struct SessionSummary {
    pub duration_secs: u64,
    pub link_direct_secs: u64,
    pub link_relayed_secs: u64,
    pub reconnects: u32,
    pub avg_rtt_ms: f32,
    pub avg_interaction_ms: f32,
    pub frames_presented: u64,
    pub frames_dropped: u64,
    pub avg_encode_ms: f32,
    pub avg_decode_ms: f32,
    pub avg_bitrate_kbps: u32,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rate_counter_windows() {
        let r = RateCounter::new(Duration::from_secs(1));
        let t0 = Instant::now();
        for i in 0..60 {
            r.tick_at(t0 + Duration::from_millis(i * 10));
        }
        let rate = r.rate_at(t0 + Duration::from_millis(600));
        assert!((55.0..=65.0).contains(&rate), "{rate}");
        // all samples age out
        assert_eq!(r.rate_at(t0 + Duration::from_secs(3)), 0.0);
    }

    #[test]
    fn throughput() {
        let t = Throughput::new(Duration::from_secs(1));
        let t0 = Instant::now();
        for i in 0..10 {
            t.add_at(t0 + Duration::from_millis(i * 100), 125_000); // 1 Mbit per 100ms
        }
        let bps = t.bps_at(t0 + Duration::from_millis(999));
        assert!((9_000_000..=11_000_000).contains(&bps), "{bps}");
    }

    #[test]
    fn ewma_converges() {
        let e = Ewma::new();
        for _ in 0..50 {
            e.update(Duration::from_millis(10));
        }
        assert!((9.0..=11.0).contains(&e.ms()));
    }
}
