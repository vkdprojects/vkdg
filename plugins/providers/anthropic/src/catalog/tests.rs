//! Offline tests: a loopback server plays Anthropic (or a compatible proxy), so
//! the real catalog code runs over real HTTP without leaving the machine.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::{Arc, Mutex};

use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use vkdg_connections::{AuthKind, ProviderKind};
use vkdg_provider_sdk::ProviderAdapter as _;

use super::*;

const KEY: &str = "sk-ant-api03-SECRET-0123456789";

// ── The fake endpoint ─────────────────────────────────────────────────────────

/// One request the fake endpoint received.
#[derive(Debug, Clone)]
struct Seen {
    path: String,
    query: HashMap<String, String>,
    /// Lower-case header name to value.
    headers: HashMap<String, String>,
}

struct Reply {
    status: u16,
    headers: Vec<(&'static str, String)>,
    body: String,
}

impl Reply {
    fn json(status: u16, body: &Value) -> Self {
        Self {
            status,
            headers: vec![("content-type", "application/json".into())],
            body: body.to_string(),
        }
    }

    fn raw(status: u16, body: impl Into<String>) -> Self {
        Self {
            status,
            headers: vec![],
            body: body.into(),
        }
    }
}

type Script = Arc<dyn Fn(&Seen) -> Reply + Send + Sync>;

struct Endpoint {
    base_url: String,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl Endpoint {
    fn requests(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }
}

/// Starts a server on a free loopback port that answers `GET /v1/models` with
/// whatever `script` says for the request it was given (any other path is a 404).
async fn serve(script: impl Fn(&Seen) -> Reply + Send + Sync + 'static) -> Endpoint {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let script: Script = Arc::new(script);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let log = Arc::clone(&seen);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(answer(stream, Arc::clone(&script), Arc::clone(&log)));
        }
    });
    Endpoint { base_url, seen }
}

/// One request, one answer, connection closed: just enough HTTP/1.1 for a client
/// that sends a GET without a body.
async fn answer(mut stream: TcpStream, script: Script, log: Arc<Mutex<Vec<Seen>>>) {
    let mut head = Vec::new();
    let mut chunk = [0u8; 2048];
    while !head.windows(4).any(|window| window == b"\r\n\r\n") {
        match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => return,
            Ok(n) => head.extend_from_slice(&chunk[..n]),
        }
    }
    let head = String::from_utf8_lossy(&head);
    let mut lines = head.split("\r\n");
    let target = lines
        .next()
        .and_then(|request_line| request_line.split(' ').nth(1))
        .unwrap_or_default();
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let seen = Seen {
        path: path.to_owned(),
        query: query
            .split('&')
            .filter_map(|pair| pair.split_once('='))
            .map(|(name, value)| (name.to_owned(), value.to_owned()))
            .collect(),
        headers: lines
            .take_while(|line| !line.is_empty())
            .filter_map(|line| line.split_once(':'))
            .map(|(name, value)| (name.to_ascii_lowercase(), value.trim().to_owned()))
            .collect(),
    };
    let reply = if path == "/v1/models" {
        script(&seen)
    } else {
        Reply::raw(404, "")
    };
    log.lock().unwrap().push(seen);

    let mut response = format!(
        "HTTP/1.1 {} Reply\r\ncontent-length: {}\r\nconnection: close\r\n",
        reply.status,
        reply.body.len()
    );
    for (name, value) in &reply.headers {
        write!(response, "{name}: {value}\r\n").unwrap();
    }
    response.push_str("\r\n");
    // The client may hang up on an oversized body before the end; that is its call.
    stream.write_all(response.as_bytes()).await.ok();
    stream.write_all(reply.body.as_bytes()).await.ok();
    stream.shutdown().await.ok();
}

/// A model as the live API sends it: the display name is not the id.
fn model(id: &str, lifecycle: Option<&str>) -> Value {
    let mut entry = json!({
        "type": "model",
        "id": id,
        "display_name": format!("Display name of {id}"),
        "created_at": "2026-02-17T00:00:00Z",
    });
    if let Some(stage) = lifecycle {
        entry["lifecycle"] = json!(stage);
    }
    entry
}

fn page(models: &[Value], has_more: bool) -> Reply {
    let id_of = |m: Option<&Value>| m.and_then(|m| m["id"].as_str()).map(str::to_owned);
    Reply::json(
        200,
        &json!({
            "data": models,
            "has_more": has_more,
            "first_id": id_of(models.first()),
            "last_id": id_of(models.last()),
        }),
    )
}

/// An endpoint with `pages` pages of one model each (`m0`, `m1`, …) linked by
/// `last_id`.
async fn paged(pages: usize) -> Endpoint {
    serve(move |seen| {
        let n = seen
            .query
            .get("after_id")
            .map_or(0, |after| after[1..].parse::<usize>().unwrap() + 1);
        page(&[model(&format!("m{n}"), None)], n + 1 < pages)
    })
    .await
}

fn config(provider: ProviderKind) -> ConnectionConfig {
    ConnectionConfig {
        id: vkdg_core::ConnectionId("c".into()),
        provider,
        auth: AuthKind::ApiKey {
            env_var: "UNUSED".into(),
        },
        models: vec!["claude-*".into()],
        max_concurrent: 1,
        weight: 1,
        tags: vec![],
        endpoint: None,
        capabilities: vkdg_operations::CapabilitySet::default(),
    }
}

fn compat(endpoint: &Endpoint) -> ConnectionConfig {
    config(ProviderKind::AnthropicCompat {
        base_url: endpoint.base_url.clone(),
    })
}

async fn list(endpoint: &Endpoint) -> Result<Vec<String>, ProviderError> {
    AnthropicModelCatalog
        .list_models(&compat(endpoint), &Credential::bearer(KEY))
        .await
}

// ── Pagination ────────────────────────────────────────────────────────────────

// Defeat: stopping after the first page (models silently missing from the sync),
// paging on `first_id` or without `after_id`, asking for a page after the one
// that said `has_more: false`, or reading `display_name` instead of `id`.
#[tokio::test]
async fn every_page_is_followed_by_last_id_until_has_more_is_false() {
    let endpoint = serve(
        |seen| match seen.query.get("after_id").map(String::as_str) {
            None => page(
                &[
                    model("claude-opus-5-5", None),
                    model("claude-sonnet-4-6", None),
                ],
                true,
            ),
            // A model repeated across pages is listed once.
            Some("claude-sonnet-4-6") => page(
                &[
                    model("claude-sonnet-4-6", None),
                    model("claude-haiku-4-5-20251001", None),
                ],
                false,
            ),
            Some(other) => Reply::json(400, &json!({ "error": { "message": other } })),
        },
    )
    .await;

    let ids = list(&endpoint).await.unwrap();

    assert_eq!(
        ids,
        [
            "claude-opus-5-5",
            "claude-sonnet-4-6",
            "claude-haiku-4-5-20251001"
        ]
    );
    let requests = endpoint.requests();
    assert_eq!(requests.len(), 2, "nothing is asked after the last page");
    assert_eq!(requests[0].query["limit"], "1000");
    assert!(!requests[0].query.contains_key("after_id"));
    assert_eq!(requests[1].query["after_id"], "claude-sonnet-4-6");
}

// Defeat: an off-by-one in the page limit (the tenth page dropped).
#[tokio::test]
async fn the_last_allowed_page_still_completes_the_list() {
    let endpoint = paged(MAX_PAGES).await;

    let ids = list(&endpoint).await.unwrap();

    assert_eq!(ids.len(), MAX_PAGES);
    assert_eq!(endpoint.requests().len(), MAX_PAGES);
}

// Defeat: a list cut short passed off as complete. A sync replaces the
// connection's models with the answer, so every model after the cut would lose
// its route; and an endpoint that never stops must not be followed for ever.
#[tokio::test]
async fn a_list_that_cannot_be_completed_is_an_error_not_a_short_list() {
    let endless = paged(usize::MAX).await;
    let err = list(&endless).await.unwrap_err().to_string();
    assert!(err.contains("pages"), "{err}");
    assert_eq!(endless.requests().len(), MAX_PAGES);

    // Ignores `after_id`: the same cursor comes back.
    let stuck = serve(|_| page(&[model("m0", None)], true)).await;
    let err = list(&stuck).await.unwrap_err().to_string();
    assert!(err.contains("did not advance"), "{err}");
    assert_eq!(stuck.requests().len(), 2);

    // More pages announced, nothing to continue from.
    let no_cursor = serve(|_| {
        Reply::json(
            200,
            &json!({ "data": [model("m0", None)], "has_more": true, "last_id": null }),
        )
    })
    .await;
    let err = list(&no_cursor).await.unwrap_err().to_string();
    assert!(err.contains("last_id"), "{err}");
}

// Defeat: a body that is not a model list read as an empty one (the sync would
// refuse it, but the test connection would pick from nothing), or buffered
// without a bound.
#[tokio::test]
async fn an_answer_that_is_not_a_model_list_is_an_error() {
    let error_shaped = serve(|_| {
        Reply::json(
            200,
            &json!({ "type": "error", "error": { "type": "overloaded_error", "message": "later" } }),
        )
    })
    .await;
    let err = list(&error_shaped).await.unwrap_err().to_string();
    assert!(err.contains("no data list"), "{err}");

    let html = serve(|_| Reply::raw(200, "<html>proxy login</html>")).await;
    let err = list(&html).await.unwrap_err().to_string();
    assert!(err.contains("not valid JSON"), "{err}");

    let huge = serve(|_| Reply::raw(200, " ".repeat(MAX_PAGE_BYTES + 1))).await;
    let err = list(&huge).await.unwrap_err().to_string();
    assert!(err.contains("larger than"), "{err}");
}

// ── Credentials and hosts ─────────────────────────────────────────────────────

// Defeat: `Authorization: Bearer` (what a subscription token sends) for an API
// key, the key in the URL where proxies log it, a missing `anthropic-version`,
// or a doubled slash when a compatible proxy's base URL ends in `/`.
#[tokio::test]
async fn the_key_travels_as_x_api_key_and_nowhere_else() {
    let endpoint = serve(|_| page(&[model("claude-sonnet-4-6", None)], false)).await;
    let config = config(ProviderKind::AnthropicCompat {
        base_url: format!("{}/", endpoint.base_url),
    });

    AnthropicModelCatalog
        .list_models(&config, &Credential::bearer(KEY))
        .await
        .unwrap();

    let requests = endpoint.requests();
    let request = &requests[0];
    assert_eq!(request.path, "/v1/models");
    assert_eq!(request.headers["x-api-key"], KEY);
    assert_eq!(request.headers["anthropic-version"], "2023-06-01");
    assert!(
        !request.headers.contains_key("authorization"),
        "headers sent: {:?}",
        request.headers.keys().collect::<Vec<_>>()
    );
    assert!(request.query.values().all(|v| !v.contains(KEY)));
}

// Defeat: an error body read as an empty list, a status lost on the way to the
// console, or the key handed back to the console by an endpoint that quotes its
// request.
#[tokio::test]
async fn a_refusal_names_status_and_reason_and_never_the_key() {
    let quoting = serve(|_| {
        Reply::json(
            401,
            &json!({
                "type": "error",
                "error": {
                    "type": "authentication_error",
                    "message": format!("invalid x-api-key: {KEY}"),
                },
            }),
        )
    })
    .await;
    let err = list(&quoting).await.unwrap_err().to_string();
    assert!(
        err.contains("401") && err.contains("authentication_error") && err.contains("invalid"),
        "{err}"
    );
    assert!(!err.contains(KEY), "{err}");

    let proxy_page =
        serve(|_| Reply::raw(502, format!("<html>bad gateway for {KEY}</html>"))).await;
    let err = list(&proxy_page).await.unwrap_err().to_string();
    assert!(err.contains("502") && err.contains("bad gateway"), "{err}");
    assert!(!err.contains(KEY), "{err}");
}

// Defeat: following a 3xx with the key attached. reqwest drops `authorization`
// across hosts but not `x-api-key`, so a compatible endpoint could hand the key
// to any host it redirects to.
#[tokio::test]
async fn a_redirect_is_an_error_and_the_key_stays_home() {
    let elsewhere = serve(|_| page(&[model("claude-sonnet-4-6", None)], false)).await;
    let target = format!("{}/v1/models", elsewhere.base_url);
    let endpoint = serve(move |_| Reply {
        status: 302,
        headers: vec![("location", target.clone())],
        body: String::new(),
    })
    .await;

    let err = list(&endpoint).await.unwrap_err().to_string();

    assert!(err.contains("302") && err.contains("redirect"), "{err}");
    assert!(
        elsewhere.requests().is_empty(),
        "the key followed the redirect"
    );
}

// Defeat: an Anthropic key sent to another provider's host because the
// connection kind says so.
#[tokio::test]
async fn only_anthropic_endpoints_are_asked() {
    let endpoint = serve(|_| page(&[model("claude-sonnet-4-6", None)], false)).await;
    let foreign = [
        ProviderKind::OpenAI,
        ProviderKind::Google,
        ProviderKind::Custom {
            base_url: endpoint.base_url.clone(),
        },
    ];

    for kind in foreign {
        let err = AnthropicModelCatalog
            .list_models(&config(kind), &Credential::bearer(KEY))
            .await
            .unwrap_err();
        assert!(matches!(err, ProviderError::Config(_)), "{err}");
    }

    assert!(endpoint.requests().is_empty());
}

// Defeat: listing through a plain client, so an account bound to an egress IP
// lists from the machine's default address. A value that is not an address must
// stop the call before it leaves, never fall back to the default route.
#[tokio::test]
async fn the_accounts_source_ip_applies_to_the_listing() {
    let endpoint = serve(|_| page(&[model("claude-sonnet-4-6", None)], false)).await;
    let credential = Credential {
        token: KEY.into(),
        extra: Arc::new(HashMap::from([(
            vkdg_connections::OUTBOUND_IP_KEY.to_owned(),
            "not-an-ip".to_owned(),
        )])),
    };

    let err = AnthropicModelCatalog
        .list_models(&compat(&endpoint), &credential)
        .await
        .unwrap_err();

    assert!(matches!(err, ProviderError::Config(_)), "{err}");
    assert!(endpoint.requests().is_empty(), "the request left anyway");
}

// ── Lifecycle ─────────────────────────────────────────────────────────────────

// Defeat: offering a retired model (404 on first use, the reported incident),
// hiding from the sync a deprecated model that still answers, or letting a probe
// land on a model about to go.
#[tokio::test]
async fn lifecycle_decides_what_a_sync_keeps_and_what_a_probe_may_use() {
    let endpoint = serve(|_| {
        page(
            &[
                model("claude-opus-5-5", Some("active")),
                model("claude-3-7-sonnet-20250219", Some("deprecated")),
                model("claude-3-5-sonnet-20241022", Some("retired")),
                model("claude-sonnet-4-6", None),
            ],
            false,
        )
    })
    .await;
    let config = compat(&endpoint);
    let credential = Credential::bearer(KEY);

    let callable = AnthropicModelCatalog
        .list_models(&config, &credential)
        .await;
    let current = AnthropicModelCatalog
        .list_current_models(&config, &credential)
        .await;

    assert_eq!(
        callable.unwrap(),
        [
            "claude-opus-5-5",
            "claude-3-7-sonnet-20250219",
            "claude-sonnet-4-6"
        ]
    );
    assert_eq!(current.unwrap(), ["claude-opus-5-5", "claude-sonnet-4-6"]);
}

// Defeat: guessing a model retired from its name or date when the API said
// nothing, as an older API version or a compatible proxy does.
#[tokio::test]
async fn a_list_without_lifecycle_is_all_active() {
    let endpoint = serve(|_| {
        page(
            &[
                model("claude-3-5-sonnet-20241022", None),
                model("claude-sonnet-4-6", None),
            ],
            false,
        )
    })
    .await;

    let current = AnthropicModelCatalog
        .list_current_models(&compat(&endpoint), &Credential::bearer(KEY))
        .await
        .unwrap();

    assert_eq!(current, ["claude-3-5-sonnet-20241022", "claude-sonnet-4-6"]);
}

// ── The sync entry point ──────────────────────────────────────────────────────

// The sync handler reads the catalog through the adapter. Until it existed the
// console answered "Anthropic cannot list models; edit the connection's models
// by hand".
#[tokio::test]
async fn the_adapter_hands_the_sync_flow_a_working_catalog() {
    let endpoint = serve(|_| page(&[model("claude-sonnet-4-6", None)], false)).await;
    let adapter = crate::AnthropicAdapter;
    let catalog = adapter.model_catalog().expect("Anthropic has a catalog");

    let ids = catalog
        .list_models(&compat(&endpoint), &Credential::bearer(KEY))
        .await
        .unwrap();

    assert_eq!(ids, ["claude-sonnet-4-6"]);
}
