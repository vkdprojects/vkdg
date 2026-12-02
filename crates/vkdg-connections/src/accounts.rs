//! Persisted provider accounts (OAuth logins) and the per-request credential.
//!
//! An [`Account`] is created by an interactive login (device code, PKCE) or a
//! token import, and referenced from config with `auth: { type: account, account: <id> }`.
//! [`AccountStore`] persists accounts in a SQLite file created with `0600` permissions.
//! Tokens and `extra` values are never printed by `Debug`.

use std::collections::HashMap;
use std::net::IpAddr;
use std::path::Path;
use std::sync::Arc;

use parking_lot::Mutex;

/// Where a deployment mounts its persistent volume. Used when the process has no
/// usable home directory, which is the normal case inside a container image.
const SERVICE_DATA_DIR: &str = "/var/lib/vkdg";

use chrono::{DateTime, Utc};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use vkdg_core::{Result, VkdgError};

use crate::egress::{self, OUTBOUND_IP_KEY};

// ── Token pair ────────────────────────────────────────────────────────────────

/// Successful token response from a login, exchange, or refresh.
///
/// Produced by provider plugins; persisted by the gateway into an [`Account`].
pub struct TokenPair {
    pub access_token: String,
    /// `None` on refresh = keep the previous refresh token.
    pub refresh_token: Option<String>,
    /// Seconds until `access_token` expires. `None` = unknown (never refreshed ahead).
    pub expires_in_secs: Option<u64>,
    /// Provider-specific data that MUST be persisted and passed back on the next
    /// refresh and to `prepare()`. Examples: client registration, device id, region.
    /// On refresh, keys returned here overwrite stored keys; other keys are kept.
    pub extra: HashMap<String, String>,
}

impl std::fmt::Debug for TokenPair {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TokenPair")
            .field("expires_in_secs", &self.expires_in_secs)
            .field("extra_keys", &sorted_keys(&self.extra))
            .finish_non_exhaustive()
    }
}

// ── Credential (what prepare() receives) ──────────────────────────────────────

/// Resolved credential for one upstream request.
///
/// `extra` carries per-account plugin data (empty for API keys).
#[derive(Clone)]
pub struct Credential {
    pub token: String,
    pub extra: Arc<HashMap<String, String>>,
}

impl Credential {
    /// Credential with a bare token and no extra data (API keys, tests).
    pub fn bearer(token: impl Into<String>) -> Self {
        Self {
            token: token.into(),
            extra: Arc::default(),
        }
    }

    /// Local source address assigned to this credential's account, if any (see
    /// [`crate::egress`]). `Err` when the assignment is present but unusable.
    pub fn outbound_ip(&self) -> Result<Option<IpAddr>> {
        egress::outbound_ip(&self.extra)
    }
}

impl std::fmt::Debug for Credential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credential")
            .field("extra_keys", &sorted_keys(&self.extra))
            .finish_non_exhaustive()
    }
}

// ── Account ───────────────────────────────────────────────────────────────────

/// One logged-in provider account.
#[derive(Clone)]
pub struct Account {
    pub id: String,
    /// Provider plugin id (`ProviderAdapter::id`) that owns login and refresh.
    pub provider: String,
    /// Human-readable identity (email, profile name, or operator-given label).
    pub label: String,
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_at: Option<DateTime<Utc>>,
    pub extra: HashMap<String, String>,
    /// Why the upstream rejected this account's refresh token, if it did.
    ///
    /// Set when a refresh fails with a revocation (not a transient error). The
    /// gateway then stops calling the refresh endpoint on every request and
    /// reports the account as needing a new login.
    pub revoked: Option<String>,
}

impl Account {
    /// Build a new account from a login result. The id is `<provider>-<8 hex>`.
    pub fn from_token_pair(provider: &str, label: &str, pair: TokenPair) -> Self {
        let suffix = uuid::Uuid::new_v4().simple().to_string();
        Self {
            id: format!("{provider}-{}", &suffix[..8]),
            provider: provider.to_owned(),
            label: label.to_owned(),
            access_token: pair.access_token,
            refresh_token: pair.refresh_token,
            expires_at: expires_at_from(pair.expires_in_secs),
            extra: provider_extra(pair.extra).collect(),
            revoked: None,
        }
    }

    /// Apply a refresh result: new tokens, merged extra, kept refresh token if absent.
    pub fn apply_refresh(&mut self, pair: TokenPair) {
        self.access_token = pair.access_token;
        if let Some(rt) = pair.refresh_token {
            self.refresh_token = Some(rt);
        }
        self.expires_at = expires_at_from(pair.expires_in_secs);
        self.extra.extend(provider_extra(pair.extra));
    }

    /// True when the access token expires within `margin`, or when its expiry is
    /// unknown.
    ///
    /// Unknown expiry means "refresh now", not "never expires". Treating it as
    /// never disabled refresh entirely for any provider that omits `expires_in`:
    /// Kiro's social login does, so its accounts died silently about an hour after
    /// login while a perfectly good refresh token sat unused.
    pub fn expires_within(&self, margin: chrono::Duration) -> bool {
        // `is_none_or` postdates the project MSRV.
        self.expires_at
            .map_or(true, |exp| Utc::now() + margin >= exp)
    }

    pub fn credential(&self) -> Credential {
        Credential {
            token: self.access_token.clone(),
            extra: Arc::new(self.extra.clone()),
        }
    }
}

impl std::fmt::Debug for Account {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Account")
            .field("id", &self.id)
            .field("provider", &self.provider)
            .field("label", &self.label)
            .field("expires_at", &self.expires_at)
            .field("has_refresh_token", &self.refresh_token.is_some())
            .field("extra_keys", &sorted_keys(&self.extra))
            .finish_non_exhaustive()
    }
}

#[allow(clippy::single_option_map)] // helper keeps call sites readable; not a pure map-over-argument
fn expires_at_from(secs: Option<u64>) -> Option<DateTime<Utc>> {
    secs.map(|s| {
        Utc::now() + chrono::Duration::seconds(i64::try_from(s).unwrap_or(i64::MAX / 1000))
    })
}

/// What a provider may put in an account's `extra`: everything but the egress address. That
/// address is the operator's to assign ([`AccountStore::set_outbound_ip`]), so a login or refresh
/// response never sets or changes it.
fn provider_extra(extra: HashMap<String, String>) -> impl Iterator<Item = (String, String)> {
    extra.into_iter().filter(|(key, _)| key != OUTBOUND_IP_KEY)
}

fn sorted_keys(map: &HashMap<String, String>) -> Vec<&str> {
    let mut keys: Vec<&str> = map.keys().map(String::as_str).collect();
    keys.sort_unstable();
    keys
}

// ── Store ─────────────────────────────────────────────────────────────────────

/// SQLite-backed account store. Single writer behind a mutex; operations are
/// small and run on the cold path (login, first use, refresh), never per token.
pub struct AccountStore {
    conn: Mutex<Connection>,
}

impl AccountStore {
    /// Open (or create) the store at `path`. On Unix the parent directory is
    /// created `0700` and the file is forced to `0600` before any token is written.
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            create_private_dir(parent)?;
        }
        create_private_file(path)?;
        let conn = Connection::open(path).map_err(|e| store_err("open", &e))?;
        Self::init(conn)
    }

    /// `$VKDG_ACCOUNTS_DB`, else `$HOME/.config/vkdg/accounts.db`, else the
    /// service data dir.
    ///
    /// A container image has no real home: `HOME` is unset or `/`, which put the
    /// database at `/.config/vkdg/accounts.db` on the container's own filesystem,
    /// so every account vanished on the next `docker compose up` and users had to
    /// log in again after each deploy. With no usable home, fall back to
    /// `/var/lib/vkdg`, which is where deployments mount their volume.
    pub fn default_path() -> std::path::PathBuf {
        if let Ok(p) = std::env::var("VKDG_ACCOUNTS_DB") {
            return p.into();
        }
        match std::env::var_os("HOME") {
            // `/` is what a scratch container reports; it is not a home directory.
            Some(h) if h != "/" && !h.is_empty() => Path::new(&h).join(".config/vkdg/accounts.db"),
            _ => Path::new(SERVICE_DATA_DIR).join("accounts.db"),
        }
    }

    pub fn in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory().map_err(|e| store_err("open", &e))?;
        Self::init(conn)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS accounts (
                 id            TEXT PRIMARY KEY,
                 provider      TEXT NOT NULL,
                 label         TEXT NOT NULL,
                 access_token  TEXT NOT NULL,
                 refresh_token TEXT,
                 expires_at    TEXT,
                 extra         TEXT NOT NULL,
                 updated_at    TEXT NOT NULL,
                 revoked       TEXT
             );",
        )
        .map_err(|e| store_err("init", &e))?;
        // Stores created before `revoked` existed lack the column. `CREATE TABLE
        // IF NOT EXISTS` does not add it, so add it here; the check keeps this
        // idempotent across restarts.
        let has_revoked = conn
            .prepare("SELECT 1 FROM pragma_table_info('accounts') WHERE name = 'revoked'")
            .and_then(|mut st| st.exists([]))
            .map_err(|e| store_err("migrate", &e))?;
        if !has_revoked {
            conn.execute("ALTER TABLE accounts ADD COLUMN revoked TEXT", [])
                .map_err(|e| store_err("migrate", &e))?;
        }
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    /// Insert or replace an account.
    pub fn upsert(&self, account: &Account) -> Result<()> {
        write_account(&self.lock(), account)
    }

    /// Persist `account` after a login or a token refresh without disturbing the source address
    /// assigned to it.
    ///
    /// The `outbound_ip` already stored for the account wins over the one in `account.extra`, and
    /// `account.extra` is updated to match. The assignment is the operator's (see
    /// [`Self::set_outbound_ip`]); `account` may have been read before they changed it, while a
    /// token refresh was on the wire, and writing it back as is would quietly return the account
    /// to the default route. An account not yet stored is written as given.
    pub fn upsert_keeping_outbound_ip(&self, account: &mut Account) -> Result<()> {
        let mut conn = self.lock();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| store_err("upsert", &e))?;
        if let Some(stored) = read_extra(&tx, &account.id)? {
            match stored.get(OUTBOUND_IP_KEY) {
                Some(ip) => {
                    account.extra.insert(OUTBOUND_IP_KEY.to_owned(), ip.clone());
                }
                None => {
                    account.extra.remove(OUTBOUND_IP_KEY);
                }
            }
        }
        write_account(&tx, account)?;
        tx.commit().map_err(|e| store_err("upsert", &e))
    }

    /// Assign (`Some`) or clear (`None`) the local source address account `id` leaves from.
    ///
    /// Only `extra` changes: tokens, expiry and revocation are untouched, so assigning never
    /// needs a new login. Returns the account as stored, or `None` when `id` is unknown. The read
    /// and the write share one transaction, so a token refresh landing at the same time can
    /// neither undo this nor be undone by it.
    ///
    /// A running gateway serves the account from its cache until it is evicted. Callers inside
    /// the gateway evict it (`CredentialManager::forget_account`); the CLI cannot, so there the
    /// change applies on the next start.
    pub fn set_outbound_ip(&self, id: &str, ip: Option<IpAddr>) -> Result<Option<Account>> {
        let mut conn = self.lock();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| store_err("set outbound_ip", &e))?;
        let Some(mut account) = tx
            .query_row(
                &format!("{SELECT_ACCOUNT} WHERE id = ?1"),
                params![id],
                row_to_account,
            )
            .optional()
            .map_err(|e| store_err("set outbound_ip", &e))?
        else {
            return Ok(None);
        };
        match ip {
            Some(ip) => {
                account
                    .extra
                    .insert(OUTBOUND_IP_KEY.to_owned(), ip.to_string());
            }
            None => {
                account.extra.remove(OUTBOUND_IP_KEY);
            }
        }
        let extra = encode_extra(&account.extra)?;
        tx.execute(
            "UPDATE accounts SET extra = ?1, updated_at = ?2 WHERE id = ?3",
            params![extra, Utc::now().to_rfc3339(), id],
        )
        .map_err(|e| store_err("set outbound_ip", &e))?;
        tx.commit().map_err(|e| store_err("set outbound_ip", &e))?;
        Ok(Some(account))
    }

    pub fn get(&self, id: &str) -> Result<Option<Account>> {
        self.lock()
            .query_row(
                &format!("{SELECT_ACCOUNT} WHERE id = ?1"),
                params![id],
                row_to_account,
            )
            .optional()
            .map_err(|e| store_err("get", &e))
    }

    /// All accounts ordered by id.
    pub fn list(&self) -> Result<Vec<Account>> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare(&format!("{SELECT_ACCOUNT} ORDER BY id"))
            .map_err(|e| store_err("list", &e))?;
        let rows = stmt
            .query_map([], row_to_account)
            .map_err(|e| store_err("list", &e))?;
        rows.collect::<std::result::Result<_, _>>()
            .map_err(|e| store_err("list", &e))
    }

    /// Delete an account. Returns `false` when it did not exist.
    pub fn remove(&self, id: &str) -> Result<bool> {
        let n = self
            .lock()
            .execute("DELETE FROM accounts WHERE id = ?1", params![id])
            .map_err(|e| store_err("remove", &e))?;
        Ok(n > 0)
    }

    fn lock(&self) -> parking_lot::MutexGuard<'_, Connection> {
        self.conn.lock()
    }
}

const SELECT_ACCOUNT: &str =
    "SELECT id, provider, label, access_token, refresh_token, expires_at, extra, revoked FROM accounts";

fn row_to_account(row: &rusqlite::Row<'_>) -> rusqlite::Result<Account> {
    let expires_at: Option<String> = row.get(5)?;
    let extra: String = row.get(6)?;
    Ok(Account {
        id: row.get(0)?,
        provider: row.get(1)?,
        label: row.get(2)?,
        access_token: row.get(3)?,
        refresh_token: row.get(4)?,
        expires_at: expires_at
            .and_then(|s| DateTime::parse_from_rfc3339(&s).ok())
            .map(|t| t.with_timezone(&Utc)),
        extra: serde_json::from_str(&extra).unwrap_or_default(),
        revoked: row.get(7)?,
    })
}

fn store_err(op: &str, e: &rusqlite::Error) -> VkdgError {
    VkdgError::Internal(format!("account store {op}: {e}"))
}

/// Insert or replace `account`'s row.
fn write_account(conn: &Connection, account: &Account) -> Result<()> {
    let extra = encode_extra(&account.extra)?;
    conn.execute(
        "INSERT OR REPLACE INTO accounts
             (id, provider, label, access_token, refresh_token, expires_at, extra, updated_at, revoked)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            account.id,
            account.provider,
            account.label,
            account.access_token,
            account.refresh_token,
            account.expires_at.map(|t| t.to_rfc3339()),
            extra,
            Utc::now().to_rfc3339(),
            account.revoked,
        ],
    )
    .map_err(|e| store_err("upsert", &e))?;
    Ok(())
}

/// The stored `extra` of account `id`; `None` when no such account is stored.
fn read_extra(conn: &Connection, id: &str) -> Result<Option<HashMap<String, String>>> {
    let json: Option<String> = conn
        .query_row(
            "SELECT extra FROM accounts WHERE id = ?1",
            params![id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| store_err("read extra", &e))?;
    Ok(json.map(|json| serde_json::from_str(&json).unwrap_or_default()))
}

fn encode_extra(extra: &HashMap<String, String>) -> Result<String> {
    serde_json::to_string(extra)
        .map_err(|e| VkdgError::Internal(format!("account store: encode extra: {e}")))
}

fn io_err(op: &str, path: &Path, e: &std::io::Error) -> VkdgError {
    VkdgError::Internal(format!("account store {op} {}: {e}", path.display()))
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
fn create_private_file(_path: &Path) -> Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Refutes: resolving the store to the container's own filesystem.
    ///
    /// A scratch image reports `HOME=/`, which produced `/.config/vkdg/accounts.db`
    /// — outside any mounted volume — so every account was lost on the next
    /// `docker compose up` and users had to log in again after each deploy.
    ///
    /// The env var is process-global, so this test does not run in parallel with
    /// others that read it; it restores what it found.
    #[test]
    fn default_path_avoids_the_container_filesystem() {
        let saved_db = std::env::var_os("VKDG_ACCOUNTS_DB");
        let saved_home = std::env::var_os("HOME");
        std::env::remove_var("VKDG_ACCOUNTS_DB");

        // An explicit override always wins.
        std::env::set_var("VKDG_ACCOUNTS_DB", "/custom/accounts.db");
        assert_eq!(
            AccountStore::default_path(),
            std::path::PathBuf::from("/custom/accounts.db")
        );
        std::env::remove_var("VKDG_ACCOUNTS_DB");

        // A real home keeps the per-user location.
        std::env::set_var("HOME", "/home/dev");
        assert_eq!(
            AccountStore::default_path(),
            std::path::PathBuf::from("/home/dev/.config/vkdg/accounts.db")
        );

        // `HOME=/` and an unset HOME both mean "no home": use the volume.
        let expected = std::path::Path::new(SERVICE_DATA_DIR).join("accounts.db");
        std::env::set_var("HOME", "/");
        assert_eq!(
            AccountStore::default_path(),
            expected,
            "HOME=/ is not a home"
        );
        std::env::set_var("HOME", "");
        assert_eq!(AccountStore::default_path(), expected, "empty HOME");
        std::env::remove_var("HOME");
        assert_eq!(AccountStore::default_path(), expected, "unset HOME");

        match saved_home {
            Some(h) => std::env::set_var("HOME", h),
            None => std::env::remove_var("HOME"),
        }
        if let Some(db) = saved_db {
            std::env::set_var("VKDG_ACCOUNTS_DB", db);
        }
    }

    fn sample() -> Account {
        let mut extra = HashMap::new();
        extra.insert("client_secret".into(), "extra-secret-value".into());
        Account {
            id: "kiro-1".into(),
            provider: "kiro".into(),
            label: "dev@example.com".into(),
            access_token: "access-secret-value".into(),
            refresh_token: Some("refresh-secret-value".into()),
            expires_at: Some(Utc::now() + chrono::Duration::hours(1)),
            extra,
            revoked: None,
        }
    }

    /// Refutes: reading an unknown expiry as "never expires".
    ///
    /// Kiro's social login omits `expires_in`, so `expires_at` was null and
    /// `expires_within` answered false for every margin. Refresh sits behind that
    /// check, so it never ran: accounts died about an hour after login with a
    /// perfectly good refresh token unused on disk. Found against a live account.
    #[test]
    fn unknown_expiry_means_refresh_now_not_never() {
        let mut acct = sample();
        acct.expires_at = None;
        assert!(
            acct.expires_within(chrono::Duration::zero()),
            "an account with no known expiry must be treated as due for refresh"
        );
        assert!(acct.expires_within(chrono::Duration::minutes(5)));

        // A known expiry still behaves normally on both sides of the margin.
        acct.expires_at = Some(Utc::now() + chrono::Duration::hours(1));
        assert!(!acct.expires_within(chrono::Duration::minutes(5)));
        acct.expires_at = Some(Utc::now() + chrono::Duration::minutes(2));
        assert!(acct.expires_within(chrono::Duration::minutes(5)));
    }

    // Plausible wrong impl: derived Debug leaks tokens or extra secrets into logs.
    #[test]
    fn debug_redacts_tokens_and_extra_values() {
        let acct = sample();
        let cred = acct.credential();
        for text in [format!("{acct:?}"), format!("{cred:?}")] {
            assert!(!text.contains("access-secret-value"), "{text}");
            assert!(!text.contains("refresh-secret-value"), "{text}");
            assert!(!text.contains("extra-secret-value"), "{text}");
            assert!(text.contains("client_secret"), "keys stay visible: {text}");
        }
    }

    // Plausible wrong impl: file created with default umask (0644) → world-readable tokens;
    // or persisted fields lost/garbled on reopen.
    #[cfg(unix)]
    #[test]
    fn file_is_private_and_round_trips_across_reopen() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/accounts.db");
        {
            let store = AccountStore::open(&path).unwrap();
            store.upsert(&sample()).unwrap();
        }
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let dir_mode = std::fs::metadata(path.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);

        let store = AccountStore::open(&path).unwrap();
        let got = store.get("kiro-1").unwrap().expect("persisted");
        assert_eq!(got.access_token, "access-secret-value");
        assert_eq!(got.refresh_token.as_deref(), Some("refresh-secret-value"));
        assert_eq!(got.extra["client_secret"], "extra-secret-value");
        assert!(got.expires_at.is_some());
        assert!(store.remove("kiro-1").unwrap());
        assert!(!store.remove("kiro-1").unwrap());
        assert!(store.list().unwrap().is_empty());
    }

    // Plausible wrong impl: refresh drops the stored refresh token or wipes extra keys
    // the provider did not echo back (e.g. client registration).
    #[test]
    fn apply_refresh_keeps_refresh_token_and_merges_extra() {
        let mut acct = sample();
        let mut extra = HashMap::new();
        extra.insert("profile_arn".into(), "arn:new".into());
        acct.apply_refresh(TokenPair {
            access_token: "new-access".into(),
            refresh_token: None,
            expires_in_secs: Some(3600),
            extra,
        });
        assert_eq!(acct.access_token, "new-access");
        assert_eq!(acct.refresh_token.as_deref(), Some("refresh-secret-value"));
        assert_eq!(acct.extra["client_secret"], "extra-secret-value");
        assert_eq!(acct.extra["profile_arn"], "arn:new");
    }

    // ── Per-account egress ────────────────────────────────────────────────────────────────────

    fn ip(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    // Refutes an assignment that rewrites more than `extra` (tokens, expiry, label, revocation),
    // drops the account's other extra keys, or is not persisted: giving an account an egress
    // address must never need or alter a login.
    #[test]
    fn assigning_an_address_changes_only_extra_and_persists() {
        let store = AccountStore::in_memory().unwrap();
        let before = sample();
        store.upsert(&before).unwrap();

        let assigned = store
            .set_outbound_ip("kiro-1", Some(ip("172.30.226.2")))
            .unwrap()
            .expect("a stored account");
        assert_eq!(assigned.extra[OUTBOUND_IP_KEY], "172.30.226.2");

        let stored = store.get("kiro-1").unwrap().unwrap();
        assert_eq!(stored.extra[OUTBOUND_IP_KEY], "172.30.226.2");
        assert_eq!(stored.extra["client_secret"], "extra-secret-value");
        assert_eq!(stored.access_token, before.access_token);
        assert_eq!(stored.refresh_token, before.refresh_token);
        assert_eq!(
            stored.expires_at.map(|t| t.timestamp()),
            before.expires_at.map(|t| t.timestamp())
        );
        assert_eq!(stored.label, before.label);
        assert_eq!(stored.revoked, before.revoked);
        assert_eq!(
            stored.credential().outbound_ip().unwrap(),
            Some(ip("172.30.226.2"))
        );

        // Reassigning replaces; clearing removes the key and nothing else.
        store
            .set_outbound_ip("kiro-1", Some(ip("172.18.0.2")))
            .unwrap();
        let reassigned = store.get("kiro-1").unwrap().unwrap();
        assert_eq!(reassigned.extra[OUTBOUND_IP_KEY], "172.18.0.2");
        let cleared = store.set_outbound_ip("kiro-1", None).unwrap().unwrap();
        assert!(!cleared.extra.contains_key(OUTBOUND_IP_KEY));
        let stored = store.get("kiro-1").unwrap().unwrap();
        assert_eq!(stored.extra["client_secret"], "extra-secret-value");
        assert_eq!(stored.credential().outbound_ip().unwrap(), None);

        assert!(store
            .set_outbound_ip("missing", Some(ip("172.18.0.2")))
            .unwrap()
            .is_none());
    }

    // Refutes a login or refresh response that can set or move the address: it is the operator's,
    // so a value a provider echoes back must be ignored while its other keys still merge.
    #[test]
    fn provider_responses_never_set_or_move_the_address() {
        let echoed = HashMap::from([
            (OUTBOUND_IP_KEY.to_owned(), "10.9.9.9".to_owned()),
            ("region".to_owned(), "eu-west-1".to_owned()),
        ]);

        let mut acct = sample();
        acct.extra
            .insert(OUTBOUND_IP_KEY.into(), "172.18.0.2".into());
        acct.apply_refresh(TokenPair {
            access_token: "new".into(),
            refresh_token: None,
            expires_in_secs: Some(3600),
            extra: echoed.clone(),
        });
        assert_eq!(acct.extra[OUTBOUND_IP_KEY], "172.18.0.2");
        assert_eq!(acct.extra["region"], "eu-west-1");

        let fresh = Account::from_token_pair(
            "kiro",
            "me",
            TokenPair {
                access_token: "a".into(),
                refresh_token: None,
                expires_in_secs: None,
                extra: echoed,
            },
        );
        assert!(!fresh.extra.contains_key(OUTBOUND_IP_KEY));
        assert_eq!(fresh.extra["region"], "eu-west-1");
    }

    // Refutes persisting a refresh with a plain upsert: the account was read before the operator
    // assigned an address (the refresh was on the wire), and the late write would silently send it
    // back to the default route, or revive an address cleared in the meantime.
    #[test]
    fn a_late_write_cannot_undo_an_assignment_made_meanwhile() {
        let store = AccountStore::in_memory().unwrap();
        store.upsert(&sample()).unwrap();

        let mut in_flight = store.get("kiro-1").unwrap().unwrap();
        store
            .set_outbound_ip("kiro-1", Some(ip("172.30.226.2")))
            .unwrap();
        in_flight.access_token = "refreshed".into();
        store.upsert_keeping_outbound_ip(&mut in_flight).unwrap();

        assert_eq!(
            in_flight.extra[OUTBOUND_IP_KEY], "172.30.226.2",
            "the copy in hand is corrected too"
        );
        let stored = store.get("kiro-1").unwrap().unwrap();
        assert_eq!(stored.access_token, "refreshed", "the refresh is persisted");
        assert_eq!(stored.extra[OUTBOUND_IP_KEY], "172.30.226.2");

        let mut in_flight = store.get("kiro-1").unwrap().unwrap();
        store.set_outbound_ip("kiro-1", None).unwrap();
        store.upsert_keeping_outbound_ip(&mut in_flight).unwrap();
        assert!(!in_flight.extra.contains_key(OUTBOUND_IP_KEY));
        let stored = store.get("kiro-1").unwrap().unwrap();
        assert!(!stored.extra.contains_key(OUTBOUND_IP_KEY));
    }

    // Refutes a credential that hides an unusable assignment (`.ok()`): the pipeline would then
    // send a pinned account out through the default route.
    #[test]
    fn a_credential_reports_an_unusable_assignment() {
        let mut acct = sample();
        assert_eq!(acct.credential().outbound_ip().unwrap(), None);
        acct.extra
            .insert(OUTBOUND_IP_KEY.into(), "not-an-ip".into());
        assert!(acct.credential().outbound_ip().is_err());
    }
}
