//! Per-connection spend, and the limits it enforces.
//!
//! A connection can carry up to five `spend_limits`, one per [`SpendPeriod`].
//! `hour`, `day`, `week` and `month` are rolling windows of 60 minutes, 24 hours,
//! 7 days and 30 days (not calendar periods); `total` counts everything spent
//! since the limit was created or its counter was last reset, with no window.
//! Once the priced spend counted for a connection has reached ANY of its limits,
//! selection treats it as unavailable (reason [`SPEND_CAP`]). A windowed limit
//! frees by itself as old spend leaves its window; a `total` limit never does:
//! raise it, reset the counter or remove it. This tracker is the one place that
//! holds that spend: the data plane adds to it from finished responses, the
//! catalog reads it when it picks connections, and the admin API reads it to show
//! the limits.
//!
//! What it counts, and what it does not:
//! - Priced spend only. A model with no list price (a subscription, a compatible
//!   endpoint, a model its provider declares no price for) counts as 0.
//! - Spend is counted when a response finishes and checked when a request is
//!   routed. A request already in flight is never cut, so a burst can overshoot a
//!   limit by what was in flight when it was reached.
//! - The windows are memory only: the data plane refills them from the request
//!   history at startup ([`SpendTracker::refill`]).
//! - The `total` counter is exact across restarts. It lives here in memory, and
//!   every change is written through a [`TotalStore`] by one writer that always
//!   saves the newest value, within milliseconds of the response that caused it.
//!   Only a crash in that gap can lose the last write. The history refill never
//!   touches it, so a restart cannot count the same spend twice.
//!
//! The spend of a connection outlives the connection's config: removing a
//! connection and adding it back under the same id does not reset its windows or
//! its total counter. Removing or raising a `total` limit keeps the counter
//! running; only [`SpendTracker::reset_total`] zeroes it.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, OnceLock};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use vkdg_core::ConnectionId;

/// Exclusion reason of a connection that has reached a spend limit. It shows in
/// decision records and in the request history.
pub const SPEND_CAP: &str = "spend_cap";

/// Largest amount one limit may carry, in US dollars.
pub const MAX_LIMIT_USD: f64 = 10_000_000.0;
/// Most limits one connection can carry: one per period.
pub const MAX_LIMITS: usize = 5;

/// Spend is kept in one-minute buckets, so a window is exact to the minute.
const BUCKET_MS: i64 = 60_000;
const HOUR_MS: i64 = 3_600_000;
const DAY_MS: i64 = 24 * HOUR_MS;
/// Buckets kept per connection: the longest window (30 days) in minutes plus the
/// two a window edge can touch. This bound alone caps the memory of a ledger at
/// about 700 KB, whatever timestamps it is given.
const MAX_BUCKETS: usize = 43_202;

/// What a limit counts over.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpendPeriod {
    /// The last 60 minutes.
    Hour,
    /// The last 24 hours.
    Day,
    /// The last 7 days.
    Week,
    /// The last 30 days.
    Month,
    /// Everything since the counter was created or last reset.
    Total,
}

impl SpendPeriod {
    /// Every period, shortest window first, `total` last.
    pub const ALL: [Self; MAX_LIMITS] =
        [Self::Hour, Self::Day, Self::Week, Self::Month, Self::Total];

    /// The name used in the config file and the admin API.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Hour => "hour",
            Self::Day => "day",
            Self::Week => "week",
            Self::Month => "month",
            Self::Total => "total",
        }
    }

    /// Length of the rolling window; `None` for `total`, which has none.
    pub fn window_ms(self) -> Option<i64> {
        match self {
            Self::Hour => Some(HOUR_MS),
            Self::Day => Some(DAY_MS),
            Self::Week => Some(7 * DAY_MS),
            Self::Month => Some(30 * DAY_MS),
            Self::Total => None,
        }
    }
}

/// A cap on what one connection may spend over one [`SpendPeriod`].
///
/// Built only by [`SpendLimit::new`], so a value in hand is always valid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpendLimit {
    period: SpendPeriod,
    limit_microdollars: u64,
}

impl SpendLimit {
    /// A cap of `usd` dollars over `period`.
    ///
    /// # Errors
    /// A message naming what is out of range: `usd` must be a finite number of
    /// at least one microdollar and at most [`MAX_LIMIT_USD`].
    pub fn new(period: SpendPeriod, usd: f64) -> Result<Self, String> {
        if !usd.is_finite() || usd <= 0.0 {
            return Err("usd must be a number greater than 0".to_owned());
        }
        if usd > MAX_LIMIT_USD {
            return Err(format!("usd must be at most {MAX_LIMIT_USD}, got {usd}"));
        }
        // Rounded, not truncated: 19.99 is 19_989_999.999... microdollars as a float.
        // `usd` is positive and at most ten million here, so the cast cannot overflow.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let limit_microdollars = (usd * 1_000_000.0).round() as u64;
        if limit_microdollars == 0 {
            return Err(format!(
                "usd {usd} is below the smallest amount that can be tracked, 0.000001"
            ));
        }
        Ok(Self {
            period,
            limit_microdollars,
        })
    }

    pub fn period(self) -> SpendPeriod {
        self.period
    }

    /// The cap in microdollars, at least 1.
    pub fn limit_microdollars(self) -> u64 {
        self.limit_microdollars
    }

    /// The cap in US dollars, for display.
    pub fn limit_usd(self) -> f64 {
        microdollars_to_usd(self.limit_microdollars)
    }
}

/// The limits of one connection: at most one per period, in period order.
///
/// Built only by [`SpendLimits::new`], so a value in hand is always valid.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SpendLimits(Vec<SpendLimit>);

impl SpendLimits {
    /// Check and build the limits of a connection from `(period, usd)` pairs.
    ///
    /// # Errors
    /// A message naming the period at fault: a period given twice, more than
    /// [`MAX_LIMITS`] entries, or an amount [`SpendLimit::new`] refuses.
    pub fn new(entries: impl IntoIterator<Item = (SpendPeriod, f64)>) -> Result<Self, String> {
        let mut limits: Vec<SpendLimit> = Vec::new();
        for (period, usd) in entries {
            if limits.len() >= MAX_LIMITS {
                return Err(format!(
                    "at most {MAX_LIMITS} limits are allowed, one per period"
                ));
            }
            if limits.iter().any(|limit| limit.period == period) {
                return Err(format!(
                    "{}: more than one limit for this period",
                    period.as_str()
                ));
            }
            let limit = SpendLimit::new(period, usd)
                .map_err(|reason| format!("{}: {reason}", period.as_str()))?;
            limits.push(limit);
        }
        limits.sort_by_key(|limit| limit.period);
        Ok(Self(limits))
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The limits, shortest period first.
    pub fn iter(&self) -> std::slice::Iter<'_, SpendLimit> {
        self.0.iter()
    }

    /// The limit on `period`, when there is one.
    pub fn get(&self, period: SpendPeriod) -> Option<SpendLimit> {
        self.0.iter().find(|limit| limit.period == period).copied()
    }

    pub fn has_total(&self) -> bool {
        self.get(SpendPeriod::Total).is_some()
    }
}

impl<'a> IntoIterator for &'a SpendLimits {
    type Item = &'a SpendLimit;
    type IntoIter = std::slice::Iter<'a, SpendLimit>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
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

/// The running total of a connection that has a `total` limit (or had one).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TotalCounter {
    /// Priced spend counted since `since_ms`, in microdollars.
    pub spent_microdollars: u64,
    /// When counting began: the moment the first `total` limit was set, or the
    /// last reset (UTC milliseconds).
    pub since_ms: i64,
    /// When the counter was last reset by hand (UTC milliseconds); `None` if never.
    pub reset_at_ms: Option<i64>,
}

impl TotalCounter {
    /// A counter at zero that starts counting at `now_ms`.
    pub fn started(now_ms: i64) -> Self {
        Self {
            spent_microdollars: 0,
            since_ms: now_ms,
            reset_at_ms: None,
        }
    }

    /// The spend in US dollars, for display.
    pub fn spent_usd(&self) -> f64 {
        microdollars_to_usd(self.spent_microdollars)
    }
}

/// Where `total` counters are saved, so they survive a restart.
///
/// Called off the request path (on the blocking pool), never with the tracker's
/// lock held.
pub trait TotalStore: Send + Sync {
    /// Every saved counter, read once at startup.
    ///
    /// # Errors
    /// A message when the store cannot be read.
    fn load_totals(&self) -> Result<Vec<(ConnectionId, TotalCounter)>, String>;

    /// Save the counter of `id`, replacing what was saved for it.
    ///
    /// # Errors
    /// A message when the write fails; the tracker retries on the next spend.
    fn save_total(&self, id: &ConnectionId, counter: &TotalCounter) -> Result<(), String>;
}

/// Where a connection stands against one limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LimitStatus {
    pub limit: SpendLimit,
    /// Spend counted inside the window (or since the counter began, for `total`),
    /// in microdollars.
    pub spent_microdollars: u64,
    /// The spend has reached the limit.
    pub capped: bool,
    /// While a windowed limit is capped: seconds until enough old spend has left
    /// its window for the spend to drop under the limit, at least 1. `None` while
    /// under the limit, and always `None` for `total`, which never frees by itself.
    pub resets_in_secs: Option<u64>,
    /// `total` only: when its counter began counting (UTC milliseconds).
    pub since_ms: Option<i64>,
}

impl LimitStatus {
    fn unspent(limit: SpendLimit) -> Self {
        Self {
            limit,
            spent_microdollars: 0,
            capped: false,
            resets_in_secs: None,
            since_ms: None,
        }
    }

    /// The spend in US dollars, for display.
    pub fn spent_usd(&self) -> f64 {
        microdollars_to_usd(self.spent_microdollars)
    }

    /// What is left before the limit, in US dollars; 0 once it is reached.
    pub fn remaining_usd(&self) -> f64 {
        microdollars_to_usd(
            self.limit
                .limit_microdollars
                .saturating_sub(self.spent_microdollars),
        )
    }
}

/// Where a connection stands against every limit it has, in period order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SpendStatus {
    pub limits: Vec<LimitStatus>,
}

impl SpendStatus {
    /// A connection with no spend counted against `limits`.
    pub fn unspent(limits: &SpendLimits) -> Self {
        Self {
            limits: limits.iter().copied().map(LimitStatus::unspent).collect(),
        }
    }

    /// Some limit has been reached, so the connection takes no requests.
    pub fn capped(&self) -> bool {
        self.limits.iter().any(|limit| limit.capped)
    }

    /// The reached limit that decides when the connection takes requests again:
    /// a `total` limit if one is reached (it never frees by itself), else the
    /// window that frees last. `None` while no limit is reached.
    pub fn blocking(&self) -> Option<&LimitStatus> {
        let total = self
            .limits
            .iter()
            .find(|limit| limit.capped && limit.limit.period == SpendPeriod::Total);
        total.or_else(|| {
            self.limits
                .iter()
                .filter(|limit| limit.capped)
                .max_by_key(|limit| limit.resets_in_secs)
        })
    }

    /// Seconds until the connection takes requests again; `None` while it does,
    /// and while the limit that blocks it is a `total` one that never frees by
    /// itself (see [`SpendStatus::blocking`]).
    pub fn resets_in_secs(&self) -> Option<u64> {
        self.blocking()?.resets_in_secs
    }
}

/// What every connection has spent lately, and the limits in force.
///
/// Cheap to share: one short mutex, held for the length of a map lookup and, when
/// asked for a status, a sum over at most the buckets of each window.
#[derive(Default)]
pub struct SpendTracker {
    state: Arc<Mutex<State>>,
    persist: OnceLock<Arc<Persist>>,
}

#[derive(Default)]
struct State {
    limits: HashMap<ConnectionId, SpendLimits>,
    ledgers: HashMap<ConnectionId, Ledger>,
    totals: HashMap<ConnectionId, Total>,
}

/// A `total` counter and how many times it changed, so a save knows whether it
/// has the newest value already.
struct Total {
    counter: TotalCounter,
    version: u64,
}

impl Total {
    fn new(counter: TotalCounter) -> Self {
        Self {
            counter,
            version: 1,
        }
    }

    fn add(&mut self, microdollars: u64) {
        self.counter.spent_microdollars =
            self.counter.spent_microdollars.saturating_add(microdollars);
        self.version += 1;
    }

    fn reset(&mut self, now_ms: i64) {
        self.counter = TotalCounter {
            spent_microdollars: 0,
            since_ms: now_ms,
            reset_at_ms: Some(now_ms),
        };
        self.version += 1;
    }
}

impl State {
    fn status(&self, id: &ConnectionId, limits: &SpendLimits, now_ms: i64) -> SpendStatus {
        SpendStatus {
            limits: limits
                .iter()
                .map(|limit| self.limit_status(id, *limit, now_ms))
                .collect(),
        }
    }

    fn limit_status(&self, id: &ConnectionId, limit: SpendLimit, now_ms: i64) -> LimitStatus {
        let cap = u128::from(limit.limit_microdollars);
        let Some(window_ms) = limit.period.window_ms() else {
            let counter = self.totals.get(id).map(|total| total.counter);
            let spent = counter.map_or(0, |counter| counter.spent_microdollars);
            return LimitStatus {
                limit,
                spent_microdollars: spent,
                capped: u128::from(spent) >= cap,
                resets_in_secs: None,
                since_ms: counter.map(|counter| counter.since_ms),
            };
        };
        let Some(ledger) = self.ledgers.get(id) else {
            return LimitStatus::unspent(limit);
        };
        let since_ms = now_ms.saturating_sub(window_ms);
        let spent = ledger.spent_since(since_ms);
        let capped = spent >= cap;
        let resets_in_secs = capped
            .then(|| ledger.frees_at_ms(since_ms, window_ms, cap))
            .flatten()
            .map(|at_ms| secs_until(at_ms, now_ms));
        LimitStatus {
            limit,
            spent_microdollars: u64::try_from(spent).unwrap_or(u64::MAX),
            capped,
            resets_in_secs,
            since_ms: None,
        }
    }
}

impl SpendTracker {
    /// Replace the limits in force: a config reload or a console save. What was
    /// spent is kept, so an edit never hands out a fresh allowance. A connection
    /// that now has a `total` limit and no counter gets one, counting from now;
    /// one that lost its `total` limit keeps its counter and keeps counting.
    pub fn set_limits(&self, limits: HashMap<ConnectionId, SpendLimits>) {
        let now = now_ms();
        let created: Vec<ConnectionId> = {
            let mut state = self.state.lock();
            let created: Vec<ConnectionId> = limits
                .iter()
                .filter(|(id, set)| set.has_total() && !state.totals.contains_key(*id))
                .map(|(id, _)| id.clone())
                .collect();
            for id in &created {
                state
                    .totals
                    .insert(id.clone(), Total::new(TotalCounter::started(now)));
            }
            state.limits = limits;
            created
        };
        for id in &created {
            self.save_soon(id);
        }
    }

    /// Count `microdollars` that `id` spent just now: a finished response. The
    /// windows get it at `at_ms` (UTC milliseconds), and so does the `total`
    /// counter when the connection has one. Zero is ignored.
    pub fn record(&self, id: &ConnectionId, microdollars: u64, at_ms: i64) {
        if microdollars == 0 {
            return;
        }
        let counted = {
            let mut state = self.state.lock();
            state
                .ledgers
                .entry(id.clone())
                .or_default()
                .add(at_ms, microdollars);
            state
                .totals
                .get_mut(id)
                .map(|total| total.add(microdollars))
                .is_some()
        };
        if counted {
            self.save_soon(id);
        }
    }

    /// Count `microdollars` spent in the past, read back from the request history
    /// after a restart: into the windows only. The `total` counter is not touched,
    /// because it was saved with that spend already. `at_ms` may be older than
    /// what is already counted: the refill reads newest first. Zero is ignored.
    pub fn refill(&self, id: &ConnectionId, microdollars: u64, at_ms: i64) {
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

    /// Where `id` stands against the limits in force; `None` when it has none.
    pub fn status(&self, id: &ConnectionId, now_ms: i64) -> Option<SpendStatus> {
        let state = self.state.lock();
        let limits = state.limits.get(id)?;
        Some(state.status(id, limits, now_ms))
    }

    /// Where `id` stands against `limits`, which need not be the ones in force: a
    /// view built from a config snapshot that has not been applied yet.
    pub fn status_against(
        &self,
        id: &ConnectionId,
        limits: &SpendLimits,
        now_ms: i64,
    ) -> SpendStatus {
        self.state.lock().status(id, limits, now_ms)
    }

    /// Every connection at or over a limit right now. Empty, without looking at
    /// any spend, while no limit is configured.
    pub fn capped(&self, now_ms: i64) -> Vec<(ConnectionId, SpendStatus)> {
        let state = self.state.lock();
        state
            .limits
            .iter()
            .filter_map(|(id, limits)| {
                let status = state.status(id, limits, now_ms);
                status.capped().then(|| (id.clone(), status))
            })
            .collect()
    }

    /// What `id` spent over `period` as of `now_ms`, whatever limits are set.
    pub fn spent(&self, id: &ConnectionId, period: SpendPeriod, now_ms: i64) -> u64 {
        let state = self.state.lock();
        match period.window_ms() {
            None => state
                .totals
                .get(id)
                .map_or(0, |total| total.counter.spent_microdollars),
            Some(window_ms) => state.ledgers.get(id).map_or(0, |ledger| {
                u64::try_from(ledger.spent_since(now_ms.saturating_sub(window_ms)))
                    .unwrap_or(u64::MAX)
            }),
        }
    }

    /// The `total` counter of `id`, when it has one.
    pub fn total(&self, id: &ConnectionId) -> Option<TotalCounter> {
        self.state.lock().totals.get(id).map(|total| total.counter)
    }

    /// Zero the `total` counter of `id` and start counting from `now_ms`. Returns
    /// the new counter, or `None` when `id` has no counter. The reset is saved
    /// before this returns.
    ///
    /// # Errors
    /// A message when the reset could not be saved. The counter is zero in memory
    /// regardless, and the save is retried on the next spend; a restart before
    /// that would bring the old value back.
    pub fn reset_total(
        &self,
        id: &ConnectionId,
        now_ms: i64,
    ) -> Result<Option<TotalCounter>, String> {
        let counter = {
            let mut state = self.state.lock();
            let Some(total) = state.totals.get_mut(id) else {
                return Ok(None);
            };
            total.reset(now_ms);
            total.counter
        };
        if let Some(persist) = self.persist.get() {
            persist.flush(id)?;
        }
        Ok(Some(counter))
    }

    /// Start saving `total` counters to `store`, and load the ones it holds. A
    /// loaded counter replaces the one in memory for its connection. Call it
    /// before the limits are set and before anything is served; the count of
    /// counters loaded is returned.
    ///
    /// # Errors
    /// A message when the store cannot be read, or one is already attached. The
    /// tracker is then left as it was.
    pub fn attach_store(&self, store: Arc<dyn TotalStore>) -> Result<usize, String> {
        if self.persist.get().is_some() {
            return Err("a spend total store is already attached".to_owned());
        }
        let rows = store.load_totals()?;
        let persist = Arc::new(Persist {
            store,
            state: Arc::clone(&self.state),
            saved: Mutex::default(),
            scheduled: Mutex::default(),
        });
        let mut saved = persist.saved.lock();
        let mut state = self.state.lock();
        for (id, counter) in &rows {
            state.totals.insert(
                id.clone(),
                Total {
                    counter: *counter,
                    version: 0,
                },
            );
            saved.insert(id.clone(), 0);
        }
        // Counters made before the store was attached are not on disk yet.
        let unsaved: Vec<ConnectionId> = state
            .totals
            .iter()
            .filter(|(id, total)| !saved.get(*id).is_some_and(|v| *v >= total.version))
            .map(|(id, _)| id.clone())
            .collect();
        drop(state);
        drop(saved);
        self.persist
            .set(persist)
            .map_err(|_| "a spend total store is already attached".to_owned())?;
        for id in &unsaved {
            self.save_soon(id);
        }
        Ok(rows.len())
    }

    /// Save every counter that is not saved yet, now. The data plane saves off
    /// the request path as spend arrives; this is for a caller that must be sure
    /// (a shutdown, a test).
    ///
    /// # Errors
    /// The first message of a save that failed; the others are still attempted.
    pub fn flush(&self) -> Result<(), String> {
        let Some(persist) = self.persist.get() else {
            return Ok(());
        };
        let ids: Vec<ConnectionId> = self.state.lock().totals.keys().cloned().collect();
        let mut first_error = None;
        for id in &ids {
            if let Err(error) = persist.flush(id) {
                if first_error.is_none() {
                    first_error = Some(error);
                }
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    fn save_soon(&self, id: &ConnectionId) {
        if let Some(persist) = self.persist.get() {
            persist.schedule(id);
        }
    }
}

/// Writes `total` counters to their store: one save at a time, always the newest
/// value, so a slow write can never land after a newer one.
struct Persist {
    store: Arc<dyn TotalStore>,
    state: Arc<Mutex<State>>,
    /// The version of each counter as last saved. Held across a save, which is
    /// what keeps saves from overlapping or landing out of order.
    saved: Mutex<HashMap<ConnectionId, u64>>,
    /// Counters with a save scheduled that has not started yet. A burst of spend
    /// on one connection schedules one save, not one per response.
    scheduled: Mutex<HashSet<ConnectionId>>,
}

impl Persist {
    /// Save the counter of `id` unless its newest value is saved already.
    fn flush(&self, id: &ConnectionId) -> Result<(), String> {
        let mut saved = self.saved.lock();
        let (counter, version) = {
            let state = self.state.lock();
            let Some(total) = state.totals.get(id) else {
                return Ok(());
            };
            (total.counter, total.version)
        };
        if saved.get(id).is_some_and(|written| *written >= version) {
            return Ok(());
        }
        self.store.save_total(id, &counter)?;
        saved.insert(id.clone(), version);
        Ok(())
    }

    /// Save the counter of `id` soon, off the caller's thread when there is a
    /// runtime to hand it to.
    fn schedule(self: &Arc<Self>, id: &ConnectionId) {
        if !self.scheduled.lock().insert(id.clone()) {
            return;
        }
        let persist = Arc::clone(self);
        let id = id.clone();
        let job = move || {
            // Before reading: a change after this point schedules its own save.
            persist.scheduled.lock().remove(&id);
            if let Err(error) = persist.flush(&id) {
                tracing::warn!(
                    connection = %id.0,
                    %error,
                    "spend total not saved; it is retried on the next spend"
                );
            }
        };
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => drop(runtime.spawn_blocking(job)),
            Err(_) => job(),
        }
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
    /// edge counts whole, so a limit never frees capacity early. Summed wide: the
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
