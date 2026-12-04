use crate::{
    error::{AdminError, AdminErrorResponse},
    handlers::{
        response as resp,
        session::get_session,
        spend::{check_limits, spend_view, SpendLimitView, SpendTotalView},
    },
    router::AdminState,
};
use axum::{
    extract::{Path, State},
    response::{IntoResponse, Response},
    Json,
};
use http::{HeaderMap, StatusCode};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use vkdg_config::schema::{AuthDef, ConnectionDef, SpendLimitDef};
use vkdg_routing::Tier;

#[derive(Serialize)]
pub struct ConnectionSummary {
    id: String,
    provider: String,
    /// `healthy`, `degraded`, `circuit_open`, `cooldown`; `unknown` when the
    /// data plane is not running (no catalog).
    status: &'static str,
    model_count: usize,
    /// Model patterns this connection serves (`claude-*`, exact ids).
    models: Vec<String>,
    weight: u32,
    /// `subscription` or `api`: the tier `subscription_first` routes spend this connection
    /// in. Its `subscription` / `api` tag, else `subscription` for a login account on a
    /// provider with an OAuth login, else `api`.
    tier: Tier,
    active_requests: u32,
    max_concurrent: u32,
    /// Set while the connection is cooling down or its circuit is open.
    #[serde(skip_serializing_if = "Option::is_none")]
    cooldown_until: Option<String>,
    /// The provider account backing this connection, when it authenticates via
    /// a persisted account (`AuthKind::Account`). Omitted for API-key/OAuth2.
    #[serde(skip_serializing_if = "Option::is_none")]
    account_id: Option<String>,
    /// Local source address the backing account's traffic leaves from (`outbound_ip`). Omitted
    /// when the connection has no account or the account uses the default route.
    #[serde(skip_serializing_if = "Option::is_none")]
    outbound_ip: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    failure_count: Option<u32>,
    /// The connection's `spend_limits` and where each stands, shortest period
    /// first: `per`, `limit_usd`, `spent_usd`, `remaining_usd`, `capped` and
    /// `resets_in_secs` (`null` while under the limit, and always for `total`, which
    /// never frees by itself), plus `since_ms` on `total`. Empty for a connection
    /// without limits. Spend is the gateway's own count at list price; unpriced
    /// models count as 0.
    spend_limits: Vec<SpendLimitView>,
    /// The running `total` counter, when the connection has one: it keeps counting
    /// after its `total` limit is removed, until it is reset. Omitted otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    spend_total: Option<SpendTotalView>,
}

#[derive(Serialize)]
pub struct ConnectionList {
    items: Vec<ConnectionSummary>,
    total: usize,
}

/// The source address assigned to the account behind a connection, as stored.
fn account_outbound_ip(state: &AdminState, account_id: &str) -> Option<String> {
    let logins = state.logins.as_ref()?;
    let account = logins.store.get(account_id).ok().flatten()?;
    account
        .extra
        .get(vkdg_connections::OUTBOUND_IP_KEY)
        .cloned()
}

/// The tier of a connection with these `tags`, credential kind and provider: the rule the
/// data plane applies (`Tier::derive`), so the console shows what routing does.
fn tier_for(state: &AdminState, tags: &[String], account_backed: bool, provider: &str) -> Tier {
    let subscription_login = account_backed
        && state
            .logins
            .as_ref()
            .and_then(|svc| svc.registry.get(provider))
            .is_some_and(|adapter| adapter.oauth().is_some());
    Tier::derive(tags, subscription_login)
}

/// Where a connection of `tier` joins an ordered `fallback_chain`: a subscription goes after
/// the last subscription already in the chain (at the front when there is none), so it is
/// tried before the paid API; any other connection goes last, as before.
fn chain_insert_index(targets: &[String], tier: Tier, tier_of: impl Fn(&str) -> Tier) -> usize {
    match tier {
        Tier::Subscription => targets
            .iter()
            .position(|target| tier_of(target) == Tier::Api)
            .unwrap_or(targets.len()),
        Tier::Api => targets.len(),
    }
}

/// Summary with live state from the data plane's catalog when it has this id.
pub async fn summarize(
    state: &AdminState,
    conn: &vkdg_connections::ConnectionConfig,
) -> ConnectionSummary {
    use vkdg_connections::ConnectionState as S;
    let account_id = match &conn.auth {
        vkdg_connections::AuthKind::Account { account_id } => Some(account_id.clone()),
        _ => None,
    };
    let outbound_ip = account_id
        .as_deref()
        .and_then(|id| account_outbound_ip(state, id));
    let spend = spend_view(state, &conn.id);
    let mut summary = ConnectionSummary {
        id: conn.id.0.clone(),
        provider: conn.provider.as_str().to_string(),
        status: "unknown",
        model_count: conn.models.len(),
        models: conn.models.clone(),
        weight: conn.weight,
        tier: tier_for(
            state,
            &conn.tags,
            account_id.is_some(),
            conn.provider.adapter_id(),
        ),
        active_requests: 0,
        max_concurrent: conn.max_concurrent,
        cooldown_until: None,
        account_id,
        outbound_ip,
        failure_count: None,
        spend_limits: spend.limits,
        spend_total: spend.total,
    };
    let Some(live) = state.catalog.as_ref().and_then(|c| c.get(&conn.id)) else {
        return summary;
    };
    let live = live.read().await;
    summary.active_requests = live.active_requests();
    summary.status = match &live.state {
        S::Healthy => "healthy",
        S::Degraded { .. } => "degraded",
        S::CircuitOpen { until } => {
            summary.cooldown_until = Some(until.to_rfc3339());
            "circuit_open"
        }
        S::Cooldown {
            until,
            failure_count,
        } => {
            summary.cooldown_until = Some(until.to_rfc3339());
            summary.failure_count = Some(*failure_count);
            "cooldown"
        }
    };
    summary
}

pub async fn list_connections(State(state): State<AdminState>, headers: HeaderMap) -> Response {
    if get_session(&state, &headers).is_none() {
        return resp::unauthorized();
    }
    let snapshot = state.config_rx.borrow().clone();
    let mut items = Vec::with_capacity(snapshot.connections.len());
    for conn in snapshot.connections.iter() {
        items.push(summarize(&state, conn).await);
    }
    let total = items.len();
    Json(ConnectionList { items, total }).into_response()
}

pub async fn get_connection(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if get_session(&state, &headers).is_none() {
        return resp::unauthorized();
    }
    let snapshot = state.config_rx.borrow().clone();
    match snapshot.connections.iter().find(|c| c.id.0 == id) {
        None => resp::not_found(&id),
        Some(c) => Json(summarize(&state, c).await).into_response(),
    }
}

pub async fn test_connection(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if get_session(&state, &headers).is_none() {
        return resp::unauthorized();
    }
    let Some(tester) = &state.connection_tester else {
        return AdminErrorResponse(
            StatusCode::SERVICE_UNAVAILABLE,
            AdminError::new(
                "no_pipeline",
                "connection testing needs a running data plane",
            ),
        )
        .into_response();
    };
    let result = tester(id).await;
    Json(result).into_response()
}

pub async fn reset_connection_cooldown(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if get_session(&state, &headers).is_none() {
        return resp::unauthorized();
    }
    let snapshot = state.config_rx.borrow().clone();
    let Some(c) = snapshot.connections.iter().find(|c| c.id.0 == id) else {
        return resp::not_found(&id);
    };
    if let Some(catalog) = &state.catalog {
        catalog.reset_cooldown(&c.id);
    }
    Json(summarize(&state, c).await).into_response()
}

// ── CRUD body types ────────────────────────────────────────────────────────────

#[derive(Deserialize)]
pub struct CreateConnectionBody {
    pub id: String,
    pub provider: String,
    pub base_url: Option<String>,
    pub endpoint: Option<String>,
    pub auth: AuthDef,
    pub models: Vec<String>,
    pub max_concurrent: Option<u32>,
    pub weight: Option<u32>,
    #[serde(default)]
    pub tags: Vec<String>,
    /// Spend limits: at most one per period (`hour`, `day`, `week`, `month`,
    /// `total`). Absent, a new connection has none and an update keeps the ones the
    /// connection has. Present, they replace those (`[]` removes them all).
    #[serde(default)]
    pub spend_limits: Option<Vec<SpendLimitDef>>,
}

impl CreateConnectionBody {
    /// `fallback` stands in when the body names no `spend_limits`: nothing for a
    /// new connection, and for an update the limits the connection already has.
    /// Dropping a limit because a client did not resend it would be silent and
    /// costly.
    fn into_def(self, id: String, fallback: Vec<SpendLimitDef>) -> ConnectionDef {
        ConnectionDef {
            id,
            provider: self.provider,
            base_url: self.base_url,
            endpoint: self.endpoint,
            auth: self.auth,
            models: self.models,
            max_concurrent: self.max_concurrent,
            weight: self.weight,
            tags: self.tags,
            spend_limits: self.spend_limits.unwrap_or(fallback),
        }
    }
}

/// Rebuild snapshot from store data, preserving limits/observe, and push.
pub fn rebuild_and_push(
    state: &AdminState,
) -> Result<Arc<vkdg_config::ConfigSnapshot>, AdminError> {
    let store = state
        .gateway_store
        .as_ref()
        .ok_or_else(|| AdminError::new("no_store", "gateway store not available"))?;
    let (conn_defs, route_defs) = store
        .load()
        .map_err(|e| AdminError::new("store_error", e.to_string()))?;
    let current = state.config_rx.borrow().clone();
    let mut gateway = (*current.gateway).clone();
    gateway.connections = conn_defs;
    gateway.routes = route_defs;
    let new_version = current.version + 1;
    let snap = vkdg_config::ConfigSnapshot::build(new_version, gateway)
        .map_err(|e| AdminError::new("config_invalid", e.to_string()))?;
    let snap = Arc::new(snap);
    if let Some(tx) = &state.config_tx {
        let _ = tx.send(snap.clone());
        // The data plane applies the snapshot a moment later. The limits are applied
        // here, before this call returns, so the next request already runs under them.
        if let Some(catalog) = &state.catalog {
            catalog
                .spend()
                .set_limits(snap.spend_limits.as_ref().clone());
        }
    }
    Ok(snap)
}

fn store_error(e: impl std::fmt::Display) -> AdminError {
    AdminError::new("store_error", e.to_string())
}

/// The connection that authenticates with `account_id`, whoever created it
/// (console, YAML seed, hand-edited store).
fn connection_for_account(conns: &[ConnectionDef], account_id: &str) -> Option<String> {
    conns
        .iter()
        .find(|c| matches!(&c.auth, AuthDef::Account { account } if account == account_id))
        .map(|c| c.id.clone())
}

/// Id of the connection serving `account_id`, if any.
pub fn connection_id_for_account(
    state: &AdminState,
    account_id: &str,
) -> Result<Option<String>, AdminError> {
    let Some(store) = &state.gateway_store else {
        return Ok(None);
    };
    let (conns, _) = store.load().map_err(store_error)?;
    Ok(connection_for_account(&conns, account_id))
}

/// Make sure `account_id` has a connection, creating one with the provider's
/// default model patterns when none exists, and push it to the live snapshot.
/// Returns the connection id, or `None` when the provider declares no default
/// models (it cannot serve requests yet, so a connection would only steal
/// traffic). An existing connection is never touched: a reconnect keeps the
/// operator's models, weight and limits.
///
/// A new connection is tagged `api` when its account is an API key (`auth_method`
/// = `api_key`), since the data plane sees only the connection and an API key on a
/// provider that also offers a login would otherwise read as a subscription. Any other
/// account is untagged: a login account on a provider with an OAuth login is a
/// subscription by itself.
///
/// When a new connection is created it is added to routing before the snapshot
/// is rebuilt, so traffic reaches it immediately:
/// - Every existing route whose `match_models` patterns overlap the new
///   connection's models (either side matches the other under glob) gets the
///   connection added to its targets: appended, except in a `fallback_chain`, which
///   is read front to back, where a subscription goes before the first API target.
///   Existing target order is preserved. Tiered routes
///   (`subscription_first`) ignore order, so the connection joins its tier by itself.
/// - If no route overlaps, a new route `<provider_id>-route` (with a numeric
///   suffix to avoid collisions) is created with `subscription_first` strategy,
///   `match_models` = the connection's models, and the single new target.
///
/// All route mutations happen before `rebuild_and_push`; on rebuild failure the
/// connection AND any route mutations are rolled back.
///
/// `spend_limits` are set on a connection this call creates; an existing one
/// keeps its own.
pub fn ensure_account_connection(
    state: &AdminState,
    provider: &dyn vkdg_provider_sdk::ProviderAdapter,
    account_id: &str,
    spend_limits: &[SpendLimitDef],
) -> Result<Option<String>, AdminError> {
    let Some(store) = &state.gateway_store else {
        return Ok(None);
    };
    let (conns, routes) = store.load().map_err(store_error)?;
    if let Some(existing) = connection_for_account(&conns, account_id) {
        return Ok(Some(existing));
    }
    let account = state
        .logins
        .as_ref()
        .map(|svc| svc.store.get(account_id))
        .transpose()
        .map_err(store_error)?
        .flatten();
    let models = account
        .as_ref()
        .and_then(|a| a.extra.get("account_models"))
        .map_or_else(
            || provider.default_models(),
            |s| {
                s.split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect()
            },
        );
    let base_url = account
        .as_ref()
        .and_then(|a| a.extra.get("account_base_url"))
        .cloned();
    if models.is_empty() {
        return Ok(None);
    }
    // An API key kept as an account is metered even on a provider that also offers a
    // login, and the data plane cannot see the account: the connection carries the tier.
    let api_key_account = account
        .as_ref()
        .and_then(|a| a.extra.get("auth_method"))
        .is_some_and(|method| method == "api_key");
    let tags: Vec<String> = if api_key_account {
        vec![Tier::Api.tag().to_owned()]
    } else {
        vec![]
    };
    let new_tier = Tier::derive(&tags, provider.oauth().is_some());
    // Account ids are unique, so their id is the natural connection id; fall
    // back to a suffix when the operator already used that name.
    let taken_conn = |id: &str| conns.iter().any(|c| c.id == id);
    let mut id = account_id.to_owned();
    let mut n = 1;
    while taken_conn(&id) {
        n += 1;
        id = format!("{account_id}-{n}");
    }
    store
        .upsert_connection(&ConnectionDef {
            id: id.clone(),
            provider: provider.id().to_owned(),
            base_url,
            endpoint: None,
            auth: AuthDef::Account {
                account: account_id.to_owned(),
            },
            models: models.clone(),
            max_concurrent: None,
            weight: None,
            tags,
            spend_limits: spend_limits.to_vec(),
        })
        .map_err(store_error)?;
    // --- Route wiring -------------------------------------------------------
    // Wire the new connection into routing so traffic reaches it immediately.
    // Overlap: a route's match_models and the connection's models overlap when
    // any route pattern matches any connection model (as a literal) OR any
    // connection model pattern matches any route pattern (as a literal). This
    // handles glob-vs-glob: `claude-*` vs `claude-*` correctly resolves as
    // overlapping because `claude-*` (pattern) matches `claude-*` (name).
    let overlaps = |route: &vkdg_config::schema::RouteDef| -> bool {
        // Route pattern matches any connection model treated as name
        models.iter().any(|m| vkdg_core::glob::matches_any(&route.match_models, m))
        // OR connection model pattern matches any route pattern treated as name
        || route.match_models.iter().any(|rp| vkdg_core::glob::matches_any(&models, rp))
    };
    // Original route defs for rollback (only those we modify).
    let mut rollback_routes: Vec<(String, Option<vkdg_config::schema::RouteDef>)> = Vec::new();
    let mut found_overlap = false;
    for mut route in routes.clone() {
        if overlaps(&route) {
            found_overlap = true;
            if !route.targets.contains(&id) {
                rollback_routes.push((route.id.clone(), Some(route.clone())));
                // A chain is read front to back, so a subscription joining it must not
                // land behind the paid API; every other strategy ignores order.
                let at = if route.strategy == "fallback_chain" {
                    chain_insert_index(&route.targets, new_tier, |target| {
                        conns
                            .iter()
                            .find(|c| c.id == target)
                            .map_or(Tier::Api, |def| {
                                tier_for(
                                    state,
                                    &def.tags,
                                    matches!(def.auth, AuthDef::Account { .. }),
                                    &def.provider,
                                )
                            })
                    })
                } else {
                    route.targets.len()
                };
                route.targets.insert(at, id.clone());
                store.upsert_route(&route).map_err(store_error)?;
            }
        }
    }
    if !found_overlap {
        // Create a new route for this connection.
        let provider_id = provider.id();
        let base_route_id = format!("{provider_id}-route");
        let taken_route = |rid: &str| routes.iter().any(|r| r.id == rid);
        let mut route_id = base_route_id.clone();
        let mut rn = 1;
        while taken_route(&route_id) {
            rn += 1;
            route_id = format!("{base_route_id}-{rn}");
        }
        rollback_routes.push((route_id.clone(), None));
        store
            .upsert_route(&vkdg_config::schema::RouteDef {
                id: route_id,
                match_models: models.clone(),
                strategy: "subscription_first".to_owned(),
                targets: vec![id.clone()],
                hooks: Default::default(),
            })
            .map_err(store_error)?;
    }
    if let Err(e) = rebuild_and_push(state) {
        // Roll back: remove the connection and undo route changes.
        let _ = store.delete_connection(&id);
        for (route_id, original) in rollback_routes {
            match original {
                Some(orig) => {
                    let _ = store.upsert_route(&orig);
                }
                None => {
                    let _ = store.delete_route(&route_id);
                }
            }
        }
        return Err(e);
    }
    Ok(Some(id))
}

/// Drop connection `id` from the store and from every route that named it; a
/// route left without targets goes too. A route naming a missing connection
/// makes the whole snapshot invalid, and every later console edit would fail.
pub fn remove_connection(store: &vkdg_config::GatewayStore, id: &str) -> Result<(), AdminError> {
    store.delete_connection(id).map_err(store_error)?;
    let (_, routes) = store.load().map_err(store_error)?;
    for mut route in routes
        .into_iter()
        .filter(|r| r.targets.iter().any(|t| t == id))
    {
        route.targets.retain(|t| t != id);
        if route.targets.is_empty() {
            store.delete_route(&route.id).map_err(store_error)?;
        } else {
            store.upsert_route(&route).map_err(store_error)?;
        }
    }
    Ok(())
}

/// Remove every connection that authenticates with `account_id` and push the
/// result to the live snapshot.
pub fn remove_account_connections(state: &AdminState, account_id: &str) -> Result<(), AdminError> {
    let Some(store) = &state.gateway_store else {
        return Ok(());
    };
    let (conns, _) = store.load().map_err(store_error)?;
    let ids: Vec<String> = conns
        .iter()
        .filter(|c| matches!(&c.auth, AuthDef::Account { account } if account == account_id))
        .map(|c| c.id.clone())
        .collect();
    if ids.is_empty() {
        return Ok(());
    }
    for id in &ids {
        remove_connection(store, id)?;
    }
    rebuild_and_push(state).map(|_| ())
}
/// Persist `def` to the store, rebuild the live snapshot, and return the
/// updated `ConnectionSummary`. `success_status` separates 201 (create) from
/// 200 (update/patch-replace).
async fn persist_connection(
    state: &AdminState,
    def: ConnectionDef,
    success_status: StatusCode,
) -> Response {
    let store = match resp::require_store(state) {
        Ok(s) => s,
        Err(r) => return r,
    };
    if let Err(e) = store.upsert_connection(&def) {
        return resp::store_error(e);
    }
    match rebuild_and_push(state) {
        Err(e) => resp::internal(e),
        Ok(snap) => {
            let conn = snap.connections.iter().find(|c| c.id.0 == def.id);
            match conn {
                None => AdminErrorResponse(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    AdminError::new("not_found", "connection missing after upsert"),
                )
                .into_response(),
                Some(c) => (success_status, Json(summarize(state, c).await)).into_response(),
            }
        }
    }
}

pub async fn create_connection(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Json(body): Json<CreateConnectionBody>,
) -> Response {
    if get_session(&state, &headers).is_none() {
        return resp::unauthorized();
    }
    if body.id.trim().is_empty() {
        return resp::validation("id must not be empty");
    }
    if body.models.is_empty() {
        return resp::validation("models must not be empty");
    }
    if let Some(Err(reason)) = body.spend_limits.as_deref().map(check_limits) {
        return resp::validation(&reason);
    }
    let id = body.id.clone();
    let def = body.into_def(id, Vec::new());
    persist_connection(&state, def, StatusCode::CREATED).await
}

pub async fn update_connection(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<CreateConnectionBody>,
) -> Response {
    if get_session(&state, &headers).is_none() {
        return resp::unauthorized();
    }
    if body.models.is_empty() {
        return resp::validation("models must not be empty");
    }
    if let Some(Err(reason)) = body.spend_limits.as_deref().map(check_limits) {
        return resp::validation(&reason);
    }
    // 404 if not in current snapshot; otherwise the connection keeps its spend limits
    // unless the body names new ones.
    let kept = {
        let snapshot = state.config_rx.borrow().clone();
        let Some(existing) = snapshot.gateway.connections.iter().find(|c| c.id == id) else {
            return resp::not_found(&id);
        };
        existing.spend_limits.clone()
    };
    let def = body.into_def(id, kept);
    persist_connection(&state, def, StatusCode::OK).await
}

/// Partial update from the console: only the fields it edits. Everything else
/// (auth, endpoint, `base_url`, tags) stays as stored, which a PUT would have to
/// resend and could silently drop.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PatchConnectionBody {
    models: Option<Vec<String>>,
    max_concurrent: Option<u32>,
    weight: Option<u32>,
}

pub async fn patch_connection(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<PatchConnectionBody>,
) -> Response {
    if get_session(&state, &headers).is_none() {
        return resp::unauthorized();
    }
    if body.models.is_none() && body.max_concurrent.is_none() && body.weight.is_none() {
        return resp::validation("nothing to change: send models, max_concurrent or weight");
    }
    if body.max_concurrent == Some(0) || body.weight == Some(0) {
        return resp::validation("max_concurrent and weight must be at least 1");
    }
    let models = body.models.map(|m| {
        m.into_iter()
            .map(|p| p.trim().to_owned())
            .filter(|p| !p.is_empty())
            .collect::<Vec<_>>()
    });
    if models.as_ref().is_some_and(Vec::is_empty) {
        return resp::validation("models must not be empty");
    }
    let store = match resp::require_store(&state) {
        Ok(s) => s,
        Err(r) => return r,
    };
    let (conns, _) = match store.load() {
        Ok(v) => v,
        Err(e) => return resp::store_error(e),
    };
    let Some(old) = conns.into_iter().find(|c| c.id == id) else {
        return resp::not_found(&id);
    };
    let mut def = old.clone();
    if let Some(models) = models {
        def.models = models;
    }
    if body.max_concurrent.is_some() {
        def.max_concurrent = body.max_concurrent;
    }
    if body.weight.is_some() {
        def.weight = body.weight;
    }
    if let Err(e) = store.upsert_connection(&def) {
        return resp::store_error(e);
    }
    match rebuild_and_push(&state) {
        Err(e) => {
            // Keep the stored def the snapshot accepted.
            let _ = store.upsert_connection(&old);
            AdminErrorResponse(StatusCode::UNPROCESSABLE_ENTITY, e).into_response()
        }
        Ok(snap) => match snap.connections.iter().find(|c| c.id.0 == id) {
            Some(c) => Json(summarize(&state, c).await).into_response(),
            None => resp::internal(AdminError::new(
                "not_found",
                "connection missing after update",
            )),
        },
    }
}

pub async fn delete_connection(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if get_session(&state, &headers).is_none() {
        return resp::unauthorized();
    }
    let store = match resp::require_store(&state) {
        Ok(s) => s,
        Err(r) => return r,
    };
    if let Err(e) = remove_connection(store, &id) {
        return resp::internal(e);
    }
    if let Err(e) = rebuild_and_push(&state) {
        return resp::internal(e);
    }
    StatusCode::NO_CONTENT.into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::State;
    use std::sync::Arc;
    use std::time::Instant;
    use tokio::sync::watch;
    use vkdg_config::ConfigSnapshot;

    fn make_state() -> AdminState {
        let snap = ConfigSnapshot::default_empty();
        let (_tx, rx) = watch::channel(Arc::new(snap));
        AdminState {
            sessions: crate::session::SessionStore::new("tok".into()),
            config_rx: rx,
            started_at: Arc::new(Instant::now()),
            key_store: Arc::new(vkdg_governance::VirtualKeyStore::in_memory().unwrap()),
            request_log: crate::handlers::requests::RequestLog::new(),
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

    #[tokio::test]
    async fn list_connections_without_session_returns_401() {
        let state = make_state();
        let resp = list_connections(State(state), HeaderMap::new()).await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn list_connections_returns_items() {
        use vkdg_config::{schema::AuthDef, ConfigSnapshot, ConnectionDef, GatewayConfig};

        let gateway_cfg = GatewayConfig {
            listen: "0.0.0.0:8080".into(),
            connections: vec![ConnectionDef {
                id: "test-conn".into(),
                provider: "anthropic".into(),
                auth: AuthDef::ApiKey {
                    env_var: "ANTHROPIC_API_KEY".into(),
                },
                models: vec!["claude-*".into()],
                max_concurrent: None,
                weight: None,
                base_url: None,
                tags: vec![],
                endpoint: None,
                spend_limits: vec![],
            }],
            routes: vec![],
            limits: None,
            observe: None,
            global_system_prompt: None,
            efficiency: Default::default(),
        };
        let snap = ConfigSnapshot::build(1, gateway_cfg).expect("build snapshot");
        let (_tx, rx) = watch::channel(Arc::new(snap));

        let sessions = crate::session::SessionStore::new("tok".into());
        let session = sessions.bootstrap_login().unwrap();
        let state = AdminState {
            sessions,
            config_rx: rx,
            started_at: Arc::new(Instant::now()),
            key_store: Arc::new(vkdg_governance::VirtualKeyStore::in_memory().unwrap()),
            request_log: crate::handlers::requests::RequestLog::new(),
            combos: None,
            reload_plugins: None,
            connection_tester: None,
            catalog: None,
            logins: None,
            gateway_store: None,
            config_tx: None,
            efficiency: None,
        };

        let mut headers = HeaderMap::new();
        let cookie_val = format!("vkdg_session={}", session.session_id);
        headers.insert(
            http::header::COOKIE,
            http::HeaderValue::from_str(&cookie_val).unwrap(),
        );

        let resp = list_connections(State(state), headers).await;
        assert_eq!(resp.status(), StatusCode::OK);

        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let list: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(list["total"], 1);
        assert_eq!(list["items"].as_array().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn reset_cooldown_clears_connection_cooldown_state() {
        use vkdg_config::{schema::AuthDef, ConfigSnapshot, ConnectionDef, GatewayConfig};
        use vkdg_connections::{
            AuthKind, ConnectionCatalog, ConnectionConfig, ConnectionState, ProviderKind,
        };
        use vkdg_core::ConnectionId;

        let conn_id = ConnectionId("test-conn".into());
        let conn_config = ConnectionConfig {
            id: conn_id.clone(),
            provider: ProviderKind::Anthropic,
            auth: AuthKind::ApiKey {
                env_var: "ANTHROPIC_API_KEY".into(),
            },
            models: vec!["claude-*".into()],
            max_concurrent: 10,
            weight: 1,
            tags: vec![],
            endpoint: None,
            capabilities: vkdg_core::CapabilitySet::default(),
        };
        let catalog = Arc::new(ConnectionCatalog::new(vec![conn_config]));
        {
            let conn_arc = catalog.get(&conn_id).unwrap();
            let mut conn = conn_arc.try_write().unwrap();
            conn.state = ConnectionState::Cooldown {
                until: chrono::Utc::now() + chrono::Duration::seconds(300),
                failure_count: 2,
            };
        }

        let gateway_cfg = GatewayConfig {
            listen: "0.0.0.0:8080".into(),
            connections: vec![ConnectionDef {
                id: "test-conn".into(),
                provider: "anthropic".into(),
                auth: AuthDef::ApiKey {
                    env_var: "ANTHROPIC_API_KEY".into(),
                },
                models: vec!["claude-*".into()],
                max_concurrent: None,
                weight: None,
                base_url: None,
                tags: vec![],
                endpoint: None,
                spend_limits: vec![],
            }],
            routes: vec![],
            limits: None,
            observe: None,
            global_system_prompt: None,
            efficiency: Default::default(),
        };
        let snap = ConfigSnapshot::build(1, gateway_cfg).expect("build snapshot");
        let (_tx, rx) = watch::channel(Arc::new(snap));

        let sessions = crate::session::SessionStore::new("tok".into());
        let session = sessions.bootstrap_login().unwrap();
        let state = AdminState {
            sessions,
            config_rx: rx,
            started_at: Arc::new(Instant::now()),
            key_store: Arc::new(vkdg_governance::VirtualKeyStore::in_memory().unwrap()),
            request_log: crate::handlers::requests::RequestLog::new(),
            combos: None,
            catalog: Some(catalog.clone()),
            logins: None,
            reload_plugins: None,
            connection_tester: None,
            gateway_store: None,
            config_tx: None,
            efficiency: None,
        };

        let mut headers = HeaderMap::new();
        let cookie = format!("vkdg_session={}", session.session_id);
        headers.insert(http::header::COOKIE, cookie.parse().unwrap());

        let resp =
            reset_connection_cooldown(State(state.clone()), headers, Path("test-conn".into()))
                .await;

        assert_eq!(resp.status(), StatusCode::OK);
        assert!(catalog
            .secs_until_cooldown_ends("claude-3-5-sonnet")
            .is_none());
    }

    #[tokio::test]
    async fn list_reports_account_id_for_account_auth_and_omits_it_otherwise() {
        use vkdg_config::{schema::AuthDef, ConfigSnapshot, ConnectionDef, GatewayConfig};

        let gateway_cfg = GatewayConfig {
            listen: "0.0.0.0:8080".into(),
            connections: vec![
                ConnectionDef {
                    id: "acct-conn".into(),
                    provider: "kiro".into(),
                    auth: AuthDef::Account {
                        account: "kiro-ab12cd34".into(),
                    },
                    models: vec!["*".into()],
                    max_concurrent: None,
                    weight: None,
                    base_url: None,
                    tags: vec![],
                    endpoint: None,
                    spend_limits: vec![],
                },
                ConnectionDef {
                    id: "key-conn".into(),
                    provider: "anthropic".into(),
                    auth: AuthDef::ApiKey {
                        env_var: "ANTHROPIC_API_KEY".into(),
                    },
                    models: vec!["claude-*".into()],
                    max_concurrent: None,
                    weight: None,
                    base_url: None,
                    tags: vec![],
                    endpoint: None,
                    spend_limits: vec![],
                },
            ],
            routes: vec![],
            limits: None,
            observe: None,
            global_system_prompt: None,
            efficiency: Default::default(),
        };
        let snap = ConfigSnapshot::build(1, gateway_cfg).expect("build snapshot");
        let (_tx, rx) = watch::channel(Arc::new(snap));

        let sessions = crate::session::SessionStore::new("tok".into());
        let session = sessions.bootstrap_login().unwrap();
        let state = AdminState {
            sessions,
            config_rx: rx,
            started_at: Arc::new(Instant::now()),
            key_store: Arc::new(vkdg_governance::VirtualKeyStore::in_memory().unwrap()),
            request_log: crate::handlers::requests::RequestLog::new(),
            combos: None,
            reload_plugins: None,
            connection_tester: None,
            catalog: None,
            logins: None,
            gateway_store: None,
            config_tx: None,
            efficiency: None,
        };

        let mut headers = HeaderMap::new();
        let cookie_val = format!("vkdg_session={}", session.session_id);
        headers.insert(
            http::header::COOKIE,
            http::HeaderValue::from_str(&cookie_val).unwrap(),
        );

        let resp = list_connections(State(state), headers).await;
        assert_eq!(resp.status(), StatusCode::OK);

        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let list: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let items = list["items"].as_array().unwrap();
        let acct = items.iter().find(|i| i["id"] == "acct-conn").unwrap();
        assert_eq!(acct["account_id"], "kiro-ab12cd34", "{acct}");
        let key = items.iter().find(|i| i["id"] == "key-conn").unwrap();
        assert!(
            key.get("account_id").is_none(),
            "api-key connection must not serialize account_id: {key}"
        );
    }

    // Refutes a connection list that hides where an account's traffic leaves from (the operator
    // could not verify an assignment from the connection view), or one that invents an address
    // for an unassigned account or for a connection that has no account at all.
    #[tokio::test]
    async fn list_reports_the_backing_accounts_outbound_ip() {
        use std::collections::HashMap;
        use vkdg_config::{schema::AuthDef, ConfigSnapshot, ConnectionDef, GatewayConfig};
        use vkdg_connections::{Account, AccountStore, TokenPair};

        let store = Arc::new(AccountStore::in_memory().unwrap());
        let mut account_ids = Vec::new();
        for address in [Some("172.30.226.2"), None] {
            let account = Account::from_token_pair(
                "kiro",
                "me",
                TokenPair {
                    access_token: "t".into(),
                    refresh_token: None,
                    expires_in_secs: None,
                    extra: HashMap::new(),
                },
            );
            store.upsert(&account).unwrap();
            if let Some(address) = address {
                store
                    .set_outbound_ip(&account.id, Some(address.parse().unwrap()))
                    .unwrap();
            }
            account_ids.push(account.id);
        }
        let def = |id: &str, auth: AuthDef| ConnectionDef {
            id: id.into(),
            provider: "kiro".into(),
            auth,
            models: vec!["*".into()],
            max_concurrent: None,
            weight: None,
            base_url: None,
            tags: vec![],
            endpoint: None,
            spend_limits: vec![],
        };
        let gateway_cfg = GatewayConfig {
            listen: "0.0.0.0:8080".into(),
            connections: vec![
                def(
                    "pinned",
                    AuthDef::Account {
                        account: account_ids[0].clone(),
                    },
                ),
                def(
                    "plain",
                    AuthDef::Account {
                        account: account_ids[1].clone(),
                    },
                ),
                def(
                    "keyed",
                    AuthDef::ApiKey {
                        env_var: "SOME_KEY".into(),
                    },
                ),
            ],
            routes: vec![],
            limits: None,
            observe: None,
            global_system_prompt: None,
            efficiency: Default::default(),
        };
        let snap = ConfigSnapshot::build(1, gateway_cfg).expect("build snapshot");
        let (_tx, rx) = watch::channel(Arc::new(snap));

        let sessions = crate::session::SessionStore::new("tok".into());
        let session = sessions.bootstrap_login().unwrap();
        let state = AdminState {
            sessions,
            config_rx: rx,
            started_at: Arc::new(Instant::now()),
            key_store: Arc::new(vkdg_governance::VirtualKeyStore::in_memory().unwrap()),
            request_log: crate::handlers::requests::RequestLog::new(),
            combos: None,
            reload_plugins: None,
            connection_tester: None,
            catalog: None,
            logins: Some(crate::handlers::oauth::LoginService::new(
                Arc::new(vkdg_provider_sdk::ProviderRegistry::empty()),
                store,
                None,
            )),
            gateway_store: None,
            config_tx: None,
            efficiency: None,
        };
        let mut headers = HeaderMap::new();
        headers.insert(
            http::header::COOKIE,
            http::HeaderValue::from_str(&format!("vkdg_session={}", session.session_id)).unwrap(),
        );

        let resp = list_connections(State(state), headers).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let list: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let items = list["items"].as_array().unwrap();
        let by_id = |id: &str| items.iter().find(|i| i["id"] == id).unwrap();
        assert_eq!(by_id("pinned")["outbound_ip"], "172.30.226.2", "{list}");
        assert!(by_id("plain").get("outbound_ip").is_none(), "{list}");
        assert!(by_id("keyed").get("outbound_ip").is_none(), "{list}");
    }

    // The list said "healthy" and 0 in-flight for every connection, whatever
    // the circuit state: the console could not show an account in cooldown.
    #[tokio::test]
    async fn list_reports_live_state_and_in_flight_from_the_catalog() {
        use vkdg_config::{schema::AuthDef, ConnectionDef, GatewayConfig};
        let cfg = GatewayConfig {
            listen: "0.0.0.0:8080".into(),
            connections: vec![ConnectionDef {
                id: "c1".into(),
                provider: "anthropic".into(),
                auth: AuthDef::ApiKey {
                    env_var: "UNUSED".into(),
                },
                models: vec!["*".into()],
                max_concurrent: None,
                weight: None,
                base_url: None,
                tags: vec![],
                endpoint: None,
                spend_limits: vec![],
            }],
            routes: vec![],
            limits: None,
            observe: None,
            global_system_prompt: None,
            efficiency: Default::default(),
        };
        let snap = ConfigSnapshot::build(1, cfg).unwrap();
        let catalog = Arc::new(vkdg_connections::ConnectionCatalog::new(
            snap.connections.as_ref().clone(),
        ));
        let conn = catalog.get(&vkdg_core::ConnectionId("c1".into())).unwrap();
        let guard = conn.read().await.acquire().unwrap();
        conn.write().await.record_upstream_error(429, None);

        let (_tx, rx) = watch::channel(Arc::new(snap));
        let sessions = crate::session::SessionStore::new("tok".into());
        let session = sessions.bootstrap_login().unwrap();
        let state = AdminState {
            sessions,
            config_rx: rx,
            started_at: Arc::new(Instant::now()),
            key_store: Arc::new(vkdg_governance::VirtualKeyStore::in_memory().unwrap()),
            request_log: crate::handlers::requests::RequestLog::new(),
            combos: None,
            reload_plugins: None,
            connection_tester: None,
            catalog: Some(catalog),
            logins: None,
            gateway_store: None,
            config_tx: None,
            efficiency: None,
        };
        let mut headers = HeaderMap::new();
        headers.insert(
            http::header::COOKIE,
            http::HeaderValue::from_str(&format!("vkdg_session={}", session.session_id)).unwrap(),
        );
        let resp = list_connections(State(state), headers).await;
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let item = &v["items"][0];
        assert_eq!(item["status"], "cooldown", "{v}");
        assert_eq!(item["active_requests"], 1, "{v}");
        assert!(item["cooldown_until"].is_string(), "{v}");
        drop(guard);
    }

    fn make_state_with_store() -> (
        AdminState,
        tokio::sync::watch::Sender<std::sync::Arc<vkdg_config::ConfigSnapshot>>,
    ) {
        use vkdg_config::GatewayStore;
        let snap = vkdg_config::ConfigSnapshot::default_empty();
        let (tx, rx) = tokio::sync::watch::channel(std::sync::Arc::new(snap));
        let store = Arc::new(GatewayStore::in_memory().unwrap());
        let state = AdminState {
            sessions: crate::session::SessionStore::new("tok".into()),
            config_rx: rx,
            started_at: Arc::new(Instant::now()),
            key_store: Arc::new(vkdg_governance::VirtualKeyStore::in_memory().unwrap()),
            request_log: crate::handlers::requests::RequestLog::new(),
            combos: None,
            reload_plugins: None,
            connection_tester: None,
            catalog: None,
            logins: None,
            gateway_store: Some(store),
            config_tx: Some(tx.clone()),
            efficiency: None,
        };
        (state, tx)
    }

    fn authed_headers(state: &AdminState) -> HeaderMap {
        let session = state.sessions.bootstrap_login().unwrap();
        let mut h = HeaderMap::new();
        h.insert(
            http::header::COOKIE,
            http::HeaderValue::from_str(&format!("vkdg_session={}", session.session_id)).unwrap(),
        );
        h
    }

    #[tokio::test]
    async fn create_connection_returns_201() {
        let (state, _tx) = make_state_with_store();
        let headers = authed_headers(&state);
        let body = CreateConnectionBody {
            id: "new-conn".into(),
            provider: "anthropic".into(),
            base_url: None,
            endpoint: None,
            auth: vkdg_config::schema::AuthDef::ApiKey {
                env_var: "ANTHROPIC_API_KEY".into(),
            },
            models: vec!["claude-*".into()],
            max_concurrent: None,
            weight: None,
            tags: vec![],
            spend_limits: None,
        };
        let resp = create_connection(State(state), headers, Json(body)).await;
        assert_eq!(resp.status(), StatusCode::CREATED);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let val: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(val["id"], "new-conn");
        assert_eq!(val["provider"], "anthropic");
    }

    #[tokio::test]
    async fn delete_connection_returns_204() {
        use vkdg_config::{schema::AuthDef as AD, ConfigSnapshot, ConnectionDef, GatewayConfig};
        let cfg = GatewayConfig {
            listen: "0.0.0.0:8080".into(),
            connections: vec![ConnectionDef {
                id: "del-me".into(),
                provider: "anthropic".into(),
                auth: AD::ApiKey {
                    env_var: "KEY".into(),
                },
                models: vec!["*".into()],
                max_concurrent: None,
                weight: None,
                base_url: None,
                tags: vec![],
                endpoint: None,
                spend_limits: vec![],
            }],
            routes: vec![],
            limits: None,
            observe: None,
            global_system_prompt: None,
            efficiency: Default::default(),
        };
        let snap = ConfigSnapshot::build(1, cfg).unwrap();
        let (tx, rx) = tokio::sync::watch::channel(Arc::new(snap));
        let store = Arc::new(vkdg_config::GatewayStore::in_memory().unwrap());
        // seed store so delete has something to remove
        store
            .upsert_connection(&ConnectionDef {
                id: "del-me".into(),
                provider: "anthropic".into(),
                auth: AD::ApiKey {
                    env_var: "KEY".into(),
                },
                models: vec!["*".into()],
                max_concurrent: None,
                weight: None,
                base_url: None,
                tags: vec![],
                endpoint: None,
                spend_limits: vec![],
            })
            .unwrap();
        let state = AdminState {
            sessions: crate::session::SessionStore::new("tok".into()),
            config_rx: rx,
            started_at: Arc::new(Instant::now()),
            key_store: Arc::new(vkdg_governance::VirtualKeyStore::in_memory().unwrap()),
            request_log: crate::handlers::requests::RequestLog::new(),
            combos: None,
            reload_plugins: None,
            connection_tester: None,
            catalog: None,
            logins: None,
            gateway_store: Some(store),
            config_tx: Some(tx),
            efficiency: None,
        };
        let headers = authed_headers(&state);
        let resp = delete_connection(State(state), headers, Path("del-me".into())).await;
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    }

    /// State whose store and live snapshot hold one account connection with
    /// every optional field set, so a patch that rebuilds the def from scratch
    /// shows up as lost data.
    fn state_with_account_connection() -> (AdminState, Arc<vkdg_config::GatewayStore>) {
        let (state, _tx) = make_state_with_store();
        let store = state.gateway_store.clone().unwrap();
        store
            .upsert_connection(&ConnectionDef {
                id: "kiro-1".into(),
                provider: "kiro".into(),
                base_url: None,
                endpoint: Some("runtime".into()),
                auth: AuthDef::Account {
                    account: "kiro-1".into(),
                },
                models: vec!["claude-*".into()],
                max_concurrent: Some(10),
                weight: Some(1),
                tags: vec!["x".into()],
                spend_limits: vec![],
            })
            .unwrap();
        rebuild_and_push(&state).unwrap();
        (state, store)
    }

    async fn patch(
        state: &AdminState,
        headers: &HeaderMap,
        id: &str,
        body: serde_json::Value,
    ) -> (StatusCode, serde_json::Value) {
        let resp = patch_connection(
            State(state.clone()),
            headers.clone(),
            Path(id.into()),
            Json(serde_json::from_value(body).unwrap()),
        )
        .await;
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or_default())
    }

    // Plausible wrong impls: PUT-style rebuild drops endpoint/tags/auth; the
    // change reaches the store but not the live snapshot; fields not sent are reset.
    #[tokio::test]
    async fn patch_changes_only_the_fields_sent_and_applies_live() {
        let (state, store) = state_with_account_connection();

        let h = authed_headers(&state);
        let (status, v) = patch(
            &state,
            &h,
            "kiro-1",
            serde_json::json!({ "models": ["claude-*", " auto "], "weight": 3 }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{v}");
        assert_eq!(v["models"], serde_json::json!(["claude-*", "auto"]));
        assert_eq!(v["weight"], 3);
        assert_eq!(v["max_concurrent"], 10);

        let (conns, _) = store.load().unwrap();
        let c = &conns[0];
        assert_eq!(c.models, ["claude-*", "auto"]);
        assert_eq!((c.weight, c.max_concurrent), (Some(3), Some(10)));
        assert_eq!(c.endpoint.as_deref(), Some("runtime"));
        assert_eq!(c.tags, ["x"]);
        assert!(matches!(&c.auth, AuthDef::Account { account } if account == "kiro-1"));

        let live = state.config_rx.borrow().clone();
        assert_eq!(live.connections[0].weight, 3);
        assert_eq!(live.connections[0].models, ["claude-*", "auto"]);
    }

    // Plausible wrong impls: an empty model list silently makes the connection
    // unroutable; zero weight/concurrency starves it; an empty patch "succeeds".
    #[tokio::test]
    async fn patch_rejects_values_that_would_disable_the_connection() {
        let (state, store) = state_with_account_connection();
        let h = authed_headers(&state);
        let before = store.load().unwrap().0;

        for body in [
            serde_json::json!({ "models": [] }),
            serde_json::json!({ "models": ["  "] }),
            serde_json::json!({ "weight": 0 }),
            serde_json::json!({ "max_concurrent": 0 }),
            serde_json::json!({}),
        ] {
            let (status, v) = patch(&state, &h, "kiro-1", body.clone()).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body} -> {v}");
        }
        assert_eq!(
            serde_json::to_string(&store.load().unwrap().0).unwrap(),
            serde_json::to_string(&before).unwrap()
        );

        let (status, _) = patch(&state, &h, "nope", serde_json::json!({ "weight": 2 })).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let resp = patch_connection(
            State(state.clone()),
            HeaderMap::new(),
            Path("kiro-1".into()),
            Json(serde_json::from_value(serde_json::json!({ "weight": 2 })).unwrap()),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    // The console shows and edits models and weight, so the list must carry them.
    #[tokio::test]
    async fn list_reports_models_and_weight() {
        let (state, _store) = state_with_account_connection();
        let resp = list_connections(State(state.clone()), authed_headers(&state)).await;
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["items"][0]["models"], serde_json::json!(["claude-*"]));
        assert_eq!(v["items"][0]["weight"], 1);
    }

    /// A limit on `per`, for building bodies and expectations.
    fn limit(usd: f64, per: vkdg_connections::SpendPeriod) -> SpendLimitDef {
        SpendLimitDef { usd, per }
    }

    async fn body_of(resp: Response) -> (StatusCode, serde_json::Value) {
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or_default())
    }

    async fn put_limits(
        state: &AdminState,
        headers: &HeaderMap,
        id: &str,
        limits: Vec<SpendLimitDef>,
    ) -> (StatusCode, serde_json::Value) {
        body_of(
            crate::handlers::spend::put_spend_limits(
                State(state.clone()),
                headers.clone(),
                Path(id.into()),
                Json(crate::handlers::spend::SpendLimitsBody {
                    spend_limits: limits,
                }),
            )
            .await,
        )
        .await
    }

    /// A state whose store holds one API-key connection, `claude-api`, with a data plane's
    /// catalog (no live connections) whose tracker the admin handlers drive.
    fn state_with_tracker() -> (AdminState, Arc<vkdg_config::GatewayStore>) {
        let (mut state, _tx) = make_state_with_store();
        let store = state.gateway_store.clone().unwrap();
        store
            .upsert_connection(&ConnectionDef {
                id: "claude-api".into(),
                provider: "anthropic".into(),
                base_url: None,
                endpoint: None,
                auth: AuthDef::ApiKey {
                    env_var: "K".into(),
                },
                models: vec!["claude-*".into()],
                max_concurrent: None,
                weight: None,
                tags: vec![],
                spend_limits: vec![],
            })
            .unwrap();
        state.catalog = Some(Arc::new(vkdg_connections::ConnectionCatalog::new(vec![])));
        rebuild_and_push(&state).unwrap();
        (state, store)
    }

    fn now() -> i64 {
        vkdg_connections::spend::now_ms()
    }

    // Plausible wrong impl: limits dropped from the list (the console cannot show them), shown
    // for a connection that has none, spend that comes from nowhere (always 0) instead of the
    // data plane's tracker, `resets_in_secs` invented while under a limit, or the start of a
    // total missing.
    #[tokio::test]
    async fn list_reports_every_limit_and_an_empty_list_without_limits() {
        use vkdg_connections::SpendPeriod::{Day, Hour, Total};
        use vkdg_core::ConnectionId;
        let (mut state, _tx) = make_state_with_store();
        let store = state.gateway_store.clone().unwrap();
        let def = |id: &str, limits: Vec<SpendLimitDef>| ConnectionDef {
            id: id.into(),
            provider: "anthropic".into(),
            base_url: None,
            endpoint: None,
            auth: AuthDef::ApiKey {
                env_var: "K".into(),
            },
            models: vec!["claude-*".into()],
            max_concurrent: None,
            weight: None,
            tags: vec![],
            spend_limits: limits,
        };
        for d in [
            def("over", vec![limit(10.0, Day)]),
            def("under", vec![limit(10.0, Hour)]),
            def("free", vec![]),
            def("totaled", vec![limit(10.0, Total)]),
        ] {
            store.upsert_connection(&d).unwrap();
        }
        // The catalog exists before the snapshot is pushed, so the limits (and the total's
        // counter) reach its tracker the way a console save does.
        let catalog = Arc::new(vkdg_connections::ConnectionCatalog::new(vec![]));
        state.catalog = Some(Arc::clone(&catalog));
        rebuild_and_push(&state).unwrap();
        for (id, microdollars) in [
            ("over", 12_000_000),
            ("under", 3_000_000),
            ("free", 99_000_000),
            ("totaled", 4_000_000),
        ] {
            catalog
                .spend()
                .record(&ConnectionId(id.into()), microdollars, now());
        }

        let resp = list_connections(State(state.clone()), authed_headers(&state)).await;
        let (_, v) = body_of(resp).await;
        let item = |id: &str| {
            v["items"]
                .as_array()
                .unwrap()
                .iter()
                .find(|i| i["id"] == id)
                .unwrap()
                .clone()
        };

        let over = item("over");
        let day = &over["spend_limits"][0];
        assert_eq!(day["per"], "day");
        assert_eq!(day["limit_usd"], 10.0);
        assert_eq!(day["spent_usd"], 12.0);
        assert_eq!(day["remaining_usd"], 0.0);
        assert_eq!(day["capped"], true);
        // The oldest spend leaves the window 24 hours after its minute ends.
        let wait = day["resets_in_secs"].as_u64().expect("capped has a reset");
        assert!((1..=24 * 3_600 + 60).contains(&wait), "{wait}");
        assert!(day.get("since_ms").is_none(), "{day}");
        assert!(over.get("spend_total").is_none(), "{over}");

        let hour = &item("under")["spend_limits"][0];
        assert_eq!(hour["per"], "hour");
        assert_eq!(hour["spent_usd"], 3.0);
        assert_eq!(hour["remaining_usd"], 7.0);
        assert_eq!(hour["capped"], false);
        assert!(hour["resets_in_secs"].is_null(), "{hour}");

        // Present and empty: "no limits" is not a missing field, and 99 dollars of spend on a
        // connection without a limit is not a limit.
        let free = item("free");
        assert_eq!(free["spend_limits"], serde_json::json!([]));
        assert!(free.get("spend_total").is_none(), "{free}");

        let totaled = item("totaled");
        let total = &totaled["spend_limits"][0];
        assert_eq!(total["per"], "total");
        assert_eq!(total["spent_usd"], 4.0);
        assert_eq!(total["remaining_usd"], 6.0);
        assert!(total["resets_in_secs"].is_null(), "{total}");
        assert!(total["since_ms"].is_i64(), "{total}");
        assert_eq!(totaled["spend_total"]["spent_usd"], 4.0);
        assert_eq!(totaled["spend_total"]["since_ms"], total["since_ms"]);
        assert!(totaled["spend_total"].get("reset_at_ms").is_none());
    }

    // Plausible wrong impl: PUT merges with the old list (a removed period survives), saves
    // but does not reach the running tracker (routing keeps the old limits until a restart),
    // or drops the counter a total limit started when the limit goes.
    #[tokio::test]
    async fn put_spend_limits_replaces_the_list_persists_and_applies_live() {
        use vkdg_connections::SpendPeriod::{Day, Hour, Total};
        let (state, store) = state_with_tracker();
        let h = authed_headers(&state);
        let id = vkdg_core::ConnectionId("claude-api".into());
        let tracker = Arc::clone(state.catalog.as_ref().unwrap().spend());

        let first = vec![limit(10.0, Day), limit(50.0, Total)];
        let (status, body) = put_limits(&state, &h, "claude-api", first.clone()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let listed = body["spend_limits"].as_array().expect("limits listed");
        let periods: Vec<&str> = listed.iter().map(|l| l["per"].as_str().unwrap()).collect();
        assert_eq!(periods, ["day", "total"]);
        assert_eq!(listed[0]["limit_usd"], 10.0);
        assert_eq!(listed[0]["remaining_usd"], 10.0);
        assert!(listed[1]["since_ms"].is_i64(), "{body}");
        assert_eq!(body["spend_total"]["spent_usd"], 0.0);
        // Saved...
        assert_eq!(store.load().unwrap().0[0].spend_limits, first);
        // ...and in force on the running tracker before the answer came back.
        tracker.record(&id, 12_000_000, now());
        assert!(tracker.status(&id, now()).expect("in force").capped());

        // Replacing is not merging: only the hour limit remains, and the counter keeps its spend.
        let (status, body) = put_limits(&state, &h, "claude-api", vec![limit(5.0, Hour)]).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["spend_limits"].as_array().unwrap().len(), 1, "{body}");
        assert_eq!(body["spend_limits"][0]["per"], "hour");
        assert_eq!(body["spend_limits"][0]["capped"], true);
        assert_eq!(body["spend_total"]["spent_usd"], 12.0);
        assert_eq!(
            tracker.status(&id, now()).expect("in force").limits.len(),
            1
        );
        assert_eq!(
            tracker.total(&id).map(|c| c.spent_microdollars),
            Some(12_000_000)
        );
    }

    // Plausible wrong impl: a bad list reaches the store, an unknown connection gets a row made
    // for it, or an endpoint answers without a session.
    #[tokio::test]
    async fn spend_limit_endpoints_refuse_bad_lists_unknown_connections_and_anonymous_callers() {
        use vkdg_connections::SpendPeriod::{Day, Hour, Month, Total, Week};
        let (state, store) = state_with_tracker();
        let h = authed_headers(&state);
        let before = serde_json::to_string(&store.load().unwrap().0).unwrap();

        let six = vec![
            limit(1.0, Hour),
            limit(1.0, Day),
            limit(1.0, Week),
            limit(1.0, Month),
            limit(1.0, Total),
            limit(1.0, Hour),
        ];
        for (limits, expected) in [
            (vec![limit(1.0, Day), limit(2.0, Day)], "day"),
            (vec![limit(0.0, Total)], "total"),
            (vec![limit(10_000_001.0, Month)], "month"),
            (vec![limit(f64::NAN, Hour)], "hour"),
            (six, "at most 5"),
        ] {
            let (status, body) = put_limits(&state, &h, "claude-api", limits).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
            assert_eq!(body["code"], "validation_error");
            assert!(
                body["message"].as_str().unwrap().contains(expected),
                "{body}"
            );
        }
        assert_eq!(
            serde_json::to_string(&store.load().unwrap().0).unwrap(),
            before,
            "nothing was saved"
        );

        let (status, _) = put_limits(&state, &h, "nope", vec![limit(1.0, Day)]).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(store.load().unwrap().0.len(), 1, "no row for an unknown id");

        let body = crate::handlers::spend::SpendLimitsBody {
            spend_limits: vec![],
        };
        let put = crate::handlers::spend::put_spend_limits(
            State(state.clone()),
            HeaderMap::new(),
            Path("claude-api".into()),
            Json(body),
        )
        .await;
        assert_eq!(put.status(), StatusCode::UNAUTHORIZED);
        let delete = crate::handlers::spend::delete_spend_limits(
            State(state.clone()),
            HeaderMap::new(),
            Path("claude-api".into()),
        )
        .await;
        assert_eq!(delete.status(), StatusCode::UNAUTHORIZED);
        let reset = crate::handlers::spend::reset_spend_total(
            State(state),
            HeaderMap::new(),
            Path("claude-api".into()),
        )
        .await;
        assert_eq!(reset.status(), StatusCode::UNAUTHORIZED);
    }

    // Plausible wrong impl: DELETE also drops the counter (the tally of a connection that had a
    // total limit disappears), leaves the limits in the tracker (routing keeps refusing), or
    // forgets to remove them from the store.
    #[tokio::test]
    async fn delete_spend_limits_removes_every_limit_but_keeps_the_counter() {
        use vkdg_connections::SpendPeriod::{Hour, Total};
        let (state, store) = state_with_tracker();
        let h = authed_headers(&state);
        let id = vkdg_core::ConnectionId("claude-api".into());
        let tracker = Arc::clone(state.catalog.as_ref().unwrap().spend());
        let limits = vec![limit(1.0, Hour), limit(2.0, Total)];
        put_limits(&state, &h, "claude-api", limits).await;
        tracker.record(&id, 3_000_000, now());
        assert!(tracker.status(&id, now()).unwrap().capped());

        let resp = crate::handlers::spend::delete_spend_limits(
            State(state.clone()),
            h.clone(),
            Path("claude-api".into()),
        )
        .await;
        let (status, body) = body_of(resp).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["spend_limits"], serde_json::json!([]));
        assert_eq!(body["spend_total"]["spent_usd"], 3.0);
        assert!(matches!(
            store.load().unwrap().0[0].spend_limits.as_slice(),
            []
        ));
        assert!(tracker.status(&id, now()).is_none(), "nothing is enforced");
        assert_eq!(
            tracker.total(&id).map(|c| c.spent_microdollars),
            Some(3_000_000)
        );
    }

    // Plausible wrong impl: a reset that answers with the old figures, makes a counter for a
    // connection that never had one (an invented "since"), or pretends to work without the
    // data plane that holds the counter.
    #[tokio::test]
    async fn reset_total_zeroes_the_counter_and_says_when() {
        use vkdg_connections::SpendPeriod::Total;
        let (state, _store) = state_with_tracker();
        let h = authed_headers(&state);
        let id = vkdg_core::ConnectionId("claude-api".into());
        let tracker = Arc::clone(state.catalog.as_ref().unwrap().spend());
        let reset = |state: &AdminState, id: &str| {
            crate::handlers::spend::reset_spend_total(
                State(state.clone()),
                h.clone(),
                Path(id.into()),
            )
        };

        // No total limit was ever set, so there is no counter to reset.
        let (status, body) = body_of(reset(&state, "claude-api").await).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["code"], "no_total_counter");
        assert!(tracker.total(&id).is_none(), "a reset invents no counter");

        put_limits(&state, &h, "claude-api", vec![limit(5.0, Total)]).await;
        tracker.record(&id, 6_000_000, now());
        let (status, body) = body_of(reset(&state, "claude-api").await).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["spend_total"]["spent_usd"], 0.0);
        assert!(body["spend_total"]["reset_at_ms"].is_i64(), "{body}");
        assert_eq!(body["spend_limits"][0]["spent_usd"], 0.0);
        assert_eq!(body["spend_limits"][0]["capped"], false, "it reopens");
        assert_eq!(
            body["spend_limits"][0]["since_ms"],
            body["spend_total"]["since_ms"]
        );

        let (status, _) = body_of(reset(&state, "nope").await).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let mut headless = state.clone();
        headless.catalog = None;
        let (status, body) = body_of(reset(&headless, "claude-api").await).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    }

    // Plausible wrong impl: limits in the create body ignored (a connection registered with
    // limits is uncapped), left out of the running data plane, or accepted when they cannot be
    // built.
    #[tokio::test]
    async fn create_connection_takes_spend_limits_and_refuses_bad_ones() {
        use vkdg_connections::SpendPeriod::Week;
        let (state, store) = state_with_tracker();
        let h = authed_headers(&state);
        let body = |limits: serde_json::Value| -> Json<CreateConnectionBody> {
            Json(
                serde_json::from_value(serde_json::json!({
                    "id": "second", "provider": "anthropic",
                    "auth": {"type": "api_key", "env_var": "K"},
                    "models": ["claude-*"], "spend_limits": limits
                }))
                .unwrap(),
            )
        };

        let bad = body(serde_json::json!([{"usd": 1, "per": "day"}, {"usd": 2, "per": "day"}]));
        let (status, reply) =
            body_of(create_connection(State(state.clone()), h.clone(), bad).await).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{reply}");
        assert!(store.load().unwrap().0.iter().all(|c| c.id != "second"));

        let good = body(serde_json::json!([{"usd": 20, "per": "week"}]));
        let (status, reply) = body_of(create_connection(State(state.clone()), h, good).await).await;
        assert_eq!(status, StatusCode::CREATED, "{reply}");
        assert_eq!(reply["spend_limits"][0]["per"], "week");
        let stored = store.load().unwrap().0;
        let second = stored.iter().find(|c| c.id == "second").unwrap();
        assert_eq!(second.spend_limits, vec![limit(20.0, Week)]);
        let id = vkdg_core::ConnectionId("second".into());
        let live = state.catalog.as_ref().unwrap().spend().status(&id, now());
        assert!(live.is_some(), "in force as soon as it exists");
    }

    async fn put_kiro(
        state: &AdminState,
        headers: &HeaderMap,
        spend_limits: Option<serde_json::Value>,
    ) -> StatusCode {
        let mut json = serde_json::json!({
            "id": "kiro-1", "provider": "kiro", "base_url": null, "endpoint": "runtime",
            "auth": {"type": "account", "account": "kiro-1"}, "models": ["claude-*"],
            "max_concurrent": 10, "weight": 4, "tags": ["x"]
        });
        if let Some(limits) = spend_limits {
            json["spend_limits"] = limits;
        }
        let body: CreateConnectionBody = serde_json::from_value(json).unwrap();
        update_connection(
            State(state.clone()),
            headers.clone(),
            Path("kiro-1".into()),
            Json(body),
        )
        .await
        .status()
    }

    // Plausible wrong impl: PUT rebuilds the def from its body, so editing a connection through
    // the API silently removes the limits the operator set; PATCH too, if it rebuilt the def
    // instead of changing the fields it was sent; or a PUT that does name limits is ignored.
    #[tokio::test]
    async fn editing_a_connection_keeps_its_spend_limits_unless_the_put_names_new_ones() {
        use vkdg_connections::SpendPeriod::{Day, Hour, Total};
        use vkdg_core::ConnectionId;
        let (state, store) = state_with_account_connection();
        let mut def = store.load().unwrap().0.remove(0);
        let limits = vec![limit(40.0, Hour), limit(900.0, Total)];
        def.spend_limits = limits.clone();
        store.upsert_connection(&def).unwrap();
        rebuild_and_push(&state).unwrap();
        let live = || {
            state
                .config_rx
                .borrow()
                .spend_limits
                .get(&ConnectionId("kiro-1".into()))
                .map(|set| {
                    set.iter()
                        .map(|l| (l.period(), l.limit_microdollars()))
                        .collect::<Vec<_>>()
                })
        };
        let kept = Some(vec![(Hour, 40_000_000), (Total, 900_000_000)]);
        assert_eq!(live(), kept);

        let h = authed_headers(&state);
        let (status, _) = patch(&state, &h, "kiro-1", serde_json::json!({ "weight": 2 })).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(live(), kept, "after PATCH");

        assert_eq!(put_kiro(&state, &h, None).await, StatusCode::OK);
        assert_eq!(live(), kept, "after a PUT that names no limits");
        let stored = store.load().unwrap().0;
        assert_eq!(stored[0].spend_limits, limits);
        assert_eq!(stored[0].weight, Some(4), "the PUT itself still applied");

        let new = serde_json::json!([{"usd": 7, "per": "day"}]);
        assert_eq!(put_kiro(&state, &h, Some(new)).await, StatusCode::OK);
        assert_eq!(live(), Some(vec![(Day, 7_000_000)]), "named limits replace");

        let empty = serde_json::json!([]);
        assert_eq!(put_kiro(&state, &h, Some(empty)).await, StatusCode::OK);
        assert_eq!(live(), None, "an empty list removes them");

        let twice = serde_json::json!([{"usd": 1, "per": "day"}, {"usd": 2, "per": "day"}]);
        let refused = put_kiro(&state, &h, Some(twice)).await;
        assert_eq!(refused, StatusCode::UNPROCESSABLE_ENTITY);
    }

    // -------------------------------------------------------------------------
    // Minimal ProviderAdapter stub for ensure_account_connection tests.
    // -------------------------------------------------------------------------
    struct TestProvider {
        id: &'static str,
        models: Vec<String>,
        /// Offers an OAuth login (a subscription provider); false = an API-key provider.
        login: bool,
    }

    impl vkdg_provider_sdk::ProviderAdapter for TestProvider {
        fn id(&self) -> &'static str {
            self.id
        }
        fn display_name(&self) -> &'static str {
            self.id
        }
        fn default_models(&self) -> Vec<String> {
            self.models.clone()
        }
        fn prepare(
            &self,
            _: &vkdg_operations::Operation,
            _: &vkdg_connections::ConnectionConfig,
            _: &vkdg_connections::Credential,
        ) -> Result<vkdg_provider_sdk::PreparedRequest, vkdg_provider_sdk::ProviderError> {
            Err(vkdg_provider_sdk::ProviderError::UnsupportedOperation)
        }
        fn oauth(&self) -> Option<&dyn vkdg_provider_sdk::OAuthProvider> {
            if self.login {
                Some(self)
            } else {
                None
            }
        }
    }

    impl vkdg_provider_sdk::OAuthProvider for TestProvider {
        fn oauth_config(&self) -> vkdg_provider_sdk::OAuthConfig {
            vkdg_provider_sdk::OAuthConfig {
                flow: vkdg_provider_sdk::OAuthFlow::DeviceCode,
                authorize_url: None,
                token_url: String::new(),
                client_id: String::new(),
                scopes: vec![],
                redirect_uri: None,
                extra_auth_params: std::collections::HashMap::new(),
            }
        }
        fn refresh_token<'a>(
            &'a self,
            _: &'a str,
            _: &'a std::collections::HashMap<String, String>,
        ) -> futures::future::BoxFuture<
            'a,
            Result<vkdg_provider_sdk::TokenPair, vkdg_provider_sdk::ProviderError>,
        > {
            Box::pin(async { Err(vkdg_provider_sdk::ProviderError::UnsupportedOperation) })
        }
    }

    /// An API-key provider: no OAuth login.
    fn claude_provider() -> TestProvider {
        TestProvider {
            id: "test-prov",
            models: vec!["claude-*".to_owned()],
            login: false,
        }
    }

    /// A subscription provider: it offers an OAuth login.
    fn login_provider() -> TestProvider {
        TestProvider {
            id: "login-prov",
            models: vec!["claude-*".to_owned()],
            login: true,
        }
    }

    // Plausible wrong impl: ensure always creates a brand-new route even when an
    // existing route already covers the same model pattern — leading to duplicate
    // routing and the existing route being bypassed.
    #[test]
    fn ensure_overlapping_route_gains_target_and_keeps_strategy() {
        let (state, _tx) = make_state_with_store();
        let store = state.gateway_store.clone().unwrap();
        // Pre-existing route that covers claude-* with a different connection.
        let other_conn_id = "other-conn";
        store
            .upsert_connection(&ConnectionDef {
                id: other_conn_id.into(),
                provider: "test-prov".into(),
                base_url: None,
                endpoint: None,
                auth: AuthDef::ApiKey {
                    env_var: "KEY".into(),
                },
                models: vec!["claude-*".into()],
                max_concurrent: None,
                weight: None,
                tags: vec![],
                spend_limits: vec![],
            })
            .unwrap();
        store
            .upsert_route(&vkdg_config::schema::RouteDef {
                id: "existing-route".into(),
                match_models: vec!["claude-*".into()],
                strategy: "fallback_chain".to_owned(),
                targets: vec![other_conn_id.into()],
                hooks: Default::default(),
            })
            .unwrap();
        rebuild_and_push(&state).unwrap();

        let provider = claude_provider();
        let conn_id = ensure_account_connection(&state, &provider, "acct-1", &[])
            .unwrap()
            .unwrap();

        let (_, routes) = store.load().unwrap();
        let route = routes.iter().find(|r| r.id == "existing-route").unwrap();
        // Strategy must be preserved (wrong impl might change it).
        assert_eq!(route.strategy, "fallback_chain");
        // Original target must remain (wrong impl might replace instead of append).
        assert!(route.targets.contains(&other_conn_id.to_owned()));
        // New connection must be added.
        assert!(route.targets.contains(&conn_id));
        // No extra route must be created.
        assert_eq!(routes.len(), 1, "extra route created when overlap existed");
    }

    // Plausible wrong impl: ensure never creates a route, leaving a freshly
    // connected account invisible to the routing layer.
    #[test]
    fn ensure_no_overlap_creates_route() {
        let (state, _tx) = make_state_with_store();
        let store = state.gateway_store.clone().unwrap();
        let provider = claude_provider();
        let conn_id = ensure_account_connection(&state, &provider, "acct-2", &[])
            .unwrap()
            .unwrap();

        let (_, routes) = store.load().unwrap();
        assert_eq!(routes.len(), 1, "route not created for new connection");
        let route = &routes[0];
        assert_eq!(route.strategy, "subscription_first");
        assert_eq!(route.targets, vec![conn_id]);
        assert_eq!(route.match_models, provider.models);
        assert_eq!(route.id, "test-prov-route");
    }

    // Plausible wrong impl: a second call for the same account creates a new
    // connection and mutates routes again, breaking the operator's config.
    #[test]
    fn ensure_existing_account_does_not_touch_routes() {
        let (state, _tx) = make_state_with_store();
        let store = state.gateway_store.clone().unwrap();
        let provider = claude_provider();
        // First call creates the connection + route.
        ensure_account_connection(&state, &provider, "acct-3", &[])
            .unwrap()
            .unwrap();
        let (_, routes_after_first) = store.load().unwrap();

        // Second call — account already has a connection.
        ensure_account_connection(&state, &provider, "acct-3", &[]).unwrap();
        let (conns, routes_after_second) = store.load().unwrap();

        // Routes must be identical to after the first call.
        assert_eq!(routes_after_second.len(), routes_after_first.len());
        assert_eq!(
            routes_after_second[0].targets, routes_after_first[0].targets,
            "routes mutated on reconnect"
        );
        // Only one connection for the account.
        let account_conns = conns
            .iter()
            .filter(|c| matches!(&c.auth, AuthDef::Account { account } if account == "acct-3"))
            .count();
        assert_eq!(
            account_conns, 1,
            "duplicate connection created on reconnect"
        );
    }

    // Plausible wrong impl: rollback removes the connection but leaves the
    // partially modified routes in the store, poisoning future rebuilds.
    #[test]
    fn ensure_rollback_leaves_routes_unchanged_on_rebuild_failure() {
        let (state, _tx) = make_state_with_store();
        let store = state.gateway_store.clone().unwrap();
        // Pre-seed a connection and a route that references it (valid state).
        let anchor_id = "anchor-conn";
        store
            .upsert_connection(&ConnectionDef {
                id: anchor_id.into(),
                provider: "test-prov".into(),
                base_url: None,
                endpoint: None,
                auth: AuthDef::ApiKey {
                    env_var: "ANCHOR_KEY".into(),
                },
                models: vec!["claude-*".into()],
                max_concurrent: None,
                weight: None,
                tags: vec![],
                spend_limits: vec![],
            })
            .unwrap();
        store
            .upsert_route(&vkdg_config::schema::RouteDef {
                id: "anchor-route".into(),
                match_models: vec!["claude-*".into()],
                strategy: "fallback_chain".to_owned(),
                targets: vec![anchor_id.into()],
                hooks: Default::default(),
            })
            .unwrap();
        // Add a ghost route (references non-existent "ghost-conn") so that
        // rebuild_and_push always fails with UnknownConnection.
        store
            .upsert_route(&vkdg_config::schema::RouteDef {
                id: "ghost-route".into(),
                match_models: vec!["gpt-*".into()],
                strategy: "round_robin".to_owned(),
                targets: vec!["ghost-conn".into()],
                hooks: Default::default(),
            })
            .unwrap();
        // Do NOT call rebuild_and_push here — state has config_tx = None and
        // the snapshot was never updated; the ghost-route will cause the next
        // rebuild_and_push call inside ensure_account_connection to fail.

        let routes_before: Vec<_> = store.load().unwrap().1;
        let provider = claude_provider();
        let result = ensure_account_connection(&state, &provider, "acct-4", &[]);

        // Must report an error (rebuild failed).
        assert!(result.is_err(), "expected error from rebuild failure");
        let (conns_after, routes_after) = store.load().unwrap();
        // Connection must have been rolled back.
        assert!(
            conns_after
                .iter()
                .all(|c| !matches!(&c.auth, AuthDef::Account { account } if account == "acct-4")),
            "connection not rolled back"
        );
        // anchor-route must be unchanged (target list same as before).
        let anchor = routes_after
            .iter()
            .find(|r| r.id == "anchor-route")
            .unwrap();
        let anchor_before = routes_before
            .iter()
            .find(|r| r.id == "anchor-route")
            .unwrap();
        assert_eq!(
            anchor.targets, anchor_before.targets,
            "route mutated and not rolled back"
        );
    }

    /// The production shape: two subscription logins and the paid API key in one route
    /// written `[subscriptions..., api]`, and the provider registry the console holds.
    fn state_with_chain(strategy: &str) -> (AdminState, Arc<vkdg_config::GatewayStore>) {
        let (mut state, _tx) = make_state_with_store();
        let mut registry = vkdg_provider_sdk::ProviderRegistry::empty();
        registry.register(Arc::new(login_provider()));
        registry.register(Arc::new(claude_provider()));
        state.logins = Some(crate::handlers::oauth::LoginService::new(
            Arc::new(registry),
            Arc::new(vkdg_connections::AccountStore::in_memory().unwrap()),
            None,
        ));
        let store = state.gateway_store.clone().unwrap();
        let login = |id: &str| ConnectionDef {
            id: id.into(),
            provider: "login-prov".into(),
            base_url: None,
            endpoint: None,
            auth: AuthDef::Account { account: id.into() },
            models: vec!["claude-*".into()],
            max_concurrent: None,
            weight: None,
            tags: vec![],
            spend_limits: vec![],
        };
        store.upsert_connection(&login("old-sub-x")).unwrap();
        store.upsert_connection(&login("old-sub-y")).unwrap();
        store
            .upsert_connection(&ConnectionDef {
                id: "claude-api".into(),
                provider: "test-prov".into(),
                base_url: None,
                endpoint: None,
                auth: AuthDef::ApiKey {
                    env_var: "ANTHROPIC_API_KEY".into(),
                },
                models: vec!["claude-*".into()],
                max_concurrent: None,
                weight: None,
                tags: vec![],
                spend_limits: vec![],
            })
            .unwrap();
        store
            .upsert_route(&vkdg_config::schema::RouteDef {
                id: "claude".into(),
                match_models: vec!["claude-*".into()],
                strategy: strategy.to_owned(),
                targets: vec!["old-sub-x".into(), "old-sub-y".into(), "claude-api".into()],
                hooks: Default::default(),
            })
            .unwrap();
        rebuild_and_push(&state).unwrap();
        (state, store)
    }

    // Production bug: the chain was [old-sub-x, old-sub-y, claude-api] and a newly
    // registered subscription was appended behind the API key, so the paid API was spent
    // while a healthy subscription sat unused. A new subscription joins the
    // subscriptions; the API key stays last.
    #[test]
    fn a_new_subscription_joins_a_fallback_chain_ahead_of_the_api_key() {
        let (state, store) = state_with_chain("fallback_chain");
        let id = ensure_account_connection(&state, &login_provider(), "claude-new", &[])
            .unwrap()
            .unwrap();
        let (conns, routes) = store.load().unwrap();
        assert_eq!(
            routes[0].targets,
            ["old-sub-x", "old-sub-y", id.as_str(), "claude-api"]
        );
        assert_eq!(
            routes[0].strategy, "fallback_chain",
            "the chain keeps its kind"
        );
        let def = conns.iter().find(|c| c.id == id).unwrap();
        assert!(
            def.tags.is_empty(),
            "a login account is a subscription by itself"
        );
    }

    // Plausible wrong impl: every non-chain route is reordered too, or an API key account
    // is read as a subscription because its provider also offers a login (it would join
    // ahead of the API key it duplicates, and be spent first). The key carries the tier.
    #[test]
    fn other_strategies_append_and_an_api_key_account_is_tagged_and_joins_last() {
        let (state, store) = state_with_chain("round_robin");
        let id = ensure_account_connection(&state, &login_provider(), "claude-new", &[])
            .unwrap()
            .unwrap();
        let (_, routes) = store.load().unwrap();
        assert_eq!(
            routes[0].targets,
            ["old-sub-x", "old-sub-y", "claude-api", id.as_str()],
            "order is irrelevant outside a chain: appended as before"
        );

        let (state, store) = state_with_chain("fallback_chain");
        let logins = state.logins.clone().unwrap();
        let accounts = &logins.store;
        let key = vkdg_connections::Account::from_token_pair(
            "login-prov",
            "key",
            vkdg_connections::TokenPair {
                access_token: "k".into(),
                refresh_token: None,
                expires_in_secs: None,
                extra: std::collections::HashMap::from([(
                    "auth_method".to_owned(),
                    "api_key".to_owned(),
                )]),
            },
        );
        accounts.upsert(&key).unwrap();
        let id = ensure_account_connection(&state, &login_provider(), &key.id, &[])
            .unwrap()
            .unwrap();
        let (conns, routes) = store.load().unwrap();
        assert_eq!(conns.iter().find(|c| c.id == id).unwrap().tags, ["api"]);
        assert_eq!(
            routes[0].targets.last(),
            Some(&id),
            "an API key joins behind the subscriptions"
        );
    }

    // Plausible wrong impl: an off-by-one or an empty-chain case that lands a
    // subscription behind the API, or an API key in front of the subscriptions.
    #[test]
    fn chain_insert_index_keeps_subscriptions_ahead_of_the_api() {
        let tiers = |t: &str| {
            if t.starts_with("sub") {
                Tier::Subscription
            } else {
                Tier::Api
            }
        };
        let at = |targets: &[&str], new: Tier| {
            let targets: Vec<String> = targets.iter().map(|t| (*t).to_owned()).collect();
            chain_insert_index(&targets, new, tiers)
        };
        assert_eq!(at(&["sub-x", "sub-y", "api"], Tier::Subscription), 2);
        assert_eq!(
            at(&["api"], Tier::Subscription),
            0,
            "no subscription yet: first"
        );
        assert_eq!(at(&[], Tier::Subscription), 0);
        assert_eq!(
            at(&["sub-x", "api-1", "sub-y", "api-2"], Tier::Subscription),
            1,
            "before the first API; existing targets keep their relative order"
        );
        assert_eq!(at(&["sub-x", "api"], Tier::Api), 2, "an API key goes last");
    }

    // The console shows the tier routing will use, from the same rule as the data plane.
    #[tokio::test]
    async fn list_reports_each_connections_tier() {
        let (state, _store) = state_with_chain("subscription_first");
        let resp = list_connections(State(state.clone()), authed_headers(&state)).await;
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let tier = |id: &str| {
            v["items"]
                .as_array()
                .unwrap()
                .iter()
                .find(|i| i["id"] == id)
                .unwrap()["tier"]
                .clone()
        };
        assert_eq!(tier("old-sub-x"), "subscription");
        assert_eq!(tier("claude-api"), "api");
    }
}
