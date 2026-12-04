use super::*;

const LIMITS: CacheLimits = CacheLimits {
    max_entries: 100,
    max_bytes: 1 << 20,
    max_body_bytes: 1 << 16,
};

fn cache(limits: CacheLimits) -> SqliteExactCache {
    SqliteExactCache::in_memory(limits).expect("memory cache opens")
}

fn entry(tenant: &str, body: &str) -> CacheEntry {
    CacheEntry::exact(tenant, "claude-haiku", body.to_owned(), 300)
}

impl SqliteExactCache {
    fn sql<R>(&self, f: impl FnOnce(&Connection) -> R) -> R {
        f(&lock(&self.storage))
    }

    fn rows(&self) -> i64 {
        self.sql(|c| {
            c.query_row("SELECT COUNT(*) FROM response_cache", [], |r| r.get(0))
                .expect("count")
        })
    }
}

async fn hit(c: &SqliteExactCache, key: &str) -> Option<CacheEntry> {
    match c.lookup(key).await.expect("lookup") {
        CacheResult::Hit(e) => Some(e),
        CacheResult::Miss => None,
    }
}

// Refutes the original defect: `store` ignored the tenant, so every row had an
// empty tenant and `invalidate_tenant` could never find anything.
#[tokio::test]
async fn stored_entry_round_trips_and_persists_its_tenant() {
    let c = cache(LIMITS);
    c.store("k1", entry("tenant-a", r#"{"content":"hello"}"#))
        .await
        .unwrap();
    let got = hit(&c, "k1").await.expect("a stored entry is a hit");
    assert_eq!(got.response_json, r#"{"content":"hello"}"#);
    assert_eq!(got.model, "claude-haiku");
    assert_eq!(got.tenant_id, "tenant-a");
    assert_eq!(got.ttl_secs, Some(300));
    assert!(got.cached_at_secs > 0, "the backend stamps the store time");
    let persisted: String = c.sql(|conn| {
        conn.query_row(
            "SELECT tenant_id FROM response_cache WHERE key = 'k1'",
            [],
            |r| r.get(0),
        )
        .unwrap()
    });
    assert_eq!(persisted, "tenant-a");
    assert!(hit(&c, "other-key").await.is_none());
}

// Refutes an invalidation that misses real entries (tenant not persisted) or
// that reaches into another tenant.
#[tokio::test]
async fn invalidate_tenant_removes_exactly_that_tenants_entries() {
    let c = cache(LIMITS);
    c.store("a1", entry("tenant-a", "{}")).await.unwrap();
    c.store("a2", entry("tenant-a", "{}")).await.unwrap();
    c.store("b1", entry("tenant-b", "{}")).await.unwrap();

    assert_eq!(c.invalidate_tenant("tenant-a").await.unwrap(), 2);

    assert!(hit(&c, "a1").await.is_none());
    assert!(hit(&c, "a2").await.is_none());
    assert!(
        hit(&c, "b1").await.is_some(),
        "other tenants keep their entries"
    );
    assert_eq!(c.invalidate_tenant("tenant-a").await.unwrap(), 0);
}

#[tokio::test]
async fn invalidate_all_clears_every_tenant() {
    let c = cache(LIMITS);
    c.store("a1", entry("tenant-a", "{}")).await.unwrap();
    c.store("b1", entry("tenant-b", "{}")).await.unwrap();
    assert_eq!(c.invalidate_all().await.unwrap(), 2);
    assert_eq!(c.rows(), 0);
}

// Refutes serving a stale answer, an entry that never expires, and expired rows
// that keep counting against capacity.
#[tokio::test]
async fn expired_entries_miss_and_free_their_capacity() {
    let c = cache(CacheLimits {
        max_entries: 1,
        ..LIMITS
    });
    c.store("old", entry("t", "{}")).await.unwrap();
    c.sql(|conn| {
        conn.execute("UPDATE response_cache SET expires_at = 1", [])
            .unwrap()
    });
    assert!(hit(&c, "old").await.is_none(), "expired is a miss");

    c.store("new", entry("t", "{}")).await.unwrap();
    assert!(hit(&c, "new").await.is_some());
    assert_eq!(c.rows(), 1, "the expired row was purged, not kept");

    let mut no_ttl = entry("t", "{}");
    no_ttl.ttl_secs = None;
    c.store("default-ttl", no_ttl).await.unwrap();
    let got = hit(&c, "default-ttl").await.unwrap();
    assert_eq!(
        got.ttl_secs,
        Some(DEFAULT_TTL_SECS),
        "no entry lives forever"
    );
}

// Refutes an unbounded entry count and evicting the newest instead of the oldest.
#[tokio::test]
async fn oldest_entries_go_first_when_the_entry_budget_is_exceeded() {
    let c = cache(CacheLimits {
        max_entries: 2,
        ..LIMITS
    });
    for key in ["k1", "k2", "k3"] {
        c.store(key, entry("t", "{}")).await.unwrap();
    }
    assert_eq!(c.rows(), 2);
    assert!(hit(&c, "k1").await.is_none(), "the oldest is evicted");
    assert!(hit(&c, "k2").await.is_some());
    assert!(hit(&c, "k3").await.is_some());
}

// Refutes a byte budget that is not enforced: the file would grow without bound.
#[tokio::test]
async fn byte_budget_bounds_the_stored_total() {
    let body = "x".repeat(100);
    // key(2) + model(12) + tenant(8) + body(100) = 122 bytes per entry: two fit in
    // 300 bytes, three do not.
    let c = cache(CacheLimits {
        max_bytes: 300,
        ..LIMITS
    });
    for key in ["k1", "k2", "k3", "k4"] {
        c.store(key, entry("tenant-a", &body)).await.unwrap();
    }
    let total: i64 = c.sql(|conn| {
        conn.query_row("SELECT SUM(size) FROM response_cache", [], |r| r.get(0))
            .unwrap()
    });
    assert!(total <= 300, "stored {total} bytes over a 300-byte budget");
    assert_eq!(c.rows(), 2);
    assert!(hit(&c, "k1").await.is_none());
    assert!(hit(&c, "k4").await.is_some());
}

// Refutes storing a response the limits forbid (or silently dropping it): the
// caller is told, and what was already cached is untouched.
#[tokio::test]
async fn an_entry_that_cannot_fit_is_rejected_and_disturbs_nothing() {
    let c = cache(CacheLimits {
        max_body_bytes: 10,
        ..LIMITS
    });
    c.store("small", entry("t", "{}")).await.unwrap();
    let err = c
        .store("big", entry("t", &"x".repeat(11)))
        .await
        .expect_err("over max_body_bytes");
    assert!(matches!(err, VkdgError::ConfigInvalid { .. }), "{err:?}");
    assert!(hit(&c, "big").await.is_none());
    assert!(hit(&c, "small").await.is_some());

    let tiny = cache(CacheLimits {
        max_bytes: 10,
        ..LIMITS
    });
    assert!(
        tiny.store("k", entry("t", "{}")).await.is_err(),
        "over max_bytes"
    );
    assert_eq!(tiny.rows(), 0);
}

// Refutes counting a replaced key twice: re-storing one key would evict others.
#[tokio::test]
async fn replacing_a_key_keeps_one_entry_with_the_new_body() {
    let c = cache(CacheLimits {
        max_entries: 2,
        ..LIMITS
    });
    c.store("other", entry("t", "{}")).await.unwrap();
    c.store("k", entry("t", r#"{"v":1}"#)).await.unwrap();
    c.store("k", entry("t", r#"{"v":2}"#)).await.unwrap();
    assert_eq!(c.rows(), 2);
    assert_eq!(hit(&c, "k").await.unwrap().response_json, r#"{"v":2}"#);
    assert!(hit(&c, "other").await.is_some());
}

// Refutes a reload that drops the cache (entries lost) or one whose new budget
// is ignored: a handle shares storage but enforces its own limits.
#[tokio::test]
async fn a_handle_with_new_limits_shares_entries_and_enforces_its_own_budget() {
    let wide = cache(LIMITS);
    for key in ["k1", "k2", "k3"] {
        wide.store(key, entry("t", "{}")).await.unwrap();
    }
    let narrow = wide.with_limits(CacheLimits {
        max_entries: 2,
        ..LIMITS
    });
    assert_eq!(narrow.limits().max_entries, 2);
    assert!(hit(&narrow, "k1").await.is_some(), "storage is shared");

    narrow.store("k4", entry("t", "{}")).await.unwrap();
    assert_eq!(wide.rows(), 2, "the narrow budget applied on its write");
    assert!(hit(&wide, "k1").await.is_none());
    assert!(hit(&wide, "k4").await.is_some());
}

// Refutes a world-readable cache file (default umask 0644) holding answers to
// private prompts, and a cache that does not persist across a restart.
#[cfg(unix)]
#[tokio::test]
async fn persistent_cache_is_private_and_survives_reopen() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("nested/cache.db");
    {
        let c = SqliteExactCache::open(&path, LIMITS).unwrap();
        c.store("k1", entry("tenant-a", r#"{"content":"persisted"}"#))
            .await
            .unwrap();
    }
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&path), 0o600);
    assert_eq!(mode(path.parent().unwrap()), 0o700);

    let reopened = SqliteExactCache::open(&path, LIMITS).unwrap();
    let got = hit(&reopened, "k1").await.expect("entry survives a reopen");
    assert_eq!(got.response_json, r#"{"content":"persisted"}"#);
    assert_eq!(got.tenant_id, "tenant-a");
    assert_eq!(reopened.invalidate_tenant("tenant-a").await.unwrap(), 1);
}
