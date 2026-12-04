//! Prefix warm-up: what the gate did, how long requests waited, and what the
//! provider reported for the requests the gate held beside those it did not.
//!
//! The comparison is measured, not inferred: it averages the cache tokens the
//! provider reported for upstream-served rows. The groups are different requests
//! at different times, so it shows a difference and not its cause, and no dollar
//! figure is derived from it.

use super::{rate, to_i64, Percentiles};
use crate::handlers::requests::RequestRecord;
use serde::Serialize;
use vkdg_core::efficiency::WarmupOutcome;

/// A request with more reported input than this and no warm-up outcome is a large
/// request the gate did not hold: the baseline for the held ones. The history does
/// not record the gate's threshold per row, so the baseline uses its default.
const LARGE_INPUT_TOKENS: u64 = 30_000;

/// What the provider reported, averaged over one group of upstream requests.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct CacheUse {
    /// Upstream requests in the group whose response reported tokens.
    pub requests: u64,
    /// Every figure below is `null`, never `0`, while the group has no request.
    pub avg_input_tokens: Option<f64>,
    pub avg_cache_write_tokens: Option<f64>,
    pub avg_cache_read_tokens: Option<f64>,
    /// `cache_write_tokens / input_tokens` over the whole group: the share of its
    /// input the provider wrote to its prompt cache (input includes cached tokens).
    pub written_share: Option<f64>,
}

/// The provider-reported cache use of held requests beside requests the gate did
/// not hold.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct WarmupComparison {
    /// Reported input above which an ungated request counts as large.
    pub large_input_tokens: u64,
    /// Requests that sent the prefix first.
    pub leaders: CacheUse,
    /// Requests that waited for a leader's response to start.
    pub followers: CacheUse,
    /// Requests over `large_input_tokens` with no warm-up outcome: the gate was off
    /// or never looked at them.
    pub not_gated_large: CacheUse,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct WarmupStats {
    /// Requests that carry a warm-up outcome: the sum of the four counts below.
    pub requests: u64,
    /// First to send a prefix; others waited for it.
    pub leaders: u64,
    /// Waited for a leader's response to start, then proceeded.
    pub followers: u64,
    /// Gave up waiting and proceeded.
    pub timed_out: u64,
    /// The leader failed or was cancelled before responding; proceeded.
    pub leader_failed: u64,
    /// How long requests waited, over every request that recorded a wait (a wait
    /// that timed out included).
    pub wait_ms: Percentiles,
    pub comparison: WarmupComparison,
}

/// `sum / n`, or `None` for an empty group.
#[allow(clippy::cast_precision_loss)] // token sums stay far below 2^52
fn average(sum: u64, n: u64) -> Option<f64> {
    if n == 0 {
        None
    } else {
        Some(sum as f64 / n as f64)
    }
}

/// Running totals of one comparison group.
#[derive(Default)]
struct Usage {
    requests: u64,
    input: u64,
    cache_write: u64,
    cache_read: u64,
}

impl Usage {
    fn add(&mut self, r: &RequestRecord, input: u64) {
        self.requests += 1;
        self.input = self.input.saturating_add(input);
        // An absent count is `0`: the provider reported no cache activity.
        self.cache_write = self
            .cache_write
            .saturating_add(r.cache_write_tokens.unwrap_or(0));
        self.cache_read = self
            .cache_read
            .saturating_add(r.cache_read_tokens.unwrap_or(0));
    }

    fn finish(&self) -> CacheUse {
        CacheUse {
            requests: self.requests,
            avg_input_tokens: average(self.input, self.requests),
            avg_cache_write_tokens: average(self.cache_write, self.requests),
            avg_cache_read_tokens: average(self.cache_read, self.requests),
            written_share: rate(self.cache_write, self.input),
        }
    }
}

/// Running totals of the warm-up figures over the window's rows.
#[derive(Default)]
pub(super) struct WarmupAcc {
    leaders: u64,
    followers: u64,
    timed_out: u64,
    leader_failed: u64,
    waits: Vec<i64>,
    led: Usage,
    followed: Usage,
    ungated_large: Usage,
}

impl WarmupAcc {
    pub(super) fn add(&mut self, r: &RequestRecord) {
        let report = r.optimization.as_ref();
        let outcome = report.and_then(|o| o.warmup);
        match outcome {
            Some(WarmupOutcome::Leader) => self.leaders += 1,
            Some(WarmupOutcome::Follower) => self.followers += 1,
            Some(WarmupOutcome::TimedOut) => self.timed_out += 1,
            Some(WarmupOutcome::LeaderFailed) => self.leader_failed += 1,
            None => {}
        }
        self.waits
            .extend(report.and_then(|o| o.warmup_wait_ms).map(to_i64));
        self.add_usage(r, outcome);
    }

    /// Provider usage of the requests that can be compared: upstream-served rows
    /// whose response reported tokens, the same rows the provider totals use.
    fn add_usage(&mut self, r: &RequestRecord, outcome: Option<WarmupOutcome>) {
        // A replay's body repeats an earlier call's usage frames: none of its own.
        if r.replayed() {
            return;
        }
        let input = r.input_tokens.unwrap_or(0);
        if input.saturating_add(r.output_tokens.unwrap_or(0)) == 0 {
            return;
        }
        let group = match outcome {
            Some(WarmupOutcome::Leader) => &mut self.led,
            Some(WarmupOutcome::Follower) => &mut self.followed,
            // Counted above, but not one of the compared groups.
            Some(WarmupOutcome::TimedOut | WarmupOutcome::LeaderFailed) => return,
            None if input > LARGE_INPUT_TOKENS => &mut self.ungated_large,
            None => return,
        };
        group.add(r, input);
    }

    pub(super) fn finish(self) -> WarmupStats {
        WarmupStats {
            requests: self.leaders + self.followers + self.timed_out + self.leader_failed,
            leaders: self.leaders,
            followers: self.followers,
            timed_out: self.timed_out,
            leader_failed: self.leader_failed,
            wait_ms: Percentiles::of(self.waits),
            comparison: WarmupComparison {
                large_input_tokens: LARGE_INPUT_TOKENS,
                leaders: self.led.finish(),
                followers: self.followed.finish(),
                not_gated_large: self.ungated_large.finish(),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handlers::efficiency_stats::fixtures::{row, stats};
    use serde_json::json;

    // Plausible wrong impl refuted: counting every request as warm-up traffic
    // (rows with no outcome), a wait of 0 invented for requests that never
    // measured one, and a wait percentile that drops the waits that timed out.
    #[test]
    fn outcomes_and_waits_cover_only_the_rows_that_took_part() {
        let mut rows = vec![
            row(json!({})),
            row(json!({"optimization": {"cache": "miss"}})),
        ];
        for _ in 0..2 {
            rows.push(row(json!({"optimization": {"warmup": "leader"}})));
        }
        for wait in [100, 200, 300] {
            rows.push(row(json!({
                "optimization": {"warmup": "follower", "warmup_wait_ms": wait}
            })));
        }
        rows.push(row(json!({
            "optimization": {"warmup": "timed_out", "warmup_wait_ms": 20_000}
        })));
        rows.push(row(json!({"optimization": {"warmup": "leader_failed"}})));

        let w = stats(&rows).warmup;
        assert_eq!(w.requests, 7, "the two plain rows never met the gate");
        assert_eq!(
            (w.leaders, w.followers, w.timed_out, w.leader_failed),
            (2, 3, 1, 1)
        );
        assert_eq!(w.wait_ms.samples, 4, "only rows that measured a wait");
        assert_eq!(w.wait_ms.p50, Some(200));
        assert_eq!(w.wait_ms.p95, Some(20_000), "the timed-out wait is a wait");
    }

    // Plausible wrong impl refuted: zeros standing in for "nothing measured",
    // which would read as a warm-up that wrote nothing, or waited no time.
    #[test]
    fn an_unused_gate_reports_unknown_not_zero() {
        let w = stats(&[row(json!({"input_tokens": 500, "output_tokens": 5}))]).warmup;

        assert_eq!(w.requests, 0);
        assert_eq!(w.wait_ms.samples, 0);
        assert_eq!((w.wait_ms.p50, w.wait_ms.p95), (None, None));
        for group in [
            &w.comparison.leaders,
            &w.comparison.followers,
            &w.comparison.not_gated_large,
        ] {
            assert_eq!(*group, CacheUse::default());
            assert_eq!(group.avg_cache_write_tokens, None);
            assert_eq!(group.written_share, None);
        }
    }

    // Plausible wrong impl refuted: followers and timeouts pooled together, a
    // replay's stored usage counted as provider usage, small or silent requests
    // in the baseline, per-row shares averaged instead of weighted by tokens
    // (0.0083 for the followers, not 0.01), and a missing cache count skipped
    // instead of read as zero (an average write of 2000, not 1000).
    #[test]
    fn the_comparison_averages_provider_reported_cache_tokens_per_group() {
        let tokens = |warmup: Option<&str>, input: u64, write: u64, read: u64| {
            let mut fields = json!({"input_tokens": input, "output_tokens": 50});
            let map = fields.as_object_mut().unwrap();
            if write > 0 {
                map.insert("cache_write_tokens".into(), json!(write));
            }
            if read > 0 {
                map.insert("cache_read_tokens".into(), json!(read));
            }
            if let Some(outcome) = warmup {
                map.insert("optimization".into(), json!({"warmup": outcome}));
            }
            row(fields)
        };
        let rows = [
            tokens(Some("leader"), 100_000, 90_000, 0),
            tokens(Some("leader"), 100_000, 10_000, 80_000),
            tokens(Some("follower"), 120_000, 2_000, 110_000),
            tokens(Some("follower"), 80_000, 0, 0),
            tokens(Some("timed_out"), 90_000, 90_000, 0),
            tokens(Some("leader_failed"), 90_000, 90_000, 0),
            tokens(None, 40_000, 20_000, 0),
            tokens(None, 60_000, 40_000, 20_000),
            tokens(None, 5_000, 5_000, 0),
            row(json!({
                "optimization": {"delivery": "response_cache", "cache": "hit"},
                "input_tokens": 400_000, "output_tokens": 50, "cache_write_tokens": 400_000
            })),
            row(json!({"status": "failed"})),
        ];

        let c = stats(&rows).warmup.comparison;
        assert_eq!(c.leaders.requests, 2);
        assert_eq!(c.leaders.avg_input_tokens, Some(100_000.0));
        assert_eq!(c.leaders.avg_cache_write_tokens, Some(50_000.0));
        assert_eq!(c.leaders.avg_cache_read_tokens, Some(40_000.0));
        assert_eq!(c.leaders.written_share, Some(0.5));

        assert_eq!(c.followers.requests, 2);
        assert_eq!(c.followers.avg_input_tokens, Some(100_000.0));
        assert_eq!(c.followers.avg_cache_write_tokens, Some(1_000.0));
        assert_eq!(c.followers.avg_cache_read_tokens, Some(55_000.0));
        assert_eq!(c.followers.written_share, Some(0.01));

        assert_eq!(c.not_gated_large.requests, 2, "40K and 60K, not the 5K row");
        assert_eq!(c.not_gated_large.avg_input_tokens, Some(50_000.0));
        assert_eq!(c.not_gated_large.avg_cache_write_tokens, Some(30_000.0));
        assert_eq!(c.not_gated_large.avg_cache_read_tokens, Some(10_000.0));
        assert_eq!(c.not_gated_large.written_share, Some(0.6));
    }

    // Plausible wrong impl refuted: a baseline that includes requests of exactly
    // the threshold (off by one) or carries a size other than the one it names.
    #[test]
    fn the_large_request_baseline_starts_above_the_threshold() {
        let rows = [
            row(json!({"input_tokens": 30_000, "output_tokens": 1})),
            row(json!({
                "input_tokens": 30_001, "output_tokens": 1, "cache_write_tokens": 30_001
            })),
        ];

        let c = stats(&rows).warmup.comparison;
        assert_eq!(c.large_input_tokens, 30_000);
        assert_eq!(c.not_gated_large.requests, 1);
        assert_eq!(c.not_gated_large.avg_input_tokens, Some(30_001.0));
        assert_eq!(c.not_gated_large.written_share, Some(1.0));
    }
}
