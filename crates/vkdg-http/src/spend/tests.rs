//! Spend caps through the assembled pipeline, against real HTTP upstreams counted in
//! hits, plus the rules each piece owns: what a client is told, how a restart refills
//! the window, which summaries count.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use bytes::Bytes;
use serde_json::{json, Value};
use vkdg_admin::handlers::requests::{RequestLog, RequestRecord, ResponseTiming, STATUS_PENDING};
use vkdg_connections::{
    AuthKind, ConnectionCatalog, ConnectionConfig, CredentialManager, ProviderKind, SpendLimits,
    SpendPeriod, SpendTracker,
};
use vkdg_core::pipeline::PipelineCtx;
use vkdg_core::pricing::{BilledTokens, ModelPrice};
use vkdg_core::{ApiType, CapabilitySet, ClientId, RequestEnvelope, RequestId, TenantId};
use vkdg_observe::DecisionRecordExporter;
use vkdg_operations::{ConversationRequest, Operation};
use vkdg_provider_sdk::{Credential, ProviderError, ProviderRegistry};
use vkdg_routing::{PluginHooks, RouteConfig, RouteId, Router as VkdgRouter, StrategyKind};

use super::*;
use crate::pipeline::run_conversation_pipeline;
use crate::provider::{PreparedRequest, ProviderAdapter};
use crate::upstream::HttpClient;
use crate::{AdmissionGuard, PipelineState};

const USD: u64 = 1_000_000;
const MIN: i64 = 60_000;
const HOUR: i64 = 3_600_000;
/// A minute boundary, so the bucket edges in the arithmetic below are exact.
const T0: i64 = 28_333_334 * MIN;

fn cid(name: &str) -> ConnectionId {
    ConnectionId(name.to_owned())
}

// ── Pure rules ────────────────────────────────────────────────────────────────

// Plausible wrong impl: a cent rounded up (so a spend of exactly the limit reads as over it
// when it is not), a sub-cent cap shown as "$0.00", or minutes shown as "60m".
#[test]
fn money_and_waits_read_the_way_a_client_expects() {
    for (microdollars, text) in [
        (0, "$0.00"),
        (5_000, "$0.0050"),
        (9_999, "$0.0099"),
        (10_000, "$0.01"),
        (10_000_000, "$10.00"),
        (10_129_999, "$10.12"),
        (123_456_789, "$123.45"),
    ] {
        assert_eq!(usd_text(microdollars), text);
    }
    for (secs, text) in [
        (0, "1s"),
        (1, "1s"),
        (59, "59s"),
        (60, "1m"),
        (61, "2m"),
        (3_599, "1h 0m"),
        (11_520, "3h 12m"),
        (86_399, "1d 0h"),
        (90_000, "1d 1h"),
    ] {
        assert_eq!(wait_text(secs), text, "{secs}s");
    }
}

/// The `detail` of the cap error for `status`.
fn detail_of(status: &SpendStatus) -> String {
    match cap_error(&cid("c"), status) {
        VkdgError::SpendCapReached { detail, .. } => detail,
        other => panic!("not a spend cap error: {other}"),
    }
}

// Plausible wrong impl: an error that names no connection, no limit, no amount or no time (the
// client cannot tell a limit from an outage), or that carries the wait only as prose.
#[test]
fn the_cap_error_names_the_connection_the_limit_the_spend_and_the_wait() {
    let tracker = SpendTracker::default();
    let limits = SpendLimits::new([(SpendPeriod::Day, 10.0)]).unwrap();
    tracker.record(&cid("claude-api"), 10_120_000, T0);
    let status = tracker.status_against(&cid("claude-api"), &limits, T0);
    let VkdgError::SpendCapReached {
        connection,
        detail,
        resets_in_secs,
    } = cap_error(&cid("claude-api"), &status)
    else {
        panic!("not a spend cap error");
    };
    assert_eq!(connection, "claude-api");
    assert_eq!(
        resets_in_secs,
        Some(86_460),
        "24 hours and the minute it ended in"
    );
    assert!(
        detail.contains("day limit reached: $10.12 of $10.00 spent in the last 24 hours")
            && detail.contains("capacity returns in 1d 0h")
            && detail.contains("retrying sooner will fail"),
        "{detail}"
    );
}

// Plausible wrong impl: every period described with the day's words (or the period left out),
// so an hour limit reads "last 24 hours" and the operator looks at the wrong setting.
#[test]
fn each_period_is_named_with_its_own_window() {
    for (period, window) in [
        (SpendPeriod::Hour, "last hour"),
        (SpendPeriod::Day, "last 24 hours"),
        (SpendPeriod::Week, "last 7 days"),
        (SpendPeriod::Month, "last 30 days"),
    ] {
        let tracker = SpendTracker::default();
        let limits = SpendLimits::new([(period, 1.0)]).unwrap();
        tracker.record(&cid("c"), USD, T0);
        let detail = detail_of(&tracker.status_against(&cid("c"), &limits, T0));
        assert!(
            detail.starts_with(&format!("{} limit reached:", period.as_str()))
                && detail.contains(window),
            "{period:?}: {detail}"
        );
    }
}

// Plausible wrong impl: a total limit described with a wait ("capacity returns in 0s"), which
// sends the client into a retry loop for a limit nothing will lift on its own; or one that does
// not say what the operator can do about it.
#[test]
fn a_total_limit_says_it_does_not_free_by_itself() {
    let tracker = SpendTracker::default();
    let limits = SpendLimits::new([(SpendPeriod::Total, 5.0)]).unwrap();
    tracker.set_limits(HashMap::from([(cid("c"), limits)]));
    tracker.record(&cid("c"), 5 * USD, T0);
    let status = tracker.status(&cid("c"), T0).unwrap();
    let VkdgError::SpendCapReached {
        detail,
        resets_in_secs,
        ..
    } = cap_error(&cid("c"), &status)
    else {
        panic!("not a spend cap error");
    };
    assert_eq!(resets_in_secs, None);
    assert!(
        detail.starts_with("total limit reached: $5.00 of $5.00 spent since 20"),
        "{detail}"
    );
    assert!(
        detail.contains("it does not free by itself")
            && detail.contains("raised")
            && detail.contains("reset")
            && detail.contains("removed")
            && !detail.contains("capacity returns in"),
        "{detail}"
    );
}

// Plausible wrong impl: the error names the limit that frees first, so the client waits for the
// hour while the day (which decides) is still closed; or leaves the other limits unmentioned.
#[test]
fn the_slowest_limit_is_named_and_the_others_are_listed() {
    let tracker = SpendTracker::default();
    let limits = SpendLimits::new([(SpendPeriod::Hour, 1.0), (SpendPeriod::Day, 5.0)]).unwrap();
    tracker.record(&cid("c"), 5 * USD, T0);
    let detail = detail_of(&tracker.status_against(&cid("c"), &limits, T0));
    assert!(
        detail.starts_with("day limit reached: $5.00 of $5.00 spent in the last 24 hours"),
        "{detail}"
    );
    assert!(detail.contains("Also reached: hour."), "{detail}");
}

// Plausible wrong impl: pricing the tokens a second way, so the cap counts a figure the
// request history never shows; a settlement that drops the lifetime split the history prices
// by; or a cost of 0 recorded for a response that reported nothing.
#[test]
fn the_settled_cost_is_the_cost_the_history_records() {
    let price = ModelPrice::new("m", 3_000_000, 15_000_000);
    let log = RequestLog::new();
    let split = BilledTokens {
        input: 1_000_000,
        cache_read: 600_000,
        cache_write: 300_000,
        cache_write_5m: Some(100_000),
        cache_write_1h: Some(200_000),
        output: 50_000,
    };
    for (id, tokens) in [
        (
            "plain",
            BilledTokens {
                input: 11,
                output: 4,
                ..BilledTokens::default()
            },
        ),
        (
            "cached",
            BilledTokens {
                input: 1_000_000,
                cache_read: 600_000,
                cache_write: 100_000,
                output: 50_000,
                ..BilledTokens::default()
            },
        ),
        ("split", split),
        ("silent", BilledTokens::default()),
    ] {
        log.push(&row(id, "acct", STATUS_PENDING, T0, 0));
        log.finish(
            id,
            tokens,
            Some("completed"),
            Some(&price),
            None,
            None,
            ResponseTiming::default(),
        );
        let recorded = log.get(id).expect("row").cost_microdollars;
        assert_eq!(settled_cost(&price, tokens), recorded, "{id}");
    }
    assert!(log.get("silent").expect("row").cost_microdollars.is_none());
    // 100k fresh $0.30 + 600k reads $0.18 + 100k 5-minute writes $0.375 + 200k 1-hour writes
    // $1.20 + 50k output $0.75. The 1-hour share is what a flat 1.25x would have undercounted.
    assert_eq!(settled_cost(&price, split), Some(2_805_000));
}

// Plausible wrong impl: summary spend counted for a summary that made no call, from usage it
// never reported, with no connection to charge, or at a price nobody declared; these are the
// ones the usage totals leave out.
#[test]
fn a_summary_counts_only_when_it_made_a_priced_call_on_a_connection() {
    let summary =
        |status: &str, connection: Option<&str>, tokens: Option<u64>, cost: Option<u64>| {
            SummaryOutcome {
                model: "haiku".into(),
                connection_id: connection.map(Into::into),
                status: status.into(),
                input_tokens: tokens,
                output_tokens: Some(0),
                cost_microdollars: cost,
                ..SummaryOutcome::default()
            }
        };
    let counted = |outcome: SummaryOutcome| {
        let tracker = SpendTracker::default();
        record_summary(&tracker, &outcome, T0);
        tracker.spent(&cid("summarizer"), SpendPeriod::Day, T0)
    };
    let on = Some("summarizer");
    assert_eq!(counted(summary("completed", on, Some(900), Some(700))), 700);
    assert_eq!(counted(summary("failed", on, Some(900), Some(700))), 700);
    for left_out in [
        summary("cached", on, Some(900), Some(700)),
        summary("skipped", on, Some(900), Some(700)),
        summary("completed", None, Some(900), Some(700)),
        summary("completed", Some(""), Some(900), Some(700)),
        summary("completed", on, None, Some(700)),
        summary("completed", on, Some(900), None),
    ] {
        assert_eq!(counted(left_out.clone()), 0, "{left_out:?}");
    }
}

/// A request row as the history keeps it. A `pending` row is settled by `finish`, which
/// stamps its duration; any other status is final and keeps the duration it is given.
fn row(
    id: &str,
    connection: &str,
    status: &str,
    started_at_ms: i64,
    duration_ms: i64,
) -> RequestRecord {
    serde_json::from_value(json!({
        "request_id": id,
        "model": "claude-sonnet-5",
        "api_type": "anthropic",
        "status": status,
        "connection_id": connection,
        "started_at_ms": started_at_ms,
        "duration_ms": duration_ms,
        "state_transitions": [
            ["Received", 0], ["AccountReserved", 0], ["Prepared", 0], ["UpstreamOpen", 0]
        ],
    }))
    .expect("a request row")
}

// Plausible wrong impl: a restart forgets the window (every restart is a fresh allowance);
// or the refill counts a row at the moment of the restart (it never expires) or at its start
// (a long stream is counted earlier than it was spent).
#[test]
fn a_restart_refills_the_window_where_the_spend_happened() {
    let now = vkdg_connections::spend::now_ms();
    let log = RequestLog::new();
    // Oldest first, as the history is written. `old` is five hours ago; `recent` started
    // 70 minutes ago and ran 20, so it finished 50 minutes ago. Each cost $3.
    for (id, started, duration) in [
        ("old", now - 5 * HOUR, MIN),
        ("recent", now - 70 * MIN, 20 * MIN),
    ] {
        let mut finished = row(id, "acct", "completed", started, duration);
        finished.input_tokens = Some(1_000_000);
        finished.output_tokens = Some(0);
        finished.cost_microdollars = Some(3 * USD);
        log.push(&finished);
    }

    let tracker = SpendTracker::default();
    let report = warm_from_history(&tracker, &log);
    assert_eq!(
        (report.rows, report.counted, report.truncated),
        (2, 2, false)
    );
    assert_eq!(report.oldest_ms, Some(now - 5 * HOUR));

    let acct = cid("acct");
    let spent = |period| tracker.spent(&acct, period, now);
    assert_eq!(
        spent(SpendPeriod::Hour),
        3 * USD,
        "the recent request finished inside the hour"
    );
    assert_eq!(spent(SpendPeriod::Day), 6 * USD, "both are inside the day");
    assert_eq!(spent(SpendPeriod::Week), 6 * USD);
}

// Plausible wrong impl: the refill goes through the call live spend uses, so every restart adds
// the whole request history to the saved total again and a connection reaches its total limit
// just by being restarted.
#[test]
fn the_refill_fills_the_windows_and_leaves_the_total_to_its_own_store() {
    let now = vkdg_connections::spend::now_ms();
    let log = RequestLog::new();
    let mut finished = row("r", "acct", "completed", now - 2 * HOUR, MIN);
    finished.input_tokens = Some(1_000_000);
    finished.output_tokens = Some(0);
    finished.cost_microdollars = Some(3 * USD);
    log.push(&finished);

    let tracker = SpendTracker::default();
    let limits = SpendLimits::new([(SpendPeriod::Total, 100.0)]).unwrap();
    tracker.set_limits(HashMap::from([(cid("acct"), limits)]));
    let report = warm_from_history(&tracker, &log);
    assert_eq!(report.counted, 1);
    assert_eq!(tracker.spent(&cid("acct"), SpendPeriod::Day, now), 3 * USD);
    assert_eq!(
        tracker.total(&cid("acct")).map(|c| c.spent_microdollars),
        Some(0),
        "the history is not the total's source"
    );
}

// ── The pipeline ──────────────────────────────────────────────────────────────

const BODY: &[u8] = br#"{"id":"m","type":"message","role":"assistant","content":[],"usage":{"input_tokens":1,"output_tokens":1}}"#;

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

/// Prices `claude-*` at $3 and $15 per million tokens and sends every request to the
/// URL its connection names in `endpoint`.
struct Priced;

static PRICES: [ModelPrice; 1] = [ModelPrice::new("*", 3_000_000, 15_000_000)];

impl ProviderAdapter for Priced {
    fn id(&self) -> &'static str {
        "priced"
    }
    fn display_name(&self) -> &'static str {
        "Priced"
    }
    fn prepare(
        &self,
        _op: &Operation,
        config: &ConnectionConfig,
        _credential: &Credential,
    ) -> Result<PreparedRequest, ProviderError> {
        Ok(PreparedRequest {
            url: config
                .endpoint
                .clone()
                .expect("a test connection names its upstream"),
            headers: http::HeaderMap::new(),
            body: Bytes::new(),
            is_streaming: false,
            request_gzip: false,
        })
    }
    fn prices(&self) -> &[ModelPrice] {
        &PRICES
    }
}

/// A compatible endpoint: the pipeline gives it no price, as in production.
struct Unpriced;

impl ProviderAdapter for Unpriced {
    fn id(&self) -> &'static str {
        "openai"
    }
    fn display_name(&self) -> &'static str {
        "Unpriced"
    }
    fn prepare(
        &self,
        _op: &Operation,
        config: &ConnectionConfig,
        _credential: &Credential,
    ) -> Result<PreparedRequest, ProviderError> {
        let ProviderKind::Custom { base_url } = &config.provider else {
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

/// A connection serving `claude-*` at `url`, priced or not.
fn connection(id: &str, url: &str, priced: bool) -> ConnectionConfig {
    ConnectionConfig {
        id: cid(id),
        provider: if priced {
            ProviderKind::Plugin {
                id: "priced".into(),
            }
        } else {
            ProviderKind::Custom {
                base_url: url.to_owned(),
            }
        },
        auth: AuthKind::ApiKey {
            env_var: "VKDG_TEST_SPEND_KEY".into(),
        },
        models: vec!["claude-*".into()],
        max_concurrent: 10,
        weight: 1,
        tags: vec![],
        endpoint: Some(url.to_owned()),
        capabilities: CapabilitySet::default(),
    }
}

/// A pipeline over `connections`. `targets` are the ones one ordered `claude-*` route
/// names, first preferred; `None` leaves no route, so the auto-route fallback serves.
fn pipeline(connections: Vec<ConnectionConfig>, targets: Option<&[&str]>) -> Arc<PipelineState> {
    std::env::set_var("VKDG_TEST_SPEND_KEY", "k");
    let routes = targets
        .map(|ids| {
            vec![RouteConfig {
                id: RouteId("claude".into()),
                match_models: vec!["claude-*".into()],
                strategy: StrategyKind::FallbackChain,
                targets: ids.iter().map(|id| cid(id)).collect(),
                plugin_hooks: PluginHooks::default(),
            }]
        })
        .unwrap_or_default();
    let mut registry = ProviderRegistry::empty();
    registry.register(Arc::new(Priced));
    registry.register(Arc::new(Unpriced));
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

/// Two priced connections behind one ordered route, `first` preferred.
async fn two_upstreams() -> (Arc<PipelineState>, Arc<AtomicUsize>, Arc<AtomicUsize>) {
    let (first_url, first_hits) = upstream().await;
    let (second_url, second_hits) = upstream().await;
    let p = pipeline(
        vec![
            connection("first", &first_url, true),
            connection("second", &second_url, true),
        ],
        Some(&["first", "second"]),
    );
    (p, first_hits, second_hits)
}

/// Limits in force: `(connection, period, dollars)`; several entries may name one connection.
fn caps(p: &PipelineState, list: &[(&str, SpendPeriod, f64)]) {
    let mut by_connection: HashMap<ConnectionId, Vec<(SpendPeriod, f64)>> = HashMap::new();
    for (id, period, usd) in list {
        by_connection
            .entry(cid(id))
            .or_default()
            .push((*period, *usd));
    }
    p.catalog.spend().set_limits(
        by_connection
            .into_iter()
            .map(|(id, entries)| (id, SpendLimits::new(entries).unwrap()))
            .collect(),
    );
}

/// `microdollars` spent on `id`, `ago_ms` before now.
fn spend(p: &PipelineState, id: &str, microdollars: u64, ago_ms: i64) {
    let at = vkdg_connections::spend::now_ms() - ago_ms;
    p.catalog.spend().record(&cid(id), microdollars, at);
}

fn ctx(model: &str) -> PipelineCtx {
    PipelineCtx::new(RequestEnvelope {
        request_id: RequestId::new(),
        client_id: ClientId("test".into()),
        tenant_id: TenantId("default".into()),
        session_key: None,
        api_type: ApiType::AnthropicMessages,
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

fn op() -> Operation {
    Operation::Conversation(ConversationRequest {
        model: "claude-sonnet-5".into(),
        max_tokens: Some(100),
        ..Default::default()
    })
}

async fn ask(p: &Arc<PipelineState>) -> axum::response::Response {
    run_conversation_pipeline(Arc::clone(p), ctx("claude-sonnet-5"), op()).await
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

// Plausible wrong impl: the cap is only reported, never consulted by routing (the ordered
// route keeps sending everything to its first target), or it fails the request instead of
// falling through to the next target. Lifting the cap puts the first target back.
#[tokio::test]
async fn a_capped_connection_is_skipped_for_the_next_target() {
    let (p, first, second) = two_upstreams().await;
    caps(&p, &[("first", SpendPeriod::Day, 1.0)]);
    spend(&p, "first", USD, 0);

    for _ in 0..3 {
        assert_eq!(ask(&p).await.status(), 200);
    }
    assert_eq!((hits(&first), hits(&second)), (0, 3));

    caps(&p, &[]);
    assert_eq!(ask(&p).await.status(), 200);
    assert_eq!((hits(&first), hits(&second)), (1, 3), "no cap, no skipping");
}

// Plausible wrong impl: spend alone changes routing, with no spend_limit configured, or
// while the connection is still under its cap.
#[tokio::test]
async fn without_a_cap_or_under_it_routing_is_unchanged() {
    let (p, first, second) = two_upstreams().await;
    spend(&p, "first", 1_000 * USD, 0);
    assert_eq!(ask(&p).await.status(), 200);
    caps(&p, &[("first", SpendPeriod::Day, 2_000.0)]);
    assert_eq!(ask(&p).await.status(), 200);
    assert_eq!((hits(&first), hits(&second)), (2, 0));
}

// Plausible wrong impl: the all-capped case answers with the generic routing error (502, which
// clients retry), omits which cap or when it frees, or names the route's first target rather
// than the connection that frees capacity first. The upstreams must never be called.
#[tokio::test]
async fn when_every_target_is_capped_the_client_gets_a_402_naming_the_cap() {
    let (p, first, second) = two_upstreams().await;
    caps(
        &p,
        &[
            ("first", SpendPeriod::Day, 2.0),
            ("second", SpendPeriod::Day, 1.0),
        ],
    );
    // `first` is the route's preference; `second` spent an hour earlier, so it frees first.
    spend(&p, "first", 2 * USD, 0);
    spend(&p, "second", USD, HOUR);

    let (status, headers, body) = read(ask(&p).await).await;
    assert_eq!(status, 402, "{body}");
    assert!(
        headers.get("retry-after").is_none(),
        "nothing invites a retry"
    );
    assert_eq!(body["type"], "error");
    assert_eq!(body["error"]["type"], "spend_cap_exceeded_error");
    let message = body["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("connection second:")
            && message.contains("day limit reached: $1.00 of $1.00 spent in the last 24 hours")
            && message.contains("capacity returns in 23h"),
        "{message}"
    );
    assert_eq!((hits(&first), hits(&second)), (0, 0));
}

// Plausible wrong impl: the cap is blamed whenever any connection is capped, even one the
// matched route does not use or one that is also cooling down, hiding the real cause (the
// client would stop retrying a rate limit that clears in seconds).
#[tokio::test]
async fn a_cap_is_named_only_when_lifting_it_would_let_the_request_through() {
    let (first_url, _) = upstream().await;
    let (second_url, _) = upstream().await;
    let (third_url, third) = upstream().await;
    let p = pipeline(
        vec![
            connection("first", &first_url, true),
            connection("second", &second_url, true),
            connection("outside", &third_url, true),
        ],
        Some(&["first", "second"]),
    );
    caps(
        &p,
        &[
            ("first", SpendPeriod::Day, 1.0),
            ("outside", SpendPeriod::Day, 1.0),
        ],
    );
    spend(&p, "first", USD, 0);
    spend(&p, "outside", USD, 0);
    let cool = |id: &'static str| {
        let p = Arc::clone(&p);
        async move {
            let conn = p.catalog.get(&cid(id)).unwrap();
            conn.write().await.record_upstream_error(429, Some(18_000));
        }
    };

    // `first` is capped and `second` is cooling: the cap is what holds the request back.
    cool("second").await;
    let (status, _, body) = read(ask(&p).await).await;
    assert_eq!(status, 402, "{body}");
    assert!(body["error"]["message"]
        .as_str()
        .unwrap()
        .contains("connection first:"));

    // `first` is capped but also cooling: it would not serve even uncapped, so the request
    // gets the rate limit (with its wait), not a cap that is not the cause.
    cool("first").await;
    let (status, headers, body) = read(ask(&p).await).await;
    assert_eq!(status, 429, "{body}");
    assert!(headers.get("retry-after").is_some());
    // The capped connection outside the route is never offered for this model's route either.
    assert_eq!(hits(&third), 0);
}

// Plausible wrong impl: the cap is a routing-table feature only, so a model no route claims
// (served by the auto-route fallback over the whole catalog) ignores it.
#[tokio::test]
async fn without_a_route_the_cap_still_applies() {
    let (a_url, a_hits) = upstream().await;
    let (b_url, b_hits) = upstream().await;
    let p = pipeline(
        vec![connection("a", &a_url, true), connection("b", &b_url, true)],
        None,
    );
    caps(
        &p,
        &[("a", SpendPeriod::Day, 1.0), ("b", SpendPeriod::Day, 1.0)],
    );
    spend(&p, "a", USD, 0);
    for _ in 0..4 {
        assert_eq!(ask(&p).await.status(), 200);
    }
    assert_eq!((hits(&a_hits), hits(&b_hits)), (0, 4));

    spend(&p, "b", USD, 0);
    let (status, _, body) = read(ask(&p).await).await;
    assert_eq!(status, 402, "{body}");
    assert_eq!(body["error"]["type"], "spend_cap_exceeded_error");
    assert_eq!((hits(&a_hits), hits(&b_hits)), (0, 4));
}

// Plausible wrong impl: the admin "Test" button is refused by the cap it exists to help
// debug; a pinned connection is answered whatever it has spent.
#[tokio::test]
async fn a_pinned_connection_ignores_the_cap() {
    let (p, first, second) = two_upstreams().await;
    caps(&p, &[("first", SpendPeriod::Day, 1.0)]);
    spend(&p, "first", 5 * USD, 0);

    let mut pinned = ctx("claude-sonnet-5");
    pinned.pinned_connection = Some(cid("first"));
    let response = run_conversation_pipeline(Arc::clone(&p), pinned, op()).await;
    assert_eq!(response.status(), 200);
    assert_eq!((hits(&first), hits(&second)), (1, 0));
}

// Plausible wrong impl: a charge on every response (a subscription or compatible endpoint is
// counted at an invented price), or on none (the cap never sees any spend).
#[tokio::test]
async fn only_responses_with_a_list_price_carry_a_charge() {
    let (paid_url, _) = upstream().await;
    let (free_url, _) = upstream().await;
    let p = pipeline(
        vec![
            connection("paid", &paid_url, true),
            connection("free", &free_url, false),
        ],
        Some(&["paid"]),
    );
    assert!(ask(&p).await.extensions().get::<SpendCharge>().is_some());

    let mut unpriced = ctx("claude-sonnet-5");
    unpriced.pinned_connection = Some(cid("free"));
    let response = run_conversation_pipeline(Arc::clone(&p), unpriced, op()).await;
    assert_eq!(response.status(), 200);
    assert!(response.extensions().get::<SpendCharge>().is_none());
}

// Plausible wrong impl: summary spend counted only when the request succeeds, or on the
// request's own connection; the summary was paid for either way, on the connection it ran on.
#[tokio::test]
async fn the_spend_of_a_summary_is_counted_even_when_the_request_fails() {
    let p = pipeline(vec![], None);
    let mut with_summary = ctx("claude-sonnet-5");
    with_summary.optimization.summary = Some(SummaryOutcome {
        model: "haiku".into(),
        connection_id: Some("summarizer".into()),
        status: "completed".into(),
        input_tokens: Some(100),
        output_tokens: Some(10),
        cost_microdollars: Some(700),
        ..SummaryOutcome::default()
    });
    let response = run_conversation_pipeline(Arc::clone(&p), with_summary, op()).await;
    assert_eq!(response.status(), 502, "no connection serves it");

    let spent = p.catalog.spend().spent(
        &cid("summarizer"),
        SpendPeriod::Day,
        vkdg_connections::spend::now_ms(),
    );
    assert_eq!(spent, 700);
}

// Plausible wrong impl: a limit changed from the console takes effect at the next reload tick
// or restart instead of on the next request; the request after a save must already see it,
// whether the save lowered the limit or raised it again.
#[tokio::test]
async fn a_limit_replaced_between_two_requests_applies_to_the_second() {
    let (p, first, second) = two_upstreams().await;
    spend(&p, "first", 3 * USD, 0);
    caps(&p, &[("first", SpendPeriod::Hour, 10.0)]);
    assert_eq!(ask(&p).await.status(), 200);
    assert_eq!((hits(&first), hits(&second)), (1, 0), "under its limit");

    caps(&p, &[("first", SpendPeriod::Hour, 2.0)]);
    assert_eq!(ask(&p).await.status(), 200);
    assert_eq!(
        (hits(&first), hits(&second)),
        (1, 1),
        "lowered below what it spent: skipped at once"
    );

    caps(&p, &[("first", SpendPeriod::Hour, 4.0)]);
    assert_eq!(ask(&p).await.status(), 200);
    assert_eq!(
        (hits(&first), hits(&second)),
        (2, 1),
        "raised again: back at once"
    );
}

// Plausible wrong impl: routing consults only one limit (the first, or the longest window), so
// an hour limit that is reached while the day and the total have room still sends traffic to
// the connection.
#[tokio::test]
async fn any_period_reached_skips_the_connection() {
    let (p, first, second) = two_upstreams().await;
    caps(
        &p,
        &[
            ("first", SpendPeriod::Hour, 1.0),
            ("first", SpendPeriod::Day, 100.0),
            ("first", SpendPeriod::Total, 1_000.0),
        ],
    );
    spend(&p, "first", USD, 0);
    assert_eq!(ask(&p).await.status(), 200);
    assert_eq!((hits(&first), hits(&second)), (0, 1));
}

// Plausible wrong impl: a total limit treated as a window (it frees by itself and the connection
// comes back), or a reset the routing never sees. A total keeps the connection out until the
// operator acts, and a reset brings it back on the next request.
#[tokio::test]
async fn a_total_limit_holds_a_connection_out_until_it_is_reset() {
    let (p, first, second) = two_upstreams().await;
    caps(&p, &[("first", SpendPeriod::Total, 5.0)]);
    spend(&p, "first", 5 * USD, 0);
    for _ in 0..2 {
        assert_eq!(ask(&p).await.status(), 200);
    }
    assert_eq!((hits(&first), hits(&second)), (0, 2));

    let now = vkdg_connections::spend::now_ms();
    let reset = p.catalog.spend().reset_total(&cid("first"), now);
    assert!(matches!(reset, Ok(Some(_))), "{reset:?}");
    assert_eq!(ask(&p).await.status(), 200);
    assert_eq!(
        (hits(&first), hits(&second)),
        (1, 2),
        "the reset reopens it"
    );
}

// Plausible wrong impl: the 402 names a connection held by a total as the one that frees first
// (it never does), or promises a wait when nothing but the operator can lift the limit.
#[tokio::test]
async fn the_connection_that_frees_first_is_named_and_a_total_never_is() {
    let (p, first, second) = two_upstreams().await;
    caps(
        &p,
        &[
            ("first", SpendPeriod::Total, 1.0),
            ("second", SpendPeriod::Day, 1.0),
        ],
    );
    spend(&p, "first", USD, 0);
    spend(&p, "second", USD, 0);
    let (status, _, body) = read(ask(&p).await).await;
    assert_eq!(status, 402, "{body}");
    let message = body["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("connection second:") && message.contains("capacity returns in"),
        "{message}"
    );

    caps(
        &p,
        &[
            ("first", SpendPeriod::Total, 1.0),
            ("second", SpendPeriod::Total, 1.0),
        ],
    );
    // `second` had no total counter until now: it counts from this limit on.
    spend(&p, "second", USD, 0);
    let (status, headers, body) = read(ask(&p).await).await;
    assert_eq!(status, 402, "{body}");
    assert!(headers.get("retry-after").is_none());
    let message = body["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("total limit reached")
            && message.contains("does not free by itself")
            && !message.contains("capacity returns in"),
        "{message}"
    );
    assert_eq!((hits(&first), hits(&second)), (0, 0));
}
