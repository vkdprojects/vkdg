//! Cache diagnostics: why requests wrote to the provider's prompt cache, and with which
//! lifetimes.
//!
//! A diagnostic exists only for an upstream-served request that wrote cache tokens, and is set
//! when its response settles. So a row that wrote cache tokens and carries none predates
//! diagnostics: it is `unknown`, left out of every figure here and never listed under a reason.
//! Replayed rows are not upstream requests and appear nowhere.
//!
//! A reason is what the gateway's own history of the conversation shows (see
//! `vkdg_core::efficiency::cache_reason`), never a proven cause; a long gap, for one, makes
//! expiry possible and nothing more. Lifetimes are the provider's own figures: written tokens it
//! gave no lifetime for are counted as `unspecified`, never assigned to a lifetime. No dollar
//! figure is derived from any of this.

use super::{clip, Percentiles};
use crate::handlers::requests::RequestRecord;
use serde::Serialize;
use std::collections::HashMap;
use vkdg_core::efficiency::{CacheDiagnostic, LARGE_CACHE_WRITE_TOKENS};

/// Tokens written to the provider's cache, by lifetime.
// The console reads these names, which share a prefix.
#[allow(clippy::struct_field_names)]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct CacheWriteTotals {
    /// Every token written: the three figures below added up.
    pub cache_write_tokens: u64,
    /// Written with the five-minute lifetime, as the provider reported.
    pub cache_write_5m_tokens: u64,
    /// Written with the one-hour lifetime, as the provider reported.
    pub cache_write_1h_tokens: u64,
    /// Written without a lifetime from the provider (billed at the five-minute rate).
    pub cache_write_unspecified_tokens: u64,
}

impl CacheWriteTotals {
    fn add(&mut self, d: &CacheDiagnostic) {
        let five = d.cache_write_5m_tokens.unwrap_or(0);
        let hour = d.cache_write_1h_tokens.unwrap_or(0);
        let unspecified = d.cache_write_unspecified_tokens.unwrap_or(0);
        self.cache_write_5m_tokens = self.cache_write_5m_tokens.saturating_add(five);
        self.cache_write_1h_tokens = self.cache_write_1h_tokens.saturating_add(hour);
        self.cache_write_unspecified_tokens = self
            .cache_write_unspecified_tokens
            .saturating_add(unspecified);
        self.cache_write_tokens = self
            .cache_write_tokens
            .saturating_add(five)
            .saturating_add(hour)
            .saturating_add(unspecified);
    }
}

/// Every write of the diagnosed rows.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct CacheWrites {
    #[serde(flatten)]
    pub tokens: CacheWriteTotals,
    /// Rows whose provider reported a five-minute or one-hour figure.
    pub requests_with_ttl_split: u64,
    /// Rows with no such figure: their whole write is `cache_write_unspecified_tokens`.
    pub requests_without_ttl_split: u64,
}

/// The rows that gave one reason.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CacheReasonStats {
    pub reason: String,
    pub requests: u64,
    /// Of those, rows that wrote at least `large_write_tokens`.
    pub large_writes: u64,
    #[serde(flatten)]
    pub tokens: CacheWriteTotals,
    /// Median of the gaps since the previous request, over the rows that have one.
    pub median_gap_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CacheDiagnosticStats {
    /// Upstream-served rows that carry a diagnostic.
    pub requests: u64,
    /// Upstream-served rows that wrote cache tokens and carry none: written before diagnostics.
    pub unknown: u64,
    /// A write of at least this many tokens counts as large.
    pub large_write_tokens: u64,
    pub large_writes: u64,
    pub writes: CacheWrites,
    /// Time from the previous request of the conversation to this one, over the rows that
    /// have a previous request.
    pub gap_ms: Percentiles,
    /// Every reason in the window, most requests first and equal counts in reason order.
    pub reasons: Vec<CacheReasonStats>,
}

#[derive(Default)]
struct ReasonAcc {
    requests: u64,
    large_writes: u64,
    tokens: CacheWriteTotals,
    gaps: Vec<i64>,
}

/// Running totals of the diagnostic figures over the window's rows.
#[derive(Default)]
pub(super) struct CacheAcc {
    requests: u64,
    unknown: u64,
    large_writes: u64,
    writes: CacheWrites,
    gaps: Vec<i64>,
    reasons: HashMap<String, ReasonAcc>,
}

impl CacheAcc {
    pub(super) fn add(&mut self, r: &RequestRecord) {
        // A replay's body repeats an earlier call's usage: it wrote nothing of its own.
        if r.replayed() {
            return;
        }
        let Some(d) = r
            .optimization
            .as_ref()
            .and_then(|report| report.provider_cache.as_ref())
        else {
            if r.cache_write_tokens.is_some_and(|tokens| tokens > 0) {
                self.unknown += 1;
            }
            return;
        };
        self.requests += 1;
        self.large_writes += u64::from(d.large_write);
        self.writes.tokens.add(d);
        if d.cache_write_5m_tokens.is_some() || d.cache_write_1h_tokens.is_some() {
            self.writes.requests_with_ttl_split += 1;
        } else {
            self.writes.requests_without_ttl_split += 1;
        }
        self.gaps.extend(d.previous_gap_ms);
        let reason = self.reasons.entry(clip(&d.reason)).or_default();
        reason.requests += 1;
        reason.large_writes += u64::from(d.large_write);
        reason.tokens.add(d);
        reason.gaps.extend(d.previous_gap_ms);
    }

    pub(super) fn finish(self) -> CacheDiagnosticStats {
        let mut reasons: Vec<CacheReasonStats> = self
            .reasons
            .into_iter()
            .map(|(reason, acc)| CacheReasonStats {
                reason,
                requests: acc.requests,
                large_writes: acc.large_writes,
                tokens: acc.tokens,
                median_gap_ms: Percentiles::of(acc.gaps).p50,
            })
            .collect();
        reasons.sort_unstable_by(|a, b| {
            b.requests
                .cmp(&a.requests)
                .then_with(|| a.reason.cmp(&b.reason))
        });
        CacheDiagnosticStats {
            requests: self.requests,
            unknown: self.unknown,
            large_write_tokens: LARGE_CACHE_WRITE_TOKENS,
            large_writes: self.large_writes,
            writes: self.writes,
            gap_ms: Percentiles::of(self.gaps),
            reasons,
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::handlers::efficiency_stats::fixtures::{row, stats, with};
    use serde_json::{json, Value};

    /// A report whose request wrote to the provider's cache.
    fn diagnosed(reason: &str, gap: Option<i64>, tokens: (Option<u64>, Option<u64>, u64)) -> Value {
        let (five, hour, unspecified) = tokens;
        let large = five.unwrap_or(0) + hour.unwrap_or(0) + unspecified >= 100_000;
        json!({"provider_cache": {
            "previous_gap_ms": gap, "connection_changed": null,
            "message_count_delta": null, "input_tokens_delta": null,
            "reason": reason, "large_write": large,
            "cache_write_5m_tokens": five, "cache_write_1h_tokens": hour,
            "cache_write_unspecified_tokens": unspecified
        }})
    }

    // Refutes figures that count what was never diagnosed: an old row that wrote cache but
    // has no diagnostic is `unknown` (not listed under a reason, not in the totals), a row that
    // wrote nothing is not unknown, and a replay is nowhere. Lifetimes are the provider's own
    // figures, and what it gave no lifetime for stays unspecified. Expectations are summed by
    // hand from the rows below.
    #[test]
    fn counts_reasons_lifetimes_and_unknown_rows_from_the_rows_that_wrote() {
        let rows = [
            // 150K written with a split, after an idle gap.
            with(diagnosed(
                "compatible_with_expiry",
                Some(400_000),
                (Some(50_000), Some(100_000), 0),
            )),
            // 200K written, no split reported: all unspecified.
            with(diagnosed(
                "compatible_with_expiry",
                Some(500_000),
                (None, None, 200_000),
            )),
            // 8K of new content.
            with(diagnosed(
                "new_content",
                Some(30_000),
                (Some(8_000), None, 0),
            )),
            // The first request of a conversation: no gap.
            with(diagnosed("first_observation", None, (None, None, 30_000))),
            // Written before diagnostics existed.
            row(json!({"cache_write_tokens": 90_000})),
            with(json!({"cache": "miss"})),
            // Wrote nothing: not a diagnosis, and not unknown either.
            row(json!({"input_tokens": 100, "cache_read_tokens": 80})),
            // A replay.
            with(json!({
                "delivery": "deduplicated",
                "provider_cache": diagnosed("first_observation", None, (None, None, 1))["provider_cache"]
            })),
        ];
        let s = stats(&rows).cache_diagnostics;
        assert_eq!((s.requests, s.unknown), (4, 1));
        assert_eq!((s.large_write_tokens, s.large_writes), (100_000, 2));

        let w = &s.writes;
        assert_eq!(
            w.tokens.cache_write_tokens,
            150_000 + 200_000 + 8_000 + 30_000
        );
        assert_eq!(w.tokens.cache_write_5m_tokens, 58_000);
        assert_eq!(w.tokens.cache_write_1h_tokens, 100_000);
        assert_eq!(w.tokens.cache_write_unspecified_tokens, 230_000);
        assert_eq!(
            (w.requests_with_ttl_split, w.requests_without_ttl_split),
            (2, 2)
        );
        assert_eq!(
            (s.gap_ms.samples, s.gap_ms.p50),
            (3, Some(400_000)),
            "the first observation has no gap, and is not a zero"
        );

        let reasons: Vec<(&str, u64, u64)> = s
            .reasons
            .iter()
            .map(|r| (r.reason.as_str(), r.requests, r.large_writes))
            .collect();
        assert_eq!(
            reasons,
            [
                ("compatible_with_expiry", 2, 2),
                ("first_observation", 1, 0),
                ("new_content", 1, 0)
            ],
            "most requests first, ties by reason"
        );
        let expiry = &s.reasons[0];
        assert_eq!(expiry.tokens.cache_write_tokens, 350_000);
        assert_eq!(expiry.tokens.cache_write_unspecified_tokens, 200_000);
        assert_eq!(expiry.median_gap_ms, Some(400_000));
        assert_eq!(
            s.reasons[1].median_gap_ms, None,
            "no gap is unknown, not zero"
        );
    }

    // Refutes a section that is missing, renamed or zero-filled when nothing was diagnosed:
    // the console reads these keys, and unknown must show as null.
    #[test]
    fn the_wire_shape_is_what_the_console_reads_and_an_empty_window_is_unknown() {
        let v = serde_json::to_value(stats(&[]).cache_diagnostics).unwrap();
        assert_eq!(v["requests"], 0);
        assert_eq!(v["unknown"], 0);
        assert_eq!(v["large_write_tokens"], 100_000);
        assert_eq!(v["reasons"], json!([]));
        assert!(v["gap_ms"]["p50"].is_null());
        for key in [
            "cache_write_tokens",
            "cache_write_5m_tokens",
            "cache_write_1h_tokens",
            "cache_write_unspecified_tokens",
            "requests_with_ttl_split",
            "requests_without_ttl_split",
        ] {
            assert_eq!(v["writes"][key], 0, "{key}");
        }

        let rows = [with(diagnosed(
            "account_changed",
            Some(1_000),
            (Some(5), Some(6), 7),
        ))];
        let v = serde_json::to_value(stats(&rows).cache_diagnostics).unwrap();
        let reason = &v["reasons"][0];
        assert_eq!(reason["reason"], "account_changed");
        assert_eq!(reason["requests"], 1);
        assert_eq!(reason["cache_write_tokens"], 18);
        assert_eq!(reason["cache_write_1h_tokens"], 6);
        assert_eq!(reason["median_gap_ms"], 1_000);
        assert_eq!(v["writes"]["requests_with_ttl_split"], 1);
    }
}
