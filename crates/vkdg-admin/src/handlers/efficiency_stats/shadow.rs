//! Shadow compression: what compression would have removed from requests the
//! gateway sent unchanged.
//!
//! Every figure here describes a request that was **not** compressed. Bytes are
//! counted, tokens are the compressor's estimate, nothing was applied and no
//! dollar saving is derived. Compression that was applied stays in the rollups'
//! [`CompressionStats`](super::CompressionStats), apart from these figures.

use super::{clip, count, rate};
use crate::handlers::requests::RequestRecord;
use serde::Serialize;
use std::collections::HashMap;

/// The tool results of one class across the measured requests.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ClassStats {
    /// `log`, `test_output`, `source_code`, `json`, `diff`, `error`, `text` or `other`.
    pub class: String,
    pub results: u64,
    /// Bytes of these results before compression.
    pub bytes_before: u64,
    /// Bytes compression would have removed from them. An estimate; not applied.
    pub bytes_would_remove: u64,
    /// This class's share of the bytes of every class measured: what the tool
    /// results are made of. `null` when no bytes were measured.
    pub share_of_bytes: Option<f64>,
    /// `bytes_would_remove / bytes_before`: how much of this class could go.
    /// `null` for a class that has no bytes.
    pub removable_share: Option<f64>,
}

/// Compression measured on requests that were sent unchanged.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ShadowStats {
    /// Requests whose compression outcome is a measurement, not an application.
    pub requests: u64,
    /// The compressor's estimate of those requests' input.
    pub estimated_tokens_before: u64,
    /// Estimated tokens that would have been removed: the sum of each request's
    /// reduction (a request that would have grown counts as `0`).
    pub estimated_tokens_would_remove: u64,
    /// `estimated_tokens_would_remove / estimated_tokens_before`: the share of the
    /// measured requests' estimated input. `null` when nothing was measured.
    pub estimated_removal_share: Option<f64>,
    pub bytes_before: u64,
    pub bytes_would_remove: u64,
    /// Tool results byte-identical to an earlier one in the same conversation.
    pub duplicate_results: u64,
    pub duplicate_bytes: u64,
    /// What the tool results are made of, most bytes first and equal sizes in
    /// class order; at most the caller's limit.
    pub by_class: Vec<ClassStats>,
    /// Classes not listed because of the limit.
    pub classes_omitted: u64,
    /// Measured requests that carried no per-class breakdown.
    pub unclassified_requests: u64,
}

#[derive(Default)]
struct ClassAcc {
    results: u64,
    before: u64,
    removed: u64,
}

/// Running totals of the shadow measurements over the window's rows.
#[derive(Default)]
pub(super) struct ShadowAcc {
    requests: u64,
    tokens_before: u64,
    tokens_removed: u64,
    bytes_before: u64,
    bytes_removed: u64,
    duplicate_results: u64,
    duplicate_bytes: u64,
    classes: HashMap<String, ClassAcc>,
    unclassified: u64,
}

impl ShadowAcc {
    pub(super) fn add(&mut self, r: &RequestRecord) {
        let Some(c) = r
            .optimization
            .as_ref()
            .and_then(|o| o.compression.as_ref())
            .filter(|c| !c.applied)
        else {
            return;
        };
        self.requests += 1;
        let (before, after) = (
            u64::from(c.estimated_tokens_before),
            u64::from(c.estimated_tokens_after),
        );
        self.tokens_before = self.tokens_before.saturating_add(before);
        self.tokens_removed = self
            .tokens_removed
            .saturating_add(before.saturating_sub(after));
        self.bytes_before = self.bytes_before.saturating_add(c.input_bytes_before);
        self.bytes_removed = self
            .bytes_removed
            .saturating_add(c.input_bytes_before.saturating_sub(c.input_bytes_after));
        self.duplicate_results = self
            .duplicate_results
            .saturating_add(u64::from(c.duplicate_results));
        self.duplicate_bytes = self.duplicate_bytes.saturating_add(c.duplicate_bytes);
        if c.by_class.is_empty() {
            self.unclassified += 1;
        }
        for entry in &c.by_class {
            let class = self.classes.entry(clip(&entry.class)).or_default();
            class.results = class.results.saturating_add(u64::from(entry.results));
            class.before = class.before.saturating_add(entry.bytes_before);
            class.removed = class
                .removed
                .saturating_add(entry.bytes_before.saturating_sub(entry.bytes_after));
        }
    }

    /// `limit` bounds the class table; the shares are always over every class.
    pub(super) fn finish(self, limit: usize) -> ShadowStats {
        let total = self.classes.len();
        let mix = self
            .classes
            .values()
            .fold(0_u64, |sum, class| sum.saturating_add(class.before));
        let mut ranked: Vec<(String, ClassAcc)> = self.classes.into_iter().collect();
        ranked
            .sort_unstable_by(|(ka, a), (kb, b)| b.before.cmp(&a.before).then_with(|| ka.cmp(kb)));
        ranked.truncate(limit);
        let omitted = count(total - ranked.len());
        ShadowStats {
            requests: self.requests,
            estimated_tokens_before: self.tokens_before,
            estimated_tokens_would_remove: self.tokens_removed,
            estimated_removal_share: rate(self.tokens_removed, self.tokens_before),
            bytes_before: self.bytes_before,
            bytes_would_remove: self.bytes_removed,
            duplicate_results: self.duplicate_results,
            duplicate_bytes: self.duplicate_bytes,
            by_class: ranked
                .into_iter()
                .map(|(class, acc)| ClassStats {
                    class,
                    results: acc.results,
                    bytes_before: acc.before,
                    bytes_would_remove: acc.removed,
                    share_of_bytes: rate(acc.before, mix),
                    removable_share: rate(acc.removed, acc.before),
                })
                .collect(),
            classes_omitted: omitted,
            unclassified_requests: self.unclassified,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handlers::efficiency_stats::fixtures::{outcome, stats, with};
    use crate::handlers::efficiency_stats::summarize;
    use serde_json::{json, Value};

    fn shadow(bytes: (u64, u64), tokens: (u32, u32), extra: Value) -> RequestRecord {
        let mut fields = json!({"applied": false});
        if let (Some(fields), Value::Object(extra)) = (fields.as_object_mut(), extra) {
            fields.extend(extra);
        }
        with(json!({"compression": outcome(bytes, tokens, fields)}))
    }

    fn classes(entries: &[(&str, u32, u64, u64)]) -> Value {
        let by_class: Vec<Value> = entries
            .iter()
            .map(|(class, results, before, after)| {
                json!({
                    "class": class, "results": results,
                    "bytes_before": before, "bytes_after": after
                })
            })
            .collect();
        json!({ "by_class": by_class })
    }

    // Plausible wrong impl refuted: a request that was sent unchanged counted as
    // compression that happened (inflating the applied savings), or a row written
    // before shadow mode existed (no `applied` key) read as a measurement and so
    // dropped from the applied figures.
    #[test]
    fn shadow_measurements_stay_out_of_the_applied_figures() {
        let rows = [
            with(json!({"compression": outcome(
                (10_000, 4_000), (2_500, 1_000), json!({"applied": true})
            )})),
            with(json!({"compression": outcome((2_000, 1_000), (500, 250), json!({}))})),
            shadow((80_000, 40_000), (20_000, 10_000), json!({})),
        ];

        let s = stats(&rows);
        let applied = &s.totals.compression;
        assert_eq!(applied.requests, 2, "the explicit and the legacy row");
        assert_eq!(applied.bytes_saved, 7_000);
        assert_eq!(applied.estimated_tokens_saved, 1_750);
        assert_eq!(s.compression_strategies.len(), 1);
        assert_eq!(s.compression_strategies[0].requests, 2);
        assert_eq!(s.compression_strategies[0].bytes_saved, 7_000);

        let would = &s.shadow_compression;
        assert_eq!(would.requests, 1);
        assert_eq!(would.estimated_tokens_before, 20_000);
        assert_eq!(would.estimated_tokens_would_remove, 10_000);
        assert_eq!(would.estimated_removal_share, Some(0.5));
        assert_eq!(would.bytes_would_remove, 40_000);
    }

    // Plausible wrong impl refuted: a saving netted across requests (a request
    // that would have grown must not cancel another's reduction), the share taken
    // over a different base than the measured requests' own estimated input, and
    // duplicates dropped or counted once.
    #[test]
    fn shadow_totals_sum_each_requests_reduction_and_duplicates() {
        let rows = [
            shadow(
                (30_000, 20_000),
                (10_000, 7_500),
                json!({"duplicate_results": 2, "duplicate_bytes": 5_000}),
            ),
            shadow(
                (90_000, 60_000),
                (30_000, 20_000),
                json!({"duplicate_results": 1, "duplicate_bytes": 1_000}),
            ),
            shadow((1_000, 1_500), (250, 375), json!({})),
        ];

        let w = stats(&rows).shadow_compression;
        assert_eq!(w.requests, 3);
        assert_eq!(w.estimated_tokens_before, 40_250);
        assert_eq!(w.estimated_tokens_would_remove, 12_500, "2500 + 10000 + 0");
        assert_eq!(w.estimated_removal_share, Some(12_500.0 / 40_250.0));
        assert_eq!((w.bytes_before, w.bytes_would_remove), (121_000, 40_000));
        assert_eq!((w.duplicate_results, w.duplicate_bytes), (3, 6_000));
    }

    // Plausible wrong impl refuted: classes of different requests kept apart or
    // summed wrongly, the mix share taken per class instead of over all classes,
    // applied rows leaking into the measurement table, and a request with no
    // breakdown hidden instead of counted.
    #[test]
    fn the_class_table_sums_requests_and_ranks_the_mix_by_bytes() {
        let mut applied_extra = classes(&[("text", 9, 999_999, 1)]);
        applied_extra["applied"] = json!(true);
        let applied = with(json!({"compression": outcome(
            (1_000, 500), (250, 125), applied_extra
        )}));
        let rows = [
            shadow(
                (20_000, 12_000),
                (5_000, 3_000),
                classes(&[("log", 3, 8_000, 5_000), ("json", 1, 4_000, 4_000)]),
            ),
            shadow(
                (10_000, 7_000),
                (2_500, 1_750),
                classes(&[("log", 1, 4_000, 1_000)]),
            ),
            shadow((1_000, 900), (250, 225), json!({})),
            applied,
        ];

        let w = stats(&rows).shadow_compression;
        assert_eq!(
            w.by_class,
            [
                ClassStats {
                    class: "log".into(),
                    results: 4,
                    bytes_before: 12_000,
                    bytes_would_remove: 6_000,
                    share_of_bytes: Some(0.75),
                    removable_share: Some(0.5),
                },
                ClassStats {
                    class: "json".into(),
                    results: 1,
                    bytes_before: 4_000,
                    bytes_would_remove: 0,
                    share_of_bytes: Some(0.25),
                    removable_share: Some(0.0),
                },
            ]
        );
        assert_eq!(w.classes_omitted, 0);
        assert_eq!(w.unclassified_requests, 1, "the request with no breakdown");
    }

    // Plausible wrong impl refuted: an unbounded table, a limit that hides what
    // it cut, shares recomputed over the listed classes only (the one that is
    // left would read 100%), and a label from the history echoed at any length.
    #[test]
    fn the_class_table_is_bounded_and_says_what_it_leaves_out() {
        let long = "x".repeat(200);
        let rows = [
            shadow(
                (20_000, 12_000),
                (5_000, 3_000),
                classes(&[("log", 3, 12_000, 6_000), ("json", 1, 4_000, 4_000)]),
            ),
            shadow((100, 100), (25, 25), classes(&[(long.as_str(), 1, 0, 0)])),
        ];

        let all = summarize(&rows, 100, false, 10).shadow_compression;
        assert_eq!(all.by_class.len(), 3);
        assert_eq!(
            all.by_class[2].class,
            "x".repeat(64),
            "clipped, still bounded"
        );
        assert_eq!(all.by_class[2].removable_share, None, "a class of no bytes");

        let top = summarize(&rows, 100, false, 1).shadow_compression;
        assert_eq!(top.by_class.len(), 1);
        assert_eq!(top.classes_omitted, 2);
        assert_eq!(top.by_class[0].class, "log");
        assert_eq!(
            top.by_class[0].share_of_bytes,
            Some(0.75),
            "still a share of all the classes, not of the one listed"
        );
    }

    // Plausible wrong impl refuted: zeros standing in for "nothing measured",
    // which would read as a measured request set that could lose nothing.
    #[test]
    fn nothing_measured_reports_unknown_and_an_empty_table() {
        let applied_only = [with(json!({"compression": outcome(
            (10_000, 4_000), (2_500, 1_000), json!({"applied": true})
        )}))];

        for rows in [&[][..], &applied_only[..]] {
            let w = stats(rows).shadow_compression;
            assert_eq!(w.requests, 0);
            assert_eq!(w.estimated_removal_share, None);
            assert_eq!(w.by_class, Vec::<ClassStats>::new());
            assert_eq!((w.classes_omitted, w.unclassified_requests), (0, 0));
        }
    }
}
