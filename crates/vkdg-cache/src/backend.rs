//! `CacheBackend` trait -- the extension point for all cache plugins.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use vkdg_core::VkdgError;

/// Seconds an entry lives when it names no TTL. No backend keeps an entry forever.
pub const DEFAULT_TTL_SECS: u32 = 300;

/// One stored response.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CacheEntry {
    /// The client-facing response body, byte for byte.
    pub response_json: String,
    pub model: String,
    /// Owner of the entry: what [`CacheBackend::invalidate_tenant`] matches.
    /// A backend must persist it with the entry, or invalidation finds nothing.
    #[serde(default)]
    pub tenant_id: String,
    /// Unix seconds the entry was stored. The backend stamps it on `store` and
    /// reports it on `lookup`.
    pub cached_at_secs: u64,
    /// Seconds the entry stays valid from the moment it is stored;
    /// `None` = [`DEFAULT_TTL_SECS`].
    pub ttl_secs: Option<u32>,
    /// "exact" | "semantic"
    pub cache_type: String,
    pub hit_score: Option<f32>,
}

impl CacheEntry {
    /// An exact-match entry ready for [`CacheBackend::store`].
    #[must_use]
    pub fn exact(tenant_id: &str, model: &str, response_json: String, ttl_secs: u32) -> Self {
        Self {
            response_json,
            model: model.to_owned(),
            tenant_id: tenant_id.to_owned(),
            cached_at_secs: 0,
            ttl_secs: Some(ttl_secs),
            cache_type: "exact".to_owned(),
            hit_score: None,
        }
    }
}

#[derive(Debug)]
pub enum CacheResult {
    Hit(CacheEntry),
    Miss,
}

/// A store of finished responses, keyed by the digest `cache_key` derives.
///
/// The key already covers tenant, client key, model, dialect and the whole
/// request, so a backend never inspects it: it only has to keep the entry
/// retrievable by key until its TTL ends, and findable by tenant for
/// invalidation. Who may read or write the cache is the gateway's policy, not the
/// backend's.
#[async_trait]
pub trait CacheBackend: Send + Sync {
    fn name(&self) -> &str;

    /// A live entry for `key`, or `Miss`. An expired entry is a `Miss`.
    async fn lookup(&self, key: &str) -> Result<CacheResult, VkdgError>;

    /// Keep `entry` under `key` for its TTL, replacing any entry already there.
    async fn store(&self, key: &str, entry: CacheEntry) -> Result<(), VkdgError>;

    /// Delete every entry stored for `tenant_id`; returns how many.
    async fn invalidate_tenant(&self, tenant_id: &str) -> Result<u64, VkdgError>;

    /// Delete every entry of every tenant; returns how many.
    ///
    /// Optional: a backend that cannot enumerate its entries (a WASM plugin
    /// exposes only per-tenant invalidation) keeps this default, which says so.
    async fn invalidate_all(&self) -> Result<u64, VkdgError> {
        Err(VkdgError::CapabilityUnsupported {
            capability: format!("{} cache invalidate_all", self.name()),
        })
    }
}
