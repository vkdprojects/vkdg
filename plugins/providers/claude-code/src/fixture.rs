//! A loopback upstream for tests: scripted JSON answers by request path, and a record of the
//! address each request came from.
//!
//! Linux answers for the whole 127.0.0.0/8 block, so 127.0.0.2 and 127.0.0.3 are two distinct,
//! bindable source addresses with no setup, and the upstream sees which one connected.

use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

type Routes = Arc<Vec<(&'static str, u16, &'static str)>>;
type Seen = Arc<Mutex<Vec<(String, IpAddr)>>>;

pub struct Fixture {
    addr: SocketAddr,
    seen: Seen,
}

impl Fixture {
    /// Serves `routes` (request path, JSON body) as HTTP 200; any other path
    /// answers 404.
    pub async fn start(routes: &[(&'static str, &'static str)]) -> Self {
        Self::start_status(
            &routes
                .iter()
                .map(|(path, body)| (*path, 200, *body))
                .collect::<Vec<_>>(),
        )
        .await
    }

    /// Serves `routes` (request path, status, JSON body); any other path answers 404.
    /// The scripted status is the response's, so a test can answer a refused refresh.
    pub async fn start_status(routes: &[(&'static str, u16, &'static str)]) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let routes: Routes = Arc::new(routes.to_vec());
        let seen: Seen = Arc::default();
        let (task_routes, task_seen) = (Arc::clone(&routes), Arc::clone(&seen));
        tokio::spawn(async move {
            while let Ok((stream, peer)) = listener.accept().await {
                tokio::spawn(serve(
                    stream,
                    peer.ip(),
                    Arc::clone(&task_routes),
                    Arc::clone(&task_seen),
                ));
            }
        });
        Self { addr, seen }
    }

    pub fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// The address each request came from, oldest first.
    pub fn peers(&self) -> Vec<IpAddr> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .map(|(_, peer)| *peer)
            .collect()
    }

    /// The path of each request, oldest first.
    pub fn paths(&self) -> Vec<String> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .map(|(path, _)| path.clone())
            .collect()
    }
}

/// Answers every request on `stream` (keep-alive), recording its path and `peer`.
async fn serve(mut stream: TcpStream, peer: IpAddr, routes: Routes, seen: Seen) {
    let mut pending: Vec<u8> = Vec::new();
    let mut chunk = [0_u8; 2048];
    loop {
        let total = loop {
            if let Some(total) = complete_request_len(&pending) {
                break total;
            }
            match stream.read(&mut chunk).await {
                Ok(0) | Err(_) => return,
                Ok(n) => pending.extend_from_slice(&chunk[..n]),
            }
        };
        let request: Vec<u8> = pending.drain(..total).collect();
        let head = String::from_utf8_lossy(&request);
        let path = head
            .split_whitespace()
            .nth(1)
            .and_then(|target| target.split('?').next())
            .unwrap_or("/")
            .to_owned();
        seen.lock().unwrap().push((path.clone(), peer));
        let response = match routes.iter().find(|(route, _, _)| *route == path) {
            Some((_, status, body)) => format!(
                "HTTP/1.1 {status} {}\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
                reason(*status),
                body.len()
            ),
            None => "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\n\r\n".to_owned(),
        };
        if stream.write_all(response.as_bytes()).await.is_err() {
            return;
        }
    }
}

/// Reason phrase for the statuses a scripted fixture answers; anything else has none.
fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        500 => "Internal Server Error",
        _ => "Status",
    }
}

/// Length of the first whole request in `buf` (head plus the body its `content-length`
/// announces), or `None` while more bytes are due.
fn complete_request_len(buf: &[u8]) -> Option<usize> {
    let head_end = buf.windows(4).position(|w| w == b"\r\n\r\n")? + 4;
    let head = String::from_utf8_lossy(&buf[..head_end]).to_ascii_lowercase();
    let body_len = head
        .lines()
        .find_map(|line| line.strip_prefix("content-length:"))
        .and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap_or(0);
    let total = head_end + body_len;
    (buf.len() >= total).then_some(total)
}
