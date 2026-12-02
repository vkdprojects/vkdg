//! An assigned source address must not be rerouted by the environment's proxy settings: a proxy
//! would carry the request out from its own address, and the upstream would see that instead of
//! the assigned one. The unassigned client keeps reqwest's usual environment handling.
//!
//! Its own test binary, because it sets process-wide environment variables that no other test may
//! observe. Linux answers for all of 127.0.0.0/8, so 127.0.0.2 is a bindable source address.

#![cfg(target_os = "linux")]

use std::net::IpAddr;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use vkdg_connections::SourceClients;

// Refutes a bound client that honors `HTTP_PROXY` (its request would leave from the proxy, not
// from the assigned address) and an unassigned client that stopped honoring it.
#[tokio::test]
async fn an_assigned_source_ignores_environment_proxies_and_the_default_keeps_them() {
    // A proxy nobody listens on: whatever is routed through it fails to connect.
    for name in ["http_proxy", "HTTP_PROXY"] {
        std::env::set_var(name, "http://127.0.0.1:1");
    }
    for name in ["no_proxy", "NO_PROXY", "all_proxy", "ALL_PROXY"] {
        std::env::remove_var(name);
    }

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut stream, peer)) = listener.accept().await {
            tokio::spawn(async move {
                let mut head = [0_u8; 1024];
                if stream.read(&mut head).await.unwrap_or(0) == 0 {
                    return;
                }
                let body = peer.ip().to_string();
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ncontent-length: {}\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            });
        }
    });

    let clients = SourceClients::new(Duration::from_secs(2));
    let assigned: IpAddr = "127.0.0.2".parse().unwrap();

    let seen = clients
        .get(Some(assigned))
        .unwrap()
        .get(&url)
        .send()
        .await
        .expect("the assigned client connects directly, past the proxy")
        .text()
        .await
        .unwrap();
    assert_eq!(seen, "127.0.0.2");

    let unassigned = clients.get(None).unwrap().get(&url).send().await;
    assert!(
        unassigned.is_err(),
        "the unassigned client keeps honoring HTTP_PROXY, so it must have tried the dead proxy"
    );
}
