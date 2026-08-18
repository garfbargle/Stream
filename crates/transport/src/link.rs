//! `Link`: an established peer connection with independent per-channel
//! streams/datagrams, class-specific send queues, and end-to-end channel
//! encryption. Identical over a direct QUIC connection and over the relay
//! (the relay forwards streams and datagrams 1:1 without looking inside).
//!
//! Wire framing (inside QUIC, before E2E encryption is enabled these bytes are
//! the plaintext handshake, after it they are `ChannelCipher` frames):
//!
//! * uni stream: `[channel: u8]` then repeated `[len: u32 LE][frame]`
//! * datagram:   `[channel: u8][frame]`

use crate::queue::{coalesce_cursor, coalesce_input, Outgoing, PushResult, QueueStats, SendQueue};
use crate::{TransportError, Result};
use bytes::{Buf, BufMut, Bytes, BytesMut};
use parking_lot::{Mutex, RwLock};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use stream_crypto::ChannelKeys;
use stream_protocol::channel::TrafficClass;
use stream_protocol::diagnostics::LinkKind;
use stream_protocol::ChannelId;
use tokio::sync::{mpsc, Notify};

const MAX_FRAME: usize = 16 * 1024 * 1024;

/// QUIC's datagram send buffer. Deliberately much larger than the payload we
/// ever let accumulate, so quinn's internal overflow handling is unreachable.
pub(crate) const DATAGRAM_SEND_BUFFER: usize = 1024 * 1024;
/// How much unsent datagram payload we tolerate before dropping at our own
/// layer. Freshness traffic: ~100 ms of video at 10 Mbps is already too much
/// to be worth delivering, and dropping here keeps the loss in our stats.
const DATAGRAM_PAYLOAD_CEILING: usize = 128 * 1024;

#[derive(Debug, Clone, Default)]
pub struct LinkStats {
    pub rtt: Duration,
    pub lost_packets: u64,
    pub sent_packets: u64,
    pub congestion_window: u64,
    pub bytes_sent: u64,
    pub bytes_recv: u64,
    pub datagrams_dropped_send: u64,
    pub recv_dropped: u64,
    pub queues: Vec<(ChannelId, QueueStats)>,
}

struct Chan {
    queue: Mutex<SendQueue>,
    notify: Notify,
    inbound_tx: mpsc::Sender<Bytes>,
    inbound_rx: Mutex<Option<mpsc::Receiver<Bytes>>>,
}

/// Channel keys plus a signal for readers waiting on them.
#[derive(Clone)]
pub(crate) struct KeyState {
    pub keys: Arc<RwLock<Option<Arc<ChannelKeys>>>>,
    /// Notified once keys are installed. Readers of encrypted channels wait on
    /// this rather than treating an early frame as plaintext.
    pub secured: Arc<Notify>,
}

impl KeyState {
    fn new() -> Self {
        Self { keys: Arc::new(RwLock::new(None)), secured: Arc::new(Notify::new()) }
    }
    pub(crate) fn get(&self) -> Option<Arc<ChannelKeys>> {
        self.keys.read().clone()
    }
    /// Keys for `ch`, waiting for them if the channel requires encryption.
    pub(crate) async fn get_for(&self, ch: ChannelId) -> Option<Arc<ChannelKeys>> {
        if ch.always_plaintext() {
            return None;
        }
        loop {
            if let Some(k) = self.get() {
                return Some(k);
            }
            // `notified()` is registered before re-checking, so no wakeup is lost.
            let waiter = self.secured.notified();
            if let Some(k) = self.get() {
                return Some(k);
            }
            waiter.await;
        }
    }
}

pub struct Link {
    conn: quinn::Connection,
    kind: LinkKind,
    keys: KeyState,
    chans: Vec<Arc<Chan>>,
    closed: AtomicBool,
    recv_dropped: AtomicU64,
    dg_dropped: AtomicU64,
    extra_tx: mpsc::Sender<ExtraStream>,
    extra_rx: Mutex<Option<mpsc::Receiver<ExtraStream>>>,
}

impl std::fmt::Debug for Link {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Link")
            .field("kind", &self.kind)
            .field("peer", &self.conn.remote_address())
            .field("secure", &self.is_secure())
            .field("closed", &self.is_closed())
            .finish()
    }
}

/// An additional inbound reliable stream (used for per-transfer file streams).
pub struct ExtraStream {
    pub channel: ChannelId,
    pub reader: FrameReader,
}

impl Link {
    pub fn new(conn: quinn::Connection, kind: LinkKind) -> Arc<Self> {
        let chans = ChannelId::ALL
            .iter()
            .map(|&ch| {
                let cap = match ch.class() {
                    TrafficClass::Interactive => 256,
                    TrafficClass::Realtime => 64,
                    TrafficClass::Fresh => 512, // datagram packets, reassembler applies freshness
                    TrafficClass::Moderate => 64,
                    TrafficClass::Bulk => 64,
                };
                let (tx, rx) = mpsc::channel(cap);
                let mut q = SendQueue::new(ch);
                q = match ch {
                    ChannelId::Input => q.with_coalescer(coalesce_input),
                    ChannelId::Cursor => q.with_coalescer(coalesce_cursor),
                    _ => q,
                };
                Arc::new(Chan { queue: Mutex::new(q), notify: Notify::new(), inbound_tx: tx, inbound_rx: Mutex::new(Some(rx)) })
            })
            .collect();
        let (extra_tx, extra_rx) = mpsc::channel(16);
        let link = Arc::new(Self {
            conn,
            kind,
            keys: KeyState::new(),
            chans,
            closed: AtomicBool::new(false),
            recv_dropped: AtomicU64::new(0),
            dg_dropped: AtomicU64::new(0),
            extra_tx,
            extra_rx: Mutex::new(Some(extra_rx)),
        });
        for ch in ChannelId::ALL {
            tokio::spawn(Self::send_task(link.clone(), ch));
        }
        tokio::spawn(Self::accept_streams_task(link.clone()));
        tokio::spawn(Self::datagram_task(link.clone()));
        link
    }

    pub fn kind(&self) -> LinkKind {
        self.kind
    }
    pub fn remote_address(&self) -> std::net::SocketAddr {
        self.conn.remote_address()
    }
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Relaxed) || self.conn.close_reason().is_some()
    }
    /// Resolves when the underlying connection is gone.
    pub async fn closed(&self) -> quinn::ConnectionError {
        self.conn.closed().await
    }
    pub fn close(&self, reason: &str) {
        self.closed.store(true, Ordering::Relaxed);
        self.conn.close(0u32.into(), reason.as_bytes());
    }

    /// Enable end-to-end encryption. Called by the session layer once the
    /// Noise handshake on the Control channel completes. All frames sent or
    /// received afterwards are sealed/opened per channel.
    pub fn secure(&self, keys: ChannelKeys) {
        *self.keys.keys.write() = Some(Arc::new(keys));
        self.keys.secured.notify_waiters();
    }
    pub fn is_secure(&self) -> bool {
        self.keys.get().is_some()
    }

    /// Largest datagram payload the caller may send on a datagram channel.
    pub fn max_datagram_payload(&self) -> usize {
        let mds = self.conn.max_datagram_size().unwrap_or(1200);
        mds.saturating_sub(1 + stream_crypto::channel::OVERHEAD)
    }

    // ------------------------------------------------------------ sending

    /// Enqueue a message. Non-blocking; applies the channel's queue policy.
    /// Bulk channels (file transfer) use `open_extra_stream` instead: one
    /// QUIC stream per transfer, flow-controlled by QUIC.
    pub fn send(&self, ch: ChannelId, msg: Bytes) -> Result<PushResult> {
        if self.is_closed() {
            return Err(TransportError::Closed);
        }
        if ch.class() == TrafficClass::Bulk {
            return Err(TransportError::Protocol("bulk channels use open_extra_stream"));
        }
        let c = &self.chans[ch as usize];
        // Capture the encryption state *now*, so a message queued before
        // `secure()` is never sealed after it (that would corrupt the last
        // plaintext handshake message).
        let item = Outgoing { plain: msg, keys: if ch.always_plaintext() { None } else { self.keys.get() } };
        let r = c.queue.lock().push(item);
        match r {
            PushResult::Full => Err(TransportError::Full),
            r => {
                c.notify.notify_one();
                Ok(r)
            }
        }
    }

    /// Open an additional reliable stream on `ch` (e.g. one per file transfer).
    pub async fn open_extra_stream(&self, ch: ChannelId) -> Result<FrameWriter> {
        let mut s = self.conn.open_uni().await?;
        s.set_priority(priority(ch)).ok();
        s.write_all(&[ch as u8]).await?;
        Ok(FrameWriter { stream: s, ch, keys: self.keys.clone() })
    }

    /// Take the receiver of extra inbound streams (once).
    pub fn take_extra_streams(&self) -> Option<mpsc::Receiver<ExtraStream>> {
        self.extra_rx.lock().take()
    }

    // ------------------------------------------------------------ receiving

    /// Take the inbound receiver for a channel (once per channel).
    pub fn take_receiver(&self, ch: ChannelId) -> Option<mpsc::Receiver<Bytes>> {
        self.chans[ch as usize].inbound_rx.lock().take()
    }

    pub fn stats(&self) -> LinkStats {
        let s = self.conn.stats();
        LinkStats {
            rtt: s.path.rtt,
            lost_packets: s.path.lost_packets,
            sent_packets: s.path.sent_packets,
            congestion_window: s.path.cwnd,
            bytes_sent: s.udp_tx.bytes,
            bytes_recv: s.udp_rx.bytes,
            datagrams_dropped_send: self.dg_dropped.load(Ordering::Relaxed),
            recv_dropped: self.recv_dropped.load(Ordering::Relaxed),
            queues: ChannelId::ALL.iter().map(|&c| (c, self.chans[c as usize].queue.lock().stats())).collect(),
        }
    }
    pub fn rtt(&self) -> Duration {
        self.conn.rtt()
    }

    // ------------------------------------------------------------ tasks

    async fn send_task(link: Arc<Link>, ch: ChannelId) {
        let c = link.chans[ch as usize].clone();
        let mut stream: Option<quinn::SendStream> = None;
        loop {
            let msg = loop {
                if let Some(m) = c.queue.lock().pop() {
                    break m;
                }
                if link.is_closed() {
                    return;
                }
                c.notify.notified().await;
            };
            let frame = msg.seal(ch);
            if ch.is_datagram() {
                let mut b = BytesMut::with_capacity(1 + frame.len());
                b.put_u8(ch as u8);
                b.put_slice(&frame);
                let b = b.freeze();
                // Datagrams are freshness traffic. We drop here, at our own
                // layer, once queued payload passes DATAGRAM_PAYLOAD_CEILING:
                //   * drops land in our diagnostics instead of vanishing, and
                //   * quinn's own overflow path is never entered — in
                //     quinn-proto 0.11.17 it double-subtracts its
                //     `payload_bytes` accounting (`pop_front` already
                //     subtracts) and underflows.
                // `datagram_send_buffer_space()` reports the buffer minus
                // queued payload, so this bounds queued payload directly.
                let space = link.conn.datagram_send_buffer_space();
                if space + DATAGRAM_PAYLOAD_CEILING < DATAGRAM_SEND_BUFFER + b.len() {
                    link.dg_dropped.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
                match link.conn.send_datagram(b) {
                    Ok(()) => {}
                    Err(quinn::SendDatagramError::ConnectionLost(_)) => return,
                    Err(_) => {
                        link.dg_dropped.fetch_add(1, Ordering::Relaxed);
                    }
                }
            } else {
                if stream.is_none() {
                    match link.conn.open_uni().await {
                        Ok(mut s) => {
                            s.set_priority(priority(ch)).ok();
                            if s.write_all(&[ch as u8]).await.is_err() {
                                return;
                            }
                            stream = Some(s);
                        }
                        Err(_) => return,
                    }
                }
                let s = stream.as_mut().unwrap();
                let mut hdr = [0u8; 4];
                hdr.copy_from_slice(&(frame.len() as u32).to_le_bytes());
                if s.write_all(&hdr).await.is_err() || s.write_all(&frame).await.is_err() {
                    return;
                }
            }
        }
    }

    async fn accept_streams_task(link: Arc<Link>) {
        loop {
            let recv = match link.conn.accept_uni().await {
                Ok(r) => r,
                Err(_) => {
                    link.closed.store(true, Ordering::Relaxed);
                    return;
                }
            };
            let l = link.clone();
            tokio::spawn(async move {
                let mut r = FrameReader::new(recv, l.keys.clone());
                let ch = match r.read_channel_byte().await {
                    Ok(Some(ch)) => ch,
                    other => {
                        tracing::debug!(?other, "inbound stream without a valid channel byte");
                        return;
                    }
                };
                r.ch = ch;
                // Bulk channels: every stream is its own transfer.
                if ch.class() == TrafficClass::Bulk {
                    let _ = l.extra_tx.send(ExtraStream { channel: ch, reader: r }).await;
                    return;
                }
                let tx = l.chans[ch as usize].inbound_tx.clone();
                loop {
                    match r.next().await {
                        Ok(Some(f)) => {
                            if tx.send(f).await.is_err() {
                                return;
                            }
                        }
                        Ok(None) => return,
                        Err(e) => {
                            tracing::debug!(?ch, "stream read error: {e}");
                            return;
                        }
                    }
                }
            });
        }
    }

    async fn datagram_task(link: Arc<Link>) {
        loop {
            let d = match link.conn.read_datagram().await {
                Ok(d) => d,
                Err(_) => {
                    link.closed.store(true, Ordering::Relaxed);
                    return;
                }
            };
            if d.is_empty() {
                continue;
            }
            let Some(ch) = ChannelId::from_u8(d[0]) else { continue };
            let body = d.slice(1..);
            let frame = match link.keys.get() {
                Some(k) if !ch.always_plaintext() => match k.channel(ch).open(&body) {
                    Ok(p) => Bytes::from(p),
                    Err(_) => {
                        link.recv_dropped.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                },
                _ => body,
            };
            if link.chans[ch as usize].inbound_tx.try_send(frame).is_err() {
                link.recv_dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

fn priority(ch: ChannelId) -> i32 {
    match ch.class() {
        TrafficClass::Interactive => 100,
        TrafficClass::Realtime => 80,
        TrafficClass::Fresh => 60,
        TrafficClass::Moderate => 40,
        TrafficClass::Bulk => 0,
    }
}

/// Reads length-prefixed frames from a uni stream, decrypting when keys are set.
pub struct FrameReader {
    stream: quinn::RecvStream,
    ch: ChannelId,
    /// Shared with the Link. Encrypted channels *wait* for keys rather than
    /// treating an early frame as plaintext: a peer can legitimately send its
    /// first encrypted frame before we have finished installing our own keys.
    keys: KeyState,
    buf: BytesMut,
}

impl FrameReader {
    fn new(stream: quinn::RecvStream, keys: KeyState) -> Self {
        Self { stream, ch: ChannelId::Control, keys, buf: BytesMut::with_capacity(64 * 1024) }
    }
    async fn fill(&mut self, need: usize) -> Result<bool> {
        while self.buf.len() < need {
            let mut tmp = vec![0u8; (need - self.buf.len()).max(16 * 1024)];
            match self.stream.read(&mut tmp).await? {
                Some(n) => self.buf.put_slice(&tmp[..n]),
                None => return Ok(false),
            }
        }
        Ok(true)
    }
    async fn read_channel_byte(&mut self) -> Result<Option<ChannelId>> {
        if !self.fill(1).await? {
            return Ok(None);
        }
        let b = self.buf.get_u8();
        Ok(ChannelId::from_u8(b))
    }
    pub fn channel(&self) -> ChannelId {
        self.ch
    }
    /// Next decrypted frame; `None` at end of stream.
    pub async fn next(&mut self) -> Result<Option<Bytes>> {
        if !self.fill(4).await? {
            return Ok(None);
        }
        let len = u32::from_le_bytes(self.buf[..4].try_into().unwrap()) as usize;
        if len > MAX_FRAME {
            return Err(TransportError::Protocol("frame too large"));
        }
        if !self.fill(4 + len).await? {
            return Ok(None);
        }
        self.buf.advance(4);
        let frame = self.buf.split_to(len).freeze();
        match self.keys.get_for(self.ch).await {
            Some(k) => Ok(Some(Bytes::from(k.channel(self.ch).open(&frame)?))),
            None => Ok(Some(frame)),
        }
    }
}

/// Writes length-prefixed (sealed) frames to a uni stream.
pub struct FrameWriter {
    stream: quinn::SendStream,
    ch: ChannelId,
    keys: KeyState,
}

impl FrameWriter {
    pub async fn write(&mut self, msg: &[u8]) -> Result<()> {
        let keys = if self.ch.always_plaintext() { None } else { self.keys.get() };
        let frame = match &keys {
            Some(k) => k.channel(self.ch).seal(msg),
            None => Bytes::copy_from_slice(msg),
        };
        self.stream.write_all(&(frame.len() as u32).to_le_bytes()).await?;
        self.stream.write_all(&frame).await?;
        Ok(())
    }
    pub async fn finish(mut self) -> Result<()> {
        self.stream.finish()?;
        let _ = self.stream.stopped().await;
        Ok(())
    }
}
