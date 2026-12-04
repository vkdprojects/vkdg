//! The efficiency policy as the gateway runs it: where it starts from, how a config reload and a
//! console save change it, and what the admin API may do with it.
//!
//! The policy is an `EfficiencyConfig` with two sources: the config file, which
//! `ConfigSnapshot::gateway` always carries untouched as the *defaults*, and an override the
//! console saved in the gateway store. The override outranks the file until it is cleared, and
//! clearing restores the file's latest policy, not the one seen at startup.
//!
//! Every change of the live policy holds one lock from "build the resources" to "install them",
//! so a console save and a config reload never interleave, a stale revision loses cleanly, and
//! nothing fallible runs once installation starts. The order is always: compare the revision,
//! build the resources (`EfficiencyRuntime::prepare`; nothing live moves), persist (console
//! saves only), install (infallible). A failure before the install leaves the live policy, its
//! resources and the stored override exactly as they were. Requests in flight keep the snapshot
//! they started with.

use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

use vkdg_admin::{
    CacheInvalidate, EfficiencyChange, EfficiencyControl, EfficiencyRead, EfficiencySettings,
    EfficiencySource, EfficiencyUpdateError, EfficiencyWrite, PinBoxFuture,
};
use vkdg_config::{ConfigSnapshot, GatewayStore};
use vkdg_connections::ConnectionCatalog;
use vkdg_core::efficiency::{CompactionStrategy, EfficiencyConfig};
use vkdg_core::{ConnectionId, VkdgError};
use vkdg_http::efficiency::{EfficiencyRuntime, EfficiencySnapshot};
use vkdg_routing::Router as VkdgRouter;

/// Shown to the console when a save cannot be written. Never carries the store's own error.
const NOT_SAVED: &str =
    "the efficiency settings could not be saved; the previous policy is still active";
/// Shown when a policy's resources cannot be built and the values do not say why.
const NOT_ACTIVATED: &str =
    "the efficiency settings could not be activated; the previous policy is still active";
/// A cache file that cannot be opened: the path is the operator's to fix. Names no path.
const STORAGE_UNUSABLE: &str = "efficiency.response_cache.path: the response cache cannot be \
                                opened there; check that the path is writable and not a directory";
const SUMMARY_UNROUTABLE: &str = "compaction.summary.model: no route and connection can serve \
                                  this model; add them before enabling summarization";
const CACHE_OFF: &str = "response cache is not enabled";
const CACHE_FAILED: &str = "response cache invalidation failed";

/// What the console and the reload applier compare against. Written only while the gate is held;
/// the `read` callback reads it without the gate.
struct State {
    /// Compare-and-set token: one more for every accepted change of the live policy.
    revision: u64,
    /// The policy the console saved, while one is in force. It outranks the file.
    admin_override: Option<EfficiencyConfig>,
    /// The config file's policy as of the last accepted reload: what clearing the override
    /// restores.
    file_defaults: EfficiencyConfig,
}

fn source_of(state: &State) -> EfficiencySource {
    if state.admin_override.is_some() {
        EfficiencySource::Admin
    } else {
        EfficiencySource::File
    }
}

/// Why a policy's resources could not be built, in words that are safe to show in the console.
enum StageError {
    /// The values are not usable (HTTP 422 in the console).
    Invalid(String),
    /// Something on this host failed (HTTP 500 in the console).
    Failed(String),
}

impl StageError {
    /// `opens_storage`: the policy asks for a response cache kept in a file. That file is the one
    /// thing built from this host rather than from the values, so a policy that fails to build
    /// while asking for it is taken to be a problem with the path.
    fn from_prepare(error: &VkdgError, opens_storage: bool) -> Self {
        tracing::warn!(error = %error, "efficiency policy cannot be activated");
        match error {
            VkdgError::ConfigInvalid { field, .. } => Self::Invalid(format!(
                "{}: these settings cannot be activated; check the values",
                controlled_field(field)
            )),
            _ if opens_storage => Self::Invalid(STORAGE_UNUSABLE.to_owned()),
            _ => Self::Failed(NOT_ACTIVATED.to_owned()),
        }
    }

    fn into_message(self) -> String {
        match self {
            Self::Invalid(message) | Self::Failed(message) => message,
        }
    }
}

impl From<StageError> for EfficiencyUpdateError {
    fn from(error: StageError) -> Self {
        match error {
            StageError::Invalid(message) => Self::Invalid(message),
            StageError::Failed(message) => Self::Failed(message),
        }
    }
}

/// A config field path from the data plane, or `efficiency` when it is not a plain one: nothing
/// but a short dotted identifier ever reaches the console.
fn controlled_field(field: &str) -> &str {
    let plain = field.len() <= 64
        && field.starts_with("efficiency")
        && field
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_'));
    if plain {
        field
    } else {
        "efficiency"
    }
}

/// The live routing the pipeline uses, to judge whether a model can be served at all.
struct ModelRouting {
    router: Arc<VkdgRouter>,
    catalog: Arc<ConnectionCatalog>,
}

impl ModelRouting {
    /// What the pipeline would do with `model`, judged on configuration alone: a route that
    /// matches the model is final, so only its targets count; with no matching route any
    /// connection serving the model does. Health and capacity are transient and not judged here.
    fn can_serve(&self, model: &str) -> bool {
        let known = self.catalog.connection_ids();
        let not_serving = self.catalog.not_serving_model(model);
        let serving = |id: &ConnectionId| known.contains(id) && !not_serving.contains(id);
        let routes = self.router.routes();
        let matched = routes
            .iter()
            .find(|route| vkdg_core::glob::matches_any(&route.match_models, model));
        match matched {
            Some(route) => route.targets.iter().any(serving),
            None => known.iter().any(serving),
        }
    }
}

/// The live efficiency policy and everything allowed to change it.
pub struct EfficiencyController {
    runtime: Arc<EfficiencyRuntime>,
    store: Arc<GatewayStore>,
    /// Bound once the pipeline exists; without it a summary model cannot be checked.
    routing: OnceLock<ModelRouting>,
    /// Held from staging to install by every change of the live policy.
    gate: tokio::sync::Mutex<()>,
    state: Mutex<State>,
}

impl EfficiencyController {
    /// Start from the console's saved override when there is one, else from `file_defaults`
    /// (the config file's section, or its defaults when there is no file).
    ///
    /// Fails, and so stops startup, when the saved override cannot be read or the effective
    /// policy cannot be activated.
    pub fn open(
        store: Arc<GatewayStore>,
        file_defaults: &EfficiencyConfig,
    ) -> anyhow::Result<Self> {
        Self::open_at(store, file_defaults, revision_seed())
    }

    fn open_at(
        store: Arc<GatewayStore>,
        file_defaults: &EfficiencyConfig,
        revision: u64,
    ) -> anyhow::Result<Self> {
        // A saved policy that no longer decodes or validates stops startup: serving without it
        // would quietly turn back what the operator switched on or off.
        let admin_override = store
            .load_efficiency()
            .map_err(|e| anyhow::anyhow!("gateway store: {e}"))?;
        let effective = admin_override.as_ref().unwrap_or(file_defaults).clone();
        let runtime = EfficiencyRuntime::new(effective.clone()).map_err(|e| {
            let origin = if admin_override.is_some() {
                "saved from the console"
            } else {
                "from the config file"
            };
            anyhow::anyhow!("the efficiency policy {origin} cannot be activated: {e}")
        })?;
        let state = State {
            revision,
            admin_override,
            file_defaults: file_defaults.clone(),
        };
        log_policy(
            "efficiency policy active",
            revision,
            source_of(&state),
            &effective,
        );
        Ok(Self {
            runtime: Arc::new(runtime),
            store,
            routing: OnceLock::new(),
            gate: tokio::sync::Mutex::new(()),
            state: Mutex::new(state),
        })
    }

    /// The runtime the pipeline reads. Its policy changes only through this controller.
    pub fn runtime(&self) -> Arc<EfficiencyRuntime> {
        Arc::clone(&self.runtime)
    }

    /// Give the controller the live routing, so enabling summarization can be refused for a
    /// model nothing serves. Warns when the active policy already names such a model.
    pub fn bind_routing(&self, router: Arc<VkdgRouter>, catalog: Arc<ConnectionCatalog>) {
        if self.routing.set(ModelRouting { router, catalog }).is_ok() {
            self.warn_if_summary_unroutable();
        }
    }

    /// The policy the data plane runs now: the live runtime's policy, not a config snapshot's.
    pub fn settings(&self) -> EfficiencySettings {
        let state = self.lock_state();
        EfficiencySettings {
            revision: state.revision,
            source: source_of(&state),
            config: self.runtime.snapshot().config.clone(),
        }
    }

    /// The callbacks the admin API uses to read, change and invalidate.
    pub fn admin_control(self: &Arc<Self>) -> EfficiencyControl {
        let reader = Arc::clone(self);
        let writer = Arc::clone(self);
        let invalidator = Arc::clone(self);
        let read: EfficiencyRead = Arc::new(move || reader.settings());
        let write: EfficiencyWrite =
            Arc::new(move |expected, change| writer.write(expected, change));
        let invalidate_cache: CacheInvalidate =
            Arc::new(move |tenant| invalidator.invalidate(tenant));
        EfficiencyControl {
            read,
            write,
            invalidate_cache,
        }
    }

    /// Whether a config file edit that changes the policy could be activated; the resources are
    /// built and dropped. Run before such an edit is published: a policy that cannot activate
    /// would otherwise stay in the snapshot channel, and every later console change would be
    /// rebuilt on top of it and refused.
    pub async fn preflight_file(&self, incoming: &EfficiencyConfig) -> Result<(), String> {
        // Under the gate like every other build: two builds opening the same cache file at once
        // can lock each other out.
        let _gate = self.gate.lock().await;
        let activates = {
            let state = self.lock_state();
            state.admin_override.is_none() && state.file_defaults != *incoming
        };
        if activates {
            self.stage(incoming.clone())
                .await
                .map_err(StageError::into_message)?;
        }
        Ok(())
    }

    /// Stage what a new config snapshot means for the policy, before any of it goes live. The
    /// returned [`Reload`] holds the control lock until it is committed or dropped, so a console
    /// save cannot slip in between.
    ///
    /// The snapshot's policy is the file's. If it differs from the file's last accepted policy
    /// and no console override is in force, it is built here and becomes the live policy on
    /// commit. If an override is in force the file's policy is only remembered, so clearing the
    /// override later restores it. If it is unchanged (a connection or route edit) nothing is
    /// rebuilt and the revision does not move. An `Err` leaves everything as it was.
    pub async fn begin_reload(&self, snap: &ConfigSnapshot) -> Result<Reload<'_>, String> {
        let gate = self.gate.lock().await;
        let incoming = &snap.gateway.efficiency;
        let (changed, overridden) = {
            let state = self.lock_state();
            (
                state.file_defaults != *incoming,
                state.admin_override.is_some(),
            )
        };
        if !changed {
            return Ok(Reload {
                controller: self,
                _gate: gate,
                file_defaults: None,
                prepared: None,
            });
        }
        let prepared = if overridden {
            None
        } else {
            Some(
                self.stage(incoming.clone())
                    .await
                    .map_err(StageError::into_message)?,
            )
        };
        Ok(Reload {
            controller: self,
            _gate: gate,
            file_defaults: Some(incoming.clone()),
            prepared,
        })
    }

    fn lock_state(&self) -> MutexGuard<'_, State> {
        // The state is plain data, replaced in one short step; a panic elsewhere cannot leave it
        // half written.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Build the resources of `config` without changing what requests see. Building a cache
    /// opens its database file, so it runs off the async workers.
    async fn stage(&self, config: EfficiencyConfig) -> Result<Arc<EfficiencySnapshot>, StageError> {
        let runtime = Arc::clone(&self.runtime);
        let opens_storage = config.response_cache.enabled && config.response_cache.path.is_some();
        match tokio::task::spawn_blocking(move || runtime.prepare(config)).await {
            Ok(Ok(prepared)) => Ok(prepared),
            Ok(Err(e)) => Err(StageError::from_prepare(&e, opens_storage)),
            Err(e) => {
                tracing::error!(error = %e, "efficiency policy staging task failed");
                Err(StageError::Failed(NOT_ACTIVATED.to_owned()))
            }
        }
    }

    /// Store (`Some`) or drop (`None`) the console override.
    async fn persist(&self, admin_override: Option<EfficiencyConfig>) -> Result<(), String> {
        let store = Arc::clone(&self.store);
        let saved = tokio::task::spawn_blocking(move || match admin_override {
            Some(config) => store.save_efficiency(&config),
            None => store.clear_efficiency(),
        })
        .await;
        match saved {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => {
                tracing::warn!(error = %e, "efficiency settings were not saved");
                Err(NOT_SAVED.to_owned())
            }
            Err(e) => {
                tracing::error!(error = %e, "efficiency settings save task failed");
                Err(NOT_SAVED.to_owned())
            }
        }
    }

    /// Why `config` cannot be enabled on this gateway, when summarization is part of it and its
    /// model has no route and connection. No request is made to find out.
    fn summary_route_problem(&self, config: &EfficiencyConfig) -> Option<String> {
        let compaction = &config.compaction;
        if !compaction.enabled || compaction.strategy != CompactionStrategy::Summarize {
            return None;
        }
        let routing = self.routing.get()?;
        (!routing.can_serve(&compaction.summary.model)).then(|| SUMMARY_UNROUTABLE.to_owned())
    }

    fn warn_if_summary_unroutable(&self) {
        let live = self.runtime.snapshot();
        if let Some(problem) = self.summary_route_problem(&live.config) {
            tracing::warn!(
                problem = %problem,
                "efficiency policy cannot summarize until a route exists"
            );
        }
    }

    /// The `write` callback. The change runs as its own task: a console client that disconnects
    /// half way must not leave the stored override and the live policy disagreeing.
    fn write(
        self: &Arc<Self>,
        expected: u64,
        change: EfficiencyChange,
    ) -> PinBoxFuture<Result<EfficiencySettings, EfficiencyUpdateError>> {
        let this = Arc::clone(self);
        Box::pin(async move {
            match tokio::spawn(this.apply_change(expected, change)).await {
                Ok(outcome) => outcome,
                Err(e) => {
                    tracing::error!(error = %e, "efficiency update task failed");
                    Err(EfficiencyUpdateError::Failed(NOT_ACTIVATED.to_owned()))
                }
            }
        })
    }

    async fn apply_change(
        self: Arc<Self>,
        expected: u64,
        change: EfficiencyChange,
    ) -> Result<EfficiencySettings, EfficiencyUpdateError> {
        let _gate = self.gate.lock().await;
        let current = self.settings();
        if current.revision != expected {
            return Err(EfficiencyUpdateError::Conflict(Box::new(current)));
        }
        let (target, admin_override) = match change {
            EfficiencyChange::Save(config) => {
                config.validate().map_err(EfficiencyUpdateError::Invalid)?;
                if let Some(problem) = self.summary_route_problem(&config) {
                    return Err(EfficiencyUpdateError::Invalid(problem));
                }
                (config.clone(), Some(config))
            }
            EfficiencyChange::ClearOverride => (self.lock_state().file_defaults.clone(), None),
        };
        let prepared = self.stage(target).await?;
        // Persist before installing: the install cannot fail, the write can, and a policy that
        // went live but was not saved would vanish at the next restart.
        self.persist(admin_override.clone())
            .await
            .map_err(EfficiencyUpdateError::Failed)?;
        {
            let mut state = self.lock_state();
            self.runtime.install(prepared);
            state.revision += 1;
            state.admin_override = admin_override;
        }
        let updated = self.settings();
        log_policy(
            "efficiency policy changed from the console",
            updated.revision,
            updated.source,
            &updated.config,
        );
        Ok(updated)
    }

    /// The `invalidate_cache` callback: one tenant's entries, nobody else's.
    fn invalidate(self: &Arc<Self>, tenant: String) -> PinBoxFuture<Result<u64, String>> {
        let this = Arc::clone(self);
        Box::pin(async move {
            match this.runtime.invalidate_tenant(&tenant).await {
                Ok(removed) => {
                    tracing::info!(removed, "response cache invalidated for one tenant");
                    Ok(removed)
                }
                Err(VkdgError::ConfigInvalid { .. }) => Err(CACHE_OFF.to_owned()),
                Err(e) => {
                    tracing::warn!(error = %e, "response cache invalidation failed");
                    Err(CACHE_FAILED.to_owned())
                }
            }
        })
    }
}

/// A config reload staged by [`EfficiencyController::begin_reload`]. Holds the control lock.
/// `commit` publishes it once the rest of the reload has been applied; dropping it abandons the
/// policy change and leaves everything as it was.
#[must_use = "dropping a Reload abandons the policy change; call commit"]
pub struct Reload<'a> {
    controller: &'a EfficiencyController,
    _gate: tokio::sync::MutexGuard<'a, ()>,
    /// The file's new policy, when it changed.
    file_defaults: Option<EfficiencyConfig>,
    /// The resources of the new live policy, when the file's policy becomes the live one.
    prepared: Option<Arc<EfficiencySnapshot>>,
}

impl Reload<'_> {
    /// Make the staged policy live. Nothing here can fail: whatever could was done while staging.
    pub fn commit(self) {
        {
            let mut state = self.controller.lock_state();
            if let Some(defaults) = self.file_defaults {
                state.file_defaults = defaults;
            }
            if let Some(prepared) = self.prepared {
                state.revision += 1;
                log_policy(
                    "efficiency policy reloaded from the config file",
                    state.revision,
                    EfficiencySource::File,
                    &prepared.config,
                );
                self.controller.runtime.install(prepared);
            }
        }
        self.controller.warn_if_summary_unroutable();
    }
}

/// Starts above anything an earlier process handed out, so a console page loaded before a
/// restart conflicts instead of matching a counter that began again at 1.
fn revision_seed() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| u64::try_from(elapsed.as_millis()).ok())
        .map_or(1, |millis| millis.max(1))
}

/// Which policy is live and why, as switches only: no path, model name or limit is logged.
fn log_policy(message: &str, revision: u64, source: EfficiencySource, config: &EfficiencyConfig) {
    tracing::info!(
        revision,
        ?source,
        response_cache = config.response_cache.enabled,
        dedup = config.dedup.enabled,
        compression = config.compression.enabled,
        compaction = config.compaction.enabled,
        "{message}"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(edit: impl FnOnce(&mut EfficiencyConfig)) -> EfficiencyConfig {
        let mut config = EfficiencyConfig::default();
        edit(&mut config);
        config
    }

    fn controller_over(
        store: &Arc<GatewayStore>,
        file: &EfficiencyConfig,
        revision: u64,
    ) -> Arc<EfficiencyController> {
        Arc::new(EfficiencyController::open_at(Arc::clone(store), file, revision).unwrap())
    }

    /// A snapshot whose file section holds `efficiency`.
    fn snapshot_with(efficiency: EfficiencyConfig) -> ConfigSnapshot {
        let mut gateway = (*ConfigSnapshot::default_empty().gateway).clone();
        gateway.efficiency = efficiency;
        ConfigSnapshot::build(1, gateway).unwrap()
    }

    fn snapshot_from_yaml(yaml: &str) -> ConfigSnapshot {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        std::fs::write(&path, yaml).unwrap();
        vkdg_config::load_and_validate(path.to_str().unwrap(), 1).unwrap()
    }

    /// A cache path no database can be opened at: its parent is a regular file.
    fn unopenable_cache_path(dir: &tempfile::TempDir) -> String {
        let blocker = dir.path().join("blocker");
        std::fs::write(&blocker, b"not a directory").unwrap();
        blocker.join("cache.db").to_string_lossy().into_owned()
    }

    /// Makes every later write of the console override fail, the way a full disk or a damaged
    /// database would: the table that holds it is gone.
    fn break_store(db: &std::path::Path) {
        rusqlite::Connection::open(db)
            .unwrap()
            .execute_batch("DROP TABLE meta")
            .unwrap();
    }

    // Refutes losing a console save on restart, and the file's policy outranking the save after
    // it.
    #[tokio::test]
    async fn a_saved_override_survives_a_restart_and_outranks_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("gateway.db");
        let saved = policy(|c| {
            c.dedup.enabled = true;
            c.response_cache.enabled = true;
        });

        let first = controller_over(
            &Arc::new(GatewayStore::open(&db).unwrap()),
            &EfficiencyConfig::default(),
            10,
        );
        assert_eq!(
            first.settings(),
            EfficiencySettings {
                revision: 10,
                source: EfficiencySource::File,
                config: EfficiencyConfig::default(),
            }
        );
        let after = (first.admin_control().write)(10, EfficiencyChange::Save(saved.clone()))
            .await
            .unwrap();
        assert_eq!(
            (after.revision, after.source, &after.config),
            (11, EfficiencySource::Admin, &saved)
        );
        drop(first);

        // A new process whose file asks for something else entirely.
        let file = policy(|c| c.compression.enabled = true);
        let second = controller_over(&Arc::new(GatewayStore::open(&db).unwrap()), &file, 500);
        let live = second.settings();
        assert_eq!((live.revision, live.source), (500, EfficiencySource::Admin));
        assert_eq!(live.config, saved);
    }

    // Refutes `ClearOverride` restoring the file policy seen at startup, a reload replacing the
    // console's override, and a reload that changes nothing visible still moving the revision
    // (which would turn every console edit of a connection into a conflict for open forms).
    #[tokio::test]
    async fn clear_restores_the_latest_file_policy_and_reloads_leave_the_override_alone() {
        let store = Arc::new(GatewayStore::in_memory().unwrap());
        let ctl = controller_over(&store, &EfficiencyConfig::default(), 1);
        let control = ctl.admin_control();
        let saved = policy(|c| c.dedup.enabled = true);
        (control.write)(1, EfficiencyChange::Save(saved.clone()))
            .await
            .unwrap();

        // The file is edited while the override is live: remembered, not applied.
        let edited_file = policy(|c| c.compression.enabled = true);
        ctl.begin_reload(&snapshot_with(edited_file.clone()))
            .await
            .expect("staged")
            .commit();
        let live = ctl.settings();
        assert_eq!(
            (live.revision, live.source, &live.config),
            (2, EfficiencySource::Admin, &saved)
        );

        // A connection edit republishes the same file section: nothing is rebuilt.
        let before = ctl.runtime().snapshot();
        ctl.begin_reload(&snapshot_with(edited_file.clone()))
            .await
            .expect("staged")
            .commit();
        assert!(Arc::ptr_eq(&before, &ctl.runtime().snapshot()));
        assert_eq!(ctl.settings().revision, 2);

        let cleared = (control.write)(2, EfficiencyChange::ClearOverride)
            .await
            .unwrap();
        assert_eq!(
            (cleared.revision, cleared.source, &cleared.config),
            (3, EfficiencySource::File, &edited_file)
        );
        assert_eq!(store.load_efficiency().unwrap(), None);
    }

    // Refutes check-then-act without a lock (both racers succeed and the last write wins
    // silently) and a page that still holds the old revision being accepted after the race.
    #[tokio::test]
    async fn racing_and_stale_revisions_conflict_without_side_effects() {
        let store = Arc::new(GatewayStore::in_memory().unwrap());
        let ctl = controller_over(&store, &EfficiencyConfig::default(), 5);
        let control = ctl.admin_control();
        let a = policy(|c| c.dedup.enabled = true);
        let b = policy(|c| c.compression.enabled = true);

        let (first, second) = tokio::join!(
            (control.write)(5, EfficiencyChange::Save(a)),
            (control.write)(5, EfficiencyChange::Save(b)),
        );
        let (winner, loser) = match (first, second) {
            (Ok(w), Err(l)) | (Err(l), Ok(w)) => (w, l),
            other => panic!("exactly one writer must win: {other:?}"),
        };
        assert_eq!(winner.revision, 6);
        assert_eq!(
            loser,
            EfficiencyUpdateError::Conflict(Box::new(winner.clone()))
        );
        assert_eq!(
            store.load_efficiency().unwrap(),
            Some(winner.config.clone())
        );

        let stale = (control.write)(5, EfficiencyChange::ClearOverride).await;
        assert_eq!(
            stale,
            Err(EfficiencyUpdateError::Conflict(Box::new(winner.clone())))
        );
        assert_eq!(ctl.settings(), winner);
    }

    // Refutes saving before the resources exist (the next restart would fail on the saved
    // override), spending a revision on a refusal, leaking the path into the console's message,
    // and a refusal that leaves the lock held.
    #[tokio::test]
    async fn an_unopenable_cache_path_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(GatewayStore::in_memory().unwrap());
        let ctl = controller_over(&store, &EfficiencyConfig::default(), 1);
        let control = ctl.admin_control();
        let before = ctl.settings();
        let bad = policy(|c| {
            c.response_cache.enabled = true;
            c.response_cache.path = Some(unopenable_cache_path(&dir));
        });

        let refused = (control.write)(1, EfficiencyChange::Save(bad))
            .await
            .unwrap_err();
        let text = match refused {
            EfficiencyUpdateError::Invalid(text) => text,
            other => panic!("an unusable path is the operator's to fix: {other:?}"),
        };
        assert!(!text.contains("blocker"), "{text}");
        assert_eq!(ctl.settings(), before);
        assert_eq!(store.load_efficiency().unwrap(), None);

        let fine = policy(|c| c.dedup.enabled = true);
        let saved = (control.write)(1, EfficiencyChange::Save(fine))
            .await
            .unwrap();
        assert_eq!(saved.revision, 2);
    }

    // Refutes installing before the save succeeds (the live policy would then vanish at the
    // next restart) and a failed clear falling back to the file's policy while the override is
    // still what a restart applies: a refused write must leave the revision, the live policy
    // and its resources exactly as they were.
    #[tokio::test]
    async fn a_failed_save_leaves_the_live_policy_and_resources_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("gateway.db");
        let ctl = controller_over(
            &Arc::new(GatewayStore::open(&db).unwrap()),
            &EfficiencyConfig::default(),
            1,
        );
        let control = ctl.admin_control();
        let saved = policy(|c| c.dedup.enabled = true);
        (control.write)(1, EfficiencyChange::Save(saved))
            .await
            .unwrap();
        let settings = ctl.settings();
        let live = ctl.runtime().snapshot();

        break_store(&db);

        let other = policy(|c| c.compression.enabled = true);
        let save = (control.write)(2, EfficiencyChange::Save(other)).await;
        assert_eq!(
            save,
            Err(EfficiencyUpdateError::Failed(NOT_SAVED.to_owned()))
        );
        let clear = (control.write)(2, EfficiencyChange::ClearOverride).await;
        assert_eq!(
            clear,
            Err(EfficiencyUpdateError::Failed(NOT_SAVED.to_owned()))
        );

        assert_eq!(ctl.settings(), settings);
        assert!(Arc::ptr_eq(&live, &ctl.runtime().snapshot()));
    }

    // Refutes startup swallowing a saved policy it cannot use. Falling back to the file's policy
    // would quietly undo what the operator switched on or off, and starting with a half-built
    // one would hide that the saved policy is not what runs.
    #[tokio::test]
    async fn startup_refuses_a_saved_policy_it_cannot_read_or_activate() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("gateway.db");
        let store = Arc::new(GatewayStore::open(&db).unwrap());
        let file = EfficiencyConfig::default();

        // A policy this version no longer decodes.
        rusqlite::Connection::open(&db)
            .unwrap()
            .execute(
                "INSERT INTO meta (key, value) VALUES ('efficiency', ?1)",
                ["{\"retired\":true}"],
            )
            .unwrap();
        let unreadable = EfficiencyController::open_at(Arc::clone(&store), &file, 1)
            .err()
            .expect("an unreadable override must stop startup");
        assert!(
            unreadable.to_string().contains("gateway store"),
            "{unreadable}"
        );

        // One that decodes and validates, but whose cache cannot be opened.
        let unusable = policy(|c| {
            c.response_cache.enabled = true;
            c.response_cache.path = Some(unopenable_cache_path(&dir));
        });
        store.save_efficiency(&unusable).unwrap();
        let refused = EfficiencyController::open_at(store, &file, 1)
            .err()
            .expect("an unusable override must stop startup");
        assert!(
            refused.to_string().contains("saved from the console"),
            "{refused}"
        );
    }

    // Refutes adopting a reloaded policy before its resources exist: the old policy keeps
    // running, the file defaults do not move, and the lock is free for the next change.
    #[tokio::test]
    async fn a_reload_with_an_unopenable_cache_keeps_the_old_policy() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(GatewayStore::in_memory().unwrap());
        let file = EfficiencyConfig::default();
        let ctl = controller_over(&store, &file, 1);
        let before = ctl.settings();
        let bad = policy(|c| {
            c.response_cache.enabled = true;
            c.response_cache.path = Some(unopenable_cache_path(&dir));
        });

        assert!(ctl.preflight_file(&bad).await.is_err());
        let refused = ctl
            .begin_reload(&snapshot_with(bad))
            .await
            .err()
            .expect("the reload must be refused");
        assert!(!refused.contains("blocker"), "{refused}");
        assert_eq!(ctl.settings(), before);
        assert_eq!(ctl.lock_state().file_defaults, file);

        let good = policy(|c| c.dedup.enabled = true);
        ctl.begin_reload(&snapshot_with(good.clone()))
            .await
            .expect("staged")
            .commit();
        let live = ctl.settings();
        assert_eq!(
            (live.revision, live.source, &live.config),
            (2, EfficiencySource::File, &good)
        );
    }

    /// Tries to enable summarization on a gateway whose connections and routes are `yaml`.
    async fn enable_summarization(
        yaml: &str,
    ) -> (
        Result<EfficiencySettings, EfficiencyUpdateError>,
        Arc<EfficiencyController>,
    ) {
        let snap = snapshot_from_yaml(yaml);
        let ctl = controller_over(
            &Arc::new(GatewayStore::in_memory().unwrap()),
            &EfficiencyConfig::default(),
            1,
        );
        ctl.bind_routing(
            Arc::new(VkdgRouter::new(snap.routes.as_ref().clone())),
            Arc::new(ConnectionCatalog::new(snap.connections.as_ref().clone())),
        );
        let summarize = policy(|c| {
            c.compaction.enabled = true;
            c.compaction.strategy = CompactionStrategy::Summarize;
            c.compaction.summary.model = "claude-haiku-4-5-20251001".to_owned();
        });
        let outcome = (ctl.admin_control().write)(1, EfficiencyChange::Save(summarize)).await;
        (outcome, ctl)
    }

    // Refutes enabling summarization for a model nothing can serve. A route that matches the
    // model is final, so a sibling connection that serves it does not make it usable; with no
    // route at all, any connection serving the model does.
    #[tokio::test]
    async fn summarization_needs_a_route_that_can_serve_its_model() {
        const CONNECTIONS: &str = r#"listen: 0.0.0.0:8080
connections:
  - id: c-gpt
    provider: openai
    auth: { type: api_key, env_var: K }
    models: ["gpt-*"]
  - id: c-claude
    provider: anthropic
    auth: { type: api_key, env_var: K }
    models: ["claude-*"]
"#;
        let routed_elsewhere = format!(
            r#"{CONNECTIONS}routes:
  - id: r
    match_models: ["claude-*"]
    strategy: round_robin
    targets: [c-gpt]
"#
        );
        let (outcome, ctl) = enable_summarization(&routed_elsewhere).await;
        assert_eq!(
            outcome,
            Err(EfficiencyUpdateError::Invalid(
                SUMMARY_UNROUTABLE.to_owned()
            ))
        );
        assert_eq!(ctl.settings().revision, 1);

        let (outcome, _) = enable_summarization(&format!("{CONNECTIONS}routes: []\n")).await;
        assert_eq!(outcome.unwrap().revision, 2);
    }

    // Refutes an invalidation that reports success, or leaks internals, while no cache runs.
    #[tokio::test]
    async fn cache_invalidation_reports_a_disabled_cache_and_counts_an_enabled_one() {
        let store = Arc::new(GatewayStore::in_memory().unwrap());
        let ctl = controller_over(&store, &EfficiencyConfig::default(), 1);
        let control = ctl.admin_control();
        assert_eq!(
            (control.invalidate_cache)("tenant-a".to_owned()).await,
            Err("response cache is not enabled".to_owned())
        );

        let on = policy(|c| c.response_cache.enabled = true);
        (control.write)(1, EfficiencyChange::Save(on))
            .await
            .unwrap();
        assert_eq!(
            (control.invalidate_cache)("tenant-a".to_owned()).await,
            Ok(0)
        );
    }
}
