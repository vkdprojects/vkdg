//! Behavior of the efficiency runtime and of the cache/dedup gate.
//!
//! The gate is exercised the way the pipeline drives it (`enter`, then `complete`
//! or `settle`) against real in-memory SQLite and the real dedup table; fake
//! backends appear only where a test needs a backend that fails or hangs.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::body::Body;
use axum::response::Response;
use bytes::Bytes;
use serde_json::json;
use vkdg_cache::{CacheBackend, CacheEntry, CacheResult};
use vkdg_core::efficiency::{CacheOutcome, DedupOutcome, DeliverySource, EfficiencyConfig};
use vkdg_core::pipeline::PipelineCtx;
use vkdg_core::{ApiType, ClientId, RequestEnvelope, RequestId, TenantId, VkdgError};
use vkdg_operations::{
    ContentBlock, ConversationRequest, ImageData, Message, MessageContent, Operation, Role,
    ServerTool, ThinkingRequest, Tool, ToolChoice,
};

use super::*;

// ── Fixtures ──────────────────────────────────────────────────────────────────

fn cache_on() -> EfficiencyConfig {
    let mut config = EfficiencyConfig::default();
    config.response_cache.enabled = true;
    config
}

fn dedup_on() -> EfficiencyConfig {
    let mut config = EfficiencyConfig::default();
    config.dedup.enabled = true;
    config
}

fn both_on() -> EfficiencyConfig {
    let mut config = cache_on();
    config.dedup.enabled = true;
    config
}

fn snapshot(config: EfficiencyConfig) -> Arc<EfficiencySnapshot> {
    EfficiencyRuntime::new(config)
        .expect("a valid config")
        .snapshot()
}

/// A snapshot over `cache`, for tests that need a backend of their own.
fn snapshot_over(
    config: EfficiencyConfig,
    cache: Arc<dyn CacheBackend>,
) -> Arc<EfficiencySnapshot> {
    Arc::new(EfficiencySnapshot {
        compression: Arc::new(CompressionRuntime::new(&config.compression)),
        summary: Arc::new(SummaryRuntime::new(&config.compaction.summary)),
        dedup: config.dedup.enabled.then(|| Arc::new(DedupTable::new())),
        cache: Some(cache),
        sqlite: None,
        warmup: None,
        config,
    })
}

fn ctx_for(client: &str, tenant: &str) -> PipelineCtx {
    PipelineCtx::new(RequestEnvelope {
        request_id: RequestId::new(),
        client_id: ClientId(client.into()),
        tenant_id: TenantId(tenant.into()),
        session_key: None,
        api_type: ApiType::AnthropicMessages,
        model_requested: "claude-haiku".into(),
        deadline: None,
        mode_pack_override: None,
        compression_override: None,
        cache_bypass: false,
        content_storage_bypass: false,
        include_think_tags: false,
        client_ip: None,
    })
}

fn request(text: &str) -> ConversationRequest {
    ConversationRequest {
        model: "claude-haiku".into(),
        messages: vec![Message {
            role: Role::User,
            content: MessageContent::Text(text.into()),
        }],
        temperature: Some(0.0),
        ..Default::default()
    }
}

fn operation(text: &str) -> Operation {
    Operation::Conversation(request(text))
}

/// `config` with `patterns` listed as models that take no temperature.
fn listing(mut config: EfficiencyConfig, patterns: &[&str]) -> EfficiencyConfig {
    config.response_cache.unset_temperature_models =
        patterns.iter().map(|&pattern| pattern.to_owned()).collect();
    config
}

/// A conversation to `model` that sets no temperature, as a client of a model that
/// rejects the parameter must send it.
fn unset_operation(model: &str, text: &str) -> Operation {
    let mut req = request(text);
    req.model = model.into();
    req.temperature = None;
    Operation::Conversation(req)
}

/// What the gate decides for `op` from key-1/tenant-a, with the flow and context it
/// leaves behind.
async fn gate_for(snap: &Arc<EfficiencySnapshot>, op: &Operation) -> (Flow, PipelineCtx, Gate) {
    let mut flow = Flow::default();
    let mut ctx = ctx_for("key-1", "tenant-a");
    let gate = flow.enter(&mut ctx, snap, op).await;
    (flow, ctx, gate)
}

fn message(stop: &str, content: &serde_json::Value) -> Bytes {
    Bytes::from(
        serde_json::to_vec(&json!({
            "id": "msg_1", "type": "message", "role": "assistant", "model": "claude-haiku",
            "content": content, "stop_reason": stop, "stop_sequence": null,
            "usage": {"input_tokens": 10, "output_tokens": 20}
        }))
        .expect("json"),
    )
}

fn reply(text: &str) -> Bytes {
    message("end_turn", &json!([{"type": "text", "text": text}]))
}

async fn body_of(response: Response) -> Bytes {
    axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body reads")
}

fn header(response: &Response, name: &str) -> Option<String> {
    response
        .headers()
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
}

fn plain_response() -> Response {
    Response::new(Body::empty())
}

/// Serves one miss end to end: the gate lets it through and the upstream's answer
/// is `answer`.
async fn store_reply(
    snap: &Arc<EfficiencySnapshot>,
    client: &str,
    tenant: &str,
    prompt: &str,
    answer: &str,
) {
    let mut flow = Flow::default();
    let mut ctx = ctx_for(client, tenant);
    assert!(matches!(
        flow.enter(&mut ctx, snap, &operation(prompt)).await,
        Gate::Proceed
    ));
    flow.complete(&mut ctx, 200, &reply(answer)).await;
    assert_eq!(ctx.optimization.cache, Some(CacheOutcome::Stored));
}

/// What a follower's request came to.
enum Followed {
    Answered(Response),
    Failed(VkdgError),
    RanUpstream,
}

/// Starts a follower for `operation("hi")` of key-1/tenant-a (the caller leads
/// that key) and returns once it is parked on the flight.
async fn park_follower(
    snap: &Arc<EfficiencySnapshot>,
) -> tokio::task::JoinHandle<(Followed, PipelineCtx)> {
    let table = Arc::clone(snap.dedup.as_ref().expect("dedup is on"));
    let handle = tokio::spawn({
        let snap = Arc::clone(snap);
        async move {
            let mut flow = Flow::default();
            let mut ctx = ctx_for("key-1", "tenant-a");
            let followed = match flow.enter(&mut ctx, &snap, &operation("hi")).await {
                Gate::Respond(response) => {
                    let mut result = Ok(response);
                    flow.settle(&ctx, &mut result);
                    Followed::Answered(result.expect("an answer"))
                }
                Gate::Fail(error) => Followed::Failed(error),
                Gate::Proceed => Followed::RanUpstream,
            };
            (followed, ctx)
        }
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        while table.follower_count() == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the follower parks on the flight");
    handle
}

/// A leader for `operation("hi")` of key-1/tenant-a, registered and still running.
async fn start_leader(snap: &Arc<EfficiencySnapshot>) -> (Flow, PipelineCtx) {
    let mut flow = Flow::default();
    let mut ctx = ctx_for("key-1", "tenant-a");
    assert!(matches!(
        flow.enter(&mut ctx, snap, &operation("hi")).await,
        Gate::Proceed
    ));
    assert_eq!(ctx.optimization.dedup, Some(DedupOutcome::Leader));
    (flow, ctx)
}

// ── Runtime: staged reload ────────────────────────────────────────────────────

#[test]
fn a_default_runtime_runs_nothing_and_opens_nothing() {
    let snap = EfficiencyRuntime::default().snapshot();
    assert!(snap.cache.is_none() && snap.dedup.is_none());
    assert_eq!(snap.config, EfficiencyConfig::default());
}

// Refutes a reload that is visible before it is complete: requests would run
// under a half-applied policy while the admin path is still persisting it.
#[test]
fn prepare_changes_nothing_until_install() {
    let rt = EfficiencyRuntime::default();
    let prepared = rt.prepare(both_on()).unwrap();
    assert!(rt.snapshot().cache.is_none(), "prepare alone is invisible");
    rt.install(Arc::clone(&prepared));
    assert!(Arc::ptr_eq(&rt.snapshot(), &prepared));
    assert!(rt.snapshot().cache.is_some() && rt.snapshot().dedup.is_some());
}

// Refutes an invalid reload replacing, or partly replacing, the live policy.
#[test]
fn an_invalid_config_is_rejected_and_the_live_snapshot_stays() {
    let rt = EfficiencyRuntime::new(both_on()).unwrap();
    let before = rt.snapshot();
    let mut bad = both_on();
    bad.response_cache.max_entries = 0;
    let err = rt.replace(bad).expect_err("zero entries is invalid");
    assert!(
        matches!(&err, VkdgError::ConfigInvalid { field, .. } if field == "efficiency"),
        "{err:?}"
    );
    assert!(Arc::ptr_eq(&rt.snapshot(), &before));
}

// Refutes a storage that cannot be opened being swapped in anyway: the live cache
// would vanish and every request would lose it.
#[test]
fn a_cache_that_cannot_open_keeps_the_live_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let rt = EfficiencyRuntime::new(cache_on()).unwrap();
    let before = rt.snapshot();
    let mut config = cache_on();
    // A directory is not a database file.
    config.response_cache.path = Some(dir.path().to_string_lossy().into_owned());
    let err = rt
        .replace(config)
        .expect_err("a directory cannot be opened");
    assert!(matches!(err, VkdgError::Internal(_)), "{err:?}");
    assert!(Arc::ptr_eq(&rt.snapshot(), &before));
}

// Refutes policy changing under a request that already started.
#[test]
fn a_request_in_flight_keeps_the_snapshot_it_started_with() {
    let rt = EfficiencyRuntime::default();
    let held = rt.snapshot();
    rt.replace(dedup_on()).unwrap();
    assert!(!held.config.dedup.enabled && held.dedup.is_none());
    assert!(rt.snapshot().config.dedup.enabled && rt.snapshot().dedup.is_some());
}

// Refutes a reload that rebuilds everything: flights in progress would be
// orphaned from their followers, and warm compression and summary state lost.
#[test]
fn a_reload_reuses_every_resource_whose_config_is_unchanged() {
    let rt = EfficiencyRuntime::new(both_on()).unwrap();
    let first = rt.snapshot();
    let mut ttl_only = both_on();
    ttl_only.response_cache.ttl_secs = 60;
    rt.replace(ttl_only).unwrap();
    let second = rt.snapshot();
    let table = |s: &EfficiencySnapshot| Arc::clone(s.dedup.as_ref().expect("dedup on"));
    assert!(Arc::ptr_eq(&table(&first), &table(&second)));
    assert!(Arc::ptr_eq(&first.compression, &second.compression));
    assert!(Arc::ptr_eq(&first.summary, &second.summary));

    let mut compression = both_on();
    compression.compression.min_chars = 600;
    rt.replace(compression).unwrap();
    let third = rt.snapshot();
    assert!(!Arc::ptr_eq(&second.compression, &third.compression));
    assert!(Arc::ptr_eq(&second.summary, &third.summary));

    // Dedup toggled off and on again still finds the same table.
    rt.replace(cache_on()).unwrap();
    assert!(rt.snapshot().dedup.is_none());
    rt.replace(both_on()).unwrap();
    assert!(Arc::ptr_eq(&table(&first), &table(&rt.snapshot())));
}

// Refutes a reload that drops cached answers, or one that ignores the new budget.
#[tokio::test]
async fn a_reload_keeps_cached_entries_and_applies_the_new_budget() {
    let rt = EfficiencyRuntime::new(cache_on()).unwrap();
    let old = rt.snapshot().cache.clone().unwrap();
    for key in ["k1", "k2", "k3"] {
        let entry = CacheEntry::exact("t", "m", "{}".into(), 60);
        old.store(key, entry).await.unwrap();
    }
    let mut smaller = cache_on();
    smaller.response_cache.max_entries = 2;
    rt.replace(smaller).unwrap();

    let new = rt.snapshot().cache.clone().unwrap();
    assert!(matches!(
        new.lookup("k1").await.unwrap(),
        CacheResult::Hit(_)
    ));
    new.store("k4", CacheEntry::exact("t", "m", "{}".into(), 60))
        .await
        .unwrap();
    assert!(matches!(new.lookup("k1").await.unwrap(), CacheResult::Miss));
    assert!(matches!(
        new.lookup("k4").await.unwrap(),
        CacheResult::Hit(_)
    ));
}

// Refutes reusing one storage for another path, and a persistent cache that does
// not survive a restart.
#[tokio::test]
async fn a_new_path_opens_fresh_storage_that_persists_across_restarts() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cache.db").to_string_lossy().into_owned();
    let rt = EfficiencyRuntime::new(cache_on()).unwrap();
    let memory = rt.snapshot().cache.clone().unwrap();
    memory
        .store("k1", CacheEntry::exact("t", "m", "{}".into(), 60))
        .await
        .unwrap();

    let mut persistent = cache_on();
    persistent.response_cache.path = Some(path);
    rt.replace(persistent.clone()).unwrap();
    let file = rt.snapshot().cache.clone().unwrap();
    assert!(matches!(
        file.lookup("k1").await.unwrap(),
        CacheResult::Miss
    ));
    file.store("k2", CacheEntry::exact("t", "m", "{}".into(), 60))
        .await
        .unwrap();
    drop((rt, file));

    let restarted = EfficiencyRuntime::new(persistent).unwrap();
    let cache = restarted.snapshot().cache.clone().unwrap();
    assert!(matches!(
        cache.lookup("k2").await.unwrap(),
        CacheResult::Hit(_)
    ));
}

// Refutes an invalidation that crosses tenants, one that reports success for a
// cache that is not running, and one that cannot clear everything.
#[tokio::test]
async fn invalidation_is_tenant_scoped_and_refused_while_the_cache_is_off() {
    let rt = EfficiencyRuntime::new(cache_on()).unwrap();
    let cache = rt.snapshot().cache.clone().unwrap();
    for (key, tenant) in [("a1", "tenant-a"), ("a2", "tenant-a"), ("b1", "tenant-b")] {
        let entry = CacheEntry::exact(tenant, "m", "{}".into(), 60);
        cache.store(key, entry).await.unwrap();
    }
    assert_eq!(rt.invalidate_tenant("tenant-a").await.unwrap(), 2);
    assert!(matches!(
        cache.lookup("b1").await.unwrap(),
        CacheResult::Hit(_)
    ));
    assert_eq!(rt.invalidate_all().await.unwrap(), 1);
    assert!(matches!(
        cache.lookup("b1").await.unwrap(),
        CacheResult::Miss
    ));

    let off = EfficiencyRuntime::default();
    assert!(matches!(
        off.invalidate_tenant("tenant-a").await,
        Err(VkdgError::ConfigInvalid { .. })
    ));
    assert!(matches!(
        off.invalidate_all().await,
        Err(VkdgError::ConfigInvalid { .. })
    ));
}

// ── Gate: response cache ──────────────────────────────────────────────────────

// Refutes a replay that still routes (attributing the request to a route or
// connection), carries upstream provenance, or lacks the hit/miss headers.
#[tokio::test]
async fn a_stored_reply_is_replayed_to_the_same_client_without_upstream() {
    let snap = snapshot(cache_on());
    let op = operation("hi");

    let mut first = Flow::default();
    let mut first_ctx = ctx_for("key-1", "tenant-a");
    assert!(matches!(
        first.enter(&mut first_ctx, &snap, &op).await,
        Gate::Proceed
    ));
    assert_eq!(first_ctx.optimization.cache, Some(CacheOutcome::Miss));
    first.complete(&mut first_ctx, 200, &reply("hello")).await;
    let mut miss = Ok(plain_response());
    first.settle(&first_ctx, &mut miss);
    assert_eq!(
        header(&miss.unwrap(), CACHE_HEADER).as_deref(),
        Some("miss")
    );
    assert_eq!(first_ctx.optimization.delivery, DeliverySource::Upstream);

    let mut second = Flow::default();
    let mut second_ctx = ctx_for("key-1", "tenant-a");
    second_ctx.route_id = Some("route-a".into());
    let Gate::Respond(replayed) = second.enter(&mut second_ctx, &snap, &op).await else {
        panic!("a stored reply must be replayed")
    };
    assert_eq!(second_ctx.optimization.cache, Some(CacheOutcome::Hit));
    assert_eq!(
        second_ctx.optimization.delivery,
        DeliverySource::ResponseCache
    );
    assert!(
        second_ctx.route_id.is_none() && second_ctx.connection_id.is_none(),
        "nothing was routed, so nothing may be attributed"
    );
    let mut result = Ok(replayed);
    second.settle(&second_ctx, &mut result);
    let replayed = result.unwrap();
    assert_eq!(replayed.status(), 200);
    assert_eq!(header(&replayed, CACHE_HEADER).as_deref(), Some("hit"));
    assert_eq!(body_of(replayed).await, reply("hello"));
}

// Refutes a key missing a dimension: another key, tenant, model, dialect or
// response shape would be served this entry.
#[tokio::test]
async fn no_other_client_tenant_model_dialect_or_shape_reads_an_entry() {
    let snap = snapshot(cache_on());
    store_reply(&snap, "key-1", "tenant-a", "hi", "private answer").await;

    type Tweak = fn(&mut PipelineCtx, &mut ConversationRequest);
    let others: [(&str, &str, &str, Tweak); 7] = [
        ("other key", "key-2", "tenant-a", |_, _| {}),
        ("other tenant", "key-1", "tenant-b", |_, _| {}),
        ("other model", "key-1", "tenant-a", |_, r| {
            r.model = "claude-sonnet".into();
        }),
        ("other prompt", "key-1", "tenant-a", |_, r| {
            r.messages[0].content = MessageContent::Text("hi!".into());
        }),
        ("other dialect", "key-1", "tenant-a", |c, _| {
            c.envelope.api_type = ApiType::OpenAiChatCompletions;
        }),
        ("think tags", "key-1", "tenant-a", |c, _| {
            c.envelope.include_think_tags = true;
        }),
        ("mode pack", "key-1", "tenant-a", |c, _| {
            c.envelope.mode_pack_override = Some("fast".into());
        }),
    ];
    for (what, client, tenant, tweak) in others {
        let mut ctx = ctx_for(client, tenant);
        let mut req = request("hi");
        tweak(&mut ctx, &mut req);
        let mut flow = Flow::default();
        let gate = flow
            .enter(&mut ctx, &snap, &Operation::Conversation(req))
            .await;
        assert!(
            matches!(gate, Gate::Proceed),
            "{what} must not be served the entry"
        );
        assert_eq!(ctx.optimization.cache, Some(CacheOutcome::Miss), "{what}");
    }

    let mut same = Flow::default();
    let mut ctx = ctx_for("key-1", "tenant-a");
    assert!(
        matches!(
            same.enter(&mut ctx, &snap, &operation("hi")).await,
            Gate::Respond(_)
        ),
        "the control: the owner still hits"
    );
}

// Refutes storing anything but a successful, finished, plain text reply: a tool
// call, a truncated or refused answer, an error body or a 5xx would be replayed.
#[tokio::test]
async fn only_successful_finished_plain_replies_are_stored() {
    async fn is_stored(status: u16, body: Bytes, config: EfficiencyConfig) -> bool {
        let snap = snapshot(config);
        let op = operation("hi");
        let mut flow = Flow::default();
        let mut ctx = ctx_for("key-1", "tenant-a");
        assert!(matches!(
            flow.enter(&mut ctx, &snap, &op).await,
            Gate::Proceed
        ));
        flow.complete(&mut ctx, status, &body).await;
        let reported = ctx.optimization.cache == Some(CacheOutcome::Stored);
        let mut probe = Flow::default();
        let mut probe_ctx = ctx_for("key-1", "tenant-a");
        let replayed = matches!(
            probe.enter(&mut probe_ctx, &snap, &op).await,
            Gate::Respond(_)
        );
        assert_eq!(reported, replayed, "the report and the cache must agree");
        reported
    }
    let text = json!([{"type": "text", "text": "hi"}]);

    assert!(is_stored(200, reply("hello"), cache_on()).await);
    assert!(!is_stored(500, reply("hello"), cache_on()).await, "5xx");
    assert!(!is_stored(302, reply("hello"), cache_on()).await, "3xx");
    assert!(!is_stored(200, message("max_tokens", &text), cache_on()).await);
    assert!(!is_stored(200, message("tool_use", &text), cache_on()).await);
    let tool = json!([{"type": "tool_use", "id": "t", "name": "read", "input": {}}]);
    assert!(!is_stored(200, message("end_turn", &tool), cache_on()).await);
    let thinking = json!([{"type": "thinking", "thinking": "hm", "signature": ""}]);
    assert!(!is_stored(200, message("end_turn", &thinking), cache_on()).await);
    assert!(!is_stored(200, Bytes::from_static(b"not json"), cache_on()).await);
    assert!(
        !is_stored(
            200,
            Bytes::from_static(br#"{"type":"error","error":{"message":"x"}}"#),
            cache_on()
        )
        .await
    );

    let mut small = cache_on();
    small.response_cache.max_body_bytes = 64;
    assert!(
        !is_stored(200, reply(&"x".repeat(200)), small).await,
        "over max_body_bytes"
    );
}

// Refutes serving the SSE, tool, thinking, image, multi-turn, sampled and
// opted-out classes from the cache, or holding a dedup flight for them.
#[tokio::test]
async fn ineligible_requests_never_touch_the_cache_or_dedup() {
    type Tweak = fn(&mut PipelineCtx, &mut ConversationRequest);
    let cases: [(&str, Tweak); 12] = [
        ("streaming", |_, r| r.stream = true),
        ("tools", |_, r| {
            r.tools = vec![Tool {
                name: "read".into(),
                description: None,
                input_schema: json!({"type": "object"}),
                cache_control: None,
            }];
        }),
        ("tools", |_, r| {
            r.server_tools = vec![ServerTool {
                name: "web_search".into(),
                declaration: json!({}),
            }];
        }),
        ("tools", |_, r| r.tool_choice = Some(ToolChoice::Disabled)),
        ("thinking", |_, r| {
            r.thinking = Some(ThinkingRequest::default());
        }),
        ("non_deterministic", |_, r| r.temperature = Some(0.7)),
        ("non_deterministic", |_, r| r.temperature = None),
        ("multi_turn", |_, r| {
            r.messages.push(Message {
                role: Role::Assistant,
                content: MessageContent::Text("earlier".into()),
            });
        }),
        ("multimodal", |_, r| {
            r.messages[0].content = MessageContent::Blocks(vec![ContentBlock::Image {
                media_type: "image/png".into(),
                data: ImageData::Url {
                    url: "https://example.test/a.png".into(),
                },
                cache_control: None,
            }]);
        }),
        ("tool_blocks", |_, r| {
            r.messages[0].content = MessageContent::Blocks(vec![ContentBlock::ToolResult {
                tool_use_id: "t".into(),
                content: "out".into(),
                images: vec![],
                is_error: false,
                cache_control: None,
            }]);
        }),
        ("bypass_requested", |c, _| c.envelope.cache_bypass = true),
        ("unsupported_dialect", |c, _| {
            c.envelope.api_type = ApiType::OpenAiResponses;
        }),
    ];
    let snap = snapshot(both_on());
    for (reason, tweak) in cases {
        let mut ctx = ctx_for("key-1", "tenant-a");
        let mut req = request("hi");
        tweak(&mut ctx, &mut req);
        let mut flow = Flow::default();
        let gate = flow
            .enter(&mut ctx, &snap, &Operation::Conversation(req))
            .await;
        assert!(matches!(gate, Gate::Proceed), "{reason}");
        assert_eq!(
            ctx.optimization.cache,
            Some(CacheOutcome::Bypass),
            "{reason}"
        );
        assert_eq!(
            ctx.optimization.dedup,
            Some(DedupOutcome::Bypass),
            "{reason}"
        );
        assert_eq!(
            ctx.optimization.cache_bypass_reason.as_deref(),
            Some(reason)
        );
        assert_eq!(
            snap.dedup.as_ref().unwrap().in_flight_count(),
            0,
            "{reason}"
        );
        // Whatever the upstream answers, nothing is kept.
        flow.complete(&mut ctx, 200, &reply("answer")).await;
        assert_eq!(
            ctx.optimization.cache,
            Some(CacheOutcome::Bypass),
            "{reason}"
        );
    }

    let mut probe = Flow::default();
    let mut ctx = ctx_for("key-1", "tenant-a");
    assert!(matches!(
        probe.enter(&mut ctx, &snap, &operation("hi")).await,
        Gate::Proceed
    ));
    assert_eq!(
        ctx.optimization.cache,
        Some(CacheOutcome::Miss),
        "nothing was stored"
    );
}

#[tokio::test]
async fn with_both_features_off_the_gate_leaves_the_report_alone() {
    let snap = snapshot(EfficiencyConfig::default());
    let mut flow = Flow::default();
    let mut ctx = ctx_for("key-1", "tenant-a");
    assert!(matches!(
        flow.enter(&mut ctx, &snap, &operation("hi")).await,
        Gate::Proceed
    ));
    assert!(ctx.optimization.cache.is_none() && ctx.optimization.dedup.is_none());
    assert!(ctx.optimization.cache_bypass_reason.is_none());
    assert_eq!(ctx.optimization.delivery, DeliverySource::Upstream);
}

/// A backend that fails or hangs on demand, counting what it is asked.
#[derive(Clone, Copy)]
enum Mode {
    Healthy,
    Failing,
    Hanging,
}

struct FakeCache {
    lookup: Mode,
    store: Mode,
    stores: AtomicUsize,
}

impl FakeCache {
    fn new(lookup: Mode, store: Mode) -> Arc<Self> {
        Arc::new(Self {
            lookup,
            store,
            stores: AtomicUsize::new(0),
        })
    }
}

#[async_trait]
impl CacheBackend for FakeCache {
    fn name(&self) -> &'static str {
        "fake"
    }

    async fn lookup(&self, _key: &str) -> Result<CacheResult, VkdgError> {
        match self.lookup {
            Mode::Healthy => Ok(CacheResult::Miss),
            Mode::Failing => Err(VkdgError::Internal("backend down".into())),
            Mode::Hanging => std::future::pending().await,
        }
    }

    async fn store(&self, _key: &str, _entry: CacheEntry) -> Result<(), VkdgError> {
        self.stores.fetch_add(1, Ordering::SeqCst);
        match self.store {
            Mode::Healthy => Ok(()),
            Mode::Failing => Err(VkdgError::Internal("backend down".into())),
            Mode::Hanging => std::future::pending().await,
        }
    }

    async fn invalidate_tenant(&self, _tenant_id: &str) -> Result<u64, VkdgError> {
        Ok(0)
    }
}

// Refutes a cache failure failing the request, or a dead backend being asked to
// store: the cache is an optimisation, so every failure degrades to "go upstream".
#[tokio::test]
async fn a_failing_cache_backend_never_fails_or_blocks_the_request() {
    let fake = FakeCache::new(Mode::Failing, Mode::Healthy);
    let snap = snapshot_over(cache_on(), fake.clone());
    let mut flow = Flow::default();
    let mut ctx = ctx_for("key-1", "tenant-a");
    assert!(matches!(
        flow.enter(&mut ctx, &snap, &operation("hi")).await,
        Gate::Proceed
    ));
    assert_eq!(ctx.optimization.cache, Some(CacheOutcome::Bypass));
    assert_eq!(
        ctx.optimization.cache_bypass_reason.as_deref(),
        Some("cache_unavailable")
    );
    flow.complete(&mut ctx, 200, &reply("hello")).await;
    assert_eq!(
        fake.stores.load(Ordering::SeqCst),
        0,
        "no store to a backend that is down"
    );
}

#[tokio::test(start_paused = true)]
async fn a_hung_cache_backend_costs_a_bounded_wait_not_the_request() {
    let snap = snapshot_over(cache_on(), FakeCache::new(Mode::Hanging, Mode::Healthy));
    let mut flow = Flow::default();
    let mut ctx = ctx_for("key-1", "tenant-a");
    let started = tokio::time::Instant::now();
    assert!(matches!(
        flow.enter(&mut ctx, &snap, &operation("hi")).await,
        Gate::Proceed
    ));
    assert!(
        started.elapsed() <= Duration::from_secs(1),
        "the wait is bounded"
    );
    assert_eq!(ctx.optimization.cache, Some(CacheOutcome::Bypass));
}

#[tokio::test(start_paused = true)]
async fn a_store_that_fails_or_hangs_leaves_the_response_unaffected() {
    for store in [Mode::Failing, Mode::Hanging] {
        let fake = FakeCache::new(Mode::Healthy, store);
        let snap = snapshot_over(cache_on(), fake.clone());
        let mut flow = Flow::default();
        let mut ctx = ctx_for("key-1", "tenant-a");
        assert!(matches!(
            flow.enter(&mut ctx, &snap, &operation("hi")).await,
            Gate::Proceed
        ));
        flow.complete(&mut ctx, 200, &reply("hello")).await;
        assert_eq!(fake.stores.load(Ordering::SeqCst), 1);
        assert_eq!(
            ctx.optimization.cache,
            Some(CacheOutcome::Miss),
            "an entry that was not stored is not reported as stored"
        );
    }
}

// ── Gate: models that take no temperature ─────────────────────────────────────

// Plausible wrong impl refuted: a list that is never consulted at the gate (a listed
// model's reply is never stored or replayed); a key that folds "no temperature" into
// zero (the temperature-zero request below would be handed the sampled answer); a
// list that also lets other temperatures through (0.7 would be stored and replayed)
// or that covers models it does not name.
#[tokio::test]
async fn a_listed_models_unset_temperature_reply_is_replayed_to_that_request_alone() {
    let snap = snapshot(listing(cache_on(), &["claude-sonnet-5-*"]));
    let op = unset_operation("claude-sonnet-5-5", "hi");

    let (mut flow, mut ctx, gate) = gate_for(&snap, &op).await;
    assert!(matches!(gate, Gate::Proceed));
    assert_eq!(ctx.optimization.cache, Some(CacheOutcome::Miss));
    flow.complete(&mut ctx, 200, &reply("sampled once")).await;
    assert_eq!(ctx.optimization.cache, Some(CacheOutcome::Stored));

    let (_, ctx, gate) = gate_for(&snap, &op).await;
    let Gate::Respond(replayed) = gate else {
        panic!("a listed model's unset-temperature reply must be replayed")
    };
    assert_eq!(ctx.optimization.cache, Some(CacheOutcome::Hit));
    assert_eq!(body_of(replayed).await, reply("sampled once"));

    // The same prompt at temperature zero is another request: it must not be handed
    // the answer that was sampled for the one that set nothing.
    let mut zero = request("hi");
    zero.model = "claude-sonnet-5-5".into();
    let (_, ctx, gate) = gate_for(&snap, &Operation::Conversation(zero)).await;
    assert!(matches!(gate, Gate::Proceed));
    assert_eq!(ctx.optimization.cache, Some(CacheOutcome::Miss));

    // Sampled, or an unlisted model: bypassed, and nothing is kept for them.
    let mut sampled = request("hi");
    sampled.model = "claude-sonnet-5-5".into();
    sampled.temperature = Some(0.7);
    let others = [
        (
            "sampled",
            Operation::Conversation(sampled),
            "non_deterministic",
        ),
        (
            "unlisted model",
            unset_operation("claude-sonnet-4-5", "hi"),
            "temperature_unset_not_allowed",
        ),
    ];
    for (what, probe, reason) in others {
        let (mut flow, mut ctx, gate) = gate_for(&snap, &probe).await;
        assert!(matches!(gate, Gate::Proceed), "{what}");
        assert_eq!(ctx.optimization.cache, Some(CacheOutcome::Bypass), "{what}");
        assert_eq!(
            ctx.optimization.cache_bypass_reason.as_deref(),
            Some(reason),
            "{what}"
        );
        flow.complete(&mut ctx, 200, &reply("answer")).await;
        assert_eq!(
            ctx.optimization.cache,
            Some(CacheOutcome::Bypass),
            "{what}: nothing is stored"
        );
    }
}

// Plausible wrong impl refuted: reading the policy once at startup. Listing a model
// must make its next request eligible at once, and unlisting it must stop the replay
// of what was stored while it was listed (the entry stays in storage; only the gate's
// decision changes).
#[tokio::test]
async fn a_reload_changes_which_unset_temperature_requests_are_eligible_at_once() {
    let rt = EfficiencyRuntime::new(cache_on()).unwrap();
    let op = unset_operation("claude-sonnet-5-5", "hi");

    let (_, ctx, _) = gate_for(&rt.snapshot(), &op).await;
    assert_eq!(
        ctx.optimization.cache,
        Some(CacheOutcome::Bypass),
        "nothing is listed yet"
    );

    rt.replace(listing(cache_on(), &["claude-sonnet-5-*"]))
        .unwrap();
    let (mut flow, mut ctx, _) = gate_for(&rt.snapshot(), &op).await;
    assert_eq!(
        ctx.optimization.cache,
        Some(CacheOutcome::Miss),
        "the reload listed the model"
    );
    flow.complete(&mut ctx, 200, &reply("sampled once")).await;
    let (_, ctx, gate) = gate_for(&rt.snapshot(), &op).await;
    assert!(matches!(gate, Gate::Respond(_)));
    assert_eq!(ctx.optimization.cache, Some(CacheOutcome::Hit));

    rt.replace(cache_on()).unwrap();
    let (_, ctx, gate) = gate_for(&rt.snapshot(), &op).await;
    assert!(
        matches!(gate, Gate::Proceed),
        "an unlisted model is not served what was stored while it was listed"
    );
    assert_eq!(ctx.optimization.cache, Some(CacheOutcome::Bypass));
    assert_eq!(
        ctx.optimization.cache_bypass_reason.as_deref(),
        Some("non_deterministic")
    );
}

// Plausible wrong impl refuted: applying the policy on the cache path only. Dedup
// shares the eligibility rule and can run with the cache off (the list lives under
// `response_cache`), so a listed model's identical requests must still share a flight.
#[tokio::test]
async fn dedup_applies_the_unset_temperature_policy_with_the_cache_off() {
    let snap = snapshot(listing(dedup_on(), &["claude-sonnet-5-*"]));
    assert!(snap.cache.is_none(), "only dedup is on");
    let table = Arc::clone(snap.dedup.as_ref().expect("dedup is on"));

    let (_leader, ctx, gate) = gate_for(&snap, &unset_operation("claude-sonnet-5-5", "hi")).await;
    assert!(matches!(gate, Gate::Proceed));
    assert_eq!(ctx.optimization.dedup, Some(DedupOutcome::Leader));
    assert_eq!(table.in_flight_count(), 1);

    let (_, ctx, gate) = gate_for(&snap, &unset_operation("claude-sonnet-4-5", "hi")).await;
    assert!(matches!(gate, Gate::Proceed));
    assert_eq!(ctx.optimization.dedup, Some(DedupOutcome::Bypass));
    assert_eq!(
        table.in_flight_count(),
        1,
        "an unlisted model leads no flight"
    );
}

// ── Gate: request deduplication ───────────────────────────────────────────────

// Refutes dedup that needs the cache, a follower that is billed a second call,
// and a flight that outlives the response.
#[tokio::test]
async fn a_concurrent_identical_request_shares_the_response_even_with_the_cache_off() {
    let snap = snapshot(dedup_on());
    let table = Arc::clone(snap.dedup.as_ref().unwrap());
    let (mut leader, mut leader_ctx) = start_leader(&snap).await;
    let parked = park_follower(&snap).await;

    leader
        .complete(&mut leader_ctx, 200, &reply("shared"))
        .await;
    assert_eq!(
        table.in_flight_count(),
        0,
        "the flight is released with the response"
    );
    assert!(snap.cache.is_none(), "nothing was stored: the cache is off");

    let (followed, ctx) = parked.await.unwrap();
    let Followed::Answered(response) = followed else {
        panic!("the follower must be answered with the leader's response")
    };
    assert_eq!(ctx.optimization.delivery, DeliverySource::Deduplicated);
    assert_eq!(ctx.optimization.dedup, Some(DedupOutcome::Follower));
    assert!(ctx.optimization.dedup_wait_ms.is_some());
    assert!(
        ctx.connection_id.is_none(),
        "a follower never takes a connection"
    );
    assert_eq!(header(&response, DEDUP_HEADER).as_deref(), Some("follower"));
    assert_eq!(body_of(response).await, reply("shared"));

    let mut leader_result = Ok(plain_response());
    leader.settle(&leader_ctx, &mut leader_result);
    assert_eq!(
        header(&leader_result.unwrap(), DEDUP_HEADER).as_deref(),
        Some("leader")
    );
    assert_eq!(leader_ctx.optimization.delivery, DeliverySource::Upstream);

    // Once the response is out the next request is a new leader, not a replay.
    let (_next, next_ctx) = start_leader(&snap).await;
    assert_eq!(next_ctx.optimization.delivery, DeliverySource::Upstream);
}

// Refutes a leader that cannot be cancelled safely: the follower would wait for a
// result that never comes (or, with a lost wake-up, forever).
#[tokio::test]
async fn a_cancelled_leader_hands_the_flight_to_a_waiting_follower() {
    let snap = snapshot(dedup_on());
    let table = Arc::clone(snap.dedup.as_ref().unwrap());
    let (leader, _leader_ctx) = start_leader(&snap).await;
    let parked = park_follower(&snap).await;

    drop(leader); // the leader's client hung up mid-flight

    let (followed, ctx) = parked.await.unwrap();
    assert!(
        matches!(followed, Followed::RanUpstream),
        "the follower takes over and runs the request itself"
    );
    assert_eq!(ctx.optimization.dedup, Some(DedupOutcome::LeaderCancelled));
    assert_eq!(table.in_flight_count(), 0);
}

async fn follower_after_leader_error(error: VkdgError) -> Followed {
    let snap = snapshot(dedup_on());
    let (mut leader, leader_ctx) = start_leader(&snap).await;
    let follower = park_follower(&snap).await;
    leader.settle(&leader_ctx, &mut Err(error));
    follower.await.unwrap().0
}

// Refutes every follower repeating a call the upstream already rejected as invalid.
#[tokio::test]
async fn followers_receive_a_definitive_rejection_instead_of_repeating_it() {
    let rejection = VkdgError::UpstreamError {
        code: 400,
        message: "invalid request".into(),
        retry_after: None,
    };
    let Followed::Failed(error) = follower_after_leader_error(rejection).await else {
        panic!("a definitive rejection is shared")
    };
    assert!(matches!(
        &error,
        VkdgError::UpstreamError { code: 400, message, .. } if message == "invalid request"
    ));
}

// Refutes followers inheriting a failure that belongs to the leader's connection
// or to timing (a rate limit, a 5xx, no free slot): they must retry instead, and
// may be served by another connection.
#[tokio::test]
async fn followers_retry_when_the_leaders_failure_may_not_repeat() {
    let transient = [
        VkdgError::UpstreamError {
            code: 429,
            message: "slow down".into(),
            retry_after: Some(1),
        },
        VkdgError::UpstreamError {
            code: 503,
            message: "overloaded".into(),
            retry_after: None,
        },
        VkdgError::UpstreamError {
            code: 401,
            message: "bad token".into(),
            retry_after: None,
        },
        VkdgError::NoEligibleConnection,
        VkdgError::Internal("adapter".into()),
    ];
    for error in transient {
        let label = format!("{error:?}");
        assert!(
            matches!(
                follower_after_leader_error(error).await,
                Followed::RanUpstream
            ),
            "{label} must not be shared"
        );
    }
}

// Refutes an unbounded wait: a leader that never finishes must not hold a follower
// past its deadline.
#[tokio::test(start_paused = true)]
async fn a_follower_stops_waiting_at_its_deadline_and_runs_on_its_own() {
    let mut config = dedup_on();
    config.dedup.wait_timeout_ms = 50;
    let snap = snapshot(config);
    let table = Arc::clone(snap.dedup.as_ref().unwrap());
    let (_slow_leader, _slow_ctx) = start_leader(&snap).await;

    let mut flow = Flow::default();
    let mut ctx = ctx_for("key-1", "tenant-a");
    let gate = flow.enter(&mut ctx, &snap, &operation("hi")).await;
    assert!(matches!(gate, Gate::Proceed));
    assert_eq!(ctx.optimization.dedup, Some(DedupOutcome::TimedOut));
    assert!(ctx.optimization.dedup_wait_ms.unwrap() >= 50);
    assert_eq!(
        table.in_flight_count(),
        1,
        "the slow leader keeps its flight"
    );
}

// A client deadline earlier than the dedup budget wins: waiting past what the
// client would wait for is waste.
#[tokio::test(start_paused = true)]
async fn the_clients_own_deadline_shortens_the_wait() {
    let snap = snapshot(dedup_on()); // 30 s budget
    let (_slow_leader, _slow_ctx) = start_leader(&snap).await;
    let mut ctx = ctx_for("key-1", "tenant-a");
    ctx.envelope.deadline = Some(chrono::Utc::now() + chrono::Duration::milliseconds(100));
    let mut flow = Flow::default();
    let started = tokio::time::Instant::now();
    assert!(matches!(
        flow.enter(&mut ctx, &snap, &operation("hi")).await,
        Gate::Proceed
    ));
    assert_eq!(ctx.optimization.dedup, Some(DedupOutcome::TimedOut));
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "{:?}",
        started.elapsed()
    );
}

// Refutes a duplicate billed call after the leader already got its answer: a
// response too large to share is an explicit error for followers, not a second
// upstream call.
#[tokio::test]
async fn a_response_too_large_to_share_is_an_explicit_error_for_followers() {
    let mut config = dedup_on();
    config.dedup.max_response_bytes = 16;
    let snap = snapshot(config);
    let (mut leader, mut leader_ctx) = start_leader(&snap).await;
    let parked = park_follower(&snap).await;

    leader
        .complete(&mut leader_ctx, 200, &reply(&"x".repeat(200)))
        .await;

    let (followed, _ctx) = parked.await.unwrap();
    let Followed::Failed(VkdgError::UpstreamError { code, message, .. }) = followed else {
        panic!("followers must get an explicit error, not their own upstream call")
    };
    assert_eq!(code, 502);
    assert!(message.contains("max_response_bytes"), "{message}");
}

// Refutes a leader whose streaming (or otherwise unshareable) result is invented
// for followers: with nothing to share they are released to run on their own.
#[tokio::test]
async fn a_leader_that_ends_without_a_shareable_response_releases_followers() {
    let snap = snapshot(dedup_on());
    let (mut leader, leader_ctx) = start_leader(&snap).await;
    let parked = park_follower(&snap).await;
    let mut streamed = Ok(plain_response()); // e.g. an upstream that only streams
    leader.settle(&leader_ctx, &mut streamed);
    let (followed, ctx) = parked.await.unwrap();
    assert!(matches!(followed, Followed::RanUpstream));
    assert_eq!(ctx.optimization.dedup, Some(DedupOutcome::LeaderCancelled));
}

// Refutes handing a follower a failure from after the upstream committed: by then
// the call was paid for and the client may have bytes, so it is not the request's
// own result and followers must not inherit it.
#[tokio::test]
async fn a_failure_after_the_upstream_committed_is_not_shared() {
    let snap = snapshot(dedup_on());
    let (mut leader, mut leader_ctx) = start_leader(&snap).await;
    let follower = park_follower(&snap).await;
    leader_ctx.mark_committed();
    let rejection = VkdgError::UpstreamError {
        code: 400,
        message: "invalid request".into(),
        retry_after: None,
    };
    leader.settle(&leader_ctx, &mut Err(rejection));
    assert!(matches!(follower.await.unwrap().0, Followed::RanUpstream));
}
