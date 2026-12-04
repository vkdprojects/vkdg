//! Rolling per-connection spend, and the cap it enforces.
//!
//! A connection can carry a `spend_limit`. Once the priced spend counted for it
//! inside the trailing window reaches the limit, selection treats it as
//! unavailable (reason [`SPEND_CAP`]) until old spend leaves the window. This
//! tracker is the one place that holds that spend: the data plane adds to it
//! from finished responses, the catalog reads it when it picks connections, and
//! the admin API reads it to show the cap.
//!
//! What it counts, and what it does not:
//! - Priced spend only. A model with no list price (a subscription, a compatible
//!   endpoint, a model its provider declares no price for) counts as 0.
//! - Spend is counted when a response finishes and checked when a request is
//!   routed. A request already in flight is never cut, so a burst can overshoot
//!   a cap by what was in flight when it was reached.
//! - Memory only. The data plane refills it from the request history at startup.
//!
//! The spend of a connection outlives the connection's config: removing a
//! connection and adding it back under the same id does not reset its window.

use std::collections::{HashMap, VecDeque};

use parking_lot::Mutex;
use vkdg_core::ConnectionId;

/// Exclusion reason of a connection that has reached its cap. It shows in
/// decision records and in the request history.
pub const SPEND_CAP: &str = "spend_cap";

/// Window of a `spend_limit` that names none.
pub const DEFAULT_WINDOW_HOURS: u32 = 24;
/// Shortest window a cap may use.
pub const MIN_WINDOW_HOURS: u32 = 1;
/// Longest window a cap may use: 720 hours, 30 days.
pub const MAX_WINDOW_HOURS: u32 = 720;

/// Spend is kept in one-minute buckets, so a window is exact to the minute.
const BUCKET_MS: i64 = 60_000;
const HOUR_MS: i64 = 3_600_000;
/// Buckets kept per connection: the longest window in minutes (720 * 60) plus the
/// two a window edge can touch. This bound alone caps the memory of a ledger at
/// about 700 KB, whatever timestamps it is given.
const MAX_BUCKETS: usize = 43_202;

/// A cap on what one connection may spend inside a trailing window.
///
/// Built only by [`SpendLimit::new`], so a value in hand is always valid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpendLimit {
    limit_microdollars: u64,
    window_hours: u32,
}

impl SpendLimit {
    /// A cap of `usd` dollars over the trailing `window_hours`.
    ///
    /// # Errors
    /// A message naming the field that is out of range: `usd` must be a finite
    /// number of at least one microdollar, `window_hours` must be 1 to 720.
    pub fn new(usd: f64, window_hours: u32) -> Result<Self, String> {
        if !usd.is_finite() || usd <= 0.0 {
            return Err("usd must be a number greater than 0".to_owned());
        }
        // Rounded, not truncated: 19.99 is 19_989_999.999... microdollars as a float.
        // The cast saturates for an absurdly large cap, and `usd` is positive here.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let limit_microdollars = (usd * 1_000_000.0).round() as u64;
        if limit_microdollars == 0 {
            return Err(format!(
                "usd {usd} is below the smallest amount that can be tracked, 0.000001"
            ));
        }
        if !(MIN_WINDOW_HOURS..=MAX_WINDOW_HOURS).contains(&window_hours) {
            return Err(format!(
                "window_hours must be between {MIN_WINDOW_HOURS} and {MAX_WINDOW_HOURS}, \
                 got {window_hours}"
            ));
        }
        Ok(Self {
            limit_microdollars,
            window_hours,
        })
    }

    /// The cap in microdollars, at least 1.
    pub fn limit_microdollars(self) -> u64 {
        self.limit_microdollars
    }

    /// The cap in US dollars, for display.
    pub fn limit_usd(self) -> f64 {
        microdollars_to_usd(self.limit_microdollars)
    }

    pub fn window_hours(self) -> u32 {
        self.window_hours
    }

    fn window_ms(self) -> i64 {
        i64::from(self.window_hours) * HOUR_MS
    }
}

/// Microdollars as US dollars, for display. Exact below 2^53 microdollars (about
/// nine billion dollars); beyond that the low bits go, which no display shows.
#[allow(clippy::cast_precision_loss)]
pub fn microdollars_to_usd(microdollars: u64) -> f64 {
    microdollars as f64 / 1_000_000.0
}

/// Current time as UTC milliseconds: the clock the tracker is read and fed with.
pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// Where a connection stands against a cap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpendStatus {
    pub limit: SpendLimit,
    /// Spend counted inside the window, in microdollars.
    pub spent_microdollars: u64,
    /// The spend has reached the limit.
    pub capped: bool,
    /// While capped: seconds until enough old spend has left the window for the
    /// spend to drop under the limit, at least 1. `None` while under the cap.
    pub resets_in_secs: Option<u64>,
}

impl SpendStatus {
    /// A connection with no spend counted against `limit`.
    pub fn unspent(limit: SpendLimit) -> Self {
        Self {
            limit,
            spent_microdollars: 0,
            capped: false,
            resets_in_secs: None,
        }
    }

    /// The spend in US dollars, for display.
    pub fn spent_usd(&self) -> f64 {
        microdollars_to_usd(self.spent_microdollars)
    }
}

/// What every connection has spent lately, and the caps in force.
///
/// Cheap to share: one short mutex, held for the length of a map lookup and, when
/// asked for a status, a sum over at most the buckets of one window.
#[derive(Default)]
pub struct SpendTracker {
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    limits: HashMap<ConnectionId, SpendLimit>,
    ledgers: HashMap<ConnectionId, Ledger>,
}

impl State {
    fn status(&self, id: &ConnectionId, limit: SpendLimit, now_ms: i64) -> SpendStatus {
        let Some(ledger) = self.ledgers.get(id) else {
            return SpendStatus::unspent(limit);
        };
        let window_ms = limit.window_ms();
        let since_ms = now_ms.saturating_sub(window_ms);
        let spent = ledger.spent_since(since_ms);
        let cap = u128::from(limit.limit_microdollars);
        let capped = spent >= cap;
        let resets_in_secs = capped
            .then(|| ledger.frees_at_ms(since_ms, window_ms, cap))
            .flatten()
            .map(|at_ms| secs_until(at_ms, now_ms));
        SpendStatus {
            limit,
            spent_microdollars: u64::try_from(spent).unwrap_or(u64::MAX),
            capped,
            resets_in_secs,
        }
    }
}

impl SpendTracker {
    /// Replace the caps in force: a config reload. What was spent is kept, so an
    /// edit of the config never hands out a fresh allowance.
    pub fn set_limits(&self, limits: HashMap<ConnectionId, SpendLimit>) {
        self.state.lock().limits = limits;
    }

    /// The cap of `id`, when it has one.
    pub fn limit(&self, id: &ConnectionId) -> Option<SpendLimit> {
        self.state.lock().limits.get(id).copied()
    }

    /// Count `microdollars` spent on `id` at `at_ms` (UTC milliseconds). Zero is
    /// ignored. `at_ms` may be older than what is already counted: a restart
    /// refills the tracker newest first.
    pub fn record(&self, id: &ConnectionId, microdollars: u64, at_ms: i64) {
        if microdollars == 0 {
            return;
        }
        self.state
            .lock()
            .ledgers
            .entry(id.clone())
            .or_default()
            .add(at_ms, microdollars);
    }

    /// Where `id` stands against the cap in force; `None` when it has none.
    pub fn status(&self, id: &ConnectionId, now_ms: i64) -> Option<SpendStatus> {
        let state = self.state.lock();
        let limit = *state.limits.get(id)?;
        Some(state.status(id, limit, now_ms))
    }

    /// Where `id` stands against `limit`, which need not be the cap in force: a
    /// view built from a config snapshot that has not been applied yet.
    pub fn status_against(&self, id: &ConnectionId, limit: SpendLimit, now_ms: i64) -> SpendStatus {
        self.state.lock().status(id, limit, now_ms)
    }

    /// Every connection at or over its cap right now. Empty, without looking at
    /// any spend, while no cap is configured.
    pub fn capped(&self, now_ms: i64) -> Vec<(ConnectionId, SpendStatus)> {
        let state = self.state.lock();
        state
            .limits
            .iter()
            .filter_map(|(id, limit)| {
                let status = state.status(id, *limit, now_ms);
                status.capped.then(|| (id.clone(), status))
            })
            .collect()
    }
}

/// Whole seconds from `now_ms` to `at_ms`, rounded up and at least 1: a client
/// told to wait this long is past the moment capacity returns.
fn secs_until(at_ms: i64, now_ms: i64) -> u64 {
    u64::try_from(at_ms.saturating_sub(now_ms))
        .unwrap_or(0)
        .div_ceil(1_000)
        .max(1)
}

#[derive(Debug, Clone, Copy)]
struct Bucket {
    start_ms: i64,
    microdollars: u64,
}

impl Bucket {
    fn end_ms(self) -> i64 {
        self.start_ms.saturating_add(BUCKET_MS)
    }
}

/// The spend of one connection, a bucket per minute, oldest first.
#[derive(Default)]
struct Ledger {
    buckets: VecDeque<Bucket>,
}

impl Ledger {
    fn add(&mut self, at_ms: i64, microdollars: u64) {
        // Floor to the minute without arithmetic that can overflow.
        let start_ms = at_ms.saturating_sub(at_ms.rem_euclid(BUCKET_MS));
        match self.buckets.binary_search_by_key(&start_ms, |b| b.start_ms) {
            Ok(at) => {
                let bucket = &mut self.buckets[at];
                bucket.microdollars = bucket.microdollars.saturating_add(microdollars);
            }
            Err(at) => {
                self.buckets.insert(
                    at,
                    Bucket {
                        start_ms,
                        microdollars,
                    },
                );
                if self.buckets.len() > MAX_BUCKETS {
                    self.buckets.pop_front();
                }
            }
        }
    }

    /// Spend in the buckets that end after `since_ms`. A bucket straddling the
    /// edge counts whole, so a cap never frees capacity early. Summed wide: the
    /// total of saturated buckets cannot wrap to a small number.
    fn spent_since(&self, since_ms: i64) -> u128 {
        self.buckets
            .iter()
            .rev()
            .take_while(|b| b.end_ms() > since_ms)
            .map(|b| u128::from(b.microdollars))
            .sum()
    }

    /// The moment a window of `window_ms` holds less than `cap`, once the oldest
    /// buckets have left it; `None` when it already does. `since_ms` is the start
    /// of the window now.
    fn frees_at_ms(&self, since_ms: i64, window_ms: i64, cap: u128) -> Option<i64> {
        let mut remaining = self.spent_since(since_ms);
        if remaining < cap {
            return None;
        }
        for bucket in self.buckets.iter().skip_while(|b| b.end_ms() <= since_ms) {
            remaining -= u128::from(bucket.microdollars);
            if remaining < cap {
                return Some(bucket.end_ms().saturating_add(window_ms));
            }
        }
        None
    }
}

#[cfg(test)]
mod tests;
