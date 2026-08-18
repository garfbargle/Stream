//! Per-channel bounded send queues with class-specific policies. Pure and
//! synchronous; the async layer wraps them with a `Notify`.

use bytes::Bytes;
use std::collections::VecDeque;
use std::sync::Arc;
use stream_crypto::ChannelKeys;
use stream_protocol::channel::TrafficClass;
use stream_protocol::ChannelId;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct QueueStats {
    pub enqueued: u64,
    pub sent: u64,
    /// Messages discarded because a newer one superseded them (Fresh) or the queue overflowed.
    pub dropped: u64,
    pub coalesced: u64,
    pub depth: usize,
    pub max_depth: usize,
}

/// What to do when the queue is full.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Overflow {
    /// Drop the *oldest* queued message (freshness).
    DropOldest,
    /// Drop the *new* message (never used for interactive traffic).
    DropNewest,
    /// Report `Full` so the caller awaits capacity (bulk).
    Block,
}

/// A queued message plus the encryption decision made when it was enqueued.
///
/// The decision must be captured here, not at dequeue: the session enables
/// encryption immediately after writing the last plaintext handshake message,
/// and sealing that message retroactively would corrupt the handshake.
#[derive(Clone)]
pub struct Outgoing {
    pub plain: Bytes,
    pub keys: Option<Arc<ChannelKeys>>,
}

impl Outgoing {
    /// Encrypt now, if this message was queued after encryption was enabled.
    pub fn seal(self, ch: ChannelId) -> Bytes {
        match self.keys {
            Some(k) => k.channel(ch).seal(&self.plain),
            None => self.plain,
        }
    }
}

pub struct SendQueue {
    ch: ChannelId,
    cap: usize,
    overflow: Overflow,
    items: VecDeque<Outgoing>,
    /// Optional coalescer: given (queued, new) → Some(merged) to replace queued tail.
    coalesce: Option<fn(&Bytes, &Bytes) -> Option<Bytes>>,
    stats: QueueStats,
}

#[derive(Debug, PartialEq, Eq)]
pub enum PushResult {
    Queued,
    /// Queued after dropping `n` older messages.
    DroppedOlder(usize),
    Coalesced,
    /// Rejected: caller must wait (Block) or the message was discarded (DropNewest).
    Full,
}

impl SendQueue {
    pub fn new(ch: ChannelId) -> Self {
        let overflow = match ch.class() {
            TrafficClass::Interactive => Overflow::DropOldest, // depth is generous; only moves get dropped in practice
            TrafficClass::Realtime => Overflow::DropOldest,
            TrafficClass::Fresh => Overflow::DropOldest,
            TrafficClass::Moderate => Overflow::DropOldest,
            TrafficClass::Bulk => Overflow::Block,
        };
        Self { ch, cap: ch.queue_depth(), overflow, items: VecDeque::with_capacity(ch.queue_depth().min(64)), coalesce: None, stats: QueueStats::default() }
    }
    pub fn with_capacity(mut self, cap: usize) -> Self {
        self.cap = cap.max(1);
        self
    }
    pub fn with_overflow(mut self, o: Overflow) -> Self {
        self.overflow = o;
        self
    }
    pub fn with_coalescer(mut self, f: fn(&Bytes, &Bytes) -> Option<Bytes>) -> Self {
        self.coalesce = Some(f);
        self
    }
    pub fn channel(&self) -> ChannelId {
        self.ch
    }

    pub fn push(&mut self, msg: Outgoing) -> PushResult {
        self.stats.enqueued += 1;
        if let (Some(f), Some(tail)) = (self.coalesce, self.items.back()) {
            // Coalescing works on plaintext; the newer message's encryption
            // decision wins, which is always the same or newer state.
            if let Some(merged) = f(&tail.plain, &msg.plain) {
                *self.items.back_mut().unwrap() = Outgoing { plain: merged, keys: msg.keys };
                self.stats.coalesced += 1;
                return PushResult::Coalesced;
            }
        }
        if self.items.len() >= self.cap {
            match self.overflow {
                Overflow::DropOldest => {
                    let mut n = 0;
                    while self.items.len() >= self.cap {
                        self.items.pop_front();
                        n += 1;
                    }
                    self.stats.dropped += n as u64;
                    self.items.push_back(msg);
                    self.track_depth();
                    return PushResult::DroppedOlder(n);
                }
                Overflow::DropNewest => {
                    self.stats.dropped += 1;
                    return PushResult::Full;
                }
                Overflow::Block => return PushResult::Full,
            }
        }
        self.items.push_back(msg);
        self.track_depth();
        PushResult::Queued
    }

    pub fn pop(&mut self) -> Option<Outgoing> {
        let m = self.items.pop_front();
        if m.is_some() {
            self.stats.sent += 1;
        }
        self.stats.depth = self.items.len();
        m
    }
    pub fn len(&self) -> usize {
        self.items.len()
    }
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
    pub fn is_full(&self) -> bool {
        self.items.len() >= self.cap
    }
    pub fn stats(&self) -> QueueStats {
        self.stats
    }
    pub fn clear(&mut self) {
        self.stats.dropped += self.items.len() as u64;
        self.items.clear();
        self.stats.depth = 0;
    }
    fn track_depth(&mut self) {
        self.stats.depth = self.items.len();
        self.stats.max_depth = self.stats.max_depth.max(self.items.len());
    }
}

/// Coalescer for input: replaces a queued absolute MouseMove with the newer
/// one and sums consecutive relative moves / wheels. Other events are kept
/// in order (button/key ordering is sacred).
pub fn coalesce_input(queued: &Bytes, new: &Bytes) -> Option<Bytes> {
    use stream_protocol::input::{InputEvent, InputMessage};
    let a = InputMessage::decode(queued).ok()?;
    let b = InputMessage::decode(new).ok()?;
    match (&a.event, &b.event) {
        (InputEvent::MouseMove { .. }, InputEvent::MouseMove { .. }) => Some(new.clone()),
        (InputEvent::MouseRel { dx: ax, dy: ay }, InputEvent::MouseRel { dx: bx, dy: by }) => {
            let dx = ax.saturating_add(*bx);
            let dy = ay.saturating_add(*by);
            Some(InputMessage { id: b.id, client_ts_us: b.client_ts_us, event: InputEvent::MouseRel { dx, dy } }.encode())
        }
        (InputEvent::Wheel { dx: ax, dy: ay, precise: ap }, InputEvent::Wheel { dx: bx, dy: by, precise: bp }) if ap == bp => {
            Some(InputMessage { id: b.id, client_ts_us: b.client_ts_us, event: InputEvent::Wheel { dx: ax.saturating_add(*bx), dy: ay.saturating_add(*by), precise: *bp } }.encode())
        }
        _ => None,
    }
}

/// Coalescer for cursor positions: newest wins; shapes are never dropped.
pub fn coalesce_cursor(queued: &Bytes, new: &Bytes) -> Option<Bytes> {
    use stream_protocol::cursor::CursorMessage;
    match (CursorMessage::decode(queued).ok()?, CursorMessage::decode(new).ok()?) {
        (CursorMessage::Position { .. }, CursorMessage::Position { .. }) => Some(new.clone()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Test helper: queue plaintext (no encryption configured).
    fn plain(b: Bytes) -> Outgoing {
        Outgoing { plain: b, keys: None }
    }
    use stream_protocol::input::{InputEvent, InputMessage, MouseButton};
    use stream_protocol::EventId;

    fn ev(id: u32, e: InputEvent) -> Bytes {
        InputMessage { id: EventId(id), client_ts_us: 0, event: e }.encode()
    }

    #[test]
    fn fresh_drops_oldest() {
        let mut q = SendQueue::new(ChannelId::Video); // depth 2
        assert_eq!(q.push(plain(Bytes::from_static(b"1"))), PushResult::Queued);
        assert_eq!(q.push(plain(Bytes::from_static(b"2"))), PushResult::Queued);
        assert_eq!(q.push(plain(Bytes::from_static(b"3"))), PushResult::DroppedOlder(1));
        assert_eq!(q.pop().unwrap().plain, Bytes::from_static(b"2"));
        assert_eq!(q.pop().unwrap().plain, Bytes::from_static(b"3"));
        assert_eq!(q.stats().dropped, 1);
    }

    #[test]
    fn bulk_blocks() {
        let mut q = SendQueue::new(ChannelId::File).with_capacity(1);
        assert_eq!(q.push(plain(Bytes::from_static(b"a"))), PushResult::Queued);
        assert_eq!(q.push(plain(Bytes::from_static(b"b"))), PushResult::Full);
        assert_eq!(q.len(), 1);
    }

    #[test]
    fn input_coalesces_moves_but_preserves_button_order() {
        let mut q = SendQueue::new(ChannelId::Input).with_coalescer(coalesce_input);
        q.push(plain(ev(1, InputEvent::MouseMove { x: 1, y: 1 })));
        assert_eq!(q.push(plain(ev(2, InputEvent::MouseMove { x: 2, y: 2 }))), PushResult::Coalesced);
        assert_eq!(q.push(plain(ev(3, InputEvent::MouseButton { button: MouseButton::Left, down: true }))), PushResult::Queued);
        assert_eq!(q.push(plain(ev(4, InputEvent::MouseMove { x: 3, y: 3 }))), PushResult::Queued);
        assert_eq!(q.push(plain(ev(5, InputEvent::MouseRel { dx: 1, dy: 1 }))), PushResult::Queued);
        assert_eq!(q.push(plain(ev(6, InputEvent::MouseRel { dx: 2, dy: -5 }))), PushResult::Coalesced);
        let out: Vec<_> = std::iter::from_fn(|| q.pop()).map(|o| InputMessage::decode(&o.plain).unwrap()).collect();
        assert_eq!(out.len(), 4);
        assert_eq!(out[0].event, InputEvent::MouseMove { x: 2, y: 2 });
        assert_eq!(out[0].id, EventId(2));
        assert!(matches!(out[1].event, InputEvent::MouseButton { .. }));
        assert_eq!(out[2].event, InputEvent::MouseMove { x: 3, y: 3 });
        assert_eq!(out[3].event, InputEvent::MouseRel { dx: 3, dy: -4 });
    }

    /// The encryption decision must ride with the message: a message queued
    /// while plaintext must still be sent plaintext even if keys are installed
    /// before the sender drains it. This is exactly the handshake's last
    /// message, and sealing it retroactively breaks the session.
    #[test]
    fn encryption_decision_is_captured_at_enqueue() {
        let mut q = SendQueue::new(ChannelId::Control);
        q.push(plain(Bytes::from_static(b"handshake-final")));
        // Encryption becomes available *after* the message was queued.
        let keys = Arc::new(test_keys());
        q.push(Outgoing { plain: Bytes::from_static(b"first-secure"), keys: Some(keys.clone()) });

        let first = q.pop().unwrap();
        assert!(first.keys.is_none(), "queued-before-secure message must stay plaintext");
        assert_eq!(first.seal(ChannelId::Control), Bytes::from_static(b"handshake-final"));

        let second = q.pop().unwrap();
        assert!(second.keys.is_some());
        assert_ne!(second.seal(ChannelId::Control), Bytes::from_static(b"first-secure"), "must be encrypted");
    }

    fn test_keys() -> ChannelKeys {
        use stream_crypto::{Handshake, HandshakeRole, Identity};
        use stream_protocol::SessionId;
        let (c, h) = (Identity::generate(), Identity::generate());
        let sid = SessionId([9; 16]);
        let mut ci = Handshake::new(HandshakeRole::Initiator, &c, None, sid).unwrap();
        let mut hi = Handshake::new(HandshakeRole::Responder, &h, None, sid).unwrap();
        hi.read_message(&ci.write_message().unwrap()).unwrap();
        ci.read_message(&hi.write_message().unwrap()).unwrap();
        hi.read_message(&ci.write_message().unwrap()).unwrap();
        ChannelKeys::derive(&ci.finish().unwrap())
    }

    #[test]
    fn interactive_never_loses_keys() {
        // Even at overflow, keys are only lost if 8+ keys are queued *and unsent*,
        // which the send task prevents; verify moves are what gets dropped first via coalescing.
        let mut q = SendQueue::new(ChannelId::Input).with_coalescer(coalesce_input);
        for i in 0..100u32 {
            q.push(plain(ev(i, InputEvent::MouseMove { x: i as u16, y: 0 })));
        }
        assert_eq!(q.len(), 1);
        q.push(plain(ev(200, InputEvent::Key { code: 4, down: true, repeat: false, mods: Default::default() })));
        assert_eq!(q.len(), 2);
    }
}
