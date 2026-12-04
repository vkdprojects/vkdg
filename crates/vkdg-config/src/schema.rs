use serde::{Deserialize, Serialize};
use vkdg_connections::{SpendLimits, SpendPeriod};

/// Top-level gateway configuration (parsed from YAML).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GatewayConfig {
    /// Listening address, e.g. `"0.0.0.0:8080"`.
    pub listen: String,
    pub connections: Vec<ConnectionDef>,
    pub routes: Vec<RouteDef>,
    pub limits: Option<LimitsDef>,
    pub observe: Option<ObserveDef>,
    /// Prepended to every conversation request as the first system message.
    /// If the request already has a system prompt, this is prepended to it.
    #[serde(default)]
    pub global_system_prompt: Option<String>,
    /// Explicit, bounded efficiency policies. Defaults preserve passthrough.
    #[serde(default)]
    pub efficiency: vkdg_core::efficiency::EfficiencyConfig,
}

/// A typo'd field (`base_ur:`, `env_vr:`) is an error, never silently dropped:
/// a dropped `base_url` sends traffic to a provider's default host.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConnectionDef {
    pub id: String,
    /// `anthropic` | `openai` | `google` | a provider plugin id (`kiro`, `codex`)
    /// | `openai-compat` / `anthropic-compat` (with `base_url`) | `custom:<url>`.
    pub provider: String,
    /// Endpoint of an `openai-compat` or `anthropic-compat` connection, e.g.
    /// `http://localhost:11434`. Refused for every other provider.
    #[serde(default)]
    pub base_url: Option<String>,
    /// Which of a provider's endpoints this connection uses, when it has more
    /// than one. Only `kiro` has them today: `runtime` (the Kiro IDE plane) and
    /// `codewhisperer` (the `CodeWhisperer` plane). They keep separate rate-limit
    /// buckets, so two connections on the same account — one per endpoint — add
    /// capacity instead of sharing it. Omitted, the plugin picks by credential.
    #[serde(default)]
    pub endpoint: Option<String>,
    pub auth: AuthDef,
    pub models: Vec<String>,
    pub max_concurrent: Option<u32>,
    pub weight: Option<u32>,
    /// Free-form labels, e.g. `[primary]`, `[fast, cheap]`.
    #[serde(default)]
    pub tags: Vec<String>,
    /// Stops routing to this connection once the priced spend counted for it
    /// reaches any of these limits: at most one per period (`hour`, `day`, `week`,
    /// `month`, `total`), at most five. Omitted or empty = no limit. Written to the
    /// store only when set, so a binary that predates the field still reads the
    /// store after a rollback.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub spend_limits: Vec<SpendLimitDef>,
}

/// One entry of `spend_limits:`. The numbers are checked when the config
/// snapshot is built or a console save arrives ([`SpendLimitDef::build_all`]),
/// not when parsed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpendLimitDef {
    /// Dollars of priced spend at which the connection stops taking requests.
    /// Greater than 0, at most 10,000,000.
    pub usd: f64,
    /// What the amount counts over: `hour`, `day`, `week` and `month` are rolling
    /// windows (60 minutes, 24 hours, 7 days, 30 days; not calendar periods);
    /// `total` is everything since the limit was created or its counter reset.
    pub per: SpendPeriod,
}

impl SpendLimitDef {
    /// The checked limits of one connection, ready for the spend tracker.
    ///
    /// # Errors
    /// A message naming the period at fault: a period given twice, more than five
    /// entries, or an amount that is not a number between 0 and 10,000,000.
    pub fn build_all(defs: &[Self]) -> Result<SpendLimits, String> {
        SpendLimits::new(defs.iter().map(|def| (def.per, def.usd)))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum AuthDef {
    ApiKey {
        env_var: String,
    },
    OAuth2 {
        token_url: String,
        client_id: String,
        client_secret_env: String,
        scopes: Vec<String>,
    },
    /// A persisted provider account created by `vkdg login <provider>`
    /// (OAuth device code, PKCE, or token import). Refresh is done by the plugin.
    Account {
        /// Account id as printed by `vkdg login` / `vkdg accounts list`.
        account: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RouteDef {
    pub id: String,
    pub match_models: Vec<String>,
    /// `"round_robin"` | `"fallback_chain"` | `"lowest_latency"` | `"power_of_two_choices"`
    /// | `"subscription_first"` (subscription accounts first, API keys last; tier comes
    /// from the connection's `subscription` / `api` tag, else from its credentials).
    pub strategy: String,
    /// Connection ids.
    pub targets: Vec<String>,
    /// Plugin hooks for this route, e.g. `hooks: { auth: [my-sso] }`.
    #[serde(default)]
    pub hooks: vkdg_routing::PluginHooks,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LimitsDef {
    pub max_concurrent_requests: Option<usize>,
    pub max_body_bytes: Option<u64>,
    /// Allow only these addresses or CIDR ranges (v4/v6). Empty = allow all.
    #[serde(default)]
    pub ip_allowlist: Vec<String>,
    /// Block these addresses or CIDR ranges (v4/v6). Wins over the allowlist.
    #[serde(default)]
    pub ip_blocklist: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ObserveDef {
    pub otlp_endpoint: Option<String>,
    pub log_level: Option<String>,
    /// `"pretty"` | `"json"`
    pub log_format: Option<String>,
}
