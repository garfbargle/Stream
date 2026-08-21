//! Control-plane integration tests: registration, single-use pairing codes,
//! enrollment (the phone-issued flow), the pairing mailbox (with a real PAKE
//! transaction through it), presence, and signaling authorization.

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
    let state =
        stream_api::state::AppState::new(dir, identity, "https://install.test".into(), "127.0.0.1:4443".into(), "stream-relay".into(), None).unwrap();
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

    async fn delete(&self, id: &Identity, path: &str) -> u16 {
        self.http.delete(format!("{}{path}", self.base)).header("authorization", auth(id)).send().await.unwrap().status().as_u16()
    }

    /// Like `ws`, but surfaces the rejection instead of panicking on it.
    async fn try_ws(&self, id: &Identity, path: &str) -> Result<(), String> {
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        let mut req = self.ws_url(path).into_client_request().unwrap();
        req.headers_mut().insert("authorization", auth(id).parse().unwrap());
        tokio_tungstenite::connect_async(req).await.map(|_| ()).map_err(|e| e.to_string())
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


// ------------------------------------------------------------------ enrollment

/// Drive the PAKE transaction over an already-claimed mailbox, whichever flow
/// opened it. Returns `(what the client learned, what the host learned)`.
async fn run_pake(
    s: &Server,
    host_id: &Identity,
    client_id: &Identity,
    session_id: &str,
    code: &str,
) -> (stream_crypto::pake::PeerIdentity, stream_crypto::pake::PeerIdentity) {
    use futures::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let mut host_ws = s.ws(host_id, &format!("/v1/pair/{session_id}/ws?role=host")).await;
    let mut client_ws = s.ws(client_id, &format!("/v1/pair/{session_id}/ws?role=client")).await;
    let sid = SessionId::from_hex(session_id).unwrap();
    let (mut cm, first) = ClientPairing::start(client_id.clone(), "Fold", "android", code, sid.0);
    let mut hm = HostPairing::new(host_id.clone(), "Studio", "linux", code, sid.0, false);
    client_ws.send(Message::Binary(first.encode().into())).await.unwrap();

    let (mut by_client, mut by_host) = (None, None);
    for _ in 0..8 {
        tokio::select! {
            m = host_ws.next() => {
                let Some(Ok(Message::Binary(b))) = m else { break };
                let (out, step) = hm.handle(PairMsg::decode(&b).unwrap()).unwrap();
                for msg in out { host_ws.send(Message::Binary(msg.encode().into())).await.unwrap(); }
                if let PairingStep::Finished(PairingOutcome::Paired(p)) = step {
                    by_host = Some(p);
                    host_ws.send(Message::Binary(PairMsg::Done.encode().into())).await.unwrap();
                }
            }
            m = client_ws.next() => {
                let Some(Ok(Message::Binary(b))) = m else { break };
                let (out, step) = cm.handle(PairMsg::decode(&b).unwrap()).unwrap();
                for msg in out { client_ws.send(Message::Binary(msg.encode().into())).await.unwrap(); }
                if let PairingStep::Finished(PairingOutcome::Paired(p)) = step {
                    by_client = Some(p);
                    client_ws.send(Message::Binary(PairMsg::Done.encode().into())).await.unwrap();
                    break;
                }
            }
            _ = tokio::time::sleep(Duration::from_secs(3)) => break,
        }
    }
    tokio::time::sleep(Duration::from_millis(150)).await;
    (by_client.expect("client paired"), by_host.expect("host paired"))
}

#[tokio::test]
async fn enrollment_pairs_the_host_that_runs_the_install_command() {
    let s = start().await;
    let client_id = Identity::generate();
    s.register(&client_id, "Fold", "client").await;

    // The phone opens an enrollment and is handed a command to run elsewhere.
    let (status, enroll) = s.post(&client_id, "/v1/enroll/start", serde_json::json!({})).await;
    assert_eq!(status, 200);
    let code = enroll["code"].as_str().unwrap().to_string();
    let enroll_id = enroll["enroll_id"].as_str().unwrap().to_string();
    let command = enroll["install"]["unix"].as_str().unwrap();
    assert!(command.contains(&code), "the command must carry the code: {command}");
    assert!(command.starts_with("curl -fsSL https://install.test/i"), "unexpected command: {command}");
    assert!(enroll["install"]["windows"].is_null(), "no Windows host backend exists to install");
    assert!(enroll["expires_in_secs"].as_u64().unwrap() >= 600, "an install needs a wide window");

    // Nobody has run it yet.
    let (status, st) = s.get(&client_id, &format!("/v1/enroll/{enroll_id}")).await;
    assert_eq!(status, 200);
    assert_eq!(st["state"], "waiting");

    // The installer registers the host and claims the code.
    let host_id = Identity::generate();
    s.register(&host_id, "Studio", "host").await;
    let (status, claim) = s.post(&host_id, "/v1/enroll/claim", serde_json::json!({"code": code})).await;
    assert_eq!(status, 200);
    assert_eq!(claim["client"]["name"], "Fold", "the host learns which phone enrolled it");
    let session_id = claim["session_id"].as_str().unwrap().to_string();
    assert_eq!(session_id, enroll_id, "the enrollment is the mailbox");

    // Single use, even for a host that registered legitimately.
    let impostor = Identity::generate();
    s.register(&impostor, "Impostor", "host").await;
    let (status, _) = s.post(&impostor, "/v1/enroll/claim", serde_json::json!({"code": code})).await;
    assert_eq!(status, 404, "an enrollment code is spent by the first host to use it");

    // The phone's waiting screen now names the machine.
    let (status, st) = s.get(&client_id, &format!("/v1/enroll/{enroll_id}")).await;
    assert_eq!(status, 200);
    assert_eq!(st["state"], "claimed");
    assert_eq!(st["host"]["name"], "Studio");
    assert_eq!(st["session_id"], session_id);

    // Same mailbox, same transaction as the six-digit flow.
    let (by_client, by_host) = run_pake(&s, &host_id, &client_id, &session_id, &code).await;
    assert_eq!(by_client.public, host_id.public());
    assert_eq!(by_host.public, client_id.public());

    // And the pairing is recorded, so the computer appears on the phone.
    let (status, computers) = s.get(&client_id, "/v1/computers").await;
    assert_eq!(status, 200);
    let list = computers["computers"].as_array().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["name"], "Studio");
}

#[tokio::test]
async fn enrollment_status_long_poll_wakes_on_the_claim() {
    let s = start().await;
    let client_id = Identity::generate();
    let host_id = Identity::generate();
    s.register(&client_id, "Fold", "client").await;
    s.register(&host_id, "Studio", "host").await;
    let (_, enroll) = s.post(&client_id, "/v1/enroll/start", serde_json::json!({})).await;
    let code = enroll["code"].as_str().unwrap().to_string();
    let enroll_id = enroll["enroll_id"].as_str().unwrap().to_string();

    // Wait with a window far longer than the claim will take: the response has
    // to come from the claim waking the poll, not from the deadline.
    let waiter = {
        let base = s.base.clone();
        let id = client_id.clone();
        let path = format!("/v1/enroll/{enroll_id}?wait=30");
        tokio::spawn(async move {
            let http = reqwest::Client::new();
            let began = std::time::Instant::now();
            let r = http.get(format!("{base}{path}")).header("authorization", auth(&id)).send().await.unwrap();
            (began.elapsed(), r.json::<serde_json::Value>().await.unwrap())
        })
    };
    tokio::time::sleep(Duration::from_millis(200)).await;
    let (status, _) = s.post(&host_id, "/v1/enroll/claim", serde_json::json!({"code": code})).await;
    assert_eq!(status, 200);

    let (elapsed, body) = waiter.await.unwrap();
    assert_eq!(body["state"], "claimed");
    assert!(elapsed < Duration::from_secs(5), "the poll should wake on the claim, not the deadline (took {elapsed:?})");
}

#[tokio::test]
async fn an_enrollment_belongs_to_the_client_that_opened_it() {
    let s = start().await;
    let mine = Identity::generate();
    let nosy = Identity::generate();
    s.register(&mine, "Fold", "client").await;
    s.register(&nosy, "Nosy", "client").await;
    let (_, enroll) = s.post(&mine, "/v1/enroll/start", serde_json::json!({})).await;
    let enroll_id = enroll["enroll_id"].as_str().unwrap().to_string();
    let code = enroll["code"].as_str().unwrap().to_string();

    // Another client cannot watch, cancel, or claim someone else's enrollment.
    let (status, _) = s.get(&nosy, &format!("/v1/enroll/{enroll_id}")).await;
    assert_eq!(status, 404);
    let (status, _) = s.post(&nosy, "/v1/pair/claim", serde_json::json!({"code": code})).await;
    assert_eq!(status, 400, "an enrollment code is not six digits");

    // A client may not claim an enrollment code even through the right route.
    let (status, _) = s.post(&nosy, "/v1/enroll/claim", serde_json::json!({"code": code})).await;
    assert_eq!(status, 403, "only hosts claim enrollments");

    // And the rightful owner is unaffected.
    let (status, st) = s.get(&mine, &format!("/v1/enroll/{enroll_id}")).await;
    assert_eq!(status, 200);
    assert_eq!(st["state"], "waiting");
}

#[tokio::test]
async fn only_the_enrolled_host_can_attach_to_the_mailbox() {
    let s = start().await;
    let client_id = Identity::generate();
    let host_id = Identity::generate();
    let outsider = Identity::generate();
    s.register(&client_id, "Fold", "client").await;
    s.register(&host_id, "Studio", "host").await;
    s.register(&outsider, "Elsewhere", "host").await;
    let (_, enroll) = s.post(&client_id, "/v1/enroll/start", serde_json::json!({})).await;
    let enroll_id = enroll["enroll_id"].as_str().unwrap().to_string();
    let code = enroll["code"].as_str().unwrap().to_string();

    // Before any claim the host slot is empty, so it authorizes nobody.
    assert!(
        s.try_ws(&outsider, &format!("/v1/pair/{enroll_id}/ws?role=host")).await.is_err(),
        "an unclaimed enrollment must not accept a host"
    );

    s.post(&host_id, "/v1/enroll/claim", serde_json::json!({"code": code})).await;

    // After the claim, only the claiming host fills that role.
    assert!(
        s.try_ws(&outsider, &format!("/v1/pair/{enroll_id}/ws?role=host")).await.is_err(),
        "a host that did not claim must not take the claimant's place"
    );
    assert!(s.try_ws(&host_id, &format!("/v1/pair/{enroll_id}/ws?role=host")).await.is_ok());
}

#[tokio::test]
async fn a_new_enrollment_voids_the_command_still_on_screen() {
    let s = start().await;
    let client_id = Identity::generate();
    let host_id = Identity::generate();
    s.register(&client_id, "Fold", "client").await;
    s.register(&host_id, "Studio", "host").await;

    let (_, first) = s.post(&client_id, "/v1/enroll/start", serde_json::json!({})).await;
    let (_, second) = s.post(&client_id, "/v1/enroll/start", serde_json::json!({})).await;
    let old = first["code"].as_str().unwrap().to_string();
    let new = second["code"].as_str().unwrap().to_string();
    assert_ne!(old, new);

    let (status, _) = s.post(&host_id, "/v1/enroll/claim", serde_json::json!({"code": old})).await;
    assert_eq!(status, 404, "the superseded command must stop working");
    let (status, _) = s.post(&host_id, "/v1/enroll/claim", serde_json::json!({"code": new})).await;
    assert_eq!(status, 200);
}

#[tokio::test]
async fn cancelling_an_enrollment_stops_the_command_working() {
    let s = start().await;
    let client_id = Identity::generate();
    let host_id = Identity::generate();
    s.register(&client_id, "Fold", "client").await;
    s.register(&host_id, "Studio", "host").await;
    let (_, enroll) = s.post(&client_id, "/v1/enroll/start", serde_json::json!({})).await;
    let enroll_id = enroll["enroll_id"].as_str().unwrap().to_string();
    let code = enroll["code"].as_str().unwrap().to_string();

    assert_eq!(s.delete(&client_id, &format!("/v1/enroll/{enroll_id}")).await, 204);
    let (status, _) = s.post(&host_id, "/v1/enroll/claim", serde_json::json!({"code": code})).await;
    assert_eq!(status, 404);
    let (status, st) = s.get(&client_id, &format!("/v1/enroll/{enroll_id}")).await;
    assert_eq!(status, 200);
    assert_eq!(st["state"], "expired");
}

#[tokio::test]
async fn the_mailbox_holds_frames_sent_before_the_peer_attaches() {
    // The enrollment flow attaches in the opposite order to the six-digit one.
    // With a host code the host is already waiting when the client claims; an
    // enrolling client learns of the claim by *polling* and can open its
    // socket and send PakeA while the host is still opening its own. A mailbox
    // that only forwards to whoever happens to be listening loses that frame,
    // and both sides then wait for each other until the pairing expires.
    use futures::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let s = start().await;
    let client_id = Identity::generate();
    let host_id = Identity::generate();
    s.register(&client_id, "Fold", "client").await;
    s.register(&host_id, "Studio", "host").await;

    let (_, enroll) = s.post(&client_id, "/v1/enroll/start", serde_json::json!({})).await;
    let enroll_id = enroll["enroll_id"].as_str().unwrap().to_string();
    let code = enroll["code"].as_str().unwrap().to_string();
    s.post(&host_id, "/v1/enroll/claim", serde_json::json!({"code": code})).await;

    // Client first, and it speaks immediately — before the host has attached.
    let mut client_ws = s.ws(&client_id, &format!("/v1/pair/{enroll_id}/ws?role=client")).await;
    let sid = SessionId::from_hex(&enroll_id).unwrap();
    let (_cm, first) = ClientPairing::start(client_id.clone(), "Fold", "android", &code, sid.0);
    let sent = first.encode();
    client_ws.send(Message::Binary(sent.clone().into())).await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;

    // The host attaches afterwards and must still receive it.
    let mut host_ws = s.ws(&host_id, &format!("/v1/pair/{enroll_id}/ws?role=host")).await;
    let received = tokio::time::timeout(Duration::from_secs(3), host_ws.next())
        .await
        .expect("the frame sent before attaching must still be delivered")
        .expect("socket open")
        .expect("no error");
    let Message::Binary(bytes) = received else { panic!("expected a binary frame") };
    assert_eq!(bytes.as_ref(), sent.as_slice(), "delivered verbatim, not re-encoded");

    // And the transaction carries on normally from there.
    let mut hm = HostPairing::new(host_id.clone(), "Studio", "linux", &code, sid.0, false);
    let (out, _) = hm.handle(PairMsg::decode(&bytes).unwrap()).unwrap();
    for m in out {
        host_ws.send(Message::Binary(m.encode().into())).await.unwrap();
    }
    let back = tokio::time::timeout(Duration::from_secs(3), client_ws.next()).await.unwrap().unwrap().unwrap();
    let Message::Binary(b) = back else { panic!("expected a binary frame") };
    assert!(matches!(PairMsg::decode(&b).unwrap(), PairMsg::PakeB(_)), "the client should get the host's PAKE reply");
}
