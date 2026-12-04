//! Prefix warm-up: parallel requests that share a long prompt prefix do not all pay to write it.
//!
//! A provider with an explicit prompt cache (Anthropic Messages) stores a prefix while it
//! processes the first request that carries it, and can serve that entry to other requests only
//! once that first response has started. Agents that fork one large context at the same moment
//! therefore each find nothing cached and each write the whole prefix, at the cache-write price.
//!
//! [`PrefixWarmup`] makes the first such request on an account the *leader*: it goes upstream
//! alone. Requests for the same prefix that arrive meanwhile are *followers*: they wait until the
//! leader's response has started (or failed, or `max_wait_ms` has passed) and then all proceed at
//! once, able to read the entry the leader wrote. No request and no answer changes; only the
//! moment a follower is sent.
//!
//! # Cost and benefit
//!
//! - A follower waits for the leader's time to first byte, at most `max_wait_ms`. For a streaming
//!   request that is the arrival of the response headers. For a non-streaming request the
//!   gateway only sees the response once it is complete, so a follower waits for all of it. A
//!   request that finds nothing in flight is not delayed.
//! - The saving is the cache-write premium on each follower's share of the prefix, and only when
//!   the leader's response did make the entry readable. That depends on where the client places
//!   its cache breakpoints, so no saving is assumed here: compare the cache-write tokens of
//!   requests that record a warm-up outcome with those that do not.
//! - A waiting follower holds its admission permit, so it counts against the gateway's capacity,
//!   but no connection slot. It stays on the connection chosen before it waited and reserves a
//!   slot only when it is released: if that connection is full by then it fails as any request
//!   does at slot reservation and is not routed again. Keep `max_concurrent` at or above the
//!   number of forks you expect to run in parallel.
//! - Only a request that goes to an Anthropic Messages provider, is not a no-store request, and
//!   shares an estimated `min_tokens` or more with its siblings takes part. Everything else passes.
//!
//! # Failing safe
//!
//! - A follower waits on a `tokio::sync::watch` value, not on a notification. One that starts
//!   waiting after the leader finished still sees the verdict, so there is no lost wake-up.
//! - The leader is an RAII [`Leader`]. However its request ends (error, `?`, cancellation, panic)
//!   dropping it frees the prefix and releases every follower at once.
//! - Every wait has a deadline: `max_wait_ms`, or the client's own deadline when that is sooner.
//! - At most `max_in_flight` distinct prefixes are tracked. Beyond that a request is not held and
//!   never blocks on the table. Memory is one digest and one channel per prefix in flight, gone
//!   when its leader is.
//! - A prefix is kept as a SHA-256 digest only, for as long as its leader's request is in flight.
//!   The digest is never logged.

use std::collections::HashMap;
use std::io;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use serde::Serialize;
use sha2::{Digest, Sha256};
use tokio::sync::watch;
use tokio::time::{timeout_at, Instant};
use vkdg_core::efficiency::{PrefixWarmupConfig, WarmupOutcome};
use vkdg_core::pipeline::PipelineCtx;
use vkdg_core::{ConnectionId, RequestEnvelope};
use vkdg_operations::{
    ConversationRequest, Message, Operation, ServerTool, SystemBlock, ThinkingRequest, Tool,
    ToolChoice, WireFormat,
};
use vkdg_policy_compress::{estimate_message_tokens, estimate_request_tokens};

use crate::efficiency::EfficiencySnapshot;
use crate::PipelineState;

// ── The key ───────────────────────────────────────────────────────────────────

/// Identity of a prompt prefix on one connection: a SHA-256 digest, never the content.
///
/// The digest covers the connection (a provider's prompt cache belongs to one account), the
/// model, the system prompt, the tools, `tool_choice`, the reasoning request, the position and
/// `ttl` of every cache breakpoint, and every message **but the last**. Parallel forks share the
/// whole history and differ in their final turn, so they get one key.
///
/// A key that is too coarse only makes a request wait for a request it gains nothing from. One
/// that is too fine only lets a request skip the gate. Neither changes an answer, so the key
/// favours being simple and cheap over being exact.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct PrefixKey([u8; 32]);

/// What is hashed. Field order is the hashed order, which is also the order a provider reads a
/// prompt in (tools, then system, then messages).
#[derive(Serialize)]
struct Document<'a> {
    connection: &'a str,
    model: &'a str,
    tools: &'a [Tool],
    server_tools: &'a [ServerTool],
    system: Option<&'a str>,
    system_blocks: &'a [SystemBlock],
    tool_choice: Option<&'a ToolChoice>,
    disable_parallel_tool_use: bool,
    thinking: Option<&'a ThinkingRequest>,
    messages: &'a [Message],
}

/// Feeds serialized JSON straight into the digest: the prompt is never copied.
struct DigestWriter<'a>(&'a mut Sha256);

impl io::Write for DigestWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.update(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl PrefixKey {
    /// The key of `request` as it is sent over `connection`, or `None` when it cannot be
    /// serialized, in which case the request simply skips the gate.
    #[must_use]
    pub fn of(connection: &ConnectionId, request: &ConversationRequest) -> Option<Self> {
        // Exhaustive on purpose, as the response-cache key is: a new request field stops
        // compiling here until someone decides whether it can invalidate a cached prefix.
        let ConversationRequest {
            model,
            messages,
            tools,
            server_tools,
            // Output shaping and transport. None of these is part of a cached prefix.
            max_tokens: _,
            temperature: _,
            stream: _,
            stop_sequences: _,
            top_p: _,
            system,
            system_blocks,
            // Derived from fields hashed here (tools, thinking, images) and from `stream`,
            // and never read when an Anthropic body is built.
            required_capabilities: _,
            thinking,
            // Routing hints for the gateway and for other providers, not prompt content.
            session_id: _,
            cache_key: _,
            tool_choice,
            disable_parallel_tool_use,
        } = request;
        // Forks differ in their final turn only; everything before it is what they share.
        let shared = &messages[..messages.len().saturating_sub(1)];
        let document = Document {
            connection: connection.0.as_str(),
            model,
            tools,
            server_tools,
            system: system.as_deref(),
            system_blocks,
            tool_choice: tool_choice.as_ref(),
            disable_parallel_tool_use: *disable_parallel_tool_use,
            thinking: thinking.as_ref(),
            messages: shared,
        };
        let mut digest = Sha256::new();
        serde_json::to_writer(DigestWriter(&mut digest), &document).ok()?;
        Some(Self(digest.finalize().into()))
    }
}

/// The digest says nothing a log should keep, so it is not printed.
impl std::fmt::Debug for PrefixKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PrefixKey(..)")
    }
}

// ── The table ─────────────────────────────────────────────────────────────────

/// What the leader of a prefix ended with, as followers see it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// The leader is still on its way upstream.
    Pending,
    /// The provider answered the leader: the prefix is cached from here on.
    Responded,
    /// The leader failed, or its request was cancelled, before an answer.
    Failed,
}

/// The prefixes whose leaders are in flight, each with the channel its followers watch.
type Flights = Mutex<HashMap<PrefixKey, watch::Sender<State>>>;

/// The prefixes being sent upstream right now. See the module docs.
pub struct PrefixWarmup {
    flights: Arc<Flights>,
    max_wait: Duration,
    max_in_flight: usize,
}

/// What [`PrefixWarmup::enter`] made of a request.
#[derive(Debug)]
pub enum Entry {
    /// First for its prefix: send it, and hold the [`Leader`] until the provider has answered.
    Leader(Leader),
    /// Another request was sending the same prefix; the wait is over and ended as given.
    Follower(Waited),
    /// `max_in_flight` prefixes are being tracked already. The request is not held and holds
    /// nobody up.
    Skipped,
}

/// How a follower's wait ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Waited {
    /// The leader's response started: the prefix can be read from the provider's cache.
    Responded,
    /// The leader failed or was cancelled before any response: nothing was cached.
    LeaderFailed,
    /// The deadline came with the leader still on its way.
    TimedOut,
}

impl Waited {
    /// How the request's report records this ending.
    fn outcome(self) -> WarmupOutcome {
        match self {
            Self::Responded => WarmupOutcome::Follower,
            Self::LeaderFailed => WarmupOutcome::LeaderFailed,
            Self::TimedOut => WarmupOutcome::TimedOut,
        }
    }
}

/// What registering a request for a prefix found.
enum Join {
    Leader(Leader),
    Follower(Follower),
    Full,
}

impl PrefixWarmup {
    /// A table with the wait and size limits of `config`. The limits are fixed for the life of
    /// the table: a changed configuration gets a new one.
    pub fn new(config: &PrefixWarmupConfig) -> Self {
        Self {
            flights: Arc::new(Mutex::new(HashMap::new())),
            max_wait: Duration::from_millis(config.max_wait_ms),
            max_in_flight: config.max_in_flight,
        }
    }

    /// Register a request for `key`: lead it, or wait for the request that already does.
    ///
    /// A follower waits at most `max_wait_ms`, and not past `cutoff` (the client's own deadline)
    /// when that is sooner. Joining a prefix in flight never counts against `max_in_flight`;
    /// only a new prefix does, so a burst of forks cannot fill the table.
    ///
    /// Cancel safe: dropping the future while it waits leaves nothing behind. Dropping the
    /// returned [`Leader`], however the request ends, releases the followers.
    pub async fn enter(&self, key: PrefixKey, cutoff: Option<Instant>) -> Entry {
        match self.join(key) {
            Join::Leader(leader) => Entry::Leader(leader),
            Join::Full => Entry::Skipped,
            Join::Follower(follower) => {
                let patience = Instant::now() + self.max_wait;
                let deadline = cutoff.map_or(patience, |cutoff| patience.min(cutoff));
                Entry::Follower(follower.wait(deadline).await)
            }
        }
    }

    fn join(&self, key: PrefixKey) -> Join {
        let mut flights = self.flights.lock();
        if let Some(sender) = flights.get(&key) {
            return Join::Follower(Follower {
                state: sender.subscribe(),
            });
        }
        if flights.len() >= self.max_in_flight {
            return Join::Full;
        }
        flights.insert(key, watch::channel(State::Pending).0);
        Join::Leader(Leader {
            flights: Arc::clone(&self.flights),
            key,
            answered: false,
        })
    }

    /// Prefixes with a leader in flight.
    pub fn in_flight_count(&self) -> usize {
        self.flights.lock().len()
    }

    /// Requests parked behind a leader right now, across all prefixes: how many are being
    /// held at this moment. Also lets a test wait until a follower is really waiting instead of
    /// sleeping and hoping.
    pub fn follower_count(&self) -> usize {
        self.flights
            .lock()
            .values()
            .map(watch::Sender::receiver_count)
            .sum()
    }
}

/// The request that goes upstream first for its prefix. Dropping it, however the request ends,
/// frees the prefix and releases the followers: as failed unless [`finish`](Self::finish) said
/// the provider answered.
pub struct Leader {
    flights: Arc<Flights>,
    key: PrefixKey,
    answered: bool,
}

impl Leader {
    /// The upstream call is over: `answered` is whether the provider's response started. Frees
    /// the prefix and releases the followers either way.
    pub fn finish(mut self, answered: bool) {
        self.answered = answered;
    }
}

impl Drop for Leader {
    fn drop(&mut self) {
        let verdict = if self.answered {
            State::Responded
        } else {
            State::Failed
        };
        // Free the prefix and release the followers under one lock, so a request that joins
        // never sees a prefix whose leader is already gone.
        let mut flights = self.flights.lock();
        if let Some(sender) = flights.remove(&self.key) {
            sender.send_modify(|state| *state = verdict);
        }
    }
}

impl std::fmt::Debug for Leader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Leader")
            .field("answered", &self.answered)
            .finish_non_exhaustive()
    }
}

/// A request waiting on a leader.
struct Follower {
    state: watch::Receiver<State>,
}

impl Follower {
    async fn wait(mut self, deadline: Instant) -> Waited {
        let settled = timeout_at(
            deadline,
            self.state.wait_for(|state| *state != State::Pending),
        )
        .await;
        match settled {
            Err(_) => Waited::TimedOut,
            // Unreachable while `Leader::drop` settles the prefix before it lets go of the
            // channel; a channel that vanished without a verdict is a leader that failed.
            Ok(Err(_)) => Waited::LeaderFailed,
            Ok(Ok(state)) => match *state {
                State::Responded => Waited::Responded,
                State::Failed | State::Pending => Waited::LeaderFailed,
            },
        }
    }
}

// ── The pipeline's side ───────────────────────────────────────────────────────

/// Take part in the warm-up for `operation`, which is about to go to `connection`.
///
/// Returns the claim to hold until the upstream call returns (`finish` it with whether the
/// call produced a response; dropping it counts as failed), when this request is the first for
/// its prefix. A follower waits here, before it takes a connection slot, then returns `None`
/// with the outcome and the wait on the request's report; so does every request that is not
/// eligible: the feature is off, the operation is not a conversation, the request is no-store,
/// the provider does not speak Anthropic Messages, or what siblings would share is too small.
pub(crate) async fn admit(
    pipeline: &PipelineState,
    ctx: &mut PipelineCtx,
    efficiency: &EfficiencySnapshot,
    operation: &Operation,
    connection: &ConnectionId,
) -> Option<Leader> {
    let table = efficiency.warmup.as_ref()?;
    let Operation::Conversation(request) = operation else {
        return None;
    };
    // A no-store request shares nothing with other requests, waiting included.
    if ctx.envelope.content_storage_bypass {
        return None;
    }
    if !speaks_anthropic(pipeline, connection).await {
        return None;
    }
    if shared_tokens(request) < efficiency.config.prefix_warmup.min_tokens {
        return None;
    }
    let key = PrefixKey::of(connection, request)?;
    hold(table, key, ctx).await
}

/// Enter `table` for `key` and record the outcome, and the wait of a follower, on the report.
async fn hold(table: &PrefixWarmup, key: PrefixKey, ctx: &mut PipelineCtx) -> Option<Leader> {
    let started = Instant::now();
    let cutoff = client_cutoff(&ctx.envelope, started);
    match table.enter(key, cutoff).await {
        Entry::Leader(leader) => {
            ctx.optimization.warmup = Some(WarmupOutcome::Leader);
            Some(leader)
        }
        Entry::Follower(waited) => {
            ctx.optimization.warmup = Some(waited.outcome());
            ctx.optimization.warmup_wait_ms =
                Some(u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX));
            None
        }
        Entry::Skipped => {
            tracing::debug!("prefix warm-up table is full; the request is not held");
            None
        }
    }
}

/// Estimated tokens that parallel forks of `request` share: all of it but its last message.
///
/// The same `ceil(bytes / 4)` budget compaction uses, not tokenizer output. The last message is
/// left out because it is the part that differs between forks: a large final turn on a small
/// shared prefix gives a follower nothing worth waiting for.
fn shared_tokens(request: &ConversationRequest) -> u32 {
    let last = request.messages.last().map_or(0, estimate_message_tokens);
    estimate_request_tokens(request).saturating_sub(last)
}

/// True when `connection` is served by an adapter that speaks the Anthropic Messages dialect
/// (`anthropic`, `claude-code`, or an `anthropic-compat` endpoint): the providers whose prompt
/// cache this gate is about.
async fn speaks_anthropic(pipeline: &PipelineState, connection: &ConnectionId) -> bool {
    let Some(slot) = pipeline.catalog.get(connection) else {
        return false;
    };
    let live = slot.read().await;
    pipeline
        .provider_registry
        .get(live.config.provider.adapter_id())
        .is_some_and(|adapter| {
            adapter.wire_format(&live.config) == Some(WireFormat::AnthropicMessages)
        })
}

/// The moment the client's own deadline, if it set one, runs out.
fn client_cutoff(envelope: &RequestEnvelope, now: Instant) -> Option<Instant> {
    let deadline = envelope.deadline?;
    let left = (deadline - chrono::Utc::now())
        .to_std()
        .unwrap_or(Duration::ZERO);
    Some(now + left)
}

#[cfg(test)]
mod tests;
