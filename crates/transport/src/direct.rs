//! Direct connectivity: candidate gathering and simultaneous-open hole punching.
//!
//! Both peers learn each other's candidates through signaling (local
//! interface addresses plus the server-reflexive address observed by the
//! service). Both then dial every candidate from the *same* UDP socket they
//! accept on: dialing punches a hole in the local NAT so the peer's packets
//! arrive on an already-open mapping.
//!
//! Because both sides dial, several connections can exist at once. The client
//! picks one and marks it (`PUNCH_MAGIC`); the host adopts the marked one and
//! closes the rest. Without that step each side could keep a *different*
//! connection and no traffic would ever flow.

use crate::link::Link;
use crate::{Result, TransportError};
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;
use stream_protocol::diagnostics::LinkKind;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Candidates {
    pub addrs: Vec<SocketAddr>,
    /// Ephemeral self-signed cert fingerprint is intentionally *not* here:
    /// Noise authenticates the peer, TLS on direct links is unauthenticated.
    #[serde(default)]
    pub reflexive: Option<SocketAddr>,
}

/// Candidate addresses at which a socket bound to `local` can be reached.
///
/// A wildcard bind advertises every usable interface; a specific bind
/// advertises exactly that address (advertising other interfaces would hand
/// the peer addresses the socket cannot receive on).
pub fn candidates_for(local: SocketAddr) -> Vec<SocketAddr> {
    if local.ip().is_unspecified() {
        local_candidates(local.port())
    } else {
        vec![local]
    }
}

/// Local candidate addresses for `port` on every usable interface.
pub fn local_candidates(port: u16) -> Vec<SocketAddr> {
    let mut v = Vec::new();
    if let Ok(ifs) = if_addrs::get_if_addrs() {
        for i in ifs {
            if i.is_loopback() {
                continue;
            }
            match i.ip() {
                IpAddr::V4(ip) => {
                    if !ip.is_link_local() {
                        v.push(SocketAddr::new(ip.into(), port));
                    }
                }
                IpAddr::V6(ip) => {
                    // skip link-local (fe80::/10) & unique-local noise unless nothing else
                    if (ip.segments()[0] & 0xffc0) != 0xfe80 {
                        v.push(SocketAddr::new(ip.into(), port));
                    }
                }
            }
        }
    }
    v
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PunchRole {
    Client,
    Host,
}

/// Sent by the dialing side on its chosen connection so the accepting side can
/// tell which of several in-flight connections is the real one.
///
/// Hole punching means both peers dial: the host's probes exist only to open
/// its NAT mapping. Without this marker the host could accept a probe-induced
/// or retried connection while the client keeps a different one — both sides
/// would hold a live link and no bytes would ever flow between them. The
/// client therefore *selects* a connection and announces it; the host adopts
/// the connection that announces itself and discards the rest.
const PUNCH_MAGIC: &[u8] = b"stream-punch/1";

/// Try to establish a direct link.
///
/// * Client: dials every candidate, keeps the first connection that completes,
///   and marks it with `PUNCH_MAGIC`.
/// * Host: accepts connections while its own probes punch outward, and adopts
///   the first connection that carries the marker.
pub async fn punch(ep: quinn::Endpoint, role: PunchRole, peer: Candidates, timeout: Duration) -> Result<Arc<Link>> {
    let mut targets = peer.addrs.clone();
    if let Some(r) = peer.reflexive {
        if !targets.contains(&r) {
            targets.insert(0, r);
        }
    }
    if targets.is_empty() && role == PunchRole::Client {
        return Err(TransportError::NoCandidates);
    }
    let deadline = tokio::time::Instant::now() + timeout;

    match role {
        PunchRole::Client => {
            let conn = tokio::time::timeout_at(deadline, dial_any(ep, targets))
                .await
                .map_err(|_| TransportError::Timeout)?
                .ok_or(TransportError::Timeout)?;
            // Announce the chosen connection, repeatedly: datagrams are
            // unreliable and this one decides the whole session.
            for _ in 0..5 {
                if conn.send_datagram(Bytes::from_static(PUNCH_MAGIC)).is_err() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Ok(Link::new(conn, LinkKind::Direct))
        }
        PunchRole::Host => {
            // Probes are hole-punchers only; whatever they establish is dropped.
            let probes = tokio::spawn(dial_any(ep.clone(), targets));
            let adopted = tokio::time::timeout_at(deadline, accept_marked(ep)).await;
            probes.abort();
            let conn = adopted.map_err(|_| TransportError::Timeout)?.ok_or(TransportError::Timeout)?;
            Ok(Link::new(conn, LinkKind::Direct))
        }
    }
}

/// Dial every candidate in parallel, retrying a few times each (the first
/// probe usually only opens the local NAT mapping). Returns the first
/// connection that completes.
async fn dial_any(ep: quinn::Endpoint, targets: Vec<SocketAddr>) -> Option<quinn::Connection> {
    let mut set = tokio::task::JoinSet::new();
    for addr in targets {
        let ep = ep.clone();
        set.spawn(async move {
            for _ in 0..4 {
                if let Ok(connecting) = ep.connect(addr, "stream-peer") {
                    if let Ok(Ok(conn)) = tokio::time::timeout(Duration::from_millis(800), connecting).await {
                        return Some(conn);
                    }
                }
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
            None
        });
    }
    while let Some(r) = set.join_next().await {
        if let Ok(Some(conn)) = r {
            return Some(conn);
        }
    }
    None
}

/// Accept connections until one identifies itself with `PUNCH_MAGIC`.
async fn accept_marked(ep: quinn::Endpoint) -> Option<quinn::Connection> {
    let (tx, mut rx) = tokio::sync::mpsc::channel::<quinn::Connection>(4);
    let accepting = async move {
        while let Some(incoming) = ep.accept().await {
            let tx = tx.clone();
            tokio::spawn(async move {
                let Ok(conn) = incoming.await else { return };
                // The marker arrives immediately after the handshake; anything
                // that stays silent is a stray probe.
                match tokio::time::timeout(Duration::from_secs(3), conn.read_datagram()).await {
                    Ok(Ok(d)) if d.as_ref() == PUNCH_MAGIC => {
                        if tx.send(conn).await.is_err() {
                            // Another connection won the race.
                        }
                    }
                    _ => conn.close(0u32.into(), b"unmarked"),
                }
            });
        }
    };
    tokio::select! {
        conn = rx.recv() => conn,
        _ = accepting => None,
    }
}
