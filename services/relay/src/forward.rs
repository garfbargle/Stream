//! Opaque forwarding. Structure is preserved exactly: one inbound uni stream
//! becomes one outbound uni stream copied by its own task, and datagrams stay
//! datagrams. That is what keeps the input channel independent of the video
//! channel end-to-end — the relay adds no shared queue for them to contend in.

use crate::session::Pending;
use std::sync::atomic::Ordering;
use std::sync::Arc;

/// Forward until either side closes.
pub async fn relay_bidirectional(host: quinn::Connection, client: quinn::Connection, pending: Arc<Pending>, byte_quota: u64) {
    let a = tokio::spawn(pump(client.clone(), host.clone(), pending.clone(), byte_quota));
    let b = tokio::spawn(pump(host.clone(), client.clone(), pending.clone(), byte_quota));
    tokio::select! {
        _ = host.closed() => {}
        _ = client.closed() => {}
        _ = a => {}
        _ = b => {}
    }
    host.close(0u32.into(), b"peer left");
    client.close(0u32.into(), b"peer left");
}

/// Copy every uni stream and datagram from `src` to `dst`.
async fn pump(src: quinn::Connection, dst: quinn::Connection, pending: Arc<Pending>, byte_quota: u64) {
    let streams = {
        let src = src.clone();
        let dst = dst.clone();
        let pending = pending.clone();
        async move {
            loop {
                let Ok(recv) = src.accept_uni().await else { return };
                let dst = dst.clone();
                let pending = pending.clone();
                // Each stream gets its own task: no head-of-line blocking
                // between channels as they cross the relay.
                tokio::spawn(async move {
                    let Ok(send) = dst.open_uni().await else { return };
                    copy_stream(recv, send, pending, byte_quota).await;
                });
            }
        }
    };
    let datagrams = async move {
        loop {
            match src.read_datagram().await {
                Ok(d) => {
                    let n = d.len() as u64;
                    // Datagrams are freshness traffic: if the peer's send
                    // buffer is full we drop rather than queue.
                    let _ = dst.send_datagram(d);
                    if over_quota(&pending, n, byte_quota) {
                        return;
                    }
                }
                Err(_) => return,
            }
        }
    };
    tokio::select! {
        _ = streams => {}
        _ = datagrams => {}
    }
}

async fn copy_stream(mut recv: quinn::RecvStream, mut send: quinn::SendStream, pending: Arc<Pending>, byte_quota: u64) {
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        match recv.read(&mut buf).await {
            Ok(Some(n)) => {
                if send.write_all(&buf[..n]).await.is_err() {
                    return;
                }
                if over_quota(&pending, n as u64, byte_quota) {
                    return;
                }
            }
            Ok(None) => {
                let _ = send.finish();
                return;
            }
            Err(_) => return,
        }
    }
}

fn over_quota(pending: &Pending, n: u64, quota: u64) -> bool {
    let total = pending.bytes.fetch_add(n, Ordering::Relaxed) + n;
    quota > 0 && total > quota
}
