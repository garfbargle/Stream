//! Control-plane integration tests: registration, single-use pairing codes,
//! the pairing mailbox (with a real PAKE transaction through it), presence,
//! and signaling authorization.

use std::sync::Arc;
use std::time::Duration;
use stream_crypto::token::DeviceAuth;
use stream_crypto::Identity;
use stream_pairing::{ClientPairing, HostPairing, PairMsg, PairingOutcome, PairingStep};
use stream_protocol::SessionId;

struct Server {
    base: String,
    http: reqwest::Client,
}

async fn start() -> Server {
    let dir = std::env::temp_dir().join(format!("stream-api-test-{}", rand::random::<u64>()));
    let identity = Identity::generate();
    let state = stream_api::state::AppState::new(dir, identity, "127.0.0.1:4443".into(), "stream-relay".into(), None).unwrap();
    let app = stream_api::router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app.into_make_service_with_connect_info::<std::net::SocketAddr>()).await.unwrap();
    });
    Server { base: format!("http://{addr}"), http: reqwest::Client::new() }
}

fn auth(id: &Identity) -> String {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    format!("Device {}", DeviceAuth::create(id, now).to_header())
}

impl Server {
    async fn post(&self, id: &Identity, path: &str, body: serde_json::Value) -> (u16, serde_json::Value) {
        let r = self
            .http
            .post(format!("{}{path}", self.base))
            .header("authorization", auth(id))
            .json(&body)
            .send()
            .await
            .unwrap();
        let status = r.status().as_u16();
        (status, r.json().await.unwrap_or(serde_json::Value::Null))
    }

    async fn post_raw_auth(&self, header: &str, path: &str, body: serde_json::Value) -> u16 {
        self.http
            .post(format!("{}{path}", self.base))
            .header("authorization", header)
            .json(&body)
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
    }

    async fn get(&self, id: &Identity, path: &str) -> (u16, serde_json::Value) {
        let r = self.http.get(format!("{}{path}", self.base)).header("authorization", auth(id)).send().await.unwrap();
        let status = r.status().as_u16();
        (status, r.json().await.unwrap_or(serde_json::Value::Null))
    }

    async fn register(&self, id: &Identity, name: &str, kind: &str) {
        let (s, _) = self
            .post(id, "/v1/devices/register", serde_json::json!({"name": name, "platform": "test", "kind": kind, "version": "0.1.0"}))
            .await;
        assert_eq!(s, 200);
    }

    fn ws_url(&self, path: &str) -> String {
        format!("{}{path}", self.base.replacen("http", "ws", 1))
    }

    async fn ws(&self, id: &Identity, path: &str) -> tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>> {
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        let mut req = self.ws_url(path).into_client_request().unwrap();
        req.headers_mut().insert("authorization", auth(id).parse().unwrap());
        tokio_tungstenite::connect_async(req).await.unwrap().0
    }
}

#[tokio::test]
async fn rejects_unauthenticated_and_replayed_requests() {
    let s = start().await;
    let id = Identity::generate();
    let body = serde_json::json!({"name": "x", "platform": "test", "kind": "client", "version": "0"});

    assert_eq!(s.post_raw_auth("garbage", "/v1/devices/register", body.clone()).await, 401);

    // A valid token works once, then its nonce is burned.
    let header = auth(&id);
    assert_eq!(s.post_raw_auth(&header, "/v1/devices/register", body.clone()).await, 200);
    assert_eq!(s.post_raw_auth(&header, "/v1/devices/register", body).await, 401, "replayed nonce must be refused");
}

#[tokio::test]
async fn pairing_code_is_single_use_and_records_the_pairing() {
    let s = start().await;
    let host_id = Identity::generate();
    let client_id = Identity::generate();
    s.register(&host_id, "Studio", "host").await;
    s.register(&client_id, "Fold", "client").await;

    let (status, start_reply) = s.post(&host_id, "/v1/pair/start", serde_json::json!({})).await;
    assert_eq!(status, 200);
    let code = start_reply["code"].as_str().unwrap().to_string();
    let session_id = start_reply["session_id"].as_str().unwrap().to_string();
    assert_eq!(code.len(), 6);

    let (status, claim) = s.post(&client_id, "/v1/pair/claim", serde_json::json!({"code": code})).await;
    assert_eq!(status, 200);
    assert_eq!(claim["host"]["name"], "Studio");
    assert_eq!(claim["session_id"], session_id);

    // Single use: a second claim of the same code fails.
    let other = Identity::generate();
    s.register(&other, "Other", "client").await;
    let (status, _) = s.post(&other, "/v1/pair/claim", serde_json::json!({"code": code})).await;
    assert_eq!(status, 404);

    // Run the real PAKE transaction through the mailbox.
    let mut host_ws = s.ws(&host_id, &format!("/v1/pair/{session_id}/ws?role=host")).await;
    let mut client_ws = s.ws(&client_id, &format!("/v1/pair/{session_id}/ws?role=client")).await;
    let sid = SessionId::from_hex(&session_id).unwrap();

    let (mut cm, first) = ClientPairing::start(client_id.clone(), "Fold", "android", &code, sid.0);
    let mut hm = HostPairing::new(host_id.clone(), "Studio", "macos", &code, sid.0, false);

    use futures::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let mut paired_client = None;
    let mut paired_host = None;
    client_ws.send(Message::Binary(first.encode().into())).await.unwrap();

    for _ in 0..8 {
        tokio::select! {
            m = host_ws.next() => {
                let Some(Ok(Message::Binary(b))) = m else { break };
                let (out, step) = hm.handle(PairMsg::decode(&b).unwrap()).unwrap();
                for msg in out {
                    host_ws.send(Message::Binary(msg.encode().into())).await.unwrap();
                }
                if let PairingStep::Finished(PairingOutcome::Paired(p)) = step {
                    paired_host = Some(p);
                    host_ws.send(Message::Binary(PairMsg::Done.encode().into())).await.unwrap();
                }
            }
            m = client_ws.next() => {
                let Some(Ok(Message::Binary(b))) = m else { break };
                let (out, step) = cm.handle(PairMsg::decode(&b).unwrap()).unwrap();
                for msg in out {
                    client_ws.send(Message::Binary(msg.encode().into())).await.unwrap();
                }
                if let PairingStep::Finished(PairingOutcome::Paired(p)) = step {
                    paired_client = Some(p);
                    client_ws.send(Message::Binary(PairMsg::Done.encode().into())).await.unwrap();
                    break;
                }
            }
            _ = tokio::time::sleep(Duration::from_secs(3)) => break,
        }
    }
    assert_eq!(paired_host.expect("host paired").public, client_id.public());
    assert_eq!(paired_client.expect("client paired").public, host_id.public());

    // The service recorded the pairing, so the host shows up in the list.
    tokio::time::sleep(Duration::from_millis(150)).await;
    let (status, computers) = s.get(&client_id, "/v1/computers").await;
    assert_eq!(status, 200);
    let list = computers["computers"].as_array().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["name"], "Studio");
    assert_eq!(list[0]["online"], false);
}

#[tokio::test]
async fn signaling_requires_pairing_and_an_online_host() {
    let s = start().await;
    let host_id = Identity::generate();
    let client_id = Identity::generate();
    s.register(&host_id, "Studio", "host").await;
    s.register(&client_id, "Fold", "client").await;

    // Not paired yet → forbidden.
    let (status, _) = s
        .post(&client_id, "/v1/sessions", serde_json::json!({"host": host_id.device_id().to_hex(), "candidates": {"addrs": []}}))
        .await;
    assert_eq!(status, 403);

    pair(&s, &host_id, &client_id).await;

    // Paired but offline → conflict.
    let (status, _) = s
        .post(&client_id, "/v1/sessions", serde_json::json!({"host": host_id.device_id().to_hex(), "candidates": {"addrs": []}}))
        .await;
    assert_eq!(status, 409);

    // Host comes online.
    use futures::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;
    let mut presence = s.ws(&host_id, "/v1/presence/ws").await;
    presence
        .send(Message::Text(
            serde_json::json!({"t":"hello","name":"Studio","platform":"macos","caps":{},"candidates":{"addrs":[]}}).to_string().into(),
        ))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;

    let (status, computers) = s.get(&client_id, "/v1/computers").await;
    assert_eq!(status, 200);
    assert_eq!(computers["computers"][0]["online"], true);

    // Session creation now succeeds and delivers an offer to the host.
    let (status, session) = s
        .post(
            &client_id,
            "/v1/sessions",
            serde_json::json!({"host": host_id.device_id().to_hex(), "candidates": {"addrs": ["192.168.1.5:41000"]}}),
        )
        .await;
    assert_eq!(status, 200);
    let session_id = session["session_id"].as_str().unwrap().to_string();
    assert!(!session["grant"].as_str().unwrap().is_empty());
    assert_eq!(session["relay"]["server_name"], "stream-relay");

    let offer = tokio::time::timeout(Duration::from_secs(3), presence.next()).await.unwrap().unwrap().unwrap();
    let offer: serde_json::Value = match offer {
        Message::Text(t) => serde_json::from_str(&t).unwrap(),
        other => panic!("expected text offer, got {other:?}"),
    };
    assert_eq!(offer["t"], "offer");
    assert_eq!(offer["session_id"], session_id);
    assert_eq!(offer["client"]["name"], "Fold");
    assert_eq!(offer["candidates"]["addrs"][0], "192.168.1.5:41000");
    assert!(!offer["grant"].as_str().unwrap().is_empty());

    // The host answers; the client sees it via long-poll.
    presence
        .send(Message::Text(
            serde_json::json!({"t":"answer","session_id":session_id,"accept":true,"candidates":{"addrs":["10.0.0.9:5000"]}})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;
    let (status, answer) = s.get(&client_id, &format!("/v1/sessions/{session_id}?wait=5")).await;
    assert_eq!(status, 200);
    assert_eq!(answer["state"], "answered");
    assert_eq!(answer["host_candidates"]["addrs"][0], "10.0.0.9:5000");

    // A third party may not read the session.
    let stranger = Identity::generate();
    s.register(&stranger, "Nosy", "client").await;
    let (status, _) = s.get(&stranger, &format!("/v1/sessions/{session_id}")).await;
    assert_eq!(status, 403);
}

#[tokio::test]
async fn presence_drops_when_the_socket_closes() {
    let s = start().await;
    let host_id = Identity::generate();
    let client_id = Identity::generate();
    s.register(&host_id, "Studio", "host").await;
    s.register(&client_id, "Fold", "client").await;
    pair(&s, &host_id, &client_id).await;

    use futures::SinkExt;
    use tokio_tungstenite::tungstenite::Message;
    let mut presence = s.ws(&host_id, "/v1/presence/ws").await;
    presence
        .send(Message::Text(
            serde_json::json!({"t":"hello","name":"Studio","platform":"macos","caps":{},"candidates":{"addrs":[]}}).to_string().into(),
        ))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;
    let (_, computers) = s.get(&client_id, "/v1/computers").await;
    assert_eq!(computers["computers"][0]["online"], true);

    presence.close(None).await.unwrap();
    drop(presence);
    tokio::time::sleep(Duration::from_millis(250)).await;
    let (_, computers) = s.get(&client_id, "/v1/computers").await;
    assert_eq!(computers["computers"][0]["online"], false);
}

/// Drive a full pairing so later assertions have a paired `(client, host)`.
async fn pair(s: &Server, host_id: &Identity, client_id: &Identity) {
    use futures::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let (_, start_reply) = s.post(host_id, "/v1/pair/start", serde_json::json!({})).await;
    let code = start_reply["code"].as_str().unwrap().to_string();
    let session_id = start_reply["session_id"].as_str().unwrap().to_string();
    let (_, _claim) = s.post(client_id, "/v1/pair/claim", serde_json::json!({"code": code})).await;

    let mut host_ws = s.ws(host_id, &format!("/v1/pair/{session_id}/ws?role=host")).await;
    let mut client_ws = s.ws(client_id, &format!("/v1/pair/{session_id}/ws?role=client")).await;
    let sid = SessionId::from_hex(&session_id).unwrap();
    let (mut cm, first) = ClientPairing::start(client_id.clone(), "Fold", "android", &code, sid.0);
    let mut hm = HostPairing::new(host_id.clone(), "Studio", "macos", &code, sid.0, false);
    client_ws.send(Message::Binary(first.encode().into())).await.unwrap();

    for _ in 0..8 {
        tokio::select! {
            m = host_ws.next() => {
                let Some(Ok(Message::Binary(b))) = m else { break };
                let (out, step) = hm.handle(PairMsg::decode(&b).unwrap()).unwrap();
                for msg in out { host_ws.send(Message::Binary(msg.encode().into())).await.unwrap(); }
                if matches!(step, PairingStep::Finished(PairingOutcome::Paired(_))) {
                    host_ws.send(Message::Binary(PairMsg::Done.encode().into())).await.unwrap();
                }
            }
            m = client_ws.next() => {
                let Some(Ok(Message::Binary(b))) = m else { break };
                let (out, step) = cm.handle(PairMsg::decode(&b).unwrap()).unwrap();
                for msg in out { client_ws.send(Message::Binary(msg.encode().into())).await.unwrap(); }
                if matches!(step, PairingStep::Finished(PairingOutcome::Paired(_))) {
                    client_ws.send(Message::Binary(PairMsg::Done.encode().into())).await.unwrap();
                    break;
                }
            }
            _ = tokio::time::sleep(Duration::from_secs(3)) => break,
        }
    }
    tokio::time::sleep(Duration::from_millis(150)).await;
}
