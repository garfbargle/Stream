//! Explicit session connection state machine. One type, driven by events,
//! emitting actions. UI reads `SessionState`; it is never spread across
//! components. Used by both client (which initiates) and host (which answers);
//! `Role` selects the transition table where they differ.

use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Client,
    Host,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionState {
    Idle,
    /// Looking up the peer / requesting a session from signaling.
    ResolvingDevice,
    /// Exchanging candidates & capabilities via signaling.
    Negotiating,
    /// Racing a direct hole-punch.
    AttemptingDirect,
    /// Falling back to (or racing) the relay.
    ConnectingRelay,
    /// Link up; running the Noise handshake + Hello/HelloAck.
    Authenticating,
    /// Opening media streams, starting capture/decode.
    EstablishingStreams,
    /// Live.
    Streaming { link: Link },
    /// Lost the link; trying to restore it without re-pairing.
    Reconnecting { attempt: u32 },
    Closed { reason: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Link {
    Direct,
    Relayed,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// Client: user asked to connect.
    Connect,
    /// Host: an offer arrived from signaling.
    OfferReceived,
    Resolved,
    Negotiated,
    /// A direct link came up.
    DirectEstablished,
    /// Direct attempt failed / timed out.
    DirectFailed,
    /// A relay link came up.
    RelayEstablished,
    RelayFailed,
    /// Noise + hello complete.
    Authenticated,
    AuthFailed(String),
    StreamsReady,
    /// Transport reported the link dropped.
    LinkLost,
    /// A reconnect attempt produced a link again.
    Reconnected(Link),
    /// Reconnection budget exhausted.
    ReconnectExhausted,
    /// Explicit teardown.
    Close(String),
    /// Timer fired for the current state.
    Timeout,
}

/// Side effects the driver must perform.
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    ResolveDevice,
    StartNegotiation,
    StartDirect,
    StartRelay,
    /// Keep the relay attempt alive as fallback while direct races.
    StartRelayFallback,
    StartAuth(Link),
    StartStreams,
    /// (Re)arm the state timeout.
    ArmTimer(Duration),
    /// Begin a reconnect attempt with backoff.
    Reconnect { attempt: u32, backoff: Duration },
    TeardownStreams,
    CloseLink,
    NotifyState,
}

pub struct StateMachine {
    role: Role,
    state: SessionState,
    max_reconnects: u32,
    /// The link kind we were streaming on, to prefer on reconnect.
    last_link: Option<Link>,
}

impl StateMachine {
    pub fn new(role: Role) -> Self {
        Self { role, state: SessionState::Idle, max_reconnects: 6, last_link: None }
    }
    pub fn state(&self) -> &SessionState {
        &self.state
    }
    pub fn is_streaming(&self) -> bool {
        matches!(self.state, SessionState::Streaming { .. })
    }
    pub fn link(&self) -> Option<Link> {
        match self.state {
            SessionState::Streaming { link } => Some(link),
            _ => None,
        }
    }

    fn timeout_for(state: &SessionState) -> Option<Duration> {
        match state {
            SessionState::ResolvingDevice => Some(Duration::from_secs(10)),
            SessionState::Negotiating => Some(Duration::from_secs(15)),
            SessionState::AttemptingDirect => Some(Duration::from_millis(2000)),
            SessionState::ConnectingRelay => Some(Duration::from_secs(10)),
            SessionState::Authenticating => Some(Duration::from_secs(10)),
            SessionState::EstablishingStreams => Some(Duration::from_secs(10)),
            SessionState::Reconnecting { .. } => Some(Duration::from_secs(8)),
            _ => None,
        }
    }

    fn backoff(attempt: u32) -> Duration {
        // 250ms, 500, 1s, 2s, 4s, cap 5s.
        let ms = 250u64.saturating_mul(1 << attempt.min(5));
        Duration::from_millis(ms.min(5000))
    }

    fn enter(&mut self, next: SessionState, actions: &mut Vec<Action>) {
        if let Some(d) = Self::timeout_for(&next) {
            actions.push(Action::ArmTimer(d));
        }
        self.state = next;
        actions.push(Action::NotifyState);
    }

    /// Advance. Returns the actions the driver must perform, in order.
    pub fn on(&mut self, ev: Event) -> Vec<Action> {
        use Event::*;
        use SessionState::*;
        let mut a = Vec::new();

        // Global: explicit close and fatal auth failure from any state.
        match &ev {
            Close(r) => {
                if self.is_streaming() {
                    a.push(Action::TeardownStreams);
                }
                a.push(Action::CloseLink);
                self.enter(Closed { reason: r.clone() }, &mut a);
                return a;
            }
            AuthFailed(r) => {
                a.push(Action::CloseLink);
                self.enter(Closed { reason: format!("auth failed: {r}") }, &mut a);
                return a;
            }
            _ => {}
        }

        match (&self.state, ev) {
            (Idle, Connect) if self.role == Role::Client => {
                a.push(Action::ResolveDevice);
                self.enter(ResolvingDevice, &mut a);
            }
            (Idle, OfferReceived) if self.role == Role::Host => {
                // Host skips resolve; it already knows the client from the offer.
                a.push(Action::StartNegotiation);
                self.enter(Negotiating, &mut a);
            }
            (ResolvingDevice, Resolved) => {
                a.push(Action::StartNegotiation);
                self.enter(Negotiating, &mut a);
            }
            (Negotiating, Negotiated) => {
                a.push(Action::StartDirect);
                a.push(Action::StartRelayFallback);
                self.enter(AttemptingDirect, &mut a);
            }
            (AttemptingDirect, DirectEstablished) => {
                self.last_link = Some(Link::Direct);
                a.push(Action::StartAuth(Link::Direct));
                self.enter(Authenticating, &mut a);
            }
            (AttemptingDirect, DirectFailed) | (AttemptingDirect, Timeout) => {
                a.push(Action::StartRelay);
                self.enter(ConnectingRelay, &mut a);
            }
            // Relay fallback may complete while still in AttemptingDirect.
            (AttemptingDirect, RelayEstablished) | (ConnectingRelay, RelayEstablished) => {
                self.last_link = Some(Link::Relayed);
                a.push(Action::StartAuth(Link::Relayed));
                self.enter(Authenticating, &mut a);
            }
            (ConnectingRelay, RelayFailed) | (ConnectingRelay, Timeout) => {
                a.push(Action::CloseLink);
                self.enter(Closed { reason: "no path to host".into() }, &mut a);
            }
            (Authenticating, Authenticated) => {
                a.push(Action::StartStreams);
                self.enter(EstablishingStreams, &mut a);
            }
            (EstablishingStreams, StreamsReady) => {
                let link = self.last_link.unwrap_or(Link::Relayed);
                self.enter(Streaming { link }, &mut a);
            }
            (Streaming { .. }, LinkLost) => {
                a.push(Action::TeardownStreams);
                let attempt = 0;
                a.push(Action::Reconnect { attempt, backoff: Self::backoff(attempt) });
                self.enter(Reconnecting { attempt }, &mut a);
            }
            (Reconnecting { .. }, Reconnected(link)) => {
                self.last_link = Some(link);
                // Re-auth on the new link, then re-establish streams.
                a.push(Action::StartAuth(link));
                self.enter(Authenticating, &mut a);
            }
            (Reconnecting { attempt }, Timeout) | (Reconnecting { attempt }, RelayFailed) | (Reconnecting { attempt }, DirectFailed) => {
                let attempt = attempt + 1;
                if attempt >= self.max_reconnects {
                    a.push(Action::CloseLink);
                    self.enter(Closed { reason: "reconnect failed".into() }, &mut a);
                } else {
                    a.push(Action::Reconnect { attempt, backoff: Self::backoff(attempt) });
                    self.enter(Reconnecting { attempt }, &mut a);
                }
            }
            (Reconnecting { .. }, ReconnectExhausted) => {
                a.push(Action::CloseLink);
                self.enter(Closed { reason: "reconnect failed".into() }, &mut a);
            }
            // Timeouts in setup states abort.
            (ResolvingDevice, Timeout) | (Negotiating, Timeout) | (Authenticating, Timeout) | (EstablishingStreams, Timeout) => {
                a.push(Action::CloseLink);
                self.enter(Closed { reason: "timed out".into() }, &mut a);
            }
            // Ignore stale events (e.g. DirectEstablished after we already went relay).
            _ => {}
        }
        a
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn drive(sm: &mut StateMachine, ev: Event) -> Vec<Action> {
        sm.on(ev)
    }

    #[test]
    fn client_direct_happy_path() {
        let mut sm = StateMachine::new(Role::Client);
        drive(&mut sm, Event::Connect);
        assert_eq!(*sm.state(), SessionState::ResolvingDevice);
        drive(&mut sm, Event::Resolved);
        drive(&mut sm, Event::Negotiated);
        assert_eq!(*sm.state(), SessionState::AttemptingDirect);
        let a = drive(&mut sm, Event::DirectEstablished);
        assert!(a.contains(&Action::StartAuth(Link::Direct)));
        drive(&mut sm, Event::Authenticated);
        drive(&mut sm, Event::StreamsReady);
        assert_eq!(*sm.state(), SessionState::Streaming { link: Link::Direct });
    }

    #[test]
    fn falls_back_to_relay_on_direct_timeout() {
        let mut sm = StateMachine::new(Role::Client);
        for e in [Event::Connect, Event::Resolved, Event::Negotiated] {
            drive(&mut sm, e);
        }
        let a = drive(&mut sm, Event::Timeout); // direct timed out
        assert!(a.contains(&Action::StartRelay));
        assert_eq!(*sm.state(), SessionState::ConnectingRelay);
        drive(&mut sm, Event::RelayEstablished);
        drive(&mut sm, Event::Authenticated);
        drive(&mut sm, Event::StreamsReady);
        assert_eq!(*sm.state(), SessionState::Streaming { link: Link::Relayed });
    }

    #[test]
    fn relay_fallback_can_win_before_direct_resolves() {
        let mut sm = StateMachine::new(Role::Client);
        for e in [Event::Connect, Event::Resolved, Event::Negotiated] {
            drive(&mut sm, e);
        }
        // relay came up while still attempting direct
        drive(&mut sm, Event::RelayEstablished);
        assert_eq!(*sm.state(), SessionState::Authenticating);
        // a late DirectEstablished is ignored
        drive(&mut sm, Event::DirectEstablished);
        assert_eq!(*sm.state(), SessionState::Authenticating);
    }

    #[test]
    fn reconnect_with_backoff_then_give_up() {
        let mut sm = StateMachine::new(Role::Client);
        for e in [Event::Connect, Event::Resolved, Event::Negotiated, Event::DirectEstablished, Event::Authenticated, Event::StreamsReady] {
            drive(&mut sm, e);
        }
        let a = drive(&mut sm, Event::LinkLost);
        assert!(a.iter().any(|x| matches!(x, Action::Reconnect { attempt: 0, .. })));
        assert!(a.contains(&Action::TeardownStreams));
        // fail repeatedly: attempts 1..=5 keep reconnecting, the 6th failure closes
        for i in 1..=5 {
            drive(&mut sm, Event::Timeout);
            assert_eq!(*sm.state(), SessionState::Reconnecting { attempt: i });
        }
        drive(&mut sm, Event::Timeout);
        assert!(matches!(sm.state(), SessionState::Closed { .. }));
    }

    #[test]
    fn reconnect_succeeds() {
        let mut sm = StateMachine::new(Role::Client);
        for e in [Event::Connect, Event::Resolved, Event::Negotiated, Event::DirectEstablished, Event::Authenticated, Event::StreamsReady] {
            drive(&mut sm, e);
        }
        drive(&mut sm, Event::LinkLost);
        drive(&mut sm, Event::Reconnected(Link::Relayed));
        assert_eq!(*sm.state(), SessionState::Authenticating);
        drive(&mut sm, Event::Authenticated);
        drive(&mut sm, Event::StreamsReady);
        assert_eq!(*sm.state(), SessionState::Streaming { link: Link::Relayed });
    }

    #[test]
    fn host_answers_offer() {
        let mut sm = StateMachine::new(Role::Host);
        let a = drive(&mut sm, Event::OfferReceived);
        assert!(a.contains(&Action::StartNegotiation));
        assert_eq!(*sm.state(), SessionState::Negotiating);
    }

    #[test]
    fn close_from_anywhere() {
        let mut sm = StateMachine::new(Role::Client);
        drive(&mut sm, Event::Connect);
        let a = drive(&mut sm, Event::Close("user".into()));
        assert!(a.contains(&Action::CloseLink));
        assert!(matches!(sm.state(), SessionState::Closed { .. }));
    }
}
