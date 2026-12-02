use std::sync::Arc;

use axum::response::Response;
use vkdg_core::pipeline::PipelineCtx;
use vkdg_core::{AttemptResult, ConnectionId, DecisionRecord, VkdgError};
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
        let next_outcome =
            run_pipeline_inner(&pipeline, &mut next, operation.clone(), &excluded).await;
        if matches!(
            next_outcome,
            Err(VkdgError::NoEligibleConnection | VkdgError::NoRouteMatched)
        ) {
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
    let mut response = match outcome {
        Ok(resp) => resp,
        Err(e) => error_response(&ctx.envelope.api_type, &e),
    };
    if let Some(pending) = pending {
        response.extensions_mut().insert(pending);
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
    let result = match outcome {
        Ok(_) => AttemptResult::Completed,
        Err(e) => AttemptResult::Failed {
            code: format!("{e}"),
            phase: format!("{:?}", ctx.state),
            retryable: !ctx.committed
                && !matches!(e, VkdgError::UpstreamError { code, .. } if matches!(code, 401 | 403)),
            committed: ctx.committed,
        },
    };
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
            state_transitions: Some(
                ctx.transitions
                    .iter()
                    .map(|(s, t)| (format!("{s:?}"), t.timestamp_millis()))
                    .collect(),
            ),
        },
    })
}
