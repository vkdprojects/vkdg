//! The data plane's side of per-connection spend caps.
//!
//! The rolling window, the limits and the rule that a capped connection is not
//! offered live in [`vkdg_connections::spend`] and the catalog, which every way
//! of picking a connection goes through (routing, the auto-route fallback, the
//! summary calls). This module does what only the pipeline can:
//!
//! - count what a finished response cost: [`SpendCharge`] rides on the response
//!   until its body ends, when the tokens are known, and the metering layer
//!   settles it;
//! - count the spend of a summary the gateway made for a request;
//! - refill the count from the request history after a restart;
//! - say so when a cap is what stands between a request and a connection.
//!
//! Costs are counted the way the request history and the usage totals count
//! them (list price, replays and unpriced models count as 0), and the cap is not
//! provider billing.

use std::sync::Arc;

use vkdg_admin::handlers::requests::RequestLog;
use vkdg_admin::handlers::usage::spend_of;
use vkdg_connections::spend::{now_ms, SPEND_CAP};
use vkdg_connections::{ConnectionCatalog, LimitStatus, SpendPeriod, SpendStatus, SpendTracker};
use vkdg_core::efficiency::{DeliverySource, SummaryOutcome};
use vkdg_core::pipeline::PipelineCtx;
use vkdg_core::pricing::{BilledTokens, ModelPrice};
use vkdg_core::{ConnectionId, ExcludedCandidate, RequestEnvelope, VkdgError};
use vkdg_routing::{EligibilityFilter, RoutingHints};

use crate::PipelineState;

/// Finished rows read when the count is refilled. The request history keeps far
/// fewer (10,000 by default), so this is a ceiling, not a window.
const MAX_WARM_ROWS: usize = 100_000;

/// What a response will cost, attached to it until its body is done. The
/// metering layer ([`crate::require_api_key`]) settles it: only then are the
/// tokens known.
#[derive(Clone)]
pub struct SpendCharge {
    tracker: Arc<SpendTracker>,
    connection: ConnectionId,
    price: ModelPrice,
}

impl SpendCharge {
    pub(crate) fn new(
        tracker: Arc<SpendTracker>,
        connection: ConnectionId,
        price: ModelPrice,
    ) -> Self {
        Self {
            tracker,
            connection,
            price,
        }
    }

    /// The charge for the response of `ctx`, or `None` when it cannot spend:
    /// replayed bytes, no connection, or a model with no list price (a
    /// subscription, a compatible endpoint). Those count as 0 by design.
    pub(crate) fn of(catalog: &ConnectionCatalog, ctx: &PipelineCtx) -> Option<Self> {
        if ctx.optimization.delivery != DeliverySource::Upstream {
            return None;
        }
        Some(Self::new(
            Arc::clone(catalog.spend()),
            ctx.connection_id.clone()?,
            ctx.price.clone()?,
        ))
    }

    /// Count a finished response against its connection and return the cost
    /// counted, in microdollars (0 when it reported no tokens).
    pub(crate) fn settle(&self, tokens: BilledTokens) -> u64 {
        let Some(cost) = settled_cost(&self.price, tokens) else {
            return 0;
        };
        self.tracker.record(&self.connection, cost, now_ms());
        cost
    }
}

/// The cost of a response: the one the request history records for it. `None`
/// until the response reported tokens, as in the history, where a response with
/// no usage frame has no cost rather than a cost of 0.
pub fn settled_cost(price: &ModelPrice, tokens: BilledTokens) -> Option<u64> {
    (tokens.input.saturating_add(tokens.output) > 0).then(|| price.cost_microdollars(tokens))
}

/// Count the spend of the summary the gateway made for a request, on the
/// connection the summary used: a real call on a priced model, the same ones
/// the usage totals count as the gateway's own calls. A summary that was reused
/// or skipped made no call and costs nothing.
pub(crate) fn record_summary(tracker: &SpendTracker, summary: &SummaryOutcome, at_ms: i64) {
    if !matches!(summary.status.as_str(), "completed" | "failed") {
        return;
    }
    let reported = summary
        .input_tokens
        .unwrap_or(0)
        .saturating_add(summary.output_tokens.unwrap_or(0));
    let connection = summary.connection_id.as_deref().filter(|c| !c.is_empty());
    let (true, Some(connection), Some(cost)) =
        (reported > 0, connection, summary.cost_microdollars)
    else {
        return;
    };
    tracker.record(&ConnectionId(connection.to_owned()), cost, at_ms);
}

/// What a refill found, for the log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WarmUp {
    /// Finished rows read.
    pub rows: usize,
    /// Spend entries counted from them.
    pub counted: usize,
    /// Start of the oldest row read (UTC ms): spend before it is not counted.
    pub oldest_ms: Option<i64>,
    /// More finished rows existed than were read.
    pub truncated: bool,
}

/// Refill `tracker` from the request history, so restarting the gateway does not
/// hand a limited connection a fresh allowance. Call it before serving.
///
/// Reads the finished rows the history still holds (the newest 10,000 by
/// default): spend older than that, and the spend of keys that keep no history
/// (`no_log`), is not counted. What counts is what the usage totals count
/// ([`spend_of`]), placed where the request finished. Only the rolling windows
/// are refilled: the `total` counter is saved exactly and never touches the
/// history, or a restart would count the same spend twice.
pub fn warm_from_history(tracker: &SpendTracker, log: &RequestLog) -> WarmUp {
    let (rows, truncated) = log.settled(MAX_WARM_ROWS);
    let mut counted = 0;
    for row in &rows {
        let at_ms = row
            .started_at_ms
            .saturating_add(row.duration_ms.unwrap_or(0).max(0));
        for (connection, cost) in spend_of(row) {
            tracker.refill(&ConnectionId(connection), cost, at_ms);
            counted += 1;
        }
    }
    WarmUp {
        rows: rows.len(),
        counted,
        oldest_ms: rows.iter().map(|row| row.started_at_ms).min(),
        truncated,
    }
}

/// The error a client gets when `connection` is the one that would have served
/// it and has reached a limit: which limit, what was spent, when capacity
/// returns (or that it does not by itself). It is a 402, which clients do not
/// retry, and says outright that retrying fails.
pub(crate) fn cap_error(connection: &ConnectionId, status: &SpendStatus) -> VkdgError {
    VkdgError::SpendCapReached {
        connection: connection.0.clone(),
        detail: status.blocking().map_or_else(
            || "a spend limit is reached".to_owned(),
            |limit| limit_detail(limit, status),
        ),
        resets_in_secs: status.resets_in_secs(),
    }
}

/// The words for the limit that closes a connection: which one, how much, and
/// when it opens again, or that it never does by itself.
fn limit_detail(limit: &LimitStatus, status: &SpendStatus) -> String {
    let period = limit.limit.period();
    let spent = usd_text(limit.spent_microdollars);
    let cap = usd_text(limit.limit.limit_microdollars());
    let name = period.as_str();
    let also = also_reached(status, period);
    if period == SpendPeriod::Total {
        let since = limit
            .since_ms
            .map_or_else(String::new, |ms| format!(" since {}", date_text(ms)));
        return format!(
            "{name} limit reached: {spent} of {cap} spent{since}; it does not free by itself.{also} \
             The limit is set by the gateway operator: retrying will fail until it is raised, \
             its counter is reset or it is removed."
        );
    }
    let window = window_words(period);
    let wait = wait_text(limit.resets_in_secs.unwrap_or(0));
    format!(
        "{name} limit reached: {spent} of {cap} spent in the last {window}; capacity returns in {wait}.{also} \
         The limit is set by the gateway operator: retrying sooner will fail."
    )
}

/// The other limits of `status` that are reached too, as a sentence; empty when
/// `blocking` is the only one.
fn also_reached(status: &SpendStatus, blocking: SpendPeriod) -> String {
    let others: Vec<&str> = status
        .limits
        .iter()
        .filter(|limit| limit.capped && limit.limit.period() != blocking)
        .map(|limit| limit.limit.period().as_str())
        .collect();
    if others.is_empty() {
        String::new()
    } else {
        format!(" Also reached: {}.", others.join(", "))
    }
}

/// A rolling window as a client reads it.
fn window_words(period: SpendPeriod) -> &'static str {
    match period {
        SpendPeriod::Hour => "hour",
        SpendPeriod::Day => "24 hours",
        SpendPeriod::Week => "7 days",
        SpendPeriod::Month => "30 days",
        SpendPeriod::Total => "period",
    }
}

/// A moment for a client to read: UTC, to the minute.
fn date_text(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms).map_or_else(
        || ms.to_string(),
        |at| at.format("%Y-%m-%d %H:%M UTC").to_string(),
    )
}

/// Dollars rounded down to the cent, so a spend that reached its limit never
/// reads below it; under a cent, four decimals, so a tiny cap is not "$0.00".
fn usd_text(microdollars: u64) -> String {
    if microdollars == 0 || microdollars >= 10_000 {
        let cents = microdollars / 10_000;
        format!("${}.{:02}", cents / 100, cents % 100)
    } else {
        format!(
            "${}.{:04}",
            microdollars / 1_000_000,
            (microdollars % 1_000_000) / 100
        )
    }
}

/// A wait as a client reads it: seconds under a minute, then minutes rounded up,
/// hours and minutes, days and hours.
fn wait_text(secs: u64) -> String {
    if secs < 60 {
        return format!("{}s", secs.max(1));
    }
    let minutes = secs.div_ceil(60);
    let (hours, minutes) = (minutes / 60, minutes % 60);
    match (hours / 24, hours % 24) {
        (0, 0) => format!("{minutes}m"),
        (0, hours) => format!("{hours}h {minutes}m"),
        (days, hours) => format!("{days}d {hours}h"),
    }
}

/// Routing found no connection. When a spend cap is why (lifting it would have
/// let the request through), the error that says so, naming the capped connection
/// that frees capacity first; otherwise `None` and the routing error stands.
///
/// With `hints`, a capped connection counts only if the matched route would have
/// picked it, which the router answers; without them (the auto-route fallback,
/// where no route restricts the choice) every capped connection that serves the
/// model counts.
async fn blame_cap(
    pipeline: &PipelineState,
    envelope: &RequestEnvelope,
    filter: &EligibilityFilter,
    hints: Option<&RoutingHints>,
) -> Option<VkdgError> {
    let now = now_ms();
    let mut candidates = Vec::new();
    for id in cap_excluded(filter) {
        let Some(status) = pipeline
            .catalog
            .spend()
            .status(id, now)
            .filter(SpendStatus::capped)
        else {
            continue;
        };
        if let Some(hints) = hints {
            // Would the route have picked it with only this cap lifted?
            if pipeline
                .router
                .route(envelope, &without(filter, id), hints)
                .await
                .is_err()
            {
                continue;
            }
        }
        candidates.push((id, status));
    }
    candidates
        .into_iter()
        .min_by_key(|(_, status)| status.resets_in_secs().unwrap_or(u64::MAX))
        .map(|(id, status)| cap_error(id, &status))
}

/// The error for a request routing found no connection for: the spend cap, with
/// the exclusions recorded on `ctx` for the request history, when a cap is why
/// (see [`blame_cap`]); otherwise `NoEligibleConnection`, as before caps existed.
pub(crate) async fn no_connection(
    pipeline: &PipelineState,
    ctx: &mut PipelineCtx,
    filter: &EligibilityFilter,
    hints: Option<&RoutingHints>,
) -> VkdgError {
    match blame_cap(pipeline, &ctx.envelope, filter, hints).await {
        Some(capped) => {
            ctx.excluded = excluded_candidates(filter);
            capped
        }
        None => VkdgError::NoEligibleConnection,
    }
}

/// The prompt-chain step that names its connection skips selection, so it asks
/// for the cap itself.
pub(crate) fn check_step(
    pipeline: &PipelineState,
    connection: &ConnectionId,
) -> Result<(), VkdgError> {
    match pipeline.catalog.spend().status(connection, now_ms()) {
        Some(status) if status.capped() => Err(cap_error(connection, &status)),
        _ => Ok(()),
    }
}

/// The exclusions of `filter` as the decision record and the request history
/// carry them.
pub(crate) fn excluded_candidates(filter: &EligibilityFilter) -> Vec<ExcludedCandidate> {
    filter
        .excluded_connections
        .iter()
        .map(|id| ExcludedCandidate {
            connection_id: id.clone(),
            reason: filter
                .reason_map
                .get(id)
                .cloned()
                .unwrap_or_else(|| "filtered".into()),
        })
        .collect()
}

/// Connections `filter` leaves out for their spend cap and nothing else.
fn cap_excluded(filter: &EligibilityFilter) -> impl Iterator<Item = &ConnectionId> {
    filter
        .reason_map
        .iter()
        .filter(|(_, reason)| reason.as_str() == SPEND_CAP)
        .map(|(id, _)| id)
}

/// `filter` with `id` let back in.
fn without(filter: &EligibilityFilter, id: &ConnectionId) -> EligibilityFilter {
    EligibilityFilter {
        excluded_connections: filter
            .excluded_connections
            .iter()
            .filter(|other| *other != id)
            .cloned()
            .collect(),
        reason_map: filter
            .reason_map
            .iter()
            .filter(|(other, _)| *other != id)
            .map(|(other, reason)| (other.clone(), reason.clone()))
            .collect(),
    }
}

#[cfg(test)]
mod tests;
