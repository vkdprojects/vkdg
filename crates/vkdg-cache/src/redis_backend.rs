//! Redis-backed exact-match cache.
//!
//! Activated with feature flag `redis` on vkdg-cache.
//! Compatible with Redis, Valkey, and `DragonflyDB` (all Redis-compatible).
//!
//! Layout under a key prefix (default `vkdg:cache`):
//!
//! - `<prefix>:e:<key>`: the entry as JSON. Always written with a Redis TTL, so no
//!   entry outlives its expiry and a restart never revives an expired answer.
//! - `<prefix>:t:<tag>`: a sorted set of one tenant's entry keys scored by expiry
//!   time. `<tag>` is a digest of the tenant id, so a tenant name can never act as
//!   a glob pattern. The set is what makes `invalidate_tenant` exact; it is pruned
//!   on every store and expires on its own a day after the last one.
//!
//! Capacity beyond TTL is the server's job (`maxmemory` and an eviction policy):
//! the gateway cannot see other tenants of a shared Redis.

use async_trait::async_trait;
use redis::AsyncCommands as _;
use sha2::{Digest, Sha256};
use vkdg_core::VkdgError;

use crate::backend::{CacheBackend, CacheEntry, CacheResult, DEFAULT_TTL_SECS};

/// How long a tenant index outlives its last write. Entry TTLs are validated to
/// stay under a day, so a day and a half leaves every member's entry gone first.
const INDEX_TTL_SECS: i64 = 129_600;

/// Keys per `DEL`/`ZREM`/`SCAN` round trip.
const BATCH: usize = 500;

pub struct RedisExactCache {
    client: redis::Client,
    key_prefix: String,
}

impl RedisExactCache {
    /// Create a new `RedisExactCache`.
    ///
    /// `redis_url` follows the `redis://[user:pass@]host[:port][/db]` format.
    /// `key_prefix` defaults to `"vkdg:cache"` when `None`.
    pub fn new(redis_url: &str, key_prefix: Option<&str>) -> Result<Self, VkdgError> {
        let client = redis::Client::open(redis_url).map_err(|e| redis_err("connect", &e))?;
        Ok(Self {
            client,
            key_prefix: key_prefix.unwrap_or("vkdg:cache").to_string(),
        })
    }

    fn entry_key(&self, key: &str) -> String {
        format!("{}:e:{key}", self.key_prefix)
    }

    fn tenant_index(&self, tenant_id: &str) -> String {
        format!(
            "{}:t:{:x}",
            self.key_prefix,
            Sha256::digest(tenant_id.as_bytes())
        )
    }

    async fn connection(&self) -> Result<redis::aio::MultiplexedConnection, VkdgError> {
        self.client
            .get_multiplexed_async_connection()
            .await
            .map_err(|e| redis_err("connection", &e))
    }

    /// Delete every key of one kind (`e` entries or `t` tenant indexes) under the
    /// prefix; returns how many were deleted.
    async fn delete_all_of(
        &self,
        conn: &mut redis::aio::MultiplexedConnection,
        kind: &str,
    ) -> Result<u64, VkdgError> {
        let pattern = format!("{}:{kind}:*", glob_escape(&self.key_prefix));
        let mut cursor = 0_u64;
        let mut deleted = 0_u64;
        loop {
            let (next, keys): (u64, Vec<String>) = redis::cmd("SCAN")
                .arg(cursor)
                .arg("MATCH")
                .arg(&pattern)
                .arg("COUNT")
                .arg(BATCH)
                .query_async(conn)
                .await
                .map_err(|e| redis_err("scan", &e))?;
            if !keys.is_empty() {
                let removed: u64 = conn.del(&keys).await.map_err(|e| redis_err("del", &e))?;
                deleted += removed;
            }
            if next == 0 {
                return Ok(deleted);
            }
            cursor = next;
        }
    }
}

#[async_trait]
impl CacheBackend for RedisExactCache {
    fn name(&self) -> &'static str {
        "redis-exact"
    }

    async fn lookup(&self, key: &str) -> Result<CacheResult, VkdgError> {
        let mut conn = self.connection().await?;
        let json: Option<String> = conn
            .get(self.entry_key(key))
            .await
            .map_err(|e| redis_err("get", &e))?;
        match json {
            None => Ok(CacheResult::Miss),
            Some(json) => {
                let entry: CacheEntry = serde_json::from_str(&json)
                    .map_err(|e| VkdgError::Internal(format!("response cache decode: {e}")))?;
                Ok(CacheResult::Hit(entry))
            }
        }
    }

    async fn store(&self, key: &str, entry: CacheEntry) -> Result<(), VkdgError> {
        let ttl = u64::from(entry.ttl_secs.unwrap_or(DEFAULT_TTL_SECS).max(1));
        let now = unix_secs();
        let mut entry = entry;
        entry.cached_at_secs = now;
        let json = serde_json::to_string(&entry)
            .map_err(|e| VkdgError::Internal(format!("response cache encode: {e}")))?;
        let entry_key = self.entry_key(key);
        let index = self.tenant_index(&entry.tenant_id);
        let mut conn = self.connection().await?;
        let _: () = conn
            .set_ex(&entry_key, json, ttl)
            .await
            .map_err(|e| redis_err("set", &e))?;
        let _: () = conn
            .zadd(&index, key, now + ttl)
            .await
            .map_err(|e| redis_err("index add", &e))?;
        // Members whose entries have expired are dead weight; drop them now.
        let _: () = conn
            .zrembyscore(&index, "-inf", now)
            .await
            .map_err(|e| redis_err("index prune", &e))?;
        let _: () = conn
            .expire(&index, INDEX_TTL_SECS)
            .await
            .map_err(|e| redis_err("index expire", &e))?;
        Ok(())
    }

    async fn invalidate_tenant(&self, tenant_id: &str) -> Result<u64, VkdgError> {
        let mut conn = self.connection().await?;
        let index = self.tenant_index(tenant_id);
        let members: Vec<String> = conn
            .zrange(&index, 0, -1)
            .await
            .map_err(|e| redis_err("index read", &e))?;
        let mut deleted = 0_u64;
        for chunk in members.chunks(BATCH) {
            let keys: Vec<String> = chunk.iter().map(|m| self.entry_key(m)).collect();
            let removed: u64 = conn.del(&keys).await.map_err(|e| redis_err("del", &e))?;
            deleted += removed;
            // Only what was read is removed: an entry stored since stays indexed.
            let _: () = conn
                .zrem(&index, chunk)
                .await
                .map_err(|e| redis_err("index remove", &e))?;
        }
        Ok(deleted)
    }

    async fn invalidate_all(&self) -> Result<u64, VkdgError> {
        let mut conn = self.connection().await?;
        let deleted = self.delete_all_of(&mut conn, "e").await?;
        self.delete_all_of(&mut conn, "t").await?;
        Ok(deleted)
    }
}

/// `text` as a literal inside a Redis glob pattern.
fn glob_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if matches!(c, '\\' | '*' | '?' | '[' | ']') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

fn unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn redis_err(op: &str, e: &redis::RedisError) -> VkdgError {
    VkdgError::Internal(format!("response cache redis {op}: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cache(prefix: &str) -> RedisExactCache {
        RedisExactCache {
            client: redis::Client::open("redis://127.0.0.1/").unwrap(),
            key_prefix: prefix.into(),
        }
    }

    // Plausible wrong impl: the prefix is ignored and two deployments sharing a
    // Redis read each other's answers.
    #[test]
    fn entry_keys_carry_the_prefix() {
        assert_eq!(
            cache("vkdg:cache").entry_key("v1:abc"),
            "vkdg:cache:e:v1:abc"
        );
        assert_eq!(cache("test:ns").entry_key("v1:x"), "test:ns:e:v1:x");
    }

    // Plausible wrong impl: the tenant id is used raw, so a tenant named `*`
    // turns its own invalidation into a pattern over everyone's keys.
    #[test]
    fn tenant_index_hides_the_tenant_name_and_separates_tenants() {
        let c = cache("vkdg:cache");
        let a = c.tenant_index("tenant-a");
        assert!(a.starts_with("vkdg:cache:t:"));
        assert!(!a.contains("tenant-a"));
        assert_ne!(a, c.tenant_index("tenant-b"));
        assert_eq!(a, c.tenant_index("tenant-a"));
        assert!(!c.tenant_index("*").ends_with('*'));
    }

    // Plausible wrong impl: a prefix with glob characters widens `invalidate_all`
    // to keys it does not own.
    #[test]
    fn glob_metacharacters_in_the_prefix_are_literal() {
        assert_eq!(glob_escape("vkdg:cache"), "vkdg:cache");
        assert_eq!(glob_escape("a*b?c[d]e\\f"), "a\\*b\\?c\\[d\\]e\\\\f");
    }

    #[test]
    fn name_is_redis_exact() {
        assert_eq!(cache("vkdg:cache").name(), "redis-exact");
    }
}
