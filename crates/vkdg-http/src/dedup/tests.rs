use std::time::Duration;

use super::*;

fn table() -> Arc<DedupTable> {
    Arc::new(DedupTable::new())
}

fn leader(table: &Arc<DedupTable>, key: &str) -> Leader {
    match DedupTable::join(table, key, 16) {
        Join::Leader(leader) => leader,
        _ => panic!("expected to lead `{key}`"),
    }
}

fn follower(table: &Arc<DedupTable>, key: &str) -> Follower {
    match DedupTable::join(table, key, 16) {
        Join::Follower(follower) => follower,
        _ => panic!("expected to follow `{key}`"),
    }
}

fn response(body: &'static str) -> Outcome {
    Outcome::Response(SharedResponse {
        status: 200,
        body: Bytes::from_static(body.as_bytes()),
    })
}

fn soon() -> Instant {
    Instant::now() + Duration::from_secs(5)
}

fn body_of(waited: Waited) -> Bytes {
    match waited {
        Waited::Done(Outcome::Response(r)) => r.body,
        other => panic!("expected a shared response, got {other:?}"),
    }
}

// Refutes a notification-based wait (`Notify`): the leader finishing before the
// follower starts waiting would be a lost wake-up and the follower would hang.
#[tokio::test]
async fn an_outcome_published_before_the_follower_waits_is_not_lost() {
    let t = table();
    let lead = leader(&t, "k");
    let follow = follower(&t, "k");
    lead.publish(response("done"));
    assert_eq!(body_of(follow.wait(soon()).await), "done");
}

// Refutes waking only one waiter, or waking none until the leader is dropped.
#[tokio::test]
async fn one_publish_answers_every_follower() {
    let t = table();
    let lead = leader(&t, "k");
    let waiting: Vec<_> = (0..3)
        .map(|_| tokio::spawn(follower(&t, "k").wait(soon())))
        .collect();
    lead.publish(response("shared"));
    for task in waiting {
        assert_eq!(body_of(task.await.unwrap()), "shared");
    }
}

// Refutes a leader that is not cancellation-safe: a client hanging up mid-flight
// would leave followers waiting for a result that never comes, and the key
// registered forever.
#[tokio::test]
async fn a_cancelled_leader_releases_followers_and_frees_the_key() {
    let t = table();
    let lead = leader(&t, "k");
    let waiting = tokio::spawn(follower(&t, "k").wait(soon()));
    drop(lead);
    assert!(matches!(waiting.await.unwrap(), Waited::Abandoned));
    assert_eq!(t.in_flight_count(), 0);
    assert!(matches!(DedupTable::join(&t, "k", 16), Join::Leader(_)));
}

// Refutes drop overwriting a published outcome with "abandoned": the finished
// leader would be reported as cancelled to the followers it just answered.
#[tokio::test]
async fn dropping_a_leader_after_publishing_keeps_its_outcome() {
    let t = table();
    let lead = leader(&t, "k");
    let follow = follower(&t, "k");
    lead.publish(response("done"));
    drop(lead);
    assert_eq!(body_of(follow.wait(soon()).await), "done");
}

// Refutes an unbounded wait: a leader that never finishes must not hold a
// follower past its deadline, and the timeout must not tear the flight down.
#[tokio::test(start_paused = true)]
async fn the_deadline_bounds_the_wait_and_leaves_the_flight_alone() {
    let t = table();
    let _lead = leader(&t, "k");
    let waited = follower(&t, "k")
        .wait(Instant::now() + Duration::from_millis(50))
        .await;
    assert!(matches!(waited, Waited::TimedOut), "{waited:?}");
    assert_eq!(t.in_flight_count(), 1);
}

// Refutes a table that grows with the number of distinct keys, or that charges
// followers for the slot their leader already holds.
#[tokio::test]
async fn max_in_flight_bounds_distinct_keys_only() {
    let t = table();
    let Join::Leader(a) = DedupTable::join(&t, "a", 2) else {
        panic!("a leads")
    };
    let Join::Leader(b) = DedupTable::join(&t, "b", 2) else {
        panic!("b leads")
    };
    assert!(matches!(DedupTable::join(&t, "c", 2), Join::Full));
    assert!(
        matches!(DedupTable::join(&t, "a", 2), Join::Follower(_)),
        "joining a running flight needs no slot"
    );
    drop(a);
    assert!(matches!(DedupTable::join(&t, "c", 2), Join::Leader(_)));
    drop(b);
}

// Refutes a stale leader evicting its successor: a flight that ended in failure
// is replaced by a new leader, and the old leader's drop must leave the new
// flight (and the followers attached to it) alone.
#[tokio::test]
async fn a_failed_flight_is_replaced_and_its_old_leader_cannot_evict_the_new_one() {
    let t = table();
    let old = leader(&t, "k");
    old.publish(Outcome::Failed(VkdgError::Internal("boom".into())));
    let new = leader(&t, "k");
    assert_eq!(t.in_flight_count(), 1);
    drop(old);
    assert_eq!(t.in_flight_count(), 1, "the new flight is still registered");

    let follow = follower(&t, "k");
    new.publish(response("fresh"));
    assert_eq!(body_of(follow.wait(soon()).await), "fresh");
}

// A request arriving while the leader is still storing its result (it has
// published but not yet dropped) shares the outcome instead of calling upstream.
#[tokio::test]
async fn a_finished_flight_still_serves_late_arrivals_until_its_leader_is_dropped() {
    let t = table();
    let lead = leader(&t, "k");
    lead.publish(response("done"));
    assert_eq!(body_of(follower(&t, "k").wait(soon()).await), "done");
    drop(lead);
    assert!(matches!(DedupTable::join(&t, "k", 16), Join::Leader(_)));
}

#[tokio::test]
async fn different_keys_do_not_share_flights() {
    let t = table();
    let _a = leader(&t, "a");
    let _b = leader(&t, "b");
    assert_eq!(t.in_flight_count(), 2);
}
