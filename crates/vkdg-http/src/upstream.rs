// Upstream HTTP client — wraps reqwest for forwarding requests to AI providers.

mod request_compression;

use std::net::IpAddr;
use std::pin::Pin;
use std::time::Duration;

use bytes::Bytes;
use futures::Stream;
use http::{HeaderMap, Method};

use vkdg_connections::{error_chain, Credential, SourceClients};
use vkdg_core::VkdgError;
use vkdg_provider_sdk::PreparedRequest;

// ── Request / Response types ──────────────────────────────────────────────────

pub struct UpstreamRequest {
    pub method: Method,
    pub url: String,
    pub headers: HeaderMap,
    pub body: Bytes,
    pub request_gzip: bool,
    /// Local address the connection must leave from: the account's `outbound_ip`. `None` is the
    /// host's default route. An assigned source is never abandoned for it: when the address
    /// cannot be used the request fails.
    pub source: Option<IpAddr>,
}

impl UpstreamRequest {
    /// The POST an adapter prepared, bound to the source address assigned to `credential`'s
    /// account.
    ///
    /// The one way the pipeline builds a provider request, so no send path (single, fusion or
    /// chain) can forget the account's egress. An assignment that cannot be read fails here,
    /// before any connection: an account pinned to an address must not leave from another.
    pub fn post(prepared: PreparedRequest, credential: &Credential) -> Result<Self, VkdgError> {
        let source = credential
            .outbound_ip()
            .map_err(|e| VkdgError::UpstreamError {
                code: 0,
                message: format!("outbound source unusable, nothing was sent: {e}"),
                retry_after: None,
            })?;
        Ok(Self {
            method: Method::POST,
            url: prepared.url,
            headers: prepared.headers,
            body: prepared.body,
            source,
            request_gzip: prepared.request_gzip,
        })
    }
}

pub enum UpstreamResponse {
    Complete {
        status: u16,
        body: Bytes,
    },
    Streaming {
        status: u16,
        body: Pin<Box<dyn Stream<Item = Result<Bytes, std::io::Error>> + Send>>,
    },
}

// ── Client ────────────────────────────────────────────────────────────────────

/// Forwards requests to providers, with one connection pool per source address.
///
/// An account the operator pinned to a local address (`outbound_ip`) leaves from exactly that
/// address: its requests run on a client bound to it, and a connection opened from one source is
/// never reused for another. Unassigned accounts share the default-route client. Clients are
/// built on first use and reused, so a send costs a lookup, not a new client.
///
/// Redirects are never followed: a 3xx is returned as the failure it is, so a credential header
/// (`x-api-key`) is never replayed to another host.
pub struct HttpClient {
    clients: SourceClients,
    /// Startup kill switch; adapters still decide which endpoints support gzip.
    request_gzip_enabled: bool,
}

impl HttpClient {
    /// Bounds TCP connect + TLS handshake + DNS resolution — the phase before
    /// any upstream byte has been sent. It intentionally does NOT bound the
    /// request as a whole: this gateway streams SSE responses that can
    /// legitimately run for minutes, so a blanket `.timeout()` would sever a
    /// healthy stream mid-flight. nginx in front of this gateway makes the
    /// same choice (`proxy_connect_timeout 30s`, `proxy_read_timeout 3600s`).
    ///
    /// Without this, a stalled DNS resolution or unreachable host falls back
    /// to the OS/libc default (glibc's resolver gives up after ~5s per
    /// nameserver) — unbounded from vkdg's point of view, and unobserved. 10s
    /// is generous for connect+TLS to a healthy provider and still fails fast
    /// when the network is broken.
    pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

    pub fn new() -> Self {
        Self::with_connect_timeout(Self::DEFAULT_CONNECT_TIMEOUT)
    }

    /// Same as [`Self::new`] with an explicit connect timeout. Exists so
    /// tests can use a short bound instead of waiting out the production
    /// default against an unroutable address.
    pub fn with_connect_timeout(connect_timeout: Duration) -> Self {
        let clients = SourceClients::new(connect_timeout);
        // Built now rather than on the first request, so a broken TLS stack stops startup.
        clients.get(None).expect("failed to build reqwest client");
        Self {
            clients,
            request_gzip_enabled: std::env::var("VKDG_UPSTREAM_GZIP").as_deref() != Ok("0"),
        }
    }

    /// Send an upstream request.
    ///
    /// - `streaming = false`: collect the entire body into `UpstreamResponse::Complete`.
    /// - `streaming = true`:  return `UpstreamResponse::Streaming` with the body as a
    ///   lazy byte stream; the caller is responsible for driving it.
    ///
    /// Non-2xx responses always return `Err(VkdgError::UpstreamError)`.
    pub async fn send(
        &self,
        req: UpstreamRequest,
        streaming: bool,
    ) -> Result<UpstreamResponse, VkdgError> {
        // Convert http::HeaderMap → reqwest::header::HeaderMap.
        // Both are re-exports of the same `http` crate type in reqwest 0.12, so
        // we can convert field-by-field to avoid any version mismatch.
        let mut reqwest_headers = reqwest::header::HeaderMap::new();
        for (name, value) in &req.headers {
            let name_str = name.as_str();
            if let (Ok(k), Ok(v)) = (
                reqwest::header::HeaderName::from_bytes(name_str.as_bytes()),
                reqwest::header::HeaderValue::from_bytes(value.as_bytes()),
            ) {
                reqwest_headers.insert(k, v);
            }
        }

        let encoded = request_compression::encode(
            req.body,
            &mut reqwest_headers,
            req.request_gzip && self.request_gzip_enabled,
        )
        .await?;

        let reqwest_method = reqwest::Method::from_bytes(req.method.as_str().as_bytes())
            .map_err(|e| VkdgError::Internal(format!("invalid method: {e}")))?;

        let source = req.source;
        let client = self.clients.get(source)?;
        // Retain only a cheap Bytes reference for an explicit encoding rejection.
        // Never replay ambiguous failures: the provider may have accepted billable work.
        let identity_retry = encoded.original.map(|body| {
            let mut headers = reqwest_headers.clone();
            headers.remove(http::header::CONTENT_ENCODING);
            headers.remove(http::header::CONTENT_LENGTH);
            client
                .request(reqwest_method.clone(), &req.url)
                .headers(headers)
                .body(body)
        });
        let mut resp = client
            .request(reqwest_method, &req.url)
            .headers(reqwest_headers)
            .body(encoded.body)
            .send()
            .await
            .map_err(|e| VkdgError::UpstreamError {
                code: 0,
                message: send_failure(&e, source),
                retry_after: None,
            })?;

        if resp.status() == reqwest::StatusCode::UNSUPPORTED_MEDIA_TYPE {
            if let Some(retry) = identity_retry {
                tracing::warn!(
                    event = "upstream_request_gzip_rejected",
                    "upstream rejected gzip with 415; retrying once without compression"
                );
                drop(resp);
                resp = retry.send().await.map_err(|e| VkdgError::UpstreamError {
                    code: 0,
                    message: send_failure(&e, source),
                    retry_after: None,
                })?;
            }
        }

        let status = resp.status().as_u16();

        if !(200..300).contains(&status) {
            let retry_after = resp
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse().ok());
            // Collect error body for the message (bounded read — 4 KiB).
            let body_bytes = resp.bytes().await.unwrap_or_default();
            let message =
                String::from_utf8_lossy(&body_bytes[..body_bytes.len().min(4096)]).into_owned();
            // Budget exhaustion is account capacity, not an invalid prompt.
            // Normalize before dispatch-specific handling on every HTTP path.
            let (status, retry_after) =
                crate::upstream_budget::classify(status, &message, retry_after, chrono::Utc::now());
            return Err(VkdgError::UpstreamError {
                code: status,
                message,
                retry_after,
            });
        }

        if streaming {
            use futures::StreamExt;

            let byte_stream = resp
                .bytes_stream()
                .map(|r| r.map_err(|e| std::io::Error::other(e.to_string())));
            Ok(UpstreamResponse::Streaming {
                status,
                body: Box::pin(byte_stream),
            })
        } else {
            let body = resp.bytes().await.map_err(|e| VkdgError::UpstreamError {
                code: status,
                message: format!("body read error: {e}"),
                retry_after: None,
            })?;
            Ok(UpstreamResponse::Complete { status, body })
        }
    }
}

impl Default for HttpClient {
    fn default() -> Self {
        Self::new()
    }
}

/// Classifies a failed `send()` so operators see *why* the connection never
/// opened instead of an opaque "connection error". Distinguishes the phase
/// before any upstream byte arrived: DNS/connect refusal, a connect/handshake
/// timeout (including the `connect_timeout` configured above), or some other
/// transport failure (e.g. TLS negotiation). Deliberately does not invent a
/// new HTTP status — callers still map this through `UpstreamError{code: 0}`.
fn connect_error_kind(e: &reqwest::Error) -> &'static str {
    if e.is_timeout() {
        "connect timeout"
    } else if e.is_connect() {
        "dns/connect failure"
    } else {
        "connection error"
    }
}

/// Why a send never produced a response, as the message of its `UpstreamError`.
///
/// A request bound to an assigned source names it and carries the transport causes: an address
/// this host does not own fails to bind, and only the causes say so. Unassigned requests read as
/// they always have.
fn send_failure(e: &reqwest::Error, source: Option<IpAddr>) -> String {
    let kind = connect_error_kind(e);
    match source {
        None => format!("{kind}: {e}"),
        Some(ip) => format!("{kind} via outbound source {ip}: {}", error_chain(e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Refutes an implementation that leaves the reqwest client with no
    /// connect timeout (today's production bug): against an address that
    /// never responds (RFC 5737 documentation range, guaranteed unroutable
    /// from this process), `send()` must fail at approximately the configured
    /// bound rather than hanging indefinitely or waiting out an OS/libc
    /// default the test does not control.
    #[tokio::test(flavor = "multi_thread")]
    async fn connect_timeout_bounds_an_unroutable_address() {
        let client = HttpClient::with_connect_timeout(Duration::from_millis(300));
        let req = UpstreamRequest {
            method: Method::POST,
            // TEST-NET-1: reserved for documentation, never routed on the
            // public internet or in CI sandboxes — connection attempts hang
            // rather than being refused, which is what makes it a faithful
            // stand-in for a stalled DNS/connect phase.
            url: "http://192.0.2.1:8443/v1/messages".to_string(),
            headers: HeaderMap::new(),
            body: Bytes::new(),
            source: None,
            request_gzip: false,
        };

        let started = std::time::Instant::now();
        let result = client.send(req, false).await;
        let elapsed = started.elapsed();

        match result {
            Err(VkdgError::UpstreamError { code, message, .. }) => {
                assert!(
                    elapsed < Duration::from_secs(2),
                    "connect_timeout(300ms) must bound the attempt; took {elapsed:?} \
                     instead — this would be an implementation with no connect timeout \
                     at all, which is the bug this test exists to catch"
                );
                assert_eq!(
                    code, 0,
                    "a connect failure never reaches an upstream status"
                );
                assert!(
                    message.contains("connect timeout") || message.contains("dns/connect"),
                    "message should classify the failure instead of a bare \
                     opaque string: {message:?}"
                );
            }
            Err(other) => panic!("expected UpstreamError, got {other:?}"),
            Ok(_) => panic!("connecting to an unroutable address must fail, not succeed"),
        }
    }

    /// Refutes an implementation that applies a blanket total-request timeout
    /// (the dangerous regression this change must avoid): a slow *body*
    /// arriving well past the connect timeout, after the connection and
    /// headers succeed immediately, must still be read to completion.
    #[tokio::test(flavor = "multi_thread")]
    async fn slow_streaming_body_is_not_cut_by_connect_timeout() {
        use std::convert::Infallible;

        use http_body_util::StreamBody;
        use hyper::body::Frame;
        use hyper::service::service_fn;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let connect_timeout = Duration::from_millis(300);
        // Total delay across the streamed chunks comfortably exceeds the
        // connect timeout: a regression that wraps the whole request in
        // `.timeout(connect_timeout)` would sever this stream early.
        let chunk_delay = connect_timeout * 4;

        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let io = hyper_util::rt::TokioIo::new(stream);
            let service = service_fn(move |_req: hyper::Request<hyper::body::Incoming>| {
                let chunk_delay = chunk_delay;
                async move {
                    let (tx, rx) =
                        tokio::sync::mpsc::channel::<Result<Frame<Bytes>, Infallible>>(4);
                    tokio::spawn(async move {
                        for chunk in [&b"chunk-one"[..], &b"chunk-two"[..], &b"chunk-three"[..]] {
                            tokio::time::sleep(chunk_delay).await;
                            if tx
                                .send(Ok(Frame::data(Bytes::from_static(chunk))))
                                .await
                                .is_err()
                            {
                                return;
                            }
                        }
                    });
                    let stream = tokio_stream::wrappers::ReceiverStream::new(rx);
                    Ok::<_, Infallible>(hyper::Response::new(StreamBody::new(stream)))
                }
            });
            let _ = hyper::server::conn::http1::Builder::new()
                .serve_connection(io, service)
                .await;
        });

        let client = HttpClient::with_connect_timeout(connect_timeout);
        let req = UpstreamRequest {
            method: Method::GET,
            url: format!("http://{addr}/stream"),
            headers: HeaderMap::new(),
            body: Bytes::new(),
            source: None,
            request_gzip: false,
        };

        let started = std::time::Instant::now();
        let resp = client
            .send(req, true)
            .await
            .expect("connect succeeds immediately; only the body trickles in slowly");

        let collected = match resp {
            UpstreamResponse::Streaming { body, .. } => {
                use futures::StreamExt;
                body.map(|r| r.expect("stream chunk"))
                    .collect::<Vec<Bytes>>()
                    .await
            }
            UpstreamResponse::Complete { .. } => panic!("expected a streaming response"),
        };
        let elapsed = started.elapsed();

        let full: Vec<u8> = collected.into_iter().flatten().collect();
        assert_eq!(
            full, b"chunk-onechunk-twochunk-three",
            "the full slow stream must arrive intact"
        );
        assert!(
            elapsed
                >= (chunk_delay * 3)
                    .checked_sub(Duration::from_millis(50))
                    .unwrap(),
            "the stream must not be cut short by the connect timeout; only \
             {elapsed:?} elapsed for a body that takes {:?} to fully arrive",
            chunk_delay * 3
        );
    }

    // Refutes a parser never wired into HTTP: a real budget 400 must become
    // retryable capacity, while an invalid payload 400 stays a client error.
    #[tokio::test]
    async fn http_budget_refusals_are_capacity_errors_but_invalid_payloads_are_not() {
        let reset = chrono::Utc::now() + chrono::Duration::days(29);
        let budget = serde_json::json!({
            "type": "error",
            "error": {
                "type": "invalid_request_error",
                "message": format!(
                    "You have reached your specified workspace API usage limits. You will regain access on {} UTC.",
                    reset.format("%Y-%m-%d at %H:%M:%S")
                )
            }
        });
        let invalid = serde_json::json!({
            "type": "error",
            "error": {
                "type": "invalid_request_error",
                "message": "messages.0.content: Input should be a valid list"
            }
        });
        for (body, expected) in [(budget, 402), (invalid, 400)] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let body = body.to_string();
            tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let service = hyper::service::service_fn(move |_| {
                    let body = body.clone();
                    async move {
                        Ok::<_, std::convert::Infallible>(
                            hyper::Response::builder()
                                .status(400)
                                .body(http_body_util::Full::new(Bytes::from(body)))
                                .unwrap(),
                        )
                    }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(hyper_util::rt::TokioIo::new(stream), service)
                    .await;
            });
            let before = chrono::Utc::now();
            let error = HttpClient::new()
                .send(request(&format!("http://{addr}/"), None), true)
                .await;
            let after = chrono::Utc::now();
            match error {
                Err(VkdgError::UpstreamError {
                    code,
                    message,
                    retry_after,
                }) => {
                    assert_eq!(code, expected);
                    if expected == 402 {
                        let wait = retry_after.expect("the reported reset must survive");
                        let duration = chrono::Duration::seconds(i64::from(wait));
                        assert!(before + duration <= reset);
                        assert!(after + duration + chrono::Duration::seconds(1) >= reset);
                        assert!(message.contains("workspace API usage limits"));
                    } else {
                        assert_eq!(retry_after, None);
                        assert!(message.contains("valid list"));
                    }
                }
                _ => panic!("an upstream 400 must fail before opening a response stream"),
            }
        }
    }

    // ── Per-account egress ────────────────────────────────────────────────────────────────────
    //
    // Linux answers for the whole 127.0.0.0/8 block, so 127.0.0.2 and 127.0.0.3 are two distinct,
    // bindable source addresses with no setup, and the upstream sees which one connected.

    use std::collections::HashMap;
    use std::net::SocketAddr;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    /// A loopback upstream that answers every request with the address it was reached from and
    /// counts the connections it accepted.
    struct PeerEcho {
        addr: SocketAddr,
        accepted: Arc<AtomicUsize>,
    }

    impl PeerEcho {
        async fn start(bind: &str) -> Self {
            let listener = tokio::net::TcpListener::bind(bind).await.unwrap();
            let addr = listener.local_addr().unwrap();
            let accepted = Arc::new(AtomicUsize::new(0));
            let counter = Arc::clone(&accepted);
            tokio::spawn(async move {
                while let Ok((stream, peer)) = listener.accept().await {
                    counter.fetch_add(1, Ordering::SeqCst);
                    let service = hyper::service::service_fn(
                        move |_req: hyper::Request<hyper::body::Incoming>| async move {
                            Ok::<_, std::convert::Infallible>(hyper::Response::new(
                                http_body_util::Full::new(Bytes::from(peer.ip().to_string())),
                            ))
                        },
                    );
                    tokio::spawn(async move {
                        let _ = hyper::server::conn::http1::Builder::new()
                            .serve_connection(hyper_util::rt::TokioIo::new(stream), service)
                            .await;
                    });
                }
            });
            Self { addr, accepted }
        }

        fn url(&self) -> String {
            format!("http://{}/", self.addr)
        }

        fn accepted(&self) -> usize {
            self.accepted.load(Ordering::SeqCst)
        }
    }

    fn request(url: &str, source: Option<IpAddr>) -> UpstreamRequest {
        UpstreamRequest {
            method: Method::GET,
            url: url.to_owned(),
            headers: HeaderMap::new(),
            body: Bytes::new(),
            source,
            request_gzip: false,
        }
    }

    fn prepared(url: &str) -> PreparedRequest {
        PreparedRequest {
            url: url.to_owned(),
            headers: HeaderMap::new(),
            body: Bytes::new(),
            is_streaming: false,
            request_gzip: false,
        }
    }

    fn credential_with(extra: &[(&str, &str)]) -> Credential {
        Credential {
            token: "test-token".into(),
            extra: Arc::new(
                extra
                    .iter()
                    .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                    .collect::<HashMap<_, _>>(),
            ),
        }
    }

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    async fn peer_seen(client: &HttpClient, url: &str, source: Option<IpAddr>) -> String {
        match client
            .send(request(url, source), false)
            .await
            .expect("the upstream answers")
        {
            UpstreamResponse::Complete { body, .. } => String::from_utf8_lossy(&body).into_owned(),
            UpstreamResponse::Streaming { .. } => panic!("a buffered send returns the whole body"),
        }
    }

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    fn expected_peer(source: Option<IpAddr>) -> String {
        source.map_or_else(|| "127.0.0.1".to_owned(), |ip| ip.to_string())
    }

    // Refutes a client that ignores the request's source, or pools connections across sources: a
    // connection one account opened would serve another account's request and the upstream would
    // see the wrong address. Alternating one at a time puts each source's idle connection in front
    // of the next source; the concurrent wave races the first build of every client. Unassigned
    // requests must keep the default route (127.0.0.1 to a loopback host).
    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn every_source_keeps_its_own_address_under_pooling_and_concurrency() {
        let server = PeerEcho::start("127.0.0.1:0").await;
        let url = server.url();
        let client = Arc::new(HttpClient::new());
        let sources = [
            Some(IpAddr::V4(std::net::Ipv4Addr::new(127, 0, 0, 2))),
            Some(IpAddr::V4(std::net::Ipv4Addr::new(127, 0, 0, 3))),
            None,
        ];

        for round in 0..6 {
            for source in sources {
                assert_eq!(
                    peer_seen(&client, &url, source).await,
                    expected_peer(source),
                    "round {round}, source {source:?}"
                );
            }
        }

        let mut wave = Vec::new();
        for i in 0..60 {
            let client = Arc::clone(&client);
            let url = url.clone();
            let source = sources[i % sources.len()];
            wave.push(tokio::spawn(async move {
                (source, peer_seen(&client, &url, source).await)
            }));
        }
        for task in wave {
            let (source, peer) = task.await.unwrap();
            assert_eq!(peer, expected_peer(source), "concurrent, source {source:?}");
        }
    }

    // Refutes falling back to the default route when an assigned source cannot be used: every
    // variant must fail as an upstream error that says why, and the upstream must see nothing.
    #[tokio::test]
    async fn an_unusable_source_fails_without_reaching_the_upstream() {
        let server = PeerEcho::start("127.0.0.1:0").await;
        let url = server.url();
        let client = HttpClient::with_connect_timeout(Duration::from_secs(2));

        // An address this host does not own (TEST-NET-1): binding it fails at connect time.
        let foreign: IpAddr = "192.0.2.77".parse().unwrap();
        match client.send(request(&url, Some(foreign)), false).await {
            Err(VkdgError::UpstreamError {
                code: 0, message, ..
            }) => {
                assert!(message.contains("outbound source 192.0.2.77"), "{message}");
                assert!(message.contains("tcp bind local error"), "{message}");
            }
            Err(other) => panic!("expected a connect failure, got {other:?}"),
            Ok(_) => panic!("an unbindable source must not reach the upstream"),
        }

        // A stored value that is not an address never reaches `send`: building the request fails.
        for bad in ["not-an-ip", "", "0.0.0.0"] {
            let credential = credential_with(&[("outbound_ip", bad)]);
            match UpstreamRequest::post(prepared(&url), &credential) {
                Err(VkdgError::UpstreamError {
                    code: 0, message, ..
                }) => assert!(message.contains("outbound"), "{bad:?}: {message}"),
                Err(other) => panic!("{bad:?}: expected an egress failure, got {other:?}"),
                Ok(_) => panic!("{bad:?} must not build a request"),
            }
        }

        assert_eq!(server.accepted(), 0, "nothing may leave by another address");
    }

    // Refutes a request builder that drops the credential's assignment (the pipeline would send
    // every account out through the default route) or invents one for an unassigned account.
    #[test]
    fn post_takes_the_source_from_the_credential() {
        let assigned = credential_with(&[("outbound_ip", "172.30.226.2")]);
        let req = UpstreamRequest::post(prepared("http://upstream.test/"), &assigned).unwrap();
        assert_eq!(req.source, Some("172.30.226.2".parse().unwrap()));
        assert_eq!(req.method, Method::POST);
        assert_eq!(req.url, "http://upstream.test/");

        let unassigned =
            UpstreamRequest::post(prepared("http://upstream.test/"), &Credential::bearer("k"))
                .unwrap();
        assert_eq!(unassigned.source, None);
    }

    // Refutes a client bound to one address family reaching the other on a dual-stack host (an
    // IPv4 account leaving over IPv6, or the reverse): neither may connect, and neither upstream
    // may see a connection. Skipped where the host has no IPv6 loopback.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_source_never_reaches_the_other_address_family() {
        if tokio::net::TcpListener::bind("[::1]:0").await.is_err() {
            eprintln!("skipped: this host has no IPv6 loopback");
            return;
        }
        let v6 = PeerEcho::start("[::1]:0").await;
        let v4 = PeerEcho::start("127.0.0.1:0").await;
        let client = HttpClient::with_connect_timeout(Duration::from_secs(2));
        let v4_source = IpAddr::V4(std::net::Ipv4Addr::new(127, 0, 0, 2));
        let v6_source = IpAddr::V6(std::net::Ipv6Addr::LOCALHOST);

        let crossed_to_v6 = client
            .send(request(&v6.url(), Some(v4_source)), false)
            .await;
        assert!(
            crossed_to_v6.is_err(),
            "an IPv4 source must not reach an IPv6 upstream"
        );
        let crossed_to_v4 = client
            .send(request(&v4.url(), Some(v6_source)), false)
            .await;
        assert!(
            crossed_to_v4.is_err(),
            "an IPv6 source must not reach an IPv4 upstream"
        );
        assert_eq!(
            v6.accepted() + v4.accepted(),
            0,
            "no request may cross families"
        );

        // Controls: each source does reach its own family.
        assert_eq!(peer_seen(&client, &v6.url(), Some(v6_source)).await, "::1");
        assert_eq!(
            peer_seen(&client, &v4.url(), Some(v4_source)).await,
            "127.0.0.2"
        );
    }

    /// A loopback server that answers every request with a 302 to `location`.
    struct Redirector {
        addr: SocketAddr,
    }

    impl Redirector {
        async fn start(location: String) -> Self {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    let location = location.clone();
                    let service = hyper::service::service_fn(
                        move |_req: hyper::Request<hyper::body::Incoming>| {
                            let location = location.clone();
                            async move {
                                Ok::<_, std::convert::Infallible>(
                                    hyper::Response::builder()
                                        .status(302)
                                        .header("location", location)
                                        .body(http_body_util::Full::new(Bytes::new()))
                                        .unwrap(),
                                )
                            }
                        },
                    );
                    tokio::spawn(async move {
                        let _ = hyper::server::conn::http1::Builder::new()
                            .serve_connection(hyper_util::rt::TokioIo::new(stream), service)
                            .await;
                    });
                }
            });
            Self { addr }
        }

        fn url(&self) -> String {
            format!("http://{}/", self.addr)
        }
    }

    // Refutes an inference client that follows redirects: reqwest drops `authorization` on a
    // cross-host redirect but not `x-api-key`, so a 3xx from a compatible endpoint would replay the
    // key to whatever host it names. The 3xx must come back as the failure it is, and the target
    // host must see no connection at all, for the default route and an assigned source alike.
    #[tokio::test]
    async fn a_redirect_is_a_failure_and_the_target_host_sees_nothing() {
        let target = PeerEcho::start("127.0.0.1:0").await;
        let redirector = Redirector::start(target.url()).await;
        let client = HttpClient::with_connect_timeout(Duration::from_secs(2));

        for source in [None, Some(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST))] {
            let mut headers = HeaderMap::new();
            headers.insert("x-api-key", http::HeaderValue::from_static("sk-secret"));
            let req = UpstreamRequest {
                method: Method::POST,
                url: redirector.url(),
                headers,
                body: Bytes::new(),
                source,
                request_gzip: false,
            };
            match client.send(req, false).await {
                Err(VkdgError::UpstreamError { code: 302, .. }) => {}
                Err(other) => panic!("{source:?}: expected the 302 as an error, got {other:?}"),
                Ok(_) => panic!("{source:?}: a redirect must not be followed to a success"),
            }
            assert_eq!(
                target.accepted(),
                0,
                "{source:?}: the redirect target must never be contacted"
            );
        }
    }
}
