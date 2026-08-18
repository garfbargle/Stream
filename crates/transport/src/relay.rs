//! Relay attach: dial the relay, present a `RelayGrant`, wait for the peer.
//! After attach the connection behaves exactly like a direct peer link — the
//! relay copies uni streams and datagrams between the two attached peers.
//!
//! Attach protocol (bidi stream 0):
//!   → `[len: u16 LE][RelayGrant CBOR]`
//!   ← `ATTACHED` (0x01) once accepted, then `PEER_READY` (0x02) once the
//!     other side attached; `REJECTED` (0x7f) + reason on failure.

use crate::link::Link;
use crate::{Result, TransportError};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use stream_crypto::token::RelayGrant;
use stream_protocol::diagnostics::LinkKind;

pub const ATTACHED: u8 = 0x01;
pub const PEER_READY: u8 = 0x02;
pub const REJECTED: u8 = 0x7f;

pub struct RelayAttach {
    pub addr: SocketAddr,
    pub server_name: String,
    pub grant: RelayGrant,
    /// How long to wait for the peer once attached.
    pub peer_timeout: Duration,
}

/// Dial the relay and wait until the peer is attached too.
pub async fn attach(ep: &quinn::Endpoint, cfg: quinn::ClientConfig, a: RelayAttach) -> Result<Arc<Link>> {
    let conn = ep.connect_with(cfg, a.addr, &a.server_name)?.await?;
    let (mut tx, mut rx) = conn.open_bi().await?;
    let g = a.grant.encode();
    tx.write_all(&(g.len() as u16).to_le_bytes()).await?;
    tx.write_all(&g).await?;
    let mut b = [0u8; 1];
    rx.read_exact(&mut b).await.map_err(|_| TransportError::Protocol("relay closed during attach"))?;
    match b[0] {
        ATTACHED => {}
        REJECTED => {
            let reason = rx.read_to_end(256).await.unwrap_or_default();
            return Err(TransportError::Rejected(String::from_utf8_lossy(&reason).into_owned()));
        }
        _ => return Err(TransportError::Protocol("bad relay attach reply")),
    }
    tokio::time::timeout(a.peer_timeout, rx.read_exact(&mut b))
        .await
        .map_err(|_| TransportError::Timeout)?
        .map_err(|_| TransportError::Protocol("relay closed waiting for peer"))?;
    if b[0] != PEER_READY {
        return Err(TransportError::Protocol("bad relay peer-ready reply"));
    }
    // Keep the control bidi stream open for the connection lifetime (relay
    // uses its closure as our detach signal).
    tokio::spawn(async move {
        let _keep = tx;
        let _ = rx.read_to_end(1).await;
    });
    Ok(Link::new(conn, LinkKind::Relayed))
}
