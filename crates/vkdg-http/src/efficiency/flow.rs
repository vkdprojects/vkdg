//! The cache and dedup gate of one pipeline attempt.
//!
//! The gate sits after the request is fully prepared (so the key covers exactly
//! what would go upstream) and before any upstream resource is taken (so a replay
//! never holds a connection slot or fetches a credential). [`Flow::enter`] answers
//! a request from the response cache or from a concurrent identical request, or
//! lets it through, as a dedup leader when others may wait on it.
//! [`Flow::complete`] shares the upstream response with those followers and keeps
//! it in the cache; [`Flow::settle`] closes the attempt and, when the attempt
//! failed, tells followers whether the failure is theirs too.
//!
//! A replayed response never carries upstream provenance: the gate records
//! `delivery` on the request's optimization report and the response carries no
//! usage the gateway paid for.

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::response::Response;
use bytes::Bytes;
use http::{header, HeaderValue};
use tokio::time::{timeout, Instant};
use vkdg_cache::{cache_key, CacheBackend, CacheEntry, CacheResult, KeyScope};
use vkdg_core::efficiency::{
    CacheOutcome, DedupConfig, DedupOutcome, DeliverySource, OptimizationReport,
};
use vkdg_core::pipeline::PipelineCtx;
use vkdg_core::{ApiType, AttemptState, RequestEnvelope, VkdgError};
use vkdg_operations::{ConversationRequest, Operation};

use super::eligibility::{is_plain_reply, skip_reason};
use super::{EfficiencySnapshot, CACHE_HEADER, DEDUP_HEADER};
use crate::dedup::{DedupTable, Join, Leader, Outcome, SharedResponse, Waited};

/// A cache backend that has not answered in this long is treated as unavailable for
/// the request: a hung backend must cost a request half a second, not its life.
const CACHE_IO_TIMEOUT: Duration = Duration::from_millis(500);

/// Leaders a follower will outlive (each one cancelled or failed before answering)
/// before it stops waiting and runs on its own.
const MAX_JOIN_ATTEMPTS: u32 = 3;

/// What the pipeline does next with a request that reached the gate.
pub enum Gate {
    /// Run the request upstream.
    Proceed,
    /// Answer with this response, already built: it is a replay.
    Respond(Response),
    /// Fail with this error: an identical concurrent request failed in a way a
    /// repeat cannot change.
    Fail(VkdgError),
}

/// Where a finished upstream response is kept for replay.
struct StorePlan {
    backend: Arc<dyn CacheBackend>,
    key: String,
    tenant: String,
    model: String,
    api_type: ApiType,
}

/// One attempt's claim on the gate. Dropping it, however the attempt ends,
/// releases the dedup flight it leads.
#[derive(Default)]
pub struct Flow {
    /// The snapshot the request runs under, held from `enter` to `complete`.
    efficiency: Option<Arc<EfficiencySnapshot>>,
    /// Set once the cache was consulted and missed: the reply may be stored.
    store: Option<StorePlan>,
    /// The flight this attempt leads, until its outcome is out.
    leader: Option<Leader>,
    /// This attempt ran (or runs) upstream as the leader of a flight.
    led: bool,
}

impl Flow {
    /// Decide what happens to `operation`.
    pub(crate) async fn enter(
        &mut self,
        ctx: &mut PipelineCtx,
        efficiency: &Arc<EfficiencySnapshot>,
        operation: &Operation,
    ) -> Gate {
        let cache_on = efficiency.cache.is_some();
        let dedup_on = efficiency.dedup.is_some();
        if !cache_on && !dedup_on {
            return Gate::Proceed;
        }
        self.efficiency = Some(Arc::clone(efficiency));

        let Operation::Conversation(request) = operation else {
            return bypass(ctx, cache_on, dedup_on, "not_a_conversation");
        };
        let unset_temperature_models = &efficiency.config.response_cache.unset_temperature_models;
        if let Some(reason) = skip_reason(&ctx.envelope, request, unset_temperature_models) {
            return bypass(ctx, cache_on, dedup_on, reason);
        }
        let key = match request_key(&ctx.envelope, request) {
            Ok(key) => key,
            Err(error) => {
                // Never fall back to a coarser key: unlike requests would share it.
                tracing::warn!(%error, "no response cache key; the request skips cache and dedup");
                return bypass(ctx, cache_on, dedup_on, "key_unavailable");
            }
        };

        if let Some(table) = &efficiency.dedup {
            if let Some(gate) = self
                .join_flight(ctx, table, &efficiency.config.dedup, &key)
                .await
            {
                return gate;
            }
        }
        if let Some(backend) = &efficiency.cache {
            return self.consult_cache(ctx, backend, &key, request).await;
        }
        Gate::Proceed
    }

    /// Lead the flight for `key`, or follow the one already running.
    ///
    /// `Some` is a final answer for the request; `None` means it runs upstream
    /// itself (as leader, or alone after a timeout or a full table).
    async fn join_flight(
        &mut self,
        ctx: &mut PipelineCtx,
        table: &Arc<DedupTable>,
        config: &DedupConfig,
        key: &str,
    ) -> Option<Gate> {
        let started = Instant::now();
        let deadline = wait_deadline(ctx, config, started);
        let mut waited = false;
        let mut leader_lost = false;
        let mut answer = None;
        for attempt in 1..=MAX_JOIN_ATTEMPTS {
            match DedupTable::join(table, key, config.max_in_flight) {
                Join::Full => {
                    ctx.optimization.dedup = Some(DedupOutcome::Bypass);
                    break;
                }
                Join::Leader(leader) => {
                    self.leader = Some(leader);
                    self.led = true;
                    ctx.optimization.dedup = Some(if leader_lost {
                        DedupOutcome::LeaderCancelled
                    } else {
                        DedupOutcome::Leader
                    });
                    break;
                }
                Join::Follower(follower) => {
                    waited = true;
                    match follower.wait(deadline).await {
                        Waited::Done(Outcome::Response(shared)) => {
                            ctx.optimization.dedup = Some(DedupOutcome::Follower);
                            answer = Some(replay(
                                ctx,
                                DeliverySource::Deduplicated,
                                shared.status,
                                shared.body,
                            ));
                            break;
                        }
                        Waited::Done(Outcome::Failed(error)) => {
                            ctx.optimization.dedup = Some(DedupOutcome::Follower);
                            answer = Some(Gate::Fail(error));
                            break;
                        }
                        Waited::Abandoned => {
                            leader_lost = true;
                            // Out of attempts: run alone rather than wait on a
                            // fourth leader.
                            if attempt == MAX_JOIN_ATTEMPTS {
                                ctx.optimization.dedup = Some(DedupOutcome::LeaderCancelled);
                            }
                        }
                        Waited::TimedOut => {
                            ctx.optimization.dedup = Some(DedupOutcome::TimedOut);
                            break;
                        }
                    }
                }
            }
        }
        if waited {
            ctx.optimization.dedup_wait_ms =
                Some(u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX));
        }
        answer
    }

    /// Look `key` up. A hit answers the request (and any followers); a miss lets
    /// it through with its reply marked for storing.
    async fn consult_cache(
        &mut self,
        ctx: &mut PipelineCtx,
        backend: &Arc<dyn CacheBackend>,
        key: &str,
        request: &ConversationRequest,
    ) -> Gate {
        match timeout(CACHE_IO_TIMEOUT, backend.lookup(key)).await {
            Ok(Ok(CacheResult::Hit(entry))) => {
                ctx.optimization.cache = Some(CacheOutcome::Hit);
                let body = Bytes::from(entry.response_json);
                if let Some(leader) = self.leader.take() {
                    leader.publish(Outcome::Response(SharedResponse {
                        status: 200,
                        body: body.clone(),
                    }));
                }
                replay(ctx, DeliverySource::ResponseCache, 200, body)
            }
            Ok(Ok(CacheResult::Miss)) => {
                ctx.optimization.cache = Some(CacheOutcome::Miss);
                self.store = Some(StorePlan {
                    backend: Arc::clone(backend),
                    key: key.to_owned(),
                    tenant: ctx.envelope.tenant_id.0.clone(),
                    model: request.model.clone(),
                    api_type: ctx.envelope.api_type.clone(),
                });
                Gate::Proceed
            }
            Ok(Err(error)) => {
                tracing::warn!(%error, "response cache lookup failed; going upstream");
                unavailable(ctx)
            }
            Err(_) => {
                tracing::warn!("response cache lookup timed out; going upstream");
                unavailable(ctx)
            }
        }
    }

    /// The upstream answered with a complete body: share it with followers and keep
    /// it for replay. Runs before the response is returned, so the entry is
    /// readable before the flight is released and no request can fall into the gap.
    pub(crate) async fn complete(&mut self, ctx: &mut PipelineCtx, status: u16, body: &Bytes) {
        let Some(efficiency) = self.efficiency.clone() else {
            return;
        };
        if let Some(leader) = &self.leader {
            if let Some(outcome) = shared_outcome(&efficiency.config.dedup, status, body) {
                leader.publish(outcome);
            }
        }
        if let Some(plan) = self.store.take() {
            let limits = &efficiency.config.response_cache;
            // Only a successful, complete, plain text reply is kept.
            let keep = (200..300).contains(&status)
                && body.len() <= limits.max_body_bytes
                && is_plain_reply(&plan.api_type, body);
            if let (true, Ok(text)) = (keep, std::str::from_utf8(body)) {
                let entry =
                    CacheEntry::exact(&plan.tenant, &plan.model, text.to_owned(), limits.ttl_secs);
                match timeout(CACHE_IO_TIMEOUT, plan.backend.store(&plan.key, entry)).await {
                    Ok(Ok(())) => ctx.optimization.cache = Some(CacheOutcome::Stored),
                    Ok(Err(error)) => tracing::warn!(%error, "response cache store failed"),
                    Err(_) => tracing::warn!("response cache store timed out"),
                }
            }
        }
        // Only now may the key be led again.
        self.leader = None;
    }

    /// Close the attempt. Followers still waiting learn the failure when it is one
    /// a retry would only repeat, and are released to try again otherwise; a
    /// successful response is stamped with the cache and dedup headers.
    pub(crate) fn settle(&mut self, ctx: &PipelineCtx, result: &mut Result<Response, VkdgError>) {
        if let (Some(leader), Err(error)) = (&self.leader, &*result) {
            // Only a failure from before the upstream committed is the request's own
            // result; anything later is not something a follower may inherit.
            if !ctx.committed && is_final_failure(error) {
                leader.publish(Outcome::Failed(error.clone()));
            }
        }
        // Dropping the leader frees the key; a flight with no outcome is abandoned.
        self.leader = None;
        if let Ok(response) = result {
            stamp(&ctx.optimization, self.led, response);
        }
    }
}

/// The request's key: scope (who, which model and dialect, response shaping)
/// plus every response-affecting field of the request.
fn request_key(
    envelope: &RequestEnvelope,
    request: &ConversationRequest,
) -> Result<String, VkdgError> {
    cache_key(
        &KeyScope {
            tenant_id: &envelope.tenant_id.0,
            client_id: &envelope.client_id.0,
            model: &request.model,
            api_type: &envelope.api_type,
            include_think_tags: envelope.include_think_tags,
            mode_pack: envelope.mode_pack_override.as_deref(),
        },
        request,
    )
}

/// Record why the request skips the features that are on, and let it through.
fn bypass(ctx: &mut PipelineCtx, cache_on: bool, dedup_on: bool, reason: &'static str) -> Gate {
    let report = &mut ctx.optimization;
    if cache_on {
        report.cache = Some(CacheOutcome::Bypass);
    }
    if dedup_on {
        report.dedup = Some(DedupOutcome::Bypass);
    }
    report.cache_bypass_reason = Some(reason.to_owned());
    Gate::Proceed
}

fn unavailable(ctx: &mut PipelineCtx) -> Gate {
    ctx.optimization.cache = Some(CacheOutcome::Bypass);
    ctx.optimization.cache_bypass_reason = Some("cache_unavailable".to_owned());
    Gate::Proceed
}

/// When a follower stops waiting: its dedup budget, or the client's own deadline
/// if that comes first.
fn wait_deadline(ctx: &PipelineCtx, config: &DedupConfig, now: Instant) -> Instant {
    let mut deadline = now + Duration::from_millis(config.wait_timeout_ms);
    if let Some(client) = ctx.envelope.deadline {
        let left = (client - chrono::Utc::now())
            .to_std()
            .unwrap_or(Duration::ZERO);
        deadline = deadline.min(now + left);
    }
    deadline
}

/// A response built from stored or shared bytes. It carries no upstream usage the
/// gateway paid for, so its delivery is recorded as a replay.
fn replay(ctx: &mut PipelineCtx, source: DeliverySource, status: u16, body: Bytes) -> Gate {
    let built = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body));
    match built {
        Ok(response) => {
            ctx.optimization.delivery = source;
            // Nothing was routed: no route, candidate or connection served this request.
            ctx.route_id = None;
            ctx.excluded.clear();
            ctx.transition(AttemptState::Completed);
            Gate::Respond(response)
        }
        Err(_) => Gate::Fail(VkdgError::Internal(
            "replayed response did not build".into(),
        )),
    }
}

/// What followers get from a leader whose upstream answered `status` with `body`:
/// the response itself, or an explicit error when it is too large to share. Never
/// a fresh upstream call: the leader's call is already paid for.
fn shared_outcome(config: &DedupConfig, status: u16, body: &Bytes) -> Option<Outcome> {
    if !(200..300).contains(&status) {
        return None;
    }
    if body.len() > config.max_response_bytes {
        return Some(Outcome::Failed(VkdgError::UpstreamError {
            code: 502,
            message: "the response is larger than dedup.max_response_bytes and cannot be \
                      shared with concurrent identical requests; retry the request"
                .into(),
            retry_after: None,
        }));
    }
    Some(Outcome::Response(SharedResponse {
        status,
        body: body.clone(),
    }))
}

/// True for an error followers should receive as it is: the upstream rejected the
/// request itself, so a repeat would be rejected the same way. Failures that
/// depend on the connection or on timing (rate limits, credentials, 5xx,
/// transport, saturation) are not final: a follower retries, and may be served by
/// another connection.
fn is_final_failure(error: &VkdgError) -> bool {
    match error {
        VkdgError::UpstreamError { code, .. } => {
            (400..500).contains(code) && !matches!(code, 401 | 402 | 403 | 408 | 409 | 425 | 429)
        }
        VkdgError::CapabilityUnsupported { .. }
        | VkdgError::ConfigInvalid { .. }
        | VkdgError::BudgetExceeded { .. } => true,
        _ => false,
    }
}

/// Add the cache and dedup headers the report calls for, unless already present.
fn stamp(report: &OptimizationReport, led: bool, response: &mut Response) {
    let cache = match report.cache {
        Some(CacheOutcome::Hit) => Some("hit"),
        Some(CacheOutcome::Miss | CacheOutcome::Stored) => Some("miss"),
        _ => None,
    };
    let dedup = match report.dedup {
        Some(DedupOutcome::Follower) => Some("follower"),
        Some(DedupOutcome::Leader | DedupOutcome::LeaderCancelled) if led => Some("leader"),
        _ => None,
    };
    let headers = response.headers_mut();
    for (name, value) in [(CACHE_HEADER, cache), (DEDUP_HEADER, dedup)] {
        if let Some(value) = value {
            if !headers.contains_key(name) {
                headers.insert(name, HeaderValue::from_static(value));
            }
        }
    }
}
