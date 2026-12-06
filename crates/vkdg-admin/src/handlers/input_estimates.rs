//! Calibration of the gateway's input-token estimate against what providers report.
//!
//! The gateway estimates a request's input as `ceil(bytes / 4)` (`estimate_request_tokens`).
//! Providers count tokens their own way, so the estimate drifts by a factor that depends on the
//! content, the model and the overhead the provider adds. For every client key, connection, model
//! and request-size band this module keeps the ratio `reported / estimate` of the last completed
//! responses and predicts the next request's input from their median.
//!
//! What it is, and is not:
//! - A labelled prediction that sits beside the provider's own count. It never rewrites provider
//!   usage, cost, quotas or prices, and never claims to be a tokenization.
//! - Isolated: ratios are never shared across keys (one key must not shape another's figures),
//!   connections or models, whose counts differ.
//! - Size-aware: a ratio learned from a 120K-token context is not applied to a short prompt, where
//!   fixed provider overhead is a larger share. Each size band learns by itself.
//! - Honest while thin: until a scope holds [`MIN_SAMPLES`] measurements, or when they scatter too
//!   widely to agree on a factor, the plain estimate is used and labelled as such.
//! - Bounded: [`WINDOW`] ratios per scope, [`MAX_SCOPES`] scopes (the least recently used one is
//!   dropped), names no longer than 128 bytes. Counts and names only; no prompt content.

use parking_lot::Mutex;
use std::collections::{HashMap, VecDeque};
use vkdg_core::efficiency::{InputEstimate, ESTIMATE_BYTES_PER_4, ESTIMATE_PROVIDER_CALIBRATED};

/// Newest measurements a scope keeps; older ones age out.
pub const WINDOW: usize = 32;
/// Measurements a scope needs before its prediction leaves the plain estimate.
pub const MIN_SAMPLES: usize = 8;
/// Scopes tracked at once; adding one beyond this drops the least recently used.
pub const MAX_SCOPES: usize = 1_024;
/// Longest key, connection or model name (bytes) a scope may carry; a longer one is not tracked.
const MAX_NAME_BYTES: usize = 128;
/// The factor applied to the plain estimate stays within these bounds, whatever was measured.
const MIN_FACTOR: f64 = 0.25;
const MAX_FACTOR: f64 = 4.0;
/// A window whose upper quartile exceeds its lower quartile by more than this factor is too
/// scattered to predict from.
const MAX_SPREAD: f64 = 2.0;
/// Exclusive upper edges, in estimated tokens, of the request-size bands: under 1K, 1K to 4K, 4K
/// to 16K, 16K to 64K, 64K to 256K and 256K or more. Four times wider per step, so a band holds
/// requests where provider overhead is a similar share of the count.
const BAND_EDGES: [u32; 5] = [1_024, 4_096, 16_384, 65_536, 262_144];

/// What a prediction and its measurement are matched on.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Scope {
    key: String,
    connection: String,
    model: String,
    band: usize,
}

impl Scope {
    /// `None` when a name is empty or too long to track.
    fn new(key: &str, connection: &str, model: &str, raw_tokens: u32) -> Option<Self> {
        let tracked = [key, connection, model]
            .iter()
            .all(|name| !name.is_empty() && name.len() <= MAX_NAME_BYTES);
        tracked.then(|| Self {
            key: key.to_owned(),
            connection: connection.to_owned(),
            model: model.to_owned(),
            band: BAND_EDGES
                .iter()
                .take_while(|edge| raw_tokens >= **edge)
                .count(),
        })
    }
}

struct Window {
    /// `reported / estimate` of the newest completed responses, newest last.
    ratios: VecDeque<f64>,
    last_used: u64,
}

#[derive(Default)]
struct State {
    scopes: HashMap<Scope, Window>,
    /// Counts uses, to find the least recently used scope.
    clock: u64,
}

/// Predicts a request's input tokens from what earlier responses reported. See the module docs.
#[derive(Default)]
pub struct InputCalibrator {
    state: Mutex<State>,
}

impl InputCalibrator {
    /// The estimate for a request whose plain estimate is `raw_tokens`, made from the
    /// measurements held now. It carries no measurement of its own: the caller attaches that when
    /// the response ends, so a request is never predicted from its own count.
    pub fn predict(
        &self,
        key: &str,
        connection: &str,
        model: &str,
        raw_tokens: u32,
    ) -> InputEstimate {
        let (samples, ratio) = self.lookup(key, connection, model, raw_tokens);
        let scaled = ratio.map(|ratio| scale(raw_tokens, ratio));
        let method = if scaled.is_some() {
            ESTIMATE_PROVIDER_CALIBRATED
        } else {
            ESTIMATE_BYTES_PER_4
        };
        InputEstimate {
            raw_tokens,
            tokens: scaled.unwrap_or(raw_tokens),
            method: method.to_owned(),
            calibration_samples: u32::try_from(samples).unwrap_or(u32::MAX),
            reported_tokens: None,
            ratio: None,
        }
    }

    /// Learns from one completed response: the provider counted `reported_tokens` input tokens
    /// for a request whose plain estimate was `raw_tokens`. A request with no estimate, or one
    /// that reported nothing, teaches nothing.
    pub fn observe(
        &self,
        key: &str,
        connection: &str,
        model: &str,
        raw_tokens: u32,
        reported_tokens: u64,
    ) {
        if raw_tokens == 0 || reported_tokens == 0 {
            return;
        }
        let Some(scope) = Scope::new(key, connection, model, raw_tokens) else {
            return;
        };
        let sample = reported_to_raw(reported_tokens, raw_tokens);
        let mut state = self.state.lock();
        state.clock += 1;
        let clock = state.clock;
        if !state.scopes.contains_key(&scope) && state.scopes.len() >= MAX_SCOPES {
            drop_least_recently_used(&mut state.scopes);
        }
        let window = state.scopes.entry(scope).or_insert_with(|| Window {
            ratios: VecDeque::with_capacity(WINDOW),
            last_used: clock,
        });
        window.last_used = clock;
        if window.ratios.len() == WINDOW {
            window.ratios.pop_front();
        }
        window.ratios.push_back(sample);
    }

    /// Scopes tracked now.
    pub fn tracked_scopes(&self) -> usize {
        self.state.lock().scopes.len()
    }

    /// Measurements held for the scope, and the factor they agree on when there are enough of
    /// them and they agree.
    fn lookup(
        &self,
        key: &str,
        connection: &str,
        model: &str,
        raw_tokens: u32,
    ) -> (usize, Option<f64>) {
        let Some(scope) = Scope::new(key, connection, model, raw_tokens) else {
            return (0, None);
        };
        let mut state = self.state.lock();
        state.clock += 1;
        let clock = state.clock;
        let Some(window) = state.scopes.get_mut(&scope) else {
            return (0, None);
        };
        window.last_used = clock;
        (window.ratios.len(), typical_ratio(&window.ratios))
    }
}

fn drop_least_recently_used(scopes: &mut HashMap<Scope, Window>) {
    let oldest = scopes
        .iter()
        .min_by_key(|(_, window)| window.last_used)
        .map(|(scope, _)| scope.clone());
    if let Some(oldest) = oldest {
        scopes.remove(&oldest);
    }
}

/// The median ratio, bounded to `MIN_FACTOR..=MAX_FACTOR`. `None` while the window is thin, or
/// when its middle half spans more than `MAX_SPREAD`: no single factor describes such a scope.
/// The median, not the mean, so one odd request cannot move it.
fn typical_ratio(ratios: &VecDeque<f64>) -> Option<f64> {
    if ratios.len() < MIN_SAMPLES {
        return None;
    }
    let mut sorted: Vec<f64> = ratios.iter().copied().collect();
    sorted.sort_unstable_by(f64::total_cmp);
    let last = sorted.len() - 1;
    let (lower, upper) = (sorted[last / 4], sorted[last * 3 / 4]);
    if upper > lower * MAX_SPREAD {
        return None;
    }
    let middle = sorted.len() / 2;
    let median = if sorted.len() % 2 == 1 {
        sorted[middle]
    } else {
        (sorted[middle - 1] + sorted[middle]) / 2.0
    };
    Some(median.clamp(MIN_FACTOR, MAX_FACTOR))
}

/// `reported / estimate`: the factor that would have made the estimate exact. `raw_tokens` must
/// not be zero.
#[allow(clippy::cast_precision_loss)] // token counts stay far below 2^53
pub fn reported_to_raw(reported_tokens: u64, raw_tokens: u32) -> f64 {
    reported_tokens as f64 / f64::from(raw_tokens)
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // rounded and clamped first
fn scale(raw_tokens: u32, ratio: f64) -> u32 {
    (f64::from(raw_tokens) * ratio)
        .round()
        .clamp(0.0, f64::from(u32::MAX)) as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    const LARGE: u32 = 120_000;
    const SMALL: u32 = 500;

    fn learn(c: &InputCalibrator, scope: (&str, &str, &str), raw: u32, reported: u64, n: usize) {
        for _ in 0..n {
            c.observe(scope.0, scope.1, scope.2, raw, reported);
        }
    }

    // Refutes a calibration that switches on at the first request, or that never reports how
    // many measurements it had: the plain estimate must stay, labelled, until MIN_SAMPLES.
    #[test]
    fn the_plain_estimate_stays_until_enough_samples_then_the_median_ratio_applies() {
        let c = InputCalibrator::default();
        for seen in 0..MIN_SAMPLES {
            let p = c.predict("k", "c", "m", 10_000);
            assert_eq!(
                (p.tokens, p.raw_tokens, p.method.as_str()),
                (10_000, 10_000, ESTIMATE_BYTES_PER_4)
            );
            assert_eq!(p.calibration_samples, u32::try_from(seen).unwrap());
            assert_eq!((p.reported_tokens, p.ratio), (None, None));
            c.observe("k", "c", "m", 10_000, 15_000);
        }
        let p = c.predict("k", "c", "m", 12_000);
        assert_eq!(p.method, ESTIMATE_PROVIDER_CALIBRATED);
        assert_eq!(p.tokens, 18_000, "12K estimated at the learned 1.5x");
        assert_eq!(p.raw_tokens, 12_000);
        assert_eq!(p.calibration_samples, u32::try_from(MIN_SAMPLES).unwrap());
    }

    // Refutes a mean, which one runaway request drags to 3x, and an unbounded factor, which a
    // regime of provider overhead would push to 12x or 0.01x.
    #[test]
    fn an_outlier_cannot_move_the_median_and_the_factor_stays_bounded() {
        let c = InputCalibrator::default();
        for reported in [
            15_000, 15_100, 14_900, 15_050, 14_950, 15_000, 15_000, 900_000,
        ] {
            c.observe("k", "c", "m", 10_000, reported);
        }
        let p = c.predict("k", "c", "m", 10_000);
        assert_eq!(p.method, ESTIMATE_PROVIDER_CALIBRATED);
        assert_eq!(p.tokens, 15_000, "median of the ratios, not their mean");

        let high = InputCalibrator::default();
        learn(&high, ("k", "c", "m"), 10_000, 120_000, MIN_SAMPLES);
        assert_eq!(high.predict("k", "c", "m", 10_000).tokens, 40_000, "4x cap");
        let low = InputCalibrator::default();
        learn(&low, ("k", "c", "m"), 10_000, 100, MIN_SAMPLES);
        assert_eq!(
            low.predict("k", "c", "m", 10_000).tokens,
            2_500,
            "0.25x floor"
        );
    }

    // Refutes learning that crosses a key, connection or model: key ids are unique per client,
    // and one client's traffic must not shape another's figures.
    #[test]
    fn nothing_learned_in_one_scope_reaches_another() {
        let c = InputCalibrator::default();
        learn(
            &c,
            ("key-a", "conn-1", "model-x"),
            10_000,
            20_000,
            MIN_SAMPLES,
        );
        let calibrated = c.predict("key-a", "conn-1", "model-x", 10_000);
        assert_eq!(
            (calibrated.tokens, calibrated.calibration_samples),
            (20_000, 8)
        );
        for other in [
            ("key-b", "conn-1", "model-x"),
            ("key-a", "conn-2", "model-x"),
            ("key-a", "conn-1", "model-y"),
        ] {
            let p = c.predict(other.0, other.1, other.2, 10_000);
            assert_eq!(
                (p.tokens, p.method.as_str(), p.calibration_samples),
                (10_000, ESTIMATE_BYTES_PER_4, 0),
                "{other:?}"
            );
        }
    }

    // Refutes one ratio for every request size: provider-injected overhead is a large share of
    // a short prompt and a rounding error in a 120K context, so neither may calibrate the other.
    #[test]
    fn a_ratio_learned_from_large_requests_is_not_applied_to_short_prompts_nor_back() {
        let c = InputCalibrator::default();
        let scope = ("k", "c", "m");
        learn(&c, scope, LARGE, 180_000, MIN_SAMPLES);

        let short = c.predict("k", "c", "m", SMALL);
        assert_eq!(
            (
                short.tokens,
                short.method.as_str(),
                short.calibration_samples
            ),
            (SMALL, ESTIMATE_BYTES_PER_4, 0),
            "120K-token ratios say nothing about a 500-token prompt"
        );
        assert_eq!(c.predict("k", "c", "m", 130_000).tokens, 195_000);

        learn(&c, scope, SMALL, 1_500, MIN_SAMPLES);
        assert_eq!(
            c.predict("k", "c", "m", SMALL).tokens,
            1_500,
            "short prompts learn 3x"
        );
        assert_eq!(
            c.predict("k", "c", "m", LARGE).tokens,
            180_000,
            "the short-prompt overhead never touches the large band"
        );
    }

    // Refutes a history that grows without limit or never forgets: the newest WINDOW ratios
    // decide, so a provider that changes its counting is followed.
    #[test]
    fn only_the_newest_window_of_samples_counts() {
        let c = InputCalibrator::default();
        learn(&c, ("k", "c", "m"), 10_000, 10_000, WINDOW);
        learn(&c, ("k", "c", "m"), 10_000, 20_000, WINDOW);
        let p = c.predict("k", "c", "m", 10_000);
        assert_eq!(p.tokens, 20_000, "the 1.0x era aged out");
        assert_eq!(p.calibration_samples, u32::try_from(WINDOW).unwrap());
    }

    // Refutes a calibrator that trusts a scope whose requests do not agree on any factor:
    // alternating 0.5x and 3x would predict nothing real, so the plain estimate stays.
    #[test]
    fn a_scattered_scope_keeps_the_plain_estimate() {
        let c = InputCalibrator::default();
        for n in 0..MIN_SAMPLES {
            let reported = if n % 2 == 0 { 5_000 } else { 30_000 };
            c.observe("k", "c", "m", 10_000, reported);
        }
        let p = c.predict("k", "c", "m", 10_000);
        assert_eq!(
            (p.tokens, p.method.as_str(), p.calibration_samples),
            (10_000, ESTIMATE_BYTES_PER_4, 8),
            "samples exist but disagree"
        );
    }

    // Refutes a map that grows with every scope a client can name, and an eviction that drops
    // the scope in use instead of the idle one.
    #[test]
    fn scopes_are_bounded_and_the_least_recently_used_one_goes() {
        let c = InputCalibrator::default();
        for n in 0..MAX_SCOPES {
            c.observe("k", "c", &format!("model-{n}"), 10_000, 15_000);
        }
        assert_eq!(c.tracked_scopes(), MAX_SCOPES);
        c.observe("k", "c", "model-0", 10_000, 15_000);
        c.observe("k", "c", "one-more", 10_000, 15_000);
        assert_eq!(c.tracked_scopes(), MAX_SCOPES, "bounded");
        let samples = |model: &str| c.predict("k", "c", model, 10_000).calibration_samples;
        assert_eq!(samples("model-0"), 2, "recently used, kept");
        assert_eq!(samples("model-1"), 0, "idle for longest, dropped");
        assert_eq!(samples("one-more"), 1);
    }

    // Refutes learning from a request with nothing to compare, and a map keyed by whatever
    // text a client sends as its model name.
    #[test]
    fn nothing_is_learned_without_both_counts_or_from_untrackable_names() {
        let c = InputCalibrator::default();
        c.observe("k", "c", "m", 0, 5_000);
        c.observe("k", "c", "m", 5_000, 0);
        c.observe("", "c", "m", 5_000, 5_000);
        c.observe("k", "c", &"m".repeat(MAX_NAME_BYTES + 1), 5_000, 5_000);
        assert_eq!(c.tracked_scopes(), 0);
        let p = c.predict("k", "c", &"m".repeat(MAX_NAME_BYTES + 1), 5_000);
        assert_eq!((p.tokens, p.calibration_samples), (5_000, 0));
    }

    // Refutes a calibrator that loses, duplicates or over-grows samples when requests settle
    // and predictions run at the same time.
    #[test]
    fn concurrent_settlements_and_predictions_stay_bounded_and_consistent() {
        let c = InputCalibrator::default();
        let window = u32::try_from(WINDOW).unwrap();
        std::thread::scope(|threads| {
            for _ in 0..8 {
                threads.spawn(|| {
                    for _ in 0..200 {
                        c.observe("k", "c", "m", 10_000, 20_000);
                        let p = c.predict("k", "c", "m", 10_000);
                        assert!(p.calibration_samples <= window);
                        assert!(p.tokens == 10_000 || p.tokens == 20_000, "{}", p.tokens);
                    }
                });
            }
        });
        let p = c.predict("k", "c", "m", 10_000);
        assert_eq!((p.tokens, p.calibration_samples), (20_000, window));
        assert_eq!(c.tracked_scopes(), 1);
    }
}
