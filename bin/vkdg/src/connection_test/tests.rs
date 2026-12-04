//! The test button against a loopback Anthropic: the real pipeline, the real
//! adapter and catalog, a fake upstream, no network.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use serde_json::json;
use vkdg_connections::{AuthKind, ConnectionCatalog, CredentialManager};
use vkdg_http::upstream::HttpClient;
use vkdg_http::AdmissionGuard;
use vkdg_observe::DecisionRecordExporter;
use vkdg_provider_anthropic::AnthropicAdapter;
use vkdg_provider_sdk::{PreparedRequest, ProviderAdapter, ProviderError, ProviderRegistry};
use vkdg_routing::{PluginHooks, RouteConfig, RouteId, Router as RouteTable, StrategyKind};

use super::*;

const KEY: &str = "sk-ant-api03-SECRET-0123456789";

// ── A loopback Anthropic ──────────────────────────────────────────────────────

struct Answer {
    status: u16,
    body: Value,
}

impl Answer {
    fn new(status: u16, body: Value) -> Self {
        Self { status, body }
    }
}

struct Shared {
    models: Answer,
    messages: Answer,
    models_calls: AtomicUsize,
    /// Body of every `POST /v1/messages` received.
    probes: Mutex<Vec<Value>>,
}

struct Upstream {
    base_url: String,
    shared: Arc<Shared>,
}

impl Upstream {
    fn models_calls(&self) -> usize {
        self.shared.models_calls.load(Ordering::SeqCst)
    }

    fn probes(&self) -> Vec<Value> {
        self.shared.probes.lock().unwrap().clone()
    }
}

fn reply(answer: &Answer) -> Response {
    (
        StatusCode::from_u16(answer.status).unwrap(),
        [("content-type", "application/json")],
        answer.body.to_string(),
    )
        .into_response()
}

async fn list_models(State(shared): State<Arc<Shared>>) -> Response {
    shared.models_calls.fetch_add(1, Ordering::SeqCst);
    reply(&shared.models)
}

async fn messages(State(shared): State<Arc<Shared>>, body: Bytes) -> Response {
    let sent = serde_json::from_slice(&body).unwrap_or(Value::Null);
    shared.probes.lock().unwrap().push(sent);
    reply(&shared.messages)
}

/// `GET /v1/models` and `POST /v1/messages` answer as told.
async fn upstream(models: Answer, messages: Answer) -> Upstream {
    let shared = Arc::new(Shared {
        models,
        messages,
        models_calls: AtomicUsize::new(0),
        probes: Mutex::new(Vec::new()),
    });
    let app = Router::new()
        .route("/v1/models", get(list_models))
        .route("/v1/messages", post(self::messages))
        .with_state(Arc::clone(&shared));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Upstream { base_url, shared }
}

/// The model list as the live API sends it: `(id, lifecycle)`, and a display
/// name that is not the id.
fn listing(models: &[(&str, &str)]) -> Answer {
    let data: Vec<Value> = models
        .iter()
        .map(|(id, lifecycle)| {
            json!({
                "type": "model",
                "id": id,
                "display_name": format!("Display name of {id}"),
                "created_at": "2026-01-01T00:00:00Z",
                "lifecycle": lifecycle,
            })
        })
        .collect();
    Answer::new(
        200,
        json!({ "data": data, "has_more": false, "first_id": null, "last_id": null }),
    )
}

fn message_ok() -> Answer {
    Answer::new(
        200,
        json!({
            "id": "msg_test",
            "type": "message",
            "role": "assistant",
            "model": "claude",
            "content": [{ "type": "text", "text": "ok" }],
            "stop_reason": "end_turn",
            "usage": { "input_tokens": 12, "output_tokens": 1 },
        }),
    )
}

fn refusal(status: u16, kind: &str, message: &str) -> Answer {
    Answer::new(
        status,
        json!({ "type": "error", "error": { "type": kind, "message": message } }),
    )
}

/// An API-key connection to `upstream` through the compatible-endpoint kind; its
/// key is in `env_var`, a name no other test uses.
fn connection(id: &str, upstream: &Upstream, env_var: &str, models: &[&str]) -> ConnectionConfig {
    let provider = ProviderKind::AnthropicCompat {
        base_url: upstream.base_url.clone(),
    };
    connection_of(provider, id, env_var, models)
}

fn connection_of(
    provider: ProviderKind,
    id: &str,
    env_var: &str,
    models: &[&str],
) -> ConnectionConfig {
    std::env::set_var(env_var, KEY);
    ConnectionConfig {
        id: ConnectionId(id.into()),
        provider,
        auth: AuthKind::ApiKey {
            env_var: env_var.into(),
        },
        models: models.iter().map(|model| (*model).to_owned()).collect(),
        max_concurrent: 4,
        weight: 1,
        tags: vec![],
        endpoint: None,
        capabilities: CapabilitySet::default(),
    }
}

fn pipeline(connections: Vec<ConnectionConfig>, routes: Vec<RouteConfig>) -> Arc<PipelineState> {
    let mut registry = ProviderRegistry::empty();
    registry.register(Arc::new(AnthropicAdapter));
    pipeline_with(registry, connections, routes)
}

fn pipeline_with(
    registry: ProviderRegistry,
    connections: Vec<ConnectionConfig>,
    routes: Vec<RouteConfig>,
) -> Arc<PipelineState> {
    Arc::new(PipelineState::minimal(
        Arc::new(AdmissionGuard::new(16)),
        Arc::new(RouteTable::new(routes)),
        Arc::new(ConnectionCatalog::new(connections)),
        Arc::new(CredentialManager::new()),
        Arc::new(HttpClient::new()),
        Arc::new(DecisionRecordExporter::new()),
        Arc::new(registry),
    ))
}

const LIST_PRICES: &[ModelPrice] = &[
    ModelPrice::new("claude-opus-*", 5_000_000, 25_000_000),
    ModelPrice::new("claude-sonnet-*", 3_000_000, 15_000_000),
    ModelPrice::new("claude-haiku-*", 1_000_000, 5_000_000),
];

/// Anthropic's wire format with list prices, aimed at the fake upstream: the real
/// adapter's compatible-endpoint kind carries no prices, and its default host is
/// Anthropic's.
struct Priced {
    base_url: String,
}

impl ProviderAdapter for Priced {
    fn id(&self) -> &'static str {
        "priced"
    }

    fn display_name(&self) -> &'static str {
        "Priced"
    }

    fn prices(&self) -> &[ModelPrice] {
        LIST_PRICES
    }

    fn wire_format(&self, _config: &ConnectionConfig) -> Option<vkdg_operations::WireFormat> {
        Some(vkdg_operations::WireFormat::AnthropicMessages)
    }

    fn prepare(
        &self,
        operation: &Operation,
        _config: &ConnectionConfig,
        credential: &Credential,
    ) -> Result<PreparedRequest, ProviderError> {
        let Operation::Conversation(req) = operation else {
            return Err(ProviderError::UnsupportedOperation);
        };
        let mut headers = HeaderMap::new();
        headers.insert("x-api-key", credential.token.parse().unwrap());
        headers.insert("content-type", "application/json".parse().unwrap());
        Ok(PreparedRequest {
            url: format!("{}/v1/messages", self.base_url),
            headers,
            body: vkdg_provider_sdk::anthropic_messages::messages_body(req, &req.model, None),
            is_streaming: false,
        })
    }
}

fn names(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| (*item).to_owned()).collect()
}

// ── Choosing the model ────────────────────────────────────────────────────────

// Defeat: the first listed (the newest, so the dearest, model), or the cheapest
// of everything: a model the connection's patterns do not serve is never
// probed, however cheap.
#[test]
fn the_cheapest_priced_model_the_connection_serves_wins() {
    const PRICES: &[ModelPrice] = &[
        ModelPrice::new("claude-opus-*", 5_000_000, 25_000_000),
        ModelPrice::new("claude-sonnet-*", 3_000_000, 15_000_000),
        ModelPrice::new("claude-haiku-*", 1_000_000, 5_000_000),
        ModelPrice::new("gpt-*", 100_000, 400_000),
    ];
    let listed = names(&[
        "claude-opus-5-5",
        "claude-sonnet-4-6",
        "gpt-cheap",
        "claude-haiku-4-5-20251001",
    ]);

    let picked = pick_model(&names(&["claude-*"]), &listed, PRICES);

    assert_eq!(picked, Some("claude-haiku-4-5-20251001"));
}

// Defeat: a model with no known price outranking priced ones (it may be the
// dearest), or a tie reshuffling the provider's own order.
#[test]
fn unpriced_models_rank_after_priced_ones_and_ties_keep_the_providers_order() {
    const KNOWN: &[ModelPrice] = &[ModelPrice::new("known-*", 1, 1)];
    let any = names(&["*"]);
    let mixed = names(&["mystery-b", "known-x"]);
    let unknown = names(&["mystery-b", "mystery-a"]);

    let priced_wins = pick_model(&any, &mixed, KNOWN);
    let tie = pick_model(&any, &unknown, &[]);

    assert_eq!(priced_wins, Some("known-x"));
    assert_eq!(tie, Some("mystery-b"));
}

// Defeat: a dotted pattern (Kiro's spelling) missing Anthropic's dashed id, or a
// model no pattern serves being picked anyway.
#[test]
fn patterns_match_dotted_and_dashed_spellings_alike() {
    let listed = names(&["claude-sonnet-4-6"]);

    assert_eq!(
        pick_model(&names(&["claude-sonnet-4.*"]), &listed, &[]),
        Some("claude-sonnet-4-6")
    );
    assert_eq!(pick_model(&names(&["gpt-*"]), &listed, &[]), None);
}

// Defeat: the console showing JSON escaped inside JSON, or losing the provider's
// own reason somewhere in the gateway's two layers of wrapping.
#[test]
fn the_providers_reason_is_peeled_out_of_the_gateways_wrapping() {
    let provider = r#"{"type":"error","error":{"type":"not_found_error","message":"model: claude-3-5-sonnet-20241022"}}"#;
    let wrapped = json!({
        "type": "error",
        "error": { "type": "not_found_error", "message": format!("upstream error 404: {provider}") },
    })
    .to_string();
    let gateway_made =
        json!({ "type": "error", "error": { "type": "api_error", "message": "internal: boom" } })
            .to_string();
    let html = json!({
        "type": "error",
        "error": { "type": "api_error", "message": "upstream error 502: <html>bad gateway</html>" },
    })
    .to_string();

    assert_eq!(
        reason_of(&wrapped),
        "not_found_error: model: claude-3-5-sonnet-20241022"
    );
    assert_eq!(reason_of(&gateway_made), "internal: boom");
    assert_eq!(reason_of(&html), "<html>bad gateway</html>");
    assert_eq!(reason_of("not json at all"), "not json at all");
}

// ── The button ────────────────────────────────────────────────────────────────

// Defeat: the reported incident. The test sent the pattern `claude-*`, the
// adapter turned it into a hard-coded `claude-3-5-sonnet-20241022` and Anthropic
// answered 404 because that model is retired. The probe has to be a model the
// account itself lists and that is open to new use: not the retired one, not the
// deprecated one that is first in line behind it. Its output budget is a few
// words: not the single token some APIs refuse, not an open-ended reply.
#[tokio::test]
async fn a_pattern_connection_is_probed_with_a_current_model_from_its_own_account() {
    let up = upstream(
        listing(&[
            ("claude-3-5-sonnet-20241022", "retired"),
            ("claude-3-7-sonnet-20250219", "deprecated"),
            ("claude-sonnet-4-6", "active"),
            ("claude-haiku-4-5-20251001", "active"),
        ]),
        message_ok(),
    )
    .await;
    let pipeline = pipeline(
        vec![connection("api", &up, "VKDG_CT_DISCOVER", &["claude-*"])],
        vec![],
    );

    let result = test_connection_smoke(&pipeline, "api").await;

    assert!(result.ok, "{:?}", result.error);
    let probes = up.probes();
    assert_eq!(probes.len(), 1, "one probe, no retry on another model");
    assert_eq!(probes[0]["model"], "claude-sonnet-4-6");
    let budget = probes[0]["max_tokens"].as_u64().unwrap();
    assert!((16..=64).contains(&budget), "max_tokens {budget}");
    assert_eq!(up.models_calls(), 1);
}

// A synced list may retain callable deprecated ids. Automatic probing must
// select a current id rather than its first or cheapest deprecated entry.
#[tokio::test]
async fn a_synced_catalog_does_not_probe_a_deprecated_model() {
    let up = upstream(
        listing(&[
            ("claude-haiku-4-5-20251001", "deprecated"),
            ("claude-sonnet-4-6", "active"),
        ]),
        message_ok(),
    )
    .await;
    let pipeline = pipeline(
        vec![connection(
            "synced",
            &up,
            "VKDG_CT_SYNCED_CURRENT",
            &["claude-haiku-4-5-20251001", "claude-sonnet-4-6"],
        )],
        vec![],
    );
    let result = test_connection_smoke(&pipeline, "synced").await;
    assert!(result.ok, "{:?}", result.error);
    assert_eq!(up.models_calls(), 1);
    assert_eq!(up.probes()[0]["model"], "claude-sonnet-4-6");
}

// Defeat: replacing the one model the operator named with whatever the catalog
// lists first, or asking the provider for a list nobody needed. The named model
// is what gets tested, retired or not: a retired one must fail loudly, not be swapped.
#[tokio::test]
async fn a_named_model_is_tested_as_configured_without_listing_anything() {
    let up = upstream(refusal(500, "api_error", "must not be asked"), message_ok()).await;
    let pipeline = pipeline(
        vec![connection(
            "api",
            &up,
            "VKDG_CT_NAMED",
            &["claude-opus-4-1"],
        )],
        vec![],
    );

    let result = test_connection_smoke(&pipeline, "api").await;

    assert!(result.ok, "{:?}", result.error);
    let probes = up.probes();
    assert_eq!(probes.len(), 1);
    assert_eq!(probes[0]["model"], "claude-opus-4-1");
    assert_eq!(up.models_calls(), 0);
}

// Defeat: the first model a connection names tested whatever it costs. A sync
// names every model the account has, so "first" is alphabetical luck and a
// premium model would run on every click. A pattern among the names is not a
// candidate.
#[tokio::test]
async fn a_connection_naming_several_models_is_tested_with_the_cheapest() {
    let up = upstream(refusal(500, "api_error", "must not be asked"), message_ok()).await;
    let mut registry = ProviderRegistry::empty();
    registry.register(Arc::new(Priced {
        base_url: up.base_url.clone(),
    }));
    let provider = ProviderKind::Plugin {
        id: "priced".into(),
    };
    let config = connection_of(
        provider,
        "priced",
        "VKDG_CT_CHEAPEST",
        &[
            "claude-opus-4-1",
            "claude-*",
            "claude-sonnet-4-6",
            "claude-haiku-4-5",
        ],
    );
    let pipeline = pipeline_with(registry, vec![config], vec![]);

    let result = test_connection_smoke(&pipeline, "priced").await;

    assert!(result.ok, "{:?}", result.error);
    let probes = up.probes();
    assert_eq!(probes.len(), 1);
    assert_eq!(probes[0]["model"], "claude-haiku-4-5");
    assert_eq!(up.models_calls(), 0);
}

// Defeat: counting a provider's refusal as "the connection is alive". A retired
// model (404), a rejected request (400, 422), an exhausted account (400 "credit
// balance") and a bad key (401) are all failures with the provider's reason, and
// the key never reaches the console even when the provider quotes it back.
#[tokio::test]
async fn only_a_2xx_passes_and_the_providers_reason_is_shown() {
    let cases = [
        (
            400,
            "invalid_request_error",
            "Your credit balance is too low to access the Anthropic API.".to_owned(),
            "credit balance is too low",
        ),
        (
            401,
            "authentication_error",
            format!("invalid x-api-key: {KEY}"),
            "invalid x-api-key",
        ),
        (
            404,
            "not_found_error",
            "model: claude-3-5-sonnet-20241022".to_owned(),
            "claude-3-5-sonnet-20241022",
        ),
        (
            422,
            "invalid_request_error",
            "messages: unprocessable".to_owned(),
            "unprocessable",
        ),
    ];

    for (status, kind, message, expected) in cases {
        let up = upstream(listing(&[]), refusal(status, kind, &message)).await;
        let var = format!("VKDG_CT_STATUS_{status}");
        let pipeline = pipeline(
            vec![connection("api", &up, &var, &["claude-haiku-4-5"])],
            vec![],
        );

        let result = test_connection_smoke(&pipeline, "api").await;

        assert!(!result.ok, "{status} was counted as a pass");
        let error = result.error.unwrap();
        // An exhausted-balance 400 is reclassified as 402 (upstream_budget), so the
        // operator sees the billing status rather than a generic bad request.
        let shown = if message.contains("credit balance") {
            402
        } else {
            status
        };
        assert!(error.starts_with(&format!("HTTP {shown}: ")), "{error}");
        assert!(error.contains(expected), "{error}");
        assert!(!error.contains(KEY), "{error}");
    }
}

// Redaction must run before truncation, or a key crossing the display limit
// leaks a prefix that no longer matches the complete secret.
#[tokio::test]
async fn a_secret_crossing_the_error_display_limit_is_redacted_before_clipping() {
    let message = format!("{}{} tail", "x".repeat(MAX_ERROR_CHARS - 40), KEY);
    let up = upstream(listing(&[]), refusal(401, "authentication_error", &message)).await;
    let pipeline = pipeline(
        vec![connection(
            "api",
            &up,
            "VKDG_CT_CLIPPED_SECRET",
            &["claude-haiku-4-5"],
        )],
        vec![],
    );
    let result = test_connection_smoke(&pipeline, "api").await;
    assert!(!result.ok);
    let error = result.error.unwrap();
    assert!(
        !error.contains(&KEY.chars().take(12).collect::<String>()),
        "{error}"
    );
    assert!(error.chars().count() <= MAX_ERROR_CHARS);
}

// Defeat: a healthy sibling answering for the account under test, which is what
// routing or failover does when the request is not pinned: the 429 would be
// retried on the sibling and the failing account would show green.
#[tokio::test]
async fn a_siblings_success_never_answers_for_the_connection_under_test() {
    let failing = upstream(listing(&[]), refusal(429, "rate_limit_error", "slow down")).await;
    let healthy = upstream(listing(&[]), message_ok()).await;
    let route = RouteConfig {
        id: RouteId("claude".into()),
        match_models: vec!["claude-*".into()],
        strategy: StrategyKind::RoundRobin,
        targets: vec![
            ConnectionId("failing".into()),
            ConnectionId("healthy".into()),
        ],
        plugin_hooks: PluginHooks::default(),
    };
    let pipeline = pipeline(
        vec![
            connection(
                "failing",
                &failing,
                "VKDG_CT_PIN_FAILING",
                &["claude-haiku-4-5"],
            ),
            connection(
                "healthy",
                &healthy,
                "VKDG_CT_PIN_HEALTHY",
                &["claude-haiku-4-5"],
            ),
        ],
        vec![route],
    );

    let result = test_connection_smoke(&pipeline, "failing").await;

    assert!(
        !result.ok,
        "the sibling's success covered for the failing account"
    );
    let error = result.error.unwrap();
    assert!(error.starts_with("HTTP 429: "), "{error}");
    assert_eq!(failing.probes().len(), 1);
    assert!(healthy.probes().is_empty(), "the test leaked to a sibling");
}

// Defeat: falling back to a default model when none can be chosen, which is how
// a retired id kept being sent, or passing a connection whose models nobody
// could name. The account's list unreadable, holding nothing the connection
// serves, or holding only models on their way out: no request goes out, and the
// reason says which.
#[tokio::test]
async fn no_model_to_send_means_no_probe_and_no_pass() {
    let cases = [
        (
            "unreadable",
            refusal(401, "authentication_error", "invalid x-api-key"),
            "401",
        ),
        (
            "foreign",
            listing(&[("gpt-4o", "active")]),
            "no current model matching claude-*",
        ),
        (
            "ending",
            listing(&[
                ("claude-3-7-sonnet-20250219", "deprecated"),
                ("claude-3-5-sonnet-20241022", "retired"),
            ]),
            "no current model matching claude-*",
        ),
    ];

    for (name, models, expected) in cases {
        let up = upstream(models, message_ok()).await;
        let var = format!("VKDG_CT_NOMODEL_{name}");
        let pipeline = pipeline(vec![connection("api", &up, &var, &["claude-*"])], vec![]);

        let result = test_connection_smoke(&pipeline, "api").await;

        assert!(!result.ok, "{name}: passed without a model");
        let error = result.error.unwrap();
        assert!(error.contains(expected), "{name}: {error}");
        assert!(up.probes().is_empty(), "{name}: a request went out anyway");
    }
}

// Defeat: a connection whose key is missing passing because the gateway's own
// "config invalid" answer was a 400, once counted as "alive".
#[tokio::test]
async fn a_missing_credential_fails_before_anything_is_sent() {
    let up = upstream(listing(&[("claude-sonnet-4-6", "active")]), message_ok()).await;
    let var = "VKDG_CT_NO_KEY";
    let config = connection("api", &up, var, &["claude-*"]);
    std::env::remove_var(var);
    let pipeline = pipeline(vec![config], vec![]);

    let result = test_connection_smoke(&pipeline, "api").await;

    assert!(!result.ok);
    let error = result.error.unwrap();
    assert!(
        error.contains("no usable credential") && error.contains(var),
        "{error}"
    );
    assert_eq!((up.models_calls(), up.probes().len()), (0, 0));
}

#[tokio::test]
async fn an_unknown_connection_is_reported_not_passed() {
    let result = test_connection_smoke(&pipeline(vec![], vec![]), "ghost").await;

    assert!(!result.ok);
    assert!(result.error.unwrap().contains("ghost"));
}
