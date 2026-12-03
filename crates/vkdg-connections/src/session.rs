//! Session affinity registry.
//!
//! Maps authenticated session IDs to the last-good connection used.
//! Avoids switching connections mid-conversation: each turn in a
//! multi-turn session prefers the same account it used before.
//!
//! Pins have TTL and are invalidated when the connection becomes unhealthy.
//! The registry also counts the sessions pinned to each connection, which is
//! what balances new sessions across equivalent accounts
//! ([`SessionRegistry::assignments`]).
//! Phase E: persist across restarts (SQLite).

use std::collections::HashMap;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use tokio::sync::RwLock;

use vkdg_core::ConnectionId;

#[derive(Debug, Clone)]
pub struct SessionPin {
    pub connection_id: ConnectionId,
    pub pinned_at: DateTime<Utc>,
    pub ttl_secs: u64,
}

impl SessionPin {
    #[allow(clippy::cast_sign_loss)] // age is non-negative duration; sign loss harmless
    pub fn is_expired(&self) -> bool {
        let age = Utc::now().signed_duration_since(self.pinned_at);
        age.num_seconds() as u64 > self.ttl_secs
    }
}

/// The pins and, kept in step with them under one lock, how many sessions each
/// connection holds. The counts make [`SessionRegistry::assignments`] cost
/// the number of connections, not the number of sessions ever seen.
#[derive(Default)]
struct Pins {
    by_session: HashMap<String, SessionPin>,
    per_connection: HashMap<ConnectionId, u32>,
}

impl Pins {
    fn hold(&mut self, connection_id: &ConnectionId) {
        *self
            .per_connection
            .entry(connection_id.clone())
            .or_insert(0) += 1;
    }

    fn release(&mut self, connection_id: &ConnectionId) {
        if let Some(count) = self.per_connection.get_mut(connection_id) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                self.per_connection.remove(connection_id);
            }
        }
    }
}

pub struct SessionRegistry {
    pins: RwLock<Pins>,
    default_ttl_secs: u64,
}

impl SessionRegistry {
    pub fn new(default_ttl_secs: u64) -> Arc<Self> {
        Arc::new(Self {
            pins: RwLock::new(Pins::default()),
            default_ttl_secs,
        })
    }

    /// Get the pinned connection for a session, if any and not expired.
    pub async fn get(&self, session_id: &str) -> Option<ConnectionId> {
        let pins = self.pins.read().await;
        let pin = pins.by_session.get(session_id)?;
        if pin.is_expired() {
            None
        } else {
            Some(pin.connection_id.clone())
        }
    }

    /// Pin a session to a connection after a successful response.
    pub async fn pin(&self, session_id: String, connection_id: ConnectionId) {
        let mut pins = self.pins.write().await;
        pins.hold(&connection_id);
        let replaced = pins.by_session.insert(
            session_id,
            SessionPin {
                connection_id,
                pinned_at: Utc::now(),
                ttl_secs: self.default_ttl_secs,
            },
        );
        if let Some(old) = replaced {
            pins.release(&old.connection_id);
        }
    }

    /// Invalidate a session pin (e.g., when its connection goes unhealthy).
    pub async fn invalidate(&self, session_id: &str) {
        let mut pins = self.pins.write().await;
        if let Some(old) = pins.by_session.remove(session_id) {
            pins.release(&old.connection_id);
        }
    }

    /// Sessions pinned to each connection; a connection with none is absent.
    ///
    /// A pin counts from its last turn until it is purged, so an idle session keeps
    /// weighing on its connection for up to its TTL plus one [`purge_expired`] period:
    /// this is recent load, not a head count of open conversations. Costs the number of
    /// connections, never the number of sessions, so it is cheap on every request.
    ///
    /// [`purge_expired`]: SessionRegistry::purge_expired
    pub async fn assignments(&self) -> HashMap<ConnectionId, u32> {
        self.pins.read().await.per_connection.clone()
    }

    /// Purge expired pins. Call periodically.
    pub async fn purge_expired(&self) -> usize {
        let mut pins = self.pins.write().await;
        let expired: Vec<String> = pins
            .by_session
            .iter()
            .filter(|(_, pin)| pin.is_expired())
            .map(|(session, _)| session.clone())
            .collect();
        for session in &expired {
            if let Some(old) = pins.by_session.remove(session) {
                pins.release(&old.connection_id);
            }
        }
        expired.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conn(id: &str) -> ConnectionId {
        ConnectionId(id.into())
    }

    /// Ages a session's pin past its TTL without waiting for it.
    async fn age(r: &SessionRegistry, session: &str, secs: i64) {
        let mut pins = r.pins.write().await;
        let pin = pins.by_session.get_mut(session).expect("pinned");
        pin.pinned_at = Utc::now() - chrono::Duration::seconds(secs);
    }

    // Plausible wrong impl: get returns pin even after TTL expires
    #[tokio::test]
    async fn expired_pin_not_returned() {
        let r = SessionRegistry::new(1);
        r.pin("sess-x".into(), conn("conn-a")).await;
        age(&r, "sess-x", 2).await;
        assert!(
            r.get("sess-x").await.is_none(),
            "expired pin must not be returned"
        );
    }

    // Plausible wrong impl: valid pin not returned
    #[tokio::test]
    async fn valid_pin_returned() {
        let r = SessionRegistry::new(3600);
        r.pin("sess-1".into(), conn("conn-a")).await;
        assert_eq!(r.get("sess-1").await, Some(conn("conn-a")));
    }

    // Plausible wrong impl: invalidate doesn't remove pin
    #[tokio::test]
    async fn invalidate_removes_pin() {
        let r = SessionRegistry::new(3600);
        r.pin("sess-1".into(), conn("conn-a")).await;
        r.invalidate("sess-1").await;
        assert!(r.get("sess-1").await.is_none());
    }

    // Plausible wrong impl: purge removes non-expired pins
    #[tokio::test]
    async fn purge_only_removes_expired() {
        let r = SessionRegistry::new(3600);
        r.pin("valid".into(), conn("c")).await;
        r.pin("expired".into(), conn("c")).await;
        age(&r, "expired", 7200).await;
        let removed = r.purge_expired().await;
        assert_eq!(removed, 1);
        assert!(r.get("valid").await.is_some());
    }

    // Plausible wrong impl: the count only ever grows. A session that re-pins to
    // another connection, is invalidated or expires must stop weighing on the old
    // one, or a connection that served many sessions long ago never gets another.
    #[tokio::test]
    async fn assignments_follow_every_pin_move_invalidation_and_purge() {
        let r = SessionRegistry::new(3600);
        r.pin("a".into(), conn("x")).await;
        r.pin("b".into(), conn("x")).await;
        r.pin("c".into(), conn("y")).await;
        assert_eq!(
            r.assignments().await,
            HashMap::from([(conn("x"), 2), (conn("y"), 1)])
        );

        // A again on the same connection is not a second session.
        r.pin("a".into(), conn("x")).await;
        assert_eq!(r.assignments().await.get(&conn("x")), Some(&2));

        // B moves to y.
        r.pin("b".into(), conn("y")).await;
        assert_eq!(
            r.assignments().await,
            HashMap::from([(conn("x"), 1), (conn("y"), 2)])
        );

        r.invalidate("a").await;
        r.invalidate("a").await; // already gone: no double release
        assert_eq!(
            r.assignments().await,
            HashMap::from([(conn("y"), 2)]),
            "a connection with no sessions is absent"
        );

        age(&r, "c", 7200).await;
        assert_eq!(r.purge_expired().await, 1);
        assert_eq!(r.assignments().await, HashMap::from([(conn("y"), 1)]));
        assert_eq!(r.purge_expired().await, 0, "nothing left to release twice");
    }
}
