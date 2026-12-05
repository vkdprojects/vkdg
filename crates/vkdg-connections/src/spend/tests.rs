//! Window math for every period, the `total` counter and its persistence, and
//! catalog enforcement of spend limits. Times are fixed numbers, never the wall
//! clock, except where the catalog reads the clock itself.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};

use vkdg_core::CapabilitySet;

use super::*;
use crate::catalog::ConnectionCatalog;
use crate::connection::{AuthKind, ConnectionConfig, ProviderKind};

/// A minute boundary, so bucket edges are easy to reason about.
const T0: i64 = 28_333_334 * 60_000;
const MIN: i64 = 60_000;
const HOUR: i64 = 3_600_000;
const DAY: i64 = 24 * HOUR;
const USD: u64 = 1_000_000;

fn id(name: &str) -> ConnectionId {
    ConnectionId(name.to_owned())
}

fn limits(entries: &[(SpendPeriod, f64)]) -> SpendLimits {
    SpendLimits::new(entries.iter().copied()).expect("valid limits")
}

fn limit_on(period: SpendPeriod, usd: f64) -> SpendLimits {
    limits(&[(period, usd)])
}

/// A tracker with `set` in force on connection `name`.
fn limited(name: &str, set: SpendLimits) -> SpendTracker {
    let tracker = SpendTracker::default();
    tracker.set_limits(HashMap::from([(id(name), set)]));
    tracker
}

/// The first limit of `name`, as the tracker reads it at `now`.
fn first(tracker: &SpendTracker, name: &str, now: i64) -> LimitStatus {
    tracker.status(&id(name), now).expect("limited").limits[0]
}

// Plausible wrong impl: windows of the wrong length (a month taken as 31 days or a calendar
// month, a day as "until midnight", a week as "since Monday"), or one window shared by every
// period. Each period frees exactly its own length after the minute of the spend ends.
#[test]
fn each_period_is_a_trailing_window_of_its_own_length() {
    for (period, window) in [
        (SpendPeriod::Hour, HOUR),
        (SpendPeriod::Day, DAY),
        (SpendPeriod::Week, 7 * DAY),
        (SpendPeriod::Month, 30 * DAY),
    ] {
        let tracker = limited("a", limit_on(period, 1.0));
        tracker.record(&id("a"), USD, T0);
        let edge = T0 + MIN + window;
        assert!(
            first(&tracker, "a", edge - 1).capped,
            "{period:?} still counts one millisecond before its edge"
        );
        let freed = first(&tracker, "a", edge);
        assert_eq!(
            (freed.capped, freed.spent_microdollars, freed.resets_in_secs),
            (false, 0, None),
            "{period:?}"
        );
        let wait = u64::try_from((MIN + window) / 1_000).unwrap();
        assert_eq!(
            first(&tracker, "a", T0).resets_in_secs,
            Some(wait),
            "{period:?}"
        );
    }
    // The lengths themselves, as the contract states them: 60 minutes, 24 hours, 7 days,
    // 30 days, and no window at all for the total.
    let lengths = SpendPeriod::ALL.map(SpendPeriod::window_ms);
    assert_eq!(
        lengths,
        [
            Some(3_600_000),
            Some(86_400_000),
            Some(604_800_000),
            Some(2_592_000_000),
            None
        ]
    );
}

// Plausible wrong impl: a tumbling window (reset at a fixed boundary) or one anchored at the
// first spend. $6 at hour 0 and $6 at hour 13 are $12 inside any trailing 24 hours: the limit
// holds at hour 13 and frees only once the first $6 has left the window.
#[test]
fn spend_expires_from_a_trailing_window_not_a_fixed_one() {
    let tracker = limited("a", limit_on(SpendPeriod::Day, 10.0));
    tracker.record(&id("a"), 6 * USD, T0);
    tracker.record(&id("a"), 6 * USD, T0 + 13 * HOUR);

    let busy = first(&tracker, "a", T0 + 13 * HOUR);
    assert!(busy.capped);
    assert_eq!(busy.spent_microdollars, 12 * USD);
    // The first $6 leaves 24 hours after its minute ends: 11 hours and a minute from now.
    assert_eq!(busy.resets_in_secs, Some(11 * 3_600 + 60));

    // One millisecond earlier it still counts; at the edge the second $6 stands alone.
    let edge = T0 + MIN + DAY;
    assert!(first(&tracker, "a", edge - 1).capped);
    let freed = first(&tracker, "a", edge);
    assert_eq!(
        (freed.capped, freed.spent_microdollars, freed.resets_in_secs),
        (false, 6 * USD, None)
    );
}

// Plausible wrong impl: truncating the wait, so a client told "0 seconds" retries at once and
// is refused again.
#[test]
fn the_wait_rounds_up_and_is_never_zero() {
    let tracker = limited("a", limit_on(SpendPeriod::Hour, 1.0));
    tracker.record(&id("a"), USD, T0);
    let leaves = T0 + MIN + HOUR;
    let wait = |now| first(&tracker, "a", now).resets_in_secs;
    assert_eq!(wait(leaves - 1), Some(1));
    assert_eq!(wait(leaves - 1_001), Some(2));
    assert_eq!(wait(T0), Some(3_660));
}

// Plausible wrong impl: one shared window (or one per provider), so an account's spend caps
// its siblings, or the sibling's idle capacity hides the account that is over.
#[test]
fn spend_is_counted_per_connection() {
    let tracker = SpendTracker::default();
    tracker.set_limits(HashMap::from([
        (id("a"), limit_on(SpendPeriod::Day, 5.0)),
        (id("b"), limit_on(SpendPeriod::Day, 5.0)),
    ]));
    tracker.record(&id("a"), 7 * USD, T0);
    tracker.record(&id("b"), 2 * USD, T0);

    let capped = tracker.capped(T0);
    assert_eq!(capped.len(), 1);
    assert_eq!(capped[0].0, id("a"));
    let sibling = first(&tracker, "b", T0);
    assert_eq!(
        (sibling.capped, sibling.spent_microdollars),
        (false, 2 * USD)
    );
}

// Plausible wrong impl: `>` instead of `>=`, so a connection that spent exactly its limit
// still takes requests.
#[test]
fn reaching_the_limit_exactly_is_capped() {
    for period in [SpendPeriod::Day, SpendPeriod::Total] {
        let tracker = limited("a", limit_on(period, 10.0));
        tracker.record(&id("a"), 10 * USD - 1, T0);
        assert!(!first(&tracker, "a", T0).capped, "{period:?}");
        tracker.record(&id("a"), 1, T0);
        assert!(first(&tracker, "a", T0).capped, "{period:?}");
    }
}

// Plausible wrong impl: how far a limit is from being reached computed as `limit - spent` in
// u64 (a panic in debug and a wrap to a huge number in release once spend overshoots), or as a
// signed figure that reads "-2" after a burst.
#[test]
fn what_remains_is_the_distance_to_the_limit_and_never_negative() {
    let tracker = limited("a", limit_on(SpendPeriod::Day, 10.0));
    tracker.record(&id("a"), 4 * USD, T0);
    assert!((first(&tracker, "a", T0).remaining_usd() - 6.0).abs() < 1e-9);
    tracker.record(&id("a"), 8 * USD, T0);
    assert!(first(&tracker, "a", T0).remaining_usd().abs() < 1e-9);
}

// Plausible wrong impl: summing in u64 (a debug panic, a wrap to a small number in release) or
// flooring a timestamp with arithmetic that overflows at the extremes. A wrapped sum would
// uncap a connection exactly when its spend is largest. The total counter saturates too.
#[test]
fn counting_is_overflow_safe() {
    let tracker = limited(
        "a",
        limits(&[
            (SpendPeriod::Day, MAX_LIMIT_USD),
            (SpendPeriod::Total, MAX_LIMIT_USD),
        ]),
    );
    tracker.record(&id("a"), u64::MAX, T0);
    tracker.record(&id("a"), u64::MAX, T0 + MIN);
    tracker.record(&id("a"), 5, T0 + MIN);
    let status = tracker.status(&id("a"), T0 + MIN).expect("limited");
    assert!(status.limits.iter().all(|limit| limit.capped));
    assert!(status
        .limits
        .iter()
        .all(|limit| limit.spent_microdollars == u64::MAX));
    assert_eq!(
        tracker.total(&id("a")).map(|c| c.spent_microdollars),
        Some(u64::MAX)
    );

    // Timestamps at the ends of the range neither panic nor disturb what is counted.
    tracker.record(&id("a"), 1, i64::MIN);
    tracker.record(&id("a"), 1, i64::MAX);
    assert!(first(&tracker, "a", T0 + MIN).capped);
    let far = first(&tracker, "a", i64::MAX);
    assert_eq!(far.spent_microdollars, 1);
    assert!(tracker.status(&id("a"), i64::MIN).is_some());
}

// Plausible wrong impl: a ledger that grows with every minute ever spent (a month of steady
// traffic is a 43k-entry queue per connection, for ever), or one that bounds itself by
// dropping what the longest window still needs.
#[test]
fn a_ledger_is_bounded_and_still_covers_the_longest_window() {
    let tracker = limited("a", limit_on(SpendPeriod::Month, 1_000.0));
    let minutes = 50_000;
    for minute in 0..minutes {
        tracker.record(&id("a"), 1, T0 + minute * MIN);
    }
    let newest = T0 + (minutes - 1) * MIN;
    assert!(tracker.state.lock().ledgers[&id("a")].buckets.len() <= MAX_BUCKETS);
    // The last 30 days: 43_200 minutes back from the current one, which counts too.
    assert_eq!(first(&tracker, "a", newest).spent_microdollars, 43_201);
}

// Plausible wrong impl: appending in arrival order while the window scan assumes oldest first.
// The refill after a restart reads the history newest first, and a long stream settles behind
// newer spend; either leaves buckets out of order, the scan stops early and undercounts.
#[test]
fn spend_may_arrive_in_any_order() {
    let spends = [(0, 1), (HOUR, 2), (2 * HOUR, 3)];
    for order in [[0, 1, 2], [2, 1, 0], [1, 2, 0], [1, 0, 2]] {
        let tracker = limited("a", limit_on(SpendPeriod::Day, 100.0));
        for index in order {
            let (offset, dollars): (i64, u64) = spends[index];
            tracker.record(&id("a"), dollars * USD, T0 + offset);
        }
        let spent_at = |now| first(&tracker, "a", now).spent_microdollars;
        assert_eq!(spent_at(T0 + 2 * HOUR), 6 * USD, "{order:?}");
        // A day and a minute after the first spend only the later two remain.
        assert_eq!(spent_at(T0 + MIN + DAY), 5 * USD, "{order:?}");
    }
}

// Plausible wrong impl: applying new limits rebuilds the tracker, so every config edit (and
// every console save, which publishes a new snapshot) zeroes what was spent and reopens a
// capped connection.
#[test]
fn replacing_limits_keeps_what_was_spent() {
    let tracker = limited("a", limit_on(SpendPeriod::Day, 10.0));
    tracker.record(&id("a"), 12 * USD, T0);
    assert!(first(&tracker, "a", T0).capped);

    tracker.set_limits(HashMap::from([(id("a"), limit_on(SpendPeriod::Day, 50.0))]));
    let raised = first(&tracker, "a", T0);
    assert_eq!(
        (raised.capped, raised.spent_microdollars),
        (false, 12 * USD)
    );

    tracker.set_limits(HashMap::from([(id("a"), limit_on(SpendPeriod::Day, 10.0))]));
    assert!(first(&tracker, "a", T0).capped);

    // A different period set sees the same spend through its own window.
    tracker.set_limits(HashMap::from([(
        id("a"),
        limit_on(SpendPeriod::Week, 11.0),
    )]));
    assert!(first(&tracker, "a", T0).capped);

    tracker.set_limits(HashMap::new());
    assert!(tracker.status(&id("a"), T0).is_none());
    assert!(matches!(tracker.capped(T0).as_slice(), []));
}

// Plausible wrong impl: spend alone excludes a connection although no limit is configured.
#[test]
fn spend_without_a_limit_is_never_capped() {
    let tracker = SpendTracker::default();
    tracker.record(&id("a"), 1_000_000 * USD, T0);
    assert!(matches!(tracker.capped(T0).as_slice(), []));
    assert!(tracker.status(&id("a"), T0).is_none());
    assert_eq!(
        tracker.spent(&id("a"), SpendPeriod::Day, T0),
        1_000_000 * USD
    );
}

// Plausible wrong impl: windows that only start counting once a limit exists, so a limit added
// from the console on a connection that has been spending all day reads $0 spent and lets the
// rest of the day through.
#[test]
fn a_windowed_limit_added_later_sees_the_spend_already_made() {
    let tracker = SpendTracker::default();
    tracker.record(&id("a"), 8 * USD, T0);
    tracker.set_limits(HashMap::from([(id("a"), limit_on(SpendPeriod::Day, 5.0))]));
    let status = first(&tracker, "a", T0 + HOUR);
    assert_eq!((status.capped, status.spent_microdollars), (true, 8 * USD));
}

// Plausible wrong impl: accepting any float, so a typo caps nothing or caps everything; or
// truncating where it should round (19.99 dollars is 19_989_999.99... as a float); or no upper
// bound, so an amount that overflows the counters is accepted.
#[test]
fn a_limit_is_validated_and_rounded_to_whole_microdollars() {
    for usd in [
        0.0,
        -1.0,
        f64::NAN,
        f64::INFINITY,
        f64::NEG_INFINITY,
        0.000_000_4,
    ] {
        let message = SpendLimit::new(SpendPeriod::Day, usd).expect_err("rejected");
        assert!(message.contains("usd"), "{usd}: {message}");
    }
    for usd in [10_000_000.01, 1e30, f64::MAX] {
        let message = SpendLimit::new(SpendPeriod::Day, usd).expect_err("rejected");
        assert!(message.contains("at most 10000000"), "{usd}: {message}");
    }
    let cap = SpendLimit::new(SpendPeriod::Week, 19.99).unwrap();
    assert_eq!(cap.limit_microdollars(), 19_990_000);
    assert!((cap.limit_usd() - 19.99).abs() < 1e-9);
    assert_eq!(cap.period(), SpendPeriod::Week);
    assert_eq!(
        SpendLimit::new(SpendPeriod::Hour, 0.000_001)
            .unwrap()
            .limit_microdollars(),
        1
    );
    assert_eq!(
        SpendLimit::new(SpendPeriod::Total, 10_000_000.0)
            .unwrap()
            .limit_microdollars(),
        10_000_000 * USD,
        "the ceiling itself is allowed"
    );
}

// Plausible wrong impl: a second limit on the same period silently replacing the first (or
// being added next to it, so two caps fight), a sixth entry accepted, or an error that does
// not say which period is at fault.
#[test]
fn a_connection_takes_one_limit_per_period_and_at_most_five() {
    let twice = SpendLimits::new([(SpendPeriod::Day, 5.0), (SpendPeriod::Day, 9.0)]);
    let message = twice.expect_err("a period given twice");
    assert!(
        message.contains("day") && message.contains("more than one"),
        "{message}"
    );

    let six = [
        (SpendPeriod::Hour, 1.0),
        (SpendPeriod::Day, 1.0),
        (SpendPeriod::Week, 1.0),
        (SpendPeriod::Month, 1.0),
        (SpendPeriod::Total, 1.0),
        (SpendPeriod::Hour, 1.0),
    ];
    let message = SpendLimits::new(six).expect_err("six entries");
    assert!(message.contains("at most 5"), "{message}");

    let bad = SpendLimits::new([(SpendPeriod::Hour, 1.0), (SpendPeriod::Month, -2.0)]);
    let message = bad.expect_err("a bad amount");
    assert!(message.starts_with("month:"), "{message}");

    // All five at once are fine, whatever order they come in, and read back by period.
    let all = SpendLimits::new(six[..5].iter().rev().copied()).expect("one per period");
    let periods: Vec<SpendPeriod> = all.iter().map(|limit| limit.period()).collect();
    assert_eq!(periods, SpendPeriod::ALL);
    assert!(all.has_total());
    assert_eq!(
        all.get(SpendPeriod::Week).map(SpendLimit::period),
        Some(SpendPeriod::Week)
    );
    assert!(SpendLimits::default().is_empty());
}

// Plausible wrong impl: the connection is closed only when ALL its limits are reached (so a
// reached hour limit lets traffic through while the day still has room), or the reported wait
// is the shortest one (the client retries when the hour frees and is refused again by the day),
// or a total is given a time it will never have.
#[test]
fn any_limit_reached_caps_the_connection_and_the_slowest_to_free_decides() {
    let tracker = limited(
        "a",
        limits(&[
            (SpendPeriod::Hour, 1.0),
            (SpendPeriod::Day, 10.0),
            (SpendPeriod::Total, 100.0),
        ]),
    );
    let status_now = || tracker.status(&id("a"), T0).expect("limited");
    let reached = |status: &SpendStatus| -> Vec<SpendPeriod> {
        status
            .limits
            .iter()
            .filter(|limit| limit.capped)
            .map(|limit| limit.limit.period())
            .collect()
    };

    // $1: only the hour limit is reached, and that is enough to close the connection.
    tracker.record(&id("a"), USD, T0);
    let status = status_now();
    assert_eq!(reached(&status), [SpendPeriod::Hour]);
    assert!(status.capped());
    assert_eq!(
        status.blocking().map(|limit| limit.limit.period()),
        Some(SpendPeriod::Hour)
    );
    assert_eq!(status.resets_in_secs(), Some(3_660));

    // $10 in all: the day limit is reached too. The hour frees first, but the connection stays
    // closed until the day does.
    tracker.record(&id("a"), 9 * USD, T0);
    let status = status_now();
    assert_eq!(reached(&status), [SpendPeriod::Hour, SpendPeriod::Day]);
    assert_eq!(
        status.blocking().map(|limit| limit.limit.period()),
        Some(SpendPeriod::Day)
    );
    assert_eq!(status.resets_in_secs(), Some(24 * 3_600 + 60));

    // $100 in all: the total is reached. It never frees by itself, so it decides, and no time
    // is promised.
    tracker.record(&id("a"), 90 * USD, T0);
    let status = status_now();
    assert_eq!(
        reached(&status),
        [SpendPeriod::Hour, SpendPeriod::Day, SpendPeriod::Total]
    );
    assert_eq!(
        status.blocking().map(|limit| limit.limit.period()),
        Some(SpendPeriod::Total)
    );
    assert_eq!(status.resets_in_secs(), None);
    assert!(status.capped());
}

// Plausible wrong impl: the total implemented as a very long window (a year, "forever"), so it
// frees once old spend ages out, or given a reset time; or counted only from the minute buckets,
// which are bounded to 30 days.
#[test]
fn total_counts_everything_and_never_expires() {
    let before = now_ms();
    let tracker = limited("a", limit_on(SpendPeriod::Total, 10.0));
    let after = now_ms();
    tracker.record(&id("a"), 4 * USD, T0);
    tracker.record(&id("a"), 4 * USD, T0 + 400 * DAY);

    let far = first(&tracker, "a", T0 + 10_000 * DAY);
    assert_eq!(
        (far.capped, far.spent_microdollars, far.resets_in_secs),
        (false, 8 * USD, None)
    );
    let since = far.since_ms.expect("a total says when it began");
    assert!((before..=after).contains(&since), "{since}");
    assert_eq!(
        first(&tracker, "a", T0).since_ms,
        Some(since),
        "the start does not move with the clock"
    );

    tracker.record(&id("a"), 2 * USD, T0);
    for now in [T0, T0 + 10_000 * DAY] {
        let status = first(&tracker, "a", now);
        assert!(status.capped, "at {now}");
        assert_eq!(status.resets_in_secs, None, "at {now}");
    }
}

// Plausible wrong impl: a total limit that adopts all the spend ever recorded (or the last
// day's), so setting a $10 total on a connection that spent $9 yesterday closes it at once
// although the limit counts from the moment it is created.
#[test]
fn a_total_limit_counts_from_when_it_is_created() {
    let tracker = SpendTracker::default();
    tracker.record(&id("a"), 9 * USD, T0);
    assert_eq!(
        tracker.total(&id("a")),
        None,
        "nothing is counted before a total exists"
    );

    tracker.set_limits(HashMap::from([(
        id("a"),
        limit_on(SpendPeriod::Total, 10.0),
    )]));
    let status = first(&tracker, "a", T0);
    assert_eq!((status.capped, status.spent_microdollars), (false, 0));
    tracker.record(&id("a"), 3 * USD, T0);
    assert_eq!(first(&tracker, "a", T0).spent_microdollars, 3 * USD);
}

// Plausible wrong impl: raising a total limit (or removing it) resets or drops the counter, so
// the operator who lifts a cap to keep working loses the tally, or a counter that freezes when
// its limit is removed and later reads low when the limit comes back.
#[test]
fn raising_or_removing_a_total_limit_keeps_the_counter_running() {
    let tracker = limited("a", limit_on(SpendPeriod::Total, 10.0));
    tracker.record(&id("a"), 12 * USD, T0);
    assert!(first(&tracker, "a", T0).capped);
    let since = tracker.total(&id("a")).expect("counter").since_ms;

    tracker.set_limits(HashMap::from([(
        id("a"),
        limit_on(SpendPeriod::Total, 50.0),
    )]));
    let raised = first(&tracker, "a", T0);
    assert_eq!(
        (raised.capped, raised.spent_microdollars),
        (false, 12 * USD)
    );

    tracker.set_limits(HashMap::new());
    assert!(tracker.status(&id("a"), T0).is_none());
    assert_eq!(
        tracker.total(&id("a")).map(|c| c.spent_microdollars),
        Some(12 * USD),
        "removing the limit keeps the counter"
    );
    tracker.record(&id("a"), USD, T0);
    assert_eq!(
        tracker.total(&id("a")).map(|c| c.spent_microdollars),
        Some(13 * USD),
        "and it keeps counting"
    );

    tracker.set_limits(HashMap::from([(
        id("a"),
        limit_on(SpendPeriod::Total, 20.0),
    )]));
    let back = first(&tracker, "a", T0);
    assert_eq!((back.capped, back.spent_microdollars), (false, 13 * USD));
    assert_eq!(back.since_ms, Some(since), "it never started over");
}

// Plausible wrong impl: a reset that only zeroes the memory (the old total comes back after a
// restart), forgets to start a new `since`, also wipes the rolling windows (which are not part
// of the counter), or does something for a connection that has no counter.
#[test]
fn reset_zeroes_the_total_starts_a_new_period_and_is_saved() {
    let store = Arc::new(MemoryStore::default());
    let tracker = SpendTracker::default();
    tracker.attach_store(store.clone()).unwrap();
    tracker.set_limits(HashMap::from([(
        id("a"),
        limits(&[(SpendPeriod::Day, 100.0), (SpendPeriod::Total, 10.0)]),
    )]));
    tracker.record(&id("a"), 11 * USD, T0);
    assert!(tracker.status(&id("a"), T0).unwrap().capped());

    let counter = tracker
        .reset_total(&id("a"), T0 + 5)
        .unwrap()
        .expect("a counter to reset");
    assert_eq!(
        counter,
        TotalCounter {
            spent_microdollars: 0,
            since_ms: T0 + 5,
            reset_at_ms: Some(T0 + 5)
        }
    );
    assert_eq!(tracker.total(&id("a")), Some(counter));
    assert_eq!(
        store.rows.lock()["a"],
        counter,
        "saved before the call returned"
    );
    let status = tracker.status(&id("a"), T0).unwrap();
    assert!(!status.capped(), "the reset lifts the total limit");
    assert_eq!(
        tracker.spent(&id("a"), SpendPeriod::Day, T0),
        11 * USD,
        "the rolling windows are not part of the counter"
    );

    // Spend after the reset counts from zero, and a restart brings the reset values back.
    tracker.record(&id("a"), 2 * USD, T0 + MIN);
    tracker.flush().unwrap();
    let restarted = SpendTracker::default();
    assert_eq!(restarted.attach_store(store), Ok(1));
    let back = restarted.total(&id("a")).expect("restored");
    assert_eq!(
        (back.spent_microdollars, back.since_ms, back.reset_at_ms),
        (2 * USD, T0 + 5, Some(T0 + 5))
    );

    assert_eq!(tracker.reset_total(&id("nobody"), T0), Ok(None));
}

// Plausible wrong impl: the counter lives only in memory (a restart reopens a connection that
// hit its total), or it is loaded and then replaced by a fresh one when the limits are applied,
// or it is only written with the first spend after it is created.
#[test]
fn the_total_survives_a_restart_exactly() {
    let store = Arc::new(MemoryStore::default());
    let saved = TotalCounter {
        spent_microdollars: 7 * USD + 123,
        since_ms: T0,
        reset_at_ms: Some(T0 + 5),
    };
    store.rows.lock().insert("a".into(), saved);

    let tracker = SpendTracker::default();
    assert_eq!(tracker.attach_store(store.clone()), Ok(1));
    assert_eq!(tracker.total(&id("a")), Some(saved));
    tracker.set_limits(HashMap::from([(
        id("a"),
        limit_on(SpendPeriod::Total, 10.0),
    )]));
    assert_eq!(
        tracker.total(&id("a")),
        Some(saved),
        "applying the limits does not start the counter over"
    );

    tracker.record(&id("a"), 3 * USD, T0 + DAY);
    tracker.flush().unwrap();
    let expected = TotalCounter {
        spent_microdollars: 10 * USD + 123,
        ..saved
    };
    assert_eq!(store.rows.lock()["a"], expected);

    let again = SpendTracker::default();
    again.attach_store(store).unwrap();
    again.set_limits(HashMap::from([(
        id("a"),
        limit_on(SpendPeriod::Total, 10.0),
    )]));
    let status = first(&again, "a", T0 + 2 * DAY);
    assert!(status.capped, "still closed after another restart");
    assert_eq!(status.spent_microdollars, 10 * USD + 123);
    assert_eq!(status.since_ms, Some(T0));

    // A counter made after the store is attached is on disk before any spend arrives.
    let fresh = Arc::new(MemoryStore::default());
    let tracker = SpendTracker::default();
    tracker.attach_store(fresh.clone()).unwrap();
    tracker.set_limits(HashMap::from([(
        id("b"),
        limit_on(SpendPeriod::Total, 1.0),
    )]));
    let made = tracker.total(&id("b")).expect("counter made");
    assert_eq!(fresh.rows.lock()["b"], made);
}

// Plausible wrong impl: the history refill goes through the same call as live spend, so every
// restart adds the whole request history to the saved total again and a connection trips its
// total limit just by being restarted.
#[test]
fn the_history_refill_never_touches_the_total() {
    let store = Arc::new(MemoryStore::default());
    store.rows.lock().insert(
        "a".into(),
        TotalCounter {
            spent_microdollars: 5 * USD,
            since_ms: T0,
            reset_at_ms: None,
        },
    );
    let tracker = SpendTracker::default();
    tracker.attach_store(store).unwrap();
    tracker.set_limits(HashMap::from([(
        id("a"),
        limits(&[(SpendPeriod::Day, 100.0), (SpendPeriod::Total, 10.0)]),
    )]));

    tracker.refill(&id("a"), 3 * USD, T0);
    tracker.refill(&id("a"), 3 * USD, T0 + MIN);
    assert_eq!(tracker.spent(&id("a"), SpendPeriod::Day, T0 + MIN), 6 * USD);
    assert_eq!(
        tracker.total(&id("a")).map(|c| c.spent_microdollars),
        Some(5 * USD)
    );

    // Live spend, by contrast, counts in both.
    tracker.record(&id("a"), USD, T0 + 2 * MIN);
    assert_eq!(
        tracker.spent(&id("a"), SpendPeriod::Day, T0 + 2 * MIN),
        7 * USD
    );
    assert_eq!(
        tracker.total(&id("a")).map(|c| c.spent_microdollars),
        Some(6 * USD)
    );
}

// Plausible wrong impl: saves that race, each reading the counter and then writing it, so a
// slow older write lands after a newer one and a restart reads a total that is too low.
#[test]
fn saves_never_go_backwards_and_the_last_one_is_the_newest() {
    let store = Arc::new(MemoryStore::default());
    let tracker = SpendTracker::default();
    tracker.attach_store(store.clone()).unwrap();
    tracker.set_limits(HashMap::from([(
        id("a"),
        limit_on(SpendPeriod::Total, 10_000.0),
    )]));
    std::thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| {
                for _ in 0..200 {
                    tracker.record(&id("a"), 1, T0);
                }
            });
        }
    });
    tracker.flush().unwrap();
    let written: Vec<u64> = store.saves.lock().iter().map(|(_, spent)| *spent).collect();
    assert!(
        written.windows(2).all(|pair| pair[0] <= pair[1]),
        "a save wrote an older value after a newer one"
    );
    assert_eq!(written.last().copied(), Some(1_600));
    assert_eq!(store.rows.lock()["a"].spent_microdollars, 1_600);
}

// Plausible wrong impl: a save marked done before it succeeded, so a failed write is never
// retried (the total on disk stays behind until some other spend arrives, or for ever), or a
// reset that reports success when it could not be saved.
#[test]
fn a_failed_save_is_retried_and_a_failed_reset_is_reported() {
    let store = Arc::new(MemoryStore::default());
    let tracker = SpendTracker::default();
    tracker.attach_store(store.clone()).unwrap();
    tracker.set_limits(HashMap::from([(
        id("a"),
        limit_on(SpendPeriod::Total, 50.0),
    )]));

    store.fail.store(true, Ordering::SeqCst);
    tracker.record(&id("a"), 5 * USD, T0);
    assert_eq!(
        store.rows.lock()["a"].spent_microdollars,
        0,
        "nothing reached the disk"
    );
    assert!(tracker.flush().is_err());

    // The disk is back: the next save writes the newest value although nothing new was spent.
    store.fail.store(false, Ordering::SeqCst);
    tracker.flush().unwrap();
    assert_eq!(store.rows.lock()["a"].spent_microdollars, 5 * USD);

    store.fail.store(true, Ordering::SeqCst);
    assert!(tracker.reset_total(&id("a"), T0).is_err());
    assert_eq!(
        tracker.total(&id("a")).map(|c| c.spent_microdollars),
        Some(0)
    );
    store.fail.store(false, Ordering::SeqCst);
    tracker.flush().unwrap();
    assert_eq!(store.rows.lock()["a"].spent_microdollars, 0);
}

// Plausible wrong impl: saves only work when called from outside a runtime (the data plane
// settles responses inside one), or the scheduled save is dropped with its handle.
#[tokio::test]
async fn spend_settled_inside_a_runtime_reaches_the_store() {
    let store = Arc::new(MemoryStore::default());
    let tracker = SpendTracker::default();
    tracker.attach_store(store.clone()).unwrap();
    tracker.set_limits(HashMap::from([(
        id("a"),
        limit_on(SpendPeriod::Total, 100.0),
    )]));
    for _ in 0..50 {
        tracker.record(&id("a"), USD, T0);
    }
    tracker.flush().unwrap();
    assert_eq!(store.rows.lock()["a"].spent_microdollars, 50 * USD);
}

// Plausible wrong impl: attaching a second store silently replacing the first, so counters
// are written to one place and read from another.
#[test]
fn only_one_store_can_be_attached() {
    let tracker = SpendTracker::default();
    tracker
        .attach_store(Arc::new(MemoryStore::default()))
        .unwrap();
    let again = tracker.attach_store(Arc::new(MemoryStore::default()));
    assert!(again.is_err());
}

/// A [`TotalStore`] in memory, which can be made to fail and remembers every save.
#[derive(Default)]
struct MemoryStore {
    rows: Mutex<BTreeMap<String, TotalCounter>>,
    saves: Mutex<Vec<(String, u64)>>,
    fail: AtomicBool,
}

impl TotalStore for MemoryStore {
    fn load_totals(&self) -> Result<Vec<(ConnectionId, TotalCounter)>, String> {
        Ok(self
            .rows
            .lock()
            .iter()
            .map(|(name, counter)| (ConnectionId(name.clone()), *counter))
            .collect())
    }

    fn save_total(&self, id: &ConnectionId, counter: &TotalCounter) -> Result<(), String> {
        if self.fail.load(Ordering::SeqCst) {
            return Err("disk full".to_owned());
        }
        self.rows.lock().insert(id.0.clone(), *counter);
        self.saves
            .lock()
            .push((id.0.clone(), counter.spent_microdollars));
        Ok(())
    }
}

fn config(name: &str) -> ConnectionConfig {
    ConnectionConfig {
        id: id(name),
        provider: ProviderKind::Custom {
            base_url: "http://localhost".into(),
        },
        auth: AuthKind::ApiKey {
            env_var: "K".into(),
        },
        models: vec!["claude-*".into()],
        max_concurrent: 4,
        weight: 1,
        tags: vec![],
        endpoint: None,
        capabilities: CapabilitySet::default(),
    }
}

// Plausible wrong impl: the limit is only reported and never consulted by selection, or it
// hides the connection from one selection path (the route filter) and not another (the
// auto-route lookup, the capability-aware lookup the admin API uses).
#[test]
fn a_capped_connection_is_unroutable_and_ineligible_everywhere() {
    let catalog = ConnectionCatalog::new(vec![config("capped"), config("free")]);
    catalog.spend().set_limits(HashMap::from([(
        id("capped"),
        limits(&[(SpendPeriod::Week, 1.0), (SpendPeriod::Total, 500.0)]),
    )]));
    catalog.spend().record(&id("capped"), USD, now_ms());

    assert_eq!(
        catalog.unroutable("claude-sonnet-5"),
        vec![(id("capped"), SPEND_CAP)]
    );
    assert_eq!(catalog.eligible("claude-sonnet-5", &[]), vec![id("free")]);
    assert_eq!(
        catalog.eligible_for_operation("claude-sonnet-5", &[], &CapabilitySet::default()),
        vec![id("free")]
    );
}

// Plausible wrong impl: spend excludes a connection that has no limit, or one still under all
// of them.
#[test]
fn without_a_limit_or_under_it_selection_is_unchanged() {
    let catalog = ConnectionCatalog::new(vec![config("a"), config("b")]);
    catalog.spend().record(&id("a"), 1_000 * USD, now_ms());
    catalog.spend().record(&id("b"), USD, now_ms());
    catalog.spend().set_limits(HashMap::from([(
        id("b"),
        limits(&[(SpendPeriod::Day, 10.0), (SpendPeriod::Total, 10.0)]),
    )]));

    let mut eligible = catalog.eligible("claude-sonnet-5", &[]);
    eligible.sort_by(|x, y| x.0.cmp(&y.0));
    assert_eq!(eligible, vec![id("a"), id("b")]);
    assert!(matches!(
        catalog.unroutable("claude-sonnet-5").as_slice(),
        []
    ));
}

// Plausible wrong impl: replaced limits take effect only at the next reload tick or restart,
// so a console save that lowers a limit below what is already spent keeps routing to the
// connection for a while; or lifting it keeps the connection out.
#[test]
fn replacing_limits_applies_to_the_next_selection() {
    let catalog = ConnectionCatalog::new(vec![config("a")]);
    catalog.spend().record(&id("a"), 3 * USD, now_ms());
    let held_out = || !catalog.unroutable("claude-sonnet-5").is_empty();

    assert!(!held_out());
    catalog
        .spend()
        .set_limits(HashMap::from([(id("a"), limit_on(SpendPeriod::Hour, 2.0))]));
    assert!(held_out());
    catalog.spend().set_limits(HashMap::from([(
        id("a"),
        limit_on(SpendPeriod::Hour, 20.0),
    )]));
    assert!(!held_out());
    catalog.spend().set_limits(HashMap::new());
    assert!(!held_out());
}

// Plausible wrong impl: spend kept on the connection object, so deleting a capped connection
// and creating it again under the same id (two console clicks) reopens it, total included.
#[tokio::test]
async fn deleting_and_recreating_a_connection_does_not_reset_its_limits() {
    let catalog = ConnectionCatalog::new(vec![config("a")]);
    catalog.spend().set_limits(HashMap::from([(
        id("a"),
        limits(&[(SpendPeriod::Day, 1.0), (SpendPeriod::Total, 1.0)]),
    )]));
    catalog.spend().record(&id("a"), USD, now_ms());

    catalog.apply(vec![]).await;
    catalog.apply(vec![config("a")]).await;

    assert_eq!(
        catalog.unroutable("claude-sonnet-5"),
        vec![(id("a"), SPEND_CAP)]
    );
    assert_eq!(
        catalog
            .spend()
            .total(&id("a"))
            .map(|c| c.spent_microdollars),
        Some(USD)
    );
}
