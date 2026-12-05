//! Input estimates: how close the gateway's prediction of a request's input came to what the
//! provider reported.
//!
//! Only rows that carry both an estimate and a provider-reported count are compared (`paired`).
//! A request that failed, was cancelled, was replayed or whose response reported no input has an
//! estimate and no measurement: it is counted as `unmeasured` and enters no error figure, never
//! as a zero. A row without an estimate (written before estimates existed, or that never reached
//! an upstream attempt) is `unknown` and is left out of everything else. Replayed rows are not
//! upstream requests and appear nowhere.
//!
//! Errors are fractions of the reported count (`0.12` is 12 %), signed as `estimate - reported`:
//! negative means the estimate was too low. Every figure is `null`, never `0`, while nothing was
//! paired. The raw estimate and the logged prediction are compared with the same measurements,
//! so for the calibrated rows the two show whether calibration helped.

use super::{count, to_f64};
use crate::handlers::input_estimates::MIN_SAMPLES;
use crate::handlers::requests::RequestRecord;
use serde::Serialize;
use vkdg_core::efficiency::{ESTIMATE_BYTES_PER_4, ESTIMATE_PROVIDER_CALIBRATED};

/// How far estimates were from what the provider reported, over the paired rows of one method.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct EstimateError {
    /// Paired rows measured; the figures below are over these only.
    pub samples: u64,
    /// Median of `|estimate - reported| / reported`.
    pub median_abs_error: Option<f64>,
    pub p95_abs_error: Option<f64>,
    /// Median of `(estimate - reported) / reported`; negative = under-estimates.
    pub median_signed_error: Option<f64>,
    /// Rows whose estimate was below the reported count.
    pub underestimated: u64,
    /// Rows whose estimate was above the reported count.
    pub overestimated: u64,
}

/// The rows whose estimate was made one way.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct EstimateMethodStats {
    /// Rows that carry an estimate of this method.
    pub requests: u64,
    /// Of those, rows with a provider-reported input count.
    pub paired: u64,
    /// The plain bytes-over-four estimate against the reported count.
    pub raw: EstimateError,
    /// The prediction logged before the request ran against the reported count. Equal to
    /// `raw` for the plain estimate.
    pub predicted: EstimateError,
}

/// `reported / raw` over the paired rows: the factor calibration learns, and how much it varies.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct RatioSpread {
    pub samples: u64,
    pub p05: Option<f64>,
    pub p50: Option<f64>,
    pub p95: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct InputEstimateStats {
    /// Upstream-served rows that carry an estimate.
    pub requests: u64,
    /// Of those, rows with a provider-reported input count: the only rows in any error figure.
    pub paired: u64,
    /// Of those, rows with no count (failed, cancelled, a response without usage).
    pub unmeasured: u64,
    /// Upstream-served rows with no estimate at all.
    pub unknown: u64,
    /// Measurements a (key, connection, model, size band) needs before its estimate is
    /// calibrated.
    pub min_calibration_samples: u32,
    /// Rows whose estimate is the plain `bytes_per_4` one.
    pub fallback: EstimateMethodStats,
    /// Rows whose estimate was calibrated from earlier responses (`provider_calibrated`).
    pub calibrated: EstimateMethodStats,
    pub reported_to_raw: RatioSpread,
}

/// Signed errors of one method's paired rows.
#[derive(Default)]
struct MethodAcc {
    requests: u64,
    raw: Vec<f64>,
    predicted: Vec<f64>,
}

impl MethodAcc {
    fn finish(&self) -> EstimateMethodStats {
        EstimateMethodStats {
            requests: self.requests,
            paired: count(self.raw.len()),
            raw: error_stats(&self.raw),
            predicted: error_stats(&self.predicted),
        }
    }
}

/// Running totals of the estimate figures over the window's rows.
#[derive(Default)]
pub(super) struct EstimateAcc {
    requests: u64,
    unmeasured: u64,
    unknown: u64,
    fallback: MethodAcc,
    calibrated: MethodAcc,
    ratios: Vec<f64>,
}

impl EstimateAcc {
    pub(super) fn add(&mut self, r: &RequestRecord) {
        // A replay's body is an earlier call's: it was never estimated or measured here.
        if r.replayed() {
            return;
        }
        let Some(estimate) = r
            .optimization
            .as_ref()
            .and_then(|report| report.input_estimate.as_ref())
        else {
            self.unknown += 1;
            return;
        };
        let method = match estimate.method.as_str() {
            ESTIMATE_BYTES_PER_4 => &mut self.fallback,
            ESTIMATE_PROVIDER_CALIBRATED => &mut self.calibrated,
            _ => {
                self.unknown += 1;
                return;
            }
        };
        self.requests += 1;
        method.requests += 1;
        let Some(reported) = estimate.reported_tokens.filter(|reported| *reported > 0) else {
            self.unmeasured += 1;
            return;
        };
        method
            .raw
            .push(signed_error(u64::from(estimate.raw_tokens), reported));
        method
            .predicted
            .push(signed_error(u64::from(estimate.tokens), reported));
        if estimate.raw_tokens > 0 {
            self.ratios
                .push(to_f64(reported) / f64::from(estimate.raw_tokens));
        }
    }

    pub(super) fn finish(mut self) -> InputEstimateStats {
        let (fallback, calibrated) = (self.fallback.finish(), self.calibrated.finish());
        self.ratios.sort_unstable_by(f64::total_cmp);
        InputEstimateStats {
            requests: self.requests,
            paired: fallback.paired + calibrated.paired,
            unmeasured: self.unmeasured,
            unknown: self.unknown,
            min_calibration_samples: u32::try_from(MIN_SAMPLES).unwrap_or(u32::MAX),
            fallback,
            calibrated,
            reported_to_raw: RatioSpread {
                samples: count(self.ratios.len()),
                p05: nearest_rank(&self.ratios, 5.0),
                p50: nearest_rank(&self.ratios, 50.0),
                p95: nearest_rank(&self.ratios, 95.0),
            },
        }
    }
}

/// `(estimate - reported) / reported`. `reported` is not zero.
fn signed_error(estimate: u64, reported: u64) -> f64 {
    (to_f64(estimate) - to_f64(reported)) / to_f64(reported)
}

fn error_stats(signed: &[f64]) -> EstimateError {
    let mut ordered = signed.to_vec();
    ordered.sort_unstable_by(f64::total_cmp);
    let mut absolute: Vec<f64> = signed.iter().copied().map(f64::abs).collect();
    absolute.sort_unstable_by(f64::total_cmp);
    EstimateError {
        samples: count(signed.len()),
        median_abs_error: nearest_rank(&absolute, 50.0),
        p95_abs_error: nearest_rank(&absolute, 95.0),
        median_signed_error: nearest_rank(&ordered, 50.0),
        underestimated: count(signed.iter().filter(|error| **error < 0.0).count()),
        overestimated: count(signed.iter().filter(|error| **error > 0.0).count()),
    }
}

/// Ceiling-based percentile of an ascending slice, as [`super::Percentiles`] computes it over
/// whole numbers.
fn nearest_rank(sorted: &[f64], percent: f64) -> Option<f64> {
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss
    )]
    let rank = ((percent / 100.0) * sorted.len() as f64).ceil() as usize;
    sorted
        .get(rank.saturating_sub(1))
        .or_else(|| sorted.last())
        .copied()
}

#[cfg(test)]
mod tests {
    use crate::handlers::efficiency_stats::fixtures::{row, stats, with};
    use serde_json::{json, Value};

    fn near(actual: Option<f64>, expected: f64) -> bool {
        actual.is_some_and(|actual| (actual - expected).abs() < 1e-9)
    }

    /// A row whose report carries an estimate (and, when given, the provider's count).
    fn estimated(method: &str, raw: u32, tokens: u32, reported: Option<u64>) -> Value {
        json!({"input_estimate": {
            "raw_tokens": raw, "tokens": tokens, "method": method,
            "calibration_samples": 0, "reported_tokens": reported, "ratio": null
        }})
    }

    // Refutes figures that count anything but paired rows: an estimate with no measurement,
    // a row with no estimate and a replay must change no error, and a zero must not stand in
    // for "nothing measured". Expected values are worked out by hand from the rows below.
    #[test]
    fn errors_cover_only_paired_rows_and_unmeasured_and_unknown_rows_are_counted_apart() {
        let rows = [
            // Plain estimates against 1,500 reported: -1/3, exact, +1.
            with(estimated("bytes_per_4", 1_000, 1_000, Some(1_500))),
            with(estimated("bytes_per_4", 1_500, 1_500, Some(1_500))),
            with(estimated("bytes_per_4", 3_000, 3_000, Some(1_500))),
            // Calibrated: the raw estimate is 1/3 low, the prediction only 1/30 low.
            with(estimated("provider_calibrated", 1_000, 1_450, Some(1_500))),
            // An estimate whose request never reported input (failed, cancelled).
            with(estimated("bytes_per_4", 800, 800, None)),
            with(estimated("provider_calibrated", 800, 900, None)),
            // No estimate: before estimates existed, or no upstream attempt.
            row(json!({})),
            with(json!({"cache": "miss"})),
            // A replay repeats an earlier call: not an estimate of this request.
            with(json!({
                "delivery": "response_cache",
                "input_estimate": estimated("bytes_per_4", 1, 1, Some(999_999))["input_estimate"]
            })),
        ];
        let s = stats(&rows).input_estimates;
        assert_eq!(
            (s.requests, s.paired, s.unmeasured, s.unknown),
            (6, 4, 2, 2)
        );
        assert_eq!(s.min_calibration_samples, 8);

        let f = &s.fallback;
        assert_eq!((f.requests, f.paired, f.raw.samples), (4, 3, 3));
        assert!(near(f.raw.median_abs_error, 1.0 / 3.0), "{:?}", f.raw);
        assert!(near(f.raw.p95_abs_error, 1.0));
        assert!(near(f.raw.median_signed_error, 0.0));
        assert_eq!((f.raw.underestimated, f.raw.overestimated), (1, 1));
        assert_eq!(
            f.predicted, f.raw,
            "the plain estimate is its own prediction"
        );

        let c = &s.calibrated;
        assert_eq!((c.requests, c.paired), (2, 1));
        assert!(near(c.raw.median_signed_error, -1.0 / 3.0));
        assert!(near(c.predicted.median_signed_error, -1.0 / 30.0));
        assert!(near(c.predicted.median_abs_error, 1.0 / 30.0));
        assert_eq!((c.raw.underestimated, c.predicted.underestimated), (1, 1));

        // reported / raw over the four paired rows: 1.5, 1.0, 0.5, 1.5.
        assert_eq!(s.reported_to_raw.samples, 4);
        assert!(near(s.reported_to_raw.p50, 1.0));
        assert!(near(s.reported_to_raw.p05, 0.5));
        assert!(near(s.reported_to_raw.p95, 1.5));
    }

    // Refutes zeros standing in for "nothing measured": an empty window, and a window of
    // estimates that were never measured, report null figures and zero samples.
    #[test]
    fn nothing_paired_reports_null_not_zero() {
        let rows = [
            with(estimated("bytes_per_4", 800, 800, None)),
            with(estimated("provider_calibrated", 800, 900, Some(0))),
        ];
        let s = stats(&rows).input_estimates;
        assert_eq!((s.requests, s.paired, s.unmeasured), (2, 0, 2));
        for method in [&s.fallback, &s.calibrated] {
            assert_eq!(method.paired, 0);
            assert_eq!(method.raw.samples, 0);
            assert_eq!(method.raw.median_abs_error, None);
            assert_eq!(method.predicted.median_signed_error, None);
        }
        assert_eq!(s.reported_to_raw.p50, None);

        let wire = serde_json::to_value(stats(&[]).input_estimates).unwrap();
        assert_eq!(wire["requests"], 0);
        assert!(wire["fallback"]["raw"]["median_abs_error"].is_null());
        assert!(wire["reported_to_raw"]["p95"].is_null());
        assert_eq!(wire["calibrated"]["predicted"]["underestimated"], 0);
    }
}
