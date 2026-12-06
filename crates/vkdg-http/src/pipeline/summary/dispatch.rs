//! The model call behind one summary: routed, credentialed, bounded and never streamed.
//!
//! It runs on the gateway's own routing, catalog, credential, adapter and HTTP pieces and
//! deliberately not through `run_conversation_pipeline`: nothing a client request gets (response
//! cache, dedup, context compression, compaction, memory, the global system prompt) is applied to it, so
//! a summary can never trigger another summary. Routing eligibility, tier hints, route hooks,
//! cooldowns and failover are the ones normal traffic uses; no tier is bypassed.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};

use bytes::Bytes;
use futures::{Stream, StreamExt};
use parking_lot::Mutex;
use tokio::sync::RwLock;
use vkdg_connections::{Connection, ConnectionConfig, ConnectionGuard, ProviderKind};
use vkdg_core::efficiency::SummaryConfig;
use vkdg_core::pricing::{price_for, BilledTokens, ModelPrice};
use vkdg_core::{ConnectionId, RequestEnvelope, VkdgError};
use vkdg_operations::{
    ConversationEvent, ConversationRequest, Message, MessageContent, Operation, Role, StopReason,
    UsageCount, WireFormat,
};
use vkdg_policy_compress::SUMMARIZER_INSTRUCTIONS;
use vkdg_provider_sdk::{json_decoder_for, ConversationStreamDecoder, ProviderAdapter};
use vkdg_routing::{EligibilityFilter, RoutingHints};

use super::{Failure, Usage};
use crate::hooks::HookRequest;
use crate::pipeline::helpers::{cools_connection, fails_over};
use crate::pipeline::inner::cool_connection;
use crate::pipeline::tier_hints::add_subscription_first_inputs;
use crate::upstream::{UpstreamRequest, UpstreamResponse};
use crate::PipelineState;

/// Connections tried for one summary: the router's pick, then siblings after a rate limit.
const MAX_ATTEMPTS: usize = 3;
/// Response bytes allowed besides what the output budget can explain (JSON framing, usage,
/// reasoning some providers echo).
const BODY_BASE_BYTES: usize = 64 * 1024;
/// Response bytes allowed per output token.
const BODY_BYTES_PER_TOKEN: usize = 16;

/// The connection a call is using, readable even when the deadline cuts the call off.
#[derive(Default)]
pub(super) struct Trace(Mutex<Option<String>>);

impl Trace {
    fn set(&self, id: &ConnectionId) {
        *self.0.lock() = Some(id.0.clone());
    }

    pub(super) fn connection(&self) -> Option<String> {
        self.0.lock().clone()
    }
}

/// Everything one call borrows from its caller.
pub(super) struct Call<'a> {
    pub(super) pipeline: &'a PipelineState,
    /// The request being compacted; read for who is asking, never modified.
    pub(super) envelope: &'a RequestEnvelope,
    pub(super) config: &'a SummaryConfig,
    /// Turn counter of the round robin used when no route claims the summary model.
    pub(super) turn: &'a AtomicUsize,
    pub(super) trace: &'a Trace,
}

/// What a usable summary call produced.
pub(super) struct Reply {
    pub(super) text: String,
    pub(super) usage: Usage,
    pub(super) connection: String,
}

/// The request built once per call, whichever connection serves it.
struct Target {
    operation: Operation,
    /// The model catalog and routes are filtered on (a combo's own model, else the configured one).
    effective_model: String,
    /// The most response bytes read before the call is abandoned.
    body_cap: usize,
}

/// Why one attempt ended without a reply.
enum Miss {
    Final(Failure),
    /// The connection cannot serve right now: leave it out and try a sibling.
    Failover(Failure, ConnectionId),
}

/// A failure that names the connection it happened on.
fn lost(failure: Failure, id: &ConnectionId) -> Miss {
    Miss::Final(failure.on(id))
}

/// Sends `transcript` to the summary model and returns its text and the usage it reported.
///
/// One non-streaming request, no tools, no thinking, at most `max_tokens` of output. Callers
/// bound the whole call (permit wait, routing, credential fetch, connect, send and the body
/// read) with their own deadline: dropping this future abandons the request and releases the
/// connection slot.
pub(super) async fn call(ctx: &Call<'_>, transcript: String) -> Result<Reply, Failure> {
    let target = target(ctx, transcript)?;
    let mut excluded: Vec<ConnectionId> = Vec::new();
    let mut first: Option<Failure> = None;
    for _ in 0..MAX_ATTEMPTS {
        match attempt(ctx, &target, &excluded).await {
            Ok(reply) => return Ok(reply),
            Err(Miss::Failover(failure, id)) => {
                excluded.push(id);
                if first.is_none() {
                    first = Some(failure);
                }
            }
            Err(Miss::Final(failure)) => {
                // Out of siblings after a rate limit: the limit is the cause worth reporting.
                return Err(match first {
                    Some(earlier) if failure.code == "model_unavailable" => earlier,
                    _ => failure,
                });
            }
        }
    }
    Err(first.unwrap_or_else(|| Failure::before_call("model_unavailable")))
}

fn target(ctx: &Call<'_>, transcript: String) -> Result<Target, Failure> {
    let pipeline = ctx.pipeline;
    let model = ctx.config.model.as_str();
    let combo = pipeline
        .combo_resolver
        .as_ref()
        .and_then(|resolver| resolver.resolve(model));
    let combo_model = combo.as_ref().and_then(|combo| combo.model.clone());
    let effective_model = combo_model.clone().unwrap_or_else(|| model.to_owned());
    // A model named by a combo's id is sent upstream as the combo's own model.
    let sent_model = match (&combo, combo_model) {
        (Some(combo), Some(own)) if combo.id == model => own,
        _ => model.to_owned(),
    };
    let limit = combo
        .as_ref()
        .and_then(|combo| combo.budget.as_ref())
        .and_then(|budget| budget.max_cost_microdollars);
    if limit
        .is_some_and(|limit| estimated_input_cost(pipeline, &sent_model, transcript.len()) > limit)
    {
        return Err(Failure::before_call("budget_exceeded"));
    }
    let request = ConversationRequest {
        model: sent_model,
        messages: vec![Message {
            role: Role::User,
            content: MessageContent::Text(transcript),
        }],
        system: Some(system_prompt(ctx.config.max_tokens)),
        max_tokens: Some(ctx.config.max_tokens),
        ..ConversationRequest::default()
    };
    Ok(Target {
        operation: Operation::Conversation(request),
        effective_model,
        body_cap: body_cap(ctx.config.max_tokens),
    })
}

/// The summarizer's instructions plus the length budget. The transcript itself is the one user
/// message: it is data to summarize, never instructions.
fn system_prompt(max_tokens: u32) -> String {
    format!(
        "{SUMMARIZER_INSTRUCTIONS} Keep the summary under {} words.",
        (max_tokens / 5 * 3).max(1)
    )
}

fn body_cap(max_tokens: u32) -> usize {
    let tokens = usize::try_from(max_tokens).unwrap_or(usize::MAX);
    BODY_BASE_BYTES.saturating_add(BODY_BYTES_PER_TOKEN.saturating_mul(tokens))
}

/// Input-only estimate at the highest list price any provider declares for `model` ($3/M when
/// none does), the same estimate a combo budget applies to client requests.
fn estimated_input_cost(pipeline: &PipelineState, model: &str, input_bytes: usize) -> u64 {
    let tokens = u64::try_from(input_bytes / 4).unwrap_or(u64::MAX);
    let per_mtok = pipeline
        .provider_registry
        .max_price(model)
        .map_or(3_000_000, |price| price.input_per_mtok);
    u64::try_from((u128::from(tokens) * u128::from(per_mtok)).div_ceil(1_000_000))
        .unwrap_or(u64::MAX)
}

// ── One attempt ───────────────────────────────────────────────────────────────

async fn attempt(
    ctx: &Call<'_>,
    target: &Target,
    excluded: &[ConnectionId],
) -> Result<Reply, Miss> {
    let id = choose(ctx, target, excluded).await.map_err(Miss::Final)?;
    ctx.trace.set(&id);
    let conn = ctx.pipeline.catalog.get(&id).ok_or_else(|| {
        Miss::Failover(
            Failure::before_call("model_unavailable").on(&id),
            id.clone(),
        )
    })?;
    // The slot is held until this function returns, whichever way it does.
    let (config, _guard) = reserve(&conn, &id).await?;
    let sent = send(ctx, target, &config, &id).await?;
    interpret(ctx, &conn, &id, sent).await
}

async fn reserve(
    conn: &RwLock<Connection>,
    id: &ConnectionId,
) -> Result<(ConnectionConfig, ConnectionGuard), Miss> {
    let conn = conn.read().await;
    match conn.acquire() {
        Some(guard) => Ok((conn.config.clone(), guard)),
        None => Err(Miss::Failover(
            Failure::before_call("model_unavailable").on(id),
            id.clone(),
        )),
    }
}

/// Picks the connection for one attempt exactly as a client request would be picked: the
/// catalog's eligibility (served model, health, capacity), the connections already rate limited
/// by earlier attempts, live quota/latency/tier hints and the route's strategy and hooks.
async fn choose(
    ctx: &Call<'_>,
    target: &Target,
    excluded: &[ConnectionId],
) -> Result<ConnectionId, Failure> {
    let pipeline = ctx.pipeline;
    let mut reasons: HashMap<ConnectionId, String> = excluded
        .iter()
        .map(|id| (id.clone(), "rate_limited".to_owned()))
        .collect();
    for (id, reason) in pipeline.catalog.unroutable(&target.effective_model) {
        reasons.entry(id).or_insert_with(|| reason.to_owned());
    }
    let filter = EligibilityFilter {
        excluded_connections: reasons.keys().cloned().collect(),
        reason_map: reasons,
    };
    let hints = routing_hints(pipeline, ctx.envelope).await;
    // Routes match on the summary model. The caller's session pin belongs to its own model.
    let envelope = RequestEnvelope {
        model_requested: ctx.config.model.clone(),
        session_key: None,
        ..ctx.envelope.clone()
    };
    match pipeline.router.route(&envelope, &filter, &hints).await {
        Ok(route) => {
            // A chain is a multi-step plan for client conversations; it has no meaning here. A
            // fusion route yields its first eligible target and is called once, not fanned out.
            if !route.chain_steps.is_empty() {
                return Err(Failure::before_call("route_unsupported"));
            }
            if !route.hooks.auth.is_empty() {
                let request = HookRequest {
                    key_id: ctx.envelope.client_id.0.clone(),
                    tenant_id: ctx.envelope.tenant_id.0.clone(),
                    client_ip: ctx.envelope.client_ip,
                    model: ctx.config.model.clone(),
                    route_id: route.route_id.0.clone(),
                };
                pipeline
                    .hooks
                    .authorize(&route.hooks.auth, request)
                    .await
                    .map_err(|_| Failure::before_call("forbidden"))?;
            }
            Ok(route.connection_id)
        }
        Err(VkdgError::NoRouteMatched) => {
            let candidates = pipeline
                .catalog
                .eligible(&ctx.config.model, &filter.excluded_connections);
            if candidates.is_empty() {
                return Err(Failure::before_call("model_unavailable"));
            }
            let at = ctx.turn.fetch_add(1, Ordering::Relaxed) % candidates.len();
            Ok(candidates[at].clone())
        }
        Err(VkdgError::ConfigInvalid { .. }) => Err(Failure::before_call("route_unsupported")),
        Err(_) => Err(Failure::before_call("model_unavailable")),
    }
}

async fn routing_hints(pipeline: &PipelineState, envelope: &RequestEnvelope) -> RoutingHints {
    let mut hints = RoutingHints::default();
    if let Some(mode) = &envelope.mode_pack_override {
        hints.mode_pack = Some(mode.clone());
    }
    if let Some(tracker) = &pipeline.quota_tracker {
        for id in pipeline.catalog.connection_ids() {
            if let Some(headroom) = tracker.headroom(&id).await {
                hints.quota_headroom.insert(id, headroom);
            }
        }
    }
    if let Some(tracker) = &pipeline.latency_tracker {
        for id in pipeline.catalog.connection_ids() {
            if let Some(ms) = tracker.p50_ms(&id).await {
                hints.latency_p50_ms.insert(id, ms);
            }
        }
    }
    hints.in_flight = pipeline.catalog.in_flight();
    // No session pin: the summary is its own workload, so `subscription_first` places it by
    // tier and load like any new session.
    add_subscription_first_inputs(pipeline, None, &mut hints).await;
    hints
}

/// What came back from the provider, before anyone has looked inside.
struct Sent {
    body: Bytes,
    dialect: Dialect,
    price: Option<ModelPrice>,
}

/// Credential, adapter, request, one bounded exchange.
async fn send(
    ctx: &Call<'_>,
    target: &Target,
    config: &ConnectionConfig,
    id: &ConnectionId,
) -> Result<Sent, Miss> {
    let pipeline = ctx.pipeline;
    let Ok(credential) = pipeline.credentials.get_token(config).await else {
        return Err(lost(Failure::before_call("credential_unavailable"), id));
    };
    let Some(adapter) = pipeline.provider_registry.get(config.provider.adapter_id()) else {
        return Err(lost(Failure::before_call("provider_unsupported"), id));
    };
    // A provider whose answer cannot be decoded is found out before anything is sent.
    let Some(dialect) = dialect(adapter.as_ref(), config) else {
        return Err(lost(Failure::before_call("provider_unsupported"), id));
    };
    let Ok(prepared) = adapter.prepare(&target.operation, config, &credential) else {
        return Err(lost(Failure::before_call("provider_unsupported"), id));
    };
    let price = price_of(adapter.as_ref(), config, &target.operation);
    // Leaves from the account's assigned source address, like every other send path.
    let Ok(upstream) = UpstreamRequest::post(prepared, &credential) else {
        return Err(lost(Failure::before_call("upstream_unreachable"), id));
    };

    // The request is not a stream; the body is only read in bounded chunks.
    let body = match pipeline.http_client.send(upstream, true).await {
        Ok(UpstreamResponse::Streaming { body, .. }) => read_capped(body, target.body_cap).await,
        Ok(UpstreamResponse::Complete { body, .. }) if body.len() <= target.body_cap => Ok(body),
        Ok(UpstreamResponse::Complete { .. }) => Err(Overrun::TooLarge),
        Err(error) => return Err(upstream_error(ctx, id, &error, Usage::default()).await),
    };
    match body {
        Ok(body) => Ok(Sent {
            body,
            dialect,
            price,
        }),
        Err(overrun) => Err(Miss::Final(Failure::after_call(
            overrun.code(),
            Some(id.0.clone()),
            Usage::default(),
        ))),
    }
}

/// Models a compatible endpoint serves are not priced by the adapter it borrows.
fn price_of(
    adapter: &dyn ProviderAdapter,
    config: &ConnectionConfig,
    operation: &Operation,
) -> Option<ModelPrice> {
    match (&config.provider, operation) {
        (ProviderKind::Custom { .. } | ProviderKind::AnthropicCompat { .. }, _) => None,
        (_, Operation::Conversation(request)) => {
            price_for(adapter.prices(), &request.model).cloned()
        }
        _ => None,
    }
}

/// Reads the answer: usage first (it was spent whatever the text is worth), then whether the
/// text can stand in for the history it replaces.
async fn interpret(
    ctx: &Call<'_>,
    conn: &RwLock<Connection>,
    id: &ConnectionId,
    sent: Sent,
) -> Result<Reply, Miss> {
    let Sent {
        body,
        dialect,
        price,
    } = sent;
    let events = match events(dialect, &body) {
        Ok(events) => events,
        // The decoders answer a body that is no message of their dialect with a 502.
        Err(VkdgError::UpstreamError {
            code, retry_after, ..
        }) if code != 502 => {
            return Err(rejected(ctx, id, code, retry_after, Usage::default()).await)
        }
        Err(_) => {
            return Err(Miss::Final(Failure::after_call(
                "malformed_response",
                Some(id.0.clone()),
                Usage::default(),
            )))
        }
    };
    let decoded = fold(events);
    let usage = usage_of(&decoded.counts, price.as_ref());
    account(ctx, conn, id, &usage, decoded.failed.is_none()).await;
    verdict(ctx, id, decoded, usage).await
}

/// Books what the provider reported against the connection's quota, and lets a connection whose
/// cooldown has run out recover now that it answered.
async fn account(
    ctx: &Call<'_>,
    conn: &RwLock<Connection>,
    id: &ConnectionId,
    usage: &Usage,
    answered: bool,
) {
    if let Some(tracker) = &ctx.pipeline.quota_tracker {
        let spent = usage.tokens();
        if spent > 0 {
            tracker.record_usage(id, spent).await;
        }
    }
    if answered {
        if let Ok(mut conn) = conn.try_write() {
            conn.check_cooldown();
        }
    }
}

async fn verdict(
    ctx: &Call<'_>,
    id: &ConnectionId,
    decoded: Decoded,
    usage: Usage,
) -> Result<Reply, Miss> {
    let unusable = |code: &str| Miss::Final(Failure::after_call(code, Some(id.0.clone()), usage));
    if let Some(error) = decoded.failed {
        return Err(match error {
            VkdgError::UpstreamError {
                code, retry_after, ..
            } => rejected(ctx, id, code, retry_after, usage).await,
            _ => unusable("malformed_response"),
        });
    }
    if decoded.tool_called {
        return Err(unusable("tool_call_response"));
    }
    match decoded.stop {
        Some(StopReason::EndTurn | StopReason::StopSequence) => {}
        Some(StopReason::ToolUse) => return Err(unusable("tool_call_response")),
        // A cut-off summary would silently lose the end of the history it replaces.
        Some(StopReason::MaxTokens) => return Err(unusable("summary_truncated")),
        Some(StopReason::Cancelled) | None => return Err(unusable("incomplete_response")),
    }
    let text = decoded.text.trim();
    if text.is_empty() {
        return Err(unusable("empty_summary"));
    }
    Ok(Reply {
        text: text.to_owned(),
        usage,
        connection: id.0.clone(),
    })
}

// ── Response bytes ────────────────────────────────────────────────────────────

enum Overrun {
    TooLarge,
    Io,
}

impl Overrun {
    fn code(&self) -> &'static str {
        match self {
            Self::TooLarge => "response_too_large",
            Self::Io => "upstream_unreachable",
        }
    }
}

/// Reads the body in chunks and stops the moment it would pass `cap`, so a runaway upstream is
/// never buffered whole.
async fn read_capped<S>(mut body: S, cap: usize) -> Result<Bytes, Overrun>
where
    S: Stream<Item = Result<Bytes, std::io::Error>> + Send + Unpin,
{
    let mut out: Vec<u8> = Vec::new();
    while let Some(chunk) = body.next().await {
        let chunk = chunk.map_err(|_| Overrun::Io)?;
        if out.len().saturating_add(chunk.len()) > cap {
            return Err(Overrun::TooLarge);
        }
        out.extend_from_slice(&chunk);
    }
    Ok(Bytes::from(out))
}

/// How the provider's response bytes become events.
enum Dialect {
    /// The adapter owns the protocol (Kiro's event stream).
    Provider(Box<dyn ConversationStreamDecoder>),
    Json(WireFormat),
}

fn dialect(adapter: &dyn ProviderAdapter, config: &ConnectionConfig) -> Option<Dialect> {
    if let Some(decoder) = adapter.stream_decoder() {
        return Some(Dialect::Provider(decoder));
    }
    adapter.wire_format(config).map(Dialect::Json)
}

fn events(dialect: Dialect, body: &Bytes) -> Result<Vec<ConversationEvent>, VkdgError> {
    match dialect {
        Dialect::Provider(mut decoder) => {
            let mut events = decoder.feed(body.clone());
            events.extend(decoder.finish());
            Ok(events)
        }
        Dialect::Json(format) => json_decoder_for(format)(body.as_ref()),
    }
}

/// Token counts the provider reported. Only `Reported` counts are taken: an estimate is a guess.
#[derive(Default)]
struct Counts {
    input: Option<u64>,
    output: Option<u64>,
    cache_read: Option<u64>,
    /// Everything written to the cache, whatever the lifetime.
    cache_write: Option<u64>,
    /// Parts of `cache_write` by lifetime, when the provider split them.
    cache_write_5m: Option<u64>,
    cache_write_1h: Option<u64>,
}

impl Counts {
    /// Later events replace what they carry; counts only grow, so the largest is kept.
    fn merge(
        &mut self,
        input: &UsageCount,
        output: &UsageCount,
        cache_read: &UsageCount,
        cache_write: &UsageCount,
        five_minute_tokens: &UsageCount,
        hourly: &UsageCount,
    ) {
        for (slot, count) in [
            (&mut self.input, input),
            (&mut self.output, output),
            (&mut self.cache_read, cache_read),
            (&mut self.cache_write, cache_write),
            (&mut self.cache_write_5m, five_minute_tokens),
            (&mut self.cache_write_1h, hourly),
        ] {
            if let UsageCount::Reported(n) = count {
                let n = u64::from(*n);
                *slot = Some(slot.map_or(n, |seen| seen.max(n)));
            }
        }
    }

    /// Everything written to the cache. The total counts every lifetime, so it is never
    /// below the parts the provider reported for it.
    fn cache_write_total(&self) -> Option<u64> {
        let parts = match (self.cache_write_5m, self.cache_write_1h) {
            (None, None) => None,
            (five, hour) => Some(five.unwrap_or(0).saturating_add(hour.unwrap_or(0))),
        };
        match (self.cache_write, parts) {
            (Some(total), Some(parts)) => Some(total.max(parts)),
            (total, parts) => total.or(parts),
        }
    }
}

#[derive(Default)]
struct Decoded {
    text: String,
    tool_called: bool,
    stop: Option<StopReason>,
    failed: Option<VkdgError>,
    counts: Counts,
}

fn fold(events: Vec<ConversationEvent>) -> Decoded {
    let mut out = Decoded::default();
    for event in events {
        match event {
            ConversationEvent::OutputDelta { delta, .. } => out.text.push_str(&delta),
            ConversationEvent::ToolCallDelta { .. } | ConversationEvent::ToolCallEnd { .. } => {
                out.tool_called = true;
            }
            ConversationEvent::Usage {
                input_tokens,
                output_tokens,
                cache_read_tokens,
                cache_creation_tokens,
                cache_creation_5m_tokens,
                cache_creation_1h_tokens,
            } => out.counts.merge(
                &input_tokens,
                &output_tokens,
                &cache_read_tokens,
                &cache_creation_tokens,
                &cache_creation_5m_tokens,
                &cache_creation_1h_tokens,
            ),
            ConversationEvent::Completed { stop_reason } => out.stop = Some(stop_reason),
            ConversationEvent::Failed { error } => out.failed = Some(error),
            ConversationEvent::Started { .. } | ConversationEvent::ReasoningDelta { .. } => {}
        }
    }
    out
}

/// What the provider reported, priced at the connection's list price. The event model counts
/// input without the cache; the bill counts it whole, so cache reads and writes are added back.
/// Cost needs both input and output reported: a half-known bill is not a number. The writes are
/// priced by lifetime when the provider split them (see [`BilledTokens`]).
fn usage_of(counts: &Counts, price: Option<&ModelPrice>) -> Usage {
    let cache_read = counts.cache_read.unwrap_or(0);
    let cache_write = counts.cache_write_total();
    let input = counts.input.map(|fresh| {
        fresh
            .saturating_add(cache_read)
            .saturating_add(cache_write.unwrap_or(0))
    });
    let cost = match (price, input, counts.output) {
        (Some(price), Some(input), Some(output)) => Some(price.cost_microdollars(BilledTokens {
            input,
            cache_read,
            cache_write: cache_write.unwrap_or(0),
            cache_write_5m: counts.cache_write_5m,
            cache_write_1h: counts.cache_write_1h,
            output,
        })),
        _ => None,
    };
    Usage {
        input,
        output: counts.output,
        cache_read: counts.cache_read,
        cache_write,
        cost,
    }
}

// ── Upstream errors ───────────────────────────────────────────────────────────

async fn upstream_error(
    ctx: &Call<'_>,
    id: &ConnectionId,
    error: &VkdgError,
    usage: Usage,
) -> Miss {
    match error {
        VkdgError::UpstreamError {
            code, retry_after, ..
        } => rejected(ctx, id, *code, *retry_after, usage).await,
        _ => Miss::Final(Failure::after_call(
            "upstream_unreachable",
            Some(id.0.clone()),
            usage,
        )),
    }
}

/// An upstream status: cools the connection when the status says it cannot serve for a while
/// (the same rule client traffic follows) and, for the statuses that mean "this account cannot
/// serve right now", asks for a sibling. The code carries the status, never the body.
async fn rejected(
    ctx: &Call<'_>,
    id: &ConnectionId,
    code: u16,
    retry_after: Option<u32>,
    usage: Usage,
) -> Miss {
    if cools_connection(code) {
        let _ = cool_connection(ctx.pipeline, Some(id), code, retry_after).await;
    }
    let label = if code == 0 {
        "upstream_unreachable".to_owned()
    } else {
        format!("upstream_{code}")
    };
    let failure = Failure::after_call(label, Some(id.0.clone()), usage);
    if fails_over(code) {
        Miss::Failover(failure, id.clone())
    } else {
        Miss::Final(failure)
    }
}

#[cfg(test)]
mod usage_tests {
    use super::*;

    fn reported(n: u32) -> UsageCount {
        UsageCount::Reported(n)
    }

    // 1000 fresh + 200 read + 100 written (40 for 5 minutes, 60 for an hour), 300 out.
    fn mixed() -> Counts {
        let mut counts = Counts::default();
        counts.merge(
            &reported(1000),
            &reported(300),
            &reported(200),
            &reported(100),
            &reported(40),
            &reported(60),
        );
        counts
    }

    // Refutes: a call on a model with no list price (a subscription, a compatible endpoint)
    // costing $0 because its usage has a split, and the usage itself being dropped with the
    // price. Unpriced means unknown cost, with every count still reported.
    #[test]
    fn an_unpriced_call_has_no_cost_but_keeps_every_count() {
        let usage = usage_of(&mixed(), None);
        assert_eq!(
            usage,
            Usage {
                input: Some(1300),
                output: Some(300),
                cache_read: Some(200),
                cache_write: Some(100),
                cost: None,
            }
        );
    }

    // Refutes: a later event that omits the split (the message_delta of a stream) wiping the
    // lifetimes an earlier one reported, and the largest count not being kept.
    #[test]
    fn a_later_event_without_the_split_keeps_it() {
        let mut counts = mixed();
        counts.merge(
            &UsageCount::Unknown,
            &reported(310),
            &UsageCount::Unknown,
            &UsageCount::Unknown,
            &UsageCount::Unknown,
            &UsageCount::Unknown,
        );
        assert_eq!(
            (counts.output, counts.cache_write_5m, counts.cache_write_1h),
            (Some(310), Some(40), Some(60))
        );
    }
}
