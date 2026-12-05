//! Opt-in efficiency features and the state they share across requests.
//!
//! [`EfficiencyRuntime`] owns one immutable [`EfficiencySnapshot`] at a time:
//! the validated config plus the resources it needs (the response cache, the
//! dedup table, the prefix warm-up table, the compression and summary runtimes). A
//! request takes the snapshot once and keeps it for its whole life, so a reload
//! never changes policy under a request that is already running.
//!
//! A reload is two steps so that nothing half-applied is ever visible:
//! [`prepare`](EfficiencyRuntime::prepare) validates the new config and builds
//! its resources off to the side (reusing every live resource whose own config did
//! not change), and [`install`](EfficiencyRuntime::install) publishes the result
//! atomically and cannot fail. `prepare` is blocking (it can open a SQLite file);
//! run it from a blocking context, never on the request path.

mod eligibility;
mod flow;

#[cfg(test)]
mod tests;

use std::path::Path;
use std::sync::Arc;

use parking_lot::RwLock;
use vkdg_cache::{CacheBackend, CacheLimits, SqliteExactCache};
use vkdg_core::efficiency::{EfficiencyConfig, ResponseCacheConfig};
use vkdg_core::VkdgError;

use crate::compression::CompressionRuntime;
use crate::dedup::DedupTable;
use crate::pipeline::summary::SummaryRuntime;
use crate::pipeline::warmup::PrefixWarmup;

pub(crate) use flow::{Flow, Gate};

/// `hit` when the response came from the response cache, `miss` when the cache
/// was consulted and the request went upstream.
pub const CACHE_HEADER: &str = "x-vkdg-cache";

/// `leader` for the request that ran upstream while others waited on it,
/// `follower` for a request answered with a concurrent identical request's result.
pub const DEDUP_HEADER: &str = "x-vkdg-dedup";

/// The efficiency policy and resources one request runs under.
pub struct EfficiencySnapshot {
    pub config: EfficiencyConfig,
    /// Present exactly when `config.response_cache.enabled`.
    pub cache: Option<Arc<dyn CacheBackend>>,
    /// Present exactly when `config.dedup.enabled`.
    pub dedup: Option<Arc<DedupTable>>,
    /// Present exactly when `config.prefix_warmup.enabled`.
    pub warmup: Option<Arc<PrefixWarmup>>,
    pub(crate) compression: Arc<CompressionRuntime>,
    pub(crate) summary: Arc<SummaryRuntime>,
    /// `cache`, kept concrete so a reload can give the same entries new limits
    /// instead of opening the storage again.
    sqlite: Option<Arc<SqliteExactCache>>,
}

/// The live [`EfficiencySnapshot`] and the resources that outlive any one of them.
pub struct EfficiencyRuntime {
    live: RwLock<Arc<EfficiencySnapshot>>,
    /// One table for the runtime's life: flights in progress survive a reload (and
    /// toggling dedup off and on), so their followers are not orphaned.
    dedup: Arc<DedupTable>,
}

impl EfficiencyRuntime {
    /// Validate `config` and build everything it needs. Blocking when the response
    /// cache is enabled (opens its storage).
    pub fn new(config: EfficiencyConfig) -> Result<Self, VkdgError> {
        let dedup = Arc::new(DedupTable::new());
        let snapshot = build(config, None, &dedup)?;
        Ok(Self {
            live: RwLock::new(Arc::new(snapshot)),
            dedup,
        })
    }

    /// The live snapshot. Hold it for the whole request.
    pub fn snapshot(&self) -> Arc<EfficiencySnapshot> {
        Arc::clone(&self.live.read())
    }

    /// Validate `config` and build its resources without changing what requests
    /// see, reusing every live resource whose config is unchanged: the cache
    /// storage while `path` stays the same (new limits apply to the same entries),
    /// the dedup table always, the prefix warm-up table, the compression and
    /// summary runtimes while their own sections stay the same. Blocking.
    ///
    /// # Errors
    /// `ConfigInvalid { field: "efficiency" }` for a config that fails validation;
    /// `Internal` when the cache storage cannot be opened.
    pub fn prepare(&self, config: EfficiencyConfig) -> Result<Arc<EfficiencySnapshot>, VkdgError> {
        let current = self.snapshot();
        build(config, Some(&current), &self.dedup).map(Arc::new)
    }

    /// Publish a snapshot from [`prepare`](Self::prepare). Infallible and
    /// non-blocking; requests already running keep the snapshot they hold.
    pub fn install(&self, prepared: Arc<EfficiencySnapshot>) {
        *self.live.write() = prepared;
    }

    /// [`prepare`](Self::prepare) then [`install`](Self::install).
    pub fn replace(&self, config: EfficiencyConfig) -> Result<(), VkdgError> {
        self.install(self.prepare(config)?);
        Ok(())
    }

    /// Delete every cached response of `tenant_id`; returns how many.
    ///
    /// # Errors
    /// `ConfigInvalid { field: "efficiency.response_cache" }` while the cache is
    /// disabled: a disabled cache is not opened, so nothing could be deleted and a
    /// silent `Ok(0)` would mislead.
    pub async fn invalidate_tenant(&self, tenant_id: &str) -> Result<u64, VkdgError> {
        self.cache()?.invalidate_tenant(tenant_id).await
    }

    /// Delete every cached response of every tenant; returns how many. Same
    /// errors as [`invalidate_tenant`](Self::invalidate_tenant).
    pub async fn invalidate_all(&self) -> Result<u64, VkdgError> {
        self.cache()?.invalidate_all().await
    }

    fn cache(&self) -> Result<Arc<dyn CacheBackend>, VkdgError> {
        self.snapshot()
            .cache
            .clone()
            .ok_or_else(|| VkdgError::ConfigInvalid {
                field: "efficiency.response_cache".into(),
                message: "the response cache is disabled".into(),
            })
    }
}

/// Everything off, nothing opened: the runtime for pipelines that do not use the
/// efficiency features (tests and partial pipelines).
impl Default for EfficiencyRuntime {
    fn default() -> Self {
        let config = EfficiencyConfig::default();
        let snapshot = EfficiencySnapshot {
            compression: Arc::new(CompressionRuntime::new(&config.compression)),
            summary: Arc::new(SummaryRuntime::new(&config.compaction.summary)),
            cache: None,
            dedup: None,
            warmup: None,
            sqlite: None,
            config,
        };
        Self {
            live: RwLock::new(Arc::new(snapshot)),
            dedup: Arc::new(DedupTable::new()),
        }
    }
}

fn build(
    config: EfficiencyConfig,
    previous: Option<&EfficiencySnapshot>,
    dedup: &Arc<DedupTable>,
) -> Result<EfficiencySnapshot, VkdgError> {
    config
        .validate()
        .map_err(|message| VkdgError::ConfigInvalid {
            field: "efficiency".into(),
            message,
        })?;
    let sqlite = if config.response_cache.enabled {
        Some(open_cache(&config.response_cache, previous)?)
    } else {
        None
    };
    let compression = match previous {
        Some(p) if p.config.compression == config.compression => Arc::clone(&p.compression),
        _ => Arc::new(CompressionRuntime::new(&config.compression)),
    };
    let summary = match previous {
        Some(p) if p.config.compaction.summary == config.compaction.summary => {
            Arc::clone(&p.summary)
        }
        _ => Arc::new(SummaryRuntime::new(&config.compaction.summary)),
    };
    // The table's limits are fixed when it is built, so it lives on only while its own
    // section is unchanged: flights in progress then survive the reload, and a changed
    // section gets a fresh table (requests already running keep the one they hold).
    let warmup = config.prefix_warmup.enabled.then(|| {
        previous
            .filter(|p| p.config.prefix_warmup == config.prefix_warmup)
            .and_then(|p| p.warmup.clone())
            .unwrap_or_else(|| Arc::new(PrefixWarmup::new(&config.prefix_warmup)))
    });
    Ok(EfficiencySnapshot {
        cache: sqlite
            .as_ref()
            .map(|cache| Arc::clone(cache) as Arc<dyn CacheBackend>),
        dedup: config.dedup.enabled.then(|| Arc::clone(dedup)),
        warmup,
        sqlite,
        compression,
        summary,
        config,
    })
}

/// The cache storage for `config`: the live one under new limits when its `path`
/// did not change, otherwise a freshly opened one.
fn open_cache(
    config: &ResponseCacheConfig,
    previous: Option<&EfficiencySnapshot>,
) -> Result<Arc<SqliteExactCache>, VkdgError> {
    let limits = CacheLimits::from(config);
    if let Some(live) = previous
        .filter(|p| p.config.response_cache.path == config.path)
        .and_then(|p| p.sqlite.as_ref())
    {
        return Ok(Arc::new(live.with_limits(limits)));
    }
    let cache = match &config.path {
        Some(path) => SqliteExactCache::open(Path::new(path), limits)?,
        None => SqliteExactCache::in_memory(limits)?,
    };
    Ok(Arc::new(cache))
}
