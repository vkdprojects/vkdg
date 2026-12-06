//! A model no connection serves, through the assembled pipeline against real HTTP upstreams
//! counted in hits: the client is told the model does not exist (404), nothing is called, and a
//! model that is only unavailable for now keeps the answer it always had.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use bytes::Bytes;
use serde_json::{json, Value};
use vkdg_combos::{Combo, ComboResolver};
use vkdg_connections::{
    AuthKind, ConnectionCatalog, ConnectionConfig, ConnectionGuard, ConnectionState,
    CredentialManager, ProviderKind, SpendLimits, SpendPeriod,
};
use vkdg_core::pipeline::PipelineCtx;
use vkdg_core::{
    ApiType, CapabilitySet, ClientId, ConnectionId, RequestEnvelope, RequestId, TenantId,
};
use vkdg_observe::DecisionRecordExporter;
use vkdg_operations::{ConversationRequest, Operation};
use vkdg_provider_sdk::{Credential, ProviderError, ProviderRegistry};
use vkdg_routing::{PluginHooks, RouteConfig, RouteId, Router as VkdgRouter, StrategyKind};

use crate::pipeline::run_conversation_pipeline;
use crate::provider::{PreparedRequest, ProviderAdapter};
use crate::upstream::HttpClient;
use crate::{AdmissionGuard, PipelineState};

const BODY: &[u8] = br#"{"id":"m","type":"message","role":"assistant","content":[],"usage":{"input_tokens":1,"output_tokens":1}}"#;

/// What a client is told about `qwen3-coder` when nothing serves it.
const MISSING: &str = "model `qwen3-coder` not found: no configured connection serves it";

fn cid(name: &str) -> ConnectionId {
    ConnectionId(name.to_owned())
}

/// A local upstream that answers every request 200; returns its URL and a hit counter.
async fn upstream() -> (String, Arc<AtomicUsize>) {
    use http_body_util::Full;
    use hyper::service::service_fn;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1/messages", listener.local_addr().unwrap());
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&hits);
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let counter = Arc::clone(&counter);
            tokio::spawn(async move {
                let service = service_fn(move |_req: hyper::Request<hyper::body::Incoming>| {
                    counter.fetch_add(1, Ordering::SeqCst);
                    async move {
                        Ok::<_, std::convert::Infallible>(
                            hyper::Response::builder()
                                .status(200)
                                .body(Full::new(Bytes::from_static(BODY)))
                                .unwrap(),
                        )
                    }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(hyper_util::rt::TokioIo::new(stream), service)
                    .await;
            });
        }
    });
    (url, hits)
}

fn hits(counter: &AtomicUsize) -> usize {
    counter.load(Ordering::SeqCst)
}

/// Sends every request to the base URL its connection names, under the id of the dialect the
/// connection kind speaks (`openai` for `Custom`, `anthropic` for `AnthropicCompat`).
struct ToBaseUrl(&'static str);

impl ProviderAdapter for ToBaseUrl {
    fn id(&self) -> &'static str {
        self.0
    }
    fn display_name(&self) -> &'static str {
        "ToBaseUrl"
    }
    fn prepare(
        &self,
        _op: &Operation,
        config: &ConnectionConfig,
        _credential: &Credential,
    ) -> Result<PreparedRequest, ProviderError> {
        let (ProviderKind::Custom { base_url } | ProviderKind::AnthropicCompat { base_url }) =
            &config.provider
        else {
            return Err(ProviderError::UnsupportedOperation);
        };
        Ok(PreparedRequest {
            url: base_url.clone(),
            headers: http::HeaderMap::new(),
            body: Bytes::new(),
            is_streaming: false,
            request_gzip: false,
        })
    }
}

/// An `OpenAI`-compatible connection serving `models` at `url`, with one request slot.
fn connection(id: &str, url: &str, models: &[&str]) -> ConnectionConfig {
    ConnectionConfig {
        id: cid(id),
        provider: ProviderKind::Custom {
            base_url: url.to_owned(),
        },
        auth: AuthKind::ApiKey {
            env_var: "VKDG_TEST_MODEL_KEY".into(),
        },
        models: models.iter().map(|m| (*m).to_owned()).collect(),
        max_concurrent: 1,
        weight: 1,
        tags: vec![],
        endpoint: None,
        capabilities: CapabilitySet::default(),
    }
}

/// The same, as an Anthropic-compatible endpoint.
fn compat(id: &str, url: &str, models: &[&str]) -> ConnectionConfig {
    ConnectionConfig {
        provider: ProviderKind::AnthropicCompat {
            base_url: url.to_owned(),
        },
        ..connection(id, url, models)
    }
}

/// One ordered route matching `patterns`, over `targets`.
fn route(patterns: &[&str], targets: &[&str]) -> RouteConfig {
    RouteConfig {
        id: RouteId("test".into()),
        match_models: patterns.iter().map(|p| (*p).to_owned()).collect(),
        strategy: StrategyKind::FallbackChain,
        targets: targets.iter().map(|id| cid(id)).collect(),
        plugin_hooks: PluginHooks::default(),
    }
}

fn pipeline(connections: Vec<ConnectionConfig>, routes: Vec<RouteConfig>) -> Arc<PipelineState> {
    std::env::set_var("VKDG_TEST_MODEL_KEY", "k");
    let mut registry = ProviderRegistry::empty();
    registry.register(Arc::new(ToBaseUrl("openai")));
    registry.register(Arc::new(ToBaseUrl("anthropic")));
    Arc::new(PipelineState::minimal(
        Arc::new(AdmissionGuard::new(100)),
        Arc::new(VkdgRouter::new(routes)),
        Arc::new(ConnectionCatalog::new(connections)),
        Arc::new(CredentialManager::new()),
        Arc::new(HttpClient::new()),
        Arc::new(DecisionRecordExporter::new()),
        Arc::new(registry),
    ))
}

/// `p` with `combos` in force, as the admin API leaves them: resolver and combo routes.
fn with_combos(p: Arc<PipelineState>, combos: Vec<Combo>) -> Arc<PipelineState> {
    let mut p = Arc::try_unwrap(p).ok().expect("the test is the only owner");
    let resolver = Arc::new(ComboResolver::new(combos));
    p.router.replace_combo_routes(resolver.routes());
    p.combo_resolver = Some(resolver);
    Arc::new(p)
}

fn ctx(model: &str, api_type: ApiType) -> PipelineCtx {
    PipelineCtx::new(RequestEnvelope {
        request_id: RequestId::new(),
        client_id: ClientId("test".into()),
        tenant_id: TenantId("default".into()),
        session_key: None,
        api_type,
        model_requested: model.into(),
        deadline: None,
        mode_pack_override: None,
        compression_override: None,
        cache_bypass: false,
        content_storage_bypass: false,
        include_think_tags: false,
        client_ip: None,
    })
}

fn op(stream: bool) -> Operation {
    Operation::Conversation(ConversationRequest {
        model: "m".into(),
        max_tokens: Some(100),
        stream,
        ..Default::default()
    })
}

async fn ask(p: &Arc<PipelineState>, model: &str, api_type: ApiType) -> axum::response::Response {
    run_conversation_pipeline(Arc::clone(p), ctx(model, api_type), op(false)).await
}

/// Status, headers and JSON body of a response.
async fn read(response: axum::response::Response) -> (u16, http::HeaderMap, Value) {
    let (parts, body) = response.into_parts();
    let bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap();
    (
        parts.status.as_u16(),
        parts.headers,
        serde_json::from_slice(&bytes).unwrap_or_default(),
    )
}

/// The error body the SDKs of `api_type` read for a missing model, written out by hand from the
/// Anthropic and `OpenAI` error documentation.
fn missing_body(api_type: &ApiType, message: &str) -> Value {
    match api_type {
        ApiType::OpenAiChatCompletions | ApiType::OpenAiResponses => json!({"error": {
            "message": message,
            "type": "invalid_request_error",
            "param": null,
            "code": "model_not_found",
        }}),
        _ => json!({"type": "error", "error": {"type": "not_found_error", "message": message}}),
    }
}

/// Makes the connection `only` unavailable for `reason`. The guard of the `full` case holds its
/// only slot and must outlive the request.
async fn make_unavailable(p: &PipelineState, reason: &str) -> Option<ConnectionGuard> {
    let conn = p.catalog.get(&cid("only")).unwrap();
    match reason {
        "cooling" => {
            conn.write().await.record_upstream_error(429, Some(18_000));
            None
        }
        "full" => conn.read().await.acquire(),
        "unhealthy" => {
            conn.write().await.state = ConnectionState::Degraded {
                since: chrono::Utc::now(),
            };
            None
        }
        "capped" => {
            let limits = SpendLimits::new([(SpendPeriod::Day, 1.0)]).unwrap();
            let spend = p.catalog.spend();
            spend.set_limits(HashMap::from([(cid("only"), limits)]));
            spend.record(&cid("only"), 1_000_000, vkdg_connections::spend::now_ms());
            None
        }
        other => panic!("no such reason: {other}"),
    }
}

// Plausible wrong impl: a model nobody serves keeps the 502 of the routing error (which clients
// retry: an agent naming a model this gateway does not have hammers it), is told in the wrong
// dialect, still calls a connection, becomes an SSE stream for a streaming request, or is only
// recognised when no route matches (a catch-all route sends it to targets that cannot serve it,
// and the answer there was the same 502).
#[tokio::test]
async fn a_model_no_connection_serves_is_a_404_in_the_clients_dialect_and_calls_nothing() {
    let (claude_url, claude_hits) = upstream().await;
    let (gpt_url, gpt_hits) = upstream().await;
    for routes in [vec![], vec![route(&["*"], &["claude", "gpt"])]] {
        let p = pipeline(
            vec![
                connection("claude", &claude_url, &["claude-*"]),
                connection("gpt", &gpt_url, &["gpt-*"]),
            ],
            routes,
        );
        for api_type in [
            ApiType::AnthropicMessages,
            ApiType::OpenAiChatCompletions,
            ApiType::OpenAiResponses,
        ] {
            for stream in [false, true] {
                let missing = ctx("qwen3-coder", api_type.clone());
                let response = run_conversation_pipeline(Arc::clone(&p), missing, op(stream)).await;
                let (status, headers, body) = read(response).await;
                let case = format!("{api_type:?}, stream={stream}");
                assert_eq!(status, 404, "{case}: {body}");
                assert_eq!(body, missing_body(&api_type, MISSING), "{case}");
                assert_eq!(
                    headers.get("content-type").and_then(|v| v.to_str().ok()),
                    Some("application/json"),
                    "{case}"
                );
                assert!(
                    headers.get("retry-after").is_none(),
                    "{case}: nothing invites a retry"
                );
            }
        }
    }
    assert_eq!(
        (hits(&claude_hits), hits(&gpt_hits)),
        (0, 0),
        "no upstream call and no failover attempt for a model nothing serves"
    );
}

// Plausible wrong impl: the guard asks live state instead of configuration, so a known model
// whose only connection is cooling, full, unhealthy or capped is told it does not exist (a 404
// that clients never retry, for a limit that clears in seconds). Each keeps the answer it had
// before the guard, with and without a route.
#[tokio::test]
async fn a_known_model_that_is_only_unavailable_keeps_its_own_answer() {
    for with_route in [true, false] {
        for (reason, status, error_type) in [
            ("cooling", 429, "rate_limit_error"),
            ("full", 502, "api_error"),
            ("unhealthy", 502, "api_error"),
            ("capped", 402, "spend_cap_exceeded_error"),
        ] {
            let (url, upstream_hits) = upstream().await;
            let routes = if with_route {
                vec![route(&["claude-*"], &["only"])]
            } else {
                vec![]
            };
            let p = pipeline(vec![connection("only", &url, &["claude-*"])], routes);
            let _slot = make_unavailable(&p, reason).await;

            let response = ask(&p, "claude-sonnet-5", ApiType::AnthropicMessages).await;
            let (got, headers, body) = read(response).await;
            let case = format!("{reason}, route={with_route}");
            assert_eq!(got, status, "{case}: {body}");
            assert_eq!(body["error"]["type"], error_type, "{case}: {body}");
            assert_eq!(
                headers.get("retry-after").is_some(),
                reason == "cooling",
                "{case}: only a rate limit carries its wait"
            );
            assert_eq!(hits(&upstream_hits), 0, "{case}: nothing is sent");
        }
    }
}

// Plausible wrong impl: names are compared as written, so Kiro's `claude-sonnet-4.6` and
// Anthropic's `claude-sonnet-4-6` (one model, two spellings) are strangers and a rate-limited
// connection is called a missing model; or the dots are folded so far that another version
// counts as served.
#[tokio::test]
async fn dots_and_dashes_name_the_same_model_and_another_version_is_missing() {
    for (listed, asked, status) in [
        ("claude-sonnet-4.6", "claude-sonnet-4-6", 429),
        ("claude-sonnet-4-6", "claude-sonnet-4.6", 429),
        ("claude-sonnet-4.6", "claude-sonnet-4.5", 404),
    ] {
        let (url, upstream_hits) = upstream().await;
        let p = pipeline(vec![connection("only", &url, &[listed])], vec![]);
        let _slot = make_unavailable(&p, "cooling").await;

        let (got, _, body) = read(ask(&p, asked, ApiType::AnthropicMessages).await).await;
        assert_eq!(got, status, "{listed} asked as {asked}: {body}");
        assert_eq!(hits(&upstream_hits), 0);
    }
}

// Plausible wrong impl: a pattern is read as a literal name, or only some provider kinds are
// believed, so a model that a wildcard on a custom or compatible endpoint serves (fine-tunes,
// local models no provider table lists) is called missing while the endpoint is cooling.
#[tokio::test]
async fn a_configured_wildcard_serves_what_it_covers_on_every_provider_kind() {
    let (url, upstream_hits) = upstream().await;
    let cool = |p: Arc<PipelineState>, ids: &'static [&'static str]| async move {
        for id in ids {
            let conn = p.catalog.get(&cid(id)).unwrap();
            conn.write().await.record_upstream_error(429, Some(18_000));
        }
    };

    let p = pipeline(
        vec![
            compat("compat", &url, &["claude-*", "o?-mini"]),
            connection("custom", &url, &["my-finetune-*"]),
        ],
        vec![],
    );
    cool(Arc::clone(&p), &["compat", "custom"]).await;
    for (asked, status) in [
        ("claude-opus-9-preview", 429),
        ("o3-mini", 429),
        ("my-finetune-v3", 429),
        ("o33-mini", 404),
        ("my-finetune", 404),
        ("qwen3-coder", 404),
    ] {
        let response = ask(&p, asked, ApiType::OpenAiChatCompletions).await;
        let (got, _, body) = read(response).await;
        assert_eq!(got, status, "{asked}: {body}");
    }

    // A catch-all serves every name there is.
    let p = pipeline(vec![connection("any", &url, &["*"])], vec![]);
    cool(Arc::clone(&p), &["any"]).await;
    let response = ask(&p, "qwen3-coder", ApiType::AnthropicMessages).await;
    assert_eq!(response.status(), 429);
    assert_eq!(hits(&upstream_hits), 0);
}

// Plausible wrong impl: the name the client typed is judged, and no connection lists
// `coding-fast` or `code:python`, so every combo is a missing model; or the combo's model is
// never looked at, so a combo that sends a model nobody serves reaches its targets (and their
// upstream) anyway. A combo is reached by its id or through one of its patterns.
#[tokio::test]
async fn a_combo_is_judged_by_the_model_it_sends_upstream() {
    let (url, upstream_hits) = upstream().await;
    let combo = |model: &str, patterns: &[&str]| Combo {
        id: "coding-fast".into(),
        match_patterns: patterns.iter().map(|p| (*p).to_owned()).collect(),
        strategy: StrategyKind::RoundRobin,
        targets: vec![cid("h1"), cid("h2")],
        model: Some(model.into()),
        compression: None,
        cache: None,
        budget: None,
        mode_pack: None,
    };
    let build = |model: &str, patterns: &[&str]| {
        with_combos(
            pipeline(
                vec![
                    connection("h1", &url, &["m-*"]),
                    connection("h2", &url, &["m-*"]),
                ],
                vec![],
            ),
            vec![combo(model, patterns)],
        )
    };

    for (asked, patterns) in [
        ("coding-fast", &[] as &[&str]),
        ("code:python", &["code:*"] as &[&str]),
    ] {
        let before = hits(&upstream_hits);

        // A resolved model that is served goes through, though no connection lists the name
        // the client typed.
        let served = build("m-real", patterns);
        let response = ask(&served, asked, ApiType::AnthropicMessages).await;
        assert_eq!(response.status(), 200, "{asked}");
        assert_eq!(hits(&upstream_hits), before + 1, "{asked}");

        // One that nothing serves is the missing model, and the client is told which it
        // resolved to.
        let gone = build("gone-model", patterns);
        let response = ask(&gone, asked, ApiType::AnthropicMessages).await;
        let (status, _, body) = read(response).await;
        assert_eq!(status, 404, "{asked}: {body}");
        let message = format!(
            "model `{asked}` not found: it resolves to `gone-model`, which no configured \
             connection serves"
        );
        assert_eq!(
            body,
            missing_body(&ApiType::AnthropicMessages, &message),
            "{asked}"
        );
        assert_eq!(
            hits(&upstream_hits),
            before + 1,
            "{asked}: the combo with no served model called nothing"
        );
    }
}

// Plausible wrong impl: the guard has no bypass, so the console's "Test" button, which probes a
// model its account offers that no configuration lists, is told the model does not exist; or
// the pin lifts more than that, and the model is served to everybody.
#[tokio::test]
async fn a_pinned_connection_probes_a_model_nothing_lists() {
    let (claude_url, claude_hits) = upstream().await;
    let (gpt_url, gpt_hits) = upstream().await;
    let p = pipeline(
        vec![
            connection("claude", &claude_url, &["claude-*"]),
            connection("gpt", &gpt_url, &["gpt-*"]),
        ],
        vec![],
    );

    let mut pinned = ctx("qwen3-coder", ApiType::AnthropicMessages);
    pinned.pinned_connection = Some(cid("claude"));
    let response = run_conversation_pipeline(Arc::clone(&p), pinned, op(false)).await;
    assert_eq!(response.status(), 200);
    assert_eq!(
        (hits(&claude_hits), hits(&gpt_hits)),
        (1, 0),
        "the pin answered"
    );

    let response = ask(&p, "qwen3-coder", ApiType::AnthropicMessages).await;
    assert_eq!(
        response.status(),
        404,
        "unpinned, the model is still missing"
    );
    assert_eq!((hits(&claude_hits), hits(&gpt_hits)), (1, 0));
}
