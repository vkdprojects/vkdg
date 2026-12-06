//! Opt-in efficiency policy and content-free request provenance.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct EfficiencyConfig {
    pub response_cache: ResponseCacheConfig,
    pub dedup: DedupConfig,
    pub compression: CompressionConfig,
    pub compaction: CompactionConfig,
    /// Serialized only when changed, so a policy saved without it still loads on a
    /// binary that predates the field (rollback keeps working).
    #[serde(skip_serializing_if = "PrefixWarmupConfig::is_default")]
    pub prefix_warmup: PrefixWarmupConfig,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ResponseCacheConfig {
    pub enabled: bool,
    pub path: Option<String>,
    pub ttl_secs: u32,
    pub max_entries: usize,
    pub max_body_bytes: usize,
    pub max_bytes: usize,
    /// Model glob patterns (`claude-sonnet-5-*`) whose requests may be replayed when
    /// they carry **no** `temperature`. Models that reject the parameter can never send
    /// `temperature: 0`, so without this they could never match. An explicit non-zero
    /// temperature is never replayed. Replaying means every caller with the same
    /// request receives one sampled answer: opt in only where that is acceptable.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unset_temperature_models: Vec<String>,
}

impl Default for ResponseCacheConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            path: None,
            ttl_secs: 300,
            max_entries: 1000,
            max_body_bytes: 1_048_576,
            max_bytes: 16_777_216,
            unset_temperature_models: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DedupConfig {
    pub enabled: bool,
    pub wait_timeout_ms: u64,
    pub max_in_flight: usize,
    pub max_response_bytes: usize,
}

impl Default for DedupConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            wait_timeout_ms: 30_000,
            max_in_flight: 1024,
            max_response_bytes: 1_048_576,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CompressionConfig {
    pub enabled: bool,
    pub min_chars: usize,
    pub max_state_entries: usize,
    pub max_state_bytes: usize,
    pub state_ttl_secs: u64,
    /// Measure what compression would remove, record it as "not applied", and send the
    /// request untouched. Ignored once `enabled` is true.
    #[serde(skip_serializing_if = "is_false")]
    pub shadow: bool,
    /// Replace a new tool result that is byte-identical to an earlier one in the same
    /// conversation with a short pointer to it. Needs `enabled`; refused together with
    /// compaction, which could drop the original the pointer refers to.
    #[serde(skip_serializing_if = "is_false")]
    pub dedupe_results: bool,
    /// Smallest result (characters) that duplicate elision considers.
    #[serde(skip_serializing_if = "is_default_dedupe_min_chars")]
    pub dedupe_min_chars: usize,
}

impl Default for CompressionConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            min_chars: 500,
            max_state_entries: 1024,
            max_state_bytes: 16_777_216,
            state_ttl_secs: 3600,
            shadow: false,
            dedupe_results: false,
            dedupe_min_chars: 2000,
        }
    }
}

#[allow(clippy::trivially_copy_pass_by_ref)] // serde's `skip_serializing_if` passes `&T`
fn is_false(value: &bool) -> bool {
    !*value
}

#[allow(clippy::trivially_copy_pass_by_ref)] // serde's `skip_serializing_if` passes `&T`
fn is_default_dedupe_min_chars(value: &usize) -> bool {
    *value == 2000
}

/// Hold requests whose long prompt prefix is already being sent by another request on
/// the same account until that request's response starts, because the provider's prompt
/// cache entry only exists from then on. Parallel agents that fork one large context
/// would otherwise each pay to write the whole prefix.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PrefixWarmupConfig {
    pub enabled: bool,
    /// Requests whose shared prefix (the estimated prompt without its last message) is
    /// below this many tokens are never held.
    pub min_tokens: u32,
    /// The longest a request waits for the first one; then it proceeds anyway.
    pub max_wait_ms: u64,
    /// Distinct prefixes tracked at once.
    pub max_in_flight: usize,
}

impl Default for PrefixWarmupConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            min_tokens: 30_000,
            max_wait_ms: 20_000,
            max_in_flight: 256,
        }
    }
}

impl PrefixWarmupConfig {
    #[must_use]
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactionStrategy {
    #[default]
    Truncate,
    Summarize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CompactionConfig {
    pub enabled: bool,
    pub trigger_tokens: u32,
    pub target_tokens: u32,
    pub keep_recent_turns: usize,
    pub strategy: CompactionStrategy,
    pub summary: SummaryConfig,
}

impl Default for CompactionConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            trigger_tokens: 24_000,
            target_tokens: 16_000,
            keep_recent_turns: 4,
            strategy: CompactionStrategy::Truncate,
            summary: SummaryConfig::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SummaryConfig {
    pub model: String,
    pub max_tokens: u32,
    pub timeout_ms: u64,
    pub max_input_bytes: usize,
    pub max_concurrent: usize,
}

impl Default for SummaryConfig {
    fn default() -> Self {
        Self {
            model: String::new(),
            max_tokens: 2048,
            timeout_ms: 15_000,
            max_input_bytes: 131_072,
            max_concurrent: 1,
        }
    }
}

impl EfficiencyConfig {
    /// Validate resource budgets before activating a snapshot. Disabled policies
    /// are validated too, so switching them on cannot reveal a latent bad limit.
    pub fn validate(&self) -> Result<(), String> {
        let cache = &self.response_cache;
        if cache.ttl_secs == 0
            || cache.ttl_secs > 86_400
            || cache.max_entries == 0
            || cache.max_entries > 100_000
            || cache.max_body_bytes == 0
            || cache.max_body_bytes > cache.max_bytes
            || cache.max_bytes > 1_073_741_824
            || cache.path.as_ref().is_some_and(|p| p.trim().is_empty())
        {
            return Err("efficiency.response_cache: require TTL 1..86400s, 1..100000 entries, a nonempty path when set, and 0 < max_body_bytes <= max_bytes <= 1 GiB".into());
        }
        let dedup = &self.dedup;
        if dedup.wait_timeout_ms == 0
            || dedup.wait_timeout_ms > 120_000
            || dedup.max_in_flight == 0
            || dedup.max_in_flight > 100_000
            || dedup.max_response_bytes == 0
            || dedup.max_response_bytes > 33_554_432
        {
            return Err("efficiency.dedup: require timeout 1..120000ms, 1..100000 in-flight keys and response size 1..32 MiB".into());
        }
        let compression = &self.compression;
        if compression.min_chars < 500
            || compression.max_state_entries == 0
            || compression.max_state_entries > 100_000
            || compression.max_state_bytes == 0
            || compression.max_state_bytes > 1_073_741_824
            || compression.state_ttl_secs == 0
            || compression.state_ttl_secs > 86_400
        {
            return Err("efficiency.compression: min_chars >= 500, bounded nonzero state and TTL 1..86400s required".into());
        }
        if compression.dedupe_min_chars < 500 || compression.dedupe_min_chars > 1_000_000 {
            return Err(
                "efficiency.compression.dedupe_min_chars: require 500..1000000 characters".into(),
            );
        }
        if compression.enabled && compression.dedupe_results && self.compaction.enabled {
            return Err("efficiency.compression.dedupe_results cannot be combined with compaction: dropping an original would leave its pointer dangling".into());
        }
        if cache.unset_temperature_models.len() > 32
            || cache
                .unset_temperature_models
                .iter()
                .any(|p| p.trim().is_empty() || p.len() > 128 || p.trim().chars().all(|c| c == '*'))
        {
            return Err("efficiency.response_cache.unset_temperature_models: up to 32 specific model patterns; a bare `*` is refused".into());
        }
        let warmup = &self.prefix_warmup;
        if warmup.min_tokens < 1_000
            || warmup.min_tokens > 1_000_000
            || warmup.max_wait_ms < 100
            || warmup.max_wait_ms > 120_000
            || warmup.max_in_flight == 0
            || warmup.max_in_flight > 100_000
        {
            return Err("efficiency.prefix_warmup: require min_tokens 1000..1000000, wait 100..120000ms and 1..100000 tracked prefixes".into());
        }
        let compaction = &self.compaction;
        if compaction.target_tokens == 0
            || compaction.target_tokens >= compaction.trigger_tokens
            || compaction.keep_recent_turns == 0
            || compaction.keep_recent_turns > 1000
        {
            return Err("efficiency.compaction: require 0 < target_tokens < trigger_tokens and 1..1000 recent turns".into());
        }
        let summary = &compaction.summary;
        if summary.max_tokens == 0
            || summary.max_tokens > 16_384
            || summary.timeout_ms == 0
            || summary.timeout_ms > 120_000
            || summary.max_input_bytes == 0
            || summary.max_input_bytes > 1_048_576
            || summary.max_concurrent == 0
            || summary.max_concurrent > 16
        {
            return Err("efficiency.compaction.summary: require bounded output, input, timeout and 1..16 concurrent requests".into());
        }
        if compaction.enabled
            && compaction.strategy == CompactionStrategy::Summarize
            && (summary.model.trim().is_empty() || summary.model.contains(['*', '?']))
        {
            return Err(
                "efficiency.compaction.summary.model: an explicit model id is required".into(),
            );
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliverySource {
    #[default]
    Upstream,
    ResponseCache,
    Deduplicated,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheOutcome {
    Hit,
    Miss,
    Bypass,
    Stored,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DedupOutcome {
    Leader,
    Follower,
    TimedOut,
    LeaderCancelled,
    Bypass,
}

/// What the prefix warm-up gate did for a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WarmupOutcome {
    /// First to send this prefix; others waited for it.
    Leader,
    /// Waited for the leader's response to start, then proceeded.
    Follower,
    /// Gave up waiting after `max_wait_ms` and proceeded.
    TimedOut,
    /// The leader failed or was cancelled before responding; proceeded.
    LeaderFailed,
}

/// How an input estimate was made: the request's own size, `ceil(bytes / 4)`.
pub const ESTIMATE_BYTES_PER_4: &str = "bytes_per_4";
/// How an input estimate was made: the size estimate scaled by what the provider reported for
/// earlier requests of the same key, connection, model and request size.
pub const ESTIMATE_PROVIDER_CALIBRATED: &str = "provider_calibrated";

/// What the gateway expected the provider to count as input for one request and, once the
/// response completed, what the provider reported. Counts only: no prompt content.
///
/// An estimate, never a tokenization: the gateway has no tokenizer for the provider's model, and
/// a request's size and the provider's count carry different overhead. Provider usage, cost and
/// quotas are never taken from it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InputEstimate {
    /// The request as it was sent upstream (after compression, compaction and injected context),
    /// measured the way the compressor measures: `ceil(bytes / 4)` for text, a flat 1,000 per
    /// image, plus framing per message, the system prompt and the tool declarations.
    pub raw_tokens: u32,
    /// The prediction made before the request ran: `raw_tokens` while the gateway has too little
    /// to calibrate from, else `raw_tokens` scaled by the median `reported / raw` ratio of earlier
    /// requests (same key, connection, model and size band). This request's own measurement never
    /// feeds it.
    pub tokens: u32,
    /// [`ESTIMATE_BYTES_PER_4`] or [`ESTIMATE_PROVIDER_CALIBRATED`].
    pub method: String,
    /// Earlier measurements the calibration held for this request's scope when `tokens` was
    /// predicted; `0` when it held none or does not track the scope.
    pub calibration_samples: u32,
    /// Input tokens the provider reported for the response, cached tokens included. Set only when
    /// the response completed and reported input. Absent for a failed or cancelled response, a
    /// replay and a response without usage: absent never means zero.
    pub reported_tokens: Option<u64>,
    /// `reported_tokens / raw_tokens`: the measurement a calibration learns from. Absent whenever
    /// `reported_tokens` is, and when the raw estimate was zero.
    pub ratio: Option<f64>,
}

/// Tokens written to the provider's prompt cache by one request at or above which the write
/// counts as large (`CacheDiagnostic::large_write`).
pub const LARGE_CACHE_WRITE_TOKENS: u64 = 100_000;

/// The `reason` of a [`CacheDiagnostic`]: content-free labels for why a request wrote to the
/// provider's cache. Each says what the history shows, never that it proved the cause.
pub mod cache_reason {
    /// No earlier request of this key, session and model is known to the gateway.
    pub const FIRST_OBSERVATION: &str = "first_observation";
    /// The previous request of the session ran on another connection; provider caches are
    /// per account.
    pub const ACCOUNT_CHANGED: &str = "account_changed";
    /// Another request of the session was running when this one started, so its cache entry
    /// may not have existed yet.
    pub const CONCURRENT_REQUEST: &str = "concurrent_request";
    /// The gap since the previous request is longer than a cache entry's lifetime (five minutes,
    /// or one hour once the session wrote one-hour entries). The entry may have expired; the gap
    /// alone does not prove that it did.
    pub const COMPATIBLE_WITH_EXPIRY: &str = "compatible_with_expiry";
    /// The conversation has fewer messages, or fewer input tokens, than the previous request.
    pub const CONTEXT_SHRANK: &str = "context_shrank";
    /// The write is no larger than the conversation's growth since the previous request: the
    /// new turn, not a rewritten prefix.
    pub const NEW_CONTENT: &str = "new_content";
    /// A prefix was rewritten and nothing above explains it: a changed prompt or tool list,
    /// or a parallel request the history cannot see.
    pub const UNEXPLAINED: &str = "unexplained_prefix_or_parallel_change";
    /// The request carries no conversation reference or model to follow across requests.
    pub const UNTRACKED_SESSION: &str = "untracked_session";
}

/// Why a request wrote to the provider's prompt cache, set against the previous request of the
/// same conversation, and the lifetimes of what it wrote. Counts and labels only.
///
/// The provider never says why it missed its cache, so a `reason` is what the gateway's own history
/// shows, never a proven cause: a long gap makes expiry possible, not certain.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheDiagnostic {
    /// Milliseconds from the start of the previous request of this key, session and model to the
    /// start of this one; never negative. Absent with no earlier request, or when this request
    /// settled after one that started later.
    pub previous_gap_ms: Option<i64>,
    /// Whether the previous request ran on another connection. Absent when unknown.
    pub connection_changed: Option<bool>,
    /// Messages in this request minus those in the previous one; negative when it shrank.
    pub message_count_delta: Option<i64>,
    /// Input tokens the provider reported for this request minus those of the previous one.
    pub input_tokens_delta: Option<i64>,
    /// One of the [`cache_reason`] labels.
    pub reason: String,
    /// The request wrote at least [`LARGE_CACHE_WRITE_TOKENS`] tokens to the cache.
    pub large_write: bool,
    /// Tokens written with the five-minute lifetime, as the provider reported them. Absent when
    /// the provider reported no such figure.
    pub cache_write_5m_tokens: Option<u64>,
    /// Tokens written with the one-hour lifetime, as the provider reported them. Absent when
    /// the provider reported no such figure.
    pub cache_write_1h_tokens: Option<u64>,
    /// Written tokens whose lifetime the provider did not say (billed at the five-minute rate).
    /// Zero when the reported lifetimes cover the whole write.
    pub cache_write_unspecified_tokens: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct OptimizationReport {
    pub delivery: DeliverySource,
    pub cache: Option<CacheOutcome>,
    pub cache_bypass_reason: Option<String>,
    pub dedup: Option<DedupOutcome>,
    pub dedup_wait_ms: Option<u64>,
    pub compression: Option<CompressionOutcome>,
    pub summary: Option<SummaryOutcome>,
    pub warmup: Option<WarmupOutcome>,
    pub warmup_wait_ms: Option<u64>,
    /// `Content-Encoding` the client sent (`gzip`, `deflate`, `zstd`); `None` = identity.
    pub request_encoding: Option<String>,
    /// Request body bytes as they crossed the wire, and after decoding. Only set when
    /// the body arrived encoded, so absent means "not compressed", never "unknown".
    pub request_wire_bytes: Option<u64>,
    pub request_decoded_bytes: Option<u64>,
    /// What the gateway predicted the provider would count as input, and, once the response
    /// completed, what it reported. Absent on rows written before estimates existed and on
    /// requests that never reached an upstream attempt.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_estimate: Option<InputEstimate>,
    /// Why the request wrote to the provider's prompt cache, and with which lifetimes. Set when
    /// the response settles, only for a request that wrote; absent on older rows.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_cache: Option<CacheDiagnostic>,
    /// The list price the response was costed with, as it stood when the request ran: a later
    /// price change never reprices a stored row. Absent for subscription, unpriced and replayed
    /// requests and for rows written before prices were recorded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub price: Option<crate::pricing::PriceSnapshot>,
    /// The model name sent upstream, after a combo's own model replaced the combo id. With the
    /// key and connection it scopes input calibration; with the key and session, cache history.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upstream_model: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompressionOutcome {
    pub strategy: String,
    pub input_bytes_before: u64,
    pub input_bytes_after: u64,
    pub estimated_tokens_before: u32,
    pub estimated_tokens_after: u32,
    pub messages_before: usize,
    pub messages_after: usize,
    pub lossless: bool,
    pub elapsed_us: u64,
    /// `false` for a shadow measurement: the figures are what compression *would* have
    /// removed, and the request was sent unchanged. Rows recorded before shadow mode
    /// existed were all applied.
    #[serde(default = "applied_by_default")]
    pub applied: bool,
    /// New tool results replaced by a pointer to a byte-identical earlier one.
    #[serde(default)]
    pub duplicate_results: u32,
    #[serde(default)]
    pub duplicate_bytes: u64,
    /// What the request's tool results are made of and how much of each was (or would
    /// have been) removed. At most 8 entries; no content.
    #[serde(default)]
    pub by_class: Vec<ClassBytes>,
}

fn applied_by_default() -> bool {
    true
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClassBytes {
    /// `log`, `test_output`, `source_code`, `json`, `diff`, `error`, `text`, `other`.
    pub class: String,
    pub results: u32,
    pub bytes_before: u64,
    pub bytes_after: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SummaryOutcome {
    pub model: String,
    pub connection_id: Option<String>,
    pub status: String,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cache_read_tokens: Option<u64>,
    pub cache_write_tokens: Option<u64>,
    pub cost_microdollars: Option<u64>,
    pub latency_ms: u64,
    pub error_code: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    // Refutes silently enabling content transformations or replay on upgrade.
    #[test]
    fn defaults_are_valid_and_all_content_features_are_opt_in() {
        let config = EfficiencyConfig::default();
        assert!(config.validate().is_ok());
        assert!(!config.response_cache.enabled && !config.dedup.enabled);
        assert!(!config.compression.enabled && !config.compaction.enabled);
    }

    // Refutes unbounded memory/wait settings and a summarizer without a real model.
    #[test]
    fn invalid_budgets_and_missing_summary_models_are_rejected() {
        let mut config = EfficiencyConfig::default();
        config.response_cache.max_body_bytes = config.response_cache.max_bytes + 1;
        assert!(config.validate().is_err());
        config = EfficiencyConfig::default();
        config.compaction.enabled = true;
        config.compaction.strategy = CompactionStrategy::Summarize;
        assert!(config.validate().is_err());
        config.compaction.summary.model = "claude-haiku-4-5-20251001".into();
        assert!(config.validate().is_ok());
        config.dedup.wait_timeout_ms = 0;
        assert!(config.validate().is_err());
    }

    // Refutes limits that make the new gates unbounded or self-defeating.
    #[test]
    fn new_policy_limits_are_validated() {
        let mut config = EfficiencyConfig::default();
        config.prefix_warmup.max_wait_ms = 0;
        assert!(config.validate().is_err());
        config = EfficiencyConfig::default();
        config.response_cache.unset_temperature_models = vec!["*".into()];
        assert!(
            config.validate().is_err(),
            "a bare wildcard replays every model"
        );
        config.response_cache.unset_temperature_models = vec!["claude-sonnet-5-*".into()];
        assert!(config.validate().is_ok());
        config = EfficiencyConfig::default();
        config.compression.enabled = true;
        config.compression.dedupe_results = true;
        config.compaction.enabled = true;
        assert!(
            config.validate().is_err(),
            "pointers must not outlive a dropped original"
        );
        config.compaction.enabled = false;
        assert!(config.validate().is_ok());
    }
}
