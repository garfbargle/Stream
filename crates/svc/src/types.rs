//! JSON wire types for the control plane. Mirrors docs/service-api.md; the
//! service (`services/api`) uses these same shapes. Unknown fields ignored.

use serde::{Deserialize, Serialize};
use stream_protocol::DeviceId;
use stream_transport::Candidates;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegisterRequest {
    pub name: String,
    pub platform: String,
    pub kind: DeviceKind,
    pub version: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DeviceKind {
    Host,
    Client,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegisterReply {
    pub device_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PairStartReply {
    pub session_id: String,
    pub code: String,
    pub expires_in_secs: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PairClaimRequest {
    pub code: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PairClaimReply {
    pub session_id: String,
    pub host: PeerSummary,
}

/// Reply to `POST /v1/enroll/start`: the enrollment the client just opened.
///
/// The client shows `install.unix` verbatim. The service composes the command
/// rather than the app, because the app ships through a store and cannot be
/// re-released to follow a change of installer host — the command's shape and
/// domain stay a server-side decision.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnrollStartReply {
    pub enroll_id: String,
    /// The enrollment secret. Also embedded in every `install` command.
    pub code: String,
    pub expires_in_secs: u64,
    pub install: InstallCommands,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstallCommands {
    /// One-line shell command for macOS and Linux hosts.
    pub unix: String,
    /// PowerShell one-liner for Windows hosts. `None` until Windows hosts
    /// exist — the app hides the platform rather than offering a command that
    /// installs something that cannot capture a screen.
    #[serde(default)]
    pub windows: Option<String>,
}

/// Reply to `GET /v1/enroll/{id}` — the client long-polls this while the user
/// runs the install command on the other machine.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnrollStatusReply {
    pub state: EnrollState,
    /// Set once a host has claimed the code: the mailbox to run the PAKE over.
    #[serde(default)]
    pub session_id: Option<String>,
    /// The claiming host, as it registered itself. Unverified until the PAKE
    /// completes — it is a label for the waiting UI, not an authorization.
    #[serde(default)]
    pub host: Option<PeerSummary>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EnrollState {
    /// Nobody has run the command yet.
    Waiting,
    /// A host claimed the code; the identity exchange can start.
    Claimed,
    /// The window closed, or the enrollment was cancelled or superseded.
    Expired,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnrollClaimRequest {
    pub code: String,
}

/// Reply to `POST /v1/enroll/claim`: what the host learns by claiming.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnrollClaimReply {
    pub session_id: String,
    pub client: PeerSummary,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerSummary {
    pub device_id: String,
    pub name: String,
    pub platform: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Computer {
    pub device_id: String,
    pub name: String,
    pub platform: String,
    pub online: bool,
    pub last_seen: u64,
    #[serde(default)]
    pub caps: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ComputersReply {
    pub computers: Vec<Computer>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RelayInfo {
    pub addr: String,
    pub server_name: String,
    /// base64 DER of a pinned relay cert (dev); absent in production.
    #[serde(default)]
    pub cert_pin_der: Option<String>,
    /// base64url Ed25519 service public key (verifies RelayGrants).
    pub service_public: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionCreateRequest {
    pub host: String,
    pub candidates: Candidates,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionCreateReply {
    pub session_id: String,
    /// The relay to fall back to, or `None` where the deployment has no relay
    /// and sessions are direct-only. Absent rather than a placeholder address:
    /// peers must be able to tell "no relay" from "a relay that is down".
    #[serde(default)]
    pub relay: Option<RelayInfo>,
    /// base64 CBOR RelayGrant for *this* device. Present iff `relay` is.
    #[serde(default)]
    pub grant: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionGetReply {
    pub state: SessionAnswerState,
    #[serde(default)]
    pub host_candidates: Option<Candidates>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionAnswerState {
    Pending,
    Answered,
    Rejected,
}

/// Presence socket messages (host ⇄ api). Tagged with `t`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum PresenceMsg {
    Hello { name: String, platform: String, caps: serde_json::Value, candidates: Candidates },
    Ping,
    Pong {
        #[serde(default)]
        reflexive: Option<String>,
    },
    Offer {
        session_id: String,
        client: PeerSummary,
        candidates: Candidates,
        /// Absent where the deployment has no relay; see `SessionCreateReply`.
        #[serde(default)]
        relay: Option<RelayInfo>,
        /// base64 CBOR RelayGrant for the host role. Present iff `relay` is.
        #[serde(default)]
        grant: Option<String>,
    },
    Answer {
        session_id: String,
        accept: bool,
        #[serde(default)]
        candidates: Option<Candidates>,
    },
    /// Host → api: a client device's pairing has been revoked; api deletes the pairing row.
    Revoke { device_id: String },
}

#[derive(Debug, Clone, Deserialize)]
pub struct ApiErrorBody {
    pub error: String,
    #[serde(default)]
    pub message: String,
}

pub fn device_id_hex(id: &DeviceId) -> String {
    id.to_hex()
}
