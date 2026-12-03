//! What `subscription_first` routing reads from the gateway: each connection's tier,
//! the requesting session's pin, and how many sessions each connection holds.

use vkdg_connections::{AuthKind, ConnectionConfig};
use vkdg_core::ConnectionId;
use vkdg_provider_sdk::ProviderRegistry;
use vkdg_routing::{RoutingHints, StrategyKind, Tier};

use crate::PipelineState;

/// The tier of `config`: an explicit `subscription` / `api` tag, else a subscription
/// exactly when it signs in with a persisted account on a provider that has an OAuth
/// login. API keys, `OAuth2` client credentials and API keys kept as accounts on
/// providers without a login are metered.
///
/// An API key stored as an account on a provider that does have a login is the one
/// case credentials cannot tell apart; the console tags those `api` when it creates
/// their connection.
fn tier_of(config: &ConnectionConfig, providers: &ProviderRegistry) -> Tier {
    let subscription_login = matches!(config.auth, AuthKind::Account { .. })
        && providers
            .get(config.provider.adapter_id())
            .is_some_and(|adapter| adapter.oauth().is_some());
    Tier::derive(&config.tags, subscription_login)
}

/// Adds to `hints` what `subscription_first` reads, when some route uses it; costs one
/// route-table scan otherwise.
///
/// `session_pin` is the session's live pin. Session load is the registry's per-connection
/// count, so it costs the number of connections, not the number of sessions.
pub(super) async fn add_subscription_first_inputs(
    pipeline: &PipelineState,
    session_pin: Option<&ConnectionId>,
    hints: &mut RoutingHints,
) {
    let used = pipeline
        .router
        .routes()
        .iter()
        .any(|route| matches!(route.strategy, StrategyKind::SubscriptionFirst));
    if !used {
        return;
    }
    let providers = &pipeline.provider_registry;
    hints.tier = pipeline
        .catalog
        .map_configs(|config| tier_of(config, providers))
        .await;
    hints.session_pin = session_pin.cloned();
    if let Some(sessions) = &pipeline.session_registry {
        hints.session_load = sessions.assignments().await;
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use futures::future::BoxFuture;
    use vkdg_connections::{ConnectionCatalog, CredentialManager, ProviderKind, SessionRegistry};
    use vkdg_core::CapabilitySet;
    use vkdg_observe::DecisionRecordExporter;
    use vkdg_operations::Operation;
    use vkdg_provider_sdk::{
        Credential, OAuthConfig, OAuthFlow, OAuthProvider, PreparedRequest, ProviderAdapter,
        ProviderError, TokenPair,
    };
    use vkdg_routing::{PluginHooks, RouteConfig, RouteId, Router};

    use super::*;
    use crate::upstream::HttpClient;
    use crate::AdmissionGuard;

    /// A provider that does (`login`) or does not offer an OAuth login.
    struct Stub {
        id: &'static str,
        login: bool,
    }

    impl ProviderAdapter for Stub {
        fn id(&self) -> &'static str {
            self.id
        }
        fn display_name(&self) -> &'static str {
            "Stub"
        }
        fn prepare(
            &self,
            _: &Operation,
            _: &ConnectionConfig,
            _: &Credential,
        ) -> Result<PreparedRequest, ProviderError> {
            Err(ProviderError::UnsupportedOperation)
        }
        fn oauth(&self) -> Option<&dyn OAuthProvider> {
            if self.login {
                Some(self)
            } else {
                None
            }
        }
    }

    impl OAuthProvider for Stub {
        fn oauth_config(&self) -> OAuthConfig {
            OAuthConfig {
                flow: OAuthFlow::DeviceCode,
                authorize_url: None,
                token_url: String::new(),
                client_id: String::new(),
                scopes: vec![],
                redirect_uri: None,
                extra_auth_params: HashMap::new(),
            }
        }
        fn refresh_token<'a>(
            &'a self,
            _: &'a str,
            _: &'a HashMap<String, String>,
        ) -> BoxFuture<'a, Result<TokenPair, ProviderError>> {
            Box::pin(async { Err(ProviderError::UnsupportedOperation) })
        }
    }

    fn config(id: &str, provider: ProviderKind, auth: AuthKind, tags: &[&str]) -> ConnectionConfig {
        ConnectionConfig {
            id: ConnectionId(id.into()),
            provider,
            auth,
            models: vec!["claude-*".into()],
            max_concurrent: 10,
            weight: 1,
            tags: tags.iter().map(|t| (*t).to_owned()).collect(),
            endpoint: None,
            capabilities: CapabilitySet::default(),
        }
    }

    fn plugin(id: &str) -> ProviderKind {
        ProviderKind::Plugin { id: id.into() }
    }

    fn account(id: &str) -> AuthKind {
        AuthKind::Account {
            account_id: id.into(),
        }
    }

    fn key() -> AuthKind {
        AuthKind::ApiKey {
            env_var: "K".into(),
        }
    }

    // Plausible wrong impl: every account is a subscription (an API key kept as an
    // account on `anthropic` would then be balanced with the subscriptions and spent
    // first), or credentials are not consulted at all (nothing is a subscription).
    // Also pins the two escape hatches: an explicit tag, and an API key stored on a
    // provider that has a login.
    #[test]
    fn only_a_login_account_is_a_subscription_unless_a_tag_says_otherwise() {
        let mut providers = ProviderRegistry::empty();
        providers.register(Arc::new(Stub {
            id: "claude-code",
            login: true,
        }));
        providers.register(Arc::new(Stub {
            id: "anthropic",
            login: false,
        }));
        let oauth2 = AuthKind::OAuth2 {
            token_url: "https://t".into(),
            client_id: "c".into(),
            client_secret_env: "S".into(),
            scopes: vec![],
        };
        let cases = [
            (
                "subscription login",
                plugin("claude-code"),
                account("a"),
                vec![],
                Tier::Subscription,
            ),
            (
                "API key kept as an account",
                plugin("anthropic"),
                account("a"),
                vec![],
                Tier::Api,
            ),
            (
                "API key account on a login provider, tagged",
                plugin("claude-code"),
                account("a"),
                vec!["api"],
                Tier::Api,
            ),
            (
                "API key from the environment",
                ProviderKind::Anthropic,
                key(),
                vec![],
                Tier::Api,
            ),
            (
                "client credentials are not a consumer subscription",
                plugin("claude-code"),
                oauth2,
                vec![],
                Tier::Api,
            ),
            (
                "explicit tag beats the credential",
                ProviderKind::Anthropic,
                key(),
                vec!["subscription"],
                Tier::Subscription,
            ),
            (
                "provider nobody registered",
                plugin("nope"),
                account("a"),
                vec![],
                Tier::Api,
            ),
        ];
        for (what, provider, auth, tags, expected) in cases {
            let c = config("c", provider, auth, &tags);
            assert_eq!(tier_of(&c, &providers), expected, "{what}");
        }
    }

    fn pipeline(strategy: StrategyKind) -> PipelineState {
        let connections = vec![
            config("sub", plugin("claude-code"), key(), &["subscription"]),
            config("claude-api", ProviderKind::Anthropic, key(), &[]),
        ];
        let route = RouteConfig {
            id: RouteId("claude".into()),
            match_models: vec!["claude-*".into()],
            strategy,
            targets: connections.iter().map(|c| c.id.clone()).collect(),
            plugin_hooks: PluginHooks::default(),
        };
        PipelineState::minimal(
            Arc::new(AdmissionGuard::new(10)),
            Arc::new(Router::new(vec![route])),
            Arc::new(ConnectionCatalog::new(connections)),
            Arc::new(CredentialManager::new()),
            Arc::new(HttpClient::new()),
            Arc::new(DecisionRecordExporter::new()),
            Arc::new(ProviderRegistry::empty()),
        )
    }

    // Plausible wrong impl: the inputs are gathered for every route kind, charging the
    // session scan to traffic that never reads it; or they are never gathered and the
    // strategy sees no tiers (every target reads as the paid API) and no pins.
    #[tokio::test]
    async fn inputs_are_gathered_only_when_a_route_reads_them() {
        let sub = ConnectionId("sub".into());
        for (strategy, read) in [
            (StrategyKind::SubscriptionFirst, true),
            (StrategyKind::FallbackChain, false),
        ] {
            let mut p = pipeline(strategy);
            let sessions = SessionRegistry::new(3600);
            sessions.pin("s1".into(), sub.clone()).await;
            sessions.pin("s2".into(), sub.clone()).await;
            p.session_registry = Some(sessions);

            let mut hints = RoutingHints::default();
            add_subscription_first_inputs(&p, Some(&sub), &mut hints).await;

            if read {
                assert_eq!(hints.tier[&sub], Tier::Subscription);
                assert_eq!(hints.tier[&ConnectionId("claude-api".into())], Tier::Api);
                assert_eq!(hints.session_pin, Some(sub.clone()));
                assert_eq!(hints.session_load, HashMap::from([(sub.clone(), 2)]));
            } else {
                assert!(hints.tier.is_empty() && hints.session_load.is_empty());
                assert_eq!(hints.session_pin, None);
            }
        }
    }
}
