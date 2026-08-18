//! Typed REST client with DeviceAuth.

use crate::types::*;
use crate::{Result, SvcError};
use stream_crypto::token::DeviceAuth;
use stream_crypto::Identity;

#[derive(Clone)]
pub struct ApiClient {
    pub base: String,
    http: reqwest::Client,
    identity: Identity,
}

impl ApiClient {
    pub fn new(base: impl Into<String>, identity: Identity) -> Self {
        let base = base.into().trim_end_matches('/').to_string();
        Self {
            base,
            http: reqwest::Client::builder().timeout(std::time::Duration::from_secs(30)).build().expect("reqwest"),
            identity,
        }
    }

    fn auth_header(&self) -> String {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs();
        format!("Device {}", DeviceAuth::create(&self.identity, now).to_header())
    }

    /// Same header for WebSocket upgrade requests.
    pub fn ws_auth(&self) -> (String, String) {
        ("Authorization".into(), self.auth_header())
    }
    pub fn ws_url(&self, path: &str) -> String {
        let ws = self.base.replacen("http", "ws", 1);
        format!("{ws}{path}")
    }

    async fn handle<T: serde::de::DeserializeOwned>(r: reqwest::Response) -> Result<T> {
        let status = r.status().as_u16();
        if r.status().is_success() {
            Ok(r.json::<T>().await?)
        } else {
            let body: ApiErrorBody = r
                .json()
                .await
                .unwrap_or(ApiErrorBody { error: "unknown".into(), message: String::new() });
            Err(SvcError::Api { status, code: body.error, message: body.message })
        }
    }

    async fn post<B: serde::Serialize, T: serde::de::DeserializeOwned>(&self, path: &str, body: &B) -> Result<T> {
        let r = self.http.post(format!("{}{}", self.base, path)).header("authorization", self.auth_header()).json(body).send().await?;
        Self::handle(r).await
    }
    async fn get<T: serde::de::DeserializeOwned>(&self, path: &str) -> Result<T> {
        let r = self.http.get(format!("{}{}", self.base, path)).header("authorization", self.auth_header()).send().await?;
        Self::handle(r).await
    }

    pub async fn register(&self, req: &RegisterRequest) -> Result<RegisterReply> {
        self.post("/v1/devices/register", req).await
    }
    pub async fn pair_start(&self) -> Result<PairStartReply> {
        self.post("/v1/pair/start", &serde_json::json!({})).await
    }
    pub async fn pair_claim(&self, code: &str) -> Result<PairClaimReply> {
        self.post("/v1/pair/claim", &PairClaimRequest { code: code.into() }).await
    }
    pub async fn computers(&self, wait_secs: Option<u32>) -> Result<ComputersReply> {
        let q = wait_secs.map(|w| format!("?wait={w}")).unwrap_or_default();
        self.get(&format!("/v1/computers{q}")).await
    }
    pub async fn relay_info(&self) -> Result<RelayInfo> {
        self.get("/v1/relay/info").await
    }
    pub async fn session_create(&self, req: &SessionCreateRequest) -> Result<SessionCreateReply> {
        self.post("/v1/sessions", req).await
    }
    pub async fn session_get(&self, id: &str, wait_secs: u32) -> Result<SessionGetReply> {
        self.get(&format!("/v1/sessions/{id}?wait={wait_secs}")).await
    }
}
