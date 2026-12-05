//! Persistent store for connections, routes and spend totals.
//!
//! [`GatewayStore`] is the single source of truth for connections and routes
//! at runtime. It follows the same pattern as `AccountStore` in
//! `vkdg-connections`: SQLite + `parking_lot::Mutex`, WAL mode, 0600 perms.

use serde::{Deserialize, Serialize};
use std::path::Path;

use parking_lot::Mutex;
use rusqlite::{params, Connection, OptionalExtension};
use vkdg_connections::{TotalCounter, TotalStore};
use vkdg_core::{ConnectionId, Result, VkdgError};

use crate::schema::{ConnectionDef, RouteDef};

/// A model entry in a provider's catalog.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogModel {
    pub id: String,
    pub display_name: Option<String>,
}

/// SQLite-backed store for gateway connections and routes.
pub struct GatewayStore {
    conn: Mutex<Connection>,
}

impl GatewayStore {
    /// Open (or create) the store at `path`. On Unix the parent directory is
    /// created `0700` and the file is forced to `0600` before any data is written.
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            create_private_dir(parent)?;
        }
        create_private_file(path)?;
        let conn = Connection::open(path).map_err(|e| store_err("open", &e))?;
        Self::init(conn)
    }

    /// In-memory store for tests.
    pub fn in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory().map_err(|e| store_err("open", &e))?;
        Self::init(conn)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE IF NOT EXISTS connections (
                 id       TEXT PRIMARY KEY NOT NULL,
                 def_json TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS routes (
                 id       TEXT PRIMARY KEY NOT NULL,
                 def_json TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS meta (
                 key   TEXT PRIMARY KEY NOT NULL,
                 value TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS provider_catalog (
                 provider_id  TEXT NOT NULL,
                 model_id     TEXT NOT NULL,
                 display_name TEXT,
                 updated_at   TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ','now')),
                 PRIMARY KEY (provider_id, model_id)
             );
             CREATE TABLE IF NOT EXISTS spend_totals (
                 connection_id      TEXT PRIMARY KEY NOT NULL,
                 spent_microdollars INTEGER NOT NULL,
                 since_ms           INTEGER NOT NULL,
                 reset_at_ms        INTEGER
             );",
        )
        .map_err(|e| store_err("init", &e))?;
        // Migration: if connections already exist but meta.seeded is absent
        // (upgrade from a version without the meta table), mark as seeded now
        // so the gateway doesn't re-import config.yaml and wipe live data.
        let conn_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM connections", [], |r| r.get(0))
            .map_err(|e| store_err("init migration check", &e))?;
        if conn_count > 0 {
            conn.execute(
                "INSERT OR IGNORE INTO meta (key, value) VALUES ('seeded', '1')",
                [],
            )
            .map_err(|e| store_err("init migration mark_seeded", &e))?;
        }
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    /// Mark the store as seeded so restarts with an empty table don't re-seed.
    pub fn mark_seeded(&self) -> Result<()> {
        self.lock()
            .execute(
                "INSERT OR REPLACE INTO meta (key, value) VALUES ('seeded', '1')",
                [],
            )
            .map_err(|e| store_err("mark_seeded", &e))?;
        Ok(())
    }

    /// True only on a first boot: never seeded and nothing in the tables.
    /// Rows written through the admin API count as data even if no seed ever
    /// ran, so a config file cannot replace them.
    pub fn needs_seed(&self) -> Result<bool> {
        let seeded: i64 = self
            .lock()
            .query_row("SELECT COUNT(*) FROM meta WHERE key = 'seeded'", [], |r| {
                r.get(0)
            })
            .map_err(|e| store_err("needs_seed", &e))?;
        if seeded > 0 {
            return Ok(false);
        }
        self.is_empty()
    }

    // ── Read ──────────────────────────────────────────────────────────────────

    /// Load all connections and routes. Empty vecs when no rows exist.
    pub fn load(&self) -> Result<(Vec<ConnectionDef>, Vec<RouteDef>)> {
        let conn = self.lock();

        let mut stmt = conn
            .prepare("SELECT def_json FROM connections ORDER BY id")
            .map_err(|e| store_err("load connections", &e))?;
        let connections: Vec<ConnectionDef> = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|e| store_err("load connections", &e))?
            .map(|r| {
                r.map_err(|e| store_err("load connections row", &e))
                    .and_then(|s| decode_connection(&s))
            })
            .collect::<Result<_>>()?;

        let mut stmt = conn
            .prepare("SELECT def_json FROM routes ORDER BY id")
            .map_err(|e| store_err("load routes", &e))?;
        let routes: Vec<RouteDef> = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|e| store_err("load routes", &e))?
            .map(|r| {
                r.map_err(|e| store_err("load routes row", &e))
                    .and_then(|s| decode_route(&s))
            })
            .collect::<Result<_>>()?;

        Ok((connections, routes))
    }

    /// Persisted console override. Absence means the file's policy is used.
    /// A malformed stored policy is an error, never a silently disabled feature.
    pub fn load_efficiency(&self) -> Result<Option<vkdg_core::efficiency::EfficiencyConfig>> {
        let json: Option<String> = self
            .lock()
            .query_row(
                "SELECT value FROM meta WHERE key = 'efficiency'",
                [],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| store_err("load efficiency", &e))?;
        json.map(|json| {
            let config: vkdg_core::efficiency::EfficiencyConfig = serde_json::from_str(&json)
                .map_err(|e| {
                    VkdgError::Internal(format!("gateway store: decode efficiency: {e}"))
                })?;
            config.validate().map_err(VkdgError::Internal)?;
            Ok(config)
        })
        .transpose()
    }

    /// Save a validated policy atomically. No prompt, credential or response is stored here.
    pub fn save_efficiency(&self, config: &vkdg_core::efficiency::EfficiencyConfig) -> Result<()> {
        config.validate().map_err(VkdgError::Internal)?;
        let json = serde_json::to_string(config)
            .map_err(|e| VkdgError::Internal(format!("gateway store: encode efficiency: {e}")))?;
        self.lock()
            .execute(
                "INSERT INTO meta(key, value) VALUES('efficiency', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                [json],
            )
            .map_err(|e| store_err("save efficiency", &e))?;
        Ok(())
    }

    /// Restore file defaults on this and subsequent starts.
    pub fn clear_efficiency(&self) -> Result<()> {
        self.lock()
            .execute("DELETE FROM meta WHERE key = 'efficiency'", [])
            .map_err(|e| store_err("clear efficiency", &e))?;
        Ok(())
    }

    /// True when both tables are empty.
    pub fn is_empty(&self) -> Result<bool> {
        let conn = self.lock();
        let conn_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM connections", [], |r| r.get(0))
            .map_err(|e| store_err("is_empty connections", &e))?;
        if conn_count > 0 {
            return Ok(false);
        }
        let route_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM routes", [], |r| r.get(0))
            .map_err(|e| store_err("is_empty routes", &e))?;
        Ok(route_count == 0)
    }

    // ── Connections ───────────────────────────────────────────────────────────

    /// Replace all connections atomically (delete all, then insert).
    pub fn set_connections(&self, defs: &[ConnectionDef]) -> Result<()> {
        let mut conn = self.lock();
        let tx = conn
            .transaction()
            .map_err(|e| store_err("set_connections tx", &e))?;
        tx.execute("DELETE FROM connections", [])
            .map_err(|e| store_err("set_connections delete", &e))?;
        for def in defs {
            let json = encode_connection(def)?;
            tx.execute(
                "INSERT INTO connections (id, def_json) VALUES (?1, ?2)",
                params![def.id, json],
            )
            .map_err(|e| store_err("set_connections insert", &e))?;
        }
        tx.commit()
            .map_err(|e| store_err("set_connections commit", &e))
    }

    /// Upsert one connection by id.
    pub fn upsert_connection(&self, def: &ConnectionDef) -> Result<()> {
        let json = encode_connection(def)?;
        self.lock()
            .execute(
                "INSERT OR REPLACE INTO connections (id, def_json) VALUES (?1, ?2)",
                params![def.id, json],
            )
            .map_err(|e| store_err("upsert_connection", &e))?;
        Ok(())
    }

    /// Delete one connection by id. Ok if not found.
    pub fn delete_connection(&self, id: &str) -> Result<()> {
        self.lock()
            .execute("DELETE FROM connections WHERE id = ?1", params![id])
            .map_err(|e| store_err("delete_connection", &e))?;
        Ok(())
    }

    // ── Routes ────────────────────────────────────────────────────────────────

    /// Replace all routes atomically (delete all, then insert).
    pub fn set_routes(&self, defs: &[RouteDef]) -> Result<()> {
        let mut conn = self.lock();
        let tx = conn
            .transaction()
            .map_err(|e| store_err("set_routes tx", &e))?;
        tx.execute("DELETE FROM routes", [])
            .map_err(|e| store_err("set_routes delete", &e))?;
        for def in defs {
            let json = encode_route(def)?;
            tx.execute(
                "INSERT INTO routes (id, def_json) VALUES (?1, ?2)",
                params![def.id, json],
            )
            .map_err(|e| store_err("set_routes insert", &e))?;
        }
        tx.commit().map_err(|e| store_err("set_routes commit", &e))
    }

    /// Upsert one route by id.
    pub fn upsert_route(&self, def: &RouteDef) -> Result<()> {
        let json = encode_route(def)?;
        self.lock()
            .execute(
                "INSERT OR REPLACE INTO routes (id, def_json) VALUES (?1, ?2)",
                params![def.id, json],
            )
            .map_err(|e| store_err("upsert_route", &e))?;
        Ok(())
    }

    /// Delete one route by id. Ok if not found.
    pub fn delete_route(&self, id: &str) -> Result<()> {
        self.lock()
            .execute("DELETE FROM routes WHERE id = ?1", params![id])
            .map_err(|e| store_err("delete_route", &e))?;
        Ok(())
    }

    // ── Provider Catalog ──────────────────────────────────────────────────────

    /// List all models for a given provider. Returns an empty vec when none exist.
    pub fn catalog_list(&self, provider: &str) -> Result<Vec<CatalogModel>> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare(
                "SELECT model_id, display_name FROM provider_catalog \
                 WHERE provider_id = ?1 ORDER BY model_id",
            )
            .map_err(|e| store_err("catalog_list prepare", &e))?;
        let models = stmt
            .query_map(params![provider], |row| {
                Ok(CatalogModel {
                    id: row.get(0)?,
                    display_name: row.get(1)?,
                })
            })
            .map_err(|e| store_err("catalog_list query", &e))?
            .map(|r| r.map_err(|e| store_err("catalog_list row", &e)))
            .collect::<Result<_>>()?;
        Ok(models)
    }

    /// Replace all models for a provider atomically (delete + insert in one tx).
    pub fn catalog_replace(&self, provider: &str, models: &[CatalogModel]) -> Result<()> {
        let mut conn = self.lock();
        let tx = conn
            .transaction()
            .map_err(|e| store_err("catalog_replace tx", &e))?;
        tx.execute(
            "DELETE FROM provider_catalog WHERE provider_id = ?1",
            params![provider],
        )
        .map_err(|e| store_err("catalog_replace delete", &e))?;
        for m in models {
            tx.execute(
                "INSERT INTO provider_catalog (provider_id, model_id, display_name) \
                 VALUES (?1, ?2, ?3)",
                params![provider, m.id, m.display_name],
            )
            .map_err(|e| store_err("catalog_replace insert", &e))?;
        }
        tx.commit()
            .map_err(|e| store_err("catalog_replace commit", &e))
    }

    /// List all models grouped by provider.
    pub fn catalog_list_all(&self) -> Result<std::collections::HashMap<String, Vec<CatalogModel>>> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare(
                "SELECT provider_id, model_id, display_name FROM provider_catalog \
                 ORDER BY provider_id, model_id",
            )
            .map_err(|e| store_err("catalog_list_all prepare", &e))?;
        let mut map: std::collections::HashMap<String, Vec<CatalogModel>> =
            std::collections::HashMap::new();
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    CatalogModel {
                        id: row.get(1)?,
                        display_name: row.get(2)?,
                    },
                ))
            })
            .map_err(|e| store_err("catalog_list_all query", &e))?;
        for row in rows {
            let (provider_id, model) = row.map_err(|e| store_err("catalog_list_all row", &e))?;
            map.entry(provider_id).or_default().push(model);
        }
        Ok(map)
    }

    // ── Spend totals ──────────────────────────────────────────────────────────

    /// Every saved `total` spend counter, by connection id. Counters belong to
    /// the connection id, not to the connection row: deleting a connection or
    /// replacing all connections leaves them alone.
    pub fn load_spend_totals(&self) -> Result<Vec<(ConnectionId, TotalCounter)>> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare(
                "SELECT connection_id, spent_microdollars, since_ms, reset_at_ms \
                 FROM spend_totals ORDER BY connection_id",
            )
            .map_err(|e| store_err("load spend totals", &e))?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, Option<i64>>(3)?,
                ))
            })
            .map_err(|e| store_err("load spend totals", &e))?;
        let totals = rows
            .map(|row| {
                let (id, spent, since_ms, reset_at_ms) =
                    row.map_err(|e| store_err("load spend totals row", &e))?;
                Ok((
                    ConnectionId(id),
                    TotalCounter {
                        spent_microdollars: u64::try_from(spent).unwrap_or(0),
                        since_ms,
                        reset_at_ms,
                    },
                ))
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(totals)
    }

    /// Save the counter of one connection, replacing what was saved for it.
    pub fn save_spend_total(&self, id: &ConnectionId, counter: &TotalCounter) -> Result<()> {
        // SQLite integers are signed 64-bit. A total this large is a saturated one,
        // and wrapping it to a negative number would read back as zero.
        let spent = i64::try_from(counter.spent_microdollars).unwrap_or(i64::MAX);
        self.lock()
            .execute(
                "INSERT INTO spend_totals (connection_id, spent_microdollars, since_ms, reset_at_ms) \
                 VALUES (?1, ?2, ?3, ?4) \
                 ON CONFLICT(connection_id) DO UPDATE SET \
                     spent_microdollars = excluded.spent_microdollars, \
                     since_ms = excluded.since_ms, \
                     reset_at_ms = excluded.reset_at_ms",
                params![id.0, spent, counter.since_ms, counter.reset_at_ms],
            )
            .map_err(|e| store_err("save spend total", &e))?;
        Ok(())
    }

    fn lock(&self) -> parking_lot::MutexGuard<'_, Connection> {
        self.conn.lock()
    }
}

/// The spend tracker saves its `total` counters here.
impl TotalStore for GatewayStore {
    fn load_totals(&self) -> std::result::Result<Vec<(ConnectionId, TotalCounter)>, String> {
        self.load_spend_totals().map_err(|e| e.to_string())
    }

    fn save_total(
        &self,
        id: &ConnectionId,
        counter: &TotalCounter,
    ) -> std::result::Result<(), String> {
        self.save_spend_total(id, counter)
            .map_err(|e| e.to_string())
    }
}

// ── Encode/decode helpers ──────────────────────────────────────────────────────

fn encode_connection(def: &ConnectionDef) -> Result<String> {
    serde_json::to_string(def)
        .map_err(|e| VkdgError::Internal(format!("gateway store: encode connection: {e}")))
}

fn decode_connection(s: &str) -> Result<ConnectionDef> {
    serde_json::from_str(s)
        .map_err(|e| VkdgError::Internal(format!("gateway store: decode connection: {e}")))
}

fn encode_route(def: &RouteDef) -> Result<String> {
    serde_json::to_string(def)
        .map_err(|e| VkdgError::Internal(format!("gateway store: encode route: {e}")))
}

fn decode_route(s: &str) -> Result<RouteDef> {
    serde_json::from_str(s)
        .map_err(|e| VkdgError::Internal(format!("gateway store: decode route: {e}")))
}

fn store_err(op: &str, e: &rusqlite::Error) -> VkdgError {
    VkdgError::Internal(format!("gateway store {op}: {e}"))
}

fn io_err(op: &str, path: &Path, e: &std::io::Error) -> VkdgError {
    VkdgError::Internal(format!("gateway store {op} {}: {e}", path.display()))
}

#[cfg(unix)]
fn create_private_dir(dir: &Path) -> Result<()> {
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
fn create_private_dir(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir).map_err(|e| io_err("create dir", dir, &e))
}

#[cfg(unix)]
fn create_private_file(path: &Path) -> Result<()> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    // Create the file with 0600 if it doesn't exist yet.
    std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path)
        .map_err(|e| io_err("create file", path, &e))?;
    // Force permissions even if the file already existed.
    let perms = std::fs::Permissions::from_mode(0o600);
    std::fs::set_permissions(path, perms).map_err(|e| io_err("set permissions", path, &e))
}

#[cfg(not(unix))]
fn create_private_file(_path: &Path) -> Result<()> {
    Ok(())
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::AuthDef;
    use std::collections::HashMap;
    use std::sync::Arc;
    use vkdg_connections::spend::now_ms;
    use vkdg_connections::{SpendLimits, SpendPeriod, SpendTracker};

    // Refutes a console setting lost on restart, and a rejected update replacing
    // a previously valid policy or clearing unrelated gateway state.
    #[test]
    fn efficiency_overrides_survive_restart_reject_invalid_updates_and_clear() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("gateway.db");
        let store = GatewayStore::open(&path).unwrap();
        assert!(store.load_efficiency().unwrap().is_none());
        let mut config = vkdg_core::efficiency::EfficiencyConfig::default();
        config.response_cache.enabled = true;
        store.save_efficiency(&config).unwrap();
        let mut invalid = config.clone();
        invalid.response_cache.max_entries = 0;
        assert!(store.save_efficiency(&invalid).is_err());
        drop(store);
        let store = GatewayStore::open(&path).unwrap();
        assert_eq!(store.load_efficiency().unwrap(), Some(config));
        store.clear_efficiency().unwrap();
        assert!(store.load_efficiency().unwrap().is_none());
    }

    fn sample_connection(id: &str) -> ConnectionDef {
        ConnectionDef {
            id: id.to_string(),
            provider: "openai".to_string(),
            base_url: None,
            endpoint: None,
            auth: AuthDef::ApiKey {
                env_var: "OPENAI_API_KEY".to_string(),
            },
            models: vec!["gpt-4o".to_string()],
            max_concurrent: Some(4),
            weight: Some(1),
            tags: vec!["primary".to_string()],
            spend_limits: vec![],
        }
    }

    fn sample_route(id: &str) -> RouteDef {
        RouteDef {
            id: id.to_string(),
            match_models: vec!["gpt-4o".to_string()],
            strategy: "round_robin".to_string(),
            targets: vec!["conn-a".to_string()],
            hooks: Default::default(),
        }
    }

    #[test]
    fn store_and_load_roundtrip() {
        let store = GatewayStore::in_memory().unwrap();
        let conn_def = sample_connection("conn-a");
        let route_def = sample_route("route-1");

        store.upsert_connection(&conn_def).unwrap();
        store.upsert_route(&route_def).unwrap();

        let (conns, routes) = store.load().unwrap();

        assert_eq!(conns.len(), 1);
        assert_eq!(conns[0].id, "conn-a");
        assert_eq!(conns[0].provider, "openai");
        assert_eq!(conns[0].models, vec!["gpt-4o"]);
        assert_eq!(conns[0].max_concurrent, Some(4));

        assert_eq!(routes.len(), 1);
        assert_eq!(routes[0].id, "route-1");
        assert_eq!(routes[0].strategy, "round_robin");
        assert_eq!(routes[0].targets, vec!["conn-a"]);
    }

    #[test]
    fn delete_removes_entry() {
        let store = GatewayStore::in_memory().unwrap();
        store.upsert_connection(&sample_connection("a")).unwrap();
        store.upsert_connection(&sample_connection("b")).unwrap();

        store.delete_connection("a").unwrap();

        let (conns, _) = store.load().unwrap();
        assert_eq!(conns.len(), 1);
        assert_eq!(conns[0].id, "b");
    }

    #[test]
    fn is_empty_on_fresh_store() {
        let store = GatewayStore::in_memory().unwrap();
        assert!(store.is_empty().unwrap());

        store.upsert_connection(&sample_connection("x")).unwrap();
        assert!(!store.is_empty().unwrap());
    }

    #[test]
    fn delete_nonexistent_is_ok() {
        let store = GatewayStore::in_memory().unwrap();
        // Should not error even when the row doesn't exist.
        store.delete_connection("ghost").unwrap();
        store.delete_route("ghost").unwrap();
    }

    #[test]
    fn set_connections_replaces_all() {
        let store = GatewayStore::in_memory().unwrap();
        store.upsert_connection(&sample_connection("old")).unwrap();

        let new_batch = vec![sample_connection("new-1"), sample_connection("new-2")];
        store.set_connections(&new_batch).unwrap();

        let (conns, _) = store.load().unwrap();
        assert_eq!(conns.len(), 2);
        assert!(conns.iter().all(|c| c.id.starts_with("new-")));
    }

    #[test]
    fn set_routes_replaces_all() {
        let store = GatewayStore::in_memory().unwrap();
        store.upsert_route(&sample_route("old")).unwrap();

        let new_batch = vec![sample_route("r1"), sample_route("r2")];
        store.set_routes(&new_batch).unwrap();

        let (_, routes) = store.load().unwrap();
        assert_eq!(routes.len(), 2);
    }

    // Connections made in the console before the store was ever seeded (no
    // config file, first boot) are data. Reporting "needs seed" there made the
    // next boot with a config file `set_connections` over them, and a boot
    // without one ignore them.
    #[test]
    fn rows_written_before_any_seed_do_not_need_seeding() {
        let store = GatewayStore::in_memory().unwrap();
        assert!(store.needs_seed().unwrap(), "fresh store seeds from config");

        store
            .upsert_connection(&sample_connection("console"))
            .unwrap();
        assert!(!store.needs_seed().unwrap());

        store.delete_connection("console").unwrap();
        assert!(store.needs_seed().unwrap(), "empty again, never seeded");
        store.mark_seeded().unwrap();
        assert!(!store.needs_seed().unwrap());
    }

    // Refutes a new default-valued field leaking into the saved policy: a binary that
    // predates it rejects unknown fields and refuses to start after a rollback.
    #[test]
    fn untouched_new_fields_are_not_written_so_older_binaries_can_still_read_the_policy() {
        let json =
            serde_json::to_value(vkdg_core::efficiency::EfficiencyConfig::default()).unwrap();
        let text = json.to_string();
        for field in [
            "prefix_warmup",
            "unset_temperature_models",
            "shadow",
            "dedupe_results",
            "dedupe_min_chars",
        ] {
            assert!(
                !text.contains(field),
                "{field} written while at its default"
            );
        }
        let mut config = vkdg_core::efficiency::EfficiencyConfig::default();
        config.prefix_warmup.enabled = true;
        assert!(serde_json::to_string(&config)
            .unwrap()
            .contains("prefix_warmup"));
        let round: vkdg_core::efficiency::EfficiencyConfig =
            serde_json::from_str(&serde_json::to_string(&config).unwrap()).unwrap();
        assert_eq!(round, config);
    }

    fn counter(spent: u64, since_ms: i64, reset_at_ms: Option<i64>) -> TotalCounter {
        TotalCounter {
            spent_microdollars: spent,
            since_ms,
            reset_at_ms,
        }
    }

    // Plausible wrong impl: rows keyed by something other than the connection id (two
    // connections share a counter), a second save inserting a second row instead of replacing
    // the first, the reset time dropped, or a counter at zero read back as absent.
    #[test]
    fn spend_totals_round_trip_replace_and_survive_a_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("gateway.db");
        let store = GatewayStore::open(&path).unwrap();
        assert!(store
            .load_spend_totals()
            .unwrap()
            .into_iter()
            .next()
            .is_none());

        let a = ConnectionId("a".into());
        let b = ConnectionId("b".into());
        let first = counter(7_000_123, 1_764_000_000_000, None);
        let zero = counter(0, 5, Some(9));
        store.save_spend_total(&a, &first).unwrap();
        store.save_spend_total(&b, &zero).unwrap();
        let second = counter(9_000_000, first.since_ms, Some(1_764_000_100_000));
        store.save_spend_total(&a, &second).unwrap();
        drop(store);

        let store = GatewayStore::open(&path).unwrap();
        assert_eq!(
            store.load_spend_totals().unwrap(),
            vec![(a, second), (b, zero)]
        );
    }

    // Plausible wrong impl: `as i64` on a saturated total, which wraps u64::MAX to -1 and reads
    // back as zero: a connection that spent everything reopens after a restart.
    #[test]
    fn a_saturated_total_is_saved_without_wrapping_to_a_small_number() {
        let store = GatewayStore::in_memory().unwrap();
        let id = ConnectionId("a".into());
        store
            .save_spend_total(&id, &counter(u64::MAX, 1, None))
            .unwrap();
        let loaded = store.load_spend_totals().unwrap();
        assert_eq!(
            loaded[0].1.spent_microdollars,
            u64::try_from(i64::MAX).unwrap()
        );
    }

    // Plausible wrong impl: counters stored on the connection row, or removed with it, so the
    // console's delete (or a config reload, which replaces every connection row) resets what a
    // connection has spent.
    #[test]
    fn connection_deletes_and_replacements_keep_the_spend_totals() {
        let store = GatewayStore::in_memory().unwrap();
        let id = ConnectionId("a".into());
        store.upsert_connection(&sample_connection("a")).unwrap();
        store.save_spend_total(&id, &counter(1, 2, None)).unwrap();
        store.delete_connection("a").unwrap();
        store.set_connections(&[sample_connection("a")]).unwrap();
        store.set_connections(&[]).unwrap();
        assert_eq!(
            store.load_spend_totals().unwrap(),
            vec![(id, counter(1, 2, None))]
        );
    }

    // Plausible wrong impl: a total that lives only in the tracker (a restart reopens a
    // connection that reached its total limit), or one the tracker saves but never reads back
    // through this store.
    #[test]
    fn the_tracker_total_survives_closing_and_reopening_the_database() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("gateway.db");
        let id = ConnectionId("claude-api".into());
        let limits = || {
            HashMap::from([(
                id.clone(),
                SpendLimits::new([(SpendPeriod::Total, 50.0)]).unwrap(),
            )])
        };

        let tracker = SpendTracker::default();
        tracker
            .attach_store(Arc::new(GatewayStore::open(&path).unwrap()))
            .unwrap();
        tracker.set_limits(limits());
        tracker.record(&id, 12_345_678, now_ms());
        tracker.flush().unwrap();
        let since = tracker.total(&id).unwrap().since_ms;
        drop(tracker);

        let tracker = SpendTracker::default();
        let loaded = tracker.attach_store(Arc::new(GatewayStore::open(&path).unwrap()));
        assert_eq!(loaded, Ok(1));
        tracker.set_limits(limits());
        let restored = tracker.total(&id).unwrap();
        assert_eq!(
            (restored.spent_microdollars, restored.since_ms),
            (12_345_678, since)
        );
    }
}
