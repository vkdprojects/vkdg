use std::collections::HashMap;
use std::sync::Arc;

use futures::future::BoxFuture;
use vkdg_connections::{TokenPair, TokenRefresher};
use vkdg_core::VkdgError;

use crate::{ProviderAdapter, ProviderError};

/// Holds all registered provider adapters.
///
/// Populated at startup with built-in providers.
/// Operators can add custom providers via [`register`][Self::register].
///
/// The table is swapped whole by [`ProviderRegistry::replace`] when plugins are
/// installed or removed, so every holder of the same `Arc` sees the change.
pub struct ProviderRegistry {
    adapters: parking_lot::RwLock<Arc<AdapterTable>>,
}

type AdapterTable = HashMap<String, Arc<dyn ProviderAdapter>>;

impl ProviderRegistry {
    pub fn empty() -> Self {
        Self {
            adapters: parking_lot::RwLock::new(Arc::default()),
        }
    }

    fn table(&self) -> Arc<AdapterTable> {
        Arc::clone(&self.adapters.read())
    }

    /// Take `other`'s adapters (built-ins plus freshly loaded plugins).
    pub fn replace(&self, other: ProviderRegistry) {
        *self.adapters.write() = other.adapters.into_inner();
    }

    /// Register a provider adapter. [`id()`][ProviderAdapter::id] is used as the key.
    /// Overwrites if already registered.
    pub fn register(&mut self, adapter: Arc<dyn ProviderAdapter>) {
        Arc::make_mut(self.adapters.get_mut()).insert(adapter.id().to_string(), adapter);
    }

    /// Register an adapter only if its id is free.
    ///
    /// Used for out-of-tree plugins: an adapter receives the credentials of every
    /// connection that names its id, so a plugin claiming `anthropic` or `kiro`
    /// must not silently replace the built-in one.
    pub fn try_register(&mut self, adapter: Arc<dyn ProviderAdapter>) -> Result<(), String> {
        let id = adapter.id().to_owned();
        let table = Arc::make_mut(self.adapters.get_mut());
        if table.contains_key(&id) {
            return Err(format!("provider id '{id}' is already registered"));
        }
        table.insert(id, adapter);
        Ok(())
    }

    /// Look up by provider id (e.g. "anthropic", "openai", "gemini").
    pub fn get(&self, id: &str) -> Option<Arc<dyn ProviderAdapter>> {
        self.adapters.read().get(id).cloned()
    }

    /// Highest list price any registered provider declares for `model`.
    /// Used before routing, when the serving provider is not yet known, so a
    /// budget check errs toward refusing. Order-independent.
    pub fn max_price(&self, model: &str) -> Option<vkdg_core::pricing::ModelPrice> {
        self.table()
            .values()
            .filter_map(|a| vkdg_core::pricing::price_for(a.prices(), model))
            .max_by_key(|p| (p.input_per_mtok, p.output_per_mtok))
            .cloned()
    }

    /// All registered provider ids.
    pub fn ids(&self) -> Vec<String> {
        self.table().keys().cloned().collect()
    }

    /// Number of registered providers.
    pub fn len(&self) -> usize {
        self.table().len()
    }

    pub fn is_empty(&self) -> bool {
        self.table().is_empty()
    }
}

/// Dispatches account refresh to the owning plugin's [`OAuthProvider`](crate::OAuthProvider).
impl TokenRefresher for ProviderRegistry {
    fn refresh<'a>(
        &'a self,
        provider: &'a str,
        refresh_token: &'a str,
        extra: &'a HashMap<String, String>,
    ) -> BoxFuture<'a, vkdg_core::Result<TokenPair>> {
        Box::pin(async move {
            let adapter = self.get(provider).ok_or_else(|| VkdgError::ConfigInvalid {
                field: "account.provider".into(),
                message: format!("no provider plugin registered for '{provider}'"),
            })?;
            let oauth = adapter.oauth().ok_or_else(|| VkdgError::ConfigInvalid {
                field: "account.provider".into(),
                message: format!("provider '{provider}' does not support OAuth refresh"),
            })?;
            oauth
                .refresh_token(refresh_token, extra)
                .await
                .map_err(|e| match e {
                    // Keep revocation typed so the credential manager can stop
                    // retrying instead of hitting the refresh endpoint every request.
                    ProviderError::CredentialRevoked { status, message } => {
                        VkdgError::CredentialRevoked { status, message }
                    }
                    other => VkdgError::PluginError {
                        plugin_id: provider.to_owned(),
                        message: other.to_string(),
                    },
                })
        })
    }
}

#[cfg(test)]
mod try_register_tests {
    use super::*;
    use crate::{PreparedRequest, ProviderError};
    use vkdg_connections::{ConnectionConfig, Credential};
    use vkdg_operations::Operation;

    struct Named(&'static str, &'static str);

    impl ProviderAdapter for Named {
        fn id(&self) -> &str {
            self.0
        }
        fn display_name(&self) -> &str {
            self.1
        }
        fn prepare(
            &self,
            _: &Operation,
            _: &ConnectionConfig,
            _: &Credential,
        ) -> Result<PreparedRequest, ProviderError> {
            Err(ProviderError::UnsupportedOperation)
        }
    }

    // A plugin claiming a built-in id would receive that provider's credentials.
    #[test]
    fn taken_id_is_refused_and_the_original_stays() {
        let mut r = ProviderRegistry::empty();
        r.register(Arc::new(Named("anthropic", "built-in")));
        let err = r
            .try_register(Arc::new(Named("anthropic", "impostor")))
            .unwrap_err();
        assert!(err.contains("anthropic"), "{err}");
        assert_eq!(r.get("anthropic").unwrap().display_name(), "built-in");
        assert!(r
            .try_register(Arc::new(Named("community", "plugin")))
            .is_ok());
        assert!(r.get("community").is_some());
    }

    // Refutes a default that opts every provider into account egress: only a provider that has
    // migrated its own login, refresh, usage and catalog calls may say yes.
    #[test]
    fn a_provider_that_says_nothing_does_not_support_account_egress() {
        assert!(!Named("community", "plugin").supports_account_outbound_ip());
    }
}

#[cfg(test)]
mod price_tests {
    use super::*;
    use vkdg_core::pricing::ModelPrice;

    struct Priced(&'static str, &'static [ModelPrice]);
    impl ProviderAdapter for Priced {
        fn id(&self) -> &str {
            self.0
        }
        fn display_name(&self) -> &str {
            self.0
        }
        fn prepare(
            &self,
            _: &vkdg_operations::Operation,
            _: &vkdg_connections::ConnectionConfig,
            _: &vkdg_connections::Credential,
        ) -> Result<crate::PreparedRequest, ProviderError> {
            Err(ProviderError::UnsupportedOperation)
        }
        fn prices(&self) -> &[ModelPrice] {
            self.1
        }
    }

    // Installing a provider plugin used to need a restart: every holder of the
    // registry Arc (pipeline, credential refresh, admin) must see the swap.
    #[test]
    fn replace_is_seen_through_every_shared_handle() {
        let live = Arc::new(ProviderRegistry::empty());
        let held_elsewhere = Arc::clone(&live);
        assert!(held_elsewhere.get("community").is_none());
        let mut next = ProviderRegistry::empty();
        next.register(Arc::new(Priced("community", &[])));
        live.replace(next);
        assert!(held_elsewhere.get("community").is_some());
        live.replace(ProviderRegistry::empty());
        assert!(
            held_elsewhere.get("community").is_none(),
            "removed plugin is gone"
        );
    }

    // Before routing the provider is unknown: a budget check must assume the
    // dearest one, whatever order the registry holds them in.
    #[test]
    fn max_price_is_the_dearest_listing() {
        const CHEAP: &[ModelPrice] = &[ModelPrice::new("m-*", 1_000_000, 2_000_000)];
        const DEAR: &[ModelPrice] = &[ModelPrice::new("m-*", 4_000_000, 8_000_000)];
        let mut r = ProviderRegistry::empty();
        r.register(Arc::new(Priced("a", CHEAP)));
        r.register(Arc::new(Priced("b", DEAR)));
        r.register(Arc::new(Priced("sub", &[])));
        assert_eq!(r.max_price("m-1").unwrap().input_per_mtok, 4_000_000);
        assert!(r.max_price("other").is_none());
    }
}
