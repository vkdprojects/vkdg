//! Cache plugin infrastructure for VKDG.
//!
//! `CacheBackend` is the extension point: any backend (SQLite, Redis, a WASM
//! plugin) implements it. The gateway derives one scoped key per request with
//! [`cache_key`], calls `lookup()` before the provider and `store()` after. Who may
//! read or write the cache (streaming, tools, thinking, multi-turn, `no_log` and
//! `x-vkdg-cache: none` all bypass it) is the gateway's policy in `vkdg-http`,
//! never a backend's.

pub mod backend;
pub mod exact;
pub mod key;
#[cfg(feature = "redis")]
pub mod redis_backend;

pub use backend::{CacheBackend, CacheEntry, CacheResult, DEFAULT_TTL_SECS};
pub use exact::{CacheLimits, SqliteExactCache};
pub use key::{cache_key, KeyScope};
#[cfg(feature = "redis")]
pub use redis_backend::RedisExactCache;
