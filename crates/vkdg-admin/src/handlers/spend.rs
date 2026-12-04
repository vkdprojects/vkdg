//! Spend limits as the admin API shows and edits them.
//!
//! `GET /admin/v1/connections` and `GET /admin/v1/accounts` carry the state of
//! every limit (`spend_limits`) and the running `total` counter (`spend_total`).
//! Three routes change them for one connection, all applied to the running data
//! plane before they answer:
//!
//! - `PUT /admin/v1/connections/{id}/spend-limits` replaces the whole list;
//! - `DELETE /admin/v1/connections/{id}/spend-limits` removes every limit (the
//!   `total` counter keeps counting);
//! - `POST /admin/v1/connections/{id}/spend-limits/reset-total` zeroes the counter.
//!
//! Spend is what this gateway counted from finished responses, at list price:
//! models without a price count as 0, and it is not provider billing.

use axum::{
    extract::{Path, State},
    response::{IntoResponse, Response},
    Json,
};
use http::{HeaderMap, StatusCode};
use serde::{Deserialize, Serialize};
use vkdg_config::schema::SpendLimitDef;
use vkdg_connections::spend::now_ms;
use vkdg_connections::{LimitStatus, SpendPeriod, SpendStatus, TotalCounter};
use vkdg_core::ConnectionId;

use crate::error::{AdminError, AdminErrorResponse};
use crate::handlers::connections::{rebuild_and_push, summarize};
use crate::handlers::response as resp;
use crate::handlers::session::get_session;
use crate::router::AdminState;

/// One limit of a connection and where it stands.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SpendLimitView {
    /// `hour`, `day`, `week`, `month` (rolling windows) or `total`.
    pub per: SpendPeriod,
    pub limit_usd: f64,
    /// Spent inside the window (or since the counter began, for `total`).
    pub spent_usd: f64,
    /// What is left before the limit; 0 once it is reached.
    pub remaining_usd: f64,
    /// The limit is reached: the connection takes no requests.
    pub capped: bool,
    /// While a windowed limit is reached: seconds until the spend drops under it as
    /// old spend leaves the window. `null` while under the limit, and always `null`
    /// for `total`, which never frees by itself.
    pub resets_in_secs: Option<u64>,
    /// `total` only: when its counter began counting (UTC milliseconds).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub since_ms: Option<i64>,
}

impl From<&LimitStatus> for SpendLimitView {
    fn from(status: &LimitStatus) -> Self {
        Self {
            per: status.limit.period(),
            limit_usd: status.limit.limit_usd(),
            spent_usd: status.spent_usd(),
            remaining_usd: status.remaining_usd(),
            capped: status.capped,
            resets_in_secs: status.resets_in_secs,
            since_ms: status.since_ms,
        }
    }
}

/// The running `total` counter of a connection, whether or not it has a `total`
/// limit now. It keeps counting when the limit is removed or raised.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SpendTotalView {
    pub spent_usd: f64,
    /// When counting began: the first `total` limit, or the last reset (UTC milliseconds).
    pub since_ms: i64,
    /// When the counter was last reset by hand (UTC milliseconds); omitted if never.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reset_at_ms: Option<i64>,
}

impl From<TotalCounter> for SpendTotalView {
    fn from(counter: TotalCounter) -> Self {
        Self {
            spent_usd: counter.spent_usd(),
            since_ms: counter.since_ms,
            reset_at_ms: counter.reset_at_ms,
        }
    }
}

/// The limits of one connection and its `total` counter, as the API shows them.
pub struct SpendView {
    pub limits: Vec<SpendLimitView>,
    pub total: Option<SpendTotalView>,
}

impl SpendView {
    /// The connection has limits or a counter, so there is something to show.
    fn has_spend(&self) -> bool {
        !self.limits.is_empty() || self.total.is_some()
    }
}

/// Where `connection` stands against its limits.
///
/// The limits are the ones in the published config snapshot and the spend is the
/// data plane's, so a save shows at once. Without a data plane nothing has been
/// spent.
pub fn spend_view(state: &AdminState, connection: &ConnectionId) -> SpendView {
    let limits = state
        .config_rx
        .borrow()
        .spend_limits
        .get(connection)
        .cloned()
        .unwrap_or_default();
    let (status, total) = match &state.catalog {
        Some(catalog) => {
            let spend = catalog.spend();
            (
                spend.status_against(connection, &limits, now_ms()),
                spend.total(connection),
            )
        }
        None => (SpendStatus::unspent(&limits), None),
    };
    SpendView {
        limits: status.limits.iter().map(SpendLimitView::from).collect(),
        total: total.map(SpendTotalView::from),
    }
}

/// The connection an API-key account's limits apply to, with its view: the first of
/// `connections` that has limits or a counter, else the first. `None` when the
/// account has no connection.
pub fn account_spend(state: &AdminState, connections: &[&str]) -> Option<(String, SpendView)> {
    let mut views = connections.iter().map(|id| {
        (
            (*id).to_owned(),
            spend_view(state, &ConnectionId((*id).to_owned())),
        )
    });
    let first = views.next()?;
    if first.1.has_spend() {
        return Some(first);
    }
    Some(views.find(|(_, view)| view.has_spend()).unwrap_or(first))
}

/// `Err` with the reason, worded for a 422, when `limits` cannot be built: a
/// period given twice, more than five entries, an amount out of range.
pub fn check_limits(limits: &[SpendLimitDef]) -> Result<(), String> {
    if let Err(reason) = SpendLimitDef::build_all(limits) {
        return Err(format!("spend_limits: {reason}"));
    }
    Ok(())
}

/// Body of `PUT /admin/v1/connections/{id}/spend-limits`: the whole list, which
/// replaces whatever the connection had.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpendLimitsBody {
    pub spend_limits: Vec<SpendLimitDef>,
}

/// `PUT /admin/v1/connections/{id}/spend-limits`: replace the limits of a
/// connection. Validated, saved and applied to the running data plane before the
/// answer, which is the connection as `GET` shows it.
pub async fn put_spend_limits(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<SpendLimitsBody>,
) -> Response {
    replace_limits(&state, &headers, &id, body.spend_limits).await
}

/// `DELETE /admin/v1/connections/{id}/spend-limits`: remove every limit of a
/// connection. The `total` counter keeps counting; reset it separately.
pub async fn delete_spend_limits(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    replace_limits(&state, &headers, &id, Vec::new()).await
}

async fn replace_limits(
    state: &AdminState,
    headers: &HeaderMap,
    id: &str,
    limits: Vec<SpendLimitDef>,
) -> Response {
    if get_session(state, headers).is_none() {
        return resp::unauthorized();
    }
    if let Err(reason) = check_limits(&limits) {
        return resp::validation(&reason);
    }
    let store = match resp::require_store(state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    let (connections, _) = match store.load() {
        Ok(loaded) => loaded,
        Err(e) => return resp::store_error(e),
    };
    let Some(old) = connections.into_iter().find(|c| c.id == id) else {
        return resp::not_found(id);
    };
    let mut def = old.clone();
    def.spend_limits = limits;
    if let Err(e) = store.upsert_connection(&def) {
        return resp::store_error(e);
    }
    match rebuild_and_push(state) {
        Err(e) => {
            // Keep the stored def the snapshot accepted.
            let _ = store.upsert_connection(&old);
            AdminErrorResponse(StatusCode::UNPROCESSABLE_ENTITY, e).into_response()
        }
        Ok(snapshot) => match snapshot.connections.iter().find(|c| c.id.0 == id) {
            Some(connection) => Json(summarize(state, connection).await).into_response(),
            None => resp::internal(AdminError::new(
                "not_found",
                "connection missing after update",
            )),
        },
    }
}

/// `POST /admin/v1/connections/{id}/spend-limits/reset-total`: zero the `total`
/// counter and start counting from now. 409 when the connection has no counter
/// (it never had a `total` limit); 503 without a running data plane, which holds
/// the counter.
pub async fn reset_spend_total(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if get_session(&state, &headers).is_none() {
        return resp::unauthorized();
    }
    let snapshot = state.config_rx.borrow().clone();
    let Some(connection) = snapshot.connections.iter().find(|c| c.id.0 == id) else {
        return resp::not_found(&id);
    };
    let Some(catalog) = &state.catalog else {
        return AdminErrorResponse(
            StatusCode::SERVICE_UNAVAILABLE,
            AdminError::new(
                "no_pipeline",
                "resetting the total counter needs a running data plane",
            ),
        )
        .into_response();
    };
    match catalog.spend().reset_total(&connection.id, now_ms()) {
        Err(reason) => resp::store_error(reason),
        Ok(None) => AdminErrorResponse(
            StatusCode::CONFLICT,
            AdminError::new(
                "no_total_counter",
                "this connection has no total counter: set a total limit first",
            ),
        )
        .into_response(),
        Ok(Some(_)) => Json(summarize(&state, connection).await).into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vkdg_connections::{SpendLimits, SpendTracker};

    const T0: i64 = 28_333_334 * 60_000;
    const USD: u64 = 1_000_000;

    fn view_of(limits: &[(SpendPeriod, f64)], spent: u64) -> Vec<SpendLimitView> {
        let tracker = SpendTracker::default();
        let id = ConnectionId("c".into());
        tracker.record(&id, spent, T0);
        let limits = SpendLimits::new(limits.iter().copied()).unwrap();
        tracker
            .status_against(&id, &limits, T0)
            .limits
            .iter()
            .map(SpendLimitView::from)
            .collect()
    }

    // Plausible wrong impl: dollars shown as microdollars (or the reverse), a remainder that goes
    // negative once spend overshoots, a reset time invented while under the limit, or `since_ms`
    // leaking onto windowed limits where it means nothing.
    #[test]
    fn a_limit_becomes_dollars_a_remainder_and_a_reset() {
        let under = view_of(&[(SpendPeriod::Hour, 12.5)], 2_500_000);
        assert_eq!(
            under,
            vec![SpendLimitView {
                per: SpendPeriod::Hour,
                limit_usd: 12.5,
                spent_usd: 2.5,
                remaining_usd: 10.0,
                capped: false,
                resets_in_secs: None,
                since_ms: None,
            }]
        );

        let over = &view_of(&[(SpendPeriod::Hour, 12.5)], 14 * USD)[0];
        assert!(over.capped);
        assert!(over.remaining_usd.abs() < 1e-9, "{}", over.remaining_usd);
        assert_eq!(over.resets_in_secs, Some(3_660));
        assert!(over.since_ms.is_none());
    }

    // Plausible wrong impl: a total limit that reports a reset time (the console would promise
    // "frees in 0 minutes"), or leaves out when its counter began.
    #[test]
    fn a_total_limit_has_no_reset_and_says_when_it_began() {
        let tracker = SpendTracker::default();
        let id = ConnectionId("c".into());
        let limits = SpendLimits::new([(SpendPeriod::Total, 5.0)]).unwrap();
        tracker.set_limits(std::collections::HashMap::from([(
            id.clone(),
            limits.clone(),
        )]));
        tracker.record(&id, 6 * USD, T0);
        let status = tracker.status_against(&id, &limits, T0);
        let view = SpendLimitView::from(&status.limits[0]);
        assert_eq!(
            (view.per, view.capped, view.resets_in_secs),
            (SpendPeriod::Total, true, None)
        );
        assert!(view.since_ms.is_some());

        let counter = SpendTotalView::from(tracker.total(&id).unwrap());
        assert!((counter.spent_usd - 6.0).abs() < 1e-9);
        assert_eq!(Some(counter.since_ms), view.since_ms);
        assert_eq!(counter.reset_at_ms, None);
    }

    // Plausible wrong impl: the wire names drift from the contract (`per` as a number of hours,
    // `window_hours` still present), or optional fields written as null.
    #[test]
    fn the_wire_shape_is_per_limit_usd_spent_remaining_capped_resets() {
        let under = serde_json::to_value(&view_of(&[(SpendPeriod::Week, 10.0)], USD)[0]).unwrap();
        assert_eq!(
            under,
            serde_json::json!({
                "per": "week",
                "limit_usd": 10.0,
                "spent_usd": 1.0,
                "remaining_usd": 9.0,
                "capped": false,
                "resets_in_secs": null,
            })
        );
        let total = SpendTotalView {
            spent_usd: 1.5,
            since_ms: 7,
            reset_at_ms: None,
        };
        assert_eq!(
            serde_json::to_value(&total).unwrap(),
            serde_json::json!({ "spent_usd": 1.5, "since_ms": 7 })
        );
    }

    // Plausible wrong impl: a bad list reaches the store (or the snapshot build refuses it later
    // with a generic error); the reason must name the period and say what is wrong.
    #[test]
    fn a_bad_list_is_refused_with_the_period_in_the_reason() {
        let def = |usd: f64, per: SpendPeriod| SpendLimitDef { usd, per };
        assert!(check_limits(&[def(5.0, SpendPeriod::Day), def(9.0, SpendPeriod::Total)]).is_ok());
        assert!(
            check_limits(&[]).is_ok(),
            "an empty list removes the limits"
        );
        for (list, expected) in [
            (vec![def(0.0, SpendPeriod::Day)], "day"),
            (vec![def(f64::NAN, SpendPeriod::Hour)], "hour"),
            (vec![def(10_000_001.0, SpendPeriod::Month)], "month"),
            (
                vec![def(1.0, SpendPeriod::Week), def(2.0, SpendPeriod::Week)],
                "week",
            ),
        ] {
            let reason = check_limits(&list).unwrap_err();
            assert!(
                reason.starts_with("spend_limits:") && reason.contains(expected),
                "{reason}"
            );
        }
    }
}
