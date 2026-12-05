//! `/admin/v1/efficiency/*`: the efficiency policy, what it gained, and the
//! response-cache invalidation action.
//!
//! The policy lives in the data plane, which this crate cannot depend on. The
//! gateway hands the admin API an [`EfficiencyControl`]: callbacks that read the
//! live policy, change it, and drop one tenant's cached responses. Without one
//! the policy is a read-only view of the config file.
//!
//! Every route needs an admin session. None reads, accepts or returns an
//! inference API key: invalidation names a tenant, never a key.

use crate::{
    error::{AdminError, AdminErrorResponse},
    handlers::{efficiency_stats, response as resp, session::get_session},
    router::AdminState,
};
use axum::{
    body::Bytes,
    extract::{Query, State},
    response::{IntoResponse, Response},
    Json,
};
use http::{HeaderMap, StatusCode};
use serde::{Deserialize, Serialize};
use std::{future::Future, pin::Pin, sync::Arc};
use vkdg_core::efficiency::EfficiencyConfig;

/// A boxed future, the shape every control callback returns.
pub type PinBoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;

/// Where the live policy comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EfficiencySource {
    /// The config file's `efficiency` section, or its defaults.
    File,
    /// An override saved from the console; it outlives file reloads until it
    /// is cleared.
    Admin,
}

/// The policy the data plane is running, with the revision that identifies it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EfficiencySettings {
    /// Counts accepted changes; a change must name the revision it was made
    /// against, so a stale page cannot overwrite a newer policy.
    pub revision: u64,
    pub source: EfficiencySource,
    pub config: EfficiencyConfig,
}

/// A change to the policy.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::large_enum_variant)] // one per console save; boxing would change every caller
pub enum EfficiencyChange {
    /// Persist as the administrator override and activate.
    Save(EfficiencyConfig),
    /// Drop the override; the file's policy applies again.
    ClearOverride,
}

/// Why a change was not applied. Messages are shown in the console: no secret,
/// no prompt text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EfficiencyUpdateError {
    /// The expected revision is not the live one (HTTP 409). Carries the live
    /// settings.
    Conflict(Box<EfficiencySettings>),
    /// Refused by something only the data plane knows (HTTP 422).
    Invalid(String),
    /// Could not persist or activate; the previous policy is still live (HTTP 500).
    Failed(String),
}

/// Reads the policy the data plane runs now.
pub type EfficiencyRead = Arc<dyn Fn() -> EfficiencySettings + Send + Sync>;

/// Applies a change if its expected revision (a required `u64`) is the live
/// one, and returns the new live settings.
pub type EfficiencyWrite = Arc<
    dyn Fn(u64, EfficiencyChange) -> PinBoxFuture<Result<EfficiencySettings, EfficiencyUpdateError>>
        + Send
        + Sync,
>;

/// Drops the cached responses of one tenant (the id exactly as given) and
/// returns how many entries went. `Err` carries a console-safe reason, e.g. the
/// cache is not enabled.
pub type CacheInvalidate = Arc<dyn Fn(String) -> PinBoxFuture<Result<u64, String>> + Send + Sync>;

/// What the data plane lends the admin API to control efficiency policy.
#[derive(Clone)]
pub struct EfficiencyControl {
    pub read: EfficiencyRead,
    pub write: EfficiencyWrite,
    pub invalidate_cache: CacheInvalidate,
}

/// Longest tenant id accepted, in characters.
const MAX_TENANT_CHARS: usize = 128;

// ── Policy ────────────────────────────────────────────────────────────────────

#[derive(Serialize)]
struct ConfigView {
    #[serde(flatten)]
    settings: EfficiencySettings,
    /// Whether this gateway accepts changes from the console.
    editable: bool,
}

fn view(state: &AdminState) -> ConfigView {
    match &state.efficiency {
        Some(control) => ConfigView {
            settings: (control.read)(),
            editable: true,
        },
        None => ConfigView {
            settings: EfficiencySettings {
                revision: 0,
                source: EfficiencySource::File,
                config: state.config_rx.borrow().gateway.efficiency.clone(),
            },
            editable: false,
        },
    }
}

fn unavailable() -> Response {
    AdminErrorResponse(
        StatusCode::SERVICE_UNAVAILABLE,
        AdminError::new(
            "efficiency_unavailable",
            "efficiency controls are not available on this gateway",
        ),
    )
    .into_response()
}

pub async fn get_config(State(state): State<AdminState>, headers: HeaderMap) -> Response {
    if get_session(&state, &headers).is_none() {
        return resp::unauthorized();
    }
    Json(view(&state)).into_response()
}

/// Body of `PUT /admin/v1/efficiency/config`: the whole policy (an omitted
/// field takes its default) and the revision it was edited from.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PutBody {
    expected_revision: u64,
    config: EfficiencyConfig,
}

pub async fn put_config(
    State(state): State<AdminState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if get_session(&state, &headers).is_none() {
        return resp::unauthorized();
    }
    let Some(control) = state.efficiency.as_ref() else {
        return unavailable();
    };
    let body: PutBody = match serde_json::from_slice(&body) {
        Ok(body) => body,
        Err(e) => return resp::validation(&format!("invalid efficiency settings: {e}")),
    };
    if let Err(message) = body.config.validate() {
        return resp::validation(&message);
    }
    apply(
        control,
        body.expected_revision,
        EfficiencyChange::Save(body.config),
    )
    .await
}

#[derive(Deserialize)]
pub struct RevisionQuery {
    expected_revision: u64,
}

pub async fn clear_config(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Query(q): Query<RevisionQuery>,
) -> Response {
    if get_session(&state, &headers).is_none() {
        return resp::unauthorized();
    }
    let Some(control) = state.efficiency.as_ref() else {
        return unavailable();
    };
    apply(
        control,
        q.expected_revision,
        EfficiencyChange::ClearOverride,
    )
    .await
}

async fn apply(
    control: &EfficiencyControl,
    expected_revision: u64,
    change: EfficiencyChange,
) -> Response {
    match (control.write)(expected_revision, change).await {
        Ok(settings) => Json(ConfigView {
            settings,
            editable: true,
        })
        .into_response(),
        Err(EfficiencyUpdateError::Conflict(live)) => {
            let mut error = AdminError::new(
                "revision_conflict",
                "the efficiency settings changed since they were loaded; review the live values and apply again",
            );
            error.details = serde_json::to_value(&live).ok();
            AdminErrorResponse(StatusCode::CONFLICT, error).into_response()
        }
        Err(EfficiencyUpdateError::Invalid(message)) => resp::validation(&message),
        Err(EfficiencyUpdateError::Failed(message)) => AdminErrorResponse(
            StatusCode::INTERNAL_SERVER_ERROR,
            AdminError::new("efficiency_update_failed", message),
        )
        .into_response(),
    }
}

// ── Response-cache invalidation ───────────────────────────────────────────────

/// Body of `POST /admin/v1/efficiency/cache/invalidate`. A tenant is the whole
/// scope: nothing else is accepted, so the action cannot reach another
/// tenant's entries and never involves an inference key.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InvalidateBody {
    tenant_id: String,
}

#[derive(Serialize)]
struct Invalidated {
    tenant_id: String,
    removed: u64,
}

fn valid_tenant(tenant: &str) -> bool {
    !tenant.trim().is_empty()
        && tenant.chars().count() <= MAX_TENANT_CHARS
        && !tenant.chars().any(char::is_control)
}

pub async fn invalidate_cache(
    State(state): State<AdminState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if get_session(&state, &headers).is_none() {
        return resp::unauthorized();
    }
    let Some(control) = state.efficiency.as_ref() else {
        return unavailable();
    };
    let body: InvalidateBody = match serde_json::from_slice(&body) {
        Ok(body) => body,
        Err(e) => return resp::validation(&format!("invalid cache invalidation: {e}")),
    };
    if !valid_tenant(&body.tenant_id) {
        return resp::validation(
            "tenant_id must be 1 to 128 characters and contain no control characters",
        );
    }
    match (control.invalidate_cache)(body.tenant_id.clone()).await {
        Ok(removed) => Json(Invalidated {
            tenant_id: body.tenant_id,
            removed,
        })
        .into_response(),
        Err(message) => AdminErrorResponse(
            StatusCode::SERVICE_UNAVAILABLE,
            AdminError::new("cache_unavailable", message),
        )
        .into_response(),
    }
}

// ── Statistics ────────────────────────────────────────────────────────────────

#[derive(Deserialize)]
pub struct StatsQuery {
    /// Finished rows to analyse, newest first (default 2000, at most 10000).
    limit: Option<usize>,
    /// Groups listed per dimension (default 10, at most 50).
    group_limit: Option<usize>,
}

pub async fn get_stats(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Query(q): Query<StatsQuery>,
) -> Response {
    if get_session(&state, &headers).is_none() {
        return resp::unauthorized();
    }
    let limit = q
        .limit
        .unwrap_or(efficiency_stats::DEFAULT_WINDOW)
        .clamp(1, efficiency_stats::MAX_WINDOW);
    let groups = q
        .group_limit
        .unwrap_or(efficiency_stats::DEFAULT_GROUPS)
        .clamp(1, efficiency_stats::MAX_GROUPS);
    let log = Arc::clone(&state.request_log);
    // SQLite and JSON decoding are blocking; keep a large window off the async workers.
    let computed = tokio::task::spawn_blocking(move || {
        let (rows, truncated) = log.settled(limit);
        efficiency_stats::summarize(&rows, limit, truncated, groups)
    })
    .await;
    match computed {
        Ok(report) => Json(report).into_response(),
        Err(e) => resp::internal(AdminError::new(
            "stats_failed",
            format!("efficiency statistics failed: {e}"),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        handlers::requests::RequestLog, router::build_admin_router, session::SessionStore,
    };
    use axum::{body::Body, Router};
    use http::{Method, Request};
    use parking_lot::Mutex;
    use serde_json::{json, Value};
    use std::time::Instant;
    use tower::ServiceExt;
    use vkdg_config::ConfigSnapshot;
    use vkdg_core::efficiency::{CompressionConfig, PrefixWarmupConfig, ResponseCacheConfig};

    type Writes = Arc<Mutex<Vec<(u64, EfficiencyChange)>>>;
    type Invalidations = Arc<Mutex<Vec<String>>>;

    fn state(efficiency: Option<EfficiencyControl>) -> AdminState {
        let mut snapshot = ConfigSnapshot::default_empty();
        let mut gateway = (*snapshot.gateway).clone();
        gateway.efficiency.response_cache.enabled = true;
        gateway.efficiency.response_cache.ttl_secs = 99;
        snapshot.gateway = Arc::new(gateway);
        let (_tx, rx) = tokio::sync::watch::channel(Arc::new(snapshot));
        AdminState {
            sessions: SessionStore::new("tok".into()),
            config_rx: rx,
            started_at: Arc::new(Instant::now()),
            key_store: Arc::new(vkdg_governance::VirtualKeyStore::in_memory().unwrap()),
            request_log: RequestLog::new(),
            combos: None,
            catalog: None,
            logins: None,
            reload_plugins: None,
            connection_tester: None,
            gateway_store: None,
            config_tx: None,
            efficiency,
        }
    }

    fn cookie(state: &AdminState) -> String {
        let session = state.sessions.bootstrap_login().unwrap();
        format!("vkdg_session={}", session.session_id)
    }

    fn settings(
        revision: u64,
        source: EfficiencySource,
        config: EfficiencyConfig,
    ) -> EfficiencySettings {
        EfficiencySettings {
            revision,
            source,
            config,
        }
    }

    /// A control whose live policy, write outcome and invalidation outcome are
    /// fixed, and which records everything it is asked to do.
    fn control(
        live: EfficiencySettings,
        outcome: Result<EfficiencySettings, EfficiencyUpdateError>,
        invalidation: Result<u64, String>,
    ) -> (EfficiencyControl, Writes, Invalidations) {
        let writes: Writes = Arc::default();
        let invalidations: Invalidations = Arc::default();
        let (w, i) = (Arc::clone(&writes), Arc::clone(&invalidations));
        let control =
            EfficiencyControl {
                read: Arc::new(move || live.clone()),
                write:
                    Arc::new(
                        move |revision: u64,
                              change: EfficiencyChange|
                              -> PinBoxFuture<
                            Result<EfficiencySettings, EfficiencyUpdateError>,
                        > {
                            w.lock().push((revision, change));
                            let outcome = outcome.clone();
                            Box::pin(async move { outcome })
                        },
                    ),
                invalidate_cache: Arc::new(
                    move |tenant: String| -> PinBoxFuture<Result<u64, String>> {
                        i.lock().push(tenant);
                        let invalidation = invalidation.clone();
                        Box::pin(async move { invalidation })
                    },
                ),
            };
        (control, writes, invalidations)
    }

    async fn call(
        app: &Router,
        cookie: Option<&str>,
        method: Method,
        uri: &str,
        body: &str,
    ) -> (StatusCode, Value) {
        let mut req = Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json");
        if let Some(cookie) = cookie {
            req = req.header(http::header::COOKIE, cookie);
        }
        let response = app
            .clone()
            .oneshot(req.body(Body::from(body.to_owned())).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    fn quiet_control() -> (EfficiencyControl, Writes, Invalidations) {
        let live = settings(1, EfficiencySource::File, EfficiencyConfig::default());
        control(live.clone(), Ok(live), Ok(0))
    }

    // Refutes a handler that forgets the session check: each of these would
    // otherwise let anyone change the policy or flush a tenant's cache.
    #[tokio::test]
    async fn every_efficiency_route_requires_a_session_and_does_nothing_without_one() {
        let (control, writes, invalidations) = quiet_control();
        let app = build_admin_router(state(Some(control)));
        let routes = [
            (Method::GET, "/admin/v1/efficiency/config", ""),
            (
                Method::PUT,
                "/admin/v1/efficiency/config",
                r#"{"expected_revision":1,"config":{}}"#,
            ),
            (
                Method::DELETE,
                "/admin/v1/efficiency/config?expected_revision=1",
                "",
            ),
            (
                Method::POST,
                "/admin/v1/efficiency/cache/invalidate",
                r#"{"tenant_id":"default"}"#,
            ),
            (Method::GET, "/admin/v1/efficiency/stats", ""),
        ];
        for (method, uri, body) in routes {
            let (status, _) = call(&app, None, method.clone(), uri, body).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {uri}");
        }
        assert!(writes.lock().is_empty() && invalidations.lock().is_empty());
    }

    // Refutes a console that shows defaults, or lets an edit through, when the
    // gateway wired no control: the file's real values show, read-only.
    #[tokio::test]
    async fn without_a_control_the_policy_is_a_read_only_view_of_the_file() {
        let s = state(None);
        let cookie = cookie(&s);
        let app = build_admin_router(s);
        let (status, view) = call(
            &app,
            Some(&cookie),
            Method::GET,
            "/admin/v1/efficiency/config",
            "",
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(view["editable"], false);
        assert_eq!(
            (view["revision"].as_u64(), view["source"].as_str()),
            (Some(0), Some("file"))
        );
        assert_eq!(view["config"]["response_cache"]["enabled"], true);
        assert_eq!(view["config"]["response_cache"]["ttl_secs"], 99);
        assert_eq!(
            view["config"]["dedup"]["enabled"], false,
            "disabled stays visible"
        );

        for (method, uri, body) in [
            (
                Method::PUT,
                "/admin/v1/efficiency/config",
                r#"{"expected_revision":0,"config":{}}"#,
            ),
            (
                Method::DELETE,
                "/admin/v1/efficiency/config?expected_revision=0",
                "",
            ),
            (
                Method::POST,
                "/admin/v1/efficiency/cache/invalidate",
                r#"{"tenant_id":"default"}"#,
            ),
        ] {
            let (status, error) = call(&app, Some(&cookie), method.clone(), uri, body).await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{method} {uri}");
            assert_eq!(error["code"], "efficiency_unavailable");
        }
    }

    // Refutes a view built from the config file when a control exists: the
    // console must show what the data plane runs, override and revision included.
    #[tokio::test]
    async fn with_a_control_the_view_is_what_the_data_plane_runs() {
        let mut live_config = EfficiencyConfig::default();
        live_config.compression.enabled = true;
        let live = settings(7, EfficiencySource::Admin, live_config);
        let (control, _, _) = control(live.clone(), Ok(live), Ok(0));
        let s = state(Some(control));
        let cookie = cookie(&s);
        let app = build_admin_router(s);
        let (_, view) = call(
            &app,
            Some(&cookie),
            Method::GET,
            "/admin/v1/efficiency/config",
            "",
        )
        .await;
        assert_eq!(view["editable"], true);
        assert_eq!(
            (view["revision"].as_u64(), view["source"].as_str()),
            (Some(7), Some("admin"))
        );
        assert_eq!(view["config"]["compression"]["enabled"], true);
        assert_eq!(
            view["config"]["response_cache"]["enabled"], false,
            "the file's enabled cache is not what is running"
        );
    }

    // Refutes activating a policy the validator rejects, a typo silently
    // dropped, and a change with no revision to compare against.
    #[tokio::test]
    async fn a_bad_policy_is_refused_before_the_data_plane_hears_of_it() {
        let (control, writes, _) = quiet_control();
        let s = state(Some(control));
        let cookie = cookie(&s);
        let app = build_admin_router(s);
        let uri = "/admin/v1/efficiency/config";
        for body in [
            // 20 MB entry in a 16 MiB cache.
            r#"{"expected_revision":1,"config":{"response_cache":{"max_body_bytes":20000000}}}"#,
            r#"{"expected_revision":1,"config":{"dedupe":{"enabled":true}}}"#,
            r#"{"config":{}}"#,
            r"not json",
        ] {
            let (status, error) = call(&app, Some(&cookie), Method::PUT, uri, body).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
            assert_eq!(error["code"], "validation_error", "{body}");
        }
        assert!(writes.lock().is_empty(), "nothing reached the data plane");
    }

    // Refutes a handler that drops the revision, rewrites the config, or
    // answers with its own idea of the result instead of the live settings.
    #[tokio::test]
    async fn a_valid_policy_reaches_the_data_plane_with_its_revision() {
        let saved = EfficiencyConfig {
            response_cache: ResponseCacheConfig {
                enabled: true,
                ttl_secs: 120,
                ..ResponseCacheConfig::default()
            },
            ..EfficiencyConfig::default()
        };
        let live = settings(3, EfficiencySource::File, EfficiencyConfig::default());
        let activated = settings(4, EfficiencySource::Admin, saved.clone());
        let (control, writes, _) = control(live, Ok(activated), Ok(0));
        let s = state(Some(control));
        let cookie = cookie(&s);
        let app = build_admin_router(s);
        let body = r#"{"expected_revision":3,"config":{"response_cache":{"enabled":true,"ttl_secs":120}}}"#;
        let (status, view) = call(
            &app,
            Some(&cookie),
            Method::PUT,
            "/admin/v1/efficiency/config",
            body,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            (view["revision"].as_u64(), view["source"].as_str()),
            (Some(4), Some("admin"))
        );
        assert_eq!(view["config"]["response_cache"]["ttl_secs"], 120);
        assert_eq!(view["editable"], true);
        assert_eq!(*writes.lock(), [(3, EfficiencyChange::Save(saved))]);
    }

    // Refutes mapping every refusal to one status: a stale page must be told
    // the live values (409) so it can reapply, not just "failed".
    #[tokio::test]
    async fn refusals_map_to_distinct_statuses_and_a_conflict_returns_the_live_settings() {
        let live = settings(9, EfficiencySource::Admin, EfficiencyConfig::default());
        let cases = [
            (
                EfficiencyUpdateError::Conflict(Box::new(live.clone())),
                StatusCode::CONFLICT,
                "revision_conflict",
            ),
            (
                EfficiencyUpdateError::Invalid("cache path is not writable".into()),
                StatusCode::UNPROCESSABLE_ENTITY,
                "validation_error",
            ),
            (
                EfficiencyUpdateError::Failed("could not save".into()),
                StatusCode::INTERNAL_SERVER_ERROR,
                "efficiency_update_failed",
            ),
        ];
        for (refusal, expected_status, expected_code) in cases {
            let (control, _, _) = control(live.clone(), Err(refusal), Ok(0));
            let s = state(Some(control));
            let cookie = cookie(&s);
            let app = build_admin_router(s);
            let body = r#"{"expected_revision":2,"config":{}}"#;
            let (status, error) = call(
                &app,
                Some(&cookie),
                Method::PUT,
                "/admin/v1/efficiency/config",
                body,
            )
            .await;
            assert_eq!(status, expected_status);
            assert_eq!(error["code"], expected_code);
            if expected_status == StatusCode::CONFLICT {
                assert_eq!(error["details"]["revision"], 9);
                assert_eq!(error["details"]["source"], "admin");
            }
        }
    }

    // Refutes a clear that forgets the revision check or applies a Save.
    #[tokio::test]
    async fn clearing_the_override_names_the_revision_it_was_decided_on() {
        let live = settings(5, EfficiencySource::File, EfficiencyConfig::default());
        let cleared = settings(6, EfficiencySource::File, EfficiencyConfig::default());
        let (control, writes, _) = control(live, Ok(cleared), Ok(0));
        let s = state(Some(control));
        let cookie = cookie(&s);
        let app = build_admin_router(s);
        let (status, view) = call(
            &app,
            Some(&cookie),
            Method::DELETE,
            "/admin/v1/efficiency/config?expected_revision=5",
            "",
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            (view["revision"].as_u64(), view["source"].as_str()),
            (Some(6), Some("file"))
        );
        assert_eq!(*writes.lock(), [(5, EfficiencyChange::ClearOverride)]);
        let (status, _) = call(
            &app,
            Some(&cookie),
            Method::DELETE,
            "/admin/v1/efficiency/config",
            "",
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "no revision, no clear");
        assert_eq!(writes.lock().len(), 1);
    }

    // Refutes an invalidation that can reach beyond one named tenant: an empty
    // id, a wildcard-ish extra field, or an id the cache could misread.
    #[tokio::test]
    async fn invalidation_is_scoped_to_one_valid_tenant() {
        let live = settings(1, EfficiencySource::File, EfficiencyConfig::default());
        let (control, _, invalidations) = control(live.clone(), Ok(live), Ok(7));
        let s = state(Some(control));
        let cookie = cookie(&s);
        let app = build_admin_router(s);
        let uri = "/admin/v1/efficiency/cache/invalidate";
        let (status, done) = call(
            &app,
            Some(&cookie),
            Method::POST,
            uri,
            r#"{"tenant_id":"acme"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            (done["tenant_id"].as_str(), done["removed"].as_u64()),
            (Some("acme"), Some(7))
        );
        assert_eq!(*invalidations.lock(), ["acme"]);

        let too_long = format!(r#"{{"tenant_id":"{}"}}"#, "t".repeat(129));
        for body in [
            r#"{"tenant_id":""}"#,
            r#"{"tenant_id":"   "}"#,
            r#"{"tenant_id":"a\nb"}"#,
            r#"{"tenant_id":"acme","all":true}"#,
            r"{}",
            too_long.as_str(),
        ] {
            let (status, _) = call(&app, Some(&cookie), Method::POST, uri, body).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        }
        assert_eq!(
            invalidations.lock().len(),
            1,
            "no refused request reached the cache"
        );
    }

    // Refutes hiding why nothing was invalidated: the reason must reach the console.
    #[tokio::test]
    async fn a_cache_that_cannot_invalidate_says_why() {
        let live = settings(1, EfficiencySource::File, EfficiencyConfig::default());
        let (control, _, _) = control(
            live.clone(),
            Ok(live),
            Err("response cache is not enabled".into()),
        );
        let s = state(Some(control));
        let cookie = cookie(&s);
        let app = build_admin_router(s);
        let (status, error) = call(
            &app,
            Some(&cookie),
            Method::POST,
            "/admin/v1/efficiency/cache/invalidate",
            r#"{"tenant_id":"acme"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(error["code"], "cache_unavailable");
        assert_eq!(error["message"], "response cache is not enabled");
    }

    fn history_row(
        id: &str,
        model: &str,
        extra: Value,
    ) -> crate::handlers::requests::RequestRecord {
        let mut row = json!({
            "request_id": id, "model": model, "api_type": "anthropic",
            "status": "completed", "started_at_ms": 1_000, "duration_ms": 50
        });
        let Value::Object(extra) = extra else {
            panic!("history rows are extended with a JSON object");
        };
        row.as_object_mut().unwrap().extend(extra);
        serde_json::from_value(row).unwrap()
    }

    // Refutes statistics that read past the requested window, ignore the group
    // limit, or count a replay's stored usage as the request's own.
    #[tokio::test]
    async fn stats_are_bounded_and_count_provider_usage_once() {
        let s = state(None);
        let log = Arc::clone(&s.request_log);
        log.push(&history_row("old", "m-old", json!({"input_tokens": 1})));
        log.push(&history_row(
            "up",
            "m-a",
            json!({"input_tokens": 1000, "output_tokens": 10}),
        ));
        log.push(&history_row(
            "hit",
            "m-b",
            json!({
                "input_tokens": 777,
                "optimization": {"delivery": "response_cache", "cache": "hit"}
            }),
        ));
        log.push(&history_row("pending", "m-c", json!({"status": "pending"})));
        let cookie = cookie(&s);
        let app = build_admin_router(s);

        let (status, body) = call(
            &app,
            Some(&cookie),
            Method::GET,
            "/admin/v1/efficiency/stats?limit=2&group_limit=1",
            "",
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["window"]["requests"], 2, "newest two finished rows");
        assert_eq!(body["window"]["truncated"], true);
        assert_eq!(body["totals"]["cache"]["hits"], 1);
        assert_eq!(
            body["totals"]["provider"]["input_tokens"], 1000,
            "the replay's 777 is not usage"
        );
        assert_eq!(body["by_model"]["items"].as_array().unwrap().len(), 1);
        assert_eq!(body["by_model"]["omitted"], 1);

        let (_, clamped) = call(
            &app,
            Some(&cookie),
            Method::GET,
            "/admin/v1/efficiency/stats?limit=0",
            "",
        )
        .await;
        assert_eq!(clamped["window"]["limit"], 1);
        let (_, clamped) = call(
            &app,
            Some(&cookie),
            Method::GET,
            "/admin/v1/efficiency/stats?limit=99999999",
            "",
        )
        .await;
        assert_eq!(clamped["window"]["limit"], 10_000);
    }

    // Refutes an endpoint that serves the estimate and cache sections from anything but the
    // stored rows: a row written before they existed must read as unknown, never as a
    // measurement, and a row that carries both halves of an estimate must pair.
    #[tokio::test]
    async fn stats_serve_estimates_and_cache_diagnostics_and_leave_old_rows_unknown() {
        let s = state(None);
        let log = Arc::clone(&s.request_log);
        log.push(&history_row(
            "old",
            "m",
            json!({"input_tokens": 900, "cache_write_tokens": 500}),
        ));
        log.push(&history_row(
            "new",
            "m",
            json!({
                "input_tokens": 1500,
                "cache_write_tokens": 400,
                "optimization": {
                    "upstream_model": "m",
                    "input_estimate": {
                        "raw_tokens": 1000, "tokens": 1000, "method": "bytes_per_4",
                        "calibration_samples": 0, "reported_tokens": 1500, "ratio": 1.5
                    },
                    "provider_cache": {
                        "previous_gap_ms": null, "connection_changed": null,
                        "message_count_delta": null, "input_tokens_delta": null,
                        "reason": "first_observation", "large_write": false,
                        "cache_write_5m_tokens": 100, "cache_write_1h_tokens": 300,
                        "cache_write_unspecified_tokens": 0
                    }
                }
            }),
        ));
        let cookie = cookie(&s);
        let app = build_admin_router(s);

        let (status, body) = call(
            &app,
            Some(&cookie),
            Method::GET,
            "/admin/v1/efficiency/stats",
            "",
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let estimates = &body["input_estimates"];
        assert_eq!(
            (
                &estimates["requests"],
                &estimates["paired"],
                &estimates["unknown"]
            ),
            (&json!(1), &json!(1), &json!(1))
        );
        assert_eq!(estimates["fallback"]["raw"]["underestimated"], 1);
        let cache = &body["cache_diagnostics"];
        assert_eq!(
            (&cache["requests"], &cache["unknown"]),
            (&json!(1), &json!(1))
        );
        assert_eq!(cache["writes"]["cache_write_1h_tokens"], 300);
        assert_eq!(cache["reasons"][0]["reason"], "first_observation");
    }

    // Plausible wrong impl refuted: a handler (or a request type copied from it)
    // that knows only the first-round sections, so a save from the console would
    // silently drop the warm-up, shadow, duplicate and replay-list settings.
    #[tokio::test]
    async fn the_round_two_settings_reach_the_data_plane_unchanged() {
        let saved = EfficiencyConfig {
            response_cache: ResponseCacheConfig {
                enabled: true,
                unset_temperature_models: vec!["claude-sonnet-5-*".into(), "gpt-5*".into()],
                ..ResponseCacheConfig::default()
            },
            compression: CompressionConfig {
                enabled: true,
                dedupe_results: true,
                dedupe_min_chars: 4_000,
                ..CompressionConfig::default()
            },
            prefix_warmup: PrefixWarmupConfig {
                enabled: true,
                min_tokens: 50_000,
                max_wait_ms: 8_000,
                max_in_flight: 64,
            },
            ..EfficiencyConfig::default()
        };
        let live = settings(3, EfficiencySource::File, EfficiencyConfig::default());
        let activated = settings(4, EfficiencySource::Admin, saved.clone());
        let (control, writes, _) = control(live, Ok(activated), Ok(0));
        let s = state(Some(control));
        let cookie = cookie(&s);
        let app = build_admin_router(s);
        let body = r#"{"expected_revision":3,"config":{
            "response_cache":{"enabled":true,"unset_temperature_models":["claude-sonnet-5-*","gpt-5*"]},
            "compression":{"enabled":true,"dedupe_results":true,"dedupe_min_chars":4000},
            "prefix_warmup":{"enabled":true,"min_tokens":50000,"max_wait_ms":8000,"max_in_flight":64}
        }}"#;
        let (status, view) = call(
            &app,
            Some(&cookie),
            Method::PUT,
            "/admin/v1/efficiency/config",
            body,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(view["config"]["prefix_warmup"]["min_tokens"], 50_000);
        assert_eq!(view["config"]["compression"]["dedupe_results"], true);
        assert_eq!(
            view["config"]["response_cache"]["unset_temperature_models"],
            json!(["claude-sonnet-5-*", "gpt-5*"])
        );
        assert_eq!(*writes.lock(), [(3, EfficiencyChange::Save(saved))]);
    }

    // Plausible wrong impl refuted: validation that stops at the first-round
    // sections, which would activate a warm-up that never waits, a pattern that
    // replays every model, or a duplicate pointer next to compaction.
    #[tokio::test]
    async fn bad_round_two_settings_are_refused_before_the_data_plane_hears_of_them() {
        let (control, writes, _) = quiet_control();
        let s = state(Some(control));
        let cookie = cookie(&s);
        let app = build_admin_router(s);
        let patterns = |models: Vec<String>| {
            json!({
                "expected_revision": 1,
                "config": {"response_cache": {"unset_temperature_models": models}}
            })
            .to_string()
        };
        let too_many = patterns(vec!["m".to_owned(); 33]);
        let too_long = patterns(vec!["m".repeat(129)]);
        let bare_wildcard = patterns(vec!["*".to_owned()]);
        let blank = patterns(vec!["  ".to_owned()]);
        let cases = [
            (r#"{"prefix_warmup":{"max_wait_ms":99}}"#, "prefix_warmup"),
            (
                r#"{"prefix_warmup":{"max_wait_ms":120001}}"#,
                "prefix_warmup",
            ),
            (r#"{"prefix_warmup":{"min_tokens":999}}"#, "prefix_warmup"),
            (r#"{"prefix_warmup":{"max_in_flight":0}}"#, "prefix_warmup"),
            (
                r#"{"compression":{"dedupe_min_chars":499}}"#,
                "dedupe_min_chars",
            ),
            (
                r#"{"compression":{"dedupe_min_chars":1000001}}"#,
                "dedupe_min_chars",
            ),
            (
                r#"{"compression":{"enabled":true,"dedupe_results":true},"compaction":{"enabled":true}}"#,
                "dedupe_results",
            ),
        ];
        let mut bodies: Vec<(String, &str)> = cases
            .iter()
            .map(|(config, field)| {
                (
                    format!(r#"{{"expected_revision":1,"config":{config}}}"#),
                    *field,
                )
            })
            .collect();
        for body in [too_many, too_long, bare_wildcard, blank] {
            bodies.push((body, "unset_temperature_models"));
        }
        for (body, field) in &bodies {
            let (status, error) = call(
                &app,
                Some(&cookie),
                Method::PUT,
                "/admin/v1/efficiency/config",
                body,
            )
            .await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
            assert_eq!(error["code"], "validation_error", "{body}");
            let message = error["message"].as_str().unwrap_or_default();
            assert!(
                message.contains(field),
                "{body} refused for the wrong reason: {message}"
            );
        }
        assert!(writes.lock().is_empty(), "nothing reached the data plane");
    }

    // Plausible wrong impl refuted: a view that always writes the round-two keys,
    // so a console that sends the view back would persist keys a binary from
    // before this round refuses, and rolling back would lose the saved policy.
    #[tokio::test]
    async fn the_view_leaves_round_two_fields_out_while_they_hold_their_default() {
        let mut changed = EfficiencyConfig::default();
        changed.compression.shadow = true;
        changed.prefix_warmup.enabled = true;
        changed.response_cache.unset_temperature_models = vec!["claude-*".into()];
        for (config, set) in [(EfficiencyConfig::default(), false), (changed, true)] {
            let live = settings(1, EfficiencySource::File, config);
            let (control, _, _) = control(live.clone(), Ok(live), Ok(0));
            let s = state(Some(control));
            let cookie = cookie(&s);
            let app = build_admin_router(s);
            let (_, view) = call(
                &app,
                Some(&cookie),
                Method::GET,
                "/admin/v1/efficiency/config",
                "",
            )
            .await;
            let c = &view["config"];
            assert_eq!(c.get("prefix_warmup").is_some(), set);
            assert_eq!(c["compression"].get("shadow").is_some(), set);
            assert_eq!(
                c["response_cache"]
                    .get("unset_temperature_models")
                    .is_some(),
                set
            );
            assert!(c["compression"].get("dedupe_results").is_none());
            assert!(c["compression"].get("dedupe_min_chars").is_none());
            if set {
                assert_eq!(c["prefix_warmup"]["enabled"], true);
                assert_eq!(c["compression"]["shadow"], true);
                assert_eq!(
                    c["response_cache"]["unset_temperature_models"],
                    json!(["claude-*"])
                );
            }
        }
    }

    // Plausible wrong impl refuted: a handler that rebuilds its own subset of the
    // report, dropping the new sections, or a shadow measurement (a request sent
    // unchanged) counted as applied compression.
    #[tokio::test]
    async fn stats_carry_the_round_two_sections_and_keep_shadow_out_of_applied() {
        let s = state(None);
        let log = Arc::clone(&s.request_log);
        log.push(&history_row(
            "lead",
            "m",
            json!({
                "optimization": {"warmup": "leader"},
                "input_tokens": 100_000, "output_tokens": 5, "cache_write_tokens": 90_000
            }),
        ));
        log.push(&history_row(
            "follow",
            "m",
            json!({
                "optimization": {"warmup": "follower", "warmup_wait_ms": 800},
                "input_tokens": 100_000, "output_tokens": 5, "cache_read_tokens": 90_000
            }),
        ));
        log.push(&history_row(
            "shadow",
            "m",
            json!({"optimization": {"compression": {
                "strategy": "tool_result",
                "input_bytes_before": 8_000, "input_bytes_after": 5_000,
                "estimated_tokens_before": 2_000, "estimated_tokens_after": 1_250,
                "messages_before": 4, "messages_after": 4,
                "lossless": false, "elapsed_us": 90,
                "applied": false, "duplicate_results": 1, "duplicate_bytes": 3_000,
                "by_class": [
                    {"class": "log", "results": 2, "bytes_before": 8_000, "bytes_after": 5_000}
                ]
            }}}),
        ));
        log.push(&history_row(
            "gzip",
            "m",
            json!({"optimization": {
                "request_encoding": "gzip",
                "request_wire_bytes": 100, "request_decoded_bytes": 800
            }}),
        ));
        let cookie = cookie(&s);
        let app = build_admin_router(s);

        let (status, body) = call(
            &app,
            Some(&cookie),
            Method::GET,
            "/admin/v1/efficiency/stats",
            "",
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["warmup"]["leaders"], 1);
        assert_eq!(body["warmup"]["followers"], 1);
        assert_eq!(body["warmup"]["wait_ms"]["p50"], 800);
        let followers = &body["warmup"]["comparison"]["followers"];
        assert_eq!(followers["avg_cache_read_tokens"], 90_000.0);
        assert_eq!(followers["avg_cache_write_tokens"], 0.0);
        assert_eq!(body["shadow_compression"]["requests"], 1);
        assert_eq!(
            body["shadow_compression"]["estimated_tokens_would_remove"],
            750
        );
        assert_eq!(body["shadow_compression"]["duplicate_results"], 1);
        assert_eq!(body["shadow_compression"]["by_class"][0]["class"], "log");
        assert_eq!(body["totals"]["compression"]["requests"], 0);
        assert_eq!(body["compression_strategies"], json!([]));
        assert_eq!(body["request_bodies"]["encoded"], 1);
        assert_eq!(body["request_bodies"]["wire_ratio"], 0.125);
    }
}
