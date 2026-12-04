//! Window math and catalog enforcement of spend caps. Times are fixed numbers, never
//! the wall clock, except where the catalog reads the clock itself.

use vkdg_core::CapabilitySet;

use super::*;
use crate::catalog::ConnectionCatalog;
use crate::connection::{AuthKind, ConnectionConfig, ProviderKind};

/// A minute boundary, so bucket edges are easy to reason about.
const T0: i64 = 28_333_334 * 60_000;
const MIN: i64 = 60_000;
const HOUR: i64 = 3_600_000;
const USD: u64 = 1_000_000;

fn id(name: &str) -> ConnectionId {
    ConnectionId(name.to_owned())
}

fn limit(usd: f64, hours: u32) -> SpendLimit {
    SpendLimit::new(usd, hours).expect("valid limit")
}

/// A tracker with one cap in force, on connection `name`.
fn capped_at(name: &str, cap: SpendLimit) -> SpendTracker {
    let tracker = SpendTracker::default();
    tracker.set_limits(HashMap::from([(id(name), cap)]));
    tracker
}

// Plausible wrong impl: a tumbling window (reset at a fixed boundary) or one anchored at the
// first spend. $6 at hour 0 and $6 at hour 13 are $12 inside any trailing 24 hours: the cap
// holds at hour 13 and frees only once the first $6 has left the window.
#[test]
fn spend_expires_from_a_trailing_window_not_a_fixed_one() {
    let tracker = capped_at("a", limit(10.0, 24));
    tracker.record(&id("a"), 6 * USD, T0);
    tracker.record(&id("a"), 6 * USD, T0 + 13 * HOUR);
    let at = |now| tracker.status(&id("a"), now).expect("capped connection");

    let busy = at(T0 + 13 * HOUR);
    assert!(busy.capped);
    assert_eq!(busy.spent_microdollars, 12 * USD);
    // The first $6 leaves 24 hours after its minute ends: 11 hours and a minute from now.
    assert_eq!(busy.resets_in_secs, Some(11 * 3_600 + 60));

    // One millisecond earlier it still counts; at the edge the second $6 stands alone.
    let edge = T0 + MIN + 24 * HOUR;
    assert!(at(edge - 1).capped);
    let freed = at(edge);
    assert_eq!(
        (freed.capped, freed.spent_microdollars, freed.resets_in_secs),
        (false, 6 * USD, None)
    );
}

// Plausible wrong impl: truncating the wait, so a client told "0 seconds" retries at once and
// is refused again.
#[test]
fn the_wait_rounds_up_and_is_never_zero() {
    let tracker = capped_at("a", limit(1.0, 1));
    tracker.record(&id("a"), USD, T0);
    let leaves = T0 + MIN + HOUR;
    let wait = |now| tracker.status(&id("a"), now).and_then(|s| s.resets_in_secs);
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
        (id("a"), limit(5.0, 24)),
        (id("b"), limit(5.0, 24)),
    ]));
    tracker.record(&id("a"), 7 * USD, T0);
    tracker.record(&id("b"), 2 * USD, T0);

    let capped = tracker.capped(T0);
    assert_eq!(capped.len(), 1);
    assert_eq!(capped[0].0, id("a"));
    let sibling = tracker.status(&id("b"), T0).expect("has a cap");
    assert_eq!(
        (sibling.capped, sibling.spent_microdollars),
        (false, 2 * USD)
    );
}

// Plausible wrong impl: `>` instead of `>=`, so a connection that spent exactly its limit
// still takes requests.
#[test]
fn reaching_the_limit_exactly_is_capped() {
    let tracker = capped_at("a", limit(10.0, 24));
    tracker.record(&id("a"), 10 * USD - 1, T0);
    assert!(!tracker.status(&id("a"), T0).expect("cap").capped);
    tracker.record(&id("a"), 1, T0);
    assert!(tracker.status(&id("a"), T0).expect("cap").capped);
}

// Plausible wrong impl: summing in u64 (a debug panic, a wrap to a small number in release) or
// flooring a timestamp with arithmetic that overflows at the extremes. A wrapped sum would
// uncap a connection exactly when its spend is largest.
#[test]
fn counting_is_overflow_safe() {
    let tracker = capped_at("a", limit(1.0, 24));
    tracker.record(&id("a"), u64::MAX, T0);
    tracker.record(&id("a"), u64::MAX, T0 + MIN);
    tracker.record(&id("a"), 5, T0 + MIN);
    let status = tracker.status(&id("a"), T0 + MIN).expect("cap");
    assert!(status.capped);
    assert_eq!(status.spent_microdollars, u64::MAX);

    // A cap too large for u64 saturates, and a sum of saturated buckets still reaches it.
    let huge = SpendLimit::new(1e30, 24).expect("saturates");
    assert_eq!(huge.limit_microdollars(), u64::MAX);
    assert!(tracker.status_against(&id("a"), huge, T0 + MIN).capped);

    // Timestamps at the ends of the range neither panic nor disturb what is counted.
    tracker.record(&id("a"), 1, i64::MIN);
    tracker.record(&id("a"), 1, i64::MAX);
    assert!(tracker.status(&id("a"), T0 + MIN).expect("cap").capped);
    let far = tracker.status(&id("a"), i64::MAX).expect("cap");
    assert_eq!(far.spent_microdollars, 1);
    assert!(tracker.status(&id("a"), i64::MIN).is_some());
}

// Plausible wrong impl: a ledger that grows with every minute ever spent (a month of steady
// traffic is a 43k-entry queue per connection, for ever), or one that bounds itself by
// dropping what the longest window still needs.
#[test]
fn a_ledger_is_bounded_and_still_covers_the_longest_window() {
    let tracker = capped_at("a", limit(1_000.0, MAX_WINDOW_HOURS));
    let minutes = 50_000;
    for minute in 0..minutes {
        tracker.record(&id("a"), 1, T0 + minute * MIN);
    }
    let newest = T0 + (minutes - 1) * MIN;
    assert!(tracker.state.lock().ledgers[&id("a")].buckets.len() <= MAX_BUCKETS);
    // The last 720 hours: 43_200 minutes back from the current one, which counts too.
    let status = tracker.status(&id("a"), newest).expect("cap");
    assert_eq!(status.spent_microdollars, 43_201);
}

// Plausible wrong impl: appending in arrival order while the window scan assumes oldest first.
// The refill after a restart reads the history newest first, and a long stream settles behind
// newer spend; either leaves buckets out of order, the scan stops early and undercounts.
#[test]
fn spend_may_arrive_in_any_order() {
    let spends = [(0, 1), (HOUR, 2), (2 * HOUR, 3)];
    for order in [[0, 1, 2], [2, 1, 0], [1, 2, 0], [1, 0, 2]] {
        let tracker = capped_at("a", limit(100.0, 24));
        for index in order {
            let (offset, dollars): (i64, u64) = spends[index];
            tracker.record(&id("a"), dollars * USD, T0 + offset);
        }
        let spent_at = |now| {
            tracker
                .status(&id("a"), now)
                .expect("cap")
                .spent_microdollars
        };
        assert_eq!(spent_at(T0 + 2 * HOUR), 6 * USD, "{order:?}");
        // A day and a minute after the first spend only the later two remain.
        assert_eq!(spent_at(T0 + MIN + 24 * HOUR), 5 * USD, "{order:?}");
    }
}

// Plausible wrong impl: applying new limits rebuilds the tracker, so every config edit (and
// every console save, which publishes a new snapshot) zeroes what was spent and reopens a
// capped connection.
#[test]
fn reloading_limits_keeps_what_was_spent() {
    let tracker = capped_at("a", limit(10.0, 24));
    tracker.record(&id("a"), 12 * USD, T0);
    assert!(tracker.status(&id("a"), T0).expect("cap").capped);

    tracker.set_limits(HashMap::from([(id("a"), limit(50.0, 24))]));
    let raised = tracker.status(&id("a"), T0).expect("cap");
    assert_eq!(
        (raised.capped, raised.spent_microdollars),
        (false, 12 * USD)
    );

    tracker.set_limits(HashMap::from([(id("a"), limit(10.0, 24))]));
    assert!(tracker.status(&id("a"), T0).expect("cap").capped);

    tracker.set_limits(HashMap::new());
    assert!(tracker.status(&id("a"), T0).is_none());
    assert!(matches!(tracker.capped(T0).as_slice(), []));
}

// Plausible wrong impl: spend alone excludes a connection although no cap is configured.
#[test]
fn spend_without_a_cap_is_never_capped() {
    let tracker = SpendTracker::default();
    tracker.record(&id("a"), 1_000_000 * USD, T0);
    assert!(matches!(tracker.capped(T0).as_slice(), []));
    assert!(tracker.status(&id("a"), T0).is_none());
}

// Plausible wrong impl: accepting any float or window, so a typo caps nothing or caps
// everything; or truncating where it should round (19.99 dollars is 19_989_999.99... as a float).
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
        let message = SpendLimit::new(usd, 24).expect_err("rejected");
        assert!(message.contains("usd"), "{usd}: {message}");
    }
    for hours in [0, 721, u32::MAX] {
        let message = SpendLimit::new(1.0, hours).expect_err("rejected");
        assert!(message.contains("window_hours"), "{hours}: {message}");
    }
    let cap = limit(19.99, 24);
    assert_eq!(cap.limit_microdollars(), 19_990_000);
    assert!((cap.limit_usd() - 19.99).abs() < 1e-9);
    assert_eq!(limit(0.000_001, 1).limit_microdollars(), 1);
    assert_eq!(limit(1.0, 720).window_hours(), 720);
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

// Plausible wrong impl: the cap is only reported and never consulted by selection, or it
// hides the connection from one selection path (the route filter) and not another (the
// auto-route lookup, the capability-aware lookup the admin API uses).
#[test]
fn a_capped_connection_is_unroutable_and_ineligible_everywhere() {
    let catalog = ConnectionCatalog::new(vec![config("capped"), config("free")]);
    catalog
        .spend()
        .set_limits(HashMap::from([(id("capped"), limit(1.0, 24))]));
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

// Plausible wrong impl: spend excludes a connection that has no cap, or one still under it.
#[test]
fn without_a_cap_or_under_it_selection_is_unchanged() {
    let catalog = ConnectionCatalog::new(vec![config("a"), config("b")]);
    catalog.spend().record(&id("a"), 1_000 * USD, now_ms());
    catalog.spend().record(&id("b"), USD, now_ms());
    catalog
        .spend()
        .set_limits(HashMap::from([(id("b"), limit(10.0, 24))]));

    let mut eligible = catalog.eligible("claude-sonnet-5", &[]);
    eligible.sort_by(|x, y| x.0.cmp(&y.0));
    assert_eq!(eligible, vec![id("a"), id("b")]);
    assert!(matches!(
        catalog.unroutable("claude-sonnet-5").as_slice(),
        []
    ));
}

// Plausible wrong impl: spend kept on the connection object, so deleting a capped connection
// and creating it again under the same id (two console clicks) reopens it.
#[tokio::test]
async fn deleting_and_recreating_a_connection_does_not_reset_its_cap() {
    let catalog = ConnectionCatalog::new(vec![config("a")]);
    catalog
        .spend()
        .set_limits(HashMap::from([(id("a"), limit(1.0, 24))]));
    catalog.spend().record(&id("a"), USD, now_ms());

    catalog.apply(vec![]).await;
    catalog.apply(vec![config("a")]).await;

    assert_eq!(
        catalog.unroutable("claude-sonnet-5"),
        vec![(id("a"), SPEND_CAP)]
    );
}
