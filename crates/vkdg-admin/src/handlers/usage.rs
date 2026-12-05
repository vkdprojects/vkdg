//! Durable per-connection usage totals for the admin API.
//!
//! The request history keeps only its newest rows, so it cannot say how much a
//! connection has used. This module keeps small running totals in the same
//! SQLite file, per connection, UTC month and model, and settles each finished
//! request into them exactly once. They survive a restart and the history's
//! retention.
//!
//! What a total is, and is not:
//! - It counts what this gateway's responses reported. It is not provider
//!   billing: an ordinary inference API key cannot read workspace credit or
//!   spend limits, and nothing here is fetched from a provider.
//! - Cost is the list-price estimate a request was priced at when it finished,
//!   kept as recorded. A request that reported tokens but had no list price is
//!   counted as unpriced: its cost is unknown, never `0`.
//! - A request counts for a connection only when it used that connection's
//!   upstream. A response replayed from the gateway's response cache or shared
//!   by deduplication, a fusion or prompt-chain route (several upstreams
//!   behind one row) and a request that failed before an upstream request was
//!   built say nothing about an account and are left out.
//! - A key that opts out of history (`no_log`) writes no row, so its requests
//!   are not counted.
//! - The gateway's own calls on behalf of a request, such as summarising a long
//!   conversation, are usage of the account they ran on. They are counted
//!   apart (`internal`), on the connection the summary used and under the
//!   summary's model, once with the request that caused them, even when that
//!   request was itself a replay. They are never folded into the request's own
//!   tokens or cost, and a reused or skipped summary adds nothing.

use super::requests::{RequestRecord, STATUS_PENDING};
use chrono::{Datelike, TimeZone, Utc};
use rusqlite::{params, Connection, Transaction};
use serde::Serialize;
use std::collections::{BTreeMap, HashSet};
use vkdg_core::AttemptState;

/// Where every figure comes from: the responses this gateway served.
pub const SOURCE: &str = "gateway_requests";

/// Distinct models kept per connection and month. Further ones share
/// [`OTHER_MODEL`], so a client sending arbitrary model names cannot grow the
/// table without bound.
const MAX_MODELS_PER_MONTH: i64 = 32;
const OTHER_MODEL: &str = "(other)";
const UNKNOWN_MODEL: &str = "(unknown)";
/// Longest model name kept, in characters.
const MAX_MODEL_CHARS: usize = 128;
/// Unpriced models named per window.
const MAX_UNPRICED_MODELS: usize = 5;
const ROOT_TABLE: &str = "usage_totals";
const INTERNAL_TABLE: &str = "usage_internal_totals";

const TOTALS_SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS usage_totals (
        connection_id      TEXT    NOT NULL,
        month              INTEGER NOT NULL,
        model              TEXT    NOT NULL,
        completed          INTEGER NOT NULL DEFAULT 0,
        failed             INTEGER NOT NULL DEFAULT 0,
        cancelled          INTEGER NOT NULL DEFAULT 0,
        input_tokens       INTEGER NOT NULL DEFAULT 0,
        output_tokens      INTEGER NOT NULL DEFAULT 0,
        cache_read_tokens  INTEGER NOT NULL DEFAULT 0,
        cache_write_tokens INTEGER NOT NULL DEFAULT 0,
        priced_requests    INTEGER NOT NULL DEFAULT 0,
        unpriced_requests  INTEGER NOT NULL DEFAULT 0,
        cost_microdollars  INTEGER NOT NULL DEFAULT 0,
        first_at_ms        INTEGER NOT NULL,
        PRIMARY KEY (connection_id, month, model)
    ) WITHOUT ROWID;
    CREATE TABLE IF NOT EXISTS usage_internal_totals (
        connection_id      TEXT    NOT NULL,
        month              INTEGER NOT NULL,
        model              TEXT    NOT NULL,
        calls              INTEGER NOT NULL DEFAULT 0,
        input_tokens       INTEGER NOT NULL DEFAULT 0,
        output_tokens      INTEGER NOT NULL DEFAULT 0,
        cache_read_tokens  INTEGER NOT NULL DEFAULT 0,
        cache_write_tokens INTEGER NOT NULL DEFAULT 0,
        priced_calls       INTEGER NOT NULL DEFAULT 0,
        unpriced_calls     INTEGER NOT NULL DEFAULT 0,
        cost_microdollars  INTEGER NOT NULL DEFAULT 0,
        first_at_ms        INTEGER NOT NULL,
        PRIMARY KEY (connection_id, month, model)
    ) WITHOUT ROWID;";

const UPSERT: &str = "
    INSERT INTO usage_totals (
        connection_id, month, model, completed, failed, cancelled,
        input_tokens, output_tokens, cache_read_tokens, cache_write_tokens,
        priced_requests, unpriced_requests, cost_microdollars, first_at_ms
    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
    ON CONFLICT (connection_id, month, model) DO UPDATE SET
        completed          = completed + excluded.completed,
        failed             = failed + excluded.failed,
        cancelled          = cancelled + excluded.cancelled,
        input_tokens       = input_tokens + excluded.input_tokens,
        output_tokens      = output_tokens + excluded.output_tokens,
        cache_read_tokens  = cache_read_tokens + excluded.cache_read_tokens,
        cache_write_tokens = cache_write_tokens + excluded.cache_write_tokens,
        priced_requests    = priced_requests + excluded.priced_requests,
        unpriced_requests  = unpriced_requests + excluded.unpriced_requests,
        cost_microdollars  = cost_microdollars + excluded.cost_microdollars,
        first_at_ms        = MIN(first_at_ms, excluded.first_at_ms)";

const UPSERT_INTERNAL: &str = "
    INSERT INTO usage_internal_totals (
        connection_id, month, model, calls,
        input_tokens, output_tokens, cache_read_tokens, cache_write_tokens,
        priced_calls, unpriced_calls, cost_microdollars, first_at_ms
    ) VALUES (?1, ?2, ?3, 1, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
    ON CONFLICT (connection_id, month, model) DO UPDATE SET
        calls              = calls + 1,
        input_tokens       = input_tokens + excluded.input_tokens,
        output_tokens      = output_tokens + excluded.output_tokens,
        cache_read_tokens  = cache_read_tokens + excluded.cache_read_tokens,
        cache_write_tokens = cache_write_tokens + excluded.cache_write_tokens,
        priced_calls       = priced_calls + excluded.priced_calls,
        unpriced_calls     = unpriced_calls + excluded.unpriced_calls,
        cost_microdollars  = cost_microdollars + excluded.cost_microdollars,
        first_at_ms        = MIN(first_at_ms, excluded.first_at_ms)";

const SELECT_BUCKETS: &str = "
    SELECT month, model, completed, failed, cancelled,
           input_tokens, output_tokens, cache_read_tokens, cache_write_tokens,
           priced_requests, unpriced_requests, cost_microdollars, first_at_ms
    FROM usage_totals WHERE connection_id = ?1";

const SELECT_INTERNAL_BUCKETS: &str = "
    SELECT month, model, calls,
           input_tokens, output_tokens, cache_read_tokens, cache_write_tokens,
           priced_calls, unpriced_calls, cost_microdollars, first_at_ms
    FROM usage_internal_totals WHERE connection_id = ?1";

// ── Wire types ────────────────────────────────────────────────────────────────

/// Requests by how they ended.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct RequestCounts {
    pub completed: u64,
    pub failed: u64,
    pub cancelled: u64,
}

/// Tokens the responses reported. `input` includes the cached tokens.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct TokenTotals {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
}

/// List-price estimate of the requests that had a price.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CostTotals {
    pub currency: &'static str,
    /// Sum over the priced requests only. `null` (never `0`) when none was
    /// priced: the cost of the rest is unknown.
    pub estimated_microdollars: Option<u64>,
    pub priced_requests: u64,
    /// Requests that reported tokens for a model with no list price.
    pub unpriced_requests: u64,
    /// The models behind `unpriced_requests`, most requests first.
    pub unpriced_models: Vec<String>,
}

/// The gateway's own calls on an account for the requests it served, such as
/// summarising a long conversation. Counted from the same finished rows and
/// kept apart from the client requests above: nothing here is in `requests`,
/// `tokens` or `cost` of the same period. In `cost`, the `*_requests` figures
/// count calls.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct InternalUsage {
    pub calls: u64,
    pub tokens: TokenTotals,
    pub cost: CostTotals,
}

/// One window of usage.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UsagePeriod {
    pub requests: RequestCounts,
    pub tokens: TokenTotals,
    pub cost: CostTotals,
    /// The gateway's own calls on this account in the same window.
    pub internal: InternalUsage,
}

/// What this gateway counted for an account, with its provenance and scope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LocalUsage {
    /// Always [`SOURCE`]: counted from this gateway's own responses, not read
    /// from the provider.
    pub source: &'static str,
    /// Start of `all_time`: when the earliest counted request began (UTC ms).
    /// `null` while nothing has been counted.
    pub since_ms: Option<i64>,
    /// Start (UTC ms) of the calendar month `month` covers.
    pub month_start_ms: i64,
    pub all_time: UsagePeriod,
    pub month: UsagePeriod,
}

// ── Settlement ────────────────────────────────────────────────────────────────

enum Outcome {
    Completed,
    Failed,
    Cancelled,
}

impl Outcome {
    fn of(status: &str) -> Option<Self> {
        match status {
            "completed" => Some(Self::Completed),
            "failed" => Some(Self::Failed),
            "cancelled" => Some(Self::Cancelled),
            _ => None,
        }
    }

    /// How far a request must have got on its connection to count for it: an
    /// answered request had its upstream response open, a failed one at least
    /// had an upstream request built.
    fn stage(&self) -> AttemptState {
        match self {
            Self::Completed | Self::Cancelled => AttemptState::UpstreamOpen,
            Self::Failed => AttemptState::Prepared,
        }
    }
}

/// What one finished request adds to its connection's totals.
struct Delta {
    connection_id: String,
    month: i64,
    model: String,
    started_at_ms: i64,
    completed: u64,
    failed: u64,
    cancelled: u64,
    input: u64,
    output: u64,
    cache_read: u64,
    cache_write: u64,
    priced: u64,
    unpriced: u64,
    cost: u64,
}

/// What a summary call the gateway made adds to the totals of the connection
/// it ran on.
struct InternalDelta {
    connection_id: String,
    month: i64,
    model: String,
    started_at_ms: i64,
    input: u64,
    output: u64,
    cache_read: u64,
    cache_write: u64,
    priced: u64,
    unpriced: u64,
    cost: u64,
}

/// True when the row shows the request reached `stage` on its final attempt.
/// Transitions accumulate across retries, so only those after the last
/// `AccountReserved` belong to the connection the row names. A row written
/// before transitions were recorded carries none and is given the benefit of
/// the doubt, as the history always did.
fn reached(r: &RequestRecord, stage: &AttemptState) -> bool {
    let Some(transitions) = &r.state_transitions else {
        return true;
    };
    let reserved = format!("{:?}", AttemptState::AccountReserved);
    let wanted = format!("{stage:?}");
    let from = transitions
        .iter()
        .rposition(|(name, _)| *name == reserved)
        .unwrap_or(0);
    transitions[from..].iter().any(|(name, _)| *name == wanted)
}

/// UTC calendar month of `ms` as `year * 100 + month` (`202612`).
pub(super) fn month_of(ms: i64) -> i64 {
    Utc.timestamp_millis_opt(ms).single().map_or(197_001, |t| {
        i64::from(t.year()) * 100 + i64::from(t.month())
    })
}

/// First instant (UTC ms) of a month given as `year * 100 + month`.
fn month_start_ms(month: i64) -> i64 {
    let year = i32::try_from(month / 100).ok();
    let number = u32::try_from(month % 100).ok();
    year.zip(number)
        .and_then(|(y, m)| Utc.with_ymd_and_hms(y, m, 1, 0, 0, 0).single())
        .map_or(0, |t| t.timestamp_millis())
}

pub(super) fn model_key(model: &str) -> String {
    let model = model.trim();
    if model.is_empty() {
        UNKNOWN_MODEL.to_owned()
    } else {
        model.chars().take(MAX_MODEL_CHARS).collect()
    }
}

/// The totals entry a finished row adds, or `None` when it says nothing about
/// an account (see the module docs).
fn delta(r: &RequestRecord) -> Option<Delta> {
    // A replay (response cache, deduplicated follower) used no upstream, whatever
    // connection or transitions its row carries.
    if r.replayed() {
        return None;
    }
    let connection_id = r.connection_id.as_deref().filter(|c| !c.is_empty())?;
    let outcome = Outcome::of(&r.status)?;
    if !reached(r, &outcome.stage()) {
        return None;
    }
    let input = r.input_tokens.unwrap_or(0);
    let output = r.output_tokens.unwrap_or(0);
    // A response that reported tokens is priced or unpriced; one that reported
    // none (an error, a hang-up before the first usage frame) is neither.
    let reported = input.saturating_add(output) > 0;
    let (priced, unpriced, cost) = match (reported, r.cost_microdollars) {
        (true, Some(cost)) => (1, 0, cost),
        (true, None) => (0, 1, 0),
        (false, _) => (0, 0, 0),
    };
    Some(Delta {
        connection_id: connection_id.to_owned(),
        month: month_of(r.started_at_ms),
        model: model_key(&r.model),
        started_at_ms: r.started_at_ms,
        completed: u64::from(matches!(outcome, Outcome::Completed)),
        failed: u64::from(matches!(outcome, Outcome::Failed)),
        cancelled: u64::from(matches!(outcome, Outcome::Cancelled)),
        input,
        output,
        cache_read: r.cache_read_tokens.unwrap_or(0),
        cache_write: r.cache_write_tokens.unwrap_or(0),
        priced,
        unpriced,
        cost,
    })
}

/// The internal-call entry a finished row adds: the summary the gateway made
/// for it, on the connection that summary used, whatever became of the request
/// itself (a replayed request still paid for a summary made before it was
/// replayed). A reused or skipped summary made no call and adds nothing.
fn internal_delta(r: &RequestRecord) -> Option<InternalDelta> {
    let summary = r.optimization.as_ref()?.summary.as_ref()?;
    if !matches!(summary.status.as_str(), "completed" | "failed") {
        return None;
    }
    let connection_id = summary.connection_id.as_deref().filter(|c| !c.is_empty())?;
    let input = summary.input_tokens.unwrap_or(0);
    let output = summary.output_tokens.unwrap_or(0);
    let reported = input.saturating_add(output) > 0;
    let (priced, unpriced, cost) = match (reported, summary.cost_microdollars) {
        (true, Some(cost)) => (1, 0, cost),
        (true, None) => (0, 1, 0),
        (false, _) => (0, 0, 0),
    };
    Some(InternalDelta {
        connection_id: connection_id.to_owned(),
        month: month_of(r.started_at_ms),
        model: model_key(&summary.model),
        started_at_ms: r.started_at_ms,
        input,
        output,
        cache_read: summary.cache_read_tokens.unwrap_or(0),
        cache_write: summary.cache_write_tokens.unwrap_or(0),
        priced,
        unpriced,
        cost,
    })
}

/// What a finished row spent, by connection and in microdollars: the cost of its
/// own upstream call on the connection that served it, and the cost of any
/// summary the gateway made for it on the connection that summary used. These
/// are the rows and costs the usage totals count (see the module docs), so the
/// spend cap and the totals agree. Unpriced and replayed requests spent nothing
/// that is known and are left out.
///
/// The data plane refills its spend tracker from this after a restart.
pub fn spend_of(r: &RequestRecord) -> Vec<(String, u64)> {
    let own = delta(r).map(|d| (d.connection_id, d.cost));
    let summary = internal_delta(r).map(|d| (d.connection_id, d.cost));
    own.into_iter()
        .chain(summary)
        .filter(|(_, cost)| *cost > 0)
        .collect()
}

fn db(n: u64) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

/// The model a row is filed under in `table`: its own, unless the connection
/// already has [`MAX_MODELS_PER_MONTH`] others this month.
fn bucket_model(
    tx: &Transaction<'_>,
    table: &str,
    connection_id: &str,
    month: i64,
    model: &str,
) -> rusqlite::Result<String> {
    let known: bool = tx.query_row(
        &format!(
            "SELECT EXISTS (SELECT 1 FROM {table}
                            WHERE connection_id = ?1 AND month = ?2 AND model = ?3)"
        ),
        params![connection_id, month, model],
        |row| row.get(0),
    )?;
    if known {
        return Ok(model.to_owned());
    }
    let kept: i64 = tx.query_row(
        &format!("SELECT COUNT(*) FROM {table} WHERE connection_id = ?1 AND month = ?2"),
        params![connection_id, month],
        |row| row.get(0),
    )?;
    Ok(if kept >= MAX_MODELS_PER_MONTH {
        OTHER_MODEL.to_owned()
    } else {
        model.to_owned()
    })
}

/// Add a finished row to the totals. Callers go through [`settle_once`].
fn settle(tx: &Transaction<'_>, d: &Delta) -> rusqlite::Result<()> {
    let model = bucket_model(tx, ROOT_TABLE, &d.connection_id, d.month, &d.model)?;
    tx.execute(
        UPSERT,
        params![
            d.connection_id,
            d.month,
            model,
            db(d.completed),
            db(d.failed),
            db(d.cancelled),
            db(d.input),
            db(d.output),
            db(d.cache_read),
            db(d.cache_write),
            db(d.priced),
            db(d.unpriced),
            db(d.cost),
            d.started_at_ms,
        ],
    )?;
    Ok(())
}

/// Add a summary call to the internal totals. Callers go through [`settle_once`].
fn settle_internal(tx: &Transaction<'_>, d: &InternalDelta) -> rusqlite::Result<()> {
    let model = bucket_model(tx, INTERNAL_TABLE, &d.connection_id, d.month, &d.model)?;
    tx.execute(
        UPSERT_INTERNAL,
        params![
            d.connection_id,
            d.month,
            model,
            db(d.input),
            db(d.output),
            db(d.cache_read),
            db(d.cache_write),
            db(d.priced),
            db(d.unpriced),
            db(d.cost),
            d.started_at_ms,
        ],
    )?;
    Ok(())
}

/// Settle a finished row into the totals exactly once. The `usage_settled`
/// marker is claimed in the same transaction as the addition, so a repeated
/// call (a second `finish`, a rewritten row, a restart) adds nothing.
pub(super) fn settle_once(tx: &Transaction<'_>, r: &RequestRecord) -> rusqlite::Result<()> {
    let claimed = tx.execute(
        "UPDATE requests SET usage_settled = 1 WHERE request_id = ?1 AND usage_settled = 0",
        [&r.request_id],
    )?;
    if claimed == 1 {
        // Both additions share the claim above, so a request and the summary
        // made for it are counted together, once.
        if let Some(d) = delta(r) {
            settle(tx, &d)?;
        }
        if let Some(d) = internal_delta(r) {
            settle_internal(tx, &d)?;
        }
    }
    Ok(())
}

// ── Schema and backfill ───────────────────────────────────────────────────────

/// The rows whose outcome is known but not yet in the totals.
fn unsettled() -> String {
    format!("usage_settled = 0 AND status != '{STATUS_PENDING}'")
}

fn ensure_schema(conn: &Connection) -> rusqlite::Result<()> {
    let columns: Vec<String> = conn
        .prepare("PRAGMA table_info(requests)")?
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<_>>()?;
    if !columns.iter().any(|c| c == "usage_settled") {
        conn.execute_batch(
            "ALTER TABLE requests ADD COLUMN usage_settled INTEGER NOT NULL DEFAULT 0",
        )?;
    }
    conn.execute_batch(&format!(
        "CREATE INDEX IF NOT EXISTS requests_unsettled ON requests (seq) WHERE {};",
        unsettled()
    ))?;
    conn.execute_batch(TOTALS_SCHEMA)
}

/// Count every finished row the totals have not seen. On the first start after
/// the totals existed this folds the retained history in; afterwards nothing
/// is unsettled and it costs one index probe. Returns how many rows it read.
fn backfill(conn: &mut Connection) -> rusqlite::Result<usize> {
    let rows: Vec<(i64, String)> = conn
        .prepare(&format!(
            "SELECT seq, record FROM requests WHERE {} ORDER BY seq",
            unsettled()
        ))?
        .query_map([], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    if rows.is_empty() {
        return Ok(0);
    }
    let tx = conn.transaction()?;
    for (seq, json) in &rows {
        match serde_json::from_str::<RequestRecord>(json) {
            Ok(record) => settle_once(&tx, &record)?,
            // Unreadable rows are marked seen, or every start would retry them.
            Err(_) => {
                tx.execute(
                    "UPDATE requests SET usage_settled = 1 WHERE seq = ?1",
                    [seq],
                )?;
            }
        }
    }
    tx.commit()?;
    Ok(rows.len())
}

/// Prepare the marker column, the totals table, and fold in the history.
pub(super) fn init(conn: &mut Connection) -> Result<(), String> {
    ensure_schema(conn).map_err(|e| format!("usage totals init: {e}"))?;
    // A failed backfill leaves its rows unsettled for the next start; it must
    // not take the request history down with it.
    match backfill(conn) {
        Ok(0) => {}
        Ok(n) => eprintln!("usage totals: counted {n} finished requests from the history"),
        Err(e) => eprintln!("usage totals backfill failed: {e}"),
    }
    Ok(())
}

// ── Reading ───────────────────────────────────────────────────────────────────

struct Bucket {
    month: i64,
    model: String,
    completed: u64,
    failed: u64,
    cancelled: u64,
    input: u64,
    output: u64,
    cache_read: u64,
    cache_write: u64,
    priced: u64,
    unpriced: u64,
    cost: u64,
    first_at_ms: i64,
}

struct InternalBucket {
    month: i64,
    model: String,
    calls: u64,
    input: u64,
    output: u64,
    cache_read: u64,
    cache_write: u64,
    priced: u64,
    unpriced: u64,
    cost: u64,
    first_at_ms: i64,
}

fn count(row: &rusqlite::Row<'_>, idx: usize) -> rusqlite::Result<u64> {
    Ok(u64::try_from(row.get::<_, i64>(idx)?).unwrap_or(0))
}

fn bucket(row: &rusqlite::Row<'_>) -> rusqlite::Result<Bucket> {
    Ok(Bucket {
        month: row.get(0)?,
        model: row.get(1)?,
        completed: count(row, 2)?,
        failed: count(row, 3)?,
        cancelled: count(row, 4)?,
        input: count(row, 5)?,
        output: count(row, 6)?,
        cache_read: count(row, 7)?,
        cache_write: count(row, 8)?,
        priced: count(row, 9)?,
        unpriced: count(row, 10)?,
        cost: count(row, 11)?,
        first_at_ms: row.get(12)?,
    })
}

fn internal_bucket(row: &rusqlite::Row<'_>) -> rusqlite::Result<InternalBucket> {
    Ok(InternalBucket {
        month: row.get(0)?,
        model: row.get(1)?,
        calls: count(row, 2)?,
        input: count(row, 3)?,
        output: count(row, 4)?,
        cache_read: count(row, 5)?,
        cache_write: count(row, 6)?,
        priced: count(row, 7)?,
        unpriced: count(row, 8)?,
        cost: count(row, 9)?,
        first_at_ms: row.get(10)?,
    })
}

#[derive(Default)]
struct Sum {
    completed: u64,
    failed: u64,
    cancelled: u64,
    input: u64,
    output: u64,
    cache_read: u64,
    cache_write: u64,
    priced: u64,
    unpriced: u64,
    cost: u64,
    unpriced_by_model: BTreeMap<String, u64>,
    internal: InternalSum,
}

impl Sum {
    fn add(&mut self, b: &Bucket) {
        self.completed = self.completed.saturating_add(b.completed);
        self.failed = self.failed.saturating_add(b.failed);
        self.cancelled = self.cancelled.saturating_add(b.cancelled);
        self.input = self.input.saturating_add(b.input);
        self.output = self.output.saturating_add(b.output);
        self.cache_read = self.cache_read.saturating_add(b.cache_read);
        self.cache_write = self.cache_write.saturating_add(b.cache_write);
        self.priced = self.priced.saturating_add(b.priced);
        self.unpriced = self.unpriced.saturating_add(b.unpriced);
        self.cost = self.cost.saturating_add(b.cost);
        if b.unpriced > 0 {
            let n = self.unpriced_by_model.entry(b.model.clone()).or_insert(0);
            *n = n.saturating_add(b.unpriced);
        }
    }

    fn into_period(self) -> UsagePeriod {
        UsagePeriod {
            requests: RequestCounts {
                completed: self.completed,
                failed: self.failed,
                cancelled: self.cancelled,
            },
            tokens: TokenTotals {
                input: self.input,
                output: self.output,
                cache_read: self.cache_read,
                cache_write: self.cache_write,
            },
            cost: CostTotals {
                currency: "USD",
                estimated_microdollars: (self.priced > 0).then_some(self.cost),
                priced_requests: self.priced,
                unpriced_requests: self.unpriced,
                unpriced_models: top_models(self.unpriced_by_model),
            },
            internal: self.internal.into_usage(),
        }
    }
}

/// Running totals of the gateway's own calls over a window.
#[derive(Default)]
struct InternalSum {
    calls: u64,
    input: u64,
    output: u64,
    cache_read: u64,
    cache_write: u64,
    priced: u64,
    unpriced: u64,
    cost: u64,
    unpriced_by_model: BTreeMap<String, u64>,
}

impl InternalSum {
    fn add(&mut self, b: &InternalBucket) {
        self.calls = self.calls.saturating_add(b.calls);
        self.input = self.input.saturating_add(b.input);
        self.output = self.output.saturating_add(b.output);
        self.cache_read = self.cache_read.saturating_add(b.cache_read);
        self.cache_write = self.cache_write.saturating_add(b.cache_write);
        self.priced = self.priced.saturating_add(b.priced);
        self.unpriced = self.unpriced.saturating_add(b.unpriced);
        self.cost = self.cost.saturating_add(b.cost);
        if b.unpriced > 0 {
            let n = self.unpriced_by_model.entry(b.model.clone()).or_insert(0);
            *n = n.saturating_add(b.unpriced);
        }
    }

    fn into_usage(self) -> InternalUsage {
        InternalUsage {
            calls: self.calls,
            tokens: TokenTotals {
                input: self.input,
                output: self.output,
                cache_read: self.cache_read,
                cache_write: self.cache_write,
            },
            cost: CostTotals {
                currency: "USD",
                estimated_microdollars: (self.priced > 0).then_some(self.cost),
                priced_requests: self.priced,
                unpriced_requests: self.unpriced,
                unpriced_models: top_models(self.unpriced_by_model),
            },
        }
    }
}

/// The models with the most unpriced requests, at most [`MAX_UNPRICED_MODELS`].
fn top_models(unpriced_by_model: BTreeMap<String, u64>) -> Vec<String> {
    let mut models: Vec<(String, u64)> = unpriced_by_model.into_iter().collect();
    // Most requests first; the stable sort keeps ties in name order.
    models.sort_by_key(|&(_, count)| std::cmp::Reverse(count));
    models.truncate(MAX_UNPRICED_MODELS);
    models.into_iter().map(|(model, _)| model).collect()
}

/// Totals for the connections that make up one account. Reads the few rows of
/// each connection (one per month and model, capped), nothing else.
pub(super) fn local_usage(
    conn: &Connection,
    connection_ids: &[&str],
    now_ms: i64,
) -> rusqlite::Result<LocalUsage> {
    let current = month_of(now_ms);
    let mut all_time = Sum::default();
    let mut month = Sum::default();
    let mut since: Option<i64> = None;
    let mut statement = conn.prepare(SELECT_BUCKETS)?;
    let mut internal_statement = conn.prepare(SELECT_INTERNAL_BUCKETS)?;
    let mut seen = HashSet::new();
    for id in connection_ids.iter().copied().filter(|id| seen.insert(*id)) {
        for row in statement.query_map([id], bucket)? {
            let b = row?;
            since = Some(since.map_or(b.first_at_ms, |s| s.min(b.first_at_ms)));
            all_time.add(&b);
            if b.month == current {
                month.add(&b);
            }
        }
        for row in internal_statement.query_map([id], internal_bucket)? {
            let b = row?;
            since = Some(since.map_or(b.first_at_ms, |s| s.min(b.first_at_ms)));
            all_time.internal.add(&b);
            if b.month == current {
                month.internal.add(&b);
            }
        }
    }
    Ok(LocalUsage {
        source: SOURCE,
        since_ms: since,
        month_start_ms: month_start_ms(current),
        all_time: all_time.into_period(),
        month: month.into_period(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handlers::requests::{RequestLog, ResponseTiming};
    use vkdg_core::pricing::{BilledTokens, ModelPrice};

    const OPUS: &str = "claude-opus-5-5";
    const UPSTREAM: &[&str] = &[
        "Received",
        "Admitted",
        "AccountReserved",
        "CredentialReady",
        "Prepared",
        "UpstreamOpen",
        "Committed",
    ];
    const FAILED_UPSTREAM: &[&str] = &[
        "Received",
        "Admitted",
        "AccountReserved",
        "CredentialReady",
        "Prepared",
    ];
    const CACHE_HIT: &[&str] = &[
        "Received",
        "Admitted",
        "AccountReserved",
        "CredentialReady",
        "Completed",
    ];

    fn at(year: i32, month: u32, day: u32) -> i64 {
        Utc.with_ymd_and_hms(year, month, day, 12, 0, 0)
            .unwrap()
            .timestamp_millis()
    }

    fn now() -> i64 {
        at(2026, 12, 3)
    }

    fn opus_price() -> ModelPrice {
        // $4 in, $20 out, cache hits at 0.05x: Claude Opus 5.5's list price.
        ModelPrice::new_with_cache_read(OPUS, 4_000_000, 20_000_000, 200_000)
    }

    fn tokens(input: u64, output: u64) -> BilledTokens {
        BilledTokens {
            input,
            output,
            ..BilledTokens::default()
        }
    }

    fn row(
        id: &str,
        connection: Option<&str>,
        model: &str,
        status: &str,
        stages: Option<&[&str]>,
        started_at_ms: i64,
    ) -> RequestRecord {
        RequestRecord {
            request_id: id.into(),
            model: model.into(),
            api_type: "anthropic".into(),
            status: status.into(),
            connection_id: connection.map(Into::into),
            key_id: Some("key-1".into()),
            started_at_ms,
            duration_ms: Some(1),
            decision: None,
            input_tokens: None,
            output_tokens: None,
            cost_microdollars: None,
            stop_reason: None,
            error_message: None,
            thinking_requested: None,
            message_count: None,
            state_transitions: stages.map(|names| {
                names
                    .iter()
                    .map(|name| ((*name).to_owned(), started_at_ms))
                    .collect()
            }),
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

    /// A streamed request: its row is written pending, then settled by `end`.
    fn start(log: &RequestLog, id: &str, connection: &str, model: &str, at_ms: i64) {
        log.push(&row(
            id,
            Some(connection),
            model,
            STATUS_PENDING,
            Some(UPSTREAM),
            at_ms,
        ));
    }

    fn end(
        log: &RequestLog,
        id: &str,
        status: &str,
        billed: BilledTokens,
        price: Option<&ModelPrice>,
    ) {
        log.finish(
            id,
            billed,
            Some(status),
            price,
            None,
            None,
            ResponseTiming::default(),
        );
    }

    fn usage(log: &RequestLog, connections: &[&str]) -> LocalUsage {
        log.local_usage(connections, now()).unwrap()
    }

    fn counts(completed: u64, failed: u64, cancelled: u64) -> RequestCounts {
        RequestCounts {
            completed,
            failed,
            cancelled,
        }
    }

    fn temp_db() -> (std::path::PathBuf, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("vkdg-usage-{}", uuid::Uuid::new_v4()));
        let path = dir.join("requests.db");
        (dir, path)
    }

    // Two API accounts share one gateway: one account's traffic must never
    // show up on the other's card, and an account's connections add up.
    #[test]
    fn two_accounts_are_counted_apart() {
        let log = RequestLog::new();
        let price = opus_price();
        start(&log, "a1", "acct-a", OPUS, at(2026, 12, 1));
        end(&log, "a1", "completed", tokens(1000, 100), Some(&price));
        start(&log, "a2", "acct-a-2", OPUS, at(2026, 12, 2));
        end(&log, "a2", "completed", tokens(500, 50), Some(&price));
        start(&log, "b1", "acct-b", OPUS, at(2026, 12, 2));
        end(&log, "b1", "completed", tokens(70, 7), Some(&price));

        let a = usage(&log, &["acct-a"]);
        assert_eq!(a.all_time.requests, counts(1, 0, 0));
        assert_eq!(
            (a.all_time.tokens.input, a.all_time.tokens.output),
            (1000, 100)
        );
        let b = usage(&log, &["acct-b"]);
        assert_eq!(b.all_time.requests, counts(1, 0, 0));
        assert_eq!((b.all_time.tokens.input, b.all_time.tokens.output), (70, 7));

        // An account served by two connections is their sum; naming a
        // connection twice does not count it twice.
        let both = usage(&log, &["acct-a", "acct-a-2", "acct-a"]);
        assert_eq!(both.all_time.requests, counts(2, 0, 0));
        assert_eq!(both.all_time.tokens.input, 1500);
        assert_eq!(usage(&log, &["nobody"]).all_time.requests, counts(0, 0, 0));
    }

    // Cache tokens are part of `input` and bill at their own rates: Opus 5.5
    // reads at $0.20/M, not the 0.1x a generic price would charge.
    #[test]
    fn cache_usage_is_counted_and_priced_at_its_own_rates() {
        let log = RequestLog::new();
        let price = opus_price();
        start(&log, "r1", "acct", OPUS, at(2026, 12, 1));
        let billed = BilledTokens {
            input: 1_000_000,
            cache_read: 600_000,
            output: 100_000,
            ..BilledTokens::default()
        };
        end(&log, "r1", "completed", billed, Some(&price));

        let u = usage(&log, &["acct"]);
        let t = &u.all_time.tokens;
        assert_eq!(
            (t.input, t.output, t.cache_read, t.cache_write),
            (1_000_000, 100_000, 600_000, 0)
        );
        // 400k fresh at $4/M + 600k cached at $0.20/M + 100k out at $20/M.
        assert_eq!(u.all_time.cost.estimated_microdollars, Some(3_720_000));
        assert_eq!(u.all_time.cost.priced_requests, 1);
    }

    // A model with no list price has an unknown cost: never $0, and the priced
    // requests' known part is kept apart from it.
    #[test]
    fn a_request_with_no_list_price_is_unknown_not_zero() {
        let log = RequestLog::new();
        start(&log, "r1", "acct", "claude-opus-9", at(2026, 12, 1));
        end(&log, "r1", "completed", tokens(100, 10), None);

        let cost = usage(&log, &["acct"]).all_time.cost;
        assert_eq!(cost.estimated_microdollars, None);
        assert_eq!((cost.priced_requests, cost.unpriced_requests), (0, 1));
        assert_eq!(cost.unpriced_models, ["claude-opus-9"]);

        let price = opus_price();
        start(&log, "r2", "acct", OPUS, at(2026, 12, 1));
        end(&log, "r2", "completed", tokens(1_000_000, 0), Some(&price));
        let cost = usage(&log, &["acct"]).all_time.cost;
        assert_eq!(cost.estimated_microdollars, Some(4_000_000));
        assert_eq!((cost.priced_requests, cost.unpriced_requests), (1, 1));
        assert_eq!(cost.unpriced_models, ["claude-opus-9"]);

        // No requests at all is not a price either.
        assert_eq!(
            usage(&log, &["idle"]).all_time.cost.estimated_microdollars,
            None
        );
    }

    // A request that never reported tokens (an error, a hang-up before the
    // first usage frame) is a request, not an unpriced one; a cancelled stream
    // keeps the tokens it had sent; a pending one is not counted yet.
    #[test]
    fn failed_cancelled_and_pending_requests_are_told_apart() {
        let log = RequestLog::new();
        let price = opus_price();
        // Written failed, as the pipeline writes an upstream error.
        log.push(&row(
            "f1",
            Some("acct"),
            OPUS,
            "failed",
            Some(FAILED_UPSTREAM),
            at(2026, 12, 1),
        ));
        end(&log, "f1", "failed", tokens(0, 0), Some(&price));
        start(&log, "c1", "acct", OPUS, at(2026, 12, 1));
        end(&log, "c1", "cancelled", tokens(300, 4), Some(&price));
        start(&log, "p1", "acct", OPUS, at(2026, 12, 1));

        let u = usage(&log, &["acct"]);
        assert_eq!(
            u.all_time.requests,
            counts(0, 1, 1),
            "pending is not counted"
        );
        assert_eq!(
            (u.all_time.tokens.input, u.all_time.tokens.output),
            (300, 4)
        );
        let cost = &u.all_time.cost;
        assert_eq!((cost.priced_requests, cost.unpriced_requests), (1, 0));

        end(&log, "p1", "completed", tokens(10, 1), Some(&price));
        assert_eq!(
            usage(&log, &["acct"]).all_time.requests,
            counts(1, 1, 1),
            "counted once it settles"
        );
    }

    // A cache hit never reached the account, a fusion route has no single
    // upstream, and a request that failed before one was built is the
    // gateway's: none of them is the account's usage. A row written before
    // transitions were recorded still counts.
    #[test]
    fn only_requests_that_used_the_connection_upstream_count() {
        let log = RequestLog::new();
        let mut hit = row(
            "hit",
            Some("acct"),
            OPUS,
            STATUS_PENDING,
            Some(CACHE_HIT),
            1,
        );
        hit.input_tokens = Some(9);
        log.push(&hit);
        end(&log, "hit", "completed", tokens(9, 9), None);
        log.push(&row(
            "early",
            Some("acct"),
            OPUS,
            "failed",
            Some(&["Received", "Admitted", "AccountReserved"]),
            1,
        ));
        end(&log, "early", "failed", tokens(0, 0), None);
        log.push(&row("none", None, OPUS, "failed", Some(FAILED_UPSTREAM), 1));
        end(&log, "none", "failed", tokens(0, 0), None);
        assert_eq!(usage(&log, &["acct"]).all_time.requests, counts(0, 0, 0));

        log.push(&row("old", Some("acct"), OPUS, STATUS_PENDING, None, 1));
        end(&log, "old", "completed", tokens(5, 1), None);
        assert_eq!(usage(&log, &["acct"]).all_time.requests, counts(1, 0, 0));
    }

    // Only the last attempt belongs to the connection a row names: an earlier
    // attempt's `Prepared` must not make a later credential failure the
    // second account's upstream failure.
    #[test]
    fn a_retry_is_judged_on_its_last_attempt() {
        let log = RequestLog::new();
        log.push(&row(
            "retry",
            Some("second"),
            OPUS,
            "failed",
            Some(&[
                "Received",
                "AccountReserved",
                "Prepared",
                "AccountReserved",
                "CredentialReady",
            ]),
            1,
        ));
        end(&log, "retry", "failed", tokens(0, 0), None);
        assert_eq!(usage(&log, &["second"]).all_time.requests, counts(0, 0, 0));
    }

    // Settling twice must not count twice: the pipeline writes a failed row at
    // headers and settles it at the end of its body, a row can be written
    // again, and a restart re-reads everything.
    #[test]
    fn settlement_is_idempotent_across_finish_push_and_restart() {
        let (dir, path) = temp_db();
        let price = opus_price();
        {
            let log = RequestLog::open(&path, 100).unwrap();
            start(&log, "r1", "acct", OPUS, at(2026, 12, 1));
            end(&log, "r1", "completed", tokens(100, 10), Some(&price));
            // A second finish, with different tokens, changes nothing.
            end(&log, "r1", "completed", tokens(999, 99), Some(&price));
            // The same request written again, then settled again.
            start(&log, "r1", "acct", OPUS, at(2026, 12, 1));
            end(&log, "r1", "completed", tokens(999, 99), Some(&price));
            // A failed row is pushed final and then finished: one failure.
            log.push(&row(
                "f1",
                Some("acct"),
                OPUS,
                "failed",
                Some(FAILED_UPSTREAM),
                at(2026, 12, 1),
            ));
            end(&log, "f1", "failed", tokens(0, 0), None);
            end(&log, "f1", "failed", tokens(0, 0), None);
            log.push(&row(
                "f1",
                Some("acct"),
                OPUS,
                "failed",
                Some(FAILED_UPSTREAM),
                at(2026, 12, 1),
            ));
            end(&log, "f1", "failed", tokens(0, 0), None);

            let u = usage(&log, &["acct"]);
            assert_eq!(u.all_time.requests, counts(1, 1, 0));
            assert_eq!(
                (u.all_time.tokens.input, u.all_time.tokens.output),
                (100, 10)
            );
        }
        for _ in 0..2 {
            let log = RequestLog::open(&path, 100).unwrap();
            let u = usage(&log, &["acct"]);
            assert_eq!(u.all_time.requests, counts(1, 1, 0), "restart adds nothing");
            assert_eq!(
                (u.all_time.tokens.input, u.all_time.tokens.output),
                (100, 10)
            );
            assert_eq!(u.all_time.cost.priced_requests, 1);
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    // The history keeps its newest rows only; the totals must not shrink with
    // it, in memory or after a restart.
    #[test]
    fn totals_outlive_the_history_retention() {
        let (dir, path) = temp_db();
        let price = opus_price();
        {
            let log = RequestLog::open(&path, 3).unwrap();
            for i in 0..10 {
                let id = format!("r{i}");
                start(&log, &id, "acct", OPUS, at(2026, 12, 1));
                end(&log, &id, "completed", tokens(10, 1), Some(&price));
            }
            assert_eq!(log.list(100, None).0.len(), 3, "history is pruned");
            assert_eq!(usage(&log, &["acct"]).all_time.requests, counts(10, 0, 0));
        }
        let log = RequestLog::open(&path, 3).unwrap();
        let u = usage(&log, &["acct"]);
        assert_eq!(u.all_time.requests, counts(10, 0, 0));
        assert_eq!(
            (u.all_time.tokens.input, u.all_time.tokens.output),
            (100, 10)
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    // A history written before the totals existed is counted once, as it was
    // recorded: priced rows keep their cost, unpriced ones stay unknown, and
    // a row still pending is counted only when it settles.
    #[test]
    fn existing_history_is_backfilled_once_as_recorded() {
        let (dir, path) = temp_db();
        std::fs::create_dir_all(&dir).unwrap();
        {
            // The schema as it was before the marker column.
            let legacy = Connection::open(&path).unwrap();
            legacy
                .execute_batch(
                    "CREATE TABLE requests (
                         seq INTEGER PRIMARY KEY AUTOINCREMENT,
                         request_id TEXT NOT NULL UNIQUE,
                         status TEXT NOT NULL,
                         started_at INTEGER NOT NULL,
                         record TEXT NOT NULL
                     );",
                )
                .unwrap();
            let mut priced = row(
                "l1",
                Some("c"),
                "m",
                "completed",
                Some(UPSTREAM),
                at(2026, 11, 20),
            );
            (priced.input_tokens, priced.output_tokens) = (Some(100), Some(10));
            priced.cost_microdollars = Some(500);
            let failed = row(
                "l2",
                Some("c"),
                "m",
                "failed",
                Some(FAILED_UPSTREAM),
                at(2026, 11, 21),
            );
            let unreached = row(
                "l3",
                Some("c"),
                "m",
                "failed",
                Some(&["Received", "Admitted"]),
                at(2026, 11, 21),
            );
            let mut hit = row(
                "l4",
                Some("c"),
                "m",
                "completed",
                Some(CACHE_HIT),
                at(2026, 11, 21),
            );
            hit.input_tokens = Some(7);
            let mut old = row("l5", Some("c"), "m", "completed", None, at(2026, 11, 22));
            (old.input_tokens, old.output_tokens) = (Some(20), Some(2));
            let inflight = row(
                "l6",
                Some("c"),
                "m",
                STATUS_PENDING,
                Some(UPSTREAM),
                at(2026, 11, 22),
            );
            for r in [priced, failed, unreached, hit, old, inflight] {
                legacy
                    .execute(
                        "INSERT INTO requests (request_id, status, started_at, record)
                         VALUES (?1, ?2, ?3, ?4)",
                        params![
                            r.request_id,
                            r.status,
                            r.started_at_ms,
                            serde_json::to_string(&r).unwrap()
                        ],
                    )
                    .unwrap();
            }
        }
        for _ in 0..2 {
            let log = RequestLog::open(&path, 100).unwrap();
            let u = usage(&log, &["c"]);
            assert_eq!(u.all_time.requests, counts(2, 1, 0), "counted once");
            assert_eq!(
                (u.all_time.tokens.input, u.all_time.tokens.output),
                (120, 12)
            );
            let cost = &u.all_time.cost;
            assert_eq!(cost.estimated_microdollars, Some(500));
            assert_eq!((cost.priced_requests, cost.unpriced_requests), (1, 1));
            assert_eq!(u.since_ms, Some(at(2026, 11, 20)));
        }
        let log = RequestLog::open(&path, 100).unwrap();
        end(&log, "l6", "cancelled", tokens(5, 1), None);
        let u = usage(&log, &["c"]);
        assert_eq!(u.all_time.requests, counts(2, 1, 1));
        assert_eq!(u.all_time.cost.unpriced_requests, 2);
        drop(log);
        let log = RequestLog::open(&path, 100).unwrap();
        assert_eq!(usage(&log, &["c"]).all_time.requests, counts(2, 1, 1));
        let _ = std::fs::remove_dir_all(dir);
    }

    // `month` is the current UTC calendar month and `all_time` everything.
    #[test]
    fn the_month_window_is_the_current_utc_month() {
        let log = RequestLog::new();
        let price = opus_price();
        start(&log, "nov", "acct", OPUS, at(2026, 11, 30));
        end(&log, "nov", "completed", tokens(100, 1), Some(&price));
        start(&log, "dec", "acct", OPUS, at(2026, 12, 2));
        end(&log, "dec", "completed", tokens(10, 1), Some(&price));

        let u = usage(&log, &["acct"]);
        assert_eq!(u.all_time.requests, counts(2, 0, 0));
        assert_eq!(u.month.requests, counts(1, 0, 0));
        assert_eq!(u.month.tokens.input, 10);
        assert_eq!(u.since_ms, Some(at(2026, 11, 30)));
        assert_eq!(
            u.month_start_ms,
            Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0)
                .unwrap()
                .timestamp_millis()
        );
        let quiet = log.local_usage(&["acct"], at(2027, 1, 1)).unwrap();
        assert_eq!(quiet.month.requests, counts(0, 0, 0));
        assert_eq!(quiet.all_time.requests, counts(2, 0, 0));
    }

    #[test]
    fn months_round_trip_and_odd_timestamps_do_not_panic() {
        assert_eq!(month_of(at(2026, 12, 31)), 202_612);
        assert_eq!(month_of(at(2027, 1, 1)), 202_701);
        assert_eq!(month_start_ms(202_612), at(2026, 12, 1) - 12 * 3_600_000);
        assert_eq!(month_start_ms(0), 0);
        assert_eq!(month_of(i64::MIN), 197_001);
    }

    // A client sending arbitrary model names must not grow the table without
    // bound; the requests still count.
    #[test]
    fn distinct_models_are_capped_per_connection_and_month() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(TOTALS_SCHEMA).unwrap();
        {
            let tx = conn.transaction().unwrap();
            for i in 0..50 {
                let mut r = row(
                    "x",
                    Some("acct"),
                    &format!("model-{i}"),
                    "completed",
                    None,
                    1,
                );
                r.input_tokens = Some(1);
                settle(&tx, &delta(&r).unwrap()).unwrap();
            }
            tx.commit().unwrap();
        }
        let rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM usage_totals", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            rows,
            MAX_MODELS_PER_MONTH + 1,
            "named models plus the shared row"
        );
        let u = local_usage(&conn, &["acct"], 1).unwrap();
        assert_eq!(u.all_time.requests, counts(50, 0, 0));
        assert!(u.all_time.cost.unpriced_models.len() <= MAX_UNPRICED_MODELS);
        assert!(u
            .all_time
            .cost
            .unpriced_models
            .contains(&OTHER_MODEL.to_owned()));
    }

    // A replay's row can look exactly like an upstream one (it may name a
    // connection and carry every upstream transition) and its body repeats the
    // usage frames of the call that produced it. Neither makes it the account's
    // usage: counting it would bill one upstream call once per cache hit.
    #[test]
    fn replayed_responses_are_never_account_usage() {
        use vkdg_core::efficiency::{DeliverySource, OptimizationReport};
        let log = RequestLog::new();
        let price = opus_price();
        for (id, delivery) in [
            ("cache", DeliverySource::ResponseCache),
            ("follower", DeliverySource::Deduplicated),
            ("origin", DeliverySource::Upstream),
        ] {
            let mut r = row(
                id,
                Some("acct"),
                OPUS,
                STATUS_PENDING,
                Some(UPSTREAM),
                at(2026, 12, 1),
            );
            r.optimization = Some(OptimizationReport {
                delivery,
                ..OptimizationReport::default()
            });
            log.push(&r);
            end(&log, id, "completed", tokens(1000, 100), Some(&price));
        }

        let u = usage(&log, &["acct"]);
        assert_eq!(
            u.all_time.requests,
            counts(1, 0, 0),
            "only the upstream call counts"
        );
        assert_eq!(
            (u.all_time.tokens.input, u.all_time.tokens.output),
            (1000, 100)
        );
        assert_eq!(u.all_time.cost.priced_requests, 1);
    }

    /// A summary call as the pipeline reports it.
    fn summary(
        connection: &str,
        model: &str,
        status: &str,
        extra: serde_json::Value,
    ) -> vkdg_core::efficiency::SummaryOutcome {
        let mut outcome = serde_json::json!({
            "model": model, "connection_id": connection, "status": status, "latency_ms": 700
        });
        if let (Some(base), serde_json::Value::Object(extra)) = (outcome.as_object_mut(), extra) {
            base.extend(extra);
        }
        serde_json::from_value(outcome).expect("summary outcome")
    }

    /// One settled request on `acct` whose delivery was `delivery` and for which
    /// the gateway made `summary`.
    fn with_summary(
        log: &RequestLog,
        id: &str,
        delivery: vkdg_core::efficiency::DeliverySource,
        summary: vkdg_core::efficiency::SummaryOutcome,
        at_ms: i64,
    ) {
        use vkdg_core::efficiency::OptimizationReport;
        let mut r = row(
            id,
            Some("acct"),
            OPUS,
            STATUS_PENDING,
            Some(UPSTREAM),
            at_ms,
        );
        r.optimization = Some(OptimizationReport {
            delivery,
            summary: Some(summary),
            ..OptimizationReport::default()
        });
        log.push(&r);
        end(log, id, "completed", tokens(1000, 100), Some(&opus_price()));
    }

    // Refutes: summary usage folded into the request's own tokens or cost,
    // charged to the request's connection instead of the one the summary ran
    // on, lost because the request was itself a replay, or counted twice.
    #[test]
    fn a_summary_is_the_usage_of_the_connection_it_ran_on_counted_once() {
        use serde_json::json;
        use vkdg_core::efficiency::DeliverySource;
        let first = || {
            summary(
                "summarizer",
                "haiku-4-5",
                "completed",
                json!({
                    "input_tokens": 8_000, "output_tokens": 600,
                    "cache_read_tokens": 5_000, "cache_write_tokens": 100,
                    "cost_microdollars": 1_200
                }),
            )
        };
        let (dir, path) = temp_db();
        {
            let log = RequestLog::open(&path, 100).unwrap();
            with_summary(
                &log,
                "r1",
                DeliverySource::Upstream,
                first(),
                at(2026, 12, 1),
            );
            // A replayed request: its own usage is nobody's, but the summary
            // made before it was replayed was still spent.
            let replay_summary = summary(
                "summarizer",
                "haiku-4-5",
                "completed",
                json!({"input_tokens": 2_000, "output_tokens": 100, "cost_microdollars": 300}),
            );
            with_summary(
                &log,
                "r2",
                DeliverySource::ResponseCache,
                replay_summary,
                at(2026, 12, 2),
            );
            // The same request written and settled again changes nothing.
            with_summary(
                &log,
                "r1",
                DeliverySource::Upstream,
                first(),
                at(2026, 12, 1),
            );
        }
        for _ in 0..2 {
            let log = RequestLog::open(&path, 100).unwrap();
            let acct = usage(&log, &["acct"]);
            assert_eq!(acct.all_time.requests, counts(1, 0, 0), "r2 was a replay");
            assert_eq!(
                (acct.all_time.tokens.input, acct.all_time.tokens.output),
                (1000, 100),
                "the request's own usage excludes its summary"
            );
            assert_eq!(acct.all_time.cost.estimated_microdollars, Some(6_000));
            assert_eq!(acct.all_time.internal.calls, 0, "acct ran no summary");

            let summarizer = usage(&log, &["summarizer"]);
            assert_eq!(
                summarizer.all_time.requests,
                counts(0, 0, 0),
                "the summarizer served no client request"
            );
            let i = &summarizer.all_time.internal;
            assert_eq!(i.calls, 2);
            assert_eq!(
                (
                    i.tokens.input,
                    i.tokens.output,
                    i.tokens.cache_read,
                    i.tokens.cache_write
                ),
                (10_000, 700, 5_000, 100)
            );
            assert_eq!(
                (
                    i.cost.estimated_microdollars,
                    i.cost.priced_requests,
                    i.cost.unpriced_requests
                ),
                (Some(1_500), 2, 0)
            );
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    // Refutes: charging a reused or skipped summary (its usage belongs to the
    // call that produced it), hiding a failed call's reported usage, a cost
    // invented for an unpriced model, and a summary with no connection landing
    // on some account.
    #[test]
    fn only_summaries_that_called_a_connection_count_and_unpriced_ones_stay_unknown() {
        use serde_json::json;
        use vkdg_core::efficiency::DeliverySource;
        let log = RequestLog::new();
        let stale = json!({"input_tokens": 100, "output_tokens": 10, "cost_microdollars": 50});
        let cases = [
            ("completed", "completed", stale.clone()),
            ("failed-usage", "failed", json!({"input_tokens": 40})),
            ("failed-silent", "failed", json!({})),
            ("cached", "cached", stale),
            ("skipped", "skipped", json!({})),
            (
                "no-connection",
                "completed",
                json!({"connection_id": null, "input_tokens": 9}),
            ),
        ];
        for (id, status, extra) in cases {
            let outcome = summary("s", "haiku", status, extra);
            with_summary(&log, id, DeliverySource::Upstream, outcome, at(2026, 12, 1));
        }

        let i = usage(&log, &["s"]).all_time.internal;
        assert_eq!(i.calls, 3, "completed, failed with usage, failed without");
        assert_eq!((i.tokens.input, i.tokens.output), (140, 10));
        assert_eq!(i.cost.estimated_microdollars, Some(50));
        assert_eq!((i.cost.priced_requests, i.cost.unpriced_requests), (1, 1));
        assert_eq!(i.cost.unpriced_models, ["haiku"]);
        assert_eq!(
            usage(&log, &["acct"]).all_time.internal.calls,
            0,
            "a summary with no connection is not any account's"
        );
    }

    // `month` is the current UTC month for internal calls as it is for requests.
    #[test]
    fn internal_usage_has_its_own_month_window() {
        use serde_json::json;
        use vkdg_core::efficiency::DeliverySource;
        let log = RequestLog::new();
        for (id, input, day) in [("nov", 10, at(2026, 11, 30)), ("dec", 20, at(2026, 12, 2))] {
            let outcome = summary(
                "s",
                "haiku",
                "completed",
                json!({"input_tokens": input, "output_tokens": 1, "cost_microdollars": 5}),
            );
            with_summary(&log, id, DeliverySource::Upstream, outcome, day);
        }
        let u = usage(&log, &["s"]);
        assert_eq!(u.all_time.internal.calls, 2);
        assert_eq!(u.month.internal.calls, 1);
        assert_eq!(u.month.internal.tokens.input, 20);
        assert_eq!(u.since_ms, Some(at(2026, 11, 30)));
    }

    // Plausible wrong impl: the spend cap is refilled after a restart from a second, hand-written
    // reading of the history (counting replays, unpriced rows, or a summary on the request's own
    // connection), so the cap and the usage card disagree about the same request. The usage
    // totals are the oracle.
    #[test]
    fn spend_of_counts_what_the_usage_totals_count() {
        use serde_json::json;
        use vkdg_core::efficiency::DeliverySource;
        let log = RequestLog::new();
        let costed = || {
            summary(
                "summarizer",
                "haiku-4-5",
                "completed",
                json!({"input_tokens": 8_000, "output_tokens": 600, "cost_microdollars": 1_200}),
            )
        };
        // Priced and completed on `acct`, with a summary made on another connection.
        let upstream = DeliverySource::Upstream;
        with_summary(&log, "paid", upstream, costed(), at(2026, 12, 1));
        // Tokens but no list price: unknown, not spend.
        start(&log, "unpriced", "acct", OPUS, at(2026, 12, 1));
        end(&log, "unpriced", "completed", tokens(900, 90), None);
        // A replay used no upstream, but the summary made before it was real spend.
        let replay = DeliverySource::ResponseCache;
        with_summary(&log, "replay", replay, costed(), at(2026, 12, 1));

        let rows = log.list(100, None).0;
        let spent = |connection: &str| -> u64 {
            rows.iter()
                .flat_map(spend_of)
                .filter(|(c, _)| c == connection)
                .map(|(_, cost)| cost)
                .sum()
        };
        let own = usage(&log, &["acct"]).all_time;
        assert!(spent("acct") > 0);
        assert_eq!(Some(spent("acct")), own.cost.estimated_microdollars);
        let internal = usage(&log, &["summarizer"]).all_time.internal;
        assert_eq!(
            spent("summarizer"),
            2_400,
            "once per request, replays included"
        );
        assert_eq!(
            Some(spent("summarizer")),
            internal.cost.estimated_microdollars
        );
    }
}
