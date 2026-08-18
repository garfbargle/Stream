//! Monotonic microsecond clock wrapping to u32, shared by echo/latency code.
//! u32 µs wraps every ~71 minutes; all differences use wrapping arithmetic.

use std::time::Instant;

#[derive(Clone)]
pub struct MonoClock {
    origin: Instant,
}
impl Default for MonoClock {
    fn default() -> Self {
        Self::new()
    }
}
impl MonoClock {
    pub fn new() -> Self {
        Self { origin: Instant::now() }
    }
    pub fn now_us(&self) -> u32 {
        self.origin.elapsed().as_micros() as u32
    }
}

/// b - a in microseconds, wrapping. Assumes b is "after" a within the u32 window.
#[inline]
pub fn diff_us(a: u32, b: u32) -> u32 {
    b.wrapping_sub(a)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn wrapping() {
        assert_eq!(diff_us(10, 30), 20);
        assert_eq!(diff_us(u32::MAX - 5, 4), 10);
    }
}
