//! Service-side pairing session registry (pure logic, injected clock).
//! Guarantees: a code maps to at most one live session; a session can be
//! claimed once; sessions expire; claims are rate-limited per code space.
//!
//! Two flows share this table, differing only in which side issues the code:
//!
//! * [`Flow::HostCode`] — the host shows six digits, the client claims them.
//! * [`Flow::Enrollment`] — the client issues a high-entropy code that travels
//!   inside the host's install command, and the host claims it when it first
//!   starts. The window is long enough to download and install a host.
//!
//! Both end in the same place: a claimed session whose two devices run the
//! PAKE transaction through the mailbox. The PAKE roles are fixed by device
//! kind, not by who issued the code, so `transaction.rs` is identical for both.

use crate::{EnrollCode, PairingCode};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::time::{Duration, Instant};
use stream_protocol::DeviceId;

/// How long a six-digit host code stays claimable. Short, because six digits
/// are guessable and the user is standing at the machine.
pub const CODE_TTL: Duration = Duration::from_secs(180);
/// How long an enrollment code stays claimable. Long, because the user has to
/// get to another computer and run an installer; the code's ~50 bits of
/// entropy are what make the wider window safe.
pub const ENROLL_TTL: Duration = Duration::from_secs(1800);
/// After a claim, the transaction must complete within this window.
pub const CLAIMED_TTL: Duration = Duration::from_secs(120);

/// Which side issued the code, and therefore which side is already known when
/// the session is created.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flow {
    /// Host issues, client claims.
    HostCode,
    /// Client issues, host claims.
    Enrollment,
}

impl Flow {
    fn open_ttl(self) -> Duration {
        match self {
            Flow::HostCode => CODE_TTL,
            Flow::Enrollment => ENROLL_TTL,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionState {
    /// Code issued, waiting for the other side to claim it.
    Open,
    /// The other side claimed the code; identity exchange in flight.
    Claimed { peer: DeviceId },
    Done,
}

#[derive(Debug, Clone)]
pub struct PairingSession {
    pub id: [u8; 16],
    pub flow: Flow,
    /// The device that issued the code.
    pub initiator: DeviceId,
    pub created: Instant,
    pub claimed_at: Option<Instant>,
    pub state: SessionState,
}

impl PairingSession {
    pub fn expired(&self, now: Instant) -> bool {
        match self.state {
            SessionState::Open => now.duration_since(self.created) > self.flow.open_ttl(),
            SessionState::Claimed { .. } => now.duration_since(self.claimed_at.unwrap_or(self.created)) > CLAIMED_TTL,
            SessionState::Done => true,
        }
    }

    /// The device that claimed the code, once one has.
    pub fn peer(&self) -> Option<DeviceId> {
        match self.state {
            SessionState::Claimed { peer } => Some(peer),
            _ => None,
        }
    }

    /// The host of this session, whichever end it sits on. `None` while an
    /// enrollment is still waiting for a host to claim it.
    pub fn host(&self) -> Option<DeviceId> {
        match self.flow {
            Flow::HostCode => Some(self.initiator),
            Flow::Enrollment => self.peer(),
        }
    }

    /// The client of this session. `None` while a host code is unclaimed.
    pub fn client(&self) -> Option<DeviceId> {
        match self.flow {
            Flow::HostCode => self.peer(),
            Flow::Enrollment => Some(self.initiator),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum ClaimError {
    UnknownOrExpired,
    AlreadyClaimed,
    RateLimited,
    /// The code exists but belongs to the other flow — e.g. a host tried to
    /// claim a six-digit code that only a client may claim.
    WrongFlow,
}

#[derive(Default)]
struct Inner {
    by_code: HashMap<String, [u8; 16]>,
    sessions: HashMap<[u8; 16], PairingSession>,
    /// Failed-claim counter per claiming device (online-guess throttle).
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

    /// Host requests a new six-digit code. Any previous open session for this
    /// host is replaced.
    pub fn start(&self, host: DeviceId, now: Instant) -> (PairingCode, [u8; 16]) {
        let mut g = self.inner.lock();
        Self::gc(&mut g, now);
        let code = loop {
            let c = PairingCode::generate();
            if !g.by_code.contains_key(c.as_str()) {
                break c;
            }
        };
        let id = Self::open(&mut g, Flow::HostCode, host, code.as_str(), now);
        (code, id)
    }

    /// Client requests an enrollment code to embed in a host install command.
    /// Any previous open enrollment for this client is replaced, so the command
    /// on screen is always the only one that works.
    pub fn start_enrollment(&self, client: DeviceId, now: Instant) -> (EnrollCode, [u8; 16]) {
        let mut g = self.inner.lock();
        Self::gc(&mut g, now);
        let code = loop {
            let c = EnrollCode::generate();
            if !g.by_code.contains_key(c.as_str()) {
                break c;
            }
        };
        let id = Self::open(&mut g, Flow::Enrollment, client, code.as_str(), now);
        (code, id)
    }

    /// Insert an open session, dropping the initiator's previous open one in
    /// the same flow (regenerating a code voids the old one).
    fn open(g: &mut Inner, flow: Flow, initiator: DeviceId, code: &str, now: Instant) -> [u8; 16] {
        let stale: Vec<[u8; 16]> = g
            .sessions
            .values()
            .filter(|s| s.initiator == initiator && s.flow == flow && s.state == SessionState::Open)
            .map(|s| s.id)
            .collect();
        for id in stale {
            Self::remove(g, id);
        }
        let id: [u8; 16] = rand::random();
        g.by_code.insert(code.to_owned(), id);
        g.sessions.insert(id, PairingSession { id, flow, initiator, created: now, claimed_at: None, state: SessionState::Open });
        id
    }

    /// Claim a six-digit code as a client. On success the code is destroyed.
    pub fn claim(&self, code: &PairingCode, client: DeviceId, now: Instant) -> Result<PairingSession, ClaimError> {
        self.claim_inner(code.as_str(), Flow::HostCode, client, now)
    }

    /// Claim an enrollment code as a host. On success the code is destroyed.
    pub fn claim_enrollment(&self, code: &EnrollCode, host: DeviceId, now: Instant) -> Result<PairingSession, ClaimError> {
        self.claim_inner(code.as_str(), Flow::Enrollment, host, now)
    }

    fn claim_inner(&self, code: &str, flow: Flow, claimer: DeviceId, now: Instant) -> Result<PairingSession, ClaimError> {
        let mut g = self.inner.lock();
        Self::gc(&mut g, now);
        if let Some((n, since)) = g.failures.get(&claimer).copied() {
            if now.duration_since(since) < Duration::from_secs(60) && n >= self.max_failures_per_minute {
                return Err(ClaimError::RateLimited);
            }
        }
        let Some(id) = g.by_code.get(code).copied() else {
            Self::record_failure(&mut g, claimer, now);
            return Err(ClaimError::UnknownOrExpired);
        };
        let s = g.sessions.get_mut(&id).expect("code index consistent");
        // A code from the other flow is not this caller's to claim, and saying
        // so must not reveal that the code exists: it counts as a failure and
        // the code survives for its rightful claimant.
        if s.flow != flow {
            Self::record_failure(&mut g, claimer, now);
            return Err(ClaimError::WrongFlow);
        }
        if s.state != SessionState::Open {
            return Err(ClaimError::AlreadyClaimed);
        }
        // An initiator claiming its own code would pair a device with itself.
        if s.initiator == claimer {
            return Err(ClaimError::WrongFlow);
        }
        s.state = SessionState::Claimed { peer: claimer };
        s.claimed_at = Some(now);
        let session = s.clone();
        g.by_code.remove(code);
        Ok(session)
    }

    fn record_failure(g: &mut Inner, claimer: DeviceId, now: Instant) {
        let e = g.failures.entry(claimer).or_insert((0, now));
        if now.duration_since(e.1) >= Duration::from_secs(60) {
            *e = (0, now);
        }
        e.0 += 1;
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

    /// Cancel every session a device initiated (its UI closed / regenerated).
    pub fn cancel_for_initiator(&self, initiator: DeviceId) {
        let mut g = self.inner.lock();
        let ids: Vec<[u8; 16]> = g.sessions.values().filter(|s| s.initiator == initiator).map(|s| s.id).collect();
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
        assert_eq!(s.state, SessionState::Claimed { peer: dev(2) });
        assert_eq!(s.host(), Some(dev(1)));
        assert_eq!(s.client(), Some(dev(2)));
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

    // ------------------------------------------------------------ enrollment

    #[test]
    fn enrollment_is_claimed_by_the_host() {
        let r = PairingRegistry::new();
        let t0 = Instant::now();
        let (code, id) = r.start_enrollment(dev(1), t0);
        let s = r.claim_enrollment(&code, dev(2), t0).unwrap();
        assert_eq!(s.id, id);
        assert_eq!(s.flow, Flow::Enrollment);
        // The roles are the mirror of the host-code flow.
        assert_eq!(s.client(), Some(dev(1)), "the issuing client");
        assert_eq!(s.host(), Some(dev(2)), "the claiming host");
        assert_eq!(r.claim_enrollment(&code, dev(3), t0).unwrap_err(), ClaimError::UnknownOrExpired);
    }

    #[test]
    fn enrollment_outlives_a_six_digit_code() {
        let r = PairingRegistry::new();
        let t0 = Instant::now();
        let (code, _) = r.start_enrollment(dev(1), t0);
        // Long past CODE_TTL — an installer download is allowed to take a while.
        let late = t0 + CODE_TTL + Duration::from_secs(60);
        assert!(r.claim_enrollment(&code, dev(2), late).is_ok(), "enrollment must survive a slow install");

        let (code, id) = r.start_enrollment(dev(1), t0);
        let too_late = t0 + ENROLL_TTL + Duration::from_secs(1);
        assert_eq!(r.claim_enrollment(&code, dev(2), too_late).unwrap_err(), ClaimError::UnknownOrExpired);
        assert!(r.get(id, too_late).is_none());
    }

    #[test]
    fn codes_cannot_cross_flows() {
        let r = PairingRegistry::new();
        let t0 = Instant::now();
        let (six, _) = r.start(dev(1), t0);
        let (enroll, _) = r.start_enrollment(dev(3), t0);
        // A host may not claim a host code, and a client may not claim an
        // enrollment code, even knowing the exact secret.
        assert_eq!(r.claim_enrollment(&EnrollCode::parse("0000000000").unwrap(), dev(2), t0).unwrap_err(), ClaimError::UnknownOrExpired);
        assert_eq!(r.claim(&PairingCode::parse(six.as_str()).unwrap(), dev(2), t0).is_ok(), true);
        assert_eq!(r.claim(&PairingCode::parse("111111").unwrap(), dev(4), t0).unwrap_err(), ClaimError::UnknownOrExpired);
        // The enrollment code is still there for its rightful claimant.
        assert!(r.claim_enrollment(&enroll, dev(5), t0).is_ok());
    }

    #[test]
    fn a_device_cannot_claim_its_own_code() {
        let r = PairingRegistry::new();
        let t0 = Instant::now();
        let (code, _) = r.start_enrollment(dev(1), t0);
        assert_eq!(r.claim_enrollment(&code, dev(1), t0).unwrap_err(), ClaimError::WrongFlow);
        // and it survives for a real host
        assert!(r.claim_enrollment(&code, dev(2), t0).is_ok());
    }

    #[test]
    fn regenerating_an_enrollment_voids_the_previous_command() {
        let r = PairingRegistry::new();
        let t0 = Instant::now();
        let (c1, _) = r.start_enrollment(dev(1), t0);
        let (c2, _) = r.start_enrollment(dev(1), t0);
        assert_eq!(r.claim_enrollment(&c1, dev(2), t0).unwrap_err(), ClaimError::UnknownOrExpired);
        assert!(r.claim_enrollment(&c2, dev(2), t0).is_ok());
    }
}
