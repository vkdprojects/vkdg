//! Per-model token prices, declared by provider plugins.
//!
//! Prices are integer microdollars per million tokens so cost math stays exact
//! and never touches floats. A provider billed by subscription (Kiro, Claude
//! Code) declares no prices: its requests have no cost, which is reported as
//! "unknown", never as zero.
//!
//! Cache writes bill by lifetime, at the multiples of the input price in
//! Anthropic's [prompt caching price list]: 1.25x for the 5-minute lifetime and
//! 2x for the 1-hour one. A response that reports only a write total, or a
//! split that does not cover all of it, bills the unattributed tokens at the
//! 5-minute rate (the estimate every response got before the split was read);
//! [`BilledTokens::cache_write_split`] keeps those tokens apart so a diagnostic
//! can say the figure is an estimate.
//!
//! [prompt caching price list]: https://platform.claude.com/docs/en/build-with-claude/prompt-caching#pricing

use std::borrow::Cow;

use serde::{Deserialize, Serialize};

/// Names the cost rule inside every [`PriceSnapshot::revision`]. Bump it when
/// the arithmetic changes (a new multiplier, another treatment of unattributed
/// writes, different rounding) so two snapshots with equal rates but different
/// rules never share a revision.
const COST_RULE: &str = "ttl-v1";

/// Price of one model family, in microdollars per million tokens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelPrice {
    /// Model-name pattern (`claude-sonnet-4*`), matched with [`crate::glob`]
    /// against the model name with `.` read as `-` (see [`price_for`]).
    pub pattern: Cow<'static, str>,
    pub input_per_mtok: u64,
    pub output_per_mtok: u64,
    /// Prompt-cache read price, for a model whose provider does not bill reads
    /// at the standard 0.1x of `input_per_mtok` (Claude Opus 5.5 reads at
    /// 0.05x). `None` = the standard 0.1x.
    pub cache_read_per_mtok: Option<u64>,
}

/// Tokens a response reported, as the usage meter reads them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BilledTokens {
    /// All input tokens, cached ones included.
    pub input: u64,
    /// Part of `input` read from the prompt cache.
    pub cache_read: u64,
    /// Part of `input` written to the prompt cache, whatever the lifetime: the
    /// total that `cache_write_5m` and `cache_write_1h` divide.
    pub cache_write: u64,
    /// Part of `cache_write` the provider said it wrote with the 5-minute
    /// lifetime. `None` = the response did not say, which is not a reported 0.
    pub cache_write_5m: Option<u64>,
    /// Part of `cache_write` written with the 1-hour lifetime; `None` as above.
    pub cache_write_1h: Option<u64>,
    pub output: u64,
}

/// How the cache writes of one response divide by lifetime. The parts never
/// overlap: together they are every token written.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CacheWriteSplit {
    /// Written with the 5-minute lifetime, as the provider reported.
    pub five_minute: u64,
    /// Written with the 1-hour lifetime, as the provider reported.
    pub one_hour: u64,
    /// Counted in the write total but given no lifetime. Billed at the
    /// 5-minute rate: an estimate.
    pub unspecified: u64,
}

impl CacheWriteSplit {
    /// Every token written, whatever its lifetime.
    pub fn total(&self) -> u64 {
        self.five_minute
            .saturating_add(self.one_hour)
            .saturating_add(self.unspecified)
    }
}

impl BilledTokens {
    /// Divides the cache writes by lifetime without counting any twice: the
    /// 5-minute and 1-hour parts as reported, then whatever the total holds
    /// beyond them as `unspecified`. Parts that add up to more than the total
    /// are trusted over it, since they are what the provider attributed to a
    /// lifetime: the total is raised, the parts are never cut.
    pub fn cache_write_split(&self) -> CacheWriteSplit {
        let five_minute = self.cache_write_5m.unwrap_or(0);
        let one_hour = self.cache_write_1h.unwrap_or(0);
        CacheWriteSplit {
            five_minute,
            one_hour,
            unspecified: self
                .cache_write
                .saturating_sub(five_minute.saturating_add(one_hour)),
        }
    }
}

impl ModelPrice {
    /// Prices in microdollars per million tokens: `$3/M` is `3_000_000`.
    pub const fn new(pattern: &'static str, input_per_mtok: u64, output_per_mtok: u64) -> Self {
        Self {
            pattern: Cow::Borrowed(pattern),
            input_per_mtok,
            output_per_mtok,
            cache_read_per_mtok: None,
        }
    }

    /// Like [`ModelPrice::new`], for a model whose cache reads bill at their
    /// own price (microdollars per million tokens) instead of 0.1x its input
    /// price. A constructor, not a builder: a `const fn` cannot take `self` and
    /// move the pattern out.
    pub const fn new_with_cache_read(
        pattern: &'static str,
        input_per_mtok: u64,
        output_per_mtok: u64,
        cache_read_per_mtok: u64,
    ) -> Self {
        Self {
            pattern: Cow::Borrowed(pattern),
            input_per_mtok,
            output_per_mtok,
            cache_read_per_mtok: Some(cache_read_per_mtok),
        }
    }

    /// Cost of a response in microdollars, rounded up so a tiny request is
    /// never free. Cache reads bill at the model's own read price, else 0.1x
    /// the input price. Cache writes bill by lifetime: 1.25x the input price
    /// for the 5-minute lifetime, 2x for the 1-hour one. Writes the response
    /// did not attribute to a lifetime keep the 5-minute rate, an estimate
    /// ([`BilledTokens::cache_write_split`] says how many). Providers that do
    /// not report cache tokens separately are billed at the full input price:
    /// an upper bound. Counts saturate: an absurd one costs `u64::MAX`.
    pub fn cost_microdollars(&self, t: BilledTokens) -> u64 {
        Rates::of(self).cost(t)
    }

    /// The rates this price bills at, frozen as owned data. Take it once, from
    /// the same price a cost is computed with, and record it beside that cost.
    pub fn snapshot(&self) -> PriceSnapshot {
        PriceSnapshot::new(&self.pattern, Rates::of(self))
    }
}

/// The rates one response was costed with, frozen as plain owned data.
///
/// Taken when an attempt picks its price and recorded with the cost it
/// produced, so the history can show which rates made a figure even after the
/// provider's price list changes: a snapshot never reads the list again, and a
/// recorded row is never repriced. [`revision`](Self::revision) names the
/// calculation itself, not any upstream list version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PriceSnapshot {
    /// The pattern of the [`ModelPrice`] that matched, not the model asked for.
    pub pattern: String,
    pub input_per_mtok: u64,
    pub output_per_mtok: u64,
    /// What a cache read bills at: the model's own price, else 0.1x input.
    pub cache_read_per_mtok: u64,
    /// Cache writes with the 5-minute lifetime: 1.25x input.
    pub cache_write_5m_per_mtok: u64,
    /// Cache writes with the 1-hour lifetime: 2x input.
    pub cache_write_1h_per_mtok: u64,
    /// A fingerprint of the exact pattern, the five rates and the cost rule
    /// (`ttl-v1:` and 16 hex digits): equal calculations share it, any other
    /// does not. It is a 64-bit FNV-1a over the rule name, a NUL, the pattern,
    /// a NUL and the rates as little-endian `u64` in field order, so it is the
    /// same on every build and platform.
    pub revision: String,
}

impl PriceSnapshot {
    fn new(pattern: &str, rates: Rates) -> Self {
        Self {
            pattern: pattern.to_owned(),
            input_per_mtok: rates.input,
            output_per_mtok: rates.output,
            cache_read_per_mtok: rates.cache_read,
            cache_write_5m_per_mtok: rates.cache_write_5m,
            cache_write_1h_per_mtok: rates.cache_write_1h,
            revision: fingerprint(pattern, rates),
        }
    }

    /// Cost of a response at these rates: the value [`ModelPrice::cost_microdollars`]
    /// gives for the price this snapshot was taken from.
    pub fn cost_microdollars(&self, t: BilledTokens) -> u64 {
        Rates {
            input: self.input_per_mtok,
            output: self.output_per_mtok,
            cache_read: self.cache_read_per_mtok,
            cache_write_5m: self.cache_write_5m_per_mtok,
            cache_write_1h: self.cache_write_1h_per_mtok,
        }
        .cost(t)
    }
}

/// Whole microdollars per million tokens for each kind of token. Every cost is
/// computed from these, whether it starts at a [`ModelPrice`] or a stored
/// [`PriceSnapshot`], so the two cannot disagree.
#[derive(Debug, Clone, Copy)]
struct Rates {
    input: u64,
    output: u64,
    cache_read: u64,
    cache_write_5m: u64,
    cache_write_1h: u64,
}

impl Rates {
    fn of(price: &ModelPrice) -> Self {
        Self {
            input: price.input_per_mtok,
            output: price.output_per_mtok,
            cache_read: price
                .cache_read_per_mtok
                .unwrap_or_else(|| scaled(price.input_per_mtok, 1, 10)),
            cache_write_5m: scaled(price.input_per_mtok, 5, 4),
            cache_write_1h: scaled(price.input_per_mtok, 2, 1),
        }
    }

    fn cost(self, t: BilledTokens) -> u64 {
        let split = t.cache_write_split();
        let fresh = t
            .input
            .saturating_sub(t.cache_read.saturating_add(split.total()));
        // Writes with no lifetime keep the 5-minute rate. Each product fits a
        // `u128`; the sum saturates, and so does the cost.
        let weighted = [
            (fresh, self.input),
            (t.cache_read, self.cache_read),
            (
                split.five_minute.saturating_add(split.unspecified),
                self.cache_write_5m,
            ),
            (split.one_hour, self.cache_write_1h),
            (t.output, self.output),
        ]
        .into_iter()
        .fold(0_u128, |sum, (tokens, rate)| {
            sum.saturating_add(u128::from(tokens) * u128::from(rate))
        });
        u64::try_from(weighted.div_ceil(1_000_000)).unwrap_or(u64::MAX)
    }
}

/// `rate * num / den`, rounded up to a whole microdollar per million tokens
/// (never under-billing) and saturating at `u64::MAX`. Exact for every rate in
/// the provider tables, which are multiples of 20.
fn scaled(rate: u64, num: u64, den: u64) -> u64 {
    u64::try_from((u128::from(rate) * u128::from(num)).div_ceil(u128::from(den)))
        .unwrap_or(u64::MAX)
}

/// See [`PriceSnapshot::revision`]. Hand-rolled because `std`'s hashers give no
/// stable output between releases, and a revision is stored in history rows
/// that outlive the binary that wrote them.
fn fingerprint(pattern: &str, rates: Rates) -> String {
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0100_0000_01b3;
    let mut hash = OFFSET;
    let mut feed = |bytes: &[u8]| {
        for &byte in bytes {
            hash = (hash ^ u64::from(byte)).wrapping_mul(PRIME);
        }
    };
    feed(COST_RULE.as_bytes());
    feed(&[0]);
    feed(pattern.as_bytes());
    feed(&[0]);
    for rate in [
        rates.input,
        rates.output,
        rates.cache_read,
        rates.cache_write_5m,
        rates.cache_write_1h,
    ] {
        feed(&rate.to_le_bytes());
    }
    format!("{COST_RULE}:{hash:016x}")
}

/// First entry whose pattern matches `model`. Tables list specific patterns
/// before general ones. Clients spell versions both ways (`claude-sonnet-4.5`,
/// `claude-sonnet-4-5`), so `.` in the model name is read as `-`; patterns
/// use the dash form.
pub fn price_for<'a>(table: &'a [ModelPrice], model: &str) -> Option<&'a ModelPrice> {
    let model = model.replace('.', "-");
    table
        .iter()
        .find(|p| crate::glob::matches(&p.pattern, &model))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tokens(input: u64, output: u64) -> BilledTokens {
        BilledTokens {
            input,
            output,
            ..BilledTokens::default()
        }
    }

    /// A response whose whole input was cache writes: `total` written, of which
    /// the provider attributed `five` and `hour` to a lifetime.
    fn writes(total: u64, five: Option<u64>, hour: Option<u64>) -> BilledTokens {
        BilledTokens {
            input: total,
            cache_write: total,
            cache_write_5m: five,
            cache_write_1h: hour,
            ..BilledTokens::default()
        }
    }

    #[test]
    fn dotted_and_dashed_names_find_the_same_price() {
        const TABLE: &[ModelPrice] = &[
            ModelPrice::new("claude-opus-4-1*", 15_000_000, 75_000_000),
            ModelPrice::new("claude-opus-4-*", 5_000_000, 25_000_000),
        ];
        let p = |m| price_for(TABLE, m).map(|p| p.input_per_mtok);
        assert_eq!(p("claude-opus-4.5"), Some(5_000_000));
        assert_eq!(p("claude-opus-4-5"), Some(5_000_000));
        assert_eq!(p("claude-opus-4.1"), Some(15_000_000));
        assert_eq!(p("gpt-4o"), None);
    }

    #[test]
    fn cost_is_exact_and_rounds_up() {
        let p = ModelPrice::new("m", 3_000_000, 15_000_000);
        // 1M in + 1M out = $18.
        assert_eq!(
            p.cost_microdollars(tokens(1_000_000, 1_000_000)),
            18_000_000
        );
        // 4107 in, 1 out = 12321 + 15 µ$.
        assert_eq!(p.cost_microdollars(tokens(4107, 1)), 12_336);
        // One token at $0.15/M is 0.15 µ$: charged as 1, not 0.
        assert_eq!(
            ModelPrice::new("m", 150_000, 0).cost_microdollars(tokens(1, 0)),
            1
        );
        assert_eq!(p.cost_microdollars(tokens(0, 0)), 0);
    }

    // Billing cached input at the full rate overcharges prompt-cached traffic ~10x.
    #[test]
    fn cache_reads_and_writes_bill_at_their_own_rates() {
        let p = ModelPrice::new("m", 3_000_000, 15_000_000);
        let t = BilledTokens {
            input: 1_000_000 + 1_000_000 + 1_000_000,
            cache_read: 1_000_000,
            cache_write: 1_000_000,
            ..BilledTokens::default()
        };
        // fresh $3 + read $0.30 + write $3.75.
        assert_eq!(p.cost_microdollars(t), 7_050_000);
    }

    // Opus 5.5 bills cache reads at 0.05x ($0.20 on a $4 input), not 0.1x.
    #[test]
    fn an_explicit_cache_read_price_replaces_the_standard_tenth() {
        let standard = ModelPrice::new("m", 4_000_000, 20_000_000);
        let opus = ModelPrice::new_with_cache_read("m", 4_000_000, 20_000_000, 200_000);
        let reads = BilledTokens {
            input: 1_000_000,
            cache_read: 1_000_000,
            ..BilledTokens::default()
        };
        assert_eq!(standard.cost_microdollars(reads), 400_000);
        assert_eq!(opus.cost_microdollars(reads), 200_000);
        // With no cache reads the two agree; the override touches nothing else.
        let plain = tokens(1_000_000, 1_000_000);
        assert_eq!(opus.cost_microdollars(plain), 24_000_000);
        assert_eq!(
            opus.cost_microdollars(plain),
            standard.cost_microdollars(plain)
        );
    }

    // Refutes: billing every write at 1.25x (a 1-hour write is $6/M on a $3 model, not $3.75),
    // billing the total again on top of its own parts, and treating a reported zero split next
    // to a real total as "all of it is free".
    #[test]
    fn writes_bill_by_lifetime_and_the_total_is_not_billed_again() {
        let p = ModelPrice::new("m", 3_000_000, 15_000_000);
        // 5-minute writes cost $3.75/M, 1-hour $6/M, unattributed ones $3.75/M.
        let cases = [
            (
                "5m only",
                writes(1_000_000, Some(1_000_000), Some(0)),
                3_750_000,
            ),
            (
                "1h only",
                writes(1_000_000, Some(0), Some(1_000_000)),
                6_000_000,
            ),
            (
                "mixed",
                writes(2_000_000, Some(1_000_000), Some(1_000_000)),
                9_750_000,
            ),
            (
                "total only: the legacy estimate",
                writes(1_000_000, None, None),
                3_750_000,
            ),
            (
                "a reported zero split attributes nothing",
                writes(1_000_000, Some(0), Some(0)),
                3_750_000,
            ),
            // 400k at $6 + the unattributed 600k at $3.75.
            (
                "only the 1h part reported",
                writes(1_000_000, None, Some(400_000)),
                4_650_000,
            ),
            (
                "only the 5m part reported",
                writes(1_000_000, Some(400_000), None),
                3_750_000,
            ),
        ];
        for (label, t, expected) in cases {
            assert_eq!(p.cost_microdollars(t), expected, "{label}");
            assert_eq!(p.snapshot().cost_microdollars(t), expected, "{label}");
        }
    }

    // Refutes: pricing fresh input, reads, both write lifetimes and output with one rate each
    // from the wrong field (e.g. the 1-hour share at the read or 5-minute price).
    #[test]
    fn a_response_with_every_kind_of_token_adds_each_at_its_own_rate() {
        let p = ModelPrice::new("m", 3_000_000, 15_000_000);
        let t = BilledTokens {
            input: 10_000,
            cache_read: 3_000,
            cache_write: 2_000,
            cache_write_5m: Some(500),
            cache_write_1h: Some(1_500),
            output: 200,
        };
        // 5000 fresh x $3 + 3000 read x $0.30 + 500 x $3.75 + 1500 x $6 + 200 out x $15, per M.
        assert_eq!(p.cost_microdollars(t), 15_000 + 900 + 1_875 + 9_000 + 3_000);
    }

    // Refutes: clipping the parts to the total (under-billing the 1-hour share) or adding the
    // total on top of parts that already exceed it.
    #[test]
    fn parts_larger_than_their_total_are_billed_once_and_not_cut() {
        let p = ModelPrice::new("m", 3_000_000, 15_000_000);
        let t = BilledTokens {
            input: 100_000 + 1_400_000,
            cache_write: 1_000_000,
            cache_write_5m: Some(800_000),
            cache_write_1h: Some(600_000),
            ..BilledTokens::default()
        };
        // 100k fresh $0.30 + 800k at $3.75 + 600k at $6.
        assert_eq!(p.cost_microdollars(t), 300_000 + 3_000_000 + 3_600_000);
        assert_eq!(
            t.cache_write_split(),
            CacheWriteSplit {
                five_minute: 800_000,
                one_hour: 600_000,
                unspecified: 0,
            }
        );
    }

    // Refutes: a split that loses tokens (parts and remainder not adding up to the total),
    // double counts them, or reads an unreported part as a reported zero.
    #[test]
    fn the_split_divides_the_total_without_overlap() {
        let split = |total, five, hour| writes(total, five, hour).cache_write_split();
        let parts = |five_minute, one_hour, unspecified| CacheWriteSplit {
            five_minute,
            one_hour,
            unspecified,
        };
        assert_eq!(split(100, None, None), parts(0, 0, 100));
        assert_eq!(split(100, Some(60), Some(40)), parts(60, 40, 0));
        assert_eq!(split(100, Some(60), None), parts(60, 0, 40));
        assert_eq!(split(100, None, Some(40)), parts(0, 40, 60));
        assert_eq!(split(100, Some(0), Some(0)), parts(0, 0, 100));
        // Parts above the total win.
        assert_eq!(split(100, Some(80), Some(60)), parts(80, 60, 0));
        // The aggregate missing altogether.
        assert_eq!(split(0, Some(5), Some(7)), parts(5, 7, 0));
        for t in [
            writes(100, None, None),
            writes(100, Some(60), Some(40)),
            writes(100, Some(80), Some(60)),
            writes(0, Some(5), None),
        ] {
            let s = t.cache_write_split();
            assert_eq!(s.total(), t.cache_write.max(s.five_minute + s.one_hour));
        }
    }

    // Refutes: counting a reported zero as an unreported field (or the reverse), which would
    // make "the provider said none" indistinguishable from "the provider said nothing", and
    // billing phantom writes for either.
    #[test]
    fn zero_counters_cost_nothing_and_stay_distinct_from_unreported_ones() {
        let p = ModelPrice::new("m", 3_000_000, 15_000_000);
        let reported_zero = BilledTokens {
            cache_write_5m: Some(0),
            cache_write_1h: Some(0),
            ..BilledTokens::default()
        };
        assert_eq!(p.cost_microdollars(reported_zero), 0);
        assert_eq!(p.cost_microdollars(BilledTokens::default()), 0);
        assert_ne!(reported_zero, BilledTokens::default());
        assert_eq!(
            reported_zero.cache_write_split(),
            CacheWriteSplit::default()
        );
    }

    // The cost rule before lifetimes were read, written out independently: every write at
    // 1.25x, all arithmetic scaled by 20 so 0.1x and 1.25x stay integers.
    fn legacy_cost(p: &ModelPrice, t: BilledTokens) -> u64 {
        let input = u128::from(p.input_per_mtok);
        let fresh = t.input.saturating_sub(t.cache_read + t.cache_write);
        let reads = match p.cache_read_per_mtok {
            Some(per_mtok) => u128::from(t.cache_read) * u128::from(per_mtok) * 20,
            None => u128::from(t.cache_read) * input * 2,
        };
        let scaled = u128::from(fresh) * input * 20
            + reads
            + u128::from(t.cache_write) * input * 25
            + u128::from(t.output) * u128::from(p.output_per_mtok) * 20;
        u64::try_from(scaled.div_ceil(20_000_000)).unwrap_or(u64::MAX)
    }

    // Refutes: changing what a response with no lifetime split costs. Every old row, and every
    // provider that reports a write total only, keeps its figure: the split only refines it.
    #[test]
    fn a_response_without_a_split_costs_what_it_always_did() {
        let prices = [
            ModelPrice::new("m", 3_000_000, 15_000_000),
            ModelPrice::new_with_cache_read("m", 4_000_000, 20_000_000, 200_000),
            ModelPrice::new("m", 250_000, 1_250_000),
            ModelPrice::new("m", 800_000, 4_000_000),
            ModelPrice::new("m", 150_000, 0),
        ];
        // (input, cache read, cache write, output): rounding edges, odd counts, and a stale
        // row whose reads and writes exceed its input.
        let mixes = [
            (0, 0, 0, 0),
            (1, 0, 0, 0),
            (1, 0, 0, 1),
            (4_107, 0, 0, 1),
            (1_000_003, 400_001, 200_002, 777),
            (10, 3, 2, 0),
            (999_999, 500_000, 499_999, 1),
            (100, 80, 50, 7),
            (7, 0, 7, 0),
        ];
        for p in &prices {
            let snapshot = p.snapshot();
            for (input, cache_read, cache_write, output) in mixes {
                let t = BilledTokens {
                    input,
                    cache_read,
                    cache_write,
                    output,
                    ..BilledTokens::default()
                };
                let expected = legacy_cost(p, t);
                assert_eq!(p.cost_microdollars(t), expected, "{p:?} {t:?}");
                assert_eq!(snapshot.cost_microdollars(t), expected, "{p:?} {t:?}");
            }
        }
    }

    // Refutes: summing counts with plain `+` (a debug-build panic, a release-build wrap to a
    // tiny cost), narrowing the cost with `as`, or letting a `u128` product pile overflow.
    #[test]
    fn absurd_counts_saturate_instead_of_wrapping_or_panicking() {
        let p = ModelPrice::new("m", 3_000_000, 15_000_000);
        let all = BilledTokens {
            input: u64::MAX,
            cache_read: u64::MAX,
            cache_write: u64::MAX,
            cache_write_5m: Some(u64::MAX),
            cache_write_1h: Some(u64::MAX),
            output: u64::MAX,
        };
        assert_eq!(p.cost_microdollars(all), u64::MAX);
        assert_eq!(p.snapshot().cost_microdollars(all), u64::MAX);
        assert_eq!(all.cache_write_split().total(), u64::MAX);
        // Output alone overflows the cost: $15/M of u64::MAX tokens.
        assert_eq!(p.cost_microdollars(tokens(0, u64::MAX)), u64::MAX);
        // Absurd rates times absurd counts still cannot overflow the sum.
        let dear = ModelPrice::new("m", u64::MAX, u64::MAX);
        assert_eq!(dear.cost_microdollars(all), u64::MAX);
        // A free model stays free whatever the counts.
        assert_eq!(ModelPrice::new("free", 0, 0).cost_microdollars(all), 0);
    }

    // The 5-minute and 1-hour write columns of Anthropic's prompt-caching price table, in
    // microdollars per million tokens: (input, 5m write, 1h write).
    // https://platform.claude.com/docs/en/build-with-claude/prompt-caching#pricing
    #[test]
    fn write_rates_are_the_documented_multiples_of_input() {
        let table = [
            ("claude-opus-5-5", 4_000_000, 5_000_000, 8_000_000),
            ("claude-opus-5", 5_000_000, 6_250_000, 10_000_000),
            ("claude-opus-4-1", 15_000_000, 18_750_000, 30_000_000),
            ("claude-sonnet-5", 2_000_000, 2_500_000, 4_000_000),
            ("claude-sonnet-4-6", 3_000_000, 3_750_000, 6_000_000),
            ("claude-haiku-4-5", 1_000_000, 1_250_000, 2_000_000),
        ];
        for (name, input, five, hour) in table {
            let s = ModelPrice::new("m", input, 0).snapshot();
            assert_eq!(
                (s.cache_write_5m_per_mtok, s.cache_write_1h_per_mtok),
                (five, hour),
                "{name}"
            );
        }
    }

    // Refutes: a snapshot that drops the explicit cache-read price (Opus 5.5 reads at $0.20,
    // not $0.40), derives a write rate from the wrong field, or loses the matched pattern.
    #[test]
    fn a_snapshot_carries_the_rates_its_price_bills_at() {
        let standard = ModelPrice::new("claude-test-*", 3_000_000, 15_000_000).snapshot();
        assert_eq!(
            standard,
            PriceSnapshot {
                pattern: "claude-test-*".to_owned(),
                input_per_mtok: 3_000_000,
                output_per_mtok: 15_000_000,
                cache_read_per_mtok: 300_000,
                cache_write_5m_per_mtok: 3_750_000,
                cache_write_1h_per_mtok: 6_000_000,
                revision: "ttl-v1:fcb040048fcca2bb".to_owned(),
            }
        );
        let opus =
            ModelPrice::new_with_cache_read("claude-opus-5-5", 4_000_000, 20_000_000, 200_000)
                .snapshot();
        assert_eq!(
            (
                opus.cache_read_per_mtok,
                opus.cache_write_5m_per_mtok,
                opus.cache_write_1h_per_mtok
            ),
            (200_000, 5_000_000, 8_000_000)
        );
    }

    // Refutes: a revision that leaves out something the cost depends on (two price lists that
    // bill differently sharing one), that moves between builds (a `std` hasher), or that
    // changes with how a rate was declared rather than with the rate.
    #[test]
    fn the_revision_fingerprints_pattern_and_rates_and_never_drifts() {
        let base = ModelPrice::new("claude-test-*", 3_000_000, 15_000_000).snapshot();
        // Computed independently (FNV-1a over `ttl-v1\0claude-test-*\0` and the five rates as
        // little-endian u64): history rows keep this string, so it must not change.
        assert_eq!(base.revision, "ttl-v1:fcb040048fcca2bb");
        let opus =
            ModelPrice::new_with_cache_read("claude-opus-5-5", 4_000_000, 20_000_000, 200_000)
                .snapshot();
        assert_eq!(opus.revision, "ttl-v1:c75122b4588987bd");

        let changed = [
            ModelPrice::new("claude-test-2*", 3_000_000, 15_000_000),
            ModelPrice::new("claude-test-*", 3_100_000, 15_000_000),
            ModelPrice::new("claude-test-*", 3_000_000, 16_000_000),
            ModelPrice::new_with_cache_read("claude-test-*", 3_000_000, 15_000_000, 150_000),
        ];
        for price in changed {
            assert_ne!(price.snapshot().revision, base.revision, "{price:?}");
        }
        // The same effective rates are the same calculation.
        let explicit_default =
            ModelPrice::new_with_cache_read("claude-test-*", 3_000_000, 15_000_000, 300_000);
        assert_eq!(explicit_default.snapshot().revision, base.revision);
    }

    // Refutes: a snapshot that keeps only the pattern and prices later from whatever list is
    // loaded then (a hot reload while a stream runs repricing the attempt), and a recorded
    // revision that does not tell the old list from the new one.
    #[test]
    fn a_snapshot_keeps_pricing_by_the_rates_it_was_taken_at() {
        let at_start = ModelPrice::new("m-*", 3_000_000, 15_000_000);
        let snapshot = at_start.snapshot();
        // The list is reloaded with new rates while the stream is still running.
        let reloaded = ModelPrice::new("m-*", 6_000_000, 30_000_000);
        let t = BilledTokens {
            input: 1_000_000,
            cache_write: 500_000,
            cache_write_1h: Some(500_000),
            output: 100_000,
            ..BilledTokens::default()
        };
        // 500k fresh $1.50 + 500k 1h writes $3 + 100k output $1.50.
        assert_eq!(snapshot.cost_microdollars(t), 6_000_000);
        assert_eq!(reloaded.cost_microdollars(t), 12_000_000);
        assert_ne!(snapshot.revision, reloaded.snapshot().revision);
        assert_eq!(snapshot, at_start.snapshot());
    }
}
