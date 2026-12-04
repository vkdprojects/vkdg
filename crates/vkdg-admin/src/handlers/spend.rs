//! A connection's spend cap as the admin API and the console show it.

use serde::Serialize;
use vkdg_connections::spend::now_ms;
use vkdg_connections::SpendStatus;
use vkdg_core::ConnectionId;

use crate::router::AdminState;

/// `spend_cap` of a connection, and of the API account it serves. Absent from a
/// connection that has no `spend_limit`.
///
/// Spend is what this gateway counted from finished responses, at list price:
/// models without a price count as 0, and it is not provider billing.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SpendCapView {
    pub limit_usd: f64,
    pub window_hours: u32,
    /// Spent inside the trailing window, in US dollars.
    pub spent_usd: f64,
    /// The connection has reached its limit and takes no requests.
    pub capped: bool,
    /// While capped: seconds until the spend drops under the limit as old spend
    /// leaves the window. `null` while under the cap.
    pub resets_in_secs: Option<u64>,
}

impl From<SpendStatus> for SpendCapView {
    fn from(status: SpendStatus) -> Self {
        Self {
            limit_usd: status.limit.limit_usd(),
            window_hours: status.limit.window_hours(),
            spent_usd: status.spent_usd(),
            capped: status.capped,
            resets_in_secs: status.resets_in_secs,
        }
    }
}

/// The cap of `connection` and where it stands; `None` when it has no cap.
///
/// The limit is the one in the published config snapshot and the spend is the
/// data plane's, so a console save shows at once. Without a data plane nothing
/// has been spent.
pub fn spend_cap_view(state: &AdminState, connection: &ConnectionId) -> Option<SpendCapView> {
    let limit = state
        .config_rx
        .borrow()
        .spend_limits
        .get(connection)
        .copied()?;
    let status = match &state.catalog {
        Some(catalog) => catalog.spend().status_against(connection, limit, now_ms()),
        None => SpendStatus::unspent(limit),
    };
    Some(status.into())
}

/// The cap an account card shows when several connections serve the account:
/// a capped connection first, else the one with the largest share of its limit
/// spent. The card then never reads "10% used" while another connection of the
/// account is out of requests.
pub fn tightest(caps: impl IntoIterator<Item = SpendCapView>) -> Option<SpendCapView> {
    caps.into_iter().max_by(|a, b| {
        a.capped
            .cmp(&b.capped)
            .then_with(|| share(a).total_cmp(&share(b)))
    })
}

/// Fraction of the limit spent. The limit is at least one microdollar.
fn share(cap: &SpendCapView) -> f64 {
    cap.spent_usd / cap.limit_usd
}

#[cfg(test)]
mod tests {
    use super::*;
    use vkdg_connections::SpendLimit;

    fn view(limit_usd: f64, spent_usd: f64, capped: bool) -> SpendCapView {
        SpendCapView {
            limit_usd,
            window_hours: 24,
            spent_usd,
            capped,
            resets_in_secs: capped.then_some(60),
        }
    }

    // Plausible wrong impl: the view reports the cap in microdollars or loses the window, so
    // the console shows "$12500000" or a cap that resets in no stated time.
    #[test]
    fn a_status_becomes_dollars_hours_and_a_reset() {
        let limit = SpendLimit::new(12.5, 6).unwrap();
        let mut status = SpendStatus::unspent(limit);
        status.spent_microdollars = 2_500_000;
        let open = SpendCapView::from(status);
        assert!((open.limit_usd - 12.5).abs() < 1e-9);
        assert!((open.spent_usd - 2.5).abs() < 1e-9);
        assert_eq!(
            (open.window_hours, open.capped, open.resets_in_secs),
            (6, false, None)
        );

        status.capped = true;
        status.resets_in_secs = Some(90);
        let shut = SpendCapView::from(status);
        assert_eq!((shut.capped, shut.resets_in_secs), (true, Some(90)));
    }

    // Plausible wrong impl: first or last wins, or the share alone decides, so an account card
    // reads "10% used" while another of its connections has no requests left.
    #[test]
    fn the_tightest_cap_is_a_capped_one_then_the_fullest() {
        let capped = view(10.0, 10.0, true);
        let fuller = view(10.0, 9.0, false);
        let emptier = view(10.0, 1.0, false);
        for order in [
            [capped.clone(), fuller.clone(), emptier.clone()],
            [emptier.clone(), capped.clone(), fuller.clone()],
            [fuller.clone(), emptier.clone(), capped.clone()],
        ] {
            assert_eq!(tightest(order), Some(capped.clone()));
        }
        assert_eq!(tightest([emptier, fuller.clone()]), Some(fuller));
        assert_eq!(tightest([]), None);
    }
}
