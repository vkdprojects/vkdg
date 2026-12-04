//! Per-account egress: the local address an account's outbound traffic leaves from.
//!
//! An operator assigns an account a source address
//! ([`AccountStore::set_outbound_ip`](crate::AccountStore::set_outbound_ip)). It lives in the
//! account's `extra` under [`OUTBOUND_IP_KEY`], reaches every provider call in
//! [`Credential::extra`](crate::Credential), and is applied by [`SourceClients`], which keeps one
//! HTTP client, and so one connection pool, per source address.
//!
//! An account with no assignment leaves by the host's default route, exactly as before. An
//! account WITH one never falls back to it: a value that is not an address, or an address this
//! host does not own, is an error.

use std::collections::HashMap;
use std::net::IpAddr;
use std::time::Duration;

use parking_lot::RwLock;
use vkdg_core::VkdgError;

/// Key in an account's `extra` holding the local source address its traffic binds to.
pub const OUTBOUND_IP_KEY: &str = "outbound_ip";

/// Parse a source address an operator assigned.
///
/// Accepts an IPv4 or IPv6 literal, ignoring surrounding whitespace; an IPv4-mapped IPv6 address
/// is read as the IPv4 address it wraps. The unspecified address (`0.0.0.0`, `::`) is refused:
/// binding it lets the kernel choose the source, which is the default route presented as an
/// assignment.
pub fn parse_outbound_ip(text: &str) -> Result<IpAddr, VkdgError> {
    let text = text.trim();
    let ip = text
        .parse::<IpAddr>()
        .map_err(|_| invalid(format!("'{text}' is not an IPv4 or IPv6 address")))?
        .to_canonical();
    if ip.is_unspecified() {
        return Err(invalid(format!(
            "'{text}' is the unspecified address; assign the address of one of this host's interfaces"
        )));
    }
    Ok(ip)
}

/// The source address assigned in an account's `extra`; `Ok(None)` when it has none.
///
/// A value that is present but unusable is an error, never `None`: an account the operator pinned
/// to an address must not quietly leave by the default route.
pub fn outbound_ip<S: std::hash::BuildHasher>(
    extra: &HashMap<String, String, S>,
) -> Result<Option<IpAddr>, VkdgError> {
    extra
        .get(OUTBOUND_IP_KEY)
        .map(|value| parse_outbound_ip(value))
        .transpose()
}

fn invalid(message: String) -> VkdgError {
    VkdgError::ConfigInvalid {
        field: OUTBOUND_IP_KEY.to_owned(),
        message,
    }
}

/// `error` followed by each of its causes, `: ` apart.
///
/// reqwest's own text stops at "error sending request": the cause that says why (an address this
/// host does not own, a refused connection) sits behind `source()`.
pub fn error_chain(error: &dyn std::error::Error) -> String {
    let mut text = error.to_string();
    let mut cause = error.source();
    while let Some(inner) = cause {
        text.push_str(": ");
        text.push_str(&inner.to_string());
        cause = inner.source();
    }
    text
}

/// HTTP clients keyed by source address: one connection pool per address.
///
/// The address a connection leaves from is fixed when its socket is bound, so a pool shared
/// between sources could hand one account a connection another account opened, and the upstream
/// would see the wrong address. [`SourceClients::get`] returns the client of exactly one source,
/// built on first use and reused after, so a lookup is a read lock and a reference-count bump:
/// no allocation, no new client per request. `None` is the host's default route.
///
/// A client bound to one address family reaches only that family (hyper tries just the remote
/// addresses of the source's family) and never retries unbound. It also ignores the environment's
/// proxy settings (`HTTP_PROXY` and friends): a proxy would carry the request out from its own
/// address, not the assigned one. The default-route client keeps reqwest's usual environment
/// handling.
///
/// No client follows redirects: a 3xx comes back as the response it is. reqwest drops
/// `authorization` on a cross-host redirect but not other credential headers (`x-api-key`), so
/// following one would replay the key to whatever host the endpoint names.
pub struct SourceClients {
    connect_timeout: Duration,
    clients: RwLock<HashMap<Option<IpAddr>, reqwest::Client>>,
}

impl SourceClients {
    /// Clients that bound connect, TLS and DNS by `connect_timeout`.
    #[must_use]
    pub fn new(connect_timeout: Duration) -> Self {
        Self {
            connect_timeout,
            clients: RwLock::new(HashMap::new()),
        }
    }

    /// The client for `source`. Fails only when a client cannot be built; an address this host
    /// does not own surfaces on the first send, as a connect error, never as a default-route
    /// request.
    pub fn get(&self, source: Option<IpAddr>) -> Result<reqwest::Client, VkdgError> {
        let cached = self.clients.read().get(&source).cloned();
        if let Some(client) = cached {
            return Ok(client);
        }
        // Two first requests for one address may both build; the first insert wins and the
        // other client is dropped unused.
        let built = self.build(source)?;
        Ok(self.clients.write().entry(source).or_insert(built).clone())
    }

    fn build(&self, source: Option<IpAddr>) -> Result<reqwest::Client, VkdgError> {
        let mut builder = reqwest::Client::builder()
            .use_rustls_tls()
            .connect_timeout(self.connect_timeout)
            .redirect(reqwest::redirect::Policy::none())
            .local_address(source);
        if source.is_some() {
            builder = builder.no_proxy();
        }
        builder.build().map_err(|e| {
            VkdgError::Internal(match source {
                Some(ip) => format!("building HTTP client for source {ip}: {e}"),
                None => format!("building HTTP client: {e}"),
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, SocketAddr};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    use super::*;

    fn extra(value: &str) -> HashMap<String, String> {
        HashMap::from([(OUTBOUND_IP_KEY.to_owned(), value.to_owned())])
    }

    // Refutes accepting a value that is not an address, or one that binds "any": an account
    // shown as pinned would in fact leave by whatever the kernel picks.
    #[test]
    fn assignments_are_real_addresses_and_never_unspecified() {
        for (input, expected) in [
            ("172.18.0.2", "172.18.0.2"),
            ("  172.30.226.2\n", "172.30.226.2"),
            ("fd00::2", "fd00::2"),
            ("::1", "::1"),
            // An IPv4-mapped IPv6 address is read as the IPv4 address it wraps.
            ("::ffff:172.18.0.2", "172.18.0.2"),
        ] {
            assert_eq!(
                parse_outbound_ip(input).unwrap().to_string(),
                expected,
                "{input:?}"
            );
        }
        for input in [
            "",
            "   ",
            "garbage",
            "172.18.0.2/16",
            "172.18.0.2:443",
            "172.18.0",
            "localhost",
            "0.0.0.0",
            "::",
            "::ffff:0.0.0.0",
        ] {
            assert!(
                matches!(
                    parse_outbound_ip(input),
                    Err(VkdgError::ConfigInvalid { .. })
                ),
                "{input:?} must be refused"
            );
        }
    }

    // Refutes treating an unusable stored value as "unassigned": that would send a pinned account
    // out through the default route without a word.
    #[test]
    fn a_present_but_unusable_assignment_is_an_error_not_unassigned() {
        assert_eq!(outbound_ip(&HashMap::new()).unwrap(), None);
        assert_eq!(
            outbound_ip(&extra("172.30.226.2")).unwrap(),
            Some("172.30.226.2".parse().unwrap())
        );
        for bad in ["", "not-an-ip", "0.0.0.0"] {
            assert!(outbound_ip(&extra(bad)).is_err(), "{bad:?}");
        }
    }

    // Refutes reporting only reqwest's top-level text, which hides why a connect failed.
    #[test]
    fn error_chain_lists_every_cause() {
        #[derive(Debug)]
        struct Outer(std::io::Error);
        impl std::fmt::Display for Outer {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("error sending request")
            }
        }
        impl std::error::Error for Outer {
            fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
                Some(&self.0)
            }
        }
        let error = Outer(std::io::Error::new(
            std::io::ErrorKind::AddrNotAvailable,
            "cannot assign requested address",
        ));
        assert_eq!(
            error_chain(&error),
            "error sending request: cannot assign requested address"
        );
    }

    // ── A loopback upstream that names the address each request came from ─────────────────────
    //
    // Linux answers for the whole 127.0.0.0/8 block, so 127.0.0.2 and 127.0.0.3 are two distinct,
    // bindable source addresses with no setup; the upstream sees which one connected.

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    const SOURCE_A: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 2);
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    const SOURCE_B: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 3);

    struct PeerEcho {
        addr: SocketAddr,
        accepted: Arc<AtomicUsize>,
    }

    impl PeerEcho {
        async fn start() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let accepted = Arc::new(AtomicUsize::new(0));
            let counter = Arc::clone(&accepted);
            tokio::spawn(async move {
                while let Ok((stream, peer)) = listener.accept().await {
                    counter.fetch_add(1, Ordering::SeqCst);
                    tokio::spawn(answer_with_peer(stream, peer.ip()));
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

    /// Answers every request on `stream` (keep-alive) with the peer's address as the body.
    async fn answer_with_peer(mut stream: TcpStream, peer: IpAddr) {
        let body = peer.to_string();
        let response = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ncontent-length: {}\r\n\r\n{body}",
            body.len()
        );
        let mut pending = Vec::new();
        let mut chunk = [0_u8; 1024];
        loop {
            match stream.read(&mut chunk).await {
                Ok(0) | Err(_) => return,
                Ok(n) => pending.extend_from_slice(&chunk[..n]),
            }
            while let Some(end) = pending.windows(4).position(|w| w == b"\r\n\r\n") {
                pending.drain(..end + 4);
                if stream.write_all(response.as_bytes()).await.is_err() {
                    return;
                }
            }
        }
    }

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    async fn peer_seen_by(clients: &SourceClients, source: Option<IpAddr>, url: &str) -> String {
        let client = clients.get(source).unwrap();
        client.get(url).send().await.unwrap().text().await.unwrap()
    }

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    fn expected_peer(source: Option<IpAddr>) -> String {
        source.map_or_else(|| "127.0.0.1".to_owned(), |ip| ip.to_string())
    }

    // Refutes a pool keyed by anything but the source: a connection another account opened would
    // be reused, and the upstream would see the wrong address. Alternating one at a time puts a
    // pooled connection of one source in front of every other source; the concurrent wave then
    // races the first build of each client.
    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn every_source_keeps_its_own_address_across_pooling_and_concurrency() {
        let server = PeerEcho::start().await;
        let url = server.url();
        let clients = Arc::new(SourceClients::new(Duration::from_secs(5)));
        let sources = [Some(IpAddr::V4(SOURCE_A)), Some(IpAddr::V4(SOURCE_B)), None];

        for round in 0..6 {
            for source in sources {
                assert_eq!(
                    peer_seen_by(&clients, source, &url).await,
                    expected_peer(source),
                    "round {round}, source {source:?}"
                );
            }
        }

        let mut wave = Vec::new();
        for i in 0..60 {
            let clients = Arc::clone(&clients);
            let url = url.clone();
            let source = sources[i % sources.len()];
            wave.push(tokio::spawn(async move {
                (source, peer_seen_by(&clients, source, &url).await)
            }));
        }
        for task in wave {
            let (source, peer) = task.await.unwrap();
            assert_eq!(peer, expected_peer(source), "concurrent, source {source:?}");
        }
    }

    // Refutes building a client per request: ten sequential requests from one source must reuse
    // one pooled connection (one accept), not open ten.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn one_source_reuses_its_pooled_connection() {
        let server = PeerEcho::start().await;
        let clients = SourceClients::new(Duration::from_secs(5));
        let source = Some(IpAddr::V4(SOURCE_A));
        for _ in 0..10 {
            assert_eq!(
                peer_seen_by(&clients, source, &server.url()).await,
                "127.0.0.2"
            );
        }
        assert_eq!(
            server.accepted(),
            1,
            "requests from one source share a pool"
        );
    }

    // Refutes falling back to the default route when the assigned address cannot be bound: the
    // request must fail and the upstream must never see a connection from anywhere else.
    #[tokio::test]
    async fn a_source_this_host_does_not_own_fails_without_reaching_the_upstream() {
        let server = PeerEcho::start().await;
        let clients = SourceClients::new(Duration::from_secs(2));
        // TEST-NET-1 (RFC 5737): documentation space, never an address of this host.
        let source = Some("192.0.2.77".parse::<IpAddr>().unwrap());
        let client = clients
            .get(source)
            .expect("a client builds for any address");
        let error = client
            .get(server.url())
            .send()
            .await
            .expect_err("binding an address the host does not own must fail the request");
        assert!(error.is_connect(), "{error}");
        assert_eq!(
            server.accepted(),
            0,
            "no request may leave by another address"
        );
    }
}
