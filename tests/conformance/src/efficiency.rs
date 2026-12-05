// Efficiency features through the whole pipeline: routing, the connection slot, the
// credential, the provider adapter and a real HTTP upstream.
//
// The gate's own rules (what is eligible, what is stored, how a flight ends) are
// unit-tested next to the code in `vkdg-http`. What only the assembled pipeline
// can show is proved here, counted in real upstream calls: a replay or a follower
// holds no connection slot, one call serves concurrent identical requests, a
// cancelled leader does not strand them, ineligible traffic is untouched, and an
// unsupported or unauthorised compression profile is refused instead of
// substituted.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::extract::State;
use axum::response::IntoResponse;
use axum::routing::post;
use bytes::Bytes;
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use vkdg_connections::{
    AuthKind, ConnectionCatalog, ConnectionConfig, CredentialManager, ProviderKind,
};
use vkdg_core::efficiency::{CompactionStrategy, EfficiencyConfig};
use vkdg_core::pipeline::PipelineCtx;
use vkdg_core::{ApiType, ClientId, ConnectionId, RequestEnvelope, RequestId, TenantId};
use vkdg_http::efficiency::{EfficiencyRuntime, CACHE_HEADER, DEDUP_HEADER};
use vkdg_http::pipeline::run_conversation_pipeline;
use vkdg_http::upstream::HttpClient;
use vkdg_http::{AdmissionGuard, PipelineState};
use vkdg_observe::DecisionRecordExporter;
use vkdg_provider_anthropic::AnthropicAdapter;
use vkdg_provider_sdk::ProviderRegistry;
use vkdg_routing::{PluginHooks, RouteConfig, RouteId, Router, StrategyKind};

use crate::fake_upstream::{FakeUpstream, FakeUpstreamBehavior};

const MODEL: &str = "claude-3-5-haiku-20241022";

// ── Harness ───────────────────────────────────────────────────────────────────

fn cache_only() -> EfficiencyConfig {
    let mut config = EfficiencyConfig::default();
    config.response_cache.enabled = true;
    config
}

fn dedup_only() -> EfficiencyConfig {
    let mut config = EfficiencyConfig::default();
    config.dedup.enabled = true;
    config
}

fn both() -> EfficiencyConfig {
    let mut config = cache_only();
    config.dedup.enabled = true;
    config
}

/// A pipeline with one Anthropic-format connection of `max_concurrent` slots.
fn pipeline(
    base_url: &str,
    max_concurrent: u32,
    efficiency: EfficiencyConfig,
) -> Arc<PipelineState> {
    std::env::set_var("VKDG_SMOKE_KEY", "test-token");
    let id = ConnectionId("acct".into());
    let config = ConnectionConfig {
        id: id.clone(),
        provider: ProviderKind::AnthropicCompat {
            base_url: base_url.to_owned(),
        },
        auth: AuthKind::ApiKey {
            env_var: "VKDG_SMOKE_KEY".into(),
        },
        models: vec!["claude-*".into()],
        max_concurrent,
        weight: 1,
        tags: vec![],
        endpoint: None,
        capabilities: Default::default(),
    };
    let route = RouteConfig {
        id: RouteId("claude".into()),
        match_models: vec!["claude-*".into()],
        strategy: StrategyKind::RoundRobin,
        targets: vec![id],
        plugin_hooks: PluginHooks::default(),
    };
    let mut registry = ProviderRegistry::empty();
    registry.register(Arc::new(AnthropicAdapter));
    let mut state = PipelineState::minimal(
        Arc::new(AdmissionGuard::new(64)),
        Arc::new(Router::new(vec![route])),
        Arc::new(ConnectionCatalog::new(vec![config])),
        Arc::new(CredentialManager::new()),
        Arc::new(HttpClient::new()),
        Arc::new(DecisionRecordExporter::new()),
        Arc::new(registry),
    );
    state.efficiency = Arc::new(EfficiencyRuntime::new(efficiency).expect("valid config"));
    Arc::new(state)
}

/// What the client received.
#[derive(Debug)]
struct Reply {
    status: u16,
    headers: http::HeaderMap,
    body: Bytes,
}

impl Reply {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|v| v.to_str().ok())
    }
}

/// A deterministic, text-only Anthropic request: the class that may be replayed.
fn ask(prompt: &str) -> Value {
    json!({
        "model": MODEL,
        "max_tokens": 32,
        "temperature": 0,
        "messages": [{"role": "user", "content": prompt}]
    })
}

async fn send(pipeline: Arc<PipelineState>, client: &'static str, body: Value) -> Reply {
    send_with(pipeline, client, body, |_| {}).await
}

/// `send`, with `tweak` applied to the envelope (headers the ingress would have set).
async fn send_with(
    pipeline: Arc<PipelineState>,
    client: &'static str,
    body: Value,
    tweak: impl FnOnce(&mut RequestEnvelope),
) -> Reply {
    let bytes = serde_json::to_vec(&body).unwrap();
    let (_, operation) =
        vkdg_ingress_anthropic::decode_request(&bytes).expect("the client body decodes");
    let mut envelope = RequestEnvelope {
        request_id: RequestId::new(),
        client_id: ClientId(client.into()),
        tenant_id: TenantId("default".into()),
        session_key: None,
        api_type: ApiType::AnthropicMessages,
        model_requested: MODEL.into(),
        deadline: None,
        mode_pack_override: None,
        compression_override: None,
        cache_bypass: false,
        content_storage_bypass: false,
        include_think_tags: false,
        client_ip: None,
    };
    tweak(&mut envelope);
    let response = run_conversation_pipeline(pipeline, PipelineCtx::new(envelope), operation).await;
    let (parts, body) = response.into_parts();
    Reply {
        status: parts.status.as_u16(),
        headers: parts.headers,
        body: axum::body::to_bytes(body, usize::MAX)
            .await
            .expect("body reads"),
    }
}

async fn wait_until(mut condition: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while !condition() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the awaited state was reached");
}

/// An Anthropic-format upstream that holds every request at a gate until the test
/// releases it, so a request can be kept in flight for as long as a test needs.
struct GatedUpstream {
    base_url: String,
    arrived: Arc<AtomicUsize>,
    gate: Arc<Semaphore>,
}

#[derive(Clone)]
struct GateState {
    arrived: Arc<AtomicUsize>,
    gate: Arc<Semaphore>,
    status: u16,
}

async fn gated(State(state): State<GateState>) -> impl IntoResponse {
    state.arrived.fetch_add(1, Ordering::SeqCst);
    state
        .gate
        .acquire()
        .await
        .expect("gate stays open")
        .forget();
    let body = if state.status == 200 {
        json!({
            "id": "msg_gated", "type": "message", "role": "assistant", "model": MODEL,
            "content": [{"type": "text", "text": "gated answer"}],
            "stop_reason": "end_turn", "stop_sequence": null,
            "usage": {"input_tokens": 3, "output_tokens": 4}
        })
    } else {
        json!({
            "type": "error",
            "error": {"type": "invalid_request_error", "message": "bad request"}
        })
    };
    (
        http::StatusCode::from_u16(state.status).unwrap(),
        [("content-type", "application/json")],
        serde_json::to_vec(&body).unwrap(),
    )
}

impl GatedUpstream {
    /// Answers with `status` once released; starts closed.
    async fn spawn(status: u16) -> Self {
        let state = GateState {
            arrived: Arc::new(AtomicUsize::new(0)),
            gate: Arc::new(Semaphore::new(0)),
            status,
        };
        let app = axum::Router::new()
            .route("/v1/messages", post(gated))
            .with_state(state.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });
        Self {
            base_url,
            arrived: state.arrived,
            gate: state.gate,
        }
    }

    fn arrived(&self) -> usize {
        self.arrived.load(Ordering::SeqCst)
    }

    fn release(&self, requests: usize) {
        self.gate.add_permits(requests);
    }
}

// ── Response cache ────────────────────────────────────────────────────────────

/// Plausible wrong impl defeated: a cache that is wired but never hits (key
/// mismatch), one that shares entries across API keys, or one that still pays for
/// the upstream call on a hit.
#[tokio::test]
async fn an_identical_deterministic_request_is_replayed_without_calling_the_upstream() {
    let upstream = FakeUpstream::spawn(FakeUpstreamBehavior::AnthropicOk {
        content: "pong".into(),
    })
    .await;
    let p = pipeline(&upstream.base_url, 4, cache_only());

    let first = send(Arc::clone(&p), "key-1", ask("ping")).await;
    assert_eq!(first.status, 200);
    assert_eq!(first.header(CACHE_HEADER), Some("miss"));

    let second = send(Arc::clone(&p), "key-1", ask("ping")).await;
    assert_eq!(second.status, 200);
    assert_eq!(second.header(CACHE_HEADER), Some("hit"));
    assert_eq!(
        second.body, first.body,
        "a replay is the stored body, byte for byte"
    );
    assert_eq!(
        upstream.call_count(),
        1,
        "the hit never reached the upstream"
    );

    let other_key = send(Arc::clone(&p), "key-2", ask("ping")).await;
    assert_eq!(
        other_key.header(CACHE_HEADER),
        Some("miss"),
        "another key never reads it"
    );
    assert_eq!(upstream.call_count(), 2);
}

/// Plausible wrong impl defeated: replaying sampled, tool, multi-turn or streaming
/// traffic. The second-turn case is the old helper's blind spot: it only bypassed
/// a conversation with MORE than one assistant turn, so `[user, assistant, user]`
/// was cached.
#[tokio::test]
async fn sampled_tool_multi_turn_and_streaming_requests_are_never_cached() {
    let upstream = FakeUpstream::spawn(FakeUpstreamBehavior::AnthropicOk {
        content: "pong".into(),
    })
    .await;
    let p = pipeline(&upstream.base_url, 4, both());
    let tools = |mut body: Value| {
        body["tools"] = json!([{"name": "read", "input_schema": {"type": "object"}}]);
        body
    };
    let sampled = |mut body: Value| {
        body["temperature"] = json!(0.7);
        body
    };
    let unset = |mut body: Value| {
        body.as_object_mut().unwrap().remove("temperature");
        body
    };
    let second_turn = |mut body: Value| {
        body["messages"] = json!([
            {"role": "user", "content": "first question"},
            {"role": "assistant", "content": "first answer"},
            {"role": "user", "content": "second question"}
        ]);
        body
    };
    let requests: Vec<(&str, Value)> = vec![
        ("tools", tools(ask("one"))),
        ("sampled", sampled(ask("two"))),
        ("unset temperature", unset(ask("three"))),
        ("second turn", second_turn(ask("four"))),
    ];
    let mut expected_calls = 0;
    for (what, body) in requests {
        for _ in 0..2 {
            let reply = send(Arc::clone(&p), "key-1", body.clone()).await;
            expected_calls += 1;
            assert_eq!(reply.status, 200, "{what}");
            assert_eq!(reply.header(CACHE_HEADER), None, "{what}");
            assert_eq!(reply.header(DEDUP_HEADER), None, "{what}");
        }
        assert_eq!(
            upstream.call_count(),
            expected_calls,
            "{what} went upstream both times"
        );
    }

    let sse = FakeUpstream::spawn(FakeUpstreamBehavior::AnthropicStreamOk {
        content: "streamed".into(),
    })
    .await;
    let p = pipeline(&sse.base_url, 4, both());
    let mut streaming = ask("stream me");
    streaming["stream"] = json!(true);
    for _ in 0..2 {
        let reply = send(Arc::clone(&p), "key-1", streaming.clone()).await;
        assert_eq!(reply.header("content-type"), Some("text/event-stream"));
        assert_eq!(reply.header(CACHE_HEADER), None);
    }
    assert_eq!(sse.call_count(), 2, "a stream is never replayed");
}

/// Plausible wrong impl refuted: a model listed in `unset_temperature_models` whose
/// requests are still never replayed; a list that also admits a sampled request or a
/// model it does not name; or a gateway that qualifies the request by sending
/// `temperature: 0` upstream, which Claude 5.x answers with a 400.
#[tokio::test]
async fn a_listed_model_without_a_temperature_is_replayed_and_a_sampled_request_is_not() {
    const UNLISTED: &str = "claude-3-5-sonnet-20241022";
    let upstream = FakeUpstream::spawn(FakeUpstreamBehavior::AnthropicOk {
        content: "pong".into(),
    })
    .await;
    let mut config = cache_only();
    config.response_cache.unset_temperature_models = vec!["claude-3-5-haiku-*".into()];
    let p = pipeline(&upstream.base_url, 4, config);
    let unset = |mut body: Value| {
        body.as_object_mut().unwrap().remove("temperature");
        body
    };

    let first = send(Arc::clone(&p), "key-1", unset(ask("ping"))).await;
    assert_eq!(first.status, 200);
    assert_eq!(first.header(CACHE_HEADER), Some("miss"));
    let second = send(Arc::clone(&p), "key-1", unset(ask("ping"))).await;
    assert_eq!(second.header(CACHE_HEADER), Some("hit"));
    assert_eq!(
        second.body, first.body,
        "a replay is the stored body, byte for byte"
    );
    assert_eq!(
        upstream.call_count(),
        1,
        "the hit never reached the upstream"
    );
    assert!(
        upstream.bodies()[0].get("temperature").is_none(),
        "the gateway sent no temperature the client did not set"
    );

    // Sampled traffic to the same model is never replayed, however often it repeats.
    let mut sampled = ask("ping");
    sampled["temperature"] = json!(0.7);
    for _ in 0..2 {
        let reply = send(Arc::clone(&p), "key-1", sampled.clone()).await;
        assert_eq!(reply.status, 200);
        assert_eq!(reply.header(CACHE_HEADER), None);
    }
    assert_eq!(upstream.call_count(), 3);

    // A model the list does not name keeps the old rule: no temperature, no replay.
    let mut unlisted = unset(ask("ping"));
    unlisted["model"] = json!(UNLISTED);
    for _ in 0..2 {
        let reply = send_with(Arc::clone(&p), "key-1", unlisted.clone(), |e| {
            e.model_requested = UNLISTED.into();
        })
        .await;
        assert_eq!(reply.status, 200);
        assert_eq!(reply.header(CACHE_HEADER), None);
    }
    assert_eq!(upstream.call_count(), 5);
}

/// Plausible wrong impl defeated: honouring a client's own opt-out only for the
/// cache lookup but not for the store (or not at all).
#[tokio::test]
async fn a_bypass_request_neither_reads_nor_writes_the_cache() {
    let upstream = FakeUpstream::spawn(FakeUpstreamBehavior::AnthropicOk {
        content: "pong".into(),
    })
    .await;
    let p = pipeline(&upstream.base_url, 4, both());
    for _ in 0..2 {
        let reply = send_with(Arc::clone(&p), "key-1", ask("ping"), |e| {
            e.cache_bypass = true;
        })
        .await;
        assert_eq!(reply.header(CACHE_HEADER), None);
    }
    assert_eq!(upstream.call_count(), 2);
    let later = send(Arc::clone(&p), "key-1", ask("ping")).await;
    assert_eq!(
        later.header(CACHE_HEADER),
        Some("miss"),
        "the bypassed answers were never stored"
    );
}

/// Plausible wrong impl defeated: serving a hit only after taking the connection
/// slot (the old order). With the connection's only slot held by another request,
/// that answers 502 instead of the cached reply.
#[tokio::test]
async fn a_cache_hit_needs_no_connection_slot() {
    let upstream = GatedUpstream::spawn(200).await;
    let p = pipeline(&upstream.base_url, 1, cache_only());

    upstream.release(1);
    let stored = send(Arc::clone(&p), "key-1", ask("ping")).await;
    assert_eq!(stored.header(CACHE_HEADER), Some("miss"));

    // A different request now occupies the single slot and stays in flight.
    let busy = tokio::spawn(send(Arc::clone(&p), "key-1", ask("something else")));
    wait_until(|| upstream.arrived() == 2).await;

    let hit = send(Arc::clone(&p), "key-1", ask("ping")).await;
    assert_eq!(hit.status, 200, "the hit is served while the slot is busy");
    assert_eq!(hit.header(CACHE_HEADER), Some("hit"));
    assert_eq!(hit.body, stored.body);
    assert_eq!(upstream.arrived(), 2, "no upstream call for the hit");

    upstream.release(1);
    assert_eq!(busy.await.unwrap().status, 200);
}

// ── Dedup ─────────────────────────────────────────────────────────────────────

/// Plausible wrong impl defeated: dedup that still sends every request upstream,
/// that needs the cache, or whose followers take a connection slot (with one slot
/// the follower would be refused while the leader holds it).
#[tokio::test]
async fn concurrent_identical_requests_share_one_upstream_call_and_one_slot() {
    let upstream = GatedUpstream::spawn(200).await;
    let p = pipeline(&upstream.base_url, 1, dedup_only());
    let table = Arc::clone(p.efficiency.snapshot().dedup.as_ref().expect("dedup on"));

    let leader = tokio::spawn(send(Arc::clone(&p), "key-1", ask("ping")));
    wait_until(|| upstream.arrived() == 1).await;
    let follower = tokio::spawn(send(Arc::clone(&p), "key-1", ask("ping")));
    wait_until(|| table.follower_count() == 1).await;

    upstream.release(1);
    let (leader, follower) = (leader.await.unwrap(), follower.await.unwrap());
    assert_eq!((leader.status, follower.status), (200, 200));
    assert_eq!(
        follower.body, leader.body,
        "the follower gets the leader's response"
    );
    assert_eq!(upstream.arrived(), 1, "one upstream call served both");
    assert_eq!(leader.header(DEDUP_HEADER), Some("leader"));
    assert_eq!(follower.header(DEDUP_HEADER), Some("follower"));
    assert_eq!(table.in_flight_count(), 0);
}

/// Plausible wrong impl defeated: a leader whose cancellation strands its
/// followers (they would wait for a result that never comes).
#[tokio::test]
async fn a_cancelled_leader_does_not_strand_its_followers() {
    let upstream = GatedUpstream::spawn(200).await;
    let p = pipeline(&upstream.base_url, 4, dedup_only());
    let table = Arc::clone(p.efficiency.snapshot().dedup.as_ref().expect("dedup on"));

    let leader = tokio::spawn(send(Arc::clone(&p), "key-1", ask("ping")));
    wait_until(|| upstream.arrived() == 1).await;
    let follower = tokio::spawn(send(Arc::clone(&p), "key-1", ask("ping")));
    wait_until(|| table.follower_count() == 1).await;

    leader.abort(); // the leader's client hangs up mid-flight
    assert!(leader.await.unwrap_err().is_cancelled());

    wait_until(|| upstream.arrived() == 2).await;
    upstream.release(2);
    let follower = follower.await.unwrap();
    assert_eq!(
        follower.status, 200,
        "the follower took over and was answered"
    );
    assert_eq!(follower.header(DEDUP_HEADER), Some("leader"));
    assert_eq!(table.in_flight_count(), 0);
}

/// Plausible wrong impl defeated: every follower repeating a call the upstream
/// already rejected as invalid, or being answered with a success body for it.
#[tokio::test]
async fn followers_get_the_leaders_rejection_not_a_repeat_call_or_a_false_success() {
    let upstream = GatedUpstream::spawn(400).await;
    let p = pipeline(&upstream.base_url, 4, dedup_only());
    let table = Arc::clone(p.efficiency.snapshot().dedup.as_ref().expect("dedup on"));

    let leader = tokio::spawn(send(Arc::clone(&p), "key-1", ask("ping")));
    wait_until(|| upstream.arrived() == 1).await;
    let follower = tokio::spawn(send(Arc::clone(&p), "key-1", ask("ping")));
    wait_until(|| table.follower_count() == 1).await;

    upstream.release(1);
    let (leader, follower) = (leader.await.unwrap(), follower.await.unwrap());
    assert_eq!(leader.status, 400);
    assert_eq!(
        follower.status, 400,
        "the follower fails exactly as the leader did"
    );
    assert_eq!(follower.body, leader.body);
    assert_eq!(upstream.arrived(), 1, "the rejected call was not repeated");
}

// ── Compression profiles ──────────────────────────────────────────────────────

fn profile(name: &'static str) -> impl FnOnce(&mut RequestEnvelope) {
    move |envelope| envelope.compression_override = Some(name.into())
}

/// Plausible wrong impl defeated: an unknown `X-VKDG-Compression` id quietly
/// replaced by whatever compression is installed (the old behaviour), so a client
/// that asked for `caveman` received another profile's edits without being told.
#[tokio::test]
async fn an_unsupported_compression_profile_is_refused_not_silently_replaced() {
    let upstream = FakeUpstream::spawn(FakeUpstreamBehavior::AnthropicOk {
        content: "pong".into(),
    })
    .await;
    let p = pipeline(&upstream.base_url, 4, EfficiencyConfig::default());

    for unsupported in ["caveman", "stacked", "no-such-profile"] {
        let reply = send_with(Arc::clone(&p), "key-1", ask("ping"), profile(unsupported)).await;
        assert_eq!(reply.status, 400, "{unsupported} must be refused");
        assert!(
            String::from_utf8_lossy(&reply.body).contains("profile"),
            "the error names what is wrong: {}",
            String::from_utf8_lossy(&reply.body)
        );
    }
    assert_eq!(
        upstream.call_count(),
        0,
        "a refused request never reaches a provider"
    );

    for supported in ["none", "auto", "rtk"] {
        let reply = send_with(Arc::clone(&p), "key-1", ask("ping"), profile(supported)).await;
        assert_eq!(reply.status, 200, "{supported} is a supported profile");
    }
    assert_eq!(upstream.call_count(), 3);
}

/// Plausible wrong impl defeated: a lossy profile (it drops or rewrites the
/// client's own history) that a request header can switch on although the
/// administrator never enabled it.
#[tokio::test]
async fn a_lossy_profile_the_admin_did_not_enable_cannot_be_switched_on_by_a_header() {
    let upstream = FakeUpstream::spawn(FakeUpstreamBehavior::AnthropicOk {
        content: "pong".into(),
    })
    .await;

    let off = pipeline(&upstream.base_url, 4, EfficiencyConfig::default());
    for lossy in ["truncate", "summarize"] {
        let reply = send_with(Arc::clone(&off), "key-1", ask("ping"), profile(lossy)).await;
        assert_eq!(
            reply.status, 400,
            "{lossy} is off until an administrator enables it"
        );
    }
    assert_eq!(upstream.call_count(), 0);

    // The administrator enables truncation, and only truncation.
    let mut config = EfficiencyConfig::default();
    config.compaction.enabled = true;
    config.compaction.strategy = CompactionStrategy::Truncate;
    let truncating = pipeline(&upstream.base_url, 4, config);
    let allowed = send_with(
        Arc::clone(&truncating),
        "key-1",
        ask("ping"),
        profile("truncate"),
    )
    .await;
    assert_eq!(allowed.status, 200);
    let refused = send_with(
        Arc::clone(&truncating),
        "key-1",
        ask("ping"),
        profile("summarize"),
    )
    .await;
    assert_eq!(
        refused.status, 400,
        "enabling one lossy strategy enables no other"
    );
    assert_eq!(upstream.call_count(), 1);
}
