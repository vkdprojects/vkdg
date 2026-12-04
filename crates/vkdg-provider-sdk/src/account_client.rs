//! The HTTP client for provider calls made on behalf of one account: login, token refresh, usage
//! and model discovery.
//!
//! Inference leaves through the gateway's own client. These calls leave through
//! [`account_http_client`], from the source address the operator assigned the account
//! (`Account.extra["outbound_ip"]`), so one account is never seen from two addresses.

use std::collections::HashMap;
use std::sync::LazyLock;
use std::time::Duration;

use vkdg_connections::{error_chain, outbound_ip, SourceClients};

use crate::ProviderError;

/// Bound on connect, TLS and DNS for account-side calls. There is no total timeout: callers set
/// one per request when they want it.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// One client, and so one connection pool, per source address, shared by every plugin.
static CLIENTS: LazyLock<SourceClients> = LazyLock::new(|| SourceClients::new(CONNECT_TIMEOUT));

/// The client for a call made on behalf of the account whose persisted data (or login state) is
/// `extra`.
///
/// - No `outbound_ip` in `extra`: the shared client that leaves by the host's default route.
/// - A valid `outbound_ip`: a shared client bound to that address (`local_address`); every
///   connection leaves from it, it never reaches the other address family, and it ignores the
///   environment's proxy settings (a proxy would present its own address instead).
/// - An unusable `outbound_ip`: `Err(ProviderError::Config)`, before any connection.
///
/// An address this host does not own is not detected here: the first request fails to connect.
/// An assigned account never falls back to the default route.
///
/// The client does not follow redirects: a 3xx comes back as the response it is, so a credential
/// in a header or body is never replayed to another host. Treat it as a failure.
pub fn account_http_client<S: std::hash::BuildHasher>(
    extra: &HashMap<String, String, S>,
) -> Result<reqwest::Client, ProviderError> {
    let source = outbound_ip(extra).map_err(|e| ProviderError::Config(e.to_string()))?;
    CLIENTS
        .get(source)
        .map_err(|e| ProviderError::Http(e.to_string()))
}

/// A failed send as a provider error, with the transport causes reqwest's own text leaves out. An
/// assigned address that cannot be bound shows up only there (`tcp bind local error: ...`).
pub fn account_http_error(error: &reqwest::Error) -> ProviderError {
    ProviderError::Http(error_chain(error))
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, SocketAddr};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    use super::*;

    fn assigned(address: &str) -> HashMap<String, String> {
        HashMap::from([("outbound_ip".to_owned(), address.to_owned())])
    }

    fn ok(body: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ncontent-length: {}\r\n\r\n{body}",
            body.len()
        )
    }

    /// A loopback HTTP server that answers every request with `respond(peer address)`.
    async fn serve(respond: fn(IpAddr) -> String) -> (SocketAddr, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accepted = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&accepted);
        tokio::spawn(async move {
            while let Ok((stream, peer)) = listener.accept().await {
                counter.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(answer(stream, respond(peer.ip())));
            }
        });
        (addr, accepted)
    }

    async fn answer(mut stream: TcpStream, response: String) {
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

    // Refutes a helper that treats a stored-but-unusable address as "unassigned" (the account
    // would leave by the default route) or refuses an account that has none.
    #[test]
    fn unassigned_accounts_get_a_client_and_unusable_assignments_are_refused() {
        account_http_client(&HashMap::new()).expect("no assignment is the default route");
        for bad in ["", "not-an-ip", "0.0.0.0", "172.18.0.2/16"] {
            assert!(
                matches!(
                    account_http_client(&assigned(bad)),
                    Err(ProviderError::Config(_))
                ),
                "{bad:?}"
            );
        }
    }

    // Refutes a helper that ignores the assignment, or shares one pool between sources: the
    // upstream must see 127.0.0.2 for one account, 127.0.0.3 for another and 127.0.0.1 (the
    // default route to a loopback host) for an unassigned one, in any order.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn each_account_is_seen_from_its_own_address() {
        let (addr, _) = serve(|peer| ok(&peer.to_string())).await;
        let url = format!("http://{addr}/");
        let accounts = [
            (assigned("127.0.0.2"), "127.0.0.2"),
            (assigned("127.0.0.3"), "127.0.0.3"),
            (HashMap::new(), "127.0.0.1"),
        ];
        for _ in 0..4 {
            for (extra, expected) in &accounts {
                let client = account_http_client(extra).unwrap();
                let seen = client.get(&url).send().await.unwrap().text().await.unwrap();
                assert_eq!(&seen, expected);
            }
        }
    }

    // Refutes a client that follows redirects: a credential in a header would be replayed to
    // whatever host the endpoint names. Following this one would fail to connect (port 1), so
    // the 302 itself must be what comes back.
    #[tokio::test]
    async fn redirects_are_returned_not_followed() {
        let (addr, _) = serve(|_| {
            "HTTP/1.1 302 Found\r\nlocation: http://127.0.0.1:1/\r\ncontent-length: 0\r\n\r\n"
                .to_owned()
        })
        .await;
        let client = account_http_client(&HashMap::new()).unwrap();
        let response = client.get(format!("http://{addr}/")).send().await.unwrap();
        assert_eq!(response.status().as_u16(), 302);
        assert!(response.headers().contains_key("location"));
    }

    // Refutes falling back to the default route when the assigned address cannot be bound: the
    // call fails, the upstream sees nothing, and the error says why.
    #[tokio::test]
    async fn an_address_this_host_does_not_own_fails_and_says_why() {
        let (addr, accepted) = serve(|peer| ok(&peer.to_string())).await;
        // TEST-NET-1 (RFC 5737): documentation space, never an address of this host.
        let client = account_http_client(&assigned("192.0.2.77")).unwrap();
        let error = client
            .get(format!("http://{addr}/"))
            .send()
            .await
            .expect_err("binding an address the host does not own must fail the call");
        let ProviderError::Http(message) = account_http_error(&error) else {
            panic!("a transport failure is a ProviderError::Http");
        };
        assert!(message.contains("tcp bind local error"), "{message}");
        assert_eq!(accepted.load(Ordering::SeqCst), 0);
    }
}
