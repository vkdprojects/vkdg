use super::cache_diagnostics::{CacheHistory, CacheWrite, Conversation, Seen};
use super::input_estimates::{reported_to_raw, InputCalibrator};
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
use vkdg_core::efficiency::{DeliverySource, InputEstimate, OptimizationReport};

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
    /// client sent it compressed. Also the input estimate made before the
    /// request ran with the provider's own count beside it, why a prompt-cache
    /// write happened and with which lifetimes, the model that went upstream
    /// and the price snapshot the cost was computed with. Content-free. Absent
    /// for a request none of this applies to and for rows written by an older
    /// build, which stay unknown: nothing is derived for them afterwards.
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
/// Status of a row whose response completed.
pub const STATUS_COMPLETED: &str = "completed";

/// Request history for the admin API, persisted in SQLite so it survives a
/// restart. Holds metadata only: never prompts, responses, or credentials
/// (invariant 3 applies here as it does to `DecisionRecord`).
///
/// Beside the rows it keeps two small in-memory learners, both fed only by
/// [`RequestLog::finish`] and rebuilt from the stored rows when the log opens:
/// the input calibrator (what providers count against the gateway's own
/// estimate) and the cache history (the newest request of each conversation).
/// A key that opts out of history writes no row, so it teaches them nothing.
pub struct RequestLog {
    conn: Mutex<rusqlite::Connection>,
    retain: usize,
    calibrator: InputCalibrator,
    history: CacheHistory,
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
        let log = Self {
            conn: Mutex::new(conn),
            retain: retain.max(1),
            calibrator: InputCalibrator::default(),
            history: CacheHistory::default(),
        };
        log.restore();
        Ok(log)
    }

    /// Rebuilds, from the stored rows that carry what they need, what the calibrator and the
    /// cache history had learned before a restart, oldest row first. Rows written by older
    /// builds carry none of it and stay unknown. Runs while the log opens, before it is shared.
    fn restore(&self) {
        let conn = self.conn.lock();
        let mut query = match conn.prepare(
            "SELECT record FROM requests
             WHERE status != ?1 AND record LIKE '%\"upstream_model\"%'
             ORDER BY seq ASC",
        ) {
            Ok(query) => query,
            Err(e) => {
                eprintln!("request log restore failed: {e}");
                return;
            }
        };
        let rows = match query.query_map([STATUS_PENDING], |row| row.get::<_, String>(0)) {
            Ok(rows) => rows,
            Err(e) => {
                eprintln!("request log restore failed: {e}");
                return;
            }
        };
        for json in rows.flatten() {
            if let Ok(record) = serde_json::from_str::<RequestRecord>(&json) {
                self.learn(&record);
            }
        }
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
    ///
    /// Settlement also completes the row's report, once, and never touches the
    /// tokens or cost above:
    /// - `price` is kept as the snapshot the cost was computed with, so a later
    ///   price change never reprices the row;
    /// - the input the provider reported is set beside the estimate made before
    ///   the request ran, and a completed response teaches the input
    ///   calibrator. A failed or cancelled response, a replay and a response
    ///   that reported no input teach it nothing;
    /// - a request that wrote to the provider's prompt cache gets a diagnostic:
    ///   why, set against the previous request of its conversation, and with
    ///   which lifetimes the provider reported.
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
        // Only the call that finds the row pending settles it, and so only that call may teach
        // the estimators: a retry after a failed usage write finds the row already settled.
        let was_pending = r.status == STATUS_PENDING;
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
            if let Some(price) = price {
                // The rates this cost was computed with, as they were for this request.
                r.optimization
                    .get_or_insert_with(OptimizationReport::default)
                    .price = Some(price.snapshot());
            }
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
        let settles = was_pending && r.status != STATUS_PENDING;
        if settles && !replayed {
            self.settle_report(&mut r, tokens);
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
        if settles {
            // After the row is stored, so a write that failed leaves nothing learned.
            self.learn(&r);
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

    /// The input-token estimate for a request about to be sent upstream on `connection_id` as
    /// `model` (the model name that goes upstream), for the client key `key_id`. `raw_tokens` is
    /// the plain estimate of the request exactly as it will be sent. The estimate is made from
    /// what earlier responses taught, before this request can teach anything: it never includes
    /// the request's own measurement, which [`RequestLog::finish`] adds when the response ends.
    pub fn predict_input(
        &self,
        key_id: &str,
        connection_id: &str,
        model: &str,
        raw_tokens: u32,
    ) -> InputEstimate {
        self.calibrator
            .predict(key_id, connection_id, model, raw_tokens)
    }

    /// Completes the report of the row that is settling now: the input the provider reported,
    /// beside the estimate made before the request ran, and why a cache write happened. Needs
    /// the row's final status and duration.
    fn settle_report(&self, r: &mut RequestRecord, tokens: vkdg_core::pricing::BilledTokens) {
        if r.status == STATUS_COMPLETED && tokens.input > 0 {
            let estimate = r
                .optimization
                .as_mut()
                .and_then(|report| report.input_estimate.as_mut());
            if let Some(estimate) = estimate {
                estimate.reported_tokens = Some(tokens.input);
                estimate.ratio = (estimate.raw_tokens > 0)
                    .then(|| reported_to_raw(tokens.input, estimate.raw_tokens));
            }
        }
        let write = CacheWrite::of(tokens);
        if write.total > 0 {
            let (conversation, seen) = (conversation_of(r), seen_of(r));
            let diagnostic = self
                .history
                .diagnose(conversation.as_ref().zip(seen.as_ref()), write);
            r.optimization
                .get_or_insert_with(OptimizationReport::default)
                .provider_cache = Some(diagnostic);
        }
    }

    /// Remembers what a settled row shows: the measured input for the calibrator, and the
    /// request for its conversation's history. Runs once as a row settles and again, row by row,
    /// when the log reopens, so both paths teach the same thing.
    fn learn(&self, r: &RequestRecord) {
        if r.replayed() {
            return;
        }
        let Some(report) = r.optimization.as_ref() else {
            return;
        };
        if let (Some(key), Some(connection), Some(model)) = (
            r.key_id.as_deref(),
            r.connection_id.as_deref(),
            report.upstream_model.as_deref(),
        ) {
            let measured = report
                .input_estimate
                .as_ref()
                .filter(|_| r.status == STATUS_COMPLETED)
                .and_then(|estimate| {
                    estimate
                        .reported_tokens
                        .map(|reported| (estimate.raw_tokens, reported))
                });
            if let Some((raw_tokens, reported)) = measured {
                self.calibrator
                    .observe(key, connection, model, raw_tokens, reported);
            }
        }
        // A request the provider did not process (no usage reported) never refreshed a cache.
        if r.input_tokens.is_some_and(|tokens| tokens > 0) {
            if let (Some(conversation), Some(seen)) = (conversation_of(r), seen_of(r)) {
                self.history.record(&conversation, seen);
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

/// The conversation a row belongs to, when it can be followed: it needs the client key, the
/// session reference and the model that went upstream.
fn conversation_of(r: &RequestRecord) -> Option<Conversation> {
    let model = r.optimization.as_ref()?.upstream_model.as_deref()?;
    Conversation::new(r.key_id.as_deref()?, r.session_ref.as_deref()?, model)
}

/// The row as the cache history keeps a request; needs the connection that served it. A row
/// still being sent has no end yet, which counts as its start.
fn seen_of(r: &RequestRecord) -> Option<Seen> {
    let wrote_one_hour = r
        .optimization
        .as_ref()
        .and_then(|report| report.provider_cache.as_ref())
        .and_then(|diagnostic| diagnostic.cache_write_1h_tokens)
        .is_some_and(|tokens| tokens > 0);
    Some(Seen {
        started_at_ms: r.started_at_ms,
        ended_at_ms: r
            .started_at_ms
            .saturating_add(r.duration_ms.unwrap_or(0).max(0)),
        connection: r.connection_id.clone()?,
        message_count: r.message_count,
        input_tokens: r.input_tokens,
        wrote_one_hour,
    })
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
            ..BilledTokens::default()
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
            ..BilledTokens::default()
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
        let report = hit.optimization.as_ref().unwrap();
        assert!(
            report.price.is_none() && report.provider_cache.is_none(),
            "the call that really ran was priced and diagnosed; this replay was not"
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

    // Estimates, cache diagnostics and price snapshots, as settlement records them.
    mod settlement {
        use super::*;
        use serde_json::json;
        use vkdg_core::efficiency::{
            cache_reason, InputEstimate, ESTIMATE_BYTES_PER_4, ESTIMATE_PROVIDER_CALIBRATED,
        };
        use vkdg_core::pricing::{BilledTokens, ModelPrice};

        /// The key `record` writes rows for.
        const KEY: &str = "key-1";

        fn now_ms() -> i64 {
            chrono::Utc::now().timestamp_millis()
        }

        /// A pending upstream row as the pipeline writes it: the estimate made before the
        /// request ran, the model that went upstream and a conversation reference.
        fn estimated(id: &str, connection: &str, raw_tokens: u32) -> RequestRecord {
            let mut r = record(id, STATUS_PENDING);
            r.connection_id = Some(connection.into());
            r.session_ref = Some("0123456789abcdef".into());
            r.message_count = Some(10);
            r.started_at_ms = now_ms();
            r.optimization = Some(OptimizationReport {
                input_estimate: Some(InputEstimate {
                    raw_tokens,
                    tokens: raw_tokens,
                    method: ESTIMATE_BYTES_PER_4.into(),
                    calibration_samples: 0,
                    reported_tokens: None,
                    ratio: None,
                }),
                upstream_model: Some("m".into()),
                ..OptimizationReport::default()
            });
            r
        }

        fn reported(input: u64) -> BilledTokens {
            BilledTokens {
                input,
                output: 5,
                ..BilledTokens::default()
            }
        }

        fn settle(log: &RequestLog, id: &str, status: &str, tokens: BilledTokens) {
            log.finish(
                id,
                tokens,
                Some(status),
                None,
                None,
                None,
                ResponseTiming::default(),
            );
        }

        fn report_of(log: &RequestLog, id: &str) -> OptimizationReport {
            log.get(id).unwrap().optimization.unwrap()
        }

        // Refutes an estimate that is never paired with what the provider reported, a
        // prediction that already contains its own request's measurement, and a settlement
        // that rewrites usage with the estimate.
        #[test]
        fn a_completed_response_pairs_the_estimate_with_the_reported_input_and_teaches_the_next() {
            let log = RequestLog::new();
            for n in 0..8 {
                let id = format!("learn-{n}");
                log.push(&estimated(&id, "conn", 10_000));
                let p = log.predict_input(KEY, "conn", "m", 10_000);
                assert_eq!(
                    (p.method.as_str(), p.tokens, p.calibration_samples),
                    (ESTIMATE_BYTES_PER_4, 10_000, n),
                    "the prediction is made before this request is observed"
                );
                settle(&log, &id, "completed", reported(15_000));
            }
            let p = log.predict_input(KEY, "conn", "m", 10_000);
            assert_eq!(
                (p.method.as_str(), p.tokens, p.calibration_samples),
                (ESTIMATE_PROVIDER_CALIBRATED, 15_000, 8)
            );

            let row = log.get("learn-0").unwrap();
            assert_eq!(
                (row.input_tokens, row.output_tokens),
                (Some(15_000), Some(5)),
                "usage is the provider's count, never the estimate"
            );
            let estimate = report_of(&log, "learn-0").input_estimate.unwrap();
            assert_eq!(
                (
                    estimate.raw_tokens,
                    estimate.tokens,
                    estimate.method.as_str()
                ),
                (10_000, 10_000, ESTIMATE_BYTES_PER_4),
                "the row keeps the prediction it was made with"
            );
            assert_eq!(estimate.reported_tokens, Some(15_000));
            assert!(estimate
                .ratio
                .is_some_and(|ratio| (ratio - 1.5).abs() < 1e-9));
        }

        // Refutes learning from anything but a completed upstream response that reported
        // input: a failed or cancelled response, a silent one and a replay must stay out of the
        // calibration, and none may claim a measured input.
        #[test]
        fn failed_cancelled_silent_and_replayed_responses_teach_nothing_and_claim_no_measurement() {
            let log = RequestLog::new();
            let mut replay = estimated("replay", "conn", 10_000);
            replay.optimization.as_mut().unwrap().delivery = DeliverySource::ResponseCache;
            log.push(&replay);
            for id in ["failed", "cancelled", "silent"] {
                log.push(&estimated(id, "conn", 10_000));
            }
            settle(&log, "failed", "failed", reported(15_000));
            settle(&log, "cancelled", "cancelled", reported(15_000));
            settle(&log, "silent", "completed", BilledTokens::default());
            settle(&log, "replay", "completed", reported(15_000));

            assert_eq!(
                log.predict_input(KEY, "conn", "m", 10_000)
                    .calibration_samples,
                0
            );
            for id in ["failed", "cancelled", "silent", "replay"] {
                let estimate = report_of(&log, id).input_estimate.unwrap();
                assert_eq!(
                    (estimate.reported_tokens, estimate.ratio),
                    (None, None),
                    "{id}"
                );
            }
        }

        // Refutes wiring that scopes learning on the model the client asked for, or ignores
        // the key or the serving connection: only the key, connection and upstream model of the
        // row itself may match a later prediction.
        #[test]
        fn what_one_key_connection_or_upstream_model_taught_never_reaches_another() {
            let log = RequestLog::new();
            for n in 0..8 {
                let mut other = estimated(&format!("other-{n}"), "conn", 10_000);
                other.key_id = Some("key-2".into());
                // The model the client asked for is not the scope; the upstream model is.
                other.model = "alias".into();
                log.push(&other);
                settle(&log, &other.request_id, "completed", reported(20_000));
            }
            let taught = log.predict_input("key-2", "conn", "m", 10_000);
            assert_eq!(
                (taught.method.as_str(), taught.tokens),
                (ESTIMATE_PROVIDER_CALIBRATED, 20_000)
            );
            for (key, connection, model) in [
                (KEY, "conn", "m"),
                ("key-2", "elsewhere", "m"),
                ("key-2", "conn", "alias"),
            ] {
                let p = log.predict_input(key, connection, model, 10_000);
                assert_eq!(
                    (p.method.as_str(), p.calibration_samples),
                    (ESTIMATE_BYTES_PER_4, 0),
                    "{key}/{connection}/{model}"
                );
            }
        }

        // Refutes a second settlement of the same row counting its measurement again.
        #[test]
        fn a_row_settles_once_so_its_measurement_is_taught_once() {
            let log = RequestLog::new();
            log.push(&estimated("once", "conn", 10_000));
            for _ in 0..2 {
                settle(&log, "once", "completed", reported(15_000));
            }
            assert_eq!(
                log.predict_input(KEY, "conn", "m", 10_000)
                    .calibration_samples,
                1
            );
        }

        // Refutes a cost nobody can audit (no record of the rates behind it), a snapshot made
        // for a row with no price, and lifetimes invented for an aggregate-only response.
        #[test]
        fn settlement_keeps_the_price_the_cost_used_and_the_lifetimes_the_provider_reported() {
            let log = RequestLog::new();
            for id in ["split", "aggregate", "free"] {
                log.push(&estimated(id, "conn", 10_000));
            }
            let price = ModelPrice::new("m", 3_000_000, 15_000_000);
            let split = BilledTokens {
                input: 2_000,
                output: 10,
                cache_write: 1_000,
                cache_write_5m: Some(400),
                cache_write_1h: Some(600),
                ..BilledTokens::default()
            };
            let aggregate = BilledTokens {
                cache_write_5m: None,
                cache_write_1h: None,
                ..split
            };
            let timing = ResponseTiming::default();
            log.finish(
                "split",
                split,
                Some("completed"),
                Some(&price),
                None,
                None,
                timing,
            );
            log.finish(
                "aggregate",
                aggregate,
                Some("completed"),
                Some(&price),
                None,
                None,
                timing,
            );
            log.finish("free", split, Some("completed"), None, None, None, timing);

            let row = log.get("split").unwrap();
            let report = row.optimization.as_ref().unwrap();
            let snapshot = report.price.as_ref().expect("a priced row keeps its rates");
            assert_eq!(snapshot, &price.snapshot());
            assert_eq!(row.cost_microdollars, Some(price.cost_microdollars(split)));
            assert_eq!(
                Some(snapshot.cost_microdollars(split)),
                row.cost_microdollars,
                "the snapshot reproduces the recorded cost"
            );
            let d = report.provider_cache.as_ref().unwrap();
            assert_eq!(
                (
                    d.cache_write_5m_tokens,
                    d.cache_write_1h_tokens,
                    d.cache_write_unspecified_tokens
                ),
                (Some(400), Some(600), Some(0))
            );
            assert!(!d.large_write);

            let d = report_of(&log, "aggregate").provider_cache.unwrap();
            assert_eq!(
                (
                    d.cache_write_5m_tokens,
                    d.cache_write_1h_tokens,
                    d.cache_write_unspecified_tokens
                ),
                (None, None, Some(1_000)),
                "no split reported: the whole write is unspecified, not assumed five-minute"
            );

            let free = log.get("free").unwrap();
            assert_eq!(free.cost_microdollars, None);
            assert!(
                free.optimization.as_ref().unwrap().price.is_none(),
                "no price is unknown, not a zero-rate snapshot"
            );
        }

        // Refutes diagnostics computed in settlement order: a request that started earlier but
        // settled later must neither be compared with a later one (a negative gap) nor replace
        // it as the conversation's newest request.
        #[test]
        fn cache_history_follows_start_order_when_responses_settle_out_of_order() {
            let log = RequestLog::new();
            // Starts in the future: their recorded duration is negative and counts as zero, so
            // no request overlaps another and only the start order is under test.
            let base = now_ms() + 3_600_000;
            let rows = [
                ("first", 0, "conn-a"),
                ("second", 60_000, "conn-a"),
                ("third", 120_000, "conn-b"),
                ("fourth", 180_000, "conn-b"),
            ];
            for (id, offset, connection) in rows {
                let mut r = estimated(id, connection, 10_000);
                r.started_at_ms = base + offset;
                log.push(&r);
            }
            let wrote = BilledTokens {
                input: 200_000,
                output: 5,
                cache_write: 150_000,
                ..BilledTokens::default()
            };
            for id in ["third", "first", "second", "fourth"] {
                settle(&log, id, "completed", wrote);
            }
            let diagnostic = |id: &str| report_of(&log, id).provider_cache.unwrap();

            let third = diagnostic("third");
            assert_eq!(
                third.reason,
                cache_reason::FIRST_OBSERVATION,
                "the first to settle finds an empty history"
            );
            let wire = serde_json::to_value(&third).unwrap();
            assert!(
                wire.get("previous_gap_ms")
                    .is_some_and(serde_json::Value::is_null),
                "an unknown gap is an explicit null, not a missing key or a zero"
            );
            for late in ["first", "second"] {
                let d = diagnostic(late);
                assert_eq!(
                    (d.reason.as_str(), d.previous_gap_ms),
                    (cache_reason::CONCURRENT_REQUEST, None),
                    "{late} started before a request that already settled"
                );
            }
            let fourth = diagnostic("fourth");
            assert_eq!(
                fourth.previous_gap_ms,
                Some(60_000),
                "compared with the third, the newest by start"
            );
            assert_eq!(
                fourth.connection_changed,
                Some(false),
                "the late settlements did not replace the third"
            );
            assert!(fourth.large_write);
        }

        // Refutes a restart that forgets what was learned: the calibration and the
        // conversation history are rebuilt from the stored rows, so a deploy neither turns
        // every active session into a "first observation" nor every estimate back into the
        // plain one.
        #[test]
        fn what_was_learned_survives_reopening_the_log() {
            let dir = std::env::temp_dir().join(format!("vkdg-learned-{}", uuid::Uuid::new_v4()));
            let path = dir.join("requests.db");
            let last_start = {
                let log = RequestLog::open(&path, 100).unwrap();
                for n in 0..8 {
                    let id = format!("row-{n}");
                    log.push(&estimated(&id, "conn", 10_000));
                    settle(&log, &id, "completed", reported(15_000));
                }
                log.get("row-7").unwrap().started_at_ms
            };

            let log = RequestLog::open(&path, 100).unwrap();
            let p = log.predict_input(KEY, "conn", "m", 10_000);
            assert_eq!(
                (p.method.as_str(), p.tokens, p.calibration_samples),
                (ESTIMATE_PROVIDER_CALIBRATED, 15_000, 8)
            );
            let mut next = estimated("after-restart", "conn", 10_000);
            next.started_at_ms = last_start + 60_000;
            log.push(&next);
            let wrote = BilledTokens {
                input: 200_000,
                output: 5,
                cache_write: 150_000,
                ..BilledTokens::default()
            };
            settle(&log, "after-restart", "completed", wrote);
            let d = report_of(&log, "after-restart").provider_cache.unwrap();
            assert_ne!(d.reason, cache_reason::FIRST_OBSERVATION);
            assert_eq!(d.previous_gap_ms, Some(60_000));
            let _ = std::fs::remove_dir_all(dir);
        }

        // Refutes rows from before estimates and diagnostics failing to load, being given a
        // measurement they never had, or growing keys they have no use for; and a new row losing
        // the explicit "not measured yet" nulls the console reads.
        #[test]
        fn rows_from_before_estimates_stay_unknown_and_new_rows_keep_their_shape() {
            let old: RequestRecord = serde_json::from_value(json!({
                "request_id": "old", "model": "m", "api_type": "anthropic",
                "status": "completed", "started_at_ms": 1,
                "input_tokens": 900, "cache_write_tokens": 500,
                "optimization": {"delivery": "upstream", "cache": "miss"}
            }))
            .unwrap();
            let report = old.optimization.as_ref().unwrap();
            assert!(report.input_estimate.is_none() && report.provider_cache.is_none());
            assert!(report.price.is_none() && report.upstream_model.is_none());
            let written = serde_json::to_value(&old).unwrap();
            for key in [
                "input_estimate",
                "provider_cache",
                "price",
                "upstream_model",
            ] {
                assert!(
                    written["optimization"].get(key).is_none(),
                    "{key} written for a row that has none"
                );
            }

            let wire = serde_json::to_value(estimated("new", "conn", 10_000)).unwrap();
            let estimate = &wire["optimization"]["input_estimate"];
            assert_eq!(
                (
                    estimate["raw_tokens"].as_u64(),
                    estimate["tokens"].as_u64(),
                    estimate["method"].as_str()
                ),
                (Some(10_000), Some(10_000), Some("bytes_per_4"))
            );
            for unmeasured in ["reported_tokens", "ratio"] {
                assert!(
                    estimate
                        .get(unmeasured)
                        .is_some_and(serde_json::Value::is_null),
                    "{unmeasured} is an explicit null until the response is measured"
                );
            }
            assert_eq!(wire["optimization"]["upstream_model"], "m");
        }
    }
}
