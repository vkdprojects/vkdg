//! `subscription_first`: subscription accounts balanced per session, API keys last.

use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;

use vkdg_core::{ConnectionId, RequestEnvelope, Result, VkdgError};

use crate::strategy::Strategy;
use crate::types::{EligibilityFilter, RoutingHints, Tier};

/// Spends [`Tier::Subscription`] before [`Tier::Api`] and balances sessions inside a tier.
///
/// Targets the filter excludes (cooldown, capacity, model, already failed on this
/// request) are never considered. Among the rest:
///
/// 1. The lowest tier with an eligible target decides, so a recovered subscription
///    takes work back from the API as soon as it is eligible again, and the order of
///    `targets` is irrelevant: a connection registered later joins its tier by itself.
/// 2. A session whose pin is an eligible target of that tier stays on it (warm
///    provider cache). A pin on a lower tier, or on an excluded or foreign connection,
///    is not honoured.
/// 3. Any other request takes the target with the fewest live session pins, then the
///    fewest requests in flight; equal targets take turns. Sequential new sessions
///    therefore spread across the tier even though none is in flight when the next
///    arrives, and when only one target is eligible they necessarily share it.
///
/// A target without a tier in the hints counts as [`Tier::Api`]: never classified
/// means never spent ahead of a subscription.
pub struct SubscriptionFirstStrategy {
    /// Turn among equally loaded targets, so traffic without a session key spreads too.
    cursor: AtomicUsize,
}

impl SubscriptionFirstStrategy {
    pub fn new() -> Self {
        Self {
            cursor: AtomicUsize::new(0),
        }
    }
}

impl Default for SubscriptionFirstStrategy {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Strategy for SubscriptionFirstStrategy {
    fn name(&self) -> &'static str {
        "subscription_first"
    }

    async fn select(
        &self,
        candidates: &[ConnectionId],
        _envelope: &RequestEnvelope,
        filter: &EligibilityFilter,
        hints: &RoutingHints,
    ) -> Result<ConnectionId> {
        let tier_of = |id: &ConnectionId| hints.tier.get(id).copied().unwrap_or(Tier::Api);
        let eligible = candidates.iter().filter(|id| !filter.is_excluded(id));
        let best = eligible
            .clone()
            .map(tier_of)
            .min()
            .ok_or(VkdgError::NoEligibleConnection)?;
        let pool = eligible.filter(|id| tier_of(id) == best);

        if let Some(pin) = &hints.session_pin {
            if pool.clone().any(|id| id == pin) {
                return Ok(pin.clone());
            }
        }

        let load = |id: &ConnectionId| {
            (
                hints.session_load.get(id).copied().unwrap_or(0),
                hints.in_flight.get(id).copied().unwrap_or(0),
            )
        };
        let least = pool
            .clone()
            .map(load)
            .min()
            .ok_or(VkdgError::NoEligibleConnection)?;
        let mut tied = pool.filter(|id| load(id) == least);
        let count = tied.clone().count();
        let turn = self.cursor.fetch_add(1, Ordering::Relaxed) % count;
        tied.nth(turn)
            .cloned()
            .ok_or(VkdgError::NoEligibleConnection)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use vkdg_core::{ApiType, ClientId, RequestId, TenantId};

    use super::*;
    use crate::router::Router;
    use crate::types::{PluginHooks, RouteConfig, RouteId, RouteResult, StrategyKind};

    fn id(s: &str) -> ConnectionId {
        ConnectionId(s.into())
    }

    fn envelope() -> RequestEnvelope {
        RequestEnvelope {
            request_id: RequestId::new(),
            client_id: ClientId("c".into()),
            tenant_id: TenantId("t".into()),
            session_key: None,
            api_type: ApiType::AnthropicMessages,
            model_requested: "claude-x".into(),
            deadline: None,
            mode_pack_override: None,
            compression_override: None,
            cache_bypass: false,
            content_storage_bypass: false,
            include_think_tags: false,
            client_ip: None,
        }
    }

    fn router(strategy: StrategyKind, targets: &[&str]) -> Router {
        Router::new(vec![RouteConfig {
            id: RouteId("claude".into()),
            match_models: vec!["claude-*".into()],
            strategy,
            targets: targets.iter().map(|t| id(t)).collect(),
            plugin_hooks: PluginHooks::default(),
        }])
    }

    fn tiers(subscriptions: &[&str], apis: &[&str]) -> RoutingHints {
        let mut hints = RoutingHints::default();
        for s in subscriptions {
            hints.tier.insert(id(s), Tier::Subscription);
        }
        for a in apis {
            hints.tier.insert(id(a), Tier::Api);
        }
        hints
    }

    async fn route(r: &Router, hints: &RoutingHints, out: &[&str]) -> Result<RouteResult> {
        let filter = EligibilityFilter {
            excluded_connections: out.iter().map(|c| id(c)).collect(),
            reason_map: HashMap::new(),
        };
        r.route(&envelope(), &filter, hints).await
    }

    async fn pick(r: &Router, hints: &RoutingHints, out: &[&str]) -> String {
        route(r, hints, out).await.unwrap().connection_id.0
    }

    /// What the gateway feeds the strategy about sessions: each session's pin, and the
    /// number of live pins per connection. A session is pinned to what served it.
    #[derive(Default)]
    struct Sessions {
        pins: HashMap<&'static str, ConnectionId>,
    }

    impl Sessions {
        async fn turn(
            &mut self,
            session: &'static str,
            r: &Router,
            base: &RoutingHints,
            out: &[&str],
        ) -> String {
            let mut hints = base.clone();
            hints.session_pin = self.pins.get(session).cloned();
            for pin in self.pins.values() {
                *hints.session_load.entry(pin.clone()).or_insert(0) += 1;
            }
            let chosen = route(r, &hints, out).await.unwrap().connection_id;
            self.pins.insert(session, chosen.clone());
            chosen.0
        }

        fn on(&self, connection: &str) -> usize {
            self.pins.values().filter(|c| c.0 == connection).count()
        }
    }

    // Plausible wrong impl: the order of `targets` decides, as in a fallback chain. A
    // subscription registered after the API key (what autojoin used to do) would then
    // never be reached while the API key is healthy.
    #[tokio::test]
    async fn subscriptions_are_spent_before_the_api_whatever_the_target_order() {
        let r = router(
            StrategyKind::SubscriptionFirst,
            &["claude-api", "sub-a", "sub-b"],
        );
        let hints = tiers(&["sub-a", "sub-b"], &["claude-api"]);
        for _ in 0..6 {
            assert_ne!(pick(&r, &hints, &[]).await, "claude-api");
        }
    }

    // Plausible wrong impl: balancing by in-flight requests only. Sequential sessions
    // finish before the next arrives, every counter reads 0, and the first
    // subscription takes them all while the others idle.
    #[tokio::test]
    async fn sequential_new_sessions_land_on_different_subscriptions() {
        let r = router(
            StrategyKind::SubscriptionFirst,
            &["sub-a", "sub-b", "claude-api"],
        );
        let hints = tiers(&["sub-a", "sub-b"], &["claude-api"]);
        let mut sessions = Sessions::default();
        let a = sessions.turn("A", &r, &hints, &[]).await;
        let b = sessions.turn("B", &r, &hints, &[]).await;
        assert_ne!(
            a, b,
            "two sequential first-turn sessions share a subscription"
        );
        sessions.turn("C", &r, &hints, &[]).await;
        sessions.turn("D", &r, &hints, &[]).await;
        assert_eq!(
            (
                sessions.on("sub-a"),
                sessions.on("sub-b"),
                sessions.on("claude-api")
            ),
            (2, 2, 0)
        );
    }

    // Plausible wrong impl: insisting on distinct subscriptions per session, or
    // overflowing to the API because the "other" subscription is out. With one healthy
    // subscription both sessions necessarily share it and the API stays unspent.
    #[tokio::test]
    async fn one_healthy_subscription_takes_every_session_and_the_api_stays_unspent() {
        let r = router(
            StrategyKind::SubscriptionFirst,
            &["sub-a", "sub-b", "claude-api"],
        );
        let hints = tiers(&["sub-a", "sub-b"], &["claude-api"]);
        let mut sessions = Sessions::default();
        assert_eq!(sessions.turn("A", &r, &hints, &["sub-b"]).await, "sub-a");
        assert_eq!(sessions.turn("B", &r, &hints, &["sub-b"]).await, "sub-a");
        assert_eq!(sessions.on("claude-api"), 0);
    }

    // Plausible wrong impl: pure least-loaded selection, which moves a warm session to
    // the idle sibling on every turn and throws away the provider's prompt cache.
    #[tokio::test]
    async fn a_session_stays_on_its_eligible_subscription_though_a_sibling_is_less_loaded() {
        let r = router(StrategyKind::SubscriptionFirst, &["sub-a", "sub-b"]);
        let mut hints = tiers(&["sub-a", "sub-b"], &[]);
        hints.session_pin = Some(id("sub-a"));
        hints.session_load.insert(id("sub-a"), 5);
        hints.session_load.insert(id("sub-b"), 0);
        for _ in 0..4 {
            assert_eq!(pick(&r, &hints, &[]).await, "sub-a");
        }
    }

    // Plausible wrong impl: a pin on a subscription in cooldown either blocks routing
    // (pin honoured though excluded) or sends the session to the paid API although a
    // sibling subscription is healthy.
    #[tokio::test]
    async fn a_session_on_a_cooling_subscription_moves_to_its_sibling_not_to_the_api() {
        let r = router(
            StrategyKind::SubscriptionFirst,
            &["sub-a", "sub-b", "claude-api"],
        );
        let mut hints = tiers(&["sub-a", "sub-b"], &["claude-api"]);
        hints.session_pin = Some(id("sub-a"));
        assert_eq!(pick(&r, &hints, &["sub-a"]).await, "sub-b");
    }

    // Plausible wrong impl: API affinity. A session that fell back to the API while
    // subscriptions were out stays on the paid key after they recover.
    #[tokio::test]
    async fn an_api_pinned_session_returns_to_a_recovered_subscription() {
        let r = router(StrategyKind::SubscriptionFirst, &["sub-a", "claude-api"]);
        let mut hints = tiers(&["sub-a"], &["claude-api"]);
        hints.session_pin = Some(id("claude-api"));
        assert_eq!(
            pick(&r, &hints, &["sub-a"]).await,
            "claude-api",
            "sub is out"
        );
        assert_eq!(pick(&r, &hints, &[]).await, "sub-a", "sub recovered");
    }

    // Plausible wrong impl: failing over to the API but, once the subscriptions are
    // eligible again, still preferring the pin only for the API: guards the whole
    // cycle quota failure -> API -> recovery on one session.
    #[tokio::test]
    async fn quota_failure_api_fallback_and_recovery_follow_one_session() {
        let r = router(
            StrategyKind::SubscriptionFirst,
            &["sub-a", "sub-b", "claude-api"],
        );
        let hints = tiers(&["sub-a", "sub-b"], &["claude-api"]);
        let mut sessions = Sessions::default();
        assert_eq!(sessions.turn("A", &r, &hints, &[]).await, "sub-a");
        assert_eq!(sessions.turn("A", &r, &hints, &[]).await, "sub-a", "sticky");
        let out = ["sub-a", "sub-b"];
        assert_eq!(sessions.turn("A", &r, &hints, &out).await, "claude-api");
        assert_eq!(
            sessions.turn("A", &r, &hints, &out).await,
            "claude-api",
            "stays while every subscription is out"
        );
        let back = sessions.turn("A", &r, &hints, &["sub-b"]).await;
        assert_eq!(
            back, "sub-a",
            "recovered subscription takes the session back"
        );
    }

    // Plausible wrong impl: the API joins the balancing pool once the subscriptions are
    // busy, or "no eligible" is reported while the API could still serve.
    #[tokio::test]
    async fn the_api_serves_only_when_every_subscription_is_out_and_none_at_all_is_an_error() {
        let r = router(
            StrategyKind::SubscriptionFirst,
            &["sub-a", "sub-b", "claude-api"],
        );
        let hints = tiers(&["sub-a", "sub-b"], &["claude-api"]);
        assert_eq!(pick(&r, &hints, &["sub-a", "sub-b"]).await, "claude-api");
        assert!(matches!(
            route(&r, &hints, &["sub-a", "sub-b", "claude-api"]).await,
            Err(VkdgError::NoEligibleConnection)
        ));
    }

    // Plausible wrong impl: a connection missing from the tier hints is treated as a
    // subscription, so a target nobody classified is spent ahead of the real ones.
    #[tokio::test]
    async fn an_unclassified_target_is_spent_last() {
        let r = router(StrategyKind::SubscriptionFirst, &["mystery", "sub-a"]);
        let hints = tiers(&["sub-a"], &[]);
        assert_eq!(pick(&r, &hints, &[]).await, "sub-a");
        assert_eq!(pick(&r, &hints, &["sub-a"]).await, "mystery");
    }

    // Plausible wrong impl: in-flight outranks session load (the old p2c signal), or
    // in-flight is ignored. Pins are the primary key; in-flight breaks only ties.
    #[tokio::test]
    async fn session_load_outranks_in_flight_and_in_flight_breaks_ties() {
        let r = router(StrategyKind::SubscriptionFirst, &["sub-a", "sub-b"]);
        let mut hints = tiers(&["sub-a", "sub-b"], &[]);
        hints.session_load.insert(id("sub-a"), 0);
        hints.session_load.insert(id("sub-b"), 1);
        hints.in_flight.insert(id("sub-a"), 3);
        hints.in_flight.insert(id("sub-b"), 0);
        assert_eq!(pick(&r, &hints, &[]).await, "sub-a", "fewer sessions wins");

        hints.session_load.insert(id("sub-b"), 0);
        for _ in 0..4 {
            assert_eq!(
                pick(&r, &hints, &[]).await,
                "sub-b",
                "equal sessions: fewer in flight"
            );
        }
    }

    // Plausible wrong impl: a fixed tie-break (first target). Requests without a
    // session key never create pins, so every one would hit the first subscription.
    #[tokio::test]
    async fn requests_without_a_session_rotate_over_equally_loaded_subscriptions() {
        let r = router(
            StrategyKind::SubscriptionFirst,
            &["sub-a", "sub-b", "sub-c"],
        );
        let hints = tiers(&["sub-a", "sub-b", "sub-c"], &[]);
        let mut seen = HashMap::new();
        for _ in 0..9 {
            *seen.entry(pick(&r, &hints, &[]).await).or_insert(0) += 1;
        }
        assert_eq!(seen.len(), 3, "{seen:?}");
        assert!(seen.values().all(|n| *n == 3), "{seen:?}");
    }

    // The API tier balances sessions like any other tier (several keys may exist; they
    // may share one workspace budget, which routing cannot know).
    #[tokio::test]
    async fn api_keys_share_sessions_once_the_subscriptions_are_out() {
        let r = router(
            StrategyKind::SubscriptionFirst,
            &["sub-a", "key-1", "key-2"],
        );
        let hints = tiers(&["sub-a"], &["key-1", "key-2"]);
        let mut sessions = Sessions::default();
        let a = sessions.turn("A", &r, &hints, &["sub-a"]).await;
        let b = sessions.turn("B", &r, &hints, &["sub-a"]).await;
        assert_ne!(a, b);
        assert_eq!(sessions.on("sub-a"), 0);
    }

    // Plausible wrong impl: a pin to a connection that is not a target of this route
    // (another route's, or a removed one) is returned as-is and bypasses the route.
    #[tokio::test]
    async fn a_pin_outside_the_route_is_ignored() {
        let r = router(StrategyKind::SubscriptionFirst, &["sub-a", "claude-api"]);
        let mut hints = tiers(&["sub-a"], &["claude-api"]);
        hints.tier.insert(id("elsewhere"), Tier::Subscription);
        hints.session_pin = Some(id("elsewhere"));
        assert_eq!(pick(&r, &hints, &[]).await, "sub-a");
    }

    // The ordered chain keeps its meaning: the first eligible target, whatever the tier
    // hints or the session pin say, and the generic pin override stays off for it.
    // `subscription_first` also keeps it off (it weighs the pin itself); balanced
    // strategies keep it on.
    #[tokio::test]
    async fn fallback_chain_ignores_tiers_and_pins() {
        let targets = ["claude-api", "sub-a", "sub-b"];
        let mut hints = tiers(&["sub-a", "sub-b"], &["claude-api"]);
        hints.session_pin = Some(id("sub-b"));

        let chain = route(&router(StrategyKind::FallbackChain, &targets), &hints, &[])
            .await
            .unwrap();
        assert_eq!(chain.connection_id.0, "claude-api");
        assert!(!chain.session_affinity);

        let tiered = route(
            &router(StrategyKind::SubscriptionFirst, &targets),
            &hints,
            &[],
        )
        .await
        .unwrap();
        assert_eq!(tiered.connection_id.0, "sub-b");
        assert!(!tiered.session_affinity);

        let balanced = route(&router(StrategyKind::RoundRobin, &targets), &hints, &[])
            .await
            .unwrap();
        assert!(balanced.session_affinity);
    }

    fn tags(tags: &[&str]) -> Vec<String> {
        tags.iter().map(|t| (*t).to_owned()).collect()
    }

    // Plausible wrong impl: credentials alone decide, so the operator cannot move a
    // connection; or a subscription login on an API-key account is believed.
    #[test]
    fn an_explicit_tag_beats_what_the_credentials_imply() {
        assert_eq!(Tier::derive(&tags(&["api"]), true), Tier::Api);
        assert_eq!(
            Tier::derive(&tags(&[" Subscription "]), false),
            Tier::Subscription
        );
        assert_eq!(Tier::derive(&tags(&["primary"]), true), Tier::Subscription);
        assert_eq!(Tier::derive(&tags(&["primary"]), false), Tier::Api);
        assert_eq!(
            Tier::derive(&[], false),
            Tier::Api,
            "metered unless a login says otherwise"
        );
    }

    // Both tags is ambiguous; the safe reading never spends the paid API first.
    #[test]
    fn contradictory_tags_resolve_to_the_tier_spent_last() {
        assert_eq!(
            Tier::derive(&tags(&["subscription", "api"]), true),
            Tier::Api
        );
    }
}
