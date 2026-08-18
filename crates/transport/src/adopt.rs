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

/// Host side: adopt the link that speaks first on `channel`.
///
/// Returns the chosen link, the first message it carried, and that channel's
/// receiver (already taken, so the caller keeps reading from it). Every other
/// candidate is closed.
pub async fn adopt_by_first_message(
    mut candidates: mpsc::Receiver<LinkCandidate>,
    channel: ChannelId,
    timeout: Duration,
) -> Result<(Arc<Link>, Bytes, mpsc::Receiver<Bytes>)> {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut waiting = tokio::task::JoinSet::new();
    let mut rejected: Vec<Arc<Link>> = Vec::new();
    let mut closed_input = false;

    loop {
        tokio::select! {
            candidate = candidates.recv(), if !closed_input => match candidate {
                Some(LinkCandidate { link, .. }) => {
                    match link.take_receiver(channel) {
                        Some(mut rx) => {
                            waiting.spawn(async move { rx.recv().await.map(|first| (link, first, rx)) });
                        }
                        None => rejected.push(link),
                    }
                }
                None => closed_input = true,
            },
            finished = waiting.join_next(), if !waiting.is_empty() => {
                if let Some(Ok(Some((link, first, rx)))) = finished {
                    // Everything still pending loses; close it so the peer and
                    // the relay both learn immediately.
                    waiting.abort_all();
                    for other in rejected {
                        other.close("another path won");
                    }
                    return Ok((link, first, rx));
                }
            }
            _ = tokio::time::sleep_until(deadline) => {
                for other in rejected {
                    other.close("connection setup timed out");
                }
                return Err(TransportError::Timeout);
            }
        }
        if closed_input && waiting.is_empty() {
            for other in rejected {
                other.close("no usable path");
            }
            return Err(TransportError::Timeout);
        }
    }
}

/// Client side: take the first link that establishes, but give direct a short
/// grace period to overtake the relay — a direct path is worth a little wait,
/// and the relay is already proven by the time we start counting.
pub async fn prefer_direct(mut candidates: mpsc::Receiver<LinkCandidate>, grace: Duration, timeout: Duration) -> Result<Arc<Link>> {
    let deadline = tokio::time::Instant::now() + timeout;
    let first = tokio::time::timeout_at(deadline, candidates.recv())
        .await
        .map_err(|_| TransportError::Timeout)?
        .ok_or(TransportError::Timeout)?;
    if first.kind == LinkKind::Direct {
        return Ok(first.link);
    }
    // Relay landed first: wait briefly to see whether direct catches up.
    match tokio::time::timeout(grace, candidates.recv()).await {
        Ok(Some(second)) if second.kind == LinkKind::Direct => {
            first.link.close("direct path available");
            Ok(second.link)
        }
        _ => Ok(first.link),
    }
}
