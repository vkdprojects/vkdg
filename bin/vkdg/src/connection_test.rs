//! The console's "Test" button: one live request through exactly one connection.
//!
//! What makes its answer worth trusting:
//!
//! - **One connection.** The request is pinned to the connection under test, so
//!   it is neither routed nor failed over: another account's success never
//!   answers for this one.
//! - **A model the account really has.** One explicit model is tested as
//!   configured. Patterns and groups of models (including a synced catalog)
//!   are intersected with that account's current catalog before choosing a
//!   low-cost probe. A deprecated entry retained by sync must not displace a
//!   current model. Providers without discovery use a named model or their
//!   adapter's default.
//! - **Only a 2xx passes.** Anything else is the provider's real answer (a
//!   retired model is 404, a rejected request 400/422, a bad key 401) and is
//!   reported with its reason, never counted as "the connection is alive".
//! - **No secrets.** The credential never appears in what the console shows.

use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::Value;
use vkdg_admin::router::ConnectionTestResult;
use vkdg_connections::{ConnectionConfig, Credential, ProviderKind};
use vkdg_core::pipeline::PipelineCtx;
use vkdg_core::pricing::{price_for, ModelPrice};
use vkdg_core::{ApiType, ClientId, ConnectionId, RequestEnvelope, RequestId, TenantId};
use vkdg_http::pipeline::run_conversation_pipeline;
use vkdg_http::PipelineState;
use vkdg_operations::{
    CapabilitySet, ConversationRequest, Message, MessageContent, Operation, Role,
};

/// Output budget of the probe: a few words, so the reply is real and the cost
/// negligible. Not 1: some APIs (`OpenAI`'s Responses) refuse fewer than 16
/// tokens, which turns a healthy connection into a failed test.
const PROBE_MAX_TOKENS: u32 = 16;

const PROBE_PROMPT: &str = "Reply with the single word: ok";

/// Longest the account's model list may take.
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(30);

/// Largest error body read from the pipeline's answer.
const MAX_ERROR_BODY: usize = 16 * 1024;

/// Longest error text handed to the console.
const MAX_ERROR_CHARS: usize = 300;

/// Sends one small request through connection `conn_id` and reports whether the
/// provider answered it with a 2xx, and how long that took.
pub async fn test_connection_smoke(
    pipeline: &Arc<PipelineState>,
    conn_id: &str,
) -> ConnectionTestResult {
    let started = Instant::now();
    let id = ConnectionId(conn_id.to_owned());
    let Some(connection) = pipeline.catalog.get(&id) else {
        return failed(0, format!("connection '{conn_id}' not found"));
    };
    let config = connection.read().await.config.clone();

    let credential = match pipeline.credentials.get_token(&config).await {
        Ok(credential) => credential,
        Err(e) => return failed(elapsed_ms(started), format!("no usable credential: {e}")),
    };
    let model = match probe_model(pipeline, &config, &credential).await {
        Ok(model) => model,
        Err(reason) => {
            return failed(
                elapsed_ms(started),
                clip(&redact(reason, &credential.token)),
            );
        }
    };

    let mut result = probe(pipeline, id, model).await;
    result.error = result.error.map(|e| clip(&redact(e, &credential.token)));
    result
}

/// The model to send: one the connection names, else one its account lists.
async fn probe_model(
    pipeline: &PipelineState,
    config: &ConnectionConfig,
    credential: &Credential,
) -> Result<String, String> {
    if config.models.is_empty() {
        return Err("the connection declares no models to test".to_owned());
    }
    let provider = config.provider.adapter_id();
    let adapter = pipeline
        .provider_registry
        .get(provider)
        .ok_or_else(|| format!("provider '{provider}' is not installed"))?;
    // The pipeline never bills a compatible endpoint at its adapter's prices;
    // the ranking does not borrow them either.
    let prices: &[ModelPrice] = match config.provider {
        ProviderKind::Custom { .. } | ProviderKind::AnthropicCompat { .. } => &[],
        _ => adapter.prices(),
    };

    if config.models.len() == 1 && !is_pattern(&config.models[0]) {
        return Ok(config.models[0].clone());
    }
    let Some(catalog) = adapter.model_catalog() else {
        let named = config.models.iter().filter(|model| !is_pattern(model));
        return Ok(cheapest(named, prices).map_or_else(|| config.models[0].clone(), str::to_owned));
    };

    let listed = tokio::time::timeout(
        DISCOVERY_TIMEOUT,
        catalog.list_current_models(config, credential),
    )
    .await
    .map_err(|_| {
        format!(
            "listing the account's models took longer than {}s",
            DISCOVERY_TIMEOUT.as_secs()
        )
    })?
    .map_err(|e| format!("could not list the account's models: {e}"))?;

    pick_model(&config.models, &listed, prices)
        .map(str::to_owned)
        .ok_or_else(|| {
            format!(
                "the account lists no current model matching {}",
                config.models.join(", ")
            )
        })
}

/// Of the `listed` models those `patterns` serve, the [`cheapest`].
fn pick_model<'a>(
    patterns: &[String],
    listed: &'a [String],
    prices: &[ModelPrice],
) -> Option<&'a str> {
    cheapest(
        listed.iter().filter(|model| serves(patterns, model)),
        prices,
    )
}

/// The model among `models` that costs least by list `prices`: priced models
/// rank before unpriced ones, and a tie keeps the order given (the provider's
/// own, newest first for Anthropic, or the operator's for a connection's names).
fn cheapest<'a>(
    models: impl Iterator<Item = &'a String>,
    prices: &[ModelPrice],
) -> Option<&'a str> {
    models
        .min_by_key(|model| cost_rank(prices, model))
        .map(String::as_str)
}

/// Whether one of `patterns` covers `model`. Versions are compared in their dash
/// form, as eligibility does: Kiro writes `claude-sonnet-4.6`, Anthropic
/// `claude-sonnet-4-6`.
fn serves(patterns: &[String], model: &str) -> bool {
    let dashed = |name: &str| name.replace('.', "-");
    let model = dashed(model);
    patterns
        .iter()
        .any(|pattern| vkdg_core::glob::matches(&dashed(pattern), &model))
}

/// Sorts priced models by what a token costs, before the ones with no price.
fn cost_rank(prices: &[ModelPrice], model: &str) -> (bool, u64) {
    match price_for(prices, model) {
        Some(price) => (
            false,
            price.input_per_mtok.saturating_add(price.output_per_mtok),
        ),
        None => (true, 0),
    }
}

fn is_pattern(model: &str) -> bool {
    model.contains(['*', '?'])
}

/// The request itself, pinned to `id`.
async fn probe(
    pipeline: &Arc<PipelineState>,
    id: ConnectionId,
    model: String,
) -> ConnectionTestResult {
    let envelope = RequestEnvelope {
        request_id: RequestId::new(),
        client_id: ClientId("_test".into()),
        tenant_id: TenantId("_test".into()),
        session_key: None,
        api_type: ApiType::AnthropicMessages,
        model_requested: model.clone(),
        deadline: None,
        mode_pack_override: None,
        compression_override: None,
        cache_bypass: true,
        content_storage_bypass: false,
        include_think_tags: false,
        client_ip: None,
    };
    let operation = Operation::Conversation(ConversationRequest {
        model,
        messages: vec![Message {
            role: Role::User,
            content: MessageContent::Text(PROBE_PROMPT.into()),
        }],
        tools: vec![],
        max_tokens: Some(PROBE_MAX_TOKENS),
        temperature: None,
        stream: false,
        system: None,
        required_capabilities: CapabilitySet::default(),
        thinking: None,
        ..Default::default()
    });

    // Pinned: the router is skipped (an account listing only patterns serves no
    // route) and so is failover, so a sibling's 200 cannot cover this account's
    // 429 or 404.
    let mut ctx = PipelineCtx::new(envelope);
    ctx.pinned_connection = Some(id);

    let started = Instant::now();
    let response = run_conversation_pipeline(Arc::clone(pipeline), ctx, operation).await;
    let latency_ms = elapsed_ms(started);

    let status = response.status();
    if status.is_success() {
        return ConnectionTestResult {
            latency_ms,
            ok: true,
            error: None,
        };
    }
    let body = axum::body::to_bytes(response.into_body(), MAX_ERROR_BODY)
        .await
        .unwrap_or_default();
    failed(
        latency_ms,
        format!(
            "HTTP {}: {}",
            status.as_u16(),
            reason_of(&String::from_utf8_lossy(&body))
        ),
    )
}

/// The provider's explanation inside the gateway's error body. The pipeline
/// wraps a refusal twice: `{"error":{"message":"upstream error 404: <body>"}}`,
/// `<body>` being the provider's own JSON. Both layers are peeled, so the console
/// reads `not_found_error: model: claude-…` and not JSON escaped inside JSON.
fn reason_of(body: &str) -> String {
    let wrapper = serde_json::from_str::<Value>(body).ok();
    let message = wrapper
        .as_ref()
        .and_then(|v| v.pointer("/error/message"))
        .and_then(Value::as_str)
        .unwrap_or(body);
    let provider_body = message
        .strip_prefix("upstream error ")
        .and_then(|rest| rest.split_once(": "))
        .map_or(message, |(_, provider_body)| provider_body);
    serde_json::from_str::<Value>(provider_body)
        .ok()
        .and_then(|v| {
            let error = v.get("error")?;
            let message = error.get("message")?.as_str()?;
            Some(match error.get("type").and_then(Value::as_str) {
                Some(kind) => format!("{kind}: {message}"),
                None => message.to_owned(),
            })
        })
        .unwrap_or_else(|| provider_body.to_owned())
}

/// One line, at most [`MAX_ERROR_CHARS`] characters.
fn clip(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(MAX_ERROR_CHARS)
        .collect()
}

/// `text` without the account's credential, should a provider or proxy echo it.
fn redact(text: String, secret: &str) -> String {
    if secret.is_empty() {
        text
    } else {
        text.replace(secret, "[redacted]")
    }
}

fn failed(latency_ms: u64, error: String) -> ConnectionTestResult {
    ConnectionTestResult {
        latency_ms,
        ok: false,
        error: Some(error),
    }
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests;
