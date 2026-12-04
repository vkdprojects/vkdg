use super::usage;
use crate::{
    error::{AdminError, AdminErrorResponse},
    handlers::session::get_session,
    router::AdminState,
};
use axum::{
    extract::{Path, Query, State},
    response::{IntoResponse, Response},
    Json,
};
use http::{HeaderMap, StatusCode};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use vkdg_core::efficiency::{DeliverySource, OptimizationReport};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExcludedInfo {
    pub id: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DecisionInfo {
    pub route_id: Option<String>,
    pub attempt_count: u32,
    pub candidates_excluded: Vec<ExcludedInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RequestRecord {
    pub request_id: String,
    pub model: String,
    pub api_type: String,
    pub status: String,
    pub connection_id: Option<String>,
    /// Client API key id (never the key itself); `anonymous` when auth is off.
    #[serde(default)]
    pub key_id: Option<String>,
    pub started_at_ms: i64,
    pub duration_ms: Option<i64>,
    pub decision: Option<DecisionInfo>,
    /// Tokens the response reported, read from the body the client received.
    /// Absent until the body finishes, or when the provider reported none.
    #[serde(default)]
    pub input_tokens: Option<u64>,
    #[serde(default)]
    pub output_tokens: Option<u64>,
    /// Cost in microdollars from the provider's list price; absent when the
    /// provider declares no price for the model (subscription, free tier).
    #[serde(default)]
    pub cost_microdollars: Option<u64>,
    /// Model stop reason: `end_turn`, `max_tokens`, `tool_use`, `stop_sequence`.
    /// Absent until the stream ends. Key for diagnosing empty responses.
    #[serde(default)]
    pub stop_reason: Option<String>,
    /// Error message when status is `failed`. Never contains prompt text.
    #[serde(default)]
    pub error_message: Option<String>,
    /// Whether extended reasoning (thinking) was requested by the client.
    #[serde(default)]
    pub thinking_requested: Option<bool>,
    /// Number of messages in the conversation (proxy for context depth).
    #[serde(default)]
    pub message_count: Option<u32>,
    /// Pipeline phase timestamps: [(`phase_name`, `unix_ms`), ...].
    /// Populated at request start; absent when the record was written by an older build.
    #[serde(default)]
    pub state_transitions: Option<Vec<(String, i64)>>,
    /// Prompt cache tokens: read from and written to the provider's cache.
    /// Absent when the provider reported no cache activity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_tokens: Option<u64>,
    /// Kiro context window usage as a percentage (0–100+). Only set when the
    /// Kiro provider reported a `contextUsageEvent`. Absent for all other providers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_usage_pct: Option<f64>,
    /// What the gateway did with this request besides forwarding it: where the
    /// response came from (upstream, response cache, deduplicated), the cache
    /// and dedup outcomes, prefix warm-up, compression (applied, or measured
    /// only), summarisation, and the encoding of the request body when the
    /// client sent it compressed. Content-free. Absent for a plain upstream
    /// request and for rows written by an older build.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub optimization: Option<OptimizationReport>,
    /// Short reference to the conversation: the first 16 hex digits of the
    /// gateway's SHA-256 session key, never the client's own session header.
    /// Absent when no conversation could be identified.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_ref: Option<String>,
    /// The model name exactly as the client sent it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_requested: Option<String>,
    /// Milliseconds from the start of the request to the first response-body
    /// bytes the gateway released. Measured; absent when no body was sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttfb_ms: Option<i64>,
    /// Milliseconds from the start of the request to the first content of a
    /// streamed response (a text, reasoning or tool-call fragment). Measured;
    /// absent for a response that was not streamed or carried no content,
    /// never estimated from other timings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttft_ms: Option<i64>,
}

impl RequestRecord {
    /// True when the response body replays bytes an earlier upstream call
    /// produced (the response cache, or another request's shared result)
    /// instead of coming from this request's own upstream call. Its usage
    /// frames belong to that earlier call: they are never new provider usage.
    pub fn replayed(&self) -> bool {
        self.optimization
            .as_ref()
            .is_some_and(|o| o.delivery != DeliverySource::Upstream)
    }
}

/// First-byte and first-content times measured while a response body was sent.
/// A value is `None` when it was not measured, never a guess.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ResponseTiming {
    pub ttfb_ms: Option<i64>,
    pub ttft_ms: Option<i64>,
}

/// Status of a row whose response body is still being sent.
pub const STATUS_PENDING: &str = "pending";

/// Request history for the admin API, persisted in SQLite so it survives a
/// restart. Holds metadata only: never prompts, responses, or credentials
/// (invariant 3 applies here as it does to `DecisionRecord`).
pub struct RequestLog {
    conn: Mutex<rusqlite::Connection>,
    retain: usize,
}

/// Rows kept by default; older ones are pruned as new ones arrive.
pub const DEFAULT_RETAIN: usize = 10_000;

impl RequestLog {
    /// In-memory log (tests, and when no data directory is available).
    pub fn new() -> Arc<Self> {
        let conn = rusqlite::Connection::open_in_memory().expect("in-memory sqlite");
        Arc::new(Self::init(conn, DEFAULT_RETAIN).expect("request log schema"))
    }

    /// Open (or create) the log at `path`, keeping the newest `retain` rows.
    pub fn open(path: &std::path::Path, retain: usize) -> Result<Arc<Self>, String> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        }
        let conn =
            rusqlite::Connection::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
        Self::init(conn, retain).map(Arc::new)
    }

    fn init(mut conn: rusqlite::Connection, retain: usize) -> Result<Self, String> {
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA busy_timeout = 2000;
             CREATE TABLE IF NOT EXISTS requests (
                 seq         INTEGER PRIMARY KEY AUTOINCREMENT,
                 request_id  TEXT NOT NULL UNIQUE,
                 status      TEXT NOT NULL,
                 started_at  INTEGER NOT NULL,
                 record      TEXT NOT NULL
             );
             CREATE INDEX IF NOT EXISTS requests_status ON requests (status, seq);",
        )
        .map_err(|e| format!("request log init: {e}"))?;
        // Per-connection usage totals live beside the history but outlive its pruning.
        usage::init(&mut conn)?;
        Ok(Self {
            conn: Mutex::new(conn),
            retain: retain.max(1),
        })
    }

    /// Write (or rewrite) a row. A request id written again keeps its place
    /// and its `usage_settled` marker: replacing the row would clear the
    /// marker and let the usage totals count the request a second time.
    pub fn push(&self, r: &RequestRecord) {
        let Ok(json) = serde_json::to_string(r) else {
            return;
        };
        let conn = self.conn.lock();
        let written = conn
            .execute(
                "INSERT INTO requests (request_id, status, started_at, record)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT (request_id) DO UPDATE SET
                     status = excluded.status,
                     started_at = excluded.started_at,
                     record = excluded.record",
                rusqlite::params![r.request_id, r.status, r.started_at_ms, json],
            )
            .and_then(|_| {
                // Keep the newest `retain` rows. `seq` only grows, so this is an
                // index range delete, not a scan.
                conn.execute(
                    "DELETE FROM requests WHERE seq <= (SELECT MAX(seq) FROM requests) - ?1",
                    [i64::try_from(self.retain).unwrap_or(i64::MAX)],
                )
            });
        if let Err(e) = written {
            // Logging must never fail a request; the operator sees it here.
            eprintln!("request log write failed: {e}");
        }
    }

    /// Settle a row once its response body is done: record the tokens it
    /// reported, the stop reason, and the final status when still `pending`:
    /// `completed` when the stream completed cleanly or reached EOF without
    /// errors, `failed` when an error frame arrived or the stream was truncated
    /// before a terminal event, and `cancelled` when the client disconnected
    /// before a completed response.
    ///
    /// The first `finish` of a row whose status is final also adds it to the
    /// per-connection usage totals (see [`usage`]). A row settled that way is
    /// final: a later `finish` changes neither it nor the totals, so the two
    /// cannot drift apart.
    ///
    /// A row whose body was replayed (see [`RequestRecord::replayed`]) takes no
    /// tokens, cost, cache usage or context usage from the arguments: the body
    /// repeats an earlier call's usage frames. `timing` records the first-byte
    /// and first-content times the body measured.
    pub fn finish(
        &self,
        id: &str,
        tokens: vkdg_core::pricing::BilledTokens,
        status: Option<&str>,
        price: Option<&vkdg_core::pricing::ModelPrice>,
        stop_reason: Option<String>,
        context_usage_pct: Option<f64>,
        timing: ResponseTiming,
    ) {
        let mut conn = self.conn.lock();
        let Ok((json, settled)) = conn.query_row(
            "SELECT record, usage_settled FROM requests WHERE request_id = ?1",
            [id],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? != 0)),
        ) else {
            return;
        };
        if settled {
            return;
        }
        let Ok(mut r) = serde_json::from_str::<RequestRecord>(&json) else {
            return;
        };
        let replayed = r.replayed();
        let tokens = if replayed {
            vkdg_core::pricing::BilledTokens::default()
        } else {
            tokens
        };
        let context_usage_pct = context_usage_pct.filter(|_| !replayed);
        if tokens.input + tokens.output > 0 {
            r.input_tokens = Some(tokens.input);
            r.output_tokens = Some(tokens.output);
            r.cost_microdollars = price.map(|p| p.cost_microdollars(tokens));
        }
        if tokens.cache_read > 0 {
            r.cache_read_tokens = Some(tokens.cache_read);
        }
        if tokens.cache_write > 0 {
            r.cache_write_tokens = Some(tokens.cache_write);
        }
        if let Some(sr) = stop_reason {
            r.stop_reason = Some(sr);
        }
        if let Some(pct) = context_usage_pct {
            r.context_usage_pct = Some(pct);
        }
        r.ttfb_ms = timing.ttfb_ms.or(r.ttfb_ms);
        r.ttft_ms = timing.ttft_ms.or(r.ttft_ms);
        if r.status == STATUS_PENDING {
            if let Some(status) = status {
                status.clone_into(&mut r.status);
            }
            r.duration_ms = Some(chrono::Utc::now().timestamp_millis() - r.started_at_ms);
        }
        let Ok(json) = serde_json::to_string(&r) else {
            return;
        };
        if let Err(e) = conn.execute(
            "UPDATE requests SET status = ?2, record = ?3 WHERE request_id = ?1",
            rusqlite::params![id, r.status, json],
        ) {
            eprintln!("request log update failed: {e}");
            return;
        }
        if r.status != STATUS_PENDING {
            // A failure leaves the row unsettled; the next start counts it.
            let counted = conn.transaction().and_then(|tx| {
                usage::settle_once(&tx, &r)?;
                tx.commit()
            });
            if let Err(e) = counted {
                eprintln!("usage totals update failed: {e}");
            }
        }
    }

    /// Newest first, optionally filtered by status.
    pub fn list(&self, limit: usize, status_filter: Option<&str>) -> (Vec<RequestRecord>, bool) {
        let conn = self.conn.lock();
        let fetch = i64::try_from(limit.saturating_add(1)).unwrap_or(i64::MAX);
        let rows: rusqlite::Result<Vec<String>> = match status_filter {
            Some(status) => conn
                .prepare("SELECT record FROM requests WHERE status = ?1 ORDER BY seq DESC LIMIT ?2")
                .and_then(|mut st| {
                    st.query_map(rusqlite::params![status, fetch], |r| r.get(0))?
                        .collect()
                }),
            None => conn
                .prepare("SELECT record FROM requests ORDER BY seq DESC LIMIT ?1")
                .and_then(|mut st| st.query_map([fetch], |r| r.get(0))?.collect()),
        };
        let mut records: Vec<RequestRecord> = rows
            .unwrap_or_default()
            .iter()
            .filter_map(|j| serde_json::from_str(j).ok())
            .collect();
        let has_more = records.len() > limit;
        records.truncate(limit);
        (records, has_more)
    }

    /// Newest first, finished rows only (a row still streaming has no outcome
    /// to count yet). Returns at most `limit` rows and whether older ones
    /// remain. The lock is released before the rows are decoded, so reading a
    /// large window never stalls the request path that writes them.
    pub fn settled(&self, limit: usize) -> (Vec<RequestRecord>, bool) {
        let fetch = i64::try_from(limit.saturating_add(1)).unwrap_or(i64::MAX);
        let rows: Vec<String> = {
            let conn = self.conn.lock();
            conn.prepare(
                "SELECT record FROM requests WHERE status != ?1 ORDER BY seq DESC LIMIT ?2",
            )
            .and_then(|mut st| {
                st.query_map(rusqlite::params![STATUS_PENDING, fetch], |r| r.get(0))?
                    .collect()
            })
            .unwrap_or_default()
        };
        let mut records: Vec<RequestRecord> = rows
            .iter()
            .filter_map(|j| serde_json::from_str(j).ok())
            .collect();
        let has_more = records.len() > limit;
        records.truncate(limit);
        (records, has_more)
    }

    pub fn get(&self, id: &str) -> Option<RequestRecord> {
        let conn = self.conn.lock();
        let json: String = conn
            .query_row(
                "SELECT record FROM requests WHERE request_id = ?1",
                [id],
                |r| r.get(0),
            )
            .ok()?;
        serde_json::from_str(&json).ok()
    }

    /// What this gateway has counted for the connections that make up one
    /// account (see [`usage`]); `None` when the totals could not be read.
    pub fn local_usage(&self, connection_ids: &[&str], now_ms: i64) -> Option<usage::LocalUsage> {
        let conn = self.conn.lock();
        usage::local_usage(&conn, connection_ids, now_ms)
            .map_err(|e| eprintln!("usage totals read failed: {e}"))
            .ok()
    }
}

#[derive(Serialize)]
struct RequestList {
    items: Vec<RequestRecord>,
    has_more: bool,
    cursor: Option<String>,
}

#[derive(Deserialize)]
pub struct ListQuery {
    pub limit: Option<usize>,
    pub status: Option<String>,
}

pub async fn list_requests(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Query(q): Query<ListQuery>,
) -> Response {
    if get_session(&state, &headers).is_none() {
        return AdminErrorResponse(StatusCode::UNAUTHORIZED, AdminError::unauthorized())
            .into_response();
    }
    let limit = q.limit.unwrap_or(50).min(200);
    let (items, has_more) = state.request_log.list(limit, q.status.as_deref());
    Json(RequestList {
        items,
        has_more,
        cursor: None,
    })
    .into_response()
}

pub async fn get_request(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if get_session(&state, &headers).is_none() {
        return AdminErrorResponse(StatusCode::UNAUTHORIZED, AdminError::unauthorized())
            .into_response();
    }
    match state.request_log.get(&id) {
        Some(r) => Json(r).into_response(),
        None => {
            AdminErrorResponse(StatusCode::NOT_FOUND, AdminError::not_found(&id)).into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::SessionStore;
    use axum::extract::State;
    use http::HeaderMap;
    use std::sync::Arc;
    use std::time::Instant;
    use tokio::sync::watch;
    use vkdg_config::ConfigSnapshot;

    fn make_state() -> AdminState {
        let snap = ConfigSnapshot::default_empty();
        let (_tx, rx) = watch::channel(Arc::new(snap));
        AdminState {
            sessions: SessionStore::new("tok".into()),
            config_rx: rx,
            started_at: Arc::new(Instant::now()),
            key_store: Arc::new(vkdg_governance::VirtualKeyStore::in_memory().unwrap()),
            request_log: RequestLog::new(),
            combos: None,
            reload_plugins: None,
            connection_tester: None,
            catalog: None,
            logins: None,
            gateway_store: None,
            config_tx: None,
            efficiency: None,
        }
    }

    fn authed_headers(state: &AdminState) -> HeaderMap {
        let session = state.sessions.bootstrap_login().unwrap();
        let mut h = HeaderMap::new();
        let val = format!("vkdg_session={}", session.session_id);
        h.insert(
            http::header::COOKIE,
            http::HeaderValue::from_str(&val).unwrap(),
        );
        h
    }

    #[tokio::test]
    async fn list_requests_requires_session() {
        let state = make_state();
        let resp = list_requests(
            State(state),
            HeaderMap::new(),
            Query(ListQuery {
                limit: None,
                status: None,
            }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn list_requests_returns_records() {
        let state = make_state();
        state.request_log.push(&RequestRecord {
            request_id: "req-1".into(),
            model: "claude-3-opus".into(),
            api_type: "messages".into(),
            status: "success".into(),
            connection_id: Some("conn-a".into()),
            key_id: None,
            started_at_ms: 1000,
            duration_ms: Some(42),
            decision: None,
            input_tokens: None,
            output_tokens: None,
            cost_microdollars: None,
            stop_reason: None,
            error_message: None,
            thinking_requested: None,
            message_count: None,
            state_transitions: None,
            cache_read_tokens: None,
            cache_write_tokens: None,
            context_usage_pct: None,
            optimization: None,
            session_ref: None,
            model_requested: None,
            ttfb_ms: None,
            ttft_ms: None,
        });
        state.request_log.push(&RequestRecord {
            request_id: "req-2".into(),
            model: "claude-3-sonnet".into(),
            api_type: "messages".into(),
            status: "error".into(),
            connection_id: None,
            key_id: None,
            started_at_ms: 2000,
            duration_ms: None,
            decision: None,
            input_tokens: None,
            output_tokens: None,
            cost_microdollars: None,
            stop_reason: None,
            error_message: None,
            thinking_requested: None,
            message_count: None,
            state_transitions: None,
            cache_read_tokens: None,
            cache_write_tokens: None,
            context_usage_pct: None,
            optimization: None,
            session_ref: None,
            model_requested: None,
            ttfb_ms: None,
            ttft_ms: None,
        });
        let headers = authed_headers(&state);
        let resp = list_requests(
            State(state),
            headers,
            Query(ListQuery {
                limit: Some(10),
                status: None,
            }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let val: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(val["items"].as_array().unwrap().len(), 2);
    }

    fn record(id: &str, status: &str) -> RequestRecord {
        RequestRecord {
            request_id: id.into(),
            model: "m".into(),
            api_type: "anthropic".into(),
            status: status.into(),
            connection_id: None,
            key_id: Some("key-1".into()),
            started_at_ms: 0,
            duration_ms: Some(1),
            decision: None,
            input_tokens: None,
            output_tokens: None,
            cost_microdollars: None,
            stop_reason: None,
            error_message: None,
            thinking_requested: None,
            message_count: None,
            state_transitions: None,
            cache_read_tokens: None,
            cache_write_tokens: None,
            context_usage_pct: None,
            optimization: None,
            session_ref: None,
            model_requested: None,
            ttfb_ms: None,
            ttft_ms: None,
        }
    }

    // The log lived in memory: every restart or deploy wiped request history.
    #[test]
    fn history_survives_reopen_newest_first_and_is_pruned() {
        let dir = std::env::temp_dir().join(format!("vkdg-reqlog-{}", uuid::Uuid::new_v4()));
        let path = dir.join("requests.db");
        {
            let log = RequestLog::open(&path, 3).unwrap();
            for (i, st) in ["completed", "failed", "completed", "completed"]
                .iter()
                .enumerate()
            {
                log.push(&record(&format!("r{i}"), st));
            }
        }
        let log = RequestLog::open(&path, 3).unwrap();
        let (items, more) = log.list(10, None);
        let ids: Vec<&str> = items.iter().map(|r| r.request_id.as_str()).collect();
        assert_eq!(ids, ["r3", "r2", "r1"], "newest first, oldest pruned");
        assert!(!more);
        let (failed, _) = log.list(10, Some("failed"));
        assert_eq!(failed.len(), 1);
        assert_eq!(log.get("r1").unwrap().key_id.as_deref(), Some("key-1"));
        assert!(log.get("r0").is_none());
        let (one, more) = log.list(1, None);
        assert_eq!((one.len(), more), (1, true));
        let _ = std::fs::remove_dir_all(dir);
    }

    // Streaming rows were written when headers left, so they said `completed`
    // with no tokens even for a stream the client abandoned halfway.
    #[test]
    fn finish_settles_pending_rows_only() {
        let log = RequestLog::new();
        log.push(&record("streamed", STATUS_PENDING));
        log.push(&record("dropped", STATUS_PENDING));
        log.push(&record("failed", "failed"));
        use vkdg_core::pricing::{BilledTokens, ModelPrice};
        let t = |input, output| BilledTokens {
            input,
            output,
            ..BilledTokens::default()
        };
        let price = ModelPrice::new("m", 3_000_000, 15_000_000);
        let timing = ResponseTiming::default();
        log.finish(
            "streamed",
            t(11, 4),
            Some("completed"),
            Some(&price),
            None,
            None,
            timing,
        );
        log.finish(
            "dropped",
            t(11, 1),
            Some("cancelled"),
            None,
            None,
            None,
            timing,
        );
        log.finish(
            "failed",
            t(0, 0),
            Some("failed"),
            Some(&price),
            None,
            None,
            timing,
        );
        log.finish(
            "unknown",
            t(1, 1),
            Some("completed"),
            None,
            None,
            None,
            timing,
        );

        let r = log.get("streamed").unwrap();
        assert_eq!(r.status, "completed");
        assert_eq!((r.input_tokens, r.output_tokens), (Some(11), Some(4)));
        // 11 * $3/M + 4 * $15/M = 33 + 60 µ$.
        assert_eq!(r.cost_microdollars, Some(93));
        assert!(r.duration_ms.unwrap() > 1, "duration covers the stream");
        let d = log.get("dropped").unwrap();
        assert_eq!(d.status, "cancelled");
        assert_eq!(d.cost_microdollars, None, "no price is unknown, not $0");
        let f = log.get("failed").unwrap();
        assert_eq!((f.status.as_str(), f.input_tokens), ("failed", None));
        assert_eq!(f.duration_ms, Some(1), "a settled row keeps its duration");
        let (done, _) = log.list(10, Some("completed"));
        assert_eq!(done.len(), 1, "status column follows the record");
    }

    // Without these the console cannot show whether prompt caching works: the
    // numbers the provider reported must land on the stored row.
    #[test]
    fn finish_records_cache_read_and_write_tokens() {
        use vkdg_core::pricing::BilledTokens;
        let log = RequestLog::new();
        log.push(&record("cached", STATUS_PENDING));
        log.push(&record("cold", STATUS_PENDING));
        let tokens = |cache_read, cache_write| BilledTokens {
            input: 310,
            output: 5,
            cache_read,
            cache_write,
        };
        let timing = ResponseTiming::default();
        log.finish(
            "cached",
            tokens(200, 100),
            Some("completed"),
            None,
            None,
            None,
            timing,
        );
        log.finish(
            "cold",
            tokens(0, 0),
            Some("completed"),
            None,
            None,
            None,
            timing,
        );
        let r = log.get("cached").unwrap();
        assert_eq!(
            (r.cache_read_tokens, r.cache_write_tokens),
            (Some(200), Some(100))
        );
        let r = log.get("cold").unwrap();
        assert_eq!(
            (r.cache_read_tokens, r.cache_write_tokens),
            (None, None),
            "no cache activity stays absent, not zero"
        );
    }

    // History rows written before the cache fields existed must still load.
    #[test]
    fn a_record_stored_without_cache_fields_still_deserializes() {
        let mut json = serde_json::to_value(record("old", "completed")).unwrap();
        let obj = json.as_object_mut().unwrap();
        obj.remove("cache_read_tokens");
        obj.remove("cache_write_tokens");
        let r: RequestRecord = serde_json::from_value(json).unwrap();
        assert_eq!((r.cache_read_tokens, r.cache_write_tokens), (None, None));

        let mut with = record("new", "completed");
        with.cache_read_tokens = Some(7);
        with.cache_write_tokens = Some(9);
        let back: RequestRecord =
            serde_json::from_str(&serde_json::to_string(&with).unwrap()).unwrap();
        assert_eq!(
            (back.cache_read_tokens, back.cache_write_tokens),
            (Some(7), Some(9))
        );
    }

    fn replayed_record(id: &str) -> RequestRecord {
        let mut r = record(id, STATUS_PENDING);
        // A summary made before the request was replayed was really spent.
        let summary = serde_json::from_value(serde_json::json!({
            "model": "haiku", "connection_id": "c", "status": "completed",
            "input_tokens": 500, "output_tokens": 50, "latency_ms": 200
        }))
        .unwrap();
        r.optimization = Some(OptimizationReport {
            delivery: DeliverySource::ResponseCache,
            summary: Some(summary),
            ..OptimizationReport::default()
        });
        r
    }

    // A cache hit's body repeats the usage frames of the call that produced
    // it. Settling them made every replay look like billable provider usage.
    #[test]
    fn a_replayed_row_takes_no_provider_usage_but_still_settles() {
        use vkdg_core::pricing::{BilledTokens, ModelPrice};
        let log = RequestLog::new();
        log.push(&replayed_record("hit"));
        log.push(&record("fresh", STATUS_PENDING));
        let stale = BilledTokens {
            input: 900,
            output: 40,
            cache_read: 800,
            cache_write: 50,
        };
        let price = ModelPrice::new("m", 3_000_000, 15_000_000);
        for id in ["hit", "fresh"] {
            log.finish(
                id,
                stale,
                Some("completed"),
                Some(&price),
                Some("end_turn".into()),
                Some(61.0),
                ResponseTiming::default(),
            );
        }

        let hit = log.get("hit").unwrap();
        assert_eq!(hit.status, "completed", "a replay still has an outcome");
        assert_eq!(hit.stop_reason.as_deref(), Some("end_turn"));
        assert!(hit.duration_ms.is_some());
        assert_eq!(
            (hit.input_tokens, hit.output_tokens, hit.cost_microdollars),
            (None, None, None)
        );
        assert_eq!(
            (
                hit.cache_read_tokens,
                hit.cache_write_tokens,
                hit.context_usage_pct
            ),
            (None, None, None)
        );
        let kept = hit.optimization.as_ref().and_then(|o| o.summary.as_ref());
        assert_eq!(
            kept.map(|s| (s.input_tokens, s.output_tokens)),
            Some((Some(500), Some(50))),
            "the summary's spend survives the replay's settlement"
        );
        let fresh = log.get("fresh").unwrap();
        assert_eq!(
            (fresh.input_tokens, fresh.cache_read_tokens),
            (Some(900), Some(800))
        );
        assert!(fresh.cost_microdollars.is_some());
    }

    // First-byte and first-content times are only ever what the body measured:
    // a body with no stream has no first-token time, and it is not a zero.
    #[test]
    fn finish_records_measured_timing_and_leaves_the_rest_absent() {
        use vkdg_core::pricing::BilledTokens;
        let log = RequestLog::new();
        log.push(&record("streamed", STATUS_PENDING));
        log.push(&record("json", STATUS_PENDING));
        log.push(&record("silent", STATUS_PENDING));
        let none = BilledTokens::default();
        let finish = |id: &str, timing| {
            log.finish(id, none, Some("completed"), None, None, None, timing);
        };
        finish(
            "streamed",
            ResponseTiming {
                ttfb_ms: Some(180),
                ttft_ms: Some(950),
            },
        );
        finish(
            "json",
            ResponseTiming {
                ttfb_ms: Some(2_400),
                ttft_ms: None,
            },
        );
        finish("silent", ResponseTiming::default());

        let s = log.get("streamed").unwrap();
        assert_eq!((s.ttfb_ms, s.ttft_ms), (Some(180), Some(950)));
        let j = log.get("json").unwrap();
        assert_eq!((j.ttfb_ms, j.ttft_ms), (Some(2_400), None));
        let n = log.get("silent").unwrap();
        assert_eq!((n.ttfb_ms, n.ttft_ms), (None, None));
    }

    // Rows written before the efficiency fields existed must still load, a
    // plain upstream row must not grow keys it has no use for, and the
    // delivery source travels as the snake_case words the console reads.
    #[test]
    fn efficiency_fields_are_optional_on_the_wire_and_absent_when_unused() {
        use vkdg_core::efficiency::DedupOutcome;
        let plain = serde_json::to_value(record("plain", "completed")).unwrap();
        for key in [
            "optimization",
            "session_ref",
            "model_requested",
            "ttfb_ms",
            "ttft_ms",
        ] {
            assert!(plain.get(key).is_none(), "{key} written for a plain row");
        }
        let back: RequestRecord = serde_json::from_value(plain).unwrap();
        assert!(!back.replayed());

        let wire = serde_json::json!({
            "request_id": "r",
            "model": "m",
            "api_type": "anthropic",
            "status": "completed",
            "started_at_ms": 1,
            "optimization": {
                "delivery": "deduplicated",
                "dedup": "follower",
                "dedup_wait_ms": 12
            },
            "session_ref": "0123456789abcdef",
            "model_requested": "alias",
            "ttfb_ms": 5,
            "ttft_ms": 9
        });
        let r: RequestRecord = serde_json::from_value(wire).unwrap();
        assert!(r.replayed());
        let report = r.optimization.as_ref().unwrap();
        assert_eq!(report.dedup, Some(DedupOutcome::Follower));
        assert_eq!(report.dedup_wait_ms, Some(12));
        assert_eq!(r.session_ref.as_deref(), Some("0123456789abcdef"));
        assert_eq!(r.model_requested.as_deref(), Some("alias"));
        assert_eq!((r.ttfb_ms, r.ttft_ms), (Some(5), Some(9)));

        let round = serde_json::to_value(replayed_record("hit")).unwrap();
        assert_eq!(round["optimization"]["delivery"], "response_cache");
    }

    // Plausible wrong impl refuted: a history that re-projects rows into a fixed
    // view (dropping what a newer build records), or one that serves a row
    // written before shadow mode as a measurement instead of compression that
    // happened.
    #[test]
    fn warm_up_shadow_and_body_provenance_survive_storage_and_old_rows_read_as_applied() {
        use serde_json::{json, Value};
        let outcome = |extra: Value| {
            let mut c = json!({
                "strategy": "tool_result",
                "input_bytes_before": 8_000, "input_bytes_after": 5_000,
                "estimated_tokens_before": 2_000, "estimated_tokens_after": 1_250,
                "messages_before": 4, "messages_after": 4,
                "lossless": false, "elapsed_us": 90
            });
            c.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            c
        };
        let stored = |id: &str, report: Value| -> RequestRecord {
            serde_json::from_value(json!({
                "request_id": id, "model": "m", "api_type": "anthropic",
                "status": "completed", "started_at_ms": 1, "optimization": report
            }))
            .unwrap()
        };
        let log = RequestLog::new();
        log.push(&stored(
            "held",
            json!({
                "warmup": "follower", "warmup_wait_ms": 1_200,
                "request_encoding": "zstd",
                "request_wire_bytes": 100, "request_decoded_bytes": 900,
                "compression": outcome(json!({
                    "applied": false, "duplicate_results": 2, "duplicate_bytes": 3_000,
                    "by_class": [{
                        "class": "log", "results": 3,
                        "bytes_before": 8_000, "bytes_after": 5_000
                    }]
                }))
            }),
        ));
        log.push(&stored("old", json!({"compression": outcome(json!({}))})));

        let held = serde_json::to_value(log.get("held").unwrap()).unwrap();
        let report = &held["optimization"];
        assert_eq!(report["warmup"], "follower");
        assert_eq!(report["warmup_wait_ms"], 1_200);
        assert_eq!(report["request_encoding"], "zstd");
        assert_eq!(report["request_wire_bytes"], 100);
        assert_eq!(report["request_decoded_bytes"], 900);
        assert_eq!(report["compression"]["applied"], false);
        assert_eq!(report["compression"]["duplicate_results"], 2);
        assert_eq!(report["compression"]["by_class"][0]["class"], "log");

        let old = serde_json::to_value(log.get("old").unwrap()).unwrap();
        let compression = &old["optimization"]["compression"];
        assert_eq!(
            compression["applied"], true,
            "it was applied, before the field existed"
        );
        assert_eq!(compression["by_class"], json!([]));
        assert!(old["optimization"]["warmup"].is_null());
    }

    // Statistics must not count a response that is still being sent.
    #[test]
    fn settled_returns_finished_rows_newest_first() {
        let log = RequestLog::new();
        for (id, status) in [
            ("a", "completed"),
            ("b", STATUS_PENDING),
            ("c", "failed"),
            ("d", "completed"),
        ] {
            log.push(&record(id, status));
        }
        let (rows, more) = log.settled(10);
        let ids: Vec<&str> = rows.iter().map(|r| r.request_id.as_str()).collect();
        assert_eq!(ids, ["d", "c", "a"], "pending row left out, newest first");
        assert!(!more);
        let (rows, more) = log.settled(2);
        assert_eq!(rows.len(), 2);
        assert!(more, "an older settled row remains");
    }
}
