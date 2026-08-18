//! Host-side pairing flow driver: pairing WS mailbox ↔ `HostPairing` machine,
//! with the local approval prompt in the middle.

use crate::host::{Host, HostEvent, PairingPrompt};
use std::sync::Arc;
use stream_pairing::{HostPairing, PairMsg, PairingOutcome, PairingStep};
use stream_protocol::SessionId;
use stream_svc::PairStartReply;

pub async fn run_host_pairing(host: Arc<Host>, reply: PairStartReply, mut cancel: tokio::sync::oneshot::Receiver<()>) {
    let Some(sid) = SessionId::from_hex(&reply.session_id) else {
        host.emit_event(HostEvent::PairingFailed("bad session id".into())).await;
        return;
    };
    let mut sock = match stream_svc::presence::pairing_connect(&host.api, &reply.session_id, "host").await {
        Ok(s) => s,
        Err(e) => {
            host.emit_event(HostEvent::PairingFailed(e.to_string())).await;
            return;
        }
    };
    let mut machine = HostPairing::new(
        host.identity.clone(),
        &host.config.device_name,
        crate::host::HostConfig::platform(),
        &reply.code,
        sid.0,
        host.config.require_pairing_approval,
    );
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(reply.expires_in_secs.max(30));
    loop {
        let msg = tokio::select! {
            _ = &mut cancel => {
                let _ = sock.tx.send(PairMsg::Abort { reason: "cancelled".into() }).await;
                return;
            }
            _ = tokio::time::sleep_until(deadline) => {
                let _ = sock.tx.send(PairMsg::Abort { reason: "expired".into() }).await;
                host.emit_event(HostEvent::PairingFailed("pairing code expired".into())).await;
                return;
            }
            m = sock.rx.recv() => match m {
                Some(m) => m,
                None => {
                    if !machine.is_finished() {
                        host.emit_event(HostEvent::PairingFailed("connection lost".into())).await;
                    }
                    return;
                }
            },
        };
        match machine.handle(msg) {
            Ok((out, step)) => {
                for m in out {
                    let _ = sock.tx.send(m).await;
                }
                match step {
                    PairingStep::NeedsApproval(peer) => {
                        let rx = host
                            .request_approval(PairingPrompt {
                                name: peer.name.clone(),
                                platform: peer.platform.clone(),
                                device_id: peer.public.device_id(),
                            })
                            .await;
                        let approved = tokio::select! {
                            _ = &mut cancel => false,
                            _ = tokio::time::sleep_until(deadline) => false,
                            r = rx => r.unwrap_or(false),
                        };
                        if approved {
                            match machine.approve() {
                                Ok((out, step)) => {
                                    for m in out {
                                        let _ = sock.tx.send(m).await;
                                    }
                                    if let PairingStep::Finished(PairingOutcome::Paired(peer)) = step {
                                        host.record_pairing(peer).await;
                                    }
                                }
                                Err(e) => host.emit_event(HostEvent::PairingFailed(e.to_string())).await,
                            }
                        } else {
                            let (out, _) = machine.decline();
                            for m in out {
                                let _ = sock.tx.send(m).await;
                            }
                            host.emit_event(HostEvent::PairingFailed("declined".into())).await;
                        }
                        return;
                    }
                    PairingStep::Finished(PairingOutcome::Paired(peer)) => {
                        host.record_pairing(peer).await;
                        return;
                    }
                    PairingStep::Finished(PairingOutcome::Aborted(r)) => {
                        host.emit_event(HostEvent::PairingFailed(r)).await;
                        return;
                    }
                    PairingStep::Waiting => {}
                }
            }
            Err(e) => {
                // Wrong code / tampering: abort the transaction; the code is
                // already consumed server-side, so a fresh StartPairing is needed.
                let _ = sock.tx.send(PairMsg::Abort { reason: "verification failed".into() }).await;
                host.emit_event(HostEvent::PairingFailed(e.to_string())).await;
                return;
            }
        }
    }
}
