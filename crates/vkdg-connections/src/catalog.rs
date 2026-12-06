use std::collections::HashMap;
use std::sync::Arc;

use tokio::sync::RwLock;
use vkdg_core::{CapabilitySet, ConnectionId};

use super::connection::{Connection, ConnectionConfig};
use super::spend::{now_ms, SpendTracker, SPEND_CAP};

pub struct ConnectionCatalog {
    /// Replaced on config reload. Each `Connection` keeps its identity (and its
    /// in-flight counter and health) across reloads while its config changes.
    connections: parking_lot::RwLock<HashMap<ConnectionId, Arc<RwLock<Connection>>>>,
    /// What each connection has spent lately and the caps it must stay under.
    /// Kept here, not on a `Connection`: spend outlives a connection that is
    /// removed and added back under the same id, and a reload never resets it.
    /// The selection methods below read it, so a capped connection is never
    /// offered; the pipeline feeds it and the admin API shows it.
    spend: Arc<SpendTracker>,
}

impl ConnectionCatalog {
    pub fn new(configs: Vec<ConnectionConfig>) -> Self {
        let connections = configs
            .into_iter()
            .map(|cfg| {
                let id = cfg.id.clone();
                (id, Arc::new(RwLock::new(Connection::new(cfg))))
            })
            .collect();
        Self {
            connections: parking_lot::RwLock::new(connections),
            spend: Arc::new(SpendTracker::default()),
        }
    }

    /// Spend and caps of the connections in this catalog.
    pub fn spend(&self) -> &Arc<SpendTracker> {
        &self.spend
    }

    /// Connections at their spend cap now; empty while no cap is configured.
    fn capped_ids(&self) -> Vec<ConnectionId> {
        self.spend
            .capped(now_ms())
            .into_iter()
            .map(|(id, _)| id)
            .collect()
    }

    /// Apply the connections of a new, validated config snapshot.
    ///
    /// A connection whose id survives keeps its `Connection` (in-flight counter,
    /// health state) and takes the new config. New ids start fresh; removed ids
    /// leave the catalog, and requests already holding a guard on them finish
    /// normally because the guard owns its counter.
    pub async fn apply(&self, configs: Vec<ConnectionConfig>) {
        let current = self.connections.read().clone();
        let mut next = HashMap::with_capacity(configs.len());
        for cfg in configs {
            let id = cfg.id.clone();
            let conn = match current.get(&id) {
                Some(existing) => {
                    existing.write().await.config = cfg;
                    Arc::clone(existing)
                }
                None => Arc::new(RwLock::new(Connection::new(cfg))),
            };
            next.insert(id, conn);
        }
        *self.connections.write() = next;
    }

    pub fn get(&self, id: &ConnectionId) -> Option<Arc<RwLock<Connection>>> {
        self.connections.read().get(id).cloned()
    }

    /// Connections that are Healthy, have capacity, serve `model` and are under their
    /// spend cap.
    /// Runs synchronous reads; callers on an async runtime should use
    /// `blocking_read` only when the lock is uncontended (catalog mutations
    /// are rare configuration events, not hot-path writes).
    pub fn eligible(&self, model: &str, exclude: &[ConnectionId]) -> Vec<ConnectionId> {
        let capped = self.capped_ids();
        self.connections
            .read()
            .iter()
            .filter_map(|(id, arc)| {
                if exclude.contains(id) || capped.contains(id) {
                    return None;
                }
                // `try_read` — if the lock is held by a writer we skip rather
                // than block the caller; the writer is a state-transition event
                // and the connection will appear in the next routing attempt.
                let conn = arc.try_read().ok()?;
                if conn.state.is_healthy() && conn.has_capacity() && conn.serves_model(model) {
                    Some(id.clone())
                } else {
                    None
                }
            })
            .collect()
    }

    /// Like `eligible`, but also filters out connections whose declared
    /// `capabilities` do not cover every capability in `required`.
    ///
    /// A connection with an empty `capabilities` set is treated as supporting
    /// *nothing* explicitly — it will be excluded if `required` is non-empty.
    /// This ensures fail-closed behaviour: capability mismatch is never silent.
    pub fn eligible_for_operation(
        &self,
        model: &str,
        exclude: &[ConnectionId],
        required: &CapabilitySet,
    ) -> Vec<ConnectionId> {
        let capped = self.capped_ids();
        self.connections
            .read()
            .iter()
            .filter_map(|(id, arc)| {
                if exclude.contains(id) || capped.contains(id) {
                    return None;
                }
                let conn = arc.try_read().ok()?;
                if !conn.state.is_healthy() || !conn.has_capacity() || !conn.serves_model(model) {
                    return None;
                }
                // Every required capability must be present.
                // An empty required set means no filtering — all healthy connections pass.
                for cap in &required.0 {
                    if !conn.config.capabilities.contains(cap) {
                        return None;
                    }
                }
                Some(id.clone())
            })
            .collect()
    }

    /// Connections whose declared `models` do not cover `model`.
    ///
    /// A route names its targets by id, so its `match_models` glob says nothing
    /// about what each target actually serves. Without this the pipeline lets a
    /// strategy pick a connection outside its catalogue and the upstream answers
    /// an opaque 400. Health and capacity are deliberately not considered here:
    /// those are transient and owned by the rate-limit filter, while a missing
    /// model is a static property of the configuration.
    pub fn not_serving_model(&self, model: &str) -> Vec<ConnectionId> {
        self.connections
            .read()
            .iter()
            .filter_map(|(id, arc)| {
                let conn = arc.try_read().ok()?;
                (!conn.serves_model(model)).then(|| id.clone())
            })
            .collect()
    }

    /// True when this catalog holds connections and none of them lists `model` in its
    /// `models`: the gateway does not know the model, as opposed to knowing it and having
    /// no room for it now.
    ///
    /// Configuration only. Health, cooldown, load and spend caps are the reasons a known
    /// model is unavailable for a while (see [`ConnectionCatalog::unroutable`]) and never
    /// make it unserved. Names match as routing matches them (glob patterns, versions
    /// compared in their dash form), so a model that routing would hand to a connection is
    /// never reported here, whichever route or combo got it that far.
    ///
    /// An empty catalog is not an unserved model: with no connection at all every request
    /// fails the same way, which is an outage and is reported as one. A connection whose
    /// lock a writer holds counts as serving, as in [`ConnectionCatalog::not_serving_model`]:
    /// a missed read must not turn a known model into one that clients, told it does not
    /// exist, will not retry.
    pub fn is_model_unserved(&self, model: &str) -> bool {
        let connections = self.connections.read();
        !connections.is_empty()
            && !connections
                .values()
                .any(|arc| arc.try_read().map_or(true, |conn| conn.serves_model(model)))
    }

    /// Connections that cannot take this request right now, each with the reason.
    ///
    /// Four independent causes, and the caller needs them separated in the
    /// decision record: the model is outside the connection's catalogue (static),
    /// the connection is unhealthy or in cooldown, it is already at
    /// `max_concurrent` (both transient), or it has reached its spend cap
    /// (until old spend leaves its window). Routing by route alone ignores all
    /// four, so a strategy can pick a target that then fails to reserve, or one
    /// that must not be spent on: the request dies as "no eligible connection"
    /// instead of trying a sibling.
    pub fn unroutable(&self, model: &str) -> Vec<(ConnectionId, &'static str)> {
        let capped = self.capped_ids();
        self.connections
            .read()
            .iter()
            .filter_map(|(id, arc)| {
                let conn = arc.try_read().ok()?;
                if !conn.serves_model(model) {
                    return Some((id.clone(), "model_not_served"));
                }
                if !conn.state.is_healthy() {
                    return Some((id.clone(), "unhealthy"));
                }
                if !conn.has_capacity() {
                    return Some((id.clone(), "at_capacity"));
                }
                if capped.contains(id) {
                    return Some((id.clone(), SPEND_CAP));
                }
                None
            })
            .collect()
    }

    /// Seconds until the first connection serving `model` leaves cooldown or an
    /// open circuit, when at least one is in that state. `None` when none is.
    /// Lets the pipeline answer "everything is cooling down" with a `429` and
    /// a `retry-after` instead of "no eligible connection".
    pub fn secs_until_cooldown_ends(&self, model: &str) -> Option<u32> {
        use super::connection::ConnectionState as S;
        let now = chrono::Utc::now();
        self.connections
            .read()
            .values()
            .filter_map(|arc| {
                let conn = arc.try_read().ok()?;
                if !conn.serves_model(model) {
                    return None;
                }
                match &conn.state {
                    S::Cooldown { until, .. } | S::CircuitOpen { until } if *until > now => {
                        Some(*until)
                    }
                    _ => None,
                }
            })
            .min()
            .map(|until| {
                // Round up so a client that waits exactly this long is past it.
                u32::try_from((until - now).num_seconds().max(0) + 1).unwrap_or(u32::MAX)
            })
    }

    /// Returns all connection IDs in this catalog.
    /// Used by the pipeline to populate `RoutingHints` for all known connections.
    pub fn connection_ids(&self) -> Vec<ConnectionId> {
        self.connections.read().keys().cloned().collect()
    }

    /// Requests currently in flight per connection. A connection whose lock is
    /// held by a writer is skipped (reads as 0), like in `eligible`.
    pub fn in_flight(&self) -> HashMap<ConnectionId, u32> {
        self.connections
            .read()
            .iter()
            .filter_map(|(id, arc)| Some((id.clone(), arc.try_read().ok()?.active_requests())))
            .collect()
    }

    /// `f` applied to the config of every connection, keyed by id.
    ///
    /// Waits for a writer instead of skipping the connection: a connection missing
    /// from the result reads as "unknown" to the caller, which for routing means the
    /// wrong tier. Nothing is held across an await except one connection's lock.
    pub async fn map_configs<T: Send>(
        &self,
        f: impl Fn(&ConnectionConfig) -> T + Send + Sync,
    ) -> HashMap<ConnectionId, T> {
        let all: Vec<(ConnectionId, Arc<RwLock<Connection>>)> = self
            .connections
            .read()
            .iter()
            .map(|(id, conn)| (id.clone(), Arc::clone(conn)))
            .collect();
        let mut out = HashMap::with_capacity(all.len());
        for (id, conn) in all {
            out.insert(id, f(&conn.read().await.config));
        }
        out
    }

    /// Explicitly resets cooldown and restores a connection to `Healthy`.
    /// Returns `true` if the connection was found and reset, `false` otherwise.
    pub fn reset_cooldown(&self, id: &ConnectionId) -> bool {
        if let Some(conn_arc) = self.connections.read().get(id) {
            if let Ok(mut conn) = conn_arc.try_write() {
                conn.reset_cooldown();
                return true;
            }
        }
        false
    }
}

#[cfg(test)]
mod reload_tests {
    use super::*;
    use crate::connection::{AuthKind, ProviderKind};

    fn cfg(id: &str, models: &[&str], max: u32) -> ConnectionConfig {
        ConnectionConfig {
            id: ConnectionId(id.into()),
            provider: ProviderKind::Custom {
                base_url: "http://localhost".into(),
            },
            auth: AuthKind::ApiKey {
                env_var: "UNUSED".into(),
            },
            models: models.iter().map(|m| (*m).to_owned()).collect(),
            max_concurrent: max,
            weight: 1,
            tags: vec![],
            endpoint: None,
            capabilities: CapabilitySet::default(),
        }
    }

    // Plausible wrong impl: reload rebuilds connections, so an in-flight request's
    // guard decrements an orphaned counter and max_concurrent is exceeded.
    #[tokio::test]
    async fn reload_keeps_in_flight_count_and_applies_new_config() {
        let catalog = ConnectionCatalog::new(vec![cfg("a", &["foo-*"], 1)]);
        let guard = catalog
            .get(&ConnectionId("a".into()))
            .unwrap()
            .read()
            .await
            .acquire();
        assert!(guard.is_some());
        assert!(catalog.eligible("foo-1", &[]).is_empty(), "at capacity");

        catalog.apply(vec![cfg("a", &["bar-*"], 1)]).await;
        assert!(
            catalog.eligible("bar-1", &[]).is_empty(),
            "still at capacity after reload"
        );
        drop(guard);
        assert_eq!(
            catalog.eligible("bar-1", &[]),
            vec![ConnectionId("a".into())]
        );
        assert!(
            catalog.eligible("foo-1", &[]).is_empty(),
            "old model list gone"
        );
    }

    #[tokio::test]
    async fn reload_adds_and_removes_connections() {
        let catalog = ConnectionCatalog::new(vec![cfg("a", &["*"], 4)]);
        catalog.apply(vec![cfg("b", &["*"], 4)]).await;
        assert_eq!(catalog.connection_ids(), vec![ConnectionId("b".into())]);
        assert!(catalog.get(&ConnectionId("a".into())).is_none());
    }

    // Plausible wrong impl: routing trusts only the route's `match_models` and
    // never checks the connection's own catalogue, so a round-robin route whose
    // targets have different catalogues sends every other request to a
    // connection that cannot serve the model. Observed in production as
    // alternating 200 / 400 INVALID_MODEL_ID on a two-target Kiro route.
    #[tokio::test]
    async fn connections_that_do_not_serve_the_model_are_reported() {
        let catalog = ConnectionCatalog::new(vec![
            cfg("full", &["claude-*", "glm-*"], 4),
            cfg("limited", &["claude-sonnet-4.5"], 4),
        ]);

        assert_eq!(
            catalog.not_serving_model("glm-5"),
            vec![ConnectionId("limited".into())],
            "only the connection without the model is reported"
        );
        assert!(
            catalog.not_serving_model("claude-sonnet-4.5").is_empty(),
            "a model both serve excludes nobody"
        );
        // A connection at capacity or in cooldown is still *able* to serve the
        // model: that is the rate-limit filter's job, not this one. Reporting it
        // here would permanently exclude a healthy target.
        let guard = catalog
            .get(&ConnectionId("full".into()))
            .unwrap()
            .read()
            .await
            .acquire();
        assert!(guard.is_some());
        assert!(
            !catalog
                .not_serving_model("glm-5")
                .contains(&ConnectionId("full".into())),
            "capacity is not a catalogue decision"
        );
    }

    // Plausible wrong impl: filtering candidates by model only. A route target
    // already at `max_concurrent` is then still picked, fails to reserve, and
    // the request dies as "no eligible connection" without trying the sibling
    // that was free — observed in production as 502s under 12 concurrent
    // requests across three Kiro connections.
    #[tokio::test]
    async fn a_target_without_a_free_slot_is_reported_with_its_reason() {
        let catalog = ConnectionCatalog::new(vec![
            cfg("busy", &["claude-*"], 1),
            cfg("free", &["claude-*"], 1),
            cfg("other-model", &["glm-*"], 1),
        ]);
        let guard = catalog
            .get(&ConnectionId("busy".into()))
            .unwrap()
            .read()
            .await
            .acquire();
        assert!(guard.is_some(), "the only slot is taken");

        let out: std::collections::HashMap<_, _> = catalog
            .unroutable("claude-sonnet-5")
            .into_iter()
            .map(|(id, reason)| (id.0, reason))
            .collect();

        assert_eq!(out.get("busy").copied(), Some("at_capacity"));
        assert_eq!(out.get("other-model").copied(), Some("model_not_served"));
        assert!(
            !out.contains_key("free"),
            "the free target must stay routable: {out:?}"
        );

        drop(guard);
        assert!(
            !catalog
                .unroutable("claude-sonnet-5")
                .iter()
                .any(|(id, _)| id.0 == "busy"),
            "releasing the slot makes it routable again"
        );
    }

    async fn cool(catalog: &ConnectionCatalog, id: &str, status: u16, retry_after: Option<u32>) {
        catalog
            .get(&ConnectionId(id.into()))
            .unwrap()
            .write()
            .await
            .record_upstream_error(status, retry_after);
    }

    fn sorted(mut ids: Vec<ConnectionId>) -> Vec<String> {
        ids.sort_by(|a, b| a.0.cmp(&b.0));
        ids.into_iter().map(|id| id.0).collect()
    }

    // Plausible wrong impl: a connection that hit a long upstream limit rejoins
    // after the 300 s backoff ceiling, or one connection's limit takes its sibling
    // out too. Acceptance: Kiro (dotted ids) and Claude Code (dashed ids) serve the
    // same request; whichever one is limited leaves the candidate set for the
    // advertised retry-after and the other keeps serving, in both directions.
    #[tokio::test]
    async fn a_limited_connection_leaves_for_its_retry_after_and_the_other_takes_over() {
        let catalog = ConnectionCatalog::new(vec![
            cfg("kiro", &["claude-sonnet-4.6"], 4),
            cfg("claude-code", &["claude-*"], 4),
        ]);
        // The client spells the model the Anthropic way; Kiro lists it with a dot.
        let model = "claude-sonnet-4-6";
        assert_eq!(
            sorted(catalog.eligible(model, &[])),
            ["claude-code", "kiro"],
            "both serve the model while healthy"
        );

        cool(&catalog, "claude-code", 429, Some(18_000)).await;
        assert_eq!(sorted(catalog.eligible(model, &[])), ["kiro"]);
        assert_eq!(
            sorted(catalog.eligible_for_operation(model, &[], &CapabilitySet::default())),
            ["kiro"]
        );
        let unroutable: Vec<_> = catalog
            .unroutable(model)
            .into_iter()
            .map(|(id, reason)| (id.0, reason))
            .collect();
        assert_eq!(unroutable, [("claude-code".to_owned(), "unhealthy")]);
        assert!(
            catalog
                .get(&ConnectionId("kiro".into()))
                .unwrap()
                .read()
                .await
                .state
                .is_healthy(),
            "invariant 6: a 429 on one connection leaves the other untouched"
        );
        // A request retried a few minutes later still finds it cooling: the
        // 300 s backoff ceiling must not apply to an advertised 5 h reset.
        let secs = catalog.secs_until_cooldown_ends(model).unwrap();
        assert!(
            (17_999..=18_001).contains(&secs),
            "client is told to wait for the real reset, got {secs}"
        );

        // The other direction: Kiro limited, Claude Code recovered.
        catalog
            .get(&ConnectionId("claude-code".into()))
            .unwrap()
            .write()
            .await
            .state = crate::connection::ConnectionState::Healthy;
        cool(&catalog, "kiro", 429, Some(18_000)).await;
        assert_eq!(sorted(catalog.eligible(model, &[])), ["claude-code"]);
        assert_eq!(
            sorted(catalog.eligible("claude-sonnet-4.6", &[])),
            ["claude-code"],
            "the dotted spelling reaches the same set"
        );

        // Both limited: nothing is eligible, and the wait is the shortest reset.
        cool(&catalog, "claude-code", 429, Some(600)).await;
        assert_eq!(catalog.eligible(model, &[]).len(), 0);
        let secs = catalog.secs_until_cooldown_ends(model).unwrap();
        assert!(
            (600..=602).contains(&secs),
            "shortest reset wins, got {secs}"
        );
    }

    // Plausible wrong impl: dot/dash comparison added to `eligible` only, leaving
    // the other model-eligibility readers on raw strings. The pipeline would then
    // filter a Kiro target as `model_not_served` for a dashed request.
    #[tokio::test]
    async fn every_model_reader_treats_dots_and_dashes_alike() {
        let catalog = ConnectionCatalog::new(vec![cfg("kiro", &["claude-sonnet-4.6"], 4)]);
        let id = ConnectionId("kiro".into());

        assert_eq!(
            catalog.eligible("claude-sonnet-4-6", &[]),
            std::slice::from_ref(&id)
        );
        assert_eq!(
            catalog.eligible_for_operation("claude-sonnet-4-6", &[], &CapabilitySet::default()),
            std::slice::from_ref(&id)
        );
        assert_eq!(catalog.not_serving_model("claude-sonnet-4-6").len(), 0);
        assert_eq!(catalog.unroutable("claude-sonnet-4-6").len(), 0);
        assert!(!catalog.is_model_unserved("claude-sonnet-4-6"));

        cool(&catalog, "kiro", 429, Some(60)).await;
        assert!(
            catalog
                .secs_until_cooldown_ends("claude-sonnet-4-6")
                .is_some(),
            "a cooling connection serving the model (by dot/dash) is counted"
        );
        assert!(
            !catalog.is_model_unserved("claude-sonnet-4-6"),
            "cooling is not a catalogue decision"
        );

        // And a different version is still not served.
        assert_eq!(catalog.not_serving_model("claude-sonnet-4-5"), [id]);
        assert!(catalog
            .secs_until_cooldown_ends("claude-sonnet-4-5")
            .is_none());
        assert!(catalog.is_model_unserved("claude-sonnet-4-5"));
    }

    // Plausible wrong impl: snapshot reports configured capacity or a stale
    // count instead of live guards, so P2C would balance on fiction.
    #[tokio::test]
    async fn in_flight_tracks_live_guards() {
        let catalog = ConnectionCatalog::new(vec![cfg("a", &["m"], 4), cfg("b", &["m"], 4)]);
        let a = ConnectionId("a".into());
        let b = ConnectionId("b".into());
        let conn_a = catalog.get(&a).unwrap();
        let g1 = conn_a.read().await.acquire().unwrap();
        let g2 = conn_a.read().await.acquire().unwrap();
        let snap = catalog.in_flight();
        assert_eq!((snap[&a], snap[&b]), (2, 0));
        drop((g1, g2));
        assert_eq!(catalog.in_flight()[&a], 0);
    }

    // Plausible wrong impl: the same `try_read` skip the other snapshots use. A
    // connection being cooled at that instant would vanish from the map and be
    // classified as unknown for that one request.
    #[tokio::test]
    async fn map_configs_waits_for_a_writer_instead_of_skipping() {
        let catalog = ConnectionCatalog::new(vec![cfg("a", &["m"], 4), cfg("b", &["m"], 4)]);
        let writer = catalog.get(&ConnectionId("a".into())).unwrap();
        let held = writer.write().await;

        let all = catalog.map_configs(|c| c.models.len());
        tokio::pin!(all);
        assert!(
            futures::poll!(all.as_mut()).is_pending(),
            "must wait for the writer, not skip the connection"
        );
        drop(held);
        let all = all.await;
        assert_eq!(all.len(), 2);
        assert_eq!(all[&ConnectionId("a".into())], 1);
    }

    // Plausible wrong impl: "unserved" read off the connections' health or load, so a rate
    // limit turns into a "does not exist" that clients never retry; or off the first
    // connection only; or a wildcard read as a literal; or an answer fixed at startup.
    #[tokio::test]
    async fn a_model_is_unserved_only_when_no_connection_lists_it() {
        let catalog = ConnectionCatalog::new(vec![
            cfg("claude", &["claude-*"], 1),
            cfg("fixed", &["glm-5", "o?-mini"], 1),
        ]);
        for served in ["claude-sonnet-5", "glm-5", "o3-mini"] {
            assert!(!catalog.is_model_unserved(served), "{served}");
        }
        for unserved in ["qwen3-coder", "glm-5.1", "o33-mini", "claude", ""] {
            assert!(catalog.is_model_unserved(unserved), "{unserved:?}");
        }

        // Cooling, unhealthy and full connections still list their models.
        cool(&catalog, "claude", 429, Some(600)).await;
        catalog
            .get(&ConnectionId("fixed".into()))
            .unwrap()
            .write()
            .await
            .state = crate::connection::ConnectionState::Degraded {
            since: chrono::Utc::now(),
        };
        let full = catalog
            .get(&ConnectionId("claude".into()))
            .unwrap()
            .read()
            .await
            .acquire();
        assert!(full.is_some(), "the only slot is taken");
        for served in ["claude-sonnet-5", "glm-5", "o3-mini"] {
            assert!(
                !catalog.is_model_unserved(served),
                "{served} is only unavailable"
            );
        }
        assert!(catalog.is_model_unserved("qwen3-coder"));

        // A reload is seen by the next request.
        catalog.apply(vec![cfg("claude", &["qwen*"], 1)]).await;
        assert!(!catalog.is_model_unserved("qwen3-coder"));
        assert!(catalog.is_model_unserved("claude-sonnet-5"));
    }

    // Plausible wrong impl: a connection whose lock a writer holds at the moment of the read
    // is skipped like one that does not list the model, so a known model is answered "does
    // not exist" (404, never retried) while one of its accounts is being cooled; or an empty
    // catalog (an outage, 502) is answered as an unknown model.
    #[tokio::test]
    async fn a_missed_read_or_an_empty_catalog_never_makes_a_model_unserved() {
        let catalog = ConnectionCatalog::new(vec![cfg("a", &["claude-*"], 4)]);
        let writer = catalog.get(&ConnectionId("a".into())).unwrap();
        let held = writer.write().await;
        assert!(
            !catalog.is_model_unserved("claude-sonnet-5"),
            "the writer may be cooling the very connection that serves it"
        );
        drop(held);
        assert!(catalog.is_model_unserved("qwen3-coder"), "readable again");

        assert!(
            !ConnectionCatalog::new(vec![]).is_model_unserved("claude-sonnet-5"),
            "nothing configured is an outage, not a missing model"
        );
    }
}
