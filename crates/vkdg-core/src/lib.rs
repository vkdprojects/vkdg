pub mod efficiency;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use uuid::Uuid;

// ── Newtypes ──────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RequestId(pub Uuid);

impl RequestId {
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl Default for RequestId {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ClientId(pub String);

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TenantId(pub String);

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SessionKey(pub String);

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ConnectionId(pub String);

// ── State machine ─────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AttemptState {
    Received,
    Authenticated,
    Admitted,
    AccountReserved,
    CredentialReady,
    Prepared,
    UpstreamOpen,
    Committed,
    Completed,
    Partial,
    Cancelled,
    Failed,
}

// ── API type ──────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ApiType {
    VkdgNative,
    AnthropicMessages,
    OpenAiChatCompletions,
    OpenAiResponses,
    OpenAiImages,
}

// ── Request envelope ──────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RequestEnvelope {
    pub request_id: RequestId,
    pub client_id: ClientId,
    pub tenant_id: TenantId,
    pub session_key: Option<SessionKey>,
    pub api_type: ApiType,
    pub model_requested: String,
    pub deadline: Option<DateTime<Utc>>,
    // Per-request overrides from X-VKDG-* headers
    pub mode_pack_override: Option<String>,   // X-VKDG-Mode
    pub compression_override: Option<String>, // X-VKDG-Compression: "none"|"caveman"|"rtk"|"stacked"
    pub cache_bypass: bool,                   // X-VKDG-Cache: none
    /// No-retention request (X-VKDG-No-Store: 1, or a `no_log` key): no component may
    /// keep, share or replay its content (response cache, dedup, prefix memo, summaries).
    /// Unlike `cache_bypass`, ordinary wire options never set this.
    #[serde(default)]
    pub content_storage_bypass: bool,
    pub include_think_tags: bool, // X-VKDG-Think-Tags: include
    /// Extracted client IP address (from X-Forwarded-For, X-Real-IP, or peer).
    /// None when the ingress layer cannot determine the IP (e.g. unit tests).
    #[serde(default)]
    pub client_ip: Option<std::net::IpAddr>,
}
// ── Decision record ───────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExcludedCandidate {
    pub connection_id: ConnectionId,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum AttemptResult {
    Completed,
    Partial,
    Cancelled,
    Failed {
        code: String,
        phase: String,
        retryable: bool,
        committed: bool,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DecisionRecord {
    pub request_id: RequestId,
    pub config_version: u64,
    pub client_id: ClientId,
    pub route_id: String,
    pub connection_chosen: Option<ConnectionId>,
    pub candidates_excluded: Vec<ExcludedCandidate>,
    pub attempt_count: u32,
    pub state_transitions: Vec<(AttemptState, DateTime<Utc>)>,
    pub result: AttemptResult,
}

// ── Error ─────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, thiserror::Error, Serialize, Deserialize)]
pub enum VkdgError {
    #[error("unauthenticated")]
    Unauthenticated,

    #[error("unauthorized")]
    Unauthorized,

    #[error("admission rejected: {reason}")]
    AdmissionRejected { reason: String },

    #[error("capability unsupported: {capability}")]
    CapabilityUnsupported { capability: String },

    #[error("budget exceeded: request estimated cost {estimated_usd} exceeds limit {limit_usd}")]
    BudgetExceeded { estimated_usd: f64, limit_usd: f64 },

    /// Every connection that could have served the request has reached one of its
    /// `spend_limits`. A limit is the operator's decision, so the gateway refuses
    /// instead of routing around it, and the answer does not change until old
    /// spend leaves the window of the limit (`resets_in_secs`), or for a `total`
    /// limit until the operator raises it, resets the counter or removes it.
    /// Mapped to 402, which clients do not retry, unlike 429 and 5xx.
    #[error("spend cap reached on connection {connection}: {detail}")]
    SpendCapReached {
        /// The capped connection that frees capacity first.
        connection: String,
        /// Which limit was reached, what was spent against it and when capacity
        /// returns, in words.
        detail: String,
        /// Seconds until that connection is under its limits again. `None` when it
        /// stays closed until the operator acts (a `total` limit).
        resets_in_secs: Option<u64>,
    },

    #[error("no eligible connection")]
    NoEligibleConnection,

    /// No route matched the requested model. Distinct from
    /// `NoEligibleConnection` (a route matched but none of its targets can
    /// serve): only this case may fall back to any connection serving the model.
    #[error("no route matches the requested model")]
    NoRouteMatched,

    #[error("upstream error {code}: {message}")]
    UpstreamError {
        code: u16,
        message: String,
        /// Value of `retry-after` from the upstream, in seconds. Present on
        /// 429/529; forwarded to the client so it knows when to retry.
        retry_after: Option<u32>,
    },

    #[error("plugin error ({plugin_id}): {message}")]
    PluginError { plugin_id: String, message: String },

    #[error("config invalid: {field}: {message}")]
    ConfigInvalid { field: String, message: String },

    /// The request body is larger than `limits.max_body_bytes`.
    #[error("request body exceeds {limit_bytes} bytes")]
    BodyTooLarge { limit_bytes: u64 },

    /// The request body carries a `Content-Encoding` the gateway does not decode:
    /// an unknown coding, or several stacked. `supported` lists the codings it does
    /// decode so a client can fix the request; the client's own value is never echoed.
    #[error("unsupported content-encoding; supported: {supported}")]
    UnsupportedContentEncoding { supported: String },

    /// The upstream rejected the stored refresh token outright (revoked, rotated
    /// by another client, or expired). Retrying cannot help; the account needs a
    /// fresh login. Carries the upstream status and message so logs say why.
    #[error("credential revoked ({status}): {message}")]
    CredentialRevoked { status: u16, message: String },

    #[error("internal: {0}")]
    Internal(String),
}

impl VkdgError {
    /// Canonical HTTP status code for this error.
    /// Ingress crates use this for their wire-format response.
    pub fn http_status(&self) -> u16 {
        match self {
            VkdgError::Unauthenticated => 401,
            VkdgError::Unauthorized => 403,
            // 429 Too Many Requests: capacity rejection, not server error
            VkdgError::AdmissionRejected { .. } => 429,
            VkdgError::CapabilityUnsupported { .. } => 400,
            VkdgError::BudgetExceeded { .. } => 402,
            // 402: clients do not retry it, unlike 429 and 5xx.
            VkdgError::SpendCapReached { .. } => 402,
            VkdgError::NoEligibleConnection | VkdgError::NoRouteMatched => 502,
            VkdgError::UpstreamError { code, .. } => *code,
            VkdgError::PluginError { .. } => 500,
            VkdgError::ConfigInvalid { .. } => 400,
            VkdgError::BodyTooLarge { .. } => 413,
            VkdgError::UnsupportedContentEncoding { .. } => 415,
            // The client's request is fine; the gateway's stored login is dead.
            // 401 tells the operator to re-authenticate the account.
            VkdgError::CredentialRevoked { .. } => 401,
            VkdgError::Internal(_) => 500,
        }
    }
}

pub type Result<T, E = VkdgError> = std::result::Result<T, E>;

// ── Capabilities ──────────────────────────────────────────────────────────────

/// A declared capability of a provider connection or required by an operation.
/// Lives in core so both connections (who advertise capabilities) and operations
/// (who require them) can reference the same type without a circular dependency.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Capability {
    Tools,
    Reasoning,
    Vision,
    JsonSchema,
    Streaming,
    Embedding,
    ImageInput,
    AudioInput,
    VideoInput,
}

/// Set of capabilities. Default is empty (no capabilities declared).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CapabilitySet(pub HashSet<Capability>);

impl CapabilitySet {
    pub fn new() -> Self {
        Self(HashSet::new())
    }

    pub fn contains(&self, cap: &Capability) -> bool {
        self.0.contains(cap)
    }

    pub fn insert(&mut self, cap: Capability) {
        self.0.insert(cap);
    }

    pub fn is_superset_of(&self, required: &CapabilitySet) -> bool {
        required.0.iter().all(|cap| self.0.contains(cap))
    }
}

pub mod glob;
pub mod net;
pub mod pipeline;
pub mod pricing;
