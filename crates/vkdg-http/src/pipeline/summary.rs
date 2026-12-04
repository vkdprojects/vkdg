//! Model summarization of older conversation turns (`compaction.strategy = summarize`).
//!
//! [`SummaryRuntime::summarize`] replaces the older part of a long conversation with a summary
//! a configured model wrote, and does so only when the operator enabled compaction and chose the
//! `summarize` strategy (both default off). Planning and splicing are the pure half
//! (`vkdg_policy_compress::{plan_summary, apply_summary}`); this module is the half with side
//! effects: a real, bounded model call through the gateway's own routing, credentials and
//! upstream client ([`dispatch`]) and the state that keeps it from being paid for twice
//! ([`memo`]).
//!
//! # Contract
//!
//! - The caller passes the client's full history every turn and sends what comes back. The
//!   result is the request to send instead (`Some`), or `None`: send the original unchanged.
//!   Every failure is `None`; context is never dropped without a summary standing in for it.
//! - A summary is spliced in as one user message framed as untrusted data, never as system
//!   text. Recent turns, the first message, system messages and tool exchanges stay whole.
//! - Summaries are memoized per conversation (tenant, client, session, summary model and
//!   constraints) and replayed on later turns, so unchanged history stays byte-identical and a
//!   paid call only happens when the replayed request again exceeds `trigger_tokens`.
//!   Identical prefixes in flight at once share one call. A request that asked for no content
//!   retention (`content_storage_bypass`: no-log keys, `x-vkdg-no-store`) is never summarized,
//!   memoized or replayed. A plain `cache_bypass` only skips the response cache; the summary
//!   memo still applies to it.
//! - One deadline (`timeout_ms`) bounds permit wait, routing, credential fetch, connect, send
//!   and the body read; `max_concurrent` bounds summary calls in flight; the input is bounded by
//!   `max_input_bytes` and the output by `max_tokens`. Dropping the future cancels the call and
//!   releases every slot.
//! - The outcome carries only what the provider reported (tokens, cache tokens) and the list
//!   price of the connection that served it. `error_code` is one of a fixed vocabulary, never a
//!   provider body: `timeout`, `upstream_<status>`, `upstream_unreachable`, `model_unavailable`,
//!   `credential_unavailable`, `forbidden`, `route_unsupported`, `provider_unsupported`,
//!   `budget_exceeded`, `malformed_response`, `response_too_large`, `empty_summary`,
//!   `tool_call_response`, `summary_truncated`, `incomplete_response`, `summary_too_long`,
//!   `plan_mismatch`, `nothing_to_summarize`, `input_too_large`, `not_worth_it`,
//!   `recent_failure`, `leader_cancelled`, `busy` and `content_storage_bypassed`.
//!
//! # Status
//!
//! `completed` (a call was made and used), `cached` (replayed or shared, no usage), `failed` (a
//! summary was needed and could not be obtained) and `skipped` (not attempted, with the reason).

mod dispatch;
mod memo;

#[cfg(test)]
mod tests;

use std::ops::Deref;
use std::sync::atomic::AtomicUsize;
use std::time::Duration;

use parking_lot::Mutex;
use sha2::{Digest, Sha256};
use tokio::sync::Semaphore;
use tokio::time::{timeout_at, Instant};
use vkdg_core::efficiency::{CompactionConfig, CompactionStrategy, SummaryConfig, SummaryOutcome};
use vkdg_core::{ConnectionId, RequestEnvelope};
use vkdg_operations::ConversationRequest;
use vkdg_policy_compress::{
    apply_summary_in_place, estimate_request_tokens, plan_summary, SummaryError, SummaryOptions,
    SummaryPlan,
};

use self::memo::{settled, Anchor, Flight, Flights, Joined, Level, Limits, Memo, Settled};
use crate::PipelineState;

const COMPLETED: &str = "completed";
const CACHED: &str = "cached";
const FAILED: &str = "failed";
const SKIPPED: &str = "skipped";

/// Leading messages that are never summarized: the opening message keeps the user's own words
/// for the task.
const PROTECTED_PREFIX: usize = 1;
/// A summary call is only worth its price when the request shrinks by at least this many
/// estimated tokens, the summary itself already reserved.
const MIN_NET_REDUCTION_TOKENS: u32 = 512;
/// Times one request contends for the same in-flight summary. A leader that went away (its
/// request was cancelled) is replaced by one of its followers.
const JOIN_ATTEMPTS: usize = 3;

/// What a summary attempt tells its caller.
#[derive(Debug, Default)]
pub struct SummaryResult {
    /// The request to send instead of the one given: a replayed and/or fresh summary stands in
    /// for the older turns. `None`: send the original unchanged (always the case on failure).
    pub(crate) request: Option<ConversationRequest>,
    /// What happened, for the request's optimization report. `None`: nothing was needed
    /// (compaction off, another strategy, or the request is below `trigger_tokens`), so no work
    /// was done and nothing was spent.
    pub(crate) outcome: Option<SummaryOutcome>,
}

/// Summarization state of one configuration: the cap on concurrent calls, the memoized
/// summaries and the calls in flight. Build one per [`SummaryConfig`] and keep it for as long
/// as that configuration lives; a new configuration gets a new runtime (and so a clean memo).
pub struct SummaryRuntime {
    /// Summary calls in flight, process wide for this configuration.
    gate: Semaphore,
    memo: Mutex<Memo>,
    flights: Flights,
    /// Turn of the round robin used when no route claims the summary model.
    turn: AtomicUsize,
}

impl std::fmt::Debug for SummaryRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SummaryRuntime").finish_non_exhaustive()
    }
}

impl SummaryRuntime {
    pub(crate) fn new(config: &SummaryConfig) -> Self {
        Self::with_limits(config, Limits::default())
    }

    fn with_limits(config: &SummaryConfig, limits: Limits) -> Self {
        Self {
            gate: Semaphore::new(config.max_concurrent.max(1)),
            memo: Mutex::new(Memo::new(limits)),
            flights: Flights::default(),
            turn: AtomicUsize::new(0),
        }
    }

    /// Compacts `request` with a model-written summary when `config` asks for it and the
    /// conversation is long enough; see the module docs for the contract.
    ///
    /// Cheap when there is nothing to do: a disabled or non-summarize `config` returns at once,
    /// and a conversation with no memoized summary below `trigger_tokens` costs one token
    /// estimate. `request` and `envelope` are only read.
    pub(crate) async fn summarize(
        &self,
        pipeline: &PipelineState,
        request: &ConversationRequest,
        envelope: &RequestEnvelope,
        config: &CompactionConfig,
    ) -> SummaryResult {
        if !config.enabled || config.strategy != CompactionStrategy::Summarize {
            return SummaryResult::default();
        }
        let started = Instant::now();
        if envelope.content_storage_bypass {
            // The caller asked that none of its content be kept or replayed. A summary that
            // cannot be memoized would be paid for again every turn, so none is made.
            let due = estimate_request_tokens(request) >= config.trigger_tokens;
            return SummaryResult {
                request: None,
                outcome: due.then(|| {
                    unfinished(
                        config,
                        &Failure::skipped("content_storage_bypassed"),
                        started,
                    )
                }),
            };
        }

        let chain = chain_key(envelope, request, config);
        let (replayed, anchor) = match self.replay(chain, request) {
            Some((replayed, anchor)) => (Some(replayed), Some(anchor)),
            None => (None, None),
        };
        let current = replayed.as_ref().unwrap_or(request);
        if estimate_request_tokens(current) < config.trigger_tokens {
            // Nothing new to summarize. An earlier summary still replays, so the prefix a
            // provider has already cached stays byte-identical turn after turn.
            let outcome = replayed.is_some().then(|| cached(config, started));
            return SummaryResult {
                request: replayed,
                outcome,
            };
        }

        let options = SummaryOptions {
            keep_recent_turns: config.keep_recent_turns,
            protected_prefix: PROTECTED_PREFIX,
            max_input_bytes: config.summary.max_input_bytes,
            ..SummaryOptions::new(config.target_tokens, config.summary.max_tokens)
        };
        let mut plan = match plan_summary(current, &options) {
            Ok(plan) => plan,
            Err(error) => {
                return keep(
                    replayed,
                    &Failure::skipped(error_code(&error)),
                    config,
                    started,
                )
            }
        };
        if plan.tokens_before.saturating_sub(plan.tokens_after) < MIN_NET_REDUCTION_TOKENS {
            return keep(replayed, &Failure::skipped("not_worth_it"), config, started);
        }
        let key = FlightKey {
            chain,
            start: plan.start,
            end: plan.end,
            fingerprint: plan.fingerprint.clone(),
        };
        if self.memo.lock().recently_failed(&key, Instant::now()) {
            return keep(
                replayed,
                &Failure::skipped("recent_failure"),
                config,
                started,
            );
        }

        let transcript = std::mem::take(&mut plan.transcript);
        let run = Run {
            pipeline,
            envelope,
            config,
            chain,
            anchor,
            deadline: started + Duration::from_millis(config.summary.timeout_ms),
        };
        // The summary is spliced into this copy. A refused splice leaves it exactly as it was,
        // so it is also what goes out when no new summary can be had.
        let replayed_earlier = replayed.is_some();
        let mut working = replayed.unwrap_or_else(|| request.clone());
        match self
            .obtain(&run, &key, &plan, transcript, &mut working)
            .await
        {
            Ok(done) => {
                let outcome = match &done.paid {
                    Some(paid) => completed(config, paid, started),
                    None => cached(config, started),
                };
                SummaryResult {
                    request: Some(working),
                    outcome: Some(outcome),
                }
            }
            Err(failure) => {
                if failure.attempted {
                    self.memo.lock().note_failure(key, Instant::now());
                }
                keep(
                    replayed_earlier.then_some(working),
                    &failure,
                    config,
                    started,
                )
            }
        }
    }

    /// `request` with the memoized summaries of its conversation applied, oldest first, and the
    /// state of the chain they came from. `None` when there are none or the history no longer
    /// matches them (the client edited an earlier message): the chain is then forgotten and the
    /// conversation starts over.
    fn replay(
        &self,
        chain: ChainKey,
        request: &ConversationRequest,
    ) -> Option<(ConversationRequest, Anchor)> {
        let (anchor, levels) = self.memo.lock().levels(&chain, Instant::now())?;
        let mut state = request.clone();
        for level in &levels {
            if apply_summary_in_place(&mut state, &level.plan, &level.summary).is_err() {
                self.memo.lock().forget(&chain, anchor);
                return None;
            }
        }
        Some((state, anchor))
    }

    /// The summary for `plan`: by leading the call, or by following the identical call another
    /// request is already making.
    async fn obtain(
        &self,
        run: &Run<'_>,
        key: &FlightKey,
        plan: &SummaryPlan,
        transcript: String,
        base: &mut ConversationRequest,
    ) -> Result<Done, Failure> {
        for _ in 0..JOIN_ATTEMPTS {
            match self.flights.join(key) {
                Joined::Leader(leader) => {
                    let result = self.lead(run, plan, transcript, base).await;
                    leader.settle(match &result {
                        Ok(done) => Settled::Summary(done.text.clone()),
                        Err(failure) => Settled::Failed(failure.clone()),
                    });
                    return result;
                }
                Joined::Follower(mut flight) => {
                    match timeout_at(run.deadline, settled(&mut flight)).await {
                        Err(_) => return Err(Failure::before_call("timeout")),
                        Ok(Flight::Settled(shared)) => return follow(plan, base, &shared),
                        // The leader went away without an answer: contend again.
                        Ok(Flight::Abandoned | Flight::Pending) => {}
                    }
                }
            }
        }
        Err(Failure::skipped("leader_cancelled"))
    }

    /// Makes the call under the concurrency cap and the deadline, splices the answer in and
    /// memoizes it. A summary the plan refuses was still paid for, and says so.
    async fn lead(
        &self,
        run: &Run<'_>,
        plan: &SummaryPlan,
        transcript: String,
        base: &mut ConversationRequest,
    ) -> Result<Done, Failure> {
        let trace = dispatch::Trace::default();
        let ctx = dispatch::Call {
            pipeline: run.pipeline,
            envelope: run.envelope,
            config: &run.config.summary,
            turn: &self.turn,
            trace: &trace,
        };
        let attempt = async {
            // Waiting for a permit counts against the deadline like everything else.
            let Ok(_permit) = self.gate.acquire().await else {
                return Err(Failure::before_call("busy"));
            };
            dispatch::call(&ctx, transcript).await
        };
        let reply = match timeout_at(run.deadline, attempt).await {
            Ok(Ok(reply)) => reply,
            Ok(Err(failure)) => return Err(failure),
            Err(_) => {
                return Err(Failure::after_call(
                    "timeout",
                    trace.connection(),
                    Usage::default(),
                ))
            }
        };
        if let Err(error) = apply_summary_in_place(base, plan, &reply.text) {
            return Err(Failure::after_call(
                error_code(&error),
                Some(reply.connection),
                reply.usage,
            ));
        }
        // Memoized before the flight settles, so a request arriving right after finds either.
        self.memo.lock().commit(
            run.chain,
            run.anchor,
            Level {
                plan: plan.clone(),
                summary: reply.text.clone(),
            },
            Instant::now(),
        );
        Ok(Done {
            text: reply.text,
            paid: Some(Paid {
                usage: reply.usage,
                connection: reply.connection,
            }),
        })
    }
}

/// A follower's view of a settled flight: it applies the leader's text to its own copy.
fn follow(
    plan: &SummaryPlan,
    base: &mut ConversationRequest,
    outcome: &Settled,
) -> Result<Done, Failure> {
    match outcome {
        Settled::Summary(text) => apply_summary_in_place(base, plan, text)
            .map(|()| Done {
                text: text.clone(),
                paid: None,
            })
            .map_err(|error| Failure::skipped(error_code(&error))),
        Settled::Failed(failure) => Err(failure.shared()),
    }
}

/// What one request needs to lead or follow a summary.
struct Run<'a> {
    pipeline: &'a PipelineState,
    envelope: &'a RequestEnvelope,
    config: &'a CompactionConfig,
    chain: ChainKey,
    /// The chain state this request replayed; its new level appends there.
    anchor: Option<Anchor>,
    deadline: Instant,
}

/// How a summary was obtained; the summary itself is spliced into the caller's request.
struct Done {
    /// The model's text, for followers.
    text: String,
    /// Present for the request that paid for the call; `None` for one that shared it.
    paid: Option<Paid>,
}

struct Paid {
    usage: Usage,
    connection: String,
}

fn error_code(error: &SummaryError) -> &'static str {
    match error {
        SummaryError::NothingToSummarize => "nothing_to_summarize",
        SummaryError::InputTooLarge { .. } => "input_too_large",
        SummaryError::EmptySummary => "empty_summary",
        SummaryError::SummaryTooLong { .. } => "summary_too_long",
        SummaryError::PlanMismatch => "plan_mismatch",
    }
}

// ── Keys ──────────────────────────────────────────────────────────────────────

/// One conversation's summaries: who is talking, in which conversation, and under which summary
/// constraints. A summary made under other constraints is never replayed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct ChainKey([u8; 32]);

/// One summary: a conversation and the exact span it replaces (the span's content hash is part
/// of the key, so equal keys mean equal text to summarize).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct FlightKey {
    chain: ChainKey,
    start: usize,
    end: usize,
    fingerprint: String,
}

fn chain_key(
    envelope: &RequestEnvelope,
    request: &ConversationRequest,
    config: &CompactionConfig,
) -> ChainKey {
    let mut hasher = Sha256::new();
    absorb(&mut hasher, b"vkdg.summary.v1");
    absorb(&mut hasher, envelope.tenant_id.0.as_bytes());
    absorb(&mut hasher, envelope.client_id.0.as_bytes());
    match &envelope.session_key {
        Some(session) => absorb(&mut hasher, session.0.as_bytes()),
        None => absorb(&mut hasher, &opening(request)),
    }
    absorb(&mut hasher, config.summary.model.as_bytes());
    for number in [
        u64::from(config.summary.max_tokens),
        wide(config.summary.max_input_bytes),
        wide(config.keep_recent_turns),
        u64::from(config.target_tokens),
        wide(PROTECTED_PREFIX),
    ] {
        absorb(&mut hasher, &number.to_le_bytes());
    }
    let digest = hasher.finalize();
    let mut key = [0_u8; 32];
    key.copy_from_slice(digest.as_slice());
    ChainKey(key)
}

/// Digest of the conversation's first message, for a request with no session key.
fn opening(request: &ConversationRequest) -> Vec<u8> {
    // `Message` serialises infallibly; an empty fallback would only widen the key within one
    // client's own scope.
    let first = serde_json::to_vec(&request.messages.first()).unwrap_or_default();
    Sha256::digest(first).to_vec()
}

/// Length-prefixed, so `("ab", "c")` and `("a", "bc")` hash differently.
fn absorb(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update(wide(bytes.len()).to_le_bytes());
    hasher.update(bytes);
}

fn wide(n: usize) -> u64 {
    u64::try_from(n).unwrap_or(u64::MAX)
}

// ── Usage, failures and outcomes ──────────────────────────────────────────────

/// What a provider reported for one summary call. A field is `None` until the provider said it:
/// nothing here is estimated.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Usage {
    /// Input tokens the bill counts: fresh plus cache reads and writes.
    input: Option<u64>,
    output: Option<u64>,
    cache_read: Option<u64>,
    cache_write: Option<u64>,
    /// Microdollars at the connection's list price; `None` when unpriced or half reported.
    cost: Option<u64>,
}

impl Usage {
    /// Tokens known to have been spent, for quota accounting.
    fn tokens(&self) -> u64 {
        self.input
            .unwrap_or(0)
            .saturating_add(self.output.unwrap_or(0))
    }
}

/// A summary that was needed and not obtained.
///
/// One pointer wide on purpose: it is the `Err` of every step between the provider and the
/// caller, and the success path should not carry room for the detail. Reads (`failure.code`,
/// `failure.usage`, ...) go straight through to [`FailureDetail`].
#[derive(Debug, Clone)]
struct Failure(Box<FailureDetail>);

#[derive(Debug, Clone)]
struct FailureDetail {
    status: &'static str,
    /// From the fixed vocabulary in the module docs; never provider text.
    code: String,
    connection: Option<String>,
    usage: Usage,
    /// A provider was involved, so the same attempt is not worth repeating right away.
    attempted: bool,
}

impl Deref for Failure {
    type Target = FailureDetail;

    fn deref(&self) -> &FailureDetail {
        &self.0
    }
}

impl Failure {
    fn new(
        status: &'static str,
        code: impl Into<String>,
        connection: Option<String>,
        usage: Usage,
        attempted: bool,
    ) -> Self {
        Self(Box::new(FailureDetail {
            status,
            code: code.into(),
            connection,
            usage,
            attempted,
        }))
    }

    /// Not attempted: the plan or the state of the gateway said no.
    fn skipped(code: &str) -> Self {
        Self::new(SKIPPED, code, None, Usage::default(), false)
    }

    /// Could not be started (no model, credential or route); nothing reached a provider.
    fn before_call(code: &str) -> Self {
        Self::new(FAILED, code, None, Usage::default(), false)
    }

    /// A provider was involved; `usage` is what it reported, when it did.
    fn after_call(code: impl Into<String>, connection: Option<String>, usage: Usage) -> Self {
        Self::new(FAILED, code, connection, usage, true)
    }

    fn on(mut self, id: &ConnectionId) -> Self {
        self.0.connection = Some(id.0.clone());
        self
    }

    /// The same failure as a follower sees it: the leader paid, the follower did not.
    fn shared(&self) -> Self {
        Self::new(
            self.status,
            self.code.as_str(),
            None,
            Usage::default(),
            false,
        )
    }
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

fn report(config: &CompactionConfig, status: &str, started: Instant) -> SummaryOutcome {
    SummaryOutcome {
        model: config.summary.model.clone(),
        status: status.to_owned(),
        latency_ms: elapsed_ms(started),
        ..SummaryOutcome::default()
    }
}

/// A call was made and used.
fn completed(config: &CompactionConfig, paid: &Paid, started: Instant) -> SummaryOutcome {
    SummaryOutcome {
        connection_id: Some(paid.connection.clone()),
        input_tokens: paid.usage.input,
        output_tokens: paid.usage.output,
        cache_read_tokens: paid.usage.cache_read,
        cache_write_tokens: paid.usage.cache_write,
        cost_microdollars: paid.usage.cost,
        ..report(config, COMPLETED, started)
    }
}

/// Replayed or shared: no call, so the usage is known to be zero.
fn cached(config: &CompactionConfig, started: Instant) -> SummaryOutcome {
    SummaryOutcome {
        input_tokens: Some(0),
        output_tokens: Some(0),
        cache_read_tokens: Some(0),
        cache_write_tokens: Some(0),
        cost_microdollars: Some(0),
        ..report(config, CACHED, started)
    }
}

/// A summary that was needed and not obtained, with whatever usage the provider did report.
fn unfinished(config: &CompactionConfig, failure: &Failure, started: Instant) -> SummaryOutcome {
    SummaryOutcome {
        connection_id: failure.connection.clone(),
        input_tokens: failure.usage.input,
        output_tokens: failure.usage.output,
        cache_read_tokens: failure.usage.cache_read,
        cache_write_tokens: failure.usage.cache_write,
        cost_microdollars: failure.usage.cost,
        error_code: Some(failure.code.clone()),
        ..report(config, failure.status, started)
    }
}

/// No new summary: `request` is whatever the replay left (or `None`, the original).
fn keep(
    request: Option<ConversationRequest>,
    failure: &Failure,
    config: &CompactionConfig,
    started: Instant,
) -> SummaryResult {
    if failure.status == FAILED {
        tracing::warn!(
            model = %config.summary.model,
            code = %failure.code,
            "summary failed; the request goes out without it"
        );
    } else {
        tracing::debug!(code = %failure.code, "summary skipped");
    }
    SummaryResult {
        request,
        outcome: Some(unfinished(config, failure, started)),
    }
}
