// Input estimates through the assembled gateway: the real Anthropic ingress, the pipeline, a
// real HTTP upstream, the metering layer and the request history.
//
// The estimator's own rules (bands, medians, bounds, isolation) are unit-tested next to the
// code in `vkdg-admin`. What only the assembled gateway can show is proved here: the estimate is
// logged on the history row before the response is measured, the provider's own count lands
// beside it without touching usage, later requests are predicted from it, and a request that
// failed over is predicted, and credited, for the connection that served it.

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::routing::post;
use http::{Method, Request, StatusCode};
use tower::ServiceExt;
use vkdg_admin::handlers::efficiency_stats::summarize;
use vkdg_admin::handlers::requests::{RequestLog, RequestRecord};
use vkdg_connections::{
    AuthKind, ConnectionCatalog, ConnectionConfig, CredentialManager, ProviderKind,
};
use vkdg_core::efficiency::{ESTIMATE_BYTES_PER_4, ESTIMATE_PROVIDER_CALIBRATED};
use vkdg_core::ConnectionId;
use vkdg_http::upstream::HttpClient;
use vkdg_http::{AdmissionGuard, AppState, PipelineState, ServerConfig};
use vkdg_observe::DecisionRecordExporter;
use vkdg_provider_anthropic::AnthropicAdapter;
use vkdg_provider_sdk::ProviderRegistry;
use vkdg_routing::{PluginHooks, RouteConfig, RouteId, Router, StrategyKind};

use crate::fake_upstream::{FakeUpstream, FakeUpstreamBehavior};

const MODEL: &str = "claude-3-5-sonnet-20241022";

/// The plain estimate of this request, worked out by hand: `ceil(19 / 4) = 5` for the system
/// prompt, `ceil(13 / 4) = 4` plus 4 of framing for the message.
const REQUEST: &str = concat!(
    r#"{"model":"claude-3-5-sonnet-20241022","max_tokens":64,"system":"Answer in one word.","#,
    r#""messages":[{"role":"user","content":"Name a color."}]}"#,
);
const RAW_TOKENS: u32 = 13;
/// What the fake upstream's reply reports as input.
const REPORTED_INPUT: u64 = 10;

/// A gateway whose `/v1/messages` is the real ingress handler in front of one Anthropic-format
/// connection per upstream, tried in order, with request history written to `log`.
fn gateway(upstreams: &[&FakeUpstream], log: &Arc<RequestLog>) -> axum::Router {
    std::env::set_var("VKDG_ESTIMATE_KEY", "test-token");
    let connections: Vec<ConnectionConfig> = upstreams
        .iter()
        .enumerate()
        .map(|(index, upstream)| ConnectionConfig {
            id: ConnectionId(format!("conn-{index}")),
            provider: ProviderKind::AnthropicCompat {
                base_url: upstream.base_url.clone(),
            },
            auth: AuthKind::ApiKey {
                env_var: "VKDG_ESTIMATE_KEY".into(),
            },
            models: vec!["claude-*".into()],
            max_concurrent: 10,
            weight: 1,
            tags: vec![],
            endpoint: None,
            capabilities: Default::default(),
        })
        .collect();
    let route = RouteConfig {
        id: RouteId("claude".into()),
        match_models: vec!["claude-*".into()],
        strategy: StrategyKind::FallbackChain,
        targets: connections.iter().map(|c| c.id.clone()).collect(),
        plugin_hooks: PluginHooks::default(),
    };
    let mut registry = ProviderRegistry::empty();
    registry.register(Arc::new(AnthropicAdapter));
    let mut pipeline = PipelineState::minimal(
        Arc::new(AdmissionGuard::new(64)),
        Arc::new(Router::new(vec![route])),
        Arc::new(ConnectionCatalog::new(connections)),
        Arc::new(CredentialManager::new()),
        Arc::new(HttpClient::new()),
        Arc::new(DecisionRecordExporter::new()),
        Arc::new(registry),
    );
    pipeline.request_log = Some(Arc::clone(log));
    let state = AppState::new(ServerConfig::default()).with_pipeline(Arc::new(pipeline));
    axum::Router::new()
        .route(
            "/v1/messages",
            post(vkdg_ingress_anthropic::handle_messages),
        )
        // Auth is not under test: mount the real layer, opted out.
        .route_layer(axum::middleware::from_fn_with_state(
            vkdg_http::DataAuth::disabled(),
            vkdg_http::require_api_key,
        ))
        .with_state(state)
}

async fn post_request(app: &axum::Router) -> StatusCode {
    let request = Request::builder()
        .method(Method::POST)
        .uri("/v1/messages")
        .header("content-type", "application/json")
        .body(Body::from(REQUEST))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    // The row settles when the body has been read to its end.
    axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    status
}

/// The settled rows, oldest first, once there are `count` of them: the metering layer writes a
/// row's usage after the body has been sent.
async fn settled(log: &RequestLog, count: usize) -> Vec<RequestRecord> {
    for _ in 0..300 {
        let (mut rows, _) = log.settled(100);
        if rows.len() >= count {
            rows.reverse();
            return rows;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("{count} rows did not settle");
}

fn ok_upstream() -> FakeUpstreamBehavior {
    FakeUpstreamBehavior::AnthropicOk {
        content: "blue".into(),
    }
}

// Plausible wrong impl refuted: an estimate that is logged only after the response (so a
// request is predicted from its own count), one that rewrites the provider's usage, a
// calibration that never switches on or never says how it was made, and a measurement that is
// not carried to the statistics the console reads.
#[tokio::test]
async fn estimates_are_logged_first_measured_after_and_calibrate_the_next_requests() {
    let upstream = FakeUpstream::spawn(ok_upstream()).await;
    let log = RequestLog::new();
    let app = gateway(&[&upstream], &log);

    for sent in 1..=9 {
        assert_eq!(post_request(&app).await, StatusCode::OK);
        // One at a time: each prediction must see every earlier measurement.
        settled(&log, sent).await;
    }

    let rows = settled(&log, 9).await;
    let estimates: Vec<_> = rows
        .iter()
        .map(|row| {
            row.optimization
                .as_ref()
                .and_then(|report| report.input_estimate.clone())
                .expect("every upstream row carries its estimate")
        })
        .collect();
    for (n, estimate) in estimates.iter().enumerate() {
        assert_eq!(estimate.raw_tokens, RAW_TOKENS, "request {n}");
        assert_eq!(
            estimate.calibration_samples,
            u32::try_from(n.min(8)).unwrap(),
            "request {n} is predicted from the {n} responses before it, never its own"
        );
        assert_eq!(
            estimate.reported_tokens,
            Some(REPORTED_INPUT),
            "the provider's count lands beside the estimate"
        );
    }
    // The first eight use the plain estimate; the ninth has eight measurements to go on.
    for estimate in &estimates[..8] {
        assert_eq!(
            (estimate.method.as_str(), estimate.tokens),
            (ESTIMATE_BYTES_PER_4, RAW_TOKENS)
        );
    }
    let ninth = &estimates[8];
    assert_eq!(ninth.method, ESTIMATE_PROVIDER_CALIBRATED);
    assert_eq!(
        u64::from(ninth.tokens),
        REPORTED_INPUT,
        "the learned 10/13 ratio applied to the same request"
    );

    // Usage is what the provider said, whatever was estimated.
    for row in &rows {
        assert_eq!(
            (row.input_tokens, row.output_tokens),
            (Some(REPORTED_INPUT), Some(20))
        );
        assert_eq!(
            row.optimization
                .as_ref()
                .and_then(|report| report.upstream_model.as_deref()),
            Some(MODEL)
        );
    }

    // What the console reads: eight plain estimates that overshot by 30 %, then one
    // calibrated prediction that was exact.
    let stats = summarize(&rows, 100, false, 10).input_estimates;
    assert_eq!((stats.requests, stats.paired, stats.unknown), (9, 9, 0));
    assert_eq!((stats.fallback.paired, stats.calibrated.paired), (8, 1));
    assert_eq!(stats.fallback.raw.overestimated, 8);
    assert_eq!(stats.calibrated.raw.overestimated, 1);
    assert_eq!(
        stats.calibrated.predicted.median_abs_error,
        Some(0.0),
        "the prediction was exact; the raw estimate was not"
    );
}

// Plausible wrong impl refuted: a failover that predicts, or credits what it learns, for the
// connection that answered 429 instead of the one that served. The first connection fails
// every request; the second serves it.
#[tokio::test]
async fn a_failover_is_predicted_and_credited_for_the_connection_that_served() {
    let limited = FakeUpstream::spawn(FakeUpstreamBehavior::AnthropicOk429).await;
    let healthy = FakeUpstream::spawn(ok_upstream()).await;
    let log = RequestLog::new();
    let app = gateway(&[&limited, &healthy], &log);

    assert_eq!(post_request(&app).await, StatusCode::OK);
    assert_eq!(
        limited.call_count(),
        1,
        "the first connection is tried first"
    );
    assert_eq!(
        healthy.call_count(),
        1,
        "the request failed over to the second"
    );

    let row = settled(&log, 1).await.remove(0);
    assert_eq!(row.connection_id.as_deref(), Some("conn-1"));
    let estimate = row
        .optimization
        .and_then(|report| report.input_estimate)
        .expect("the attempt that served logged an estimate");
    assert_eq!(estimate.reported_tokens, Some(REPORTED_INPUT));

    let key = row.key_id.expect("the row names its key");
    let taught = |connection: &str| {
        log.predict_input(&key, connection, MODEL, RAW_TOKENS)
            .calibration_samples
    };
    assert_eq!(
        taught("conn-1"),
        1,
        "the serving connection learned from it"
    );
    assert_eq!(
        taught("conn-0"),
        0,
        "the connection that failed learned nothing"
    );
}
