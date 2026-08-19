//! Choosing *one* link when several paths succeed.
//!
//! Both peers try direct and relay simultaneously, and both can succeed. If
//! each side simply kept whichever finished first they could end up holding
//! different links — both "connected", no bytes flowing. So the two sides play
//! asymmetric roles:
//!
//! * the **client** decides, preferring direct when it lands within a short
//!   grace period, and closes the path it did not choose;
//! * the **host** adopts whichever link actually delivers the first control
//!   message, and closes the others.
//!
//! The decision therefore rides on real traffic rather than on timing luck.
//!
//! Every candidate that is *not* chosen must be closed explicitly — including
//! ones that finish establishing after the decision. A `Link` keeps its own
//! QUIC connection alive (its tasks hold the connection and the peer's
//! keep-alives defeat the idle timeout), so a merely-dropped loser would linger
//! as a live connection for the whole session.

use crate::link::Link;
use crate::{Result, TransportError};
use bytes::Bytes;
use std::sync::Arc;
use std::time::Duration;
use stream_protocol::diagnostics::LinkKind;
use stream_protocol::ChannelId;
use tokio::sync::mpsc;

/// A link that finished establishing, tagged with how it got there.
pub struct LinkCandidate {
    pub kind: LinkKind,
    pub link: Arc<Link>,
}

/// After a decision, keep draining the candidate channel so late arrivals are
/// closed rather than left alive.
fn close_late_arrivals(mut candidates: mpsc::Receiver<LinkCandidate>, reason: &'static str) {
    tokio::spawn(async move {
        while let Some(c) = candidates.recv().await {
            c.link.close(reason);
        }
    });
}

/// Host side: adopt the link that speaks first on `channel`.
///
/// Returns the chosen link, the first message it carried, and that channel's
/// receiver (already taken, so the caller keeps reading from it). Every other
/// candidate — already established, still waiting to speak, or arriving later
/// — is closed.
pub async fn adopt_by_first_message(
    mut candidates: mpsc::Receiver<LinkCandidate>,
    channel: ChannelId,
    timeout: Duration,
) -> Result<(Arc<Link>, Bytes, mpsc::Receiver<Bytes>)> {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut waiting = tokio::task::JoinSet::new();
    // Every candidate we have seen, so losers can be closed whichever state
    // they are in when the decision lands.
    let mut seen: Vec<Arc<Link>> = Vec::new();
    let mut closed_input = false;

    let close_all_but = |seen: &[Arc<Link>], keep: Option<&Arc<Link>>, reason: &str| {
        for l in seen {
            if keep.map_or(true, |k| !Arc::ptr_eq(k, l)) {
                l.close(reason);
            }
        }
    };

    loop {
        tokio::select! {
            candidate = candidates.recv(), if !closed_input => match candidate {
                Some(LinkCandidate { link, .. }) => {
                    seen.push(link.clone());
                    if let Some(mut rx) = link.take_receiver(channel) {
                        waiting.spawn(async move { rx.recv().await.map(|first| (link, first, rx)) });
                    }
                    // A link whose receiver is already taken can never speak
                    // to us here; it stays in `seen` and is closed with the
                    // rest.
                }
                None => closed_input = true,
            },
            finished = waiting.join_next(), if !waiting.is_empty() => {
                if let Some(Ok(Some((link, first, rx)))) = finished {
                    waiting.abort_all();
                    close_all_but(&seen, Some(&link), "another path won");
                    if !closed_input {
                        close_late_arrivals(candidates, "another path won");
                    }
                    return Ok((link, first, rx));
                }
                // A candidate closed before speaking: keep waiting on the rest.
            }
            _ = tokio::time::sleep_until(deadline) => {
                waiting.abort_all();
                close_all_but(&seen, None, "connection setup timed out");
                if !closed_input {
                    close_late_arrivals(candidates, "connection setup timed out");
                }
                return Err(TransportError::Timeout);
            }
        }
        if closed_input && waiting.is_empty() {
            close_all_but(&seen, None, "no usable path");
            return Err(TransportError::Timeout);
        }
    }
}

/// Client side: take the first link that establishes, but give direct a short
/// grace period to overtake the relay — a direct path is worth a little wait,
/// and the relay is already proven by the time we start counting. Whatever is
/// not chosen (now or later) is closed.
pub async fn prefer_direct(mut candidates: mpsc::Receiver<LinkCandidate>, grace: Duration, timeout: Duration) -> Result<Arc<Link>> {
    let deadline = tokio::time::Instant::now() + timeout;
    let first = tokio::time::timeout_at(deadline, candidates.recv())
        .await
        .map_err(|_| TransportError::Timeout)?
        .ok_or(TransportError::Timeout)?;
    let chosen = if first.kind == LinkKind::Direct {
        first.link
    } else {
        // Relay landed first: wait briefly to see whether direct catches up.
        match tokio::time::timeout(grace, candidates.recv()).await {
            Ok(Some(second)) if second.kind == LinkKind::Direct => {
                first.link.close("direct path available");
                second.link
            }
            Ok(Some(second)) => {
                second.link.close("another path won");
                first.link
            }
            _ => first.link,
        }
    };
    close_late_arrivals(candidates, "another path won");
    Ok(chosen)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::endpoint::peer_endpoint;

    async fn pair() -> (Arc<Link>, Arc<Link>) {
        let a = peer_endpoint("127.0.0.1:0".parse().unwrap()).unwrap();
        let b = peer_endpoint("127.0.0.1:0".parse().unwrap()).unwrap();
        let addr_b = b.local_addr().unwrap();
        let accept = tokio::spawn(async move { b.accept().await.unwrap().await.unwrap() });
        let ca = a.connect(addr_b, "stream-peer").unwrap().await.unwrap();
        let cb = accept.await.unwrap();
        (Link::new(ca, LinkKind::Direct), Link::new(cb, LinkKind::Direct))
    }

    /// The link that speaks first wins; every other candidate — including one
    /// that establishes only after the decision — ends up closed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn losers_are_closed_even_when_late() {
        let (client_a, host_a) = pair().await; // will speak
        let (_client_b, host_b) = pair().await; // silent loser
        let (_client_c, host_c) = pair().await; // arrives after the decision

        let (tx, rx) = mpsc::channel(4);
        tx.send(LinkCandidate { kind: LinkKind::Relayed, link: host_a.clone() }).await.unwrap();
        tx.send(LinkCandidate { kind: LinkKind::Direct, link: host_b.clone() }).await.unwrap();
        client_a.send(ChannelId::Handshake, Bytes::from_static(b"m1")).unwrap();

        let (won, first, _rx) = adopt_by_first_message(rx, ChannelId::Handshake, Duration::from_secs(5)).await.unwrap();
        assert!(Arc::ptr_eq(&won, &host_a));
        assert_eq!(first, Bytes::from_static(b"m1"));
        assert!(!host_a.is_closed());

        // Late arrival: closed by the drain task.
        tx.send(LinkCandidate { kind: LinkKind::Direct, link: host_c.clone() }).await.unwrap();
        for l in [&host_b, &host_c] {
            tokio::time::timeout(Duration::from_secs(2), l.closed()).await.expect("loser must be closed");
        }
    }

    /// Relay first, direct within grace: direct wins and the relay is closed.
    /// Relay first, nothing else: relay is kept and a late direct is closed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn prefer_direct_closes_the_path_it_did_not_choose() {
        let (_c1, relay1) = pair().await;
        let (_c2, direct1) = pair().await;
        let (tx, rx) = mpsc::channel(4);
        tx.send(LinkCandidate { kind: LinkKind::Relayed, link: relay1.clone() }).await.unwrap();
        tx.send(LinkCandidate { kind: LinkKind::Direct, link: direct1.clone() }).await.unwrap();
        let chosen = prefer_direct(rx, Duration::from_millis(500), Duration::from_secs(5)).await.unwrap();
        assert!(Arc::ptr_eq(&chosen, &direct1));
        tokio::time::timeout(Duration::from_secs(2), relay1.closed()).await.expect("relay closed");

        let (_c3, relay2) = pair().await;
        let (_c4, direct2) = pair().await;
        let (tx, rx) = mpsc::channel(4);
        tx.send(LinkCandidate { kind: LinkKind::Relayed, link: relay2.clone() }).await.unwrap();
        let chosen = prefer_direct(rx, Duration::from_millis(100), Duration::from_secs(5)).await.unwrap();
        assert!(Arc::ptr_eq(&chosen, &relay2));
        tx.send(LinkCandidate { kind: LinkKind::Direct, link: direct2.clone() }).await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), direct2.closed()).await.expect("late direct closed");
        assert!(!relay2.is_closed());
    }
}
