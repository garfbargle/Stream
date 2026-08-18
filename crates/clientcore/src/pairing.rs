//! Client-side pairing driver: claim the code, run the PAKE transaction over
//! the pairing mailbox, persist the host.

use crate::client::{Client, ClientEvent};
use std::sync::Arc;
use stream_pairing::{ClientPairing, PairMsg, PairingOutcome, PairingStep};
use stream_protocol::SessionId;

pub async fn run_client_pairing(client: Arc<Client>, code: String) {
    let Some(code) = stream_pairing::PairingCode::parse(&code) else {
        client.emit_event(ClientEvent::PairingFailed("enter the six digits shown on the computer".into())).await;
        return;
    };
    let claim = match client.api.pair_claim(code.as_str()).await {
        Ok(c) => c,
        Err(stream_svc::SvcError::Api { status: 404, .. }) => {
            client.emit_event(ClientEvent::PairingFailed("code not recognized — it may have expired".into())).await;
            return;
        }
        Err(stream_svc::SvcError::Api { status: 429, .. }) => {
            client.emit_event(ClientEvent::PairingFailed("too many attempts — wait a minute".into())).await;
            return;
        }
        Err(e) => {
            client.emit_event(ClientEvent::PairingFailed(e.to_string())).await;
            return;
        }
    };
    let Some(sid) = SessionId::from_hex(&claim.session_id) else {
        client.emit_event(ClientEvent::PairingFailed("bad session id".into())).await;
        return;
    };
    let mut sock = match stream_svc::presence::pairing_connect(&client.api, &claim.session_id, "client").await {
        Ok(s) => s,
        Err(e) => {
            client.emit_event(ClientEvent::PairingFailed(e.to_string())).await;
            return;
        }
    };
    let (mut machine, first) = ClientPairing::start(client.identity.clone(), &client.config.device_name, Client::platform(), code.as_str(), sid.0);
    if sock.tx.send(first).await.is_err() {
        client.emit_event(ClientEvent::PairingFailed("connection lost".into())).await;
        return;
    }
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(150);
    loop {
        let msg = tokio::select! {
            _ = tokio::time::sleep_until(deadline) => {
                client.emit_event(ClientEvent::PairingFailed("pairing timed out".into())).await;
                return;
            }
            m = sock.rx.recv() => match m {
                Some(m) => m,
                None => {
                    client.emit_event(ClientEvent::PairingFailed("connection lost".into())).await;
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
                    PairingStep::Finished(PairingOutcome::Paired(host)) => {
                        // Signal Done so the service records the pairing row.
                        let _ = sock.tx.send(PairMsg::Done).await;
                        if let Some(d) = client.record_host(host).await {
                            client.emit_event(ClientEvent::Paired { host: d }).await;
                        }
                        return;
                    }
                    PairingStep::Finished(PairingOutcome::Aborted(r)) => {
                        client.emit_event(ClientEvent::PairingFailed(r)).await;
                        return;
                    }
                    _ => {}
                }
            }
            Err(e) => {
                let _ = sock.tx.send(PairMsg::Abort { reason: "verification failed".into() }).await;
                client.emit_event(ClientEvent::PairingFailed(e.to_string())).await;
                return;
            }
        }
    }
}
