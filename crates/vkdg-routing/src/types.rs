use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use vkdg_core::{ConnectionId, ExcludedCandidate};

// ── Newtypes ──────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RouteId(pub String);

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ConnectionWeight(pub u32);

// ── Plugin hooks ──────────────────────────────────────────────────────────────

/// Plugin ids run for requests on a route. Only phases the pipeline executes
/// exist here: a config field nothing reads is worse than no field.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginHooks {
    /// Auth plugins, in order. Each runs after the client's vkdg key has been
    /// accepted and can only narrow access: anything but an explicit allow denies.
    #[serde(default)]
    pub auth: Vec<String>,
}

// ── Tiers ─────────────────────────────────────────────────────────────────────

/// Which pool of capacity a connection draws on. `SubscriptionFirst` spends the
/// lowest tier first, so declaration order is priority order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Tier {
    /// A flat-rate account (an OAuth login with a usage window): spent first.
    Subscription,
    /// A metered API key: the paid fallback, spent only when no subscription can serve.
    Api,
}

impl Tier {
    /// The connection tag that pins a connection to this tier whatever its credentials say.
    pub const fn tag(self) -> &'static str {
        match self {
            Tier::Subscription => "subscription",
            Tier::Api => "api",
        }
    }

    /// The tier of a connection from its `tags` and from whether it signs in with a
    /// subscription login (`subscription_login`: a persisted account on a provider
    /// that has an OAuth login).
    ///
    /// An explicit tag wins. Without one only a subscription login is a subscription;
    /// every other credential (API key, `OAuth2` client credentials, an API key kept as
    /// an account) is metered. Both tags at once is ambiguous and resolves to the tier
    /// that is spent last, so a mistake never spends the paid API first.
    pub fn derive(tags: &[String], subscription_login: bool) -> Self {
        match (
            Self::Subscription.is_tagged(tags),
            Self::Api.is_tagged(tags),
        ) {
            (_, true) => Tier::Api,
            (true, false) => Tier::Subscription,
            (false, false) if subscription_login => Tier::Subscription,
            (false, false) => Tier::Api,
        }
    }

    /// True when `tags` carry both tier tags: the connection cannot be in two tiers.
    pub fn conflicting_tags(tags: &[String]) -> bool {
        Self::Subscription.is_tagged(tags) && Self::Api.is_tagged(tags)
    }

    fn is_tagged(self, tags: &[String]) -> bool {
        tags.iter()
            .any(|t| t.trim().eq_ignore_ascii_case(self.tag()))
    }
}

// ── Strategy kind ─────────────────────────────────────────────────────────────

/// How the previous step's response is injected into the next step's messages.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InjectMode {
    /// Append the previous response as an assistant message before the last user message.
    /// This creates a natural dialogue: user → assistant (previous output) → user (original).
    AsAssistant,
    /// Append the previous response to the last user message:
    /// `"{original_user_message}\n\nPrevious output:\n{previous_response}"`
    AppendToUser,
    /// Prepend the previous response to the system prompt of this step.
    AsSystem,
}

/// A single step in a `PromptChain`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChainStep {
    /// Connection to use for this step. `None` = auto-route from catalog using the request model.
    pub connection_id: Option<vkdg_core::ConnectionId>,
    /// System prompt override for this step. Replaces (not appends) the request system.
    pub system: Option<String>,
    /// How to inject the previous step's response into this step's input.
    /// Ignored for the first step (there is no previous response).
    pub inject_previous: InjectMode,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StrategyKind {
    RoundRobin,
    LowestLatency,
    PowerOfTwoChoices,
    FallbackChain,
    /// Subscription accounts first, API keys last (see [`Tier`]). Within the winning
    /// tier a session stays on its connection while that is eligible, and a new
    /// session goes to the connection with the fewest sessions pinned to it. Unlike
    /// `FallbackChain`, the order of `targets` does not matter.
    SubscriptionFirst,
    /// Multi-factor scored strategy.
    /// `mode_pack`: "ship-fast" | "cost-saver" | "quality-first" | "offline-friendly" | "balanced"
    Scored {
        mode_pack: String,
    },
    /// Fan-out to up to `max_candidates` targets in parallel; return the fastest response.
    /// `None` means fan out to all eligible targets.
    Fusion {
        max_candidates: Option<usize>,
    },
    /// Sequential prompt chain: steps run one after another.
    /// The response of step N is injected into step N+1's messages via `inject_previous`.
    /// If any step fails, the chain aborts immediately and the error is returned to the client.
    PromptChain {
        steps: Vec<ChainStep>,
    },
}

// ── Route config ──────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RouteConfig {
    pub id: RouteId,
    /// Glob patterns — `*` suffix = prefix match, otherwise exact.
    pub match_models: Vec<String>,
    pub strategy: StrategyKind,
    pub targets: Vec<ConnectionId>,
    pub plugin_hooks: PluginHooks,
}

// ── Eligibility filter ────────────────────────────────────────────────────────

#[derive(Debug, Default)]
pub struct EligibilityFilter {
    pub excluded_connections: Vec<ConnectionId>,
    pub reason_map: HashMap<ConnectionId, String>,
}

impl EligibilityFilter {
    pub fn is_excluded(&self, id: &ConnectionId) -> bool {
        self.excluded_connections.contains(id)
    }
}

// ── Routing hints ─────────────────────────────────────────────────────────────

/// Optional live signals to improve routing decisions.
/// Populated by the gateway from `QuotaTracker` and latency measurements.
/// All maps are keyed by `ConnectionId`; absent entries use scorer defaults.
#[derive(Debug, Default, Clone)]
pub struct RoutingHints {
    /// `quota_headroom` per connection: 0.0 = exhausted, 1.0 = full
    pub quota_headroom: HashMap<ConnectionId, f32>,
    /// p50 latency per connection in milliseconds
    pub latency_p50_ms: HashMap<ConnectionId, u32>,
    /// Requests currently in flight per connection. Absent = 0.
    pub in_flight: HashMap<ConnectionId, u32>,
    /// Tier of each connection, for `SubscriptionFirst`. Absent = `Tier::Api`, so a
    /// connection nobody classified is spent last.
    pub tier: HashMap<ConnectionId, Tier>,
    /// The connection the requesting session is pinned to, if it has a live pin.
    pub session_pin: Option<ConnectionId>,
    /// Live sessions pinned to each connection. Absent = 0.
    pub session_load: HashMap<ConnectionId, u32>,
    /// Request-level mode pack override (from X-VKDG-Mode header or combo)
    pub mode_pack: Option<String>,
}

// ── Route result ──────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct RouteResult {
    pub connection_id: ConnectionId,
    pub route_id: RouteId,
    /// Whether a healthy session pin may override this decision. Ordered
    /// fallback always prefers the first eligible target, even after recovery;
    /// `subscription_first` weighs the pin itself, so it never needs the override.
    pub session_affinity: bool,
    pub excluded: Vec<ExcludedCandidate>,
    /// Non-empty only for Fusion routes. Contains all targets to dispatch in parallel.
    /// The pipeline races these and returns the first successful response.
    pub fusion_targets: Vec<ConnectionId>,
    /// Non-empty when strategy is `PromptChain`; steps to execute sequentially.
    pub chain_steps: Vec<ChainStep>,
    /// Hooks of the matched route. Empty for auto-routed requests.
    pub hooks: PluginHooks,
}
