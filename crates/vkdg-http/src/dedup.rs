//! Request deduplication: concurrent identical requests share one upstream call.
//!
//! The first request for a key is the *leader*: it alone goes upstream. Requests
//! that arrive while it runs are *followers*: they wait for the leader's outcome
//! and answer with it instead of paying for the same call again.
//!
//! The wait is built to fail safe:
//!
//! - The outcome is a `tokio::sync::watch` value, not a notification. A follower
//!   that starts waiting after the leader finished still sees it, so there is no
//!   lost wake-up to hang on.
//! - The leader is an RAII [`Leader`]. If its request is cancelled or panics, drop
//!   marks the flight abandoned and frees the key, so followers are released at
//!   once instead of waiting for a result that cannot come.
//! - Every wait has a deadline.
//!
//! What a follower does with each ending (answer, retry, fall back) is policy and
//! lives in `crate::efficiency`; this module only keeps the flights.

use std::collections::HashMap;
use std::sync::Arc;

use bytes::Bytes;
use parking_lot::Mutex;
use tokio::sync::watch;
use tokio::time::Instant;
use vkdg_core::VkdgError;

/// A successful upstream response, as handed to followers.
#[derive(Debug, Clone)]
pub struct SharedResponse {
    pub status: u16,
    pub body: Bytes,
}

/// What a leader finished with.
#[derive(Debug, Clone)]
pub enum Outcome {
    /// The leader's response; followers answer with the same bytes.
    Response(SharedResponse),
    /// The leader failed in a way a retry cannot change (the upstream rejected the
    /// request itself); followers fail the same way instead of repeating the call.
    Failed(VkdgError),
}

/// The value of a flight's `watch` channel.
#[derive(Debug, Clone)]
enum State {
    Pending,
    Done(Outcome),
    /// The leader ended without an outcome to share: cancelled, panicked, or
    /// failed in a way another attempt may not.
    Abandoned,
}

struct Flight {
    state: watch::Sender<State>,
}

impl Flight {
    /// Settle a still-pending flight; later calls change nothing. Wakes every
    /// follower, present or future.
    fn settle(&self, next: State) {
        self.state.send_if_modified(|state| {
            if matches!(state, State::Pending) {
                *state = next;
                true
            } else {
                false
            }
        });
    }
}

/// The keys currently in flight.
pub struct DedupTable {
    flights: Mutex<HashMap<String, Arc<Flight>>>,
}

/// What [`DedupTable::join`] made of a request.
pub enum Join {
    /// First for its key: go upstream, and [`publish`](Leader::publish) the result.
    Leader(Leader),
    /// An identical request is running: wait for it.
    Follower(Follower),
    /// `max_in_flight` keys are already running; this request runs on its own.
    Full,
}

impl DedupTable {
    pub fn new() -> Self {
        Self {
            flights: Mutex::new(HashMap::new()),
        }
    }

    /// Register a request for `key`.
    ///
    /// Joining a flight never counts against `max_in_flight`; only a new key does,
    /// so a burst of identical requests cannot fill the table.
    pub fn join(table: &Arc<Self>, key: &str, max_in_flight: usize) -> Join {
        let mut flights = table.flights.lock();
        if let Some(existing) = flights.get(key) {
            // A flight that finished with nothing a follower can use is left over
            // from a leader still winding down; start a new one over it.
            let joinable = {
                let state = existing.state.borrow();
                !matches!(&*state, State::Abandoned | State::Done(Outcome::Failed(_)))
            };
            if joinable {
                return Join::Follower(Follower {
                    state: existing.state.subscribe(),
                });
            }
            flights.remove(key);
        }
        if flights.len() >= max_in_flight {
            return Join::Full;
        }
        let flight = Arc::new(Flight {
            state: watch::channel(State::Pending).0,
        });
        flights.insert(key.to_owned(), Arc::clone(&flight));
        Join::Leader(Leader {
            table: Arc::clone(table),
            key: key.to_owned(),
            flight,
        })
    }

    pub fn in_flight_count(&self) -> usize {
        self.flights.lock().len()
    }

    /// Requests parked on a flight right now, across all keys: how many callers
    /// are being saved an upstream call at this moment. Also lets a test wait until
    /// a follower is really waiting instead of sleeping and hoping.
    pub fn follower_count(&self) -> usize {
        self.flights
            .lock()
            .values()
            .map(|flight| flight.state.receiver_count())
            .sum()
    }
}

impl Default for DedupTable {
    fn default() -> Self {
        Self::new()
    }
}

/// The request that runs upstream for its key. Dropping it, however the request
/// ends, abandons the flight (unless an outcome was published) and frees the key.
pub struct Leader {
    table: Arc<DedupTable>,
    key: String,
    flight: Arc<Flight>,
}

impl Leader {
    /// Hand `outcome` to every follower, now and later. Only the first call
    /// counts. The key stays registered until the leader is dropped, so a request
    /// arriving in between shares the outcome instead of starting a second call.
    pub fn publish(&self, outcome: Outcome) {
        self.flight.settle(State::Done(outcome));
    }
}

impl Drop for Leader {
    fn drop(&mut self) {
        // Free the key and release followers under one lock, so `join` never sees
        // a flight that is about to be abandoned.
        let mut flights = self.table.flights.lock();
        if flights
            .get(&self.key)
            .is_some_and(|f| Arc::ptr_eq(f, &self.flight))
        {
            flights.remove(&self.key);
        }
        self.flight.settle(State::Abandoned);
    }
}

/// A request waiting on a leader.
pub struct Follower {
    state: watch::Receiver<State>,
}

/// How a follower's wait ended.
#[derive(Debug)]
pub enum Waited {
    /// The leader published this.
    Done(Outcome),
    /// The leader ended without an outcome; the follower may try again.
    Abandoned,
    /// The deadline passed with the leader still running.
    TimedOut,
}

impl Follower {
    /// Wait for the leader until `deadline`.
    pub async fn wait(mut self, deadline: Instant) -> Waited {
        let settled = tokio::time::timeout_at(
            deadline,
            self.state.wait_for(|s| !matches!(s, State::Pending)),
        )
        .await;
        match settled {
            Err(_) => Waited::TimedOut,
            // Unreachable while `Leader::drop` settles the flight; a vanished
            // sender is an ended flight all the same.
            Ok(Err(_)) => Waited::Abandoned,
            Ok(Ok(state)) => match &*state {
                State::Done(outcome) => Waited::Done(outcome.clone()),
                State::Abandoned | State::Pending => Waited::Abandoned,
            },
        }
    }
}

#[cfg(test)]
mod tests;
