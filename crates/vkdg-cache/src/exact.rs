//! SQLite-backed exact-match cache, bounded by entries, bytes and TTL.
//!
//! The default backend: a single SQLite file (or memory) with no infrastructure.
//! Entries expire at their TTL and the oldest are evicted first when the entry
//! or byte budget is exceeded, so the file cannot grow past `max_bytes` plus
//! SQLite's own page overhead.
//!
//! The file holds prompts' answers, so a persistent cache is created private
//! (directory `0700`, file `0600`) before anything is written.

use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use rusqlite::{params, Connection, OptionalExtension};
use tokio::task::spawn_blocking;
use vkdg_core::efficiency::ResponseCacheConfig;
use vkdg_core::VkdgError;

use crate::backend::{CacheBackend, CacheEntry, CacheResult, DEFAULT_TTL_SECS};

/// What one handle onto the cache may hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CacheLimits {
    pub max_entries: usize,
    /// Total bytes of stored responses, counting each entry's key, model and
    /// tenant text too.
    pub max_bytes: usize,
    /// Largest single response body.
    pub max_body_bytes: usize,
}

impl From<&ResponseCacheConfig> for CacheLimits {
    fn from(config: &ResponseCacheConfig) -> Self {
        Self {
            max_entries: config.max_entries,
            max_bytes: config.max_bytes,
            max_body_bytes: config.max_body_bytes,
        }
    }
}

/// A handle onto a SQLite response cache.
///
/// Handles are cheap to make: [`with_limits`](Self::with_limits) gives a new
/// handle the same storage under other limits, which is how a config reload
/// changes the budget without losing entries or disturbing requests that still
/// hold the old handle.
pub struct SqliteExactCache {
    storage: Arc<Mutex<Connection>>,
    limits: CacheLimits,
}

impl SqliteExactCache {
    /// Open (or create) the cache at `path`. Blocking: call from a blocking
    /// context, not from the async request path.
    pub fn open(path: &Path, limits: CacheLimits) -> Result<Self, VkdgError> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            create_private_dir(parent)?;
        }
        create_private_file(path)?;
        let conn = Connection::open(path).map_err(|e| db_err("open", &e))?;
        Self::init(conn, limits)
    }

    /// A cache that lives and dies with the process.
    pub fn in_memory(limits: CacheLimits) -> Result<Self, VkdgError> {
        let conn = Connection::open_in_memory().map_err(|e| db_err("open", &e))?;
        Self::init(conn, limits)
    }

    fn init(conn: Connection, limits: CacheLimits) -> Result<Self, VkdgError> {
        conn.execute_batch(
            "
            PRAGMA journal_mode=WAL;
            PRAGMA synchronous=NORMAL;
            CREATE TABLE IF NOT EXISTS response_cache (
                key        TEXT PRIMARY KEY,
                tenant_id  TEXT NOT NULL,
                model      TEXT NOT NULL,
                response   TEXT NOT NULL,
                size       INTEGER NOT NULL,
                cached_at  INTEGER NOT NULL,
                expires_at INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_response_cache_tenant ON response_cache(tenant_id);
            CREATE INDEX IF NOT EXISTS idx_response_cache_expiry ON response_cache(expires_at);
            ",
        )
        .map_err(|e| db_err("init", &e))?;
        Ok(Self {
            storage: Arc::new(Mutex::new(conn)),
            limits,
        })
    }

    /// Another handle onto the same entries with different limits.
    #[must_use]
    pub fn with_limits(&self, limits: CacheLimits) -> Self {
        Self {
            storage: Arc::clone(&self.storage),
            limits,
        }
    }

    #[must_use]
    pub const fn limits(&self) -> CacheLimits {
        self.limits
    }
}

#[async_trait]
impl CacheBackend for SqliteExactCache {
    fn name(&self) -> &'static str {
        "sqlite-exact"
    }

    async fn lookup(&self, key: &str) -> Result<CacheResult, VkdgError> {
        let storage = Arc::clone(&self.storage);
        let key = key.to_owned();
        blocking(move || {
            let conn = lock(&storage);
            let row = conn
                .query_row(
                    "SELECT tenant_id, model, response, cached_at, expires_at \
                     FROM response_cache WHERE key = ?1 AND expires_at > ?2",
                    params![key, unix_secs()],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, i64>(3)?,
                            row.get::<_, i64>(4)?,
                        ))
                    },
                )
                .optional()
                .map_err(|e| db_err("lookup", &e))?;
            Ok(match row {
                None => CacheResult::Miss,
                Some((tenant_id, model, response_json, cached_at, expires_at)) => {
                    CacheResult::Hit(CacheEntry {
                        response_json,
                        model,
                        tenant_id,
                        cached_at_secs: u64::try_from(cached_at).unwrap_or(0),
                        ttl_secs: Some(
                            u32::try_from(expires_at.saturating_sub(cached_at).max(0))
                                .unwrap_or(u32::MAX),
                        ),
                        cache_type: "exact".to_owned(),
                        hit_score: None,
                    })
                }
            })
        })
        .await
    }

    async fn store(&self, key: &str, entry: CacheEntry) -> Result<(), VkdgError> {
        let limits = self.limits;
        let size = entry_size(key, &entry);
        if entry.response_json.len() > limits.max_body_bytes || size > limits.max_bytes {
            return Err(VkdgError::ConfigInvalid {
                field: "efficiency.response_cache".into(),
                message: format!(
                    "a {}-byte response does not fit the entry limits ({} body, {} total)",
                    entry.response_json.len(),
                    limits.max_body_bytes,
                    limits.max_bytes
                ),
            });
        }
        let storage = Arc::clone(&self.storage);
        let key = key.to_owned();
        blocking(move || {
            let mut conn = lock(&storage);
            write_entry(&mut conn, &key, &entry, size, limits).map_err(|e| db_err("store", &e))
        })
        .await
    }

    async fn invalidate_tenant(&self, tenant_id: &str) -> Result<u64, VkdgError> {
        let storage = Arc::clone(&self.storage);
        let tenant_id = tenant_id.to_owned();
        blocking(move || {
            let conn = lock(&storage);
            let removed = conn
                .execute(
                    "DELETE FROM response_cache WHERE tenant_id = ?1",
                    params![tenant_id],
                )
                .map_err(|e| db_err("invalidate tenant", &e))?;
            Ok(removed as u64)
        })
        .await
    }

    async fn invalidate_all(&self) -> Result<u64, VkdgError> {
        let storage = Arc::clone(&self.storage);
        blocking(move || {
            let conn = lock(&storage);
            let removed = conn
                .execute("DELETE FROM response_cache", [])
                .map_err(|e| db_err("invalidate all", &e))?;
            Ok(removed as u64)
        })
        .await
    }
}

/// Bytes an entry is charged against `max_bytes`.
fn entry_size(key: &str, entry: &CacheEntry) -> usize {
    key.len() + entry.model.len() + entry.tenant_id.len() + entry.response_json.len()
}

/// Insert `entry`, drop what has expired, then evict oldest-first until the
/// entry and byte budgets hold. One transaction: a reader never sees the table
/// over budget, and a failure leaves it as it was.
fn write_entry(
    conn: &mut Connection,
    key: &str,
    entry: &CacheEntry,
    size: usize,
    limits: CacheLimits,
) -> rusqlite::Result<()> {
    let now = unix_secs();
    let ttl = i64::from(entry.ttl_secs.unwrap_or(DEFAULT_TTL_SECS).max(1));
    let tx = conn.transaction()?;
    tx.execute("DELETE FROM response_cache WHERE expires_at <= ?1", [now])?;
    // REPLACE gives the row a fresh rowid, so rowid order is store order.
    tx.execute(
        "INSERT OR REPLACE INTO response_cache \
         (key, tenant_id, model, response, size, cached_at, expires_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            key,
            entry.tenant_id,
            entry.model,
            entry.response_json,
            i64::try_from(size).unwrap_or(i64::MAX),
            now,
            now.saturating_add(ttl),
        ],
    )?;
    let (mut entries, mut bytes): (i64, i64) = tx.query_row(
        "SELECT COUNT(*), COALESCE(SUM(size), 0) FROM response_cache",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let max_entries = i64::try_from(limits.max_entries).unwrap_or(i64::MAX);
    let max_bytes = i64::try_from(limits.max_bytes).unwrap_or(i64::MAX);
    while entries > max_entries || bytes > max_bytes {
        let freed: Option<i64> = tx
            .query_row(
                "DELETE FROM response_cache \
                 WHERE rowid = (SELECT MIN(rowid) FROM response_cache) RETURNING size",
                [],
                |row| row.get(0),
            )
            .optional()?;
        let Some(freed) = freed else { break };
        entries -= 1;
        bytes -= freed;
    }
    tx.commit()
}

async fn blocking<T, F>(work: F) -> Result<T, VkdgError>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, VkdgError> + Send + 'static,
{
    spawn_blocking(work)
        .await
        .map_err(|e| VkdgError::Internal(format!("response cache task: {e}")))?
}

/// The connection, even after a panic elsewhere poisoned the lock: every write is
/// a transaction that rolls back on unwind, so the data is still consistent.
fn lock(storage: &Mutex<Connection>) -> MutexGuard<'_, Connection> {
    storage.lock().unwrap_or_else(PoisonError::into_inner)
}

fn unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

fn db_err(op: &str, e: &rusqlite::Error) -> VkdgError {
    VkdgError::Internal(format!("response cache {op}: {e}"))
}

fn io_err(op: &str, path: &Path, e: &std::io::Error) -> VkdgError {
    VkdgError::Internal(format!("response cache {op} {}: {e}", path.display()))
}

#[cfg(unix)]
fn create_private_dir(dir: &Path) -> Result<(), VkdgError> {
    use std::os::unix::fs::DirBuilderExt;
    if dir.exists() {
        return Ok(());
    }
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .map_err(|e| io_err("create dir", dir, &e))
}

#[cfg(not(unix))]
fn create_private_dir(dir: &Path) -> Result<(), VkdgError> {
    std::fs::create_dir_all(dir).map_err(|e| io_err("create dir", dir, &e))
}

#[cfg(unix)]
fn create_private_file(path: &Path) -> Result<(), VkdgError> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| io_err("create", path, &e))?;
    // Tighten a pre-existing file too.
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .map_err(|e| io_err("chmod", path, &e))
}

#[cfg(not(unix))]
fn create_private_file(_path: &Path) -> Result<(), VkdgError> {
    Ok(())
}

#[cfg(test)]
mod tests;
