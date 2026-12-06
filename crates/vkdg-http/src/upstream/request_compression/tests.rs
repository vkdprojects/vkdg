use std::io::Read;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{ConnectInfo, State};
use axum::routing::post;
use flate2::read::GzDecoder;
use http::{Method, StatusCode};
use tokio::sync::mpsc;

use super::*;
use crate::upstream::{HttpClient, UpstreamRequest, UpstreamResponse};

fn plain(encoded: &[u8]) -> Vec<u8> {
    let mut decoded = Vec::new();
    GzDecoder::new(encoded).read_to_end(&mut decoded).unwrap();
    decoded
}

// Refutes off-by-one threshold selection and any change to JSON, Unicode or cache breakpoints.
#[tokio::test]
async fn threshold_and_large_json_preserve_exact_bytes() {
    for size in [1023, 1024, INLINE_BYTES, INLINE_BYTES + 1] {
        let original = Bytes::from(vec![b'x'; size]);
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        headers.insert(header::CONTENT_LENGTH, size.into());
        let encoded = encode(original.clone(), &mut headers, true).await.unwrap();
        if size < MIN_BYTES {
            assert_eq!(encoded.body, original);
            assert!(encoded.original.is_none());
            assert!(!headers.contains_key(header::CONTENT_ENCODING));
            assert_eq!(headers[header::CONTENT_LENGTH], size.to_string());
        } else {
            assert_eq!(plain(&encoded.body), original);
            assert!(encoded.body.len() < original.len());
            assert_eq!(encoded.original, Some(original));
            assert_eq!(headers[header::CONTENT_ENCODING], "gzip");
            assert!(!headers.contains_key(header::CONTENT_LENGTH));
            assert_eq!(headers[header::CONTENT_TYPE], "application/json");
        }
    }
    let original = agent_body();
    assert!(original.len() > INLINE_BYTES);
    let started = Instant::now();
    let encoded = encode(original.clone(), &mut HeaderMap::new(), true)
        .await
        .unwrap();
    assert_eq!(plain(&encoded.body), original);
    eprintln!(
        "gzip synthetic agent JSON: {} -> {} bytes; {:?}",
        original.len(),
        encoded.body.len(),
        started.elapsed()
    );
}

// Refutes double encoding and a kill switch that changes headers but still compresses the body.
#[tokio::test]
async fn disabled_or_already_encoded_requests_stay_unchanged() {
    for (enabled, coding) in [
        (false, None),
        (true, Some("gzip")),
        (true, Some("zstd")),
        (true, Some("identity")),
    ] {
        let original = Bytes::from(vec![b'x'; 2048]);
        let mut headers = HeaderMap::new();
        if let Some(coding) = coding {
            headers.insert(header::CONTENT_ENCODING, HeaderValue::from_static(coding));
        }
        headers.insert(header::CONTENT_LENGTH, HeaderValue::from_static("2048"));
        let before = headers.clone();
        let encoded = encode(original.clone(), &mut headers, enabled)
            .await
            .unwrap();
        assert_eq!(encoded.body, original);
        assert!(encoded.original.is_none());
        assert_eq!(headers, before);
    }
}

// Refutes emitting a larger gzip body or failing a valid request when output hits its bound.
#[tokio::test]
async fn incompressible_body_is_not_expanded_or_rejected() {
    let mut state = 0x1234_5678_u32;
    let body: Vec<u8> = (0..8192)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state.to_le_bytes()[0]
        })
        .collect();
    let original = Bytes::from(body);
    let mut headers = HeaderMap::new();
    let encoded = encode(original.clone(), &mut headers, true).await.unwrap();
    assert_eq!(encoded.body, original);
    assert!(encoded.original.is_none());
    assert!(!headers.contains_key(header::CONTENT_ENCODING));
}

fn agent_body() -> Bytes {
    Bytes::from(serde_json::to_vec(&serde_json::json!({
        "model": "claude-sonnet-5-5",
        "stream": true,
        "system": [{"type":"text","text":"Preserve tools and context.","cache_control":{"type":"ephemeral","ttl":"1h"}}],
        "messages": [{"role":"user","content":[{"type":"tool_result","tool_use_id":"call_1","content":"ação 🦀 code output\n".repeat(8192)}]}]
    })).unwrap())
}

struct Captured {
    headers: HeaderMap,
    body: Bytes,
    source: IpAddr,
}

#[derive(Clone)]
struct FixtureState {
    statuses: Vec<u16>,
    response: Bytes,
    calls: Arc<AtomicUsize>,
    captured: mpsc::Sender<Captured>,
}

struct Fixture {
    url: String,
    calls: Arc<AtomicUsize>,
    received: mpsc::Receiver<Captured>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Fixture {
    async fn start(statuses: &[u16], response: &'static [u8]) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1/messages", listener.local_addr().unwrap());
        let (tx, received) = mpsc::channel(4);
        let calls = Arc::new(AtomicUsize::new(0));
        let state = FixtureState {
            statuses: statuses.to_vec(),
            response: Bytes::from_static(response),
            calls: Arc::clone(&calls),
            captured: tx,
        };
        let app = axum::Router::new()
            .route("/v1/messages", post(capture))
            .with_state(state);
        let task = tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });
        Self {
            url,
            calls,
            received,
            task,
        }
    }

    async fn next(&mut self) -> Captured {
        tokio::time::timeout(Duration::from_secs(2), self.received.recv())
            .await
            .unwrap()
            .unwrap()
    }
}

async fn capture(
    State(state): State<FixtureState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> (StatusCode, [(http::HeaderName, &'static str); 1], Bytes) {
    let index = state.calls.fetch_add(1, Ordering::SeqCst);
    state
        .captured
        .try_send(Captured {
            headers,
            body,
            source: peer.ip(),
        })
        .unwrap();
    let status = state.statuses.get(index).copied().unwrap_or(500);
    (
        StatusCode::from_u16(status).unwrap(),
        [(header::CONTENT_TYPE, "text/event-stream")],
        state.response,
    )
}

fn request(url: &str, body: Bytes) -> UpstreamRequest {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    headers.insert(header::CONTENT_LENGTH, body.len().into());
    headers.insert("x-api-key", HeaderValue::from_static("fixture-secret"));
    UpstreamRequest {
        method: Method::POST,
        url: url.into(),
        headers,
        body,
        source: None,
        request_gzip: true,
    }
}

fn client() -> HttpClient {
    let mut client = HttpClient::new();
    // No process-global environment mutation: tests remain parallel-safe.
    client.request_gzip_enabled = true;
    client
}

// Refutes compressing only client ingress, stale Content-Length, or rewriting/buffering SSE.
#[tokio::test]
async fn actual_upload_is_gzip_and_response_stream_is_unchanged() {
    use futures::StreamExt;
    let expected = b"data: {\"text\":\"ok\"}\n\ndata: [DONE]\n\n";
    let mut fixture = Fixture::start(&[200], expected).await;
    let original = agent_body();
    let response = client()
        .send(request(&fixture.url, original.clone()), true)
        .await
        .unwrap();
    let UpstreamResponse::Streaming { mut body, .. } = response else {
        panic!("expected streaming response")
    };
    let mut received = Vec::new();
    while let Some(chunk) = body.next().await {
        received.extend_from_slice(&chunk.unwrap());
    }
    assert_eq!(received, expected);
    let sent = fixture.next().await;
    assert_eq!(sent.headers[header::CONTENT_ENCODING], "gzip");
    assert_eq!(
        sent.headers[header::CONTENT_LENGTH],
        sent.body.len().to_string()
    );
    assert_eq!(sent.headers["x-api-key"], "fixture-secret");
    assert_eq!(plain(&sent.body), original);
    assert_eq!(fixture.calls.load(Ordering::SeqCst), 1);
    assert_eq!(sent.source, IpAddr::from([127, 0, 0, 1]));
}

// Refutes bypassing the kill switch or compressing an adapter that did not opt in.
#[tokio::test]
async fn transport_switch_and_adapter_opt_out_send_identity() {
    for (enabled, opt_in) in [(false, true), (true, false)] {
        let mut fixture = Fixture::start(&[200], b"{}").await;
        let mut client = client();
        client.request_gzip_enabled = enabled;
        let original = agent_body();
        let mut req = request(&fixture.url, original.clone());
        req.request_gzip = opt_in;
        client.send(req, false).await.unwrap();
        let sent = fixture.next().await;
        assert_eq!(sent.body, original);
        assert!(!sent.headers.contains_key(header::CONTENT_ENCODING));
        assert_eq!(fixture.calls.load(Ordering::SeqCst), 1);
    }
}

// Refutes broad retries on ambiguous failures, stale gzip headers on fallback, and retry loops.
#[tokio::test]
async fn only_415_gets_one_identity_retry() {
    for statuses in [
        vec![415, 200],
        vec![415, 415],
        vec![400],
        vec![401],
        vec![403],
        vec![429],
        vec![500],
    ] {
        let mut fixture = Fixture::start(&statuses, b"{}").await;
        let original = agent_body();
        let result = client()
            .send(request(&fixture.url, original.clone()), false)
            .await;
        let last = *statuses.last().unwrap();
        match result {
            Ok(UpstreamResponse::Complete { status, body }) if last == 200 => {
                assert_eq!(status, 200);
                assert_eq!(body, Bytes::from_static(b"{}"));
            }
            Err(VkdgError::UpstreamError { code, .. }) => assert_eq!(code, last),
            _ => panic!("unexpected result for {statuses:?}"),
        }
        assert_eq!(fixture.calls.load(Ordering::SeqCst), statuses.len());
        let first = fixture.next().await;
        assert_eq!(first.headers[header::CONTENT_ENCODING], "gzip");
        assert_eq!(plain(&first.body), original);
        if statuses.len() == 2 {
            let second = fixture.next().await;
            assert!(!second.headers.contains_key(header::CONTENT_ENCODING));
            assert_eq!(
                second.headers[header::CONTENT_LENGTH],
                original.len().to_string()
            );
            assert_eq!(second.body, original);
            assert_eq!(second.headers["x-api-key"], first.headers["x-api-key"]);
            assert_eq!(second.source, first.source);
        }
    }
}

// Refutes a fallback that accidentally uses the host's default source instead of the account's.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn gzip_and_identity_retry_keep_the_assigned_source() {
    let mut fixture = Fixture::start(&[415, 200], b"{}").await;
    let mut req = request(&fixture.url, agent_body());
    req.source = Some(IpAddr::from([127, 0, 0, 3]));
    client().send(req, false).await.unwrap();
    for _ in 0..2 {
        assert_eq!(fixture.next().await.source, IpAddr::from([127, 0, 0, 3]));
    }
}
