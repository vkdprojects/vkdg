//! Provider connection management for VKDG.
//!
//! Central crate for upstream connection state, credential lifecycle,
//! and routing eligibility. The catalog is the source of truth for
//! which connections are available to the pipeline.

pub mod accounts;
pub mod catalog;
pub mod connection;
pub mod credentials;
pub mod egress;
pub mod latency;
pub mod quota;
pub mod session;
pub mod spend;

pub use accounts::{Account, AccountStore, Credential, TokenPair};
pub use catalog::ConnectionCatalog;
pub use connection::{
    AuthKind, Connection, ConnectionConfig, ConnectionGuard, ConnectionState, ProviderKind,
    TokenState,
};
pub use credentials::{CredentialManager, TokenRefresher, REFRESH_AHEAD};
pub use egress::{error_chain, outbound_ip, parse_outbound_ip, SourceClients, OUTBOUND_IP_KEY};
pub use latency::{EwmaLatency, LatencyTracker};
pub use quota::{QuotaTracker, QuotaWindow};
pub use session::{SessionPin, SessionRegistry};
pub use spend::{
    LimitStatus, SpendLimit, SpendLimits, SpendPeriod, SpendStatus, SpendTracker, TotalCounter,
    TotalStore, SPEND_CAP,
};
