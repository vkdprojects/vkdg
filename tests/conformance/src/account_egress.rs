// Per-account egress through the whole pipeline, against loopback fixtures (no paid upstream).
//
// Account-backed Anthropic API connections (`AuthKind::Account`, `x-api-key`) point at fake
// upstreams; the upstream records which address each request came from. Linux answers for all of
// 127.0.0.0/8, so 127.0.0.2 and 127.0.0.3 are two distinct bindable source addresses.
//
// Plausible wrong impls defeated: a send path (single, fusion, prompt chain) that ignores the
// account's `outbound_ip`; an unassigned account that stops using the default route; an assigned
// account that falls back to the default route when its address cannot be used.

#![cfg(target_os = "linux")]

use std::collections::HashMap;
use std::future::Future;
use std::net::IpAddr;
use std::pin::Pin;
use std::sync::Arc;

use vkdg_connections::{
    Account, AccountStore, AuthKind, ConnectionCatalog, ConnectionConfig, CredentialManager,
    ProviderKind, TokenPair, TokenRefresher,
};
use vkdg_core::pipeline::PipelineCtx;
use vkdg_core::{ApiType, ClientId, ConnectionId, RequestEnvelope, RequestId, TenantId, VkdgError};
use vkdg_http::pipeline::run_conversation_pipeline;
use vkdg_http::upstream::HttpClient;
use vkdg_http::{AdmissionGuard, PipelineState};
use vkdg_observe::DecisionRecordExporter;
use vkdg_operations::{
    CapabilitySet, ConversationRequest, Message, MessageContent, Operation, Role,
};
use vkdg_provider_anthropic::AnthropicAdapter;
use vkdg_provider_sdk::ProviderRegistry;
use vkdg_routing::{
    ChainStep, InjectMode, PluginHooks, RouteConfig, RouteId, Router, StrategyKind,
};

use crate::fake_upstream::{FakeUpstream, FakeUpstreamBehavior};

fn ip(address: &str) -> IpAddr {
    address.parse().unwrap()
}

/// Accounts here never expire, so the credential manager serves them without refreshing.
struct NoRefresh;

impl TokenRefresher for NoRefresh {
    fn refresh<'a>(
        &'a self,
        _provider: &'a str,
        _refresh_token: &'a str,
        _extra: &'a HashMap<String, String>,
    ) -> Pin<Box<dyn Future<Output = vkdg_core::Result<TokenPair>> + Send + 'a>> {
        Box::pin(async { Err(VkdgError::Unauthenticated) })
    }
}

fn account(id: &str, outbound_ip: Option<&str>) -> Account {
    Account {
        id: id.into(),
        provider: "anthropic".into(),
        label: id.into(),
        access_token: format!("sk-ant-{id}"),
        refresh_token: None,
        expires_at: None,
        extra: outbound_ip
            .map(|address| HashMap::from([("outbound_ip".to_owned(), address.to_owned())]))
            .unwrap_or_default(),
        revoked: None,
    }
}

/// One account-backed connection per entry (connection id = account id), each served by its own
/// fake upstream. `strategy` adds a route over all of them; without it requests are pinned.
fn make_pipeline(
    entries: &[(&str, Option<&str>, &FakeUpstream)],
    strategy: Option<StrategyKind>,
) -> Arc<PipelineState> {
    let store = Arc::new(AccountStore::in_memory().unwrap());
    let mut configs = Vec::new();
    let mut targets = Vec::new();
    for (id, outbound_ip, upstream) in entries {
        store.upsert(&account(id, *outbound_ip)).unwrap();
        configs.push(ConnectionConfig {
            id: ConnectionId((*id).into()),
            provider: ProviderKind::AnthropicCompat {
                base_url: upstream.base_url.clone(),
            },
            auth: AuthKind::Account {
                account_id: (*id).into(),
            },
            models: vec!["claude-*".into()],
            max_concurrent: 10,
            weight: 1,
            tags: vec![],
            endpoint: None,
            capabilities: CapabilitySet::default(),
        });
        targets.push(ConnectionId((*id).into()));
    }
    let routes = strategy
        .map(|strategy| {
            vec![RouteConfig {
                id: RouteId("egress".into()),
                match_models: vec!["claude-*".into()],
                strategy,
                targets,
                plugin_hooks: PluginHooks::default(),
            }]
        })
        .unwrap_or_default();
    let mut registry = ProviderRegistry::empty();
    registry.register(Arc::new(AnthropicAdapter));
    Arc::new(PipelineState::minimal(
        Arc::new(AdmissionGuard::new(10)),
        Arc::new(Router::new(routes)),
        Arc::new(ConnectionCatalog::new(configs)),
        Arc::new(CredentialManager::new().with_accounts(store, Arc::new(NoRefresh))),
        Arc::new(HttpClient::new()),
        Arc::new(DecisionRecordExporter::new()),
        Arc::new(registry),
    ))
}

/// Runs one non-streaming request and returns the HTTP status. `pinned` names the connection to
/// use; `None` lets the route decide.
async fn call(pipeline: &Arc<PipelineState>, pinned: Option<&str>) -> u16 {
    let envelope = RequestEnvelope {
        request_id: RequestId::new(),
        client_id: ClientId("account-egress-test".into()),
        tenant_id: TenantId("default".into()),
        session_key: None,
        api_type: ApiType::AnthropicMessages,
        model_requested: "claude-sonnet-4-6".into(),
        deadline: None,
        mode_pack_override: None,
        compression_override: None,
        cache_bypass: true,
        content_storage_bypass: false,
        include_think_tags: false,
        client_ip: None,
    };
    let mut ctx = PipelineCtx::new(envelope);
    ctx.pinned_connection = pinned.map(|id| ConnectionId(id.into()));
    let op = Operation::Conversation(ConversationRequest {
        model: "claude-sonnet-4-6".into(),
        messages: vec![Message {
            role: Role::User,
            content: MessageContent::Text("ping".into()),
        }],
        max_tokens: Some(10),
        ..Default::default()
    });
    run_conversation_pipeline(Arc::clone(pipeline), ctx, op)
        .await
        .status()
        .as_u16()
}

async fn answering(content: &str) -> FakeUpstream {
    FakeUpstream::spawn(FakeUpstreamBehavior::AnthropicOk {
        content: content.into(),
    })
    .await
}

/// Refutes a single-request path that ignores the account's address, shares one pool between
/// accounts, or sends an unassigned account anywhere but the default route (127.0.0.1 to a
/// loopback upstream).
#[tokio::test]
async fn each_account_leaves_from_its_own_address_and_unassigned_keeps_the_default() {
    let (fa, fb, fc) = (
        answering("a").await,
        answering("b").await,
        answering("c").await,
    );
    let pipeline = make_pipeline(
        &[
            ("acct-a", Some("127.0.0.2"), &fa),
            ("acct-b", Some("127.0.0.3"), &fb),
            ("acct-c", None, &fc),
        ],
        None,
    );

    for _ in 0..2 {
        for id in ["acct-a", "acct-b", "acct-c"] {
            assert_eq!(call(&pipeline, Some(id)).await, 200, "{id}");
        }
    }

    assert_eq!(fa.peers(), [ip("127.0.0.2"); 2]);
    assert_eq!(fb.peers(), [ip("127.0.0.3"); 2]);
    assert_eq!(fc.peers(), [ip("127.0.0.1"); 2]);
}

/// Refutes the special send paths forgetting the account's address: each prompt-chain step and
/// each fusion branch must leave from the address of the account it runs on.
#[tokio::test]
async fn chain_steps_and_fusion_branches_keep_each_accounts_address() {
    let (fa, fb) = (answering("draft").await, answering("final").await);
    let step = |id: &str| ChainStep {
        connection_id: Some(ConnectionId(id.into())),
        system: None,
        inject_previous: InjectMode::AsAssistant,
    };
    let chain = make_pipeline(
        &[
            ("acct-a", Some("127.0.0.2"), &fa),
            ("acct-b", Some("127.0.0.3"), &fb),
        ],
        Some(StrategyKind::PromptChain {
            steps: vec![step("acct-a"), step("acct-b")],
        }),
    );
    assert_eq!(call(&chain, None).await, 200);
    assert_eq!(fa.peers(), [ip("127.0.0.2")]);
    assert_eq!(fb.peers(), [ip("127.0.0.3")]);

    // Fusion returns the first branch to answer and may drop the other before it connects, so
    // the check is on whatever each upstream saw, and that something answered.
    let (fc, fd) = (answering("c").await, answering("d").await);
    let fusion = make_pipeline(
        &[
            ("acct-a", Some("127.0.0.2"), &fc),
            ("acct-b", Some("127.0.0.3"), &fd),
        ],
        Some(StrategyKind::Fusion {
            max_candidates: None,
        }),
    );
    assert_eq!(call(&fusion, None).await, 200);
    assert!(fc.peers().iter().all(|peer| *peer == ip("127.0.0.2")));
    assert!(fd.peers().iter().all(|peer| *peer == ip("127.0.0.3")));
    assert!(fc.call_count() + fd.call_count() >= 1);
}

/// Refutes an assigned account that falls back to the default route when its address is unusable:
/// an address the host does not own (TEST-NET-1) and a value that is not an address must both
/// fail the request, and the upstream must never be contacted.
#[tokio::test]
async fn an_unusable_assignment_fails_the_request_and_never_reaches_the_upstream() {
    let (fa, fb) = (answering("a").await, answering("b").await);
    let pipeline = make_pipeline(
        &[
            ("acct-a", Some("192.0.2.77"), &fa),
            ("acct-b", Some("garbage"), &fb),
        ],
        None,
    );

    for id in ["acct-a", "acct-b"] {
        assert_eq!(call(&pipeline, Some(id)).await, 502, "{id}");
    }

    assert_eq!(
        fa.call_count() + fb.call_count(),
        0,
        "no request may leave by another address"
    );
}
