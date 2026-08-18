//! WebSocket helpers: presence (host) and pairing mailbox (both roles).

use crate::types::PresenceMsg;
use crate::{ApiClient, Result, SvcError};
use futures::{SinkExt, StreamExt};
use stream_pairing::PairMsg;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;

async fn connect(api: &ApiClient, path: &str) -> Result<tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>> {
    let mut req = api.ws_url(path).into_client_request()?;
    let (k, v) = api.ws_auth();
    req.headers_mut().insert(
        tokio_tungstenite::tungstenite::http::header::HeaderName::from_bytes(k.to_lowercase().as_bytes()).expect("header"),
        v.parse().expect("header value"),
    );
    let (ws, _) = tokio_tungstenite::connect_async(req).await?;
    Ok(ws)
}

/// Host presence connection: send/receive `PresenceMsg`s. The caller owns the
/// loop; ping cadence is the caller's job (20 s).
pub struct PresenceSocket {
    pub tx: mpsc::Sender<PresenceMsg>,
    pub rx: mpsc::Receiver<PresenceMsg>,
    /// Resolves when the socket dies.
    pub closed: tokio::sync::oneshot::Receiver<()>,
}

pub async fn presence_connect(api: &ApiClient) -> Result<PresenceSocket> {
    let ws = connect(api, "/v1/presence/ws").await?;
    let (mut sink, mut stream) = ws.split();
    let (out_tx, mut out_rx) = mpsc::channel::<PresenceMsg>(32);
    let (in_tx, in_rx) = mpsc::channel::<PresenceMsg>(32);
    let (closed_tx, closed_rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                m = out_rx.recv() => match m {
                    Some(m) => {
                        let txt = serde_json::to_string(&m).expect("serialize presence");
                        if sink.send(Message::Text(txt.into())).await.is_err() { break; }
                    }
                    None => break,
                },
                m = stream.next() => match m {
                    Some(Ok(Message::Text(t))) => {
                        if let Ok(m) = serde_json::from_str::<PresenceMsg>(&t) {
                            if in_tx.send(m).await.is_err() { break; }
                        }
                    }
                    Some(Ok(Message::Ping(_))) | Some(Ok(Message::Pong(_))) => {}
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                    _ => {}
                },
            }
        }
        let _ = closed_tx.send(());
    });
    Ok(PresenceSocket { tx: out_tx, rx: in_rx, closed: closed_rx })
}

/// Pairing mailbox: binary CBOR `PairMsg` frames relayed to the other role.
pub struct PairingSocket {
    pub tx: mpsc::Sender<PairMsg>,
    pub rx: mpsc::Receiver<PairMsg>,
}

pub async fn pairing_connect(api: &ApiClient, session_id: &str, role: &str) -> Result<PairingSocket> {
    let ws = connect(api, &format!("/v1/pair/{session_id}/ws?role={role}")).await?;
    let (mut sink, mut stream) = ws.split();
    let (out_tx, mut out_rx) = mpsc::channel::<PairMsg>(16);
    let (in_tx, in_rx) = mpsc::channel::<PairMsg>(16);
    tokio::spawn(async move {
        loop {
            tokio::select! {
                m = out_rx.recv() => match m {
                    Some(m) => {
                        if sink.send(Message::Binary(m.encode().into())).await.is_err() { break; }
                    }
                    None => {
                        let _ = sink.send(Message::Close(None)).await;
                        break;
                    }
                },
                m = stream.next() => match m {
                    Some(Ok(Message::Binary(b))) => {
                        if let Ok(m) = PairMsg::decode(&b) {
                            if in_tx.send(m).await.is_err() { break; }
                        }
                    }
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                    _ => {}
                },
            }
        }
    });
    Ok(PairingSocket { tx: out_tx, rx: in_rx })
}

/// Decode helpers shared by host/client drivers.
pub fn decode_grant(b64: &str) -> Result<stream_crypto::token::RelayGrant> {
    use base64::Engine;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(b64.trim())
        .map_err(|e| SvcError::Decode(e.to_string()))?;
    stream_crypto::token::RelayGrant::decode(&bytes).map_err(|e| SvcError::Decode(e.to_string()))
}
pub fn decode_cert_pin(b64: &str) -> Result<Vec<u8>> {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.decode(b64.trim()).map_err(|e| SvcError::Decode(e.to_string()))
}
