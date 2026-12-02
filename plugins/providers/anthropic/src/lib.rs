//! Anthropic provider adapter — implements [`ProviderAdapter`] for the Anthropic
//! Messages wire format.  The pipeline core has no knowledge of Anthropic
//! specifics; it only calls `prepare()` and uses the returned [`PreparedRequest`].

mod catalog;

use bytes::Bytes;
use http::HeaderMap;
use vkdg_connections::{ConnectionConfig, ProviderKind};
use vkdg_core::pricing::ModelPrice;
use vkdg_operations::{ConversationRequest, Operation};
use vkdg_provider_sdk::{Credential, PreparedRequest, ProviderAdapter, ProviderError};

pub struct AnthropicAdapter;

/// `anthropic-version` on every call to the API, messages and model listing alike.
const ANTHROPIC_VERSION: &str = "2023-06-01";

/// Anthropic list prices (USD per million tokens, as microdollars), specific
/// patterns first. Opus 4 and 4.1 are $15/$75, later Opus 4.x $5/$25. Names
/// are matched with `.` read as `-`, so `claude-opus-4.5` is `claude-opus-4-5`.
const PRICES: &[ModelPrice] = &[
    ModelPrice::new("claude-opus-4-1*", 15_000_000, 75_000_000),
    // Dated Opus 4 ids (`claude-opus-4-20250514`), not an "Opus 4.2".
    ModelPrice::new("claude-opus-4-2025*", 15_000_000, 75_000_000),
    ModelPrice::new("claude-opus-4-*", 5_000_000, 25_000_000),
    ModelPrice::new("claude-opus-4*", 15_000_000, 75_000_000),
    ModelPrice::new("claude-3-opus*", 15_000_000, 75_000_000),
    ModelPrice::new("claude-sonnet-*", 3_000_000, 15_000_000),
    ModelPrice::new("claude-3-7-sonnet*", 3_000_000, 15_000_000),
    ModelPrice::new("claude-3-5-sonnet*", 3_000_000, 15_000_000),
    ModelPrice::new("claude-haiku-4*", 1_000_000, 5_000_000),
    ModelPrice::new("claude-3-5-haiku*", 800_000, 4_000_000),
    ModelPrice::new("claude-3-haiku*", 250_000, 1_250_000),
];

impl ProviderAdapter for AnthropicAdapter {
    fn id(&self) -> &'static str {
        "anthropic"
    }

    fn prices(&self) -> &[ModelPrice] {
        PRICES
    }

    fn display_name(&self) -> &'static str {
        "Anthropic"
    }

    fn default_models(&self) -> Vec<String> {
        vec!["claude-*".into()]
    }

    /// Lists the models the account may call (`GET /v1/models`), so a sync can
    /// replace the `claude-*` pattern with real ids.
    fn model_catalog(&self) -> Option<&dyn vkdg_provider_sdk::ModelCatalog> {
        Some(&catalog::AnthropicModelCatalog)
    }

    /// An API key account makes no login, refresh or usage calls; the model
    /// listing is its one call of its own, and it goes through `account_http_client`.
    fn supports_account_outbound_ip(&self) -> bool {
        true
    }

    fn wire_format(&self, _config: &ConnectionConfig) -> Option<vkdg_operations::WireFormat> {
        Some(vkdg_operations::WireFormat::AnthropicMessages)
    }

    fn meta(&self) -> vkdg_provider_sdk::ProviderMeta {
        vkdg_provider_sdk::ProviderMeta {
            icon_char: 'A',
            icon_color: "#D97706",
            category: vkdg_provider_sdk::ProviderCategory::LlmApi,
            site_url: Some("https://console.anthropic.com"),
            description: Some("Anthropic Claude — safety-focused frontier models."),
        }
    }

    fn prepare(
        &self,
        operation: &Operation,
        config: &ConnectionConfig,
        credential: &Credential,
    ) -> Result<PreparedRequest, ProviderError> {
        let token = credential.token.as_str();
        let Operation::Conversation(req) = operation else {
            return Err(ProviderError::UnsupportedOperation);
        };

        let body = build_body(req)?;
        let url = format!("{}/v1/messages", base_url(config)?);

        let mut headers = HeaderMap::new();
        headers.insert(
            "x-api-key",
            token
                .parse()
                .unwrap_or_else(|_| http::HeaderValue::from_static("invalid")),
        );
        headers.insert(
            "anthropic-version",
            http::HeaderValue::from_static(ANTHROPIC_VERSION),
        );
        headers.insert(
            http::header::CONTENT_TYPE,
            http::HeaderValue::from_static("application/json"),
        );
        // Interleaved thinking requires the beta header so Anthropic routes
        // thinking blocks back alongside text blocks.
        if req.thinking.is_some() {
            headers.insert(
                "anthropic-beta",
                http::HeaderValue::from_static("interleaved-thinking-2025-05-14"),
            );
        }

        Ok(PreparedRequest {
            url,
            headers,
            body,
            is_streaming: req.stream,
        })
    }
}

/// The host this connection's key may be sent to: Anthropic's own, or the
/// compatible endpoint the connection names. A connection of any other provider
/// kind belongs to another adapter, and its key is not sent to an Anthropic host
/// on its behalf.
fn base_url(config: &ConnectionConfig) -> Result<String, ProviderError> {
    match &config.provider {
        ProviderKind::Anthropic | ProviderKind::Plugin { .. } => {
            Ok("https://api.anthropic.com".into())
        }
        ProviderKind::AnthropicCompat { base_url } => Ok(base_url.trim_end_matches('/').to_owned()),
        ProviderKind::OpenAI => Err(not_anthropic("openai")),
        ProviderKind::Google => Err(not_anthropic("google")),
        ProviderKind::Custom { .. } => Err(not_anthropic("openai-compat")),
    }
}

fn not_anthropic(kind: &str) -> ProviderError {
    ProviderError::Config(format!(
        "a {kind} connection is not served by the Anthropic adapter"
    ))
}

/// The `/v1/messages` body. The model is the one the request names, with `.`
/// read as `-` (`claude-opus-5.5` is `claude-opus-5-5`).
///
/// Anthropic has no default model: a pattern (`claude-*`) or no model at all is
/// refused, never turned into an id this code happens to know. A caller that only
/// holds a pattern lists the account's models first ([`catalog`]).
fn build_body(req: &ConversationRequest) -> Result<Bytes, ProviderError> {
    let model = req.model.trim();
    if model.is_empty() || model.contains(['*', '?']) {
        return Err(ProviderError::Config(format!(
            "{model:?} is not a model id and Anthropic has no default: name one, or sync the connection's models"
        )));
    }
    Ok(if model.contains('.') {
        vkdg_provider_sdk::anthropic_messages::messages_body(req, &model.replace('.', "-"), None)
    } else {
        vkdg_provider_sdk::anthropic_messages::messages_body(req, model, None)
    })
}

#[cfg(test)]
mod body_tests {
    use super::*;
    use serde_json::{json, Value};
    use vkdg_operations::{ContentBlock, Message, MessageContent, Role, ToolChoice};

    fn body(req: &ConversationRequest) -> Value {
        serde_json::from_slice(&build_body(req).unwrap()).unwrap()
    }

    #[test]
    fn dotted_model_aliases_use_anthropic_ids() {
        for (input, expected) in [
            ("claude-opus-5.5", "claude-opus-5-5"),
            ("claude-sonnet-4-6", "claude-sonnet-4-6"),
        ] {
            let req = ConversationRequest {
                model: input.into(),
                ..Default::default()
            };
            assert_eq!(body(&req)["model"], expected);
        }
    }

    // Defeat: a missing max_tokens (Anthropic answers 400 "max_tokens: Field
    // required" to an OpenAI client that omitted it).
    #[test]
    fn max_tokens_is_always_present() {
        let req = ConversationRequest {
            model: "claude-sonnet-4-6".into(),
            messages: vec![Message {
                role: Role::User,
                content: MessageContent::Text("hi".into()),
            }],
            ..Default::default()
        };
        let v = body(&req);
        assert_eq!(v["model"], "claude-sonnet-4-6");
        assert_eq!(v["max_tokens"], 8192);
        assert!(v["system"].is_null(), "no preamble for the API-key adapter");
    }

    // Defeat: a route pattern (`claude-*`) or no model at all turning into an id
    // this adapter keeps for the occasion. That is how a retired model
    // (`claude-3-5-sonnet-20241022`, 404) went on being sent after Anthropic
    // dropped it, and a newer hard-coded id would only age the same way. Whoever
    // holds a pattern asks the account's catalog for a real id first.
    #[test]
    fn a_pattern_or_missing_model_is_refused_instead_of_defaulted() {
        for model in ["claude-*", "claude-sonnet-?", "*", "", "   "] {
            let req = ConversationRequest {
                model: model.into(),
                ..Default::default()
            };
            let err = build_body(&req).expect_err(model);
            assert!(matches!(err, ProviderError::Config(_)), "{model:?}: {err}");
        }
    }

    // Defeat: any one of thinking+forced-tool (400), results split across user
    // turns (400/ambiguity), or the client's temperature lost with thinking gone.
    #[test]
    fn an_openai_style_agent_turn_becomes_a_valid_messages_request() {
        let req = ConversationRequest {
            model: "claude-sonnet-4-5".into(),
            messages: vec![
                Message {
                    role: Role::User,
                    content: MessageContent::Text("go".into()),
                },
                Message {
                    role: Role::Assistant,
                    content: MessageContent::Blocks(vec![
                        ContentBlock::ToolUse {
                            id: "call_1".into(),
                            name: "a".into(),
                            input: json!({}),
                            cache_control: None,
                        },
                        ContentBlock::ToolUse {
                            id: "call_2".into(),
                            name: "b".into(),
                            input: json!({}),
                            cache_control: None,
                        },
                    ]),
                },
                Message {
                    role: Role::Tool,
                    content: MessageContent::Blocks(vec![ContentBlock::ToolResult {
                        tool_use_id: "call_1".into(),
                        content: "one".into(),
                        images: vec![],
                        is_error: false,
                        cache_control: None,
                    }]),
                },
                Message {
                    role: Role::Tool,
                    content: MessageContent::Blocks(vec![ContentBlock::ToolResult {
                        tool_use_id: "call_2".into(),
                        content: "two".into(),
                        images: vec![],
                        is_error: false,
                        cache_control: None,
                    }]),
                },
            ],
            tools: vec![vkdg_operations::Tool {
                name: "a".into(),
                description: None,
                input_schema: json!({"type": "object"}),
                cache_control: None,
            }],
            tool_choice: Some(ToolChoice::Required),
            thinking: Some(vkdg_operations::ThinkingRequest {
                budget_tokens: None,
                effort: Some("high".into()),
            }),
            temperature: Some(0.2),
            ..Default::default()
        };
        let v = body(&req);
        assert_eq!(v["tool_choice"], json!({"type": "any"}));
        assert!(v.get("thinking").is_none());
        assert_eq!(v["temperature"], json!(0.2));
        assert_eq!(v["messages"].as_array().unwrap().len(), 3);
        assert_eq!(v["messages"][2]["content"][1]["tool_use_id"], "call_2");
    }
}

#[cfg(test)]
mod price_tests {
    use super::*;

    // Clients send dotted names; a miss here bills Opus 4.5 at 3x.
    #[test]
    fn list_prices_for_dotted_dashed_and_dated_names() {
        let p = |m: &str| {
            vkdg_core::pricing::price_for(PRICES, m)
                .map(|p| (p.input_per_mtok / 1_000, p.output_per_mtok / 1_000))
        };
        assert_eq!(p("claude-opus-4.5"), Some((5_000, 25_000)));
        assert_eq!(p("claude-opus-4-5-20251101"), Some((5_000, 25_000)));
        assert_eq!(p("claude-opus-4-20250514"), Some((15_000, 75_000)));
        assert_eq!(p("claude-opus-4-1"), Some((15_000, 75_000)));
        assert_eq!(p("claude-sonnet-4.5"), Some((3_000, 15_000)));
        assert_eq!(p("claude-haiku-4.5"), Some((1_000, 5_000)));
        assert_eq!(p("claude-3-5-haiku-20241022"), Some((800, 4_000)));
        assert_eq!(p("gpt-4o"), None);
    }
}

#[cfg(test)]
mod prepare_tests {
    use super::*;
    use vkdg_connections::AuthKind;

    fn url_for(provider: ProviderKind) -> Result<String, ProviderError> {
        let config = ConnectionConfig {
            id: vkdg_core::ConnectionId("c".into()),
            provider,
            auth: AuthKind::ApiKey {
                env_var: "UNUSED".into(),
            },
            models: vec!["claude-*".into()],
            max_concurrent: 1,
            weight: 1,
            tags: vec![],
            endpoint: None,
            capabilities: vkdg_operations::CapabilitySet::default(),
        };
        let op = Operation::Conversation(ConversationRequest {
            model: "claude-sonnet-4-6".into(),
            ..Default::default()
        });
        AnthropicAdapter
            .prepare(&op, &config, &Credential::bearer("k"))
            .map(|prepared| prepared.url)
    }

    // Defeat: the key sent to a host the connection did not name (another
    // provider's default host), or a doubled slash on a compatible proxy whose
    // base URL ends in `/`.
    #[test]
    fn the_key_goes_only_to_the_host_the_connection_names() {
        assert_eq!(
            url_for(ProviderKind::Anthropic).unwrap(),
            "https://api.anthropic.com/v1/messages"
        );
        let proxy = ProviderKind::AnthropicCompat {
            base_url: "https://proxy.example/".into(),
        };
        assert_eq!(url_for(proxy).unwrap(), "https://proxy.example/v1/messages");
        for foreign in [
            ProviderKind::OpenAI,
            ProviderKind::Google,
            ProviderKind::Custom {
                base_url: "https://other.example".into(),
            },
        ] {
            assert!(matches!(url_for(foreign), Err(ProviderError::Config(_))));
        }
    }
}
