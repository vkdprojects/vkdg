//! Anthropic model discovery: `GET /v1/models`.
//!
//! An API-key account asks the endpoint the Console and the SDKs use to list the
//! models it may call, with the headers `prepare` sends for messages:
//!
//! ```text
//! GET {base}/v1/models?limit=1000[&after_id=<last_id>]
//!   x-api-key: <that account's key>
//!   anthropic-version: 2023-06-01
//! => 200 { data:[{ id:"claude-sonnet-4-6", display_name:"Claude Sonnet 4.6",
//!                  lifecycle:"active", … }], has_more:false, first_id:"…", last_id:"…" }
//! ```
//!
//! Each model carries a `lifecycle`: `active`; `deprecated` (still callable by
//! organizations that already use it, closed to new ones, retirement scheduled);
//! or `retired` (requests naming it fail; listed only on request). What the API
//! reports is what is used: retirement is never inferred from a model's name or
//! date, and an entry without `lifecycle` (an older API version, a compatible
//! proxy) is `active`, the documented default.
//!
//! The key goes to one host, the one the connection names ([`crate::base_url`]),
//! through the account's own client, so the source address assigned to the
//! account applies to the listing too. Redirects are not followed and a 3xx is
//! an error: the key must not travel to wherever an endpoint points it.

use std::collections::HashSet;
use std::time::Duration;

use futures::future::BoxFuture;
use http::HeaderValue;
use serde_json::Value;
use vkdg_connections::{error_chain, ConnectionConfig, Credential};
use vkdg_provider_sdk::{account_http_client, ModelCatalog, ProviderError};

use crate::{base_url, ANTHROPIC_VERSION};

/// Largest page the API serves.
const PAGE_LIMIT: &str = "1000";

/// Pages followed before giving up. Anthropic lists a few dozen models on one
/// page; more than this is an endpoint misbehaving, and a list cut short would
/// quietly unroute models, so it is an error rather than a partial answer.
const MAX_PAGES: usize = 10;

/// Longest one page may take.
const PAGE_TIMEOUT: Duration = Duration::from_secs(30);

/// Largest page body read. A full page of 1000 models with their capabilities is
/// about a megabyte.
const MAX_PAGE_BYTES: usize = 4 * 1024 * 1024;

/// Longest upstream explanation echoed in an error.
const MAX_REASON_CHARS: usize = 160;

/// Anthropic's [`ModelCatalog`], reachable from [`crate::AnthropicAdapter::model_catalog`].
pub struct AnthropicModelCatalog;

impl ModelCatalog for AnthropicModelCatalog {
    /// Every model the account can still call, deprecated ones included.
    fn list_models<'a>(
        &'a self,
        config: &'a ConnectionConfig,
        credential: &'a Credential,
    ) -> BoxFuture<'a, Result<Vec<String>, ProviderError>> {
        Box::pin(fetch_models(config, credential, Want::Callable))
    }

    /// Only the `active` models: the ones open to new use.
    fn list_current_models<'a>(
        &'a self,
        config: &'a ConnectionConfig,
        credential: &'a Credential,
    ) -> BoxFuture<'a, Result<Vec<String>, ProviderError>> {
        Box::pin(fetch_models(config, credential, Want::Current))
    }
}

/// A model's stage, as the API reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lifecycle {
    Active,
    Deprecated,
    Retired,
}

impl Lifecycle {
    /// The stage one `data` entry reports. Absent is `active`, the API's
    /// documented default; a stage this code does not know is not guessed to
    /// mean retirement either.
    fn of(model: &Value) -> Self {
        match model.get("lifecycle").and_then(Value::as_str) {
            Some("retired") => Self::Retired,
            Some("deprecated") => Self::Deprecated,
            _ => Self::Active,
        }
    }
}

/// Which stages a caller wants listed.
#[derive(Debug, Clone, Copy)]
enum Want {
    /// What can still be called: a sync keeps deprecated models routable.
    Callable,
    /// What is open to new use: where a probe may land.
    Current,
}

impl Want {
    fn keeps(self, stage: Lifecycle) -> bool {
        match self {
            Self::Callable => stage != Lifecycle::Retired,
            Self::Current => stage == Lifecycle::Active,
        }
    }
}

/// One model of a page: the id to request and its stage.
struct Listed {
    id: String,
    lifecycle: Lifecycle,
}

/// Follows `has_more`/`last_id` across the whole list. Fails, rather than
/// returning what it has, when the list cannot be completed: a sync replaces a
/// connection's models with the answer.
async fn fetch_models(
    config: &ConnectionConfig,
    credential: &Credential,
    want: Want,
) -> Result<Vec<String>, ProviderError> {
    let url = format!("{}/v1/models", base_url(config)?);
    let key = api_key(credential)?;
    let client = account_http_client(&credential.extra)?;

    let mut ids = Vec::new();
    let mut listed = HashSet::new();
    let mut cursors = HashSet::new();
    let mut after: Option<String> = None;
    for _ in 0..MAX_PAGES {
        let page = fetch_page(&client, &url, after.as_deref(), &key, &credential.token).await?;
        for model in parse_models(&page)? {
            if want.keeps(model.lifecycle) && listed.insert(model.id.clone()) {
                ids.push(model.id);
            }
        }
        let Some(cursor) = next_cursor(&page)? else {
            return Ok(ids);
        };
        // The same cursor twice means the endpoint ignores `after_id` and would
        // serve the same page for ever.
        if !cursors.insert(cursor.clone()) {
            return Err(ProviderError::Http(
                "models pagination did not advance: the same last_id came back twice".into(),
            ));
        }
        after = Some(cursor);
    }
    Err(ProviderError::Http(format!(
        "models list runs past {MAX_PAGES} pages; refusing a partial list"
    )))
}

/// The account's key as a header value that `Debug` never prints.
fn api_key(credential: &Credential) -> Result<HeaderValue, ProviderError> {
    if credential.token.trim().is_empty() {
        return Err(ProviderError::Config("the account has no API key".into()));
    }
    let mut key = HeaderValue::from_str(&credential.token).map_err(|_| {
        ProviderError::Config("the account's API key is not a valid HTTP header value".into())
    })?;
    key.set_sensitive(true);
    Ok(key)
}

async fn fetch_page(
    client: &reqwest::Client,
    url: &str,
    after: Option<&str>,
    key: &HeaderValue,
    token: &str,
) -> Result<Value, ProviderError> {
    let mut query = vec![("limit", PAGE_LIMIT)];
    if let Some(cursor) = after {
        query.push(("after_id", cursor));
    }
    let mut resp = client
        .get(url)
        .query(&query)
        .header("x-api-key", key.clone())
        .header("anthropic-version", ANTHROPIC_VERSION)
        .timeout(PAGE_TIMEOUT)
        .send()
        .await
        .map_err(transport_error)?;
    let status = resp.status();
    let body = read_capped(&mut resp).await?;
    if !status.is_success() {
        return Err(ProviderError::Http(refused(status, &body, token)));
    }
    serde_json::from_slice(&body)
        .map_err(|_| ProviderError::Http("models body is not valid JSON".into()))
}

/// The body, refusing one past [`MAX_PAGE_BYTES`] so an endpoint cannot make the
/// gateway buffer without end.
async fn read_capped(resp: &mut reqwest::Response) -> Result<Vec<u8>, ProviderError> {
    let mut body = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(transport_error)? {
        if body.len() + chunk.len() > MAX_PAGE_BYTES {
            return Err(ProviderError::Http(format!(
                "models body is larger than {MAX_PAGE_BYTES} bytes"
            )));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// A failure to reach the endpoint or to read its answer. The URL is left out (a
/// compatible endpoint's can carry credentials); the cause stays: "Cannot assign
/// requested address" says the account's source IP is not on this machine,
/// "Connection refused" that the host is down.
fn transport_error(e: reqwest::Error) -> ProviderError {
    if e.is_timeout() {
        return ProviderError::Http("models request timed out".into());
    }
    let reason = error_chain(&e.without_url());
    ProviderError::Http(format!("models request failed: {}", clip(&reason)))
}

/// What a non-2xx answer says, for the operator: the status and the endpoint's
/// own reason.
fn refused(status: reqwest::StatusCode, body: &[u8], key: &str) -> String {
    let code = status.as_u16();
    if status.is_redirection() {
        return format!(
            "models returned {code}, a redirect; it is not followed because the key would travel with it"
        );
    }
    let reason = refusal(body, key);
    if reason.is_empty() {
        format!("models returned {code}")
    } else {
        format!("models returned {code}: {reason}")
    }
}

/// The endpoint's explanation: Anthropic's `error.type: error.message`, or the
/// start of whatever else it sent. The key is blanked out should the endpoint
/// echo its request back.
fn refusal(body: &[u8], key: &str) -> String {
    let text = String::from_utf8_lossy(body);
    let said = serde_json::from_str::<Value>(&text)
        .ok()
        .and_then(|v| {
            let error = v.get("error")?;
            let message = error.get("message")?.as_str()?;
            Some(match error.get("type").and_then(Value::as_str) {
                Some(kind) => format!("{kind}: {message}"),
                None => message.to_owned(),
            })
        })
        .unwrap_or_else(|| text.into_owned());
    clip(&said.replace(key, "[redacted]"))
}

/// One line, at most [`MAX_REASON_CHARS`] characters.
fn clip(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(MAX_REASON_CHARS)
        .collect()
}

/// The models of one page. `display_name` ("Claude Sonnet 4.6") is not a model
/// to request, so only `id` is read; ids are trimmed and never patterns.
fn parse_models(body: &Value) -> Result<Vec<Listed>, ProviderError> {
    let data = body
        .get("data")
        .and_then(Value::as_array)
        .ok_or_else(|| ProviderError::Http("models carried no data list".into()))?;
    Ok(data
        .iter()
        .filter_map(|model| {
            let id = model.get("id").and_then(Value::as_str)?.trim();
            (!id.is_empty() && !id.contains(['*', '?'])).then(|| Listed {
                id: id.to_owned(),
                lifecycle: Lifecycle::of(model),
            })
        })
        .collect())
}

/// `after_id` for the next page: the page's `last_id`, only while `has_more`. A
/// `has_more` without a `last_id` cannot be followed, and stopping there would
/// hand back a list that looks complete and is not.
fn next_cursor(body: &Value) -> Result<Option<String>, ProviderError> {
    if body.get("has_more").and_then(Value::as_bool) != Some(true) {
        return Ok(None);
    }
    body.get("last_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(|id| Some(id.to_owned()))
        .ok_or_else(|| {
            ProviderError::Http("models reported more pages but no last_id to continue from".into())
        })
}

#[cfg(test)]
mod tests;
