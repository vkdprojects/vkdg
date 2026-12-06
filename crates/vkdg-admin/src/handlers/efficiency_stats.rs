//! Efficiency statistics over the request history.
//!
//! Pure functions over [`RequestRecord`] rows, so every figure can be checked
//! against rows built by hand. What the figures are, and are not:
//!
//! - They are counted from request-history rows: metadata only, and no row at
//!   all for a key that opts out of history (`no_log`), so such a key appears in
//!   no figure.
//! - Provider usage (tokens, cached tokens, list-price cost) comes from rows an
//!   upstream call served. A row replayed from the response cache or shared by
//!   deduplication carries none: its body repeats an earlier call's usage frames.
//! - Compression figures are the gateway's own: bytes are counted, tokens are
//!   the compressor's estimate and are named as such. No dollar saving is
//!   derived from them.
//! - Summaries are extra spend, counted from the calls that were made and never
//!   netted against a saving.
//! - A shadow measurement (a compression outcome that was not applied) describes
//!   a request that was sent unchanged. It never enters the compression figures
//!   above, and its own figures are labelled as estimates that were not applied.
//! - Prefix warm-up compares what the provider reported for the requests the
//!   gate held with the ones it did not hold. That shows a difference, not its
//!   cause, and no dollar saving is derived from it.
//! - Request bodies count what the clients sent encoded. That saves bandwidth
//!   and transfer time, never tokens or cost.
//! - A latency figure covers the completed requests that measured it. A
//!   response that was not streamed has no first-token time; it is left out of
//!   that figure, not counted as zero.
//! - Input estimates compare the gateway's prediction of a request's input with the count the
//!   provider reported, over the rows that carry both. A request with no measurement, or no
//!   estimate, is counted apart and enters no error figure.
//! - Cache diagnostics list why requests wrote to the provider's prompt cache and with which
//!   lifetimes. A reason is what the gateway's own history shows, never a proven cause, and no
//!   dollar saving is derived from it.

use super::requests::RequestRecord;
use super::stats::percentile;
use super::usage::model_key;
use serde::Serialize;
use std::collections::HashMap;
use vkdg_core::efficiency::{
    CacheOutcome, CompressionOutcome, DedupOutcome, DeliverySource, SummaryOutcome,
};

mod bodies;
mod cache_diagnostics;
#[cfg(test)]
mod fixtures;
mod input_estimates;
mod shadow;
mod warmup;

use self::{
    bodies::BodiesAcc, cache_diagnostics::CacheAcc, input_estimates::EstimateAcc,
    shadow::ShadowAcc, warmup::WarmupAcc,
};

pub use self::bodies::RequestBodyStats;
pub use self::cache_diagnostics::{
    CacheDiagnosticStats, CacheReasonStats, CacheWriteTotals, CacheWrites,
};
pub use self::input_estimates::{
    EstimateError, EstimateMethodStats, InputEstimateStats, RatioSpread,
};
pub use self::shadow::{ClassStats, ShadowStats};
pub use self::warmup::{CacheUse, WarmupComparison, WarmupStats};

/// Where every figure comes from: the history rows this gateway wrote.
pub const SOURCE: &str = "gateway_requests";

/// Rows analysed when the caller names no window.
pub const DEFAULT_WINDOW: usize = 2_000;
/// Most rows one call analyses.
pub const MAX_WINDOW: usize = 10_000;
/// Groups listed per dimension when the caller names no limit.
pub const DEFAULT_GROUPS: usize = 10;
/// Most groups listed per dimension.
pub const MAX_GROUPS: usize = 50;

/// Longest reason, strategy or session label kept, in characters.
const MAX_LABEL_CHARS: usize = 64;
const CURRENCY: &str = "USD";
const COMPLETED: &str = "completed";

// ── Wire types ────────────────────────────────────────────────────────────────

/// Percentiles over the rows that carried a measurement.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Percentiles {
    /// Rows measured; the percentiles are over these only. `0` means nothing
    /// was measured, and every percentile is then `null`, never `0`.
    pub samples: u64,
    pub p50: Option<i64>,
    pub p95: Option<i64>,
    pub p99: Option<i64>,
}

impl Percentiles {
    fn of(mut values: Vec<i64>) -> Self {
        values.sort_unstable();
        Self {
            samples: count(values.len()),
            p50: percentile(&values, 50.0),
            p95: percentile(&values, 95.0),
            p99: percentile(&values, 99.0),
        }
    }
}

/// Requests by where their response came from.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct DeliveryCounts {
    pub upstream: u64,
    pub response_cache: u64,
    pub deduplicated: u64,
}

/// Exact response cache outcomes.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct CacheStats {
    pub hits: u64,
    pub misses: u64,
    /// Misses whose upstream answer was then stored.
    pub stored: u64,
    /// Requests the cache did not look at (see `cache_bypass_reasons`).
    pub bypassed: u64,
    /// `hits / (hits + misses + stored)`: the share of cache lookups served
    /// from the cache. `null` when nothing was looked up; bypassed requests
    /// never looked.
    pub hit_rate: Option<f64>,
}

/// Deduplication of identical in-flight requests.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct DedupStats {
    pub leaders: u64,
    pub followers: u64,
    pub timed_out: u64,
    pub leader_cancelled: u64,
    pub bypassed: u64,
    /// `followers / (leaders + followers + timed_out + leader_cancelled)`.
    /// `null` when no request took part.
    pub follower_rate: Option<f64>,
    /// How long requests waited on another in-flight request, over every
    /// request that recorded a wait (timed-out waits included).
    pub wait_ms: Percentiles,
}

/// List-price cost of the requests (or calls) that had a price.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Cost {
    pub currency: &'static str,
    /// Sum over the priced ones only; `null` (never `0`) when none was priced.
    pub estimated_microdollars: Option<u64>,
    pub priced: u64,
    /// Reported tokens for a model with no list price: their cost is unknown.
    pub unpriced: u64,
}

impl Default for Cost {
    fn default() -> Self {
        Self {
            currency: CURRENCY,
            estimated_microdollars: None,
            priced: 0,
            unpriced: 0,
        }
    }
}

/// What the provider reported for the requests an upstream call served.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct ProviderStats {
    /// Upstream-served requests whose response reported tokens.
    pub reported_requests: u64,
    /// Includes the cached tokens.
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    /// `cache_read_tokens / input_tokens`: the share of input the provider
    /// served from its own prompt cache. `null` when nothing was reported.
    pub cached_input_share: Option<f64>,
    pub cost: Cost,
}

/// Compression and compaction, as the gateway measured them. Bytes are
/// counted; tokens are the compressor's estimate, not the provider's count.
///
/// Only compression that was applied counts here. A shadow measurement is kept
/// apart, in [`EfficiencyStats::shadow_compression`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct CompressionStats {
    pub requests: u64,
    pub lossless_requests: u64,
    pub lossy_requests: u64,
    pub bytes_before: u64,
    pub bytes_after: u64,
    /// Sum of each request's reduction; a request that grew counts as `0`.
    pub bytes_saved: u64,
    pub estimated_tokens_before: u64,
    pub estimated_tokens_after: u64,
    pub estimated_tokens_saved: u64,
    pub messages_removed: u64,
    pub elapsed_us_total: u64,
    /// New tool results replaced by a pointer to a byte-identical earlier one.
    pub duplicate_results: u64,
    /// Bytes of those duplicate results.
    pub duplicate_bytes: u64,
}

/// Summarisation calls: extra spend, kept apart from the requests' own usage.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct SummaryStats {
    /// Requests whose report carries a summary outcome.
    pub requests: u64,
    pub completed: u64,
    pub failed: u64,
    /// Reused a stored summary: no new call, no new spend.
    pub cached: u64,
    pub skipped: u64,
    pub other: u64,
    /// Summaries that reached the model (completed or failed); only these
    /// contribute tokens, cost and latency.
    pub calls: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub cost: Cost,
    /// Latency of the completed calls.
    pub latency_ms: Percentiles,
}

/// Everything measured for one set of rows: the whole window, one model or
/// one session.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Rollup {
    pub requests: u64,
    pub delivery: DeliveryCounts,
    pub cache: CacheStats,
    pub dedup: DedupStats,
    pub provider: ProviderStats,
    pub compression: CompressionStats,
    pub summary: SummaryStats,
    /// Duration of the completed requests.
    pub latency_ms: Percentiles,
    /// Time to the first response-body bytes, over the completed requests that
    /// measured it.
    pub ttfb_ms: Percentiles,
    /// Time to the first content of a streamed response, over the completed
    /// requests that measured it. Not-streamed responses have none.
    pub ttft_ms: Percentiles,
}

/// Duration of completed requests by where their response came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LatencyByDelivery {
    pub upstream: Percentiles,
    pub response_cache: Percentiles,
    pub deduplicated: Percentiles,
}

/// A label (a bypass reason) and how many requests carried it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Labeled {
    pub label: String,
    pub requests: u64,
}

/// Compression totals of one strategy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StrategyStats {
    pub strategy: String,
    pub requests: u64,
    pub bytes_saved: u64,
    pub estimated_tokens_saved: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Group {
    /// The model name, or a session reference.
    pub key: String,
    #[serde(flatten)]
    pub stats: Rollup,
}

/// The busiest groups of one dimension, bounded by the caller's limit.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Groups {
    /// Distinct groups in the window.
    pub total: u64,
    /// Groups not listed because of the limit.
    pub omitted: u64,
    /// Rows with no key in this dimension (a row has a session reference only
    /// when its conversation could be identified).
    pub unassigned_requests: u64,
    /// Most requests first; equal counts in key order.
    pub items: Vec<Group>,
}

/// The rows an answer covers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Window {
    pub requests: u64,
    pub limit: u64,
    /// Older finished rows exist beyond the window.
    pub truncated: bool,
    pub since_ms: Option<i64>,
    pub until_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct EfficiencyStats {
    /// Always [`SOURCE`].
    pub source: &'static str,
    pub window: Window,
    pub totals: Rollup,
    pub latency_by_delivery: LatencyByDelivery,
    /// Why requests bypassed the response cache, most frequent first.
    pub cache_bypass_reasons: Vec<Labeled>,
    /// Compression totals per strategy, most requests first.
    pub compression_strategies: Vec<StrategyStats>,
    pub by_model: Groups,
    pub by_session: Groups,
    /// Prefix warm-up: what the gate did and what the provider reported for the
    /// requests it held.
    pub warmup: WarmupStats,
    /// What compression would have removed from requests sent unchanged.
    /// Estimates, never applied; apart from `totals.compression`.
    pub shadow_compression: ShadowStats,
    /// Request bodies the clients sent encoded.
    pub request_bodies: RequestBodyStats,
    /// How close the gateway's prediction of each request's input came to the count the
    /// provider reported, over the rows that carry both.
    pub input_estimates: InputEstimateStats,
    /// Why requests wrote to the provider's prompt cache, and with which lifetimes.
    pub cache_diagnostics: CacheDiagnosticStats,
}

// ── Accumulation ──────────────────────────────────────────────────────────────

fn count(n: usize) -> u64 {
    u64::try_from(n).unwrap_or(u64::MAX)
}

fn to_i64(n: u64) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

#[allow(clippy::cast_precision_loss)] // token counts stay far below 2^52
fn to_f64(n: u64) -> f64 {
    n as f64
}

fn clip(label: &str) -> String {
    label.chars().take(MAX_LABEL_CHARS).collect()
}

/// `part / whole`, or `None` when there is no whole to be a part of.
#[allow(clippy::cast_precision_loss)] // counts stay far below 2^52
fn rate(part: u64, whole: u64) -> Option<f64> {
    if whole == 0 {
        None
    } else {
        Some(part.min(whole) as f64 / whole as f64)
    }
}

/// Running totals of one set of rows.
#[derive(Default)]
struct Acc {
    requests: u64,
    delivery: DeliveryCounts,
    cache: CacheStats,
    dedup: DedupStats,
    dedup_waits: Vec<i64>,
    provider: ProviderStats,
    provider_cost: u64,
    compression: CompressionStats,
    summary: SummaryStats,
    summary_cost: u64,
    summary_latencies: Vec<i64>,
    latencies: Vec<i64>,
    ttfbs: Vec<i64>,
    ttfts: Vec<i64>,
}

impl Acc {
    fn add(&mut self, r: &RequestRecord) {
        self.requests += 1;
        let delivery = r
            .optimization
            .as_ref()
            .map_or(DeliverySource::Upstream, |o| o.delivery);
        match delivery {
            DeliverySource::Upstream => self.delivery.upstream += 1,
            DeliverySource::ResponseCache => self.delivery.response_cache += 1,
            DeliverySource::Deduplicated => self.delivery.deduplicated += 1,
        }
        if let Some(report) = &r.optimization {
            self.add_cache(report.cache);
            self.add_dedup(report.dedup, report.dedup_wait_ms);
            // A shadow measurement describes a request sent unchanged: it is not
            // compression that happened.
            if let Some(outcome) = report.compression.as_ref().filter(|c| c.applied) {
                self.add_compression(outcome);
            }
            if let Some(outcome) = &report.summary {
                self.add_summary(outcome);
            }
        }
        if delivery == DeliverySource::Upstream {
            self.add_provider_usage(r);
        }
        if r.status == COMPLETED {
            let measured = |ms: Option<i64>| ms.filter(|ms| *ms >= 0);
            self.latencies.extend(measured(r.duration_ms));
            self.ttfbs.extend(measured(r.ttfb_ms));
            self.ttfts.extend(measured(r.ttft_ms));
        }
    }

    fn add_cache(&mut self, outcome: Option<CacheOutcome>) {
        match outcome {
            Some(CacheOutcome::Hit) => self.cache.hits += 1,
            Some(CacheOutcome::Miss) => self.cache.misses += 1,
            Some(CacheOutcome::Stored) => self.cache.stored += 1,
            Some(CacheOutcome::Bypass) => self.cache.bypassed += 1,
            None => {}
        }
    }

    fn add_dedup(&mut self, outcome: Option<DedupOutcome>, wait_ms: Option<u64>) {
        match outcome {
            Some(DedupOutcome::Leader) => self.dedup.leaders += 1,
            Some(DedupOutcome::Follower) => self.dedup.followers += 1,
            Some(DedupOutcome::TimedOut) => self.dedup.timed_out += 1,
            Some(DedupOutcome::LeaderCancelled) => self.dedup.leader_cancelled += 1,
            Some(DedupOutcome::Bypass) => self.dedup.bypassed += 1,
            None => {}
        }
        self.dedup_waits.extend(wait_ms.map(to_i64));
    }

    fn add_compression(&mut self, c: &CompressionOutcome) {
        let s = &mut self.compression;
        s.requests += 1;
        if c.lossless {
            s.lossless_requests += 1;
        } else {
            s.lossy_requests += 1;
        }
        s.bytes_before = s.bytes_before.saturating_add(c.input_bytes_before);
        s.bytes_after = s.bytes_after.saturating_add(c.input_bytes_after);
        s.bytes_saved = s
            .bytes_saved
            .saturating_add(c.input_bytes_before.saturating_sub(c.input_bytes_after));
        let (before, after) = (
            u64::from(c.estimated_tokens_before),
            u64::from(c.estimated_tokens_after),
        );
        s.estimated_tokens_before = s.estimated_tokens_before.saturating_add(before);
        s.estimated_tokens_after = s.estimated_tokens_after.saturating_add(after);
        s.estimated_tokens_saved = s
            .estimated_tokens_saved
            .saturating_add(before.saturating_sub(after));
        s.messages_removed = s
            .messages_removed
            .saturating_add(count(c.messages_before.saturating_sub(c.messages_after)));
        s.elapsed_us_total = s.elapsed_us_total.saturating_add(c.elapsed_us);
        s.duplicate_results = s
            .duplicate_results
            .saturating_add(u64::from(c.duplicate_results));
        s.duplicate_bytes = s.duplicate_bytes.saturating_add(c.duplicate_bytes);
    }

    fn add_summary(&mut self, c: &SummaryOutcome) {
        let s = &mut self.summary;
        s.requests += 1;
        let reached_model = match c.status.as_str() {
            "completed" => {
                s.completed += 1;
                true
            }
            "failed" => {
                s.failed += 1;
                true
            }
            "cached" => {
                s.cached += 1;
                false
            }
            "skipped" => {
                s.skipped += 1;
                false
            }
            _ => {
                s.other += 1;
                false
            }
        };
        // A reused or skipped summary made no call: whatever usage its outcome
        // carries belongs to the call that first produced it.
        if !reached_model {
            return;
        }
        s.calls += 1;
        let (input, output) = (c.input_tokens.unwrap_or(0), c.output_tokens.unwrap_or(0));
        s.input_tokens = s.input_tokens.saturating_add(input);
        s.output_tokens = s.output_tokens.saturating_add(output);
        s.cache_read_tokens = s
            .cache_read_tokens
            .saturating_add(c.cache_read_tokens.unwrap_or(0));
        s.cache_write_tokens = s
            .cache_write_tokens
            .saturating_add(c.cache_write_tokens.unwrap_or(0));
        if input.saturating_add(output) > 0 {
            match c.cost_microdollars {
                Some(cost) => {
                    s.cost.priced += 1;
                    self.summary_cost = self.summary_cost.saturating_add(cost);
                }
                None => s.cost.unpriced += 1,
            }
        }
        if c.status == COMPLETED {
            self.summary_latencies.push(to_i64(c.latency_ms));
        }
    }

    fn add_provider_usage(&mut self, r: &RequestRecord) {
        let (input, output) = (r.input_tokens.unwrap_or(0), r.output_tokens.unwrap_or(0));
        // A response that reported none (an error, a hang-up before the first
        // usage frame) is neither priced nor unpriced.
        if input.saturating_add(output) == 0 {
            return;
        }
        let p = &mut self.provider;
        p.reported_requests += 1;
        p.input_tokens = p.input_tokens.saturating_add(input);
        p.output_tokens = p.output_tokens.saturating_add(output);
        p.cache_read_tokens = p
            .cache_read_tokens
            .saturating_add(r.cache_read_tokens.unwrap_or(0));
        p.cache_write_tokens = p
            .cache_write_tokens
            .saturating_add(r.cache_write_tokens.unwrap_or(0));
        match r.cost_microdollars {
            Some(cost) => {
                p.cost.priced += 1;
                self.provider_cost = self.provider_cost.saturating_add(cost);
            }
            None => p.cost.unpriced += 1,
        }
    }

    fn finish(mut self) -> Rollup {
        let lookups = self.cache.hits + self.cache.misses + self.cache.stored;
        self.cache.hit_rate = rate(self.cache.hits, lookups);
        let participants = self.dedup.leaders
            + self.dedup.followers
            + self.dedup.timed_out
            + self.dedup.leader_cancelled;
        self.dedup.follower_rate = rate(self.dedup.followers, participants);
        self.dedup.wait_ms = Percentiles::of(self.dedup_waits);
        self.provider.cached_input_share =
            rate(self.provider.cache_read_tokens, self.provider.input_tokens);
        self.provider.cost.estimated_microdollars =
            (self.provider.cost.priced > 0).then_some(self.provider_cost);
        self.summary.cost.estimated_microdollars =
            (self.summary.cost.priced > 0).then_some(self.summary_cost);
        self.summary.latency_ms = Percentiles::of(self.summary_latencies);
        Rollup {
            requests: self.requests,
            delivery: self.delivery,
            cache: self.cache,
            dedup: self.dedup,
            provider: self.provider,
            compression: self.compression,
            summary: self.summary,
            latency_ms: Percentiles::of(self.latencies),
            ttfb_ms: Percentiles::of(self.ttfbs),
            ttft_ms: Percentiles::of(self.ttfts),
        }
    }
}

#[derive(Default)]
struct StrategyAcc {
    requests: u64,
    bytes_saved: u64,
    tokens_saved: u64,
}

/// The `limit` busiest groups, most requests first and equal counts in key
/// order, with how many were left out.
fn rank(groups: HashMap<String, Acc>, unassigned: u64, limit: usize) -> Groups {
    let total = groups.len();
    let mut ranked: Vec<(String, Acc)> = groups.into_iter().collect();
    ranked
        .sort_unstable_by(|(ka, a), (kb, b)| b.requests.cmp(&a.requests).then_with(|| ka.cmp(kb)));
    ranked.truncate(limit);
    Groups {
        total: count(total),
        omitted: count(total - ranked.len()),
        unassigned_requests: unassigned,
        items: ranked
            .into_iter()
            .map(|(key, acc)| Group {
                key,
                stats: acc.finish(),
            })
            .collect(),
    }
}

/// The `limit` most frequent labels, ties in label order.
fn top_labels(counts: HashMap<String, u64>, limit: usize) -> Vec<Labeled> {
    let mut labels: Vec<Labeled> = counts
        .into_iter()
        .map(|(label, requests)| Labeled { label, requests })
        .collect();
    labels.sort_unstable_by(|a, b| {
        b.requests
            .cmp(&a.requests)
            .then_with(|| a.label.cmp(&b.label))
    });
    labels.truncate(limit);
    labels
}

/// Statistics over `rows` (newest first, finished only). `limit` is the window
/// the caller asked for and `truncated` whether older rows exist beyond it;
/// `group_limit` bounds every ranked list.
pub fn summarize(
    rows: &[RequestRecord],
    limit: usize,
    truncated: bool,
    group_limit: usize,
) -> EfficiencyStats {
    let mut totals = Acc::default();
    let mut by_model: HashMap<String, Acc> = HashMap::new();
    let mut by_session: HashMap<String, Acc> = HashMap::new();
    let mut unassigned_sessions = 0_u64;
    let mut bypass_reasons: HashMap<String, u64> = HashMap::new();
    let mut strategies: HashMap<String, StrategyAcc> = HashMap::new();
    let mut by_delivery: [Vec<i64>; 3] = Default::default();
    let mut warmup = WarmupAcc::default();
    let mut shadow = ShadowAcc::default();
    let mut bodies = BodiesAcc::default();
    let mut estimates = EstimateAcc::default();
    let mut cache_diagnostics = CacheAcc::default();
    let (mut since, mut until): (Option<i64>, Option<i64>) = (None, None);

    for r in rows {
        totals.add(r);
        by_model.entry(model_key(&r.model)).or_default().add(r);
        match r.session_ref.as_deref().filter(|s| !s.is_empty()) {
            Some(session) => by_session.entry(clip(session)).or_default().add(r),
            None => unassigned_sessions += 1,
        }
        since = Some(since.map_or(r.started_at_ms, |s| s.min(r.started_at_ms)));
        until = Some(until.map_or(r.started_at_ms, |u| u.max(r.started_at_ms)));
        warmup.add(r);
        shadow.add(r);
        bodies.add(r);
        estimates.add(r);
        cache_diagnostics.add(r);

        let Some(report) = &r.optimization else {
            if let Some(ms) = completed_duration(r) {
                by_delivery[0].push(ms);
            }
            continue;
        };
        if let Some(ms) = completed_duration(r) {
            let slot = match report.delivery {
                DeliverySource::Upstream => 0,
                DeliverySource::ResponseCache => 1,
                DeliverySource::Deduplicated => 2,
            };
            by_delivery[slot].push(ms);
        }
        if let Some(reason) = report.cache_bypass_reason.as_deref() {
            *bypass_reasons.entry(clip(reason)).or_insert(0) += 1;
        }
        if let Some(c) = report.compression.as_ref().filter(|c| c.applied) {
            let s = strategies.entry(clip(&c.strategy)).or_default();
            s.requests += 1;
            s.bytes_saved = s
                .bytes_saved
                .saturating_add(c.input_bytes_before.saturating_sub(c.input_bytes_after));
            s.tokens_saved = s.tokens_saved.saturating_add(u64::from(
                c.estimated_tokens_before
                    .saturating_sub(c.estimated_tokens_after),
            ));
        }
    }

    let [upstream, response_cache, deduplicated] = by_delivery;
    let mut strategy_rows: Vec<StrategyStats> = strategies
        .into_iter()
        .map(|(strategy, s)| StrategyStats {
            strategy,
            requests: s.requests,
            bytes_saved: s.bytes_saved,
            estimated_tokens_saved: s.tokens_saved,
        })
        .collect();
    strategy_rows.sort_unstable_by(|a, b| {
        b.requests
            .cmp(&a.requests)
            .then_with(|| a.strategy.cmp(&b.strategy))
    });
    strategy_rows.truncate(group_limit);

    EfficiencyStats {
        source: SOURCE,
        window: Window {
            requests: count(rows.len()),
            limit: count(limit),
            truncated,
            since_ms: since,
            until_ms: until,
        },
        totals: totals.finish(),
        latency_by_delivery: LatencyByDelivery {
            upstream: Percentiles::of(upstream),
            response_cache: Percentiles::of(response_cache),
            deduplicated: Percentiles::of(deduplicated),
        },
        cache_bypass_reasons: top_labels(bypass_reasons, group_limit),
        compression_strategies: strategy_rows,
        by_model: rank(by_model, 0, group_limit),
        by_session: rank(by_session, unassigned_sessions, group_limit),
        warmup: warmup.finish(),
        shadow_compression: shadow.finish(group_limit),
        request_bodies: bodies.finish(group_limit),
        input_estimates: estimates.finish(),
        cache_diagnostics: cache_diagnostics.finish(),
    }
}

/// The duration of a completed request that measured one.
fn completed_duration(r: &RequestRecord) -> Option<i64> {
    if r.status == COMPLETED {
        r.duration_ms.filter(|ms| *ms >= 0)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::{self, row, stats, with};
    use super::*;
    use serde_json::{json, Value};

    // Refutes a hit rate that counts bypassed requests as misses (they never
    // looked), a follower rate over all traffic, and a wait that drops timeouts.
    #[test]
    fn cache_and_dedup_rates_follow_the_rows() {
        let mut rows = vec![row(json!({}))];
        for _ in 0..3 {
            rows.push(with(json!({"delivery": "response_cache", "cache": "hit"})));
        }
        rows.push(with(json!({"cache": "miss"})));
        rows.push(with(json!({"cache": "stored"})));
        for reason in ["tools", "tools", "streaming"] {
            rows.push(with(
                json!({"cache": "bypass", "cache_bypass_reason": reason}),
            ));
        }
        for wait in [40, 90] {
            rows.push(with(json!({
                "delivery": "deduplicated", "dedup": "follower", "dedup_wait_ms": wait
            })));
        }
        rows.push(with(json!({"dedup": "leader"})));
        rows.push(with(json!({"dedup": "timed_out", "dedup_wait_ms": 30_000})));

        let s = stats(&rows);
        let t = &s.totals;
        assert_eq!(t.requests, 13);
        assert_eq!(
            t.delivery,
            DeliveryCounts {
                upstream: 8,
                response_cache: 3,
                deduplicated: 2
            }
        );
        assert_eq!(
            (
                t.cache.hits,
                t.cache.misses,
                t.cache.stored,
                t.cache.bypassed
            ),
            (3, 1, 1, 3)
        );
        assert_eq!(t.cache.hit_rate, Some(0.6), "3 of 5 lookups");
        assert_eq!(
            (t.dedup.leaders, t.dedup.followers, t.dedup.timed_out),
            (1, 2, 1)
        );
        assert_eq!(t.dedup.follower_rate, Some(0.5), "2 of 4 participants");
        assert_eq!(t.dedup.wait_ms.samples, 3);
        assert_eq!(t.dedup.wait_ms.p50, Some(90));
        assert_eq!(t.dedup.wait_ms.p95, Some(30_000));
        assert_eq!(
            s.cache_bypass_reasons,
            [
                Labeled {
                    label: "tools".into(),
                    requests: 2
                },
                Labeled {
                    label: "streaming".into(),
                    requests: 1
                }
            ]
        );
    }

    // Refutes provider usage that includes a replay: its stored body repeats an
    // earlier call's usage frames, so a cache hit would count as new tokens.
    #[test]
    fn provider_usage_comes_from_upstream_rows_only() {
        let rows = [
            row(json!({
                "input_tokens": 1000, "output_tokens": 100,
                "cache_read_tokens": 600, "cost_microdollars": 5_000
            })),
            row(json!({"input_tokens": 500, "output_tokens": 50})),
            row(json!({
                "optimization": {"delivery": "response_cache", "cache": "hit"},
                "input_tokens": 99_999, "output_tokens": 9,
                "cache_read_tokens": 99_999, "cost_microdollars": 777
            })),
            row(json!({"status": "failed"})),
        ];
        let p = stats(&rows).totals.provider;
        assert_eq!(
            (
                p.reported_requests,
                p.input_tokens,
                p.output_tokens,
                p.cache_read_tokens
            ),
            (2, 1500, 150, 600)
        );
        assert_eq!(p.cached_input_share, Some(0.4));
        assert_eq!(
            (
                p.cost.priced,
                p.cost.unpriced,
                p.cost.estimated_microdollars
            ),
            (1, 1, Some(5_000)),
            "the unpriced request is unknown, not free"
        );
    }

    // Refutes a saving netted across requests (a request that grew must not
    // cancel another's reduction) and strategies merged into one figure.
    #[test]
    fn compression_is_counted_per_request_and_labelled_per_strategy() {
        let outcome =
            |strategy: &str, before: u64, after: u64, t0: u32, t1: u32, m0, m1, lossless| {
                with(json!({"compression": {
                    "strategy": strategy,
                    "input_bytes_before": before, "input_bytes_after": after,
                    "estimated_tokens_before": t0, "estimated_tokens_after": t1,
                    "messages_before": m0, "messages_after": m1,
                    "lossless": lossless, "elapsed_us": 300
                }}))
            };
        let rows = [
            outcome("tool_result", 10_000, 4_000, 2_500, 1_000, 10, 10, false),
            outcome("tool_result", 2_000, 2_500, 500, 625, 5, 5, true),
            outcome("compaction", 50_000, 20_000, 12_500, 5_000, 40, 12, false),
        ];
        let s = stats(&rows);
        let c = &s.totals.compression;
        assert_eq!(c.requests, 3);
        assert_eq!((c.lossless_requests, c.lossy_requests), (1, 2));
        assert_eq!((c.bytes_before, c.bytes_after), (62_000, 26_500));
        assert_eq!(c.bytes_saved, 36_000, "6000 + 0 (grew) + 30000");
        assert_eq!(c.estimated_tokens_saved, 9_000, "1500 + 0 + 7500");
        assert_eq!(c.messages_removed, 28);
        assert_eq!(c.elapsed_us_total, 900);
        assert_eq!(
            s.compression_strategies,
            [
                StrategyStats {
                    strategy: "tool_result".into(),
                    requests: 2,
                    bytes_saved: 6_000,
                    estimated_tokens_saved: 1_500
                },
                StrategyStats {
                    strategy: "compaction".into(),
                    requests: 1,
                    bytes_saved: 30_000,
                    estimated_tokens_saved: 7_500
                }
            ]
        );
    }

    // Refutes summary spend that counts a reused summary's stale usage, hides a
    // failed call's tokens, or reports an unpriced model as free.
    #[test]
    fn summary_spend_counts_only_calls_that_reached_the_model() {
        let summary = |status: &str, extra: Value| {
            let mut s = json!({"model": "haiku", "status": status, "latency_ms": 900});
            s.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            with(json!({ "summary": s }))
        };
        let rows = [
            summary(
                "completed",
                json!({
                    "input_tokens": 8_000, "output_tokens": 600,
                    "cache_read_tokens": 5_000, "cache_write_tokens": 100,
                    "cost_microdollars": 1_200
                }),
            ),
            summary(
                "completed",
                json!({"input_tokens": 100, "output_tokens": 10}),
            ),
            summary("failed", json!({"input_tokens": 50})),
            summary(
                "cached",
                json!({
                    "input_tokens": 8_000, "output_tokens": 600, "cost_microdollars": 1_200
                }),
            ),
            summary("skipped", json!({})),
        ];
        let s = stats(&rows).totals.summary;
        assert_eq!(
            (s.requests, s.completed, s.failed, s.cached, s.skipped),
            (5, 2, 1, 1, 1)
        );
        assert_eq!(s.calls, 3);
        assert_eq!((s.input_tokens, s.output_tokens), (8_150, 610));
        assert_eq!((s.cache_read_tokens, s.cache_write_tokens), (5_000, 100));
        assert_eq!(s.cost.estimated_microdollars, Some(1_200));
        assert_eq!((s.cost.priced, s.cost.unpriced), (1, 2));
        assert_eq!(s.latency_ms.samples, 2, "completed calls only");
    }

    // Refutes first-token times invented for responses that never streamed,
    // failed requests leaking into the percentiles, and a missing duration
    // counted as zero.
    #[test]
    fn latency_covers_completed_rows_that_measured_it() {
        let streamed = |d: i64, ttfb: i64, ttft: i64| {
            row(json!({"duration_ms": d, "ttfb_ms": ttfb, "ttft_ms": ttft}))
        };
        let rows = [
            streamed(100, 20, 50),
            streamed(200, 30, 150),
            row(json!({"duration_ms": 300, "ttfb_ms": 300})),
            row(json!({"duration_ms": 400})),
            row(json!({"status": "failed", "duration_ms": 9_000, "ttfb_ms": 9_000, "ttft_ms": 1})),
            row(json!({})),
            row(json!({
                "duration_ms": 5, "optimization": {"delivery": "response_cache", "cache": "hit"}
            })),
            row(json!({
                "duration_ms": 7, "optimization": {"delivery": "response_cache", "cache": "hit"}
            })),
        ];
        let s = stats(&rows);
        let t = &s.totals;
        assert_eq!(t.latency_ms.samples, 6);
        assert_eq!((t.ttfb_ms.samples, t.ttfb_ms.p50), (3, Some(30)));
        assert_eq!(
            (t.ttft_ms.samples, t.ttft_ms.p50, t.ttft_ms.p95),
            (2, Some(50), Some(150))
        );
        let by = &s.latency_by_delivery;
        assert_eq!((by.upstream.samples, by.upstream.p50), (4, Some(200)));
        assert_eq!(by.upstream.p95, Some(400));
        assert_eq!(
            (by.response_cache.samples, by.response_cache.p50),
            (2, Some(5))
        );
        assert_eq!(by.deduplicated, Percentiles::default());
    }

    // Refutes an accumulator shared across groups, a limit that drops the
    // count of what it hides, and sessions keyed by anything but the reference.
    #[test]
    fn groups_are_ranked_bounded_and_isolated() {
        let mut rows = Vec::new();
        for (model, n) in [("a", 5), ("b", 3), ("c", 3), ("d", 1), ("e", 1)] {
            for _ in 0..n {
                rows.push(row(json!({"model": model})));
            }
        }
        rows.push(row(json!({
            "model": "b", "optimization": {"delivery": "response_cache", "cache": "hit"}
        })));
        rows.push(row(
            json!({"model": "a", "session_ref": "s1", "ttft_ms": 100}),
        ));
        rows.push(row(
            json!({"model": "a", "session_ref": "s1", "ttft_ms": 300}),
        ));
        rows.push(row(json!({"model": "a", "session_ref": "s2"})));

        let s = summarize(&rows, 100, false, 3);
        let models: Vec<(&str, u64)> = s
            .by_model
            .items
            .iter()
            .map(|g| (g.key.as_str(), g.stats.requests))
            .collect();
        assert_eq!(models, [("a", 8), ("b", 4), ("c", 3)]);
        assert_eq!((s.by_model.total, s.by_model.omitted), (5, 2));
        assert_eq!(s.by_model.items[0].stats.cache.hits, 0);
        assert_eq!(
            s.by_model.items[1].stats.cache.hits, 1,
            "only b hit the cache"
        );

        let sessions = &s.by_session;
        assert_eq!((sessions.total, sessions.omitted), (2, 0));
        // 13 plain rows from the loop plus the cached `b` row carry no reference.
        assert_eq!(sessions.unassigned_requests, 14);
        assert_eq!(sessions.items[0].key, "s1");
        assert_eq!(sessions.items[0].stats.requests, 2);
        assert_eq!(sessions.items[0].stats.ttft_ms.p50, Some(100));
        assert_eq!(sessions.items[1].stats.ttft_ms, Percentiles::default());
    }

    // Refutes divisions by zero and zeros standing in for "nothing measured".
    #[test]
    fn an_empty_or_plain_window_reports_unknown_not_zero() {
        let empty = summarize(&[], 50, true, 10);
        assert_eq!(
            empty.window,
            Window {
                requests: 0,
                limit: 50,
                truncated: true,
                since_ms: None,
                until_ms: None
            }
        );
        let t = &empty.totals;
        assert_eq!(
            (
                t.cache.hit_rate,
                t.dedup.follower_rate,
                t.provider.cached_input_share
            ),
            (None, None, None)
        );
        assert_eq!(t.provider.cost.estimated_microdollars, None);
        assert_eq!(t.latency_ms, Percentiles::default());
        assert_eq!((empty.by_model.total, empty.by_session.total), (0, 0));

        let plain = stats(&[
            row(json!({"started_at_ms": 5_000})),
            row(json!({"started_at_ms": 2_000})),
        ]);
        assert_eq!(
            (plain.window.since_ms, plain.window.until_ms),
            (Some(2_000), Some(5_000))
        );
        assert_eq!(plain.totals.cache.hit_rate, None, "no lookups, no rate");
        assert_eq!(
            plain.totals.delivery.upstream, 2,
            "no report means upstream"
        );
    }

    // The console reads these keys; renaming one must fail here first.
    #[test]
    fn the_wire_shape_is_what_the_console_reads() {
        let rows = [with(json!({"delivery": "response_cache", "cache": "hit"}))];
        let v = serde_json::to_value(stats(&rows)).unwrap();
        assert_eq!(v["source"], "gateway_requests");
        assert_eq!(v["window"]["requests"], 1);
        assert_eq!(v["totals"]["delivery"]["response_cache"], 1);
        assert_eq!(v["totals"]["cache"]["hit_rate"], 1.0);
        assert!(v["totals"]["ttft_ms"]["p50"].is_null());
        assert_eq!(v["totals"]["provider"]["cost"]["currency"], "USD");
        assert_eq!(v["by_model"]["items"][0]["key"], "m");
        assert_eq!(v["by_model"]["items"][0]["requests"], 1);
        assert_eq!(v["by_session"]["unassigned_requests"], 1);
    }

    // The console reads the round-two sections by these keys, and an empty window
    // must show unknown as `null`, never as a zero that looks measured.
    #[test]
    fn the_warm_up_shadow_and_body_sections_have_the_shape_the_console_reads() {
        let empty = serde_json::to_value(summarize(&[], 10, false, 10)).unwrap();
        assert_eq!(empty["warmup"]["requests"], 0);
        assert_eq!(empty["warmup"]["comparison"]["large_input_tokens"], 30_000);
        assert!(empty["warmup"]["wait_ms"]["p50"].is_null());
        let followers = &empty["warmup"]["comparison"]["followers"];
        assert!(followers["avg_cache_write_tokens"].is_null());
        assert!(followers["written_share"].is_null());
        assert_eq!(empty["shadow_compression"]["by_class"], json!([]));
        assert!(empty["shadow_compression"]["estimated_removal_share"].is_null());
        assert_eq!(empty["request_bodies"]["encoded"], 0);
        assert!(empty["request_bodies"]["wire_ratio"].is_null());
        assert_eq!(empty["totals"]["compression"]["duplicate_results"], 0);

        let classes = json!({"by_class": [
            {"class": "log", "results": 2, "bytes_before": 800, "bytes_after": 400}
        ]});
        let rows = [
            with(json!({"warmup": "follower", "warmup_wait_ms": 40})),
            with(json!({"compression": fixtures::outcome(
                (1_000, 600),
                (250, 150),
                json!({"applied": false, "by_class": classes["by_class"]}),
            )})),
            with(json!({
                "request_encoding": "gzip",
                "request_wire_bytes": 10,
                "request_decoded_bytes": 40
            })),
        ];
        let v = serde_json::to_value(stats(&rows)).unwrap();
        assert_eq!(v["warmup"]["followers"], 1);
        assert_eq!(v["warmup"]["wait_ms"]["p50"], 40);
        assert_eq!(
            v["shadow_compression"]["estimated_tokens_would_remove"],
            100
        );
        assert_eq!(v["shadow_compression"]["by_class"][0]["class"], "log");
        assert_eq!(
            v["shadow_compression"]["by_class"][0]["bytes_would_remove"],
            400
        );
        assert_eq!(
            v["totals"]["compression"]["requests"], 0,
            "shadow is not applied"
        );
        assert_eq!(v["request_bodies"]["by_encoding"][0]["label"], "gzip");
        assert_eq!(v["request_bodies"]["wire_ratio"], 0.25);
    }
}
