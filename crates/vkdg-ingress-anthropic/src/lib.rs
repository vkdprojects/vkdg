mod decode;
mod encode;
mod wire;

#[cfg(test)]
mod decode_request_tests;

pub use decode::decode_request;
pub use encode::{encode_event, events_to_sse_stream, vkdg_error_to_anthropic_response};

use axum::{
    extract::{Request, State},
    response::{IntoResponse, Response},
};
use http::StatusCode;

use vkdg_core::pipeline::PipelineCtx;
use vkdg_core::{ApiType, ClientId, RequestEnvelope, RequestId, TenantId, VkdgError};
use vkdg_http::AppState;
use vkdg_http::{extract_vkdg_overrides, pipeline::run_conversation_pipeline};
use vkdg_operations::Operation;

// ── Handler ───────────────────────────────────────────────────────────────────

/// Axum handler for `POST /v1/messages`.
///
/// Decodes the Anthropic wire request, builds a pipeline context, and
/// dispatches to `run_conversation_pipeline`.  Returns 501 when the pipeline
/// is not configured on `AppState`.
pub async fn handle_messages(State(state): State<AppState>, req: Request) -> Response {
    // Split request into parts so we can read headers before consuming the body.
    let (mut parts, body) = req.into_parts();

    // 1. Read body, capped at `limits.max_body_bytes` on the wire and again once decoded
    // (`Content-Encoding`: gzip, deflate or zstd; see `vkdg_http::read_body`).
    let limit = state.front_door.server_config.max_body_bytes;
    let payload = match vkdg_http::read_body(&mut parts.headers, body, limit).await {
        Ok(b) => b,
        Err(e) => return vkdg_error_to_anthropic_response(&e),
    };

    // 2. Decode Anthropic JSON → (model, Operation).
    let (model, mut operation) = match decode_request(&payload.bytes) {
        Ok(v) => v,
        Err(e) => return vkdg_error_to_anthropic_response(&e),
    };

    // 2b. Propagate stable session id into conversation operations.
    let headers = &parts.headers;
    if let Operation::Conversation(conv) = &mut operation {
        if let Some(sid) = headers
            .get("x-claude-code-session-id")
            .or_else(|| headers.get("x-session-id"))
            .and_then(|v| v.to_str().ok())
            .filter(|s| !s.is_empty())
        {
            conv.session_id = Some(sid.to_owned());
        }
    }

    // 3. Build request envelope with per-request override headers.
    // Set by `vkdg_http::require_api_key`; a route mounted without it is a wiring
    // bug, so refuse rather than serve an unidentified caller.
    let Some(identity) = parts.extensions.get::<vkdg_http::ClientIdentity>() else {
        tracing::error!("data-plane route mounted without require_api_key");
        return vkdg_error_to_anthropic_response(&VkdgError::Unauthenticated);
    };
    if let Err(e) = identity.check_model(&model) {
        return vkdg_error_to_anthropic_response(&e);
    }
    let mut envelope = RequestEnvelope {
        request_id: RequestId::new(),
        client_id: ClientId(identity.key_id.clone()),
        tenant_id: TenantId(identity.tenant_id.clone()),
        session_key: None,
        api_type: ApiType::AnthropicMessages,
        model_requested: model,
        deadline: None,
        mode_pack_override: None,
        compression_override: None,
        cache_bypass: headers
            .get("x-vkdg-cache")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.eq_ignore_ascii_case("none"))
            || vkdg_http::replay_contract::requires_bypass(
                &payload.bytes,
                &ApiType::AnthropicMessages,
                &operation,
            ),
        content_storage_bypass: false,
        include_think_tags: false,
        client_ip: identity.client_ip,
    };
    // Extract per-request override headers (all are optional).
    extract_vkdg_overrides(headers, &mut envelope);

    // 4. Dispatch to pipeline or return 501 Not Implemented.
    // VkdgError::Internal would map to 500 — wrong semantics.
    // Pipeline absent means the server is not yet configured, which is 501.
    match state.pipeline {
        Some(pipeline) => {
            let mut ctx = PipelineCtx::new(envelope);
            payload.record_into(&mut ctx.optimization);
            run_conversation_pipeline(pipeline, ctx, operation).await
        }
        None => {
            (
                StatusCode::NOT_IMPLEMENTED,
                [(http::header::CONTENT_TYPE, "application/json")],
                r#"{"type":"error","error":{"type":"not_implemented","message":"pipeline not configured"}}"#,
            )
                .into_response()
        }
    }
}
