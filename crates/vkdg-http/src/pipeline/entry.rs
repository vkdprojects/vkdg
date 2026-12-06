use std::sync::Arc;

use axum::response::Response;
use vkdg_core::efficiency::{DeliverySource, OptimizationReport};
use vkdg_core::pipeline::PipelineCtx;
use vkdg_core::{AttemptResult, ConnectionId, DecisionRecord, SessionKey, VkdgError};
use vkdg_operations::Operation;

use super::helpers::error_response;
use super::inner::run_pipeline_inner;
use crate::PipelineState;

pub async fn run_conversation_pipeline(
    pipeline: Arc<PipelineState>,
    mut ctx: PipelineCtx,
    operation: Operation,
) -> Response {
    let mut excluded = Vec::<ConnectionId>::new();
    let mut attempt = 1u32;
    let mut outcome = run_pipeline_inner(&pipeline, &mut ctx, operation.clone(), &excluded).await;
    // Try each connection at most once, and never replay committed bytes or
    // an explicitly pinned admin probe. A chain may contain more than two accounts.
    let max_attempts = if matches!(&outcome, Err(VkdgError::UpstreamError { code, .. }) if super::helpers::fails_over(*code))
        && ctx.can_retry()
        && ctx.pinned_connection.is_none()
    {
        pipeline.catalog.connection_ids().len().max(1)
    } else {
        1
    };
    while matches!(&outcome, Err(VkdgError::UpstreamError { code, .. }) if super::helpers::fails_over(*code))
        && ctx.can_retry()
        && ctx.pinned_connection.is_none()
        && (attempt as usize) < max_attempts
    {
        let Some(failed) = ctx.connection_id.clone() else {
            break;
        };
        if excluded.contains(&failed) {
            break;
        }
        excluded.push(failed);
        let mut next = PipelineCtx::new(ctx.envelope.clone());
        // A summary the failed attempt paid for stays spent: carry it into the
        // next attempt, so the final report still shows it and a reused summary
        // there cannot stand in for the paid one.
        next.optimization
            .summary
            .clone_from(&ctx.optimization.summary);
        // How the body arrived is a fact about the request, not about one attempt: the
        // next attempt's report keeps it.
        next.optimization
            .request_encoding
            .clone_from(&ctx.optimization.request_encoding);
        next.optimization.request_wire_bytes = ctx.optimization.request_wire_bytes;
        next.optimization.request_decoded_bytes = ctx.optimization.request_decoded_bytes;
        let next_outcome =
            run_pipeline_inner(&pipeline, &mut next, operation.clone(), &excluded).await;
        if matches!(
            next_outcome,
            Err(VkdgError::NoEligibleConnection
                | VkdgError::NoRouteMatched
                | VkdgError::ModelNotFound { .. }
                | VkdgError::SpendCapReached { .. })
        ) {
            // That attempt never started upstream, but whatever summary spend
            // it added to the carried one was spent all the same.
            ctx.optimization.summary = next.optimization.summary;
            break;
        }
        emit_decision_record(&pipeline, &ctx, &outcome, attempt);
        ctx = next;
        outcome = next_outcome;
        attempt += 1;
    }
    let final_attempt = attempt;

    // Every candidate is cooling down after upstream rate limits: that is a rate
    // limit for the client, with a time to wait, not a gateway outage.
    let outcome = match outcome {
        Err(VkdgError::NoEligibleConnection) => match pipeline
            .catalog
            .secs_until_cooldown_ends(&ctx.envelope.model_requested)
        {
            Some(secs) => Err(VkdgError::UpstreamError {
                code: 429,
                message:
                    "every connection for this model is cooling down after an upstream rate limit"
                        .into(),
                retry_after: Some(secs),
            }),
            None => Err(VkdgError::NoEligibleConnection),
        },
        other => other,
    };

    // Emit the final attempt, after any transparent failovers.
    emit_decision_record(&pipeline, &ctx, &outcome, final_attempt);

    let pending = pending_log(&pipeline, &ctx, &outcome, final_attempt, &operation);
    // What the body will cost is known only when it ends: the metering layer
    // settles this charge then. A replay or a model with no price has none.
    let charge = outcome
        .is_ok()
        .then(|| crate::spend::SpendCharge::of(&pipeline.catalog, &ctx))
        .flatten();
    // A summary the gateway made for this request was spent on the connection it
    // ran on, whatever became of the request itself.
    if let Some(summary) = &ctx.optimization.summary {
        crate::spend::record_summary(
            pipeline.catalog.spend(),
            summary,
            vkdg_connections::spend::now_ms(),
        );
    }
    let mut response = match outcome {
        Ok(resp) => resp,
        Err(e) => error_response(&ctx.envelope.api_type, &e),
    };
    // A replayed body is not this request's upstream usage. The metering layer
    // reads the marker, whether or not a history row exists.
    if ctx.optimization.delivery != DeliverySource::Upstream {
        response.extensions_mut().insert(Replayed);
    }
    if let Some(pending) = pending {
        response.extensions_mut().insert(pending);
    }
    if let Some(charge) = charge {
        response.extensions_mut().insert(charge);
    }
    response
}

/// Emit a `DecisionRecord` to the pipeline exporter.
pub(super) fn emit_decision_record(
    pipeline: &PipelineState,
    ctx: &PipelineCtx,
    outcome: &Result<Response, VkdgError>,
    attempt: u32,
) {
    let result = attempt_result(ctx, outcome);
    let record = DecisionRecord {
        request_id: ctx.envelope.request_id.clone(),
        config_version: 0,
        client_id: ctx.envelope.client_id.clone(),
        route_id: ctx.route_id.clone().unwrap_or_else(|| "none".into()),
        connection_chosen: ctx.connection_id.clone(),
        candidates_excluded: ctx.excluded.clone(),
        attempt_count: attempt,
        state_transitions: ctx.transitions.clone(),
        result,
    };
    pipeline.exporter.export(&record);
}

/// How an attempt ended, as the decision record states it. `retryable` says whether sending
/// the same request again can still change the outcome: not once bytes were committed, not
/// for a credential the upstream refused, and not for a model that no connection serves.
fn attempt_result(ctx: &PipelineCtx, outcome: &Result<Response, VkdgError>) -> AttemptResult {
    match outcome {
        Ok(_) => AttemptResult::Completed,
        Err(e) => AttemptResult::Failed {
            code: format!("{e}"),
            phase: format!("{:?}", ctx.state),
            retryable: !ctx.committed
                && !matches!(
                    e,
                    VkdgError::UpstreamError {
                        code: 401 | 403,
                        ..
                    } | VkdgError::ModelNotFound { .. }
                ),
            committed: ctx.committed,
        },
    }
}

/// The request-history row for a pipeline response, handed to
/// [`crate::require_api_key`] in the response extensions. The middleware owns
/// the write: it knows the key's `no_log` and sees the body finish, so a row is
/// never written for a no-log key and a streamed row gets its tokens and final
/// status when the stream ends.
#[derive(Clone)]
pub struct PendingLog {
    pub log: Arc<vkdg_admin::handlers::requests::RequestLog>,
    pub record: vkdg_admin::handlers::requests::RequestRecord,
    /// List price of the model on the connection that served it, from its
    /// provider plugin. `None` = the provider declares no per-token price.
    pub price: Option<vkdg_core::pricing::ModelPrice>,
}

/// Response extension marking a body that replays bytes an earlier upstream call
/// produced (the response cache, or another request's shared result). Its usage
/// frames are that call's, never new usage of this request's key or of any
/// account; the metering layer in [`crate::require_api_key`] reads this.
#[derive(Debug, Clone, Copy)]
pub struct Replayed;

fn pending_log(
    pipeline: &PipelineState,
    ctx: &PipelineCtx,
    outcome: &Result<Response, VkdgError>,
    attempt: u32,
    operation: &Operation,
) -> Option<PendingLog> {
    use vkdg_admin::handlers::requests::{
        DecisionInfo, ExcludedInfo, RequestRecord, STATUS_PENDING,
    };
    use vkdg_core::ApiType;

    let log = pipeline.request_log.as_ref()?;
    let ok = outcome.is_ok();
    // A successful response is only headers so far; the body decides the rest.
    let status = if ok { STATUS_PENDING } else { "failed" }.to_string();
    // Derive started_at_ms from the first state transition (Received timestamp).
    let started_at_ms = ctx.transitions.first().map_or_else(
        || chrono::Utc::now().timestamp_millis(),
        |(_, t)| t.timestamp_millis(),
    );
    let duration_ms = chrono::Utc::now().timestamp_millis() - started_at_ms;
    let api_type = match &ctx.envelope.api_type {
        ApiType::AnthropicMessages => "anthropic",
        ApiType::OpenAiChatCompletions => "openai",
        ApiType::OpenAiResponses => "openai-responses",
        ApiType::OpenAiImages => "openai-images",
        ApiType::VkdgNative => "vkdg",
    }
    .to_string();

    let (thinking_requested, message_count) = match operation {
        Operation::Conversation(req) => (
            Some(req.thinking.is_some()),
            Some(u32::try_from(req.messages.len()).unwrap_or(u32::MAX)),
        ),
        _ => (None, None),
    };
    let error_message = if ok {
        None
    } else {
        outcome.as_ref().err().map(|e| e.to_string())
    };

    Some(PendingLog {
        price: if ok { ctx.price.clone() } else { None },
        log: Arc::clone(log),
        record: RequestRecord {
            request_id: ctx.envelope.request_id.0.to_string(),
            model: ctx.envelope.model_requested.clone(),
            api_type,
            status,
            connection_id: ctx.connection_id.as_ref().map(|c| c.0.clone()),
            key_id: Some(ctx.envelope.client_id.0.clone()),
            started_at_ms,
            duration_ms: Some(duration_ms),
            decision: ctx.route_id.as_ref().map(|route| DecisionInfo {
                route_id: Some(route.clone()),
                attempt_count: attempt,
                candidates_excluded: ctx
                    .excluded
                    .iter()
                    .map(|c| ExcludedInfo {
                        id: c.connection_id.0.clone(),
                        reason: c.reason.clone(),
                    })
                    .collect(),
            }),
            input_tokens: None,
            output_tokens: None,
            cost_microdollars: None,
            stop_reason: None,
            error_message,
            thinking_requested,
            message_count,
            cache_read_tokens: None,
            cache_write_tokens: None,
            context_usage_pct: None,
            optimization: kept_report(&ctx.optimization),
            session_ref: ctx.envelope.session_key.as_ref().and_then(session_ref),
            model_requested: Some(ctx.envelope.model_requested.clone()),
            ttfb_ms: None,
            ttft_ms: None,
            state_transitions: Some(
                ctx.transitions
                    .iter()
                    .map(|(s, t)| (format!("{s:?}"), t.timestamp_millis()))
                    .collect(),
            ),
        },
    })
}

/// Hex digits of the session key kept as the history's reference to a conversation.
const SESSION_REF_CHARS: usize = 16;

/// A short, non-reversible reference to a conversation for the request history:
/// the first 16 hex digits of the gateway's SHA-256 session key. Anything that
/// is not such a digest (a raw client header, a test key) yields `None`, so no
/// client-chosen text reaches the history through this field.
fn session_ref(key: &SessionKey) -> Option<String> {
    let digest = key.0.as_str();
    (digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| digest[..SESSION_REF_CHARS].to_ascii_lowercase())
}

/// The report to keep on the history row, or `None` when no optimization
/// touched the request, so plain rows stay as small as they were.
fn kept_report(report: &OptimizationReport) -> Option<OptimizationReport> {
    let touched = report.delivery != DeliverySource::Upstream
        || report.cache.is_some()
        || report.cache_bypass_reason.is_some()
        || report.dedup.is_some()
        || report.dedup_wait_ms.is_some()
        || report.compression.is_some()
        || report.summary.is_some()
        || report.warmup.is_some()
        || report.warmup_wait_ms.is_some()
        || report.request_encoding.is_some()
        || report.input_estimate.is_some()
        || report.provider_cache.is_some()
        || report.price.is_some()
        || report.upstream_model.is_some();
    touched.then(|| report.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use vkdg_core::efficiency::{CacheOutcome, DedupOutcome, WarmupOutcome};

    // Refutes: a raw client session id, or a short or non-hex key, reaching
    // the history through the reference; and a reference that depends on case.
    #[test]
    fn session_ref_is_a_digest_prefix_or_nothing() {
        let digest = "0123456789ABCDEF".repeat(4);
        assert_eq!(
            session_ref(&SessionKey(digest.clone())).as_deref(),
            Some("0123456789abcdef")
        );
        let too_long = format!("{digest}0");
        let not_hex = format!("{}g", &digest[..63]);
        for raw in [
            "",
            "claude-code-session-1",
            "fallback-session",
            &digest[..63],
            too_long.as_str(),
            not_hex.as_str(),
        ] {
            assert_eq!(session_ref(&SessionKey(raw.to_owned())), None, "{raw}");
        }
    }

    // Refutes: an empty report bloating every plain history row, and a touched
    // request losing any single kind of evidence.
    #[test]
    fn a_report_is_kept_only_when_an_optimization_touched_the_request() {
        assert!(kept_report(&OptimizationReport::default()).is_none());
        let compression = serde_json::from_value(json!({
            "strategy": "tool_result", "input_bytes_before": 2, "input_bytes_after": 1,
            "estimated_tokens_before": 2, "estimated_tokens_after": 1,
            "messages_before": 1, "messages_after": 1, "lossless": true, "elapsed_us": 1
        }))
        .unwrap();
        let summary = serde_json::from_value(json!({
            "model": "m", "status": "completed", "latency_ms": 1
        }))
        .unwrap();
        let touched = [
            OptimizationReport {
                delivery: DeliverySource::ResponseCache,
                ..Default::default()
            },
            OptimizationReport {
                delivery: DeliverySource::Deduplicated,
                ..Default::default()
            },
            OptimizationReport {
                cache: Some(CacheOutcome::Miss),
                ..Default::default()
            },
            OptimizationReport {
                cache_bypass_reason: Some("tools".into()),
                ..Default::default()
            },
            OptimizationReport {
                dedup: Some(DedupOutcome::Leader),
                ..Default::default()
            },
            OptimizationReport {
                dedup_wait_ms: Some(3),
                ..Default::default()
            },
            OptimizationReport {
                compression: Some(compression),
                ..Default::default()
            },
            OptimizationReport {
                summary: Some(summary),
                ..Default::default()
            },
            OptimizationReport {
                warmup: Some(WarmupOutcome::Leader),
                ..Default::default()
            },
            OptimizationReport {
                warmup_wait_ms: Some(3),
                ..Default::default()
            },
            OptimizationReport {
                request_encoding: Some("gzip".into()),
                request_wire_bytes: Some(10),
                request_decoded_bytes: Some(40),
                ..Default::default()
            },
            OptimizationReport {
                input_estimate: Some(vkdg_core::efficiency::InputEstimate {
                    raw_tokens: 1,
                    tokens: 1,
                    method: vkdg_core::efficiency::ESTIMATE_BYTES_PER_4.into(),
                    calibration_samples: 0,
                    reported_tokens: None,
                    ratio: None,
                }),
                ..Default::default()
            },
            OptimizationReport {
                provider_cache: Some(vkdg_core::efficiency::CacheDiagnostic {
                    previous_gap_ms: None,
                    connection_changed: None,
                    message_count_delta: None,
                    input_tokens_delta: None,
                    reason: vkdg_core::efficiency::cache_reason::FIRST_OBSERVATION.into(),
                    large_write: false,
                    cache_write_5m_tokens: None,
                    cache_write_1h_tokens: None,
                    cache_write_unspecified_tokens: Some(1),
                }),
                ..Default::default()
            },
            OptimizationReport {
                price: Some(vkdg_core::pricing::ModelPrice::new("m", 1, 1).snapshot()),
                ..Default::default()
            },
            OptimizationReport {
                upstream_model: Some("m".into()),
                ..Default::default()
            },
        ];
        for report in &touched {
            assert!(kept_report(report).is_some(), "{report:?}");
        }
    }

    fn ctx_for_record() -> PipelineCtx {
        PipelineCtx::new(vkdg_core::RequestEnvelope {
            request_id: vkdg_core::RequestId::new(),
            client_id: vkdg_core::ClientId("test".into()),
            tenant_id: vkdg_core::TenantId("default".into()),
            session_key: None,
            api_type: vkdg_core::ApiType::AnthropicMessages,
            model_requested: "claude-sonnet-5".into(),
            deadline: None,
            mode_pack_override: None,
            compression_override: None,
            cache_bypass: false,
            content_storage_bypass: false,
            include_think_tags: false,
            client_ip: None,
        })
    }

    // Plausible wrong impl: a model no connection serves is recorded as retryable, so the
    // decision record (what `request explain` reads) says to send the same request again; or
    // the fix makes every failure final.
    #[test]
    fn a_missing_model_is_recorded_as_not_retryable_and_other_failures_keep_their_flag() {
        let is_retryable =
            |ctx: &PipelineCtx, error: VkdgError| match attempt_result(ctx, &Err(error)) {
                AttemptResult::Failed { retryable, .. } => retryable,
                other => panic!("not a failure: {other:?}"),
            };
        let upstream = |code| VkdgError::UpstreamError {
            code,
            message: "m".into(),
            retry_after: None,
        };
        let fresh = ctx_for_record();
        assert!(!is_retryable(
            &fresh,
            VkdgError::model_not_found("qwen3-coder", None)
        ));
        assert!(!is_retryable(&fresh, upstream(401)) && !is_retryable(&fresh, upstream(403)));
        assert!(is_retryable(&fresh, VkdgError::NoEligibleConnection));
        assert!(is_retryable(&fresh, upstream(429)));
        let mut committed = ctx_for_record();
        committed.mark_committed();
        assert!(
            !is_retryable(&committed, VkdgError::NoEligibleConnection),
            "nothing is retried after commit"
        );
    }
}
