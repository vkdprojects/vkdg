//! Prefix warm-up through the whole pipeline: routing, the connection slot, the credential, the
//! provider adapter and a real HTTP upstream that holds every response until the test lets it
//! go.
//!
//! The table's own rules (ordering, deadlines, cancellation, limits) and the prefix key are
//! unit-tested next to the code in `vkdg-http`. What only the assembled pipeline can show is
//! proved here, counted in requests that reach the upstream: forks of one prefix reach it one
//! at a time and the rest only after the first one is answered; waiting costs no connection
//! slot; the release is the start of the response, not its end; and requests that are not forks
//! of a large prefix, that must not be coupled to others, or that go to another kind of
//! provider are never held.

use std::convert::Infallible;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use bytes::Bytes;
use http_body::Frame;
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;
use vkdg_connections::{
    AuthKind, ConnectionCatalog, ConnectionConfig, CredentialManager, ProviderKind,
};
use vkdg_core::efficiency::EfficiencyConfig;
use vkdg_core::pipeline::PipelineCtx;
use vkdg_core::{ApiType, ClientId, ConnectionId, RequestEnvelope, RequestId, TenantId};
use vkdg_http::efficiency::EfficiencyRuntime;
use vkdg_http::pipeline::run_conversation_pipeline;
use vkdg_http::pipeline::warmup::PrefixWarmup;
use vkdg_http::upstream::HttpClient;
use vkdg_http::{AdmissionGuard, PipelineState};
use vkdg_observe::DecisionRecordExporter;
use vkdg_provider_anthropic::AnthropicAdapter;
use vkdg_provider_openai::OpenAIAdapter;
use vkdg_provider_sdk::ProviderRegistry;
use vkdg_routing::{PluginHooks, RouteConfig, RouteId, Router, StrategyKind};

const MODEL: &str = "claude-3-5-haiku-20241022";
const ACCOUNT: &str = "acct";
/// Small enough that a few kilobytes of history count as a large shared prefix.
const MIN_TOKENS: u32 = 1_000;

// ── Harness ───────────────────────────────────────────────────────────────────

/// The warm-up on, with every other efficiency feature off.
fn warmup_on() -> EfficiencyConfig {
    let mut config = EfficiencyConfig::default();
    config.prefix_warmup.enabled = true;
    config.prefix_warmup.min_tokens = MIN_TOKENS;
    config
}

/// Which dialect the connection (and so the fake upstream's route) speaks.
#[derive(Clone, Copy)]
enum Wire {
    Anthropic,
    OpenAi,
}

/// A pipeline with one connection of 8 slots to `upstream`.
fn pipeline(upstream: &Upstream, wire: Wire, efficiency: EfficiencyConfig) -> Arc<PipelineState> {
    std::env::set_var("VKDG_SMOKE_KEY", "test-token");
    let id = ConnectionId(ACCOUNT.into());
    let base_url = upstream.base_url.clone();
    let provider = match wire {
        Wire::Anthropic => ProviderKind::AnthropicCompat { base_url },
        Wire::OpenAi => ProviderKind::Custom { base_url },
    };
    let config = ConnectionConfig {
        id: id.clone(),
        provider,
        auth: AuthKind::ApiKey {
            env_var: "VKDG_SMOKE_KEY".into(),
        },
        models: vec!["claude-*".into()],
        max_concurrent: 8,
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
    registry.register(Arc::new(OpenAIAdapter));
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

fn warmup_table(pipeline: &PipelineState) -> Arc<PrefixWarmup> {
    Arc::clone(
        pipeline
            .efficiency
            .snapshot()
            .warmup
            .as_ref()
            .expect("the warm-up is on"),
    )
}

/// Requests holding a slot of the connection right now.
fn in_flight(pipeline: &PipelineState) -> u32 {
    pipeline
        .catalog
        .in_flight()
        .get(&ConnectionId(ACCOUNT.into()))
        .copied()
        .unwrap_or(0)
}

/// What the client received.
#[derive(Debug)]
struct Reply {
    status: u16,
    body: Bytes,
}

async fn send(pipeline: Arc<PipelineState>, body: Value) -> Reply {
    send_with(pipeline, body, |_| {}).await
}

/// `send`, with `tweak` applied to the envelope (what the ingress would have set from headers).
async fn send_with(
    pipeline: Arc<PipelineState>,
    body: Value,
    tweak: impl FnOnce(&mut RequestEnvelope),
) -> Reply {
    let bytes = serde_json::to_vec(&body).expect("the body serializes");
    let (_, operation) =
        vkdg_ingress_anthropic::decode_request(&bytes).expect("the client body decodes");
    let mut envelope = RequestEnvelope {
        request_id: RequestId::new(),
        client_id: ClientId("key-1".into()),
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
        body: axum::body::to_bytes(body, usize::MAX)
            .await
            .expect("body reads"),
    }
}

fn spawn_send(pipeline: &Arc<PipelineState>, body: Value) -> JoinHandle<Reply> {
    tokio::spawn(send(Arc::clone(pipeline), body))
}

async fn statuses(tasks: Vec<JoinHandle<Reply>>) -> Vec<u16> {
    let mut statuses = Vec::new();
    for task in tasks {
        statuses.push(task.await.expect("the request task ends").status);
    }
    statuses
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

// ── Requests ──────────────────────────────────────────────────────────────────

/// About 2100 estimated tokens of text, unique to `tag`.
fn big(tag: &str) -> String {
    format!("{tag}: {}", "lorem ipsum ".repeat(700))
}

/// A request whose history is a large document named `prefix` and whose final turn is
/// `question`: one fork among several that share the document.
fn fork(prefix: &str, question: &str) -> Value {
    json!({
        "model": MODEL,
        "max_tokens": 32,
        "messages": [
            {"role": "user", "content": big(prefix)},
            {"role": "assistant", "content": "noted"},
            {"role": "user", "content": question}
        ]
    })
}

/// A fork whose shared history is tiny: the document is not part of it.
fn small_fork(question: &str) -> Value {
    json!({
        "model": MODEL,
        "max_tokens": 32,
        "messages": [
            {"role": "user", "content": "hello"},
            {"role": "assistant", "content": "noted"},
            {"role": "user", "content": question}
        ]
    })
}

fn streaming(mut body: Value) -> Value {
    body["stream"] = json!(true);
    body
}

// ── Fake upstream ─────────────────────────────────────────────────────────────

/// An upstream that counts every request that reaches it and holds each one, status line and
/// headers included, until the test lets it start its answer. Serves the Anthropic and the
/// `OpenAI` Chat route.
struct Upstream {
    base_url: String,
    shared: Arc<Shared>,
}

struct Shared {
    /// Requests that reached the upstream, answered or not.
    arrived: AtomicUsize,
    /// A request starts its answer by taking a permit from here.
    gate: Semaphore,
    /// A streamed answer, after its first event, finishes by taking a permit from here.
    tail: Arc<Semaphore>,
    status: u16,
    /// The text of each request's last message, in arrival order.
    asked: parking_lot::Mutex<Vec<String>>,
}

impl Upstream {
    /// Answers every request with `status` once it is let go; starts closed.
    async fn spawn(status: u16) -> Self {
        let shared = Arc::new(Shared {
            arrived: AtomicUsize::new(0),
            gate: Semaphore::new(0),
            tail: Arc::new(Semaphore::new(0)),
            status,
            asked: parking_lot::Mutex::new(Vec::new()),
        });
        let app = axum::Router::new()
            .route("/v1/messages", post(anthropic_messages))
            .route("/v1/chat/completions", post(openai_completions))
            .with_state(Arc::clone(&shared));
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let base_url = format!("http://{}", listener.local_addr().expect("address"));
        tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });
        Self { base_url, shared }
    }

    fn arrived(&self) -> usize {
        self.shared.arrived.load(Ordering::SeqCst)
    }

    /// Lets `n` held requests start their answer.
    fn answer(&self, n: usize) {
        self.shared.gate.add_permits(n);
    }

    /// Lets `n` streamed answers, whose first event is out, finish.
    fn finish_streams(&self, n: usize) {
        self.shared.tail.add_permits(n);
    }

    /// The text of the last message of every request that arrived, oldest first.
    fn asked(&self) -> Vec<String> {
        self.shared.asked.lock().clone()
    }
}

/// What every route does first: note the request, count it, and hold it.
async fn hold(shared: &Shared, body: &[u8]) -> Value {
    let request: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    shared.asked.lock().push(last_text(&request));
    shared.arrived.fetch_add(1, Ordering::SeqCst);
    shared
        .gate
        .acquire()
        .await
        .expect("the gate stays open")
        .forget();
    request
}

async fn anthropic_messages(State(shared): State<Arc<Shared>>, body: Bytes) -> Response {
    let request = hold(&shared, &body).await;
    if shared.status != 200 {
        return json_response(
            shared.status,
            &json!({
                "type": "error",
                "error": {"type": "invalid_request_error", "message": "bad request"}
            }),
        );
    }
    if request["stream"] == true {
        return Response::builder()
            .status(200)
            .header("content-type", "text/event-stream")
            .header("cache-control", "no-cache")
            .body(Body::new(HeldStream::new(&shared.tail)))
            .expect("the streamed response builds");
    }
    json_response(
        200,
        &json!({
            "id": "msg_held", "type": "message", "role": "assistant", "model": MODEL,
            "content": [{"type": "text", "text": "held answer"}],
            "stop_reason": "end_turn", "stop_sequence": null,
            "usage": {"input_tokens": 3, "output_tokens": 4}
        }),
    )
}

async fn openai_completions(State(shared): State<Arc<Shared>>, body: Bytes) -> Response {
    hold(&shared, &body).await;
    json_response(
        200,
        &json!({
            "id": "chatcmpl-held", "object": "chat.completion", "model": MODEL,
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "held answer"},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 3, "completion_tokens": 4, "total_tokens": 7}
        }),
    )
}

fn json_response(status: u16, body: &Value) -> Response {
    (
        http::StatusCode::from_u16(status).expect("a valid status"),
        [("content-type", "application/json")],
        serde_json::to_vec(body).expect("the body serializes"),
    )
        .into_response()
}

/// The text of the last message of an Anthropic or `OpenAI` request body.
fn last_text(request: &Value) -> String {
    let Some(content) = request["messages"]
        .as_array()
        .and_then(|messages| messages.last())
        .map(|message| &message["content"])
    else {
        return String::new();
    };
    match content {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|block| block["text"].as_str())
            .collect(),
        _ => String::new(),
    }
}

fn sse(kind: &str, data: &Value) -> String {
    format!("event: {kind}\ndata: {data}\n\n")
}

/// A streamed Anthropic answer that sends its first event at once and the rest only when the
/// test lets streams finish: the response has started, and has not ended.
struct HeldStream {
    first: Option<Bytes>,
    rest: Option<Bytes>,
    tail: Arc<Semaphore>,
    waiting: Option<Pin<Box<dyn Future<Output = ()> + Send>>>,
}

impl HeldStream {
    fn new(tail: &Arc<Semaphore>) -> Self {
        let first = sse(
            "message_start",
            &json!({
                "type": "message_start",
                "message": {
                    "id": "msg_held", "type": "message", "role": "assistant", "content": [],
                    "model": MODEL, "stop_reason": null,
                    "usage": {"input_tokens": 3, "output_tokens": 0}
                }
            }),
        );
        let rest = [
            sse(
                "content_block_start",
                &json!({
                    "type": "content_block_start", "index": 0,
                    "content_block": {"type": "text", "text": ""}
                }),
            ),
            sse(
                "content_block_delta",
                &json!({
                    "type": "content_block_delta", "index": 0,
                    "delta": {"type": "text_delta", "text": "held answer"}
                }),
            ),
            sse(
                "content_block_stop",
                &json!({"type": "content_block_stop", "index": 0}),
            ),
            sse(
                "message_delta",
                &json!({
                    "type": "message_delta",
                    "delta": {"stop_reason": "end_turn", "stop_sequence": null},
                    "usage": {"output_tokens": 4}
                }),
            ),
            sse("message_stop", &json!({"type": "message_stop"})),
        ]
        .concat();
        Self {
            first: Some(Bytes::from(first)),
            rest: Some(Bytes::from(rest)),
            tail: Arc::clone(tail),
            waiting: None,
        }
    }
}

impl http_body::Body for HeldStream {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        if let Some(first) = self.first.take() {
            return Poll::Ready(Some(Ok(Frame::data(first))));
        }
        if self.rest.is_none() {
            return Poll::Ready(None);
        }
        if self.waiting.is_none() {
            let tail = Arc::clone(&self.tail);
            self.waiting = Some(Box::pin(async move {
                tail.acquire()
                    .await
                    .expect("the tail gate stays open")
                    .forget();
            }));
        }
        let Some(waiting) = self.waiting.as_mut() else {
            return Poll::Pending;
        };
        match waiting.as_mut().poll(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(()) => {
                self.waiting = None;
                Poll::Ready(self.rest.take().map(|rest| Ok(Frame::data(rest))))
            }
        }
    }
}

// ── The gate ──────────────────────────────────────────────────────────────────

/// Plausible wrong impl refuted: a gate that is wired but lets every fork through at once
/// (no wait); one that releases the forks one by one (each becoming the next leader) instead
/// of together; one that waits after the connection slot is taken, so waiting forks would each
/// hold a slot; and one that holds a fork past the leader's answer.
#[tokio::test]
async fn parallel_forks_send_one_request_first_and_the_rest_together_after_its_answer() {
    let upstream = Upstream::spawn(200).await;
    let p = pipeline(&upstream, Wire::Anthropic, warmup_on());
    let table = warmup_table(&p);

    let leader = spawn_send(&p, fork("doc", "question 0"));
    wait_until(|| upstream.arrived() == 1).await;
    let followers: Vec<_> = (1..=3)
        .map(|n| spawn_send(&p, fork("doc", &format!("question {n}"))))
        .collect();
    wait_until(|| table.follower_count() == 3).await;

    assert_eq!(
        upstream.arrived(),
        1,
        "the forks wait for the first request's answer before they are sent"
    );
    assert_eq!(
        in_flight(&p),
        1,
        "a waiting fork holds no connection slot; only the first request does"
    );

    upstream.answer(1); // the first request's response starts
    wait_until(|| upstream.arrived() == 4).await;
    assert_eq!(
        table.follower_count(),
        0,
        "all three forks were sent together, none of them answered yet"
    );
    assert_eq!(table.in_flight_count(), 0, "the prefix is free again");

    upstream.answer(3);
    let mut all = vec![leader];
    all.extend(followers);
    assert_eq!(statuses(all).await, [200, 200, 200, 200]);

    let mut asked = upstream.asked();
    assert_eq!(asked[0], "question 0", "the first to arrive went first");
    asked.sort();
    assert_eq!(
        asked,
        ["question 0", "question 1", "question 2", "question 3"]
    );
}

/// Plausible wrong impl refuted: holding the guard until the leader's whole response has been
/// read (the end of a stream) instead of until it starts. Agent turns stream for minutes, so
/// the forks would wait out their deadline for an entry that has been readable since the first
/// event.
#[tokio::test]
async fn forks_are_released_when_the_first_response_starts_not_when_it_ends() {
    let upstream = Upstream::spawn(200).await;
    let p = pipeline(&upstream, Wire::Anthropic, warmup_on());
    let table = warmup_table(&p);

    let leader = spawn_send(&p, streaming(fork("doc", "question 0")));
    wait_until(|| upstream.arrived() == 1).await;
    let followers: Vec<_> = (1..=2)
        .map(|n| spawn_send(&p, streaming(fork("doc", &format!("question {n}")))))
        .collect();
    wait_until(|| table.follower_count() == 2).await;

    upstream.answer(1); // the first request's status line, headers and first event go out
    wait_until(|| upstream.arrived() == 3).await;
    assert!(
        !leader.is_finished(),
        "the first stream is still open, yet the forks were released"
    );

    upstream.answer(2);
    upstream.finish_streams(3);
    let mut all = vec![leader];
    all.extend(followers);
    for task in all {
        let reply = task.await.expect("the request task ends");
        assert_eq!(reply.status, 200);
        assert!(
            String::from_utf8_lossy(&reply.body).contains("held answer"),
            "the stream is delivered whole"
        );
    }
}

/// Plausible wrong impl refuted: a leader that fails (the provider rejects it) stranding its
/// followers, or sharing its rejection with them as dedup does: a rejected prefix cached
/// nothing, so each follower must make its own call.
#[tokio::test]
async fn a_rejected_first_request_releases_the_forks_to_make_their_own_calls() {
    let upstream = Upstream::spawn(400).await;
    let p = pipeline(&upstream, Wire::Anthropic, warmup_on());
    let table = warmup_table(&p);

    let leader = spawn_send(&p, fork("doc", "question 0"));
    wait_until(|| upstream.arrived() == 1).await;
    let followers: Vec<_> = (1..=2)
        .map(|n| spawn_send(&p, fork("doc", &format!("question {n}"))))
        .collect();
    wait_until(|| table.follower_count() == 2).await;

    upstream.answer(1); // the rejection
    wait_until(|| upstream.arrived() == 3).await;
    upstream.answer(2);
    let mut all = vec![leader];
    all.extend(followers);
    assert_eq!(
        statuses(all).await,
        [400, 400, 400],
        "every fork made its own call and got its own answer"
    );
    assert_eq!(table.in_flight_count(), 0);
}

/// Plausible wrong impl refuted: releasing followers only on the normal path, so a client that
/// hangs up on the first request mid-flight strands every fork behind it.
#[tokio::test]
async fn a_cancelled_first_request_releases_the_forks() {
    let upstream = Upstream::spawn(200).await;
    let p = pipeline(&upstream, Wire::Anthropic, warmup_on());
    let table = warmup_table(&p);

    let leader = spawn_send(&p, fork("doc", "question 0"));
    wait_until(|| upstream.arrived() == 1).await;
    let followers: Vec<_> = (1..=2)
        .map(|n| spawn_send(&p, fork("doc", &format!("question {n}"))))
        .collect();
    wait_until(|| table.follower_count() == 2).await;

    leader.abort(); // the first request's client hangs up before any answer
    assert!(leader.await.expect_err("it was aborted").is_cancelled());
    wait_until(|| upstream.arrived() == 3).await;
    assert_eq!(table.in_flight_count(), 0);

    upstream.answer(10); // generous: the cancelled call may still be queued at the upstream
    assert_eq!(statuses(followers).await, [200, 200]);
}

/// Plausible wrong impl refuted: an unbounded wait. With the first request never answered, a
/// fork must give up at `max_wait_ms` and be sent anyway.
#[tokio::test]
async fn a_fork_gives_up_at_max_wait_and_is_sent_anyway() {
    let mut config = warmup_on();
    config.prefix_warmup.max_wait_ms = 100;
    let upstream = Upstream::spawn(200).await;
    let p = pipeline(&upstream, Wire::Anthropic, config);

    let leader = spawn_send(&p, fork("doc", "question 0"));
    wait_until(|| upstream.arrived() == 1).await;
    let started = Instant::now();
    let follower = spawn_send(&p, fork("doc", "question 1"));
    wait_until(|| upstream.arrived() == 2).await;

    assert!(
        started.elapsed() >= Duration::from_millis(100),
        "the fork was sent after {:?}, before its 100ms budget",
        started.elapsed()
    );
    assert!(
        !leader.is_finished(),
        "the first request was still unanswered when the fork went"
    );

    upstream.answer(2);
    assert_eq!(statuses(vec![leader, follower]).await, [200, 200]);
}

// ── Who is never held ─────────────────────────────────────────────────────────

/// Sends `bodies` at once to an upstream that answers none of them, checks that every one
/// reaches the upstream (none was held back), then lets them all be answered.
async fn assert_nobody_is_held(efficiency: EfficiencyConfig, bodies: Vec<Value>) {
    let upstream = Upstream::spawn(200).await;
    let p = pipeline(&upstream, Wire::Anthropic, efficiency);
    let tasks: Vec<_> = bodies
        .iter()
        .map(|body| spawn_send(&p, body.clone()))
        .collect();
    wait_until(|| upstream.arrived() == bodies.len()).await;
    upstream.answer(bodies.len());
    assert!(statuses(tasks).await.iter().all(|status| *status == 200));
}

/// Plausible wrong impl refuted: a gate that runs even when `efficiency.prefix_warmup` is off
/// (the default), changing the traffic of every deployment that never asked for it.
#[tokio::test]
async fn a_disabled_warmup_holds_nobody() {
    let forks = (0..3)
        .map(|n| fork("doc", &format!("question {n}")))
        .collect();
    assert_nobody_is_held(EfficiencyConfig::default(), forks).await;
}

/// Plausible wrong impl refuted: a key that is too coarse (model and system only), so unrelated
/// conversations on one account would wait for each other.
#[tokio::test]
async fn requests_with_different_large_prefixes_are_not_held() {
    let bodies = ["doc-a", "doc-b", "doc-c"]
        .iter()
        .map(|prefix| fork(prefix, "the same question"))
        .collect();
    assert_nobody_is_held(warmup_on(), bodies).await;
}

/// Plausible wrong impl refuted: holding small prompts (a wait that saves nothing), or sizing
/// the whole request so that a large final turn on a tiny shared history is held for nothing.
#[tokio::test]
async fn small_prompts_and_a_large_last_turn_on_a_small_prefix_are_not_held() {
    let bodies = vec![
        small_fork("question 0"),
        small_fork("question 1"),
        small_fork(&big("a large final turn")),
        small_fork(&big("another large final turn")),
    ];
    assert_nobody_is_held(warmup_on(), bodies).await;
}

/// Plausible wrong impl refuted: coupling a no-store request to others (waiting for them or
/// being waited for), which the no-store contract forbids.
#[tokio::test]
async fn a_no_store_request_is_never_held() {
    let upstream = Upstream::spawn(200).await;
    let p = pipeline(&upstream, Wire::Anthropic, warmup_on());
    let table = warmup_table(&p);

    let leader = spawn_send(&p, fork("doc", "question 0"));
    wait_until(|| upstream.arrived() == 1).await;
    let no_store = tokio::spawn(send_with(
        Arc::clone(&p),
        fork("doc", "question 1"),
        |envelope| envelope.content_storage_bypass = true,
    ));
    wait_until(|| upstream.arrived() == 2).await;
    assert_eq!(
        table.follower_count(),
        0,
        "the no-store request went without waiting for the first one"
    );

    upstream.answer(2);
    assert_eq!(statuses(vec![leader, no_store]).await, [200, 200]);
}

/// Plausible wrong impl refuted: gating every conversation whatever the provider, which would
/// delay requests to providers whose cache this gate knows nothing about.
#[tokio::test]
async fn a_provider_that_does_not_speak_anthropic_is_never_held() {
    let upstream = Upstream::spawn(200).await;
    let p = pipeline(&upstream, Wire::OpenAi, warmup_on());
    let tasks: Vec<_> = (0..3)
        .map(|n| spawn_send(&p, fork("doc", &format!("question {n}"))))
        .collect();
    wait_until(|| upstream.arrived() == 3).await;
    upstream.answer(3);
    assert_eq!(statuses(tasks).await, [200, 200, 200]);
}
