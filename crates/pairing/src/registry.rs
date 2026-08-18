//! Service-side pairing session registry (pure logic, injected clock).
//! Guarantees: a code maps to at most one live session; a session can be
//! claimed once; sessions expire; claims are rate-limited per code space.

use crate::PairingCode;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::time::{Duration, Instant};
use stream_protocol::DeviceId;

pub const CODE_TTL: Duration = Duration::from_secs(180);
/// After a claim, the transaction must complete within this window.
pub const CLAIMED_TTL: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionState {
    /// Code shown on the host, waiting for a client.
    Open,
    /// A client claimed the code; identity exchange in flight.
    Claimed { client: DeviceId },
    Done,
}

#[derive(Debug, Clone)]
pub struct PairingSession {
    pub id: [u8; 16],
    pub host: DeviceId,
    pub created: Instant,
    pub claimed_at: Option<Instant>,
    pub state: SessionState,
}

impl PairingSession {
    pub fn expired(&self, now: Instant) -> bool {
        match self.state {
            SessionState::Open => now.duration_since(self.created) > CODE_TTL,
            SessionState::Claimed { .. } => now.duration_since(self.claimed_at.unwrap_or(self.created)) > CLAIMED_TTL,
            SessionState::Done => true,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum ClaimError {
    UnknownOrExpired,
    AlreadyClaimed,
    RateLimited,
}

#[derive(Default)]
struct Inner {
    by_code: HashMap<String, [u8; 16]>,
    sessions: HashMap<[u8; 16], PairingSession>,
    /// Failed-claim counter per client device (online-guess throttle).
    failures: HashMap<DeviceId, (u32, Instant)>,
}

pub struct PairingRegistry {
    inner: Mutex<Inner>,
    pub max_failures_per_minute: u32,
}

impl Default for PairingRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl PairingRegistry {
    pub fn new() -> Self {
        Self { inner: Mutex::new(Inner::default()), max_failures_per_minute: 5 }
    }

    /// Host requests a new code. Any previous open session for this host is replaced.
    pub fn start(&self, host: DeviceId, now: Instant) -> (PairingCode, [u8; 16]) {
        let mut g = self.inner.lock();
        Self::gc(&mut g, now);
        // one open session per host
        let stale: Vec<[u8; 16]> = g.sessions.values().filter(|s| s.host == host && s.state == SessionState::Open).map(|s| s.id).collect();
        for id in stale {
            Self::remove(&mut g, id);
        }
        let code = loop {
            let c = PairingCode::generate();
            if !g.by_code.contains_key(c.as_str()) {
                break c;
            }
        };
        let id: [u8; 16] = rand::random();
        g.by_code.insert(code.as_str().to_owned(), id);
        g.sessions.insert(id, PairingSession { id, host, created: now, claimed_at: None, state: SessionState::Open });
        (code, id)
    }

    /// Client claims a code. On success the code is destroyed immediately.
    pub fn claim(&self, code: &PairingCode, client: DeviceId, now: Instant) -> Result<PairingSession, ClaimError> {
        let mut g = self.inner.lock();
        Self::gc(&mut g, now);
        if let Some((n, since)) = g.failures.get(&client).copied() {
            if now.duration_since(since) < Duration::from_secs(60) && n >= self.max_failures_per_minute {
                return Err(ClaimError::RateLimited);
            }
        }
        let Some(id) = g.by_code.remove(code.as_str()) else {
            let e = g.failures.entry(client).or_insert((0, now));
            if now.duration_since(e.1) >= Duration::from_secs(60) {
                *e = (0, now);
            }
            e.0 += 1;
            return Err(ClaimError::UnknownOrExpired);
        };
        let s = g.sessions.get_mut(&id).expect("code index consistent");
        if s.state != SessionState::Open {
            return Err(ClaimError::AlreadyClaimed);
        }
        s.state = SessionState::Claimed { client };
        s.claimed_at = Some(now);
        Ok(s.clone())
    }

    pub fn get(&self, id: [u8; 16], now: Instant) -> Option<PairingSession> {
        let g = self.inner.lock();
        g.sessions.get(&id).filter(|s| !s.expired(now)).cloned()
    }

    /// Mark finished and forget it (both success and abort).
    pub fn finish(&self, id: [u8; 16]) {
        let mut g = self.inner.lock();
        Self::remove(&mut g, id);
    }

    /// Cancel from the host side (host UI closed / regenerated).
    pub fn cancel_for_host(&self, host: DeviceId) {
        let mut g = self.inner.lock();
        let ids: Vec<[u8; 16]> = g.sessions.values().filter(|s| s.host == host).map(|s| s.id).collect();
        for id in ids {
            Self::remove(&mut g, id);
        }
    }

    pub fn live_count(&self) -> usize {
        self.inner.lock().sessions.len()
    }

    fn remove(g: &mut Inner, id: [u8; 16]) {
        if g.sessions.remove(&id).is_some() {
            g.by_code.retain(|_, v| *v != id);
        }
    }

    fn gc(g: &mut Inner, now: Instant) {
        let dead: Vec<[u8; 16]> = g.sessions.values().filter(|s| s.expired(now)).map(|s| s.id).collect();
        for id in dead {
            Self::remove(g, id);
        }
        g.failures.retain(|_, (_, t)| now.duration_since(*t) < Duration::from_secs(120));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn dev(n: u8) -> DeviceId {
        DeviceId([n; 32])
    }

    #[test]
    fn single_use() {
        let r = PairingRegistry::new();
        let t0 = Instant::now();
        let (code, id) = r.start(dev(1), t0);
        let s = r.claim(&code, dev(2), t0).unwrap();
        assert_eq!(s.id, id);
        assert_eq!(s.state, SessionState::Claimed { client: dev(2) });
        // second claim of the same code fails: code destroyed
        assert_eq!(r.claim(&code, dev(3), t0).unwrap_err(), ClaimError::UnknownOrExpired);
        r.finish(id);
        assert!(r.get(id, t0).is_none());
    }

    #[test]
    fn expiry() {
        let r = PairingRegistry::new();
        let t0 = Instant::now();
        let (code, id) = r.start(dev(1), t0);
        let t1 = t0 + CODE_TTL + Duration::from_secs(1);
        assert_eq!(r.claim(&code, dev(2), t1).unwrap_err(), ClaimError::UnknownOrExpired);
        assert!(r.get(id, t1).is_none());
        // claimed sessions also expire
        let (code, id) = r.start(dev(1), t1);
        r.claim(&code, dev(2), t1).unwrap();
        assert!(r.get(id, t1 + Duration::from_secs(10)).is_some());
        assert!(r.get(id, t1 + CLAIMED_TTL + Duration::from_secs(1)).is_none());
    }

    #[test]
    fn regenerate_replaces_open_session() {
        let r = PairingRegistry::new();
        let t0 = Instant::now();
        let (c1, id1) = r.start(dev(1), t0);
        let (c2, _) = r.start(dev(1), t0);
        assert!(r.get(id1, t0).is_none());
        assert_eq!(r.claim(&c1, dev(2), t0).unwrap_err(), ClaimError::UnknownOrExpired);
        assert!(r.claim(&c2, dev(2), t0).is_ok());
    }

    #[test]
    fn rate_limit_online_guessing() {
        let r = PairingRegistry::new();
        let t0 = Instant::now();
        let bad = PairingCode::parse("000000").unwrap();
        for _ in 0..5 {
            assert_eq!(r.claim(&bad, dev(9), t0).unwrap_err(), ClaimError::UnknownOrExpired);
        }
        assert_eq!(r.claim(&bad, dev(9), t0).unwrap_err(), ClaimError::RateLimited);
        // a real code is also blocked for the throttled device
        let (code, _) = r.start(dev(1), t0);
        assert_eq!(r.claim(&code, dev(9), t0).unwrap_err(), ClaimError::RateLimited);
        // other devices unaffected
        assert!(r.claim(&code, dev(10), t0).is_ok());
        // window passes
        assert_eq!(r.claim(&bad, dev(9), t0 + Duration::from_secs(61)).unwrap_err(), ClaimError::UnknownOrExpired);
    }
}
