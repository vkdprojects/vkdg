//! Opt-in efficiency policy and content-free request provenance.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct EfficiencyConfig {
    pub response_cache: ResponseCacheConfig,
    pub dedup: DedupConfig,
    pub compression: CompressionConfig,
    pub compaction: CompactionConfig,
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
}

impl Default for CompressionConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            min_chars: 500,
            max_state_entries: 1024,
            max_state_bytes: 16_777_216,
            state_ttl_secs: 3600,
        }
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
}
