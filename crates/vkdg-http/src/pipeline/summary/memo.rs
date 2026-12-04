//! Bounded state behind summaries: what was summarized, what recently failed, and who is
//! summarizing right now.
//!
//! Every collection here is capped (conversations, levels per conversation, bytes, failures)
//! and ages out; nothing is persisted and nothing is shared between runtimes. Locks are never
//! held across an await.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use tokio::sync::watch;
use tokio::time::Instant;
use vkdg_policy_compress::SummaryPlan;

use super::{ChainKey, Failure, FlightKey};

/// Charged per level besides its text, so many tiny levels cannot slip past the byte cap.
const LEVEL_OVERHEAD_BYTES: usize = 128;

/// Caps of the summary state. The defaults are what production runs with; tests shrink them.
#[derive(Debug, Clone, Copy)]
pub(super) struct Limits {
    /// Conversations holding a memoized summary.
    pub(super) max_chains: usize,
    /// Summaries stacked on one conversation: each later one replaces the span the earlier left.
    pub(super) max_levels: usize,
    /// Summary text and bookkeeping across all conversations.
    pub(super) max_bytes: usize,
    /// A conversation untouched this long is forgotten.
    pub(super) ttl: Duration,
    /// Failures remembered so that an identical retry does not wait or pay again.
    pub(super) max_failures: usize,
    pub(super) failure_ttl: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_chains: 256,
            max_levels: 32,
            max_bytes: 8 * 1024 * 1024,
            ttl: Duration::from_secs(3600),
            max_failures: 128,
            failure_ttl: Duration::from_secs(30),
        }
    }
}

/// One memoized summary: the plan it was made for (without its transcript) and the model's text.
pub(super) struct Level {
    pub(super) plan: SummaryPlan,
    pub(super) summary: String,
}

impl Level {
    fn bytes(&self) -> usize {
        self.summary.len() + self.plan.fingerprint.len() + LEVEL_OVERHEAD_BYTES
    }
}

struct Chain {
    /// Changes whenever the chain does, so a stale view can be told from the current one.
    version: u64,
    /// Oldest first. Level `n` was planned on the request that levels `0..n` produce.
    levels: Vec<Arc<Level>>,
    bytes: usize,
    used: u64,
    touched: Instant,
}

/// The chain state a replay read: a new level may be appended only while it is still current.
#[derive(Debug, Clone, Copy)]
pub(super) struct Anchor {
    version: u64,
    levels: usize,
}

pub(super) struct Memo {
    limits: Limits,
    chains: HashMap<ChainKey, Chain>,
    failures: HashMap<FlightKey, Instant>,
    bytes: usize,
    tick: u64,
    versions: u64,
}

impl Memo {
    pub(super) fn new(limits: Limits) -> Self {
        Self {
            limits,
            chains: HashMap::new(),
            failures: HashMap::new(),
            bytes: 0,
            tick: 0,
            versions: 0,
        }
    }

    /// The levels to replay for `key`, oldest first, with the anchor a new level appends to.
    /// A conversation past its TTL is forgotten instead.
    pub(super) fn levels(
        &mut self,
        key: &ChainKey,
        now: Instant,
    ) -> Option<(Anchor, Vec<Arc<Level>>)> {
        let ttl = self.limits.ttl;
        let touched = self.chains.get(key)?.touched;
        if now.saturating_duration_since(touched) > ttl {
            self.remove(key);
            return None;
        }
        self.tick += 1;
        let tick = self.tick;
        let chain = self.chains.get_mut(key)?;
        chain.used = tick;
        chain.touched = now;
        Some((
            Anchor {
                version: chain.version,
                levels: chain.levels.len(),
            },
            chain.levels.clone(),
        ))
    }

    /// Forgets `key` if it is still the chain a failed replay read: its history no longer
    /// matches what the client sends.
    pub(super) fn forget(&mut self, key: &ChainKey, anchor: Anchor) {
        if self
            .chains
            .get(key)
            .is_some_and(|chain| chain.version == anchor.version)
        {
            self.remove(key);
        }
    }

    /// Appends `level` to the chain `anchor` describes, or starts a chain when `anchor` is
    /// `None` and the conversation has none. A chain someone else moved meanwhile is left
    /// alone and `false` comes back. Caps are enforced by dropping the least recently used
    /// conversations; a chain that alone exceeds the byte cap is not kept.
    pub(super) fn commit(
        &mut self,
        key: ChainKey,
        anchor: Option<Anchor>,
        level: Level,
        now: Instant,
    ) -> bool {
        let bytes = level.bytes();
        let appendable = match (self.chains.get(&key), anchor) {
            (None, None) => true,
            (Some(chain), Some(anchor)) => {
                chain.version == anchor.version
                    && chain.levels.len() == anchor.levels
                    && chain.levels.len() < self.limits.max_levels
            }
            _ => false,
        };
        if !appendable || bytes > self.limits.max_bytes {
            return false;
        }
        self.tick += 1;
        self.versions += 1;
        let (tick, version) = (self.tick, self.versions);
        let chain = self.chains.entry(key).or_insert_with(|| Chain {
            version,
            levels: Vec::new(),
            bytes: 0,
            used: tick,
            touched: now,
        });
        chain.levels.push(Arc::new(level));
        chain.bytes += bytes;
        chain.version = version;
        chain.used = tick;
        chain.touched = now;
        self.bytes += bytes;
        self.shrink(&key);
        self.chains.contains_key(&key)
    }

    /// Drops the coldest conversations until the caps hold again. `keep` goes last.
    fn shrink(&mut self, keep: &ChainKey) {
        while self.chains.len() > self.limits.max_chains || self.bytes > self.limits.max_bytes {
            let coldest = self
                .chains
                .iter()
                .filter(|(key, _)| *key != keep)
                .min_by_key(|(_, chain)| chain.used)
                .map(|(key, _)| *key);
            if let Some(key) = coldest {
                self.remove(&key);
            } else {
                self.remove(keep);
                break;
            }
        }
    }

    fn remove(&mut self, key: &ChainKey) {
        if let Some(chain) = self.chains.remove(key) {
            self.bytes = self.bytes.saturating_sub(chain.bytes);
        }
    }

    /// Whether an attempt on `key` failed recently enough that trying again would only wait
    /// (or pay) for the same failure.
    pub(super) fn recently_failed(&mut self, key: &FlightKey, now: Instant) -> bool {
        let live = self.failures.get(key).map(|until| *until > now);
        if live == Some(false) {
            self.failures.remove(key);
        }
        live == Some(true)
    }

    pub(super) fn note_failure(&mut self, key: FlightKey, now: Instant) {
        if self.failures.len() >= self.limits.max_failures {
            self.failures.retain(|_, until| *until > now);
        }
        if self.failures.len() >= self.limits.max_failures {
            let soonest = self
                .failures
                .iter()
                .min_by_key(|(_, until)| **until)
                .map(|(key, _)| key.clone());
            if let Some(soonest) = soonest {
                self.failures.remove(&soonest);
            }
        }
        self.failures.insert(key, now + self.limits.failure_ttl);
    }

    #[cfg(test)]
    pub(super) fn chains(&self) -> usize {
        self.chains.len()
    }

    #[cfg(test)]
    pub(super) fn bytes(&self) -> usize {
        self.bytes
    }

    #[cfg(test)]
    pub(super) fn failures(&self) -> usize {
        self.failures.len()
    }
}

// ── Singleflight ──────────────────────────────────────────────────────────────

/// How a summary in flight ended, as followers see it.
pub(super) enum Settled {
    Summary(String),
    Failed(Failure),
}

/// The state of one summary in flight. A watch channel keeps the last value, so a follower
/// that arrives after the leader settled still sees the result: nothing can be missed.
#[derive(Clone)]
pub(super) enum Flight {
    Pending,
    Settled(Arc<Settled>),
    /// The leader was dropped (its request was cancelled) before it settled.
    Abandoned,
}

/// Summaries in flight, by what they summarize. The first request for a key leads; identical
/// requests that arrive while it runs follow it instead of paying again.
#[derive(Default)]
pub(super) struct Flights {
    open: Mutex<HashMap<FlightKey, watch::Receiver<Flight>>>,
    /// Requests that followed an existing flight; tests wait on it instead of sleeping.
    #[cfg(test)]
    followed: std::sync::atomic::AtomicUsize,
}

pub(super) enum Joined<'a> {
    Leader(Leader<'a>),
    Follower(watch::Receiver<Flight>),
}

/// The right to run one summary. Dropping it unsettled (cancellation, panic) frees the key and
/// wakes the followers, who contend again.
pub(super) struct Leader<'a> {
    flights: &'a Flights,
    key: FlightKey,
    tx: watch::Sender<Flight>,
}

impl Flights {
    pub(super) fn join(&self, key: &FlightKey) -> Joined<'_> {
        let mut open = self.open.lock();
        if let Some(flight) = open.get(key) {
            #[cfg(test)]
            self.followed
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            return Joined::Follower(flight.clone());
        }
        let (tx, rx) = watch::channel(Flight::Pending);
        open.insert(key.clone(), rx);
        Joined::Leader(Leader {
            flights: self,
            key: key.clone(),
            tx,
        })
    }

    #[cfg(test)]
    pub(super) fn open(&self) -> usize {
        self.open.lock().len()
    }

    #[cfg(test)]
    pub(super) fn followed(&self) -> usize {
        self.followed.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl Leader<'_> {
    /// Publishes the result to every follower and frees the key.
    pub(super) fn settle(self, settled: Settled) {
        self.tx.send_replace(Flight::Settled(Arc::new(settled)));
    }
}

impl Drop for Leader<'_> {
    fn drop(&mut self) {
        self.flights.open.lock().remove(&self.key);
        self.tx.send_if_modified(|state| {
            if matches!(state, Flight::Pending) {
                *state = Flight::Abandoned;
                true
            } else {
                false
            }
        });
    }
}

/// Waits until the flight is no longer pending.
pub(super) async fn settled(flight: &mut watch::Receiver<Flight>) -> Flight {
    match flight
        .wait_for(|state| !matches!(state, Flight::Pending))
        .await
    {
        Ok(state) => (*state).clone(),
        Err(_) => Flight::Abandoned,
    }
}
