//! Build [`PreparedRequest`] for the `OpenAI` Chat Completions and Images APIs.

use bytes::Bytes;
use http::HeaderMap;
use serde_json::{json, Map, Value};
use vkdg_connections::{ConnectionConfig, ProviderKind};
use vkdg_core::pricing::ModelPrice;
use vkdg_operations::{ConversationRequest, ImageGenerateRequest, Operation, VideoGenerateRequest};
use vkdg_provider_sdk::openai_compat::{chat_completions_body_with, TokenLimitField};
use vkdg_provider_sdk::{Credential, PreparedRequest, ProviderAdapter, ProviderError};

/// `OpenAI` provider adapter; converts internal operations to Chat Completions requests.
pub struct OpenAIAdapter;

/// `OpenAI` list prices (USD per million tokens, as microdollars), specific
/// patterns first; `.` in names is read as `-` (`gpt-4.1` is `gpt-4-1`).
/// Cached input is not reported separately by the meter, so cost for
/// prompt-cached traffic is an upper bound.
const PRICES: &[ModelPrice] = &[
    ModelPrice::new("gpt-5-nano*", 50_000, 400_000),
    ModelPrice::new("gpt-5-mini*", 250_000, 2_000_000),
    ModelPrice::new("gpt-5*", 1_250_000, 10_000_000),
    ModelPrice::new("gpt-4-1-nano*", 100_000, 400_000),
    ModelPrice::new("gpt-4-1-mini*", 400_000, 1_600_000),
    // Legacy GPT-4 Turbo previews (`gpt-4-1106-preview`) share the prefix.
    ModelPrice::new("gpt-4-1106*", 10_000_000, 30_000_000),
    ModelPrice::new("gpt-4-1", 2_000_000, 8_000_000),
    ModelPrice::new("gpt-4-1-*", 2_000_000, 8_000_000),
    ModelPrice::new("gpt-4o-mini*", 150_000, 600_000),
    ModelPrice::new("gpt-4o*", 2_500_000, 10_000_000),
    ModelPrice::new("o4-mini*", 1_100_000, 4_400_000),
    ModelPrice::new("o3-mini*", 1_100_000, 4_400_000),
    ModelPrice::new("o3-pro*", 20_000_000, 80_000_000),
    ModelPrice::new("o3*", 2_000_000, 8_000_000),
];

impl ProviderAdapter for OpenAIAdapter {
    fn id(&self) -> &'static str {
        "openai"
    }

    fn display_name(&self) -> &'static str {
        "OpenAI"
    }

    fn wire_format(&self, _config: &ConnectionConfig) -> Option<vkdg_operations::WireFormat> {
        Some(vkdg_operations::WireFormat::OpenAiChat)
    }

    fn meta(&self) -> vkdg_provider_sdk::ProviderMeta {
        vkdg_provider_sdk::ProviderMeta {
            icon_char: 'O',
            icon_color: "#10a37f",
            category: vkdg_provider_sdk::ProviderCategory::LlmApi,
            site_url: Some("https://platform.openai.com"),
            description: Some("OpenAI — GPT-4o, o3 and the Responses API."),
        }
    }

    fn prices(&self) -> &[ModelPrice] {
        PRICES
    }

    fn prepare(
        &self,
        operation: &Operation,
        config: &ConnectionConfig,
        credential: &Credential,
    ) -> Result<PreparedRequest, ProviderError> {
        let token = credential.token.as_str();
        match operation {
            Operation::Conversation(req) => {
                let body = build_body(req, config);
                let url = format!("{}/v1/chat/completions", base_url(config));
                let headers = build_auth_headers(token);
                Ok(PreparedRequest {
                    url,
                    headers,
                    body,
                    is_streaming: req.stream,
                    request_gzip: false,
                })
            }
            Operation::ImageGenerate(req) => {
                let body = build_image_generate_body(req, config);
                let url = format!("{}/v1/images/generations", base_url(config));
                let headers = build_auth_headers(token);
                Ok(PreparedRequest {
                    url,
                    headers,
                    body,
                    is_streaming: false,
                    request_gzip: false,
                })
            }
            Operation::ImageEdit(_) => Err(ProviderError::UnsupportedOperation),
            Operation::VideoGenerate(req) => {
                let body = build_video_generate_body(req);
                let url = format!("{}/v1/videos/generations", base_url(config));
                let headers = build_auth_headers(token);
                Ok(PreparedRequest {
                    url,
                    headers,
                    body,
                    is_streaming: false,
                    request_gzip: false,
                })
            }
            _ => Err(ProviderError::UnsupportedOperation),
        }
    }
}

/// Resolve base URL from connection config; falls back to api.openai.com.
fn base_url(config: &ConnectionConfig) -> String {
    match &config.provider {
        ProviderKind::OpenAI => "https://api.openai.com".into(),
        ProviderKind::Custom { base_url } => base_url.clone(),
        _ => "https://api.openai.com".into(),
    }
}

/// Build common Authorization + Content-Type headers for `OpenAI` API requests.
fn build_auth_headers(token: &str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        http::header::AUTHORIZATION,
        format!("Bearer {token}")
            .parse()
            .unwrap_or_else(|_| http::HeaderValue::from_static("invalid")),
    );
    headers.insert(
        http::header::CONTENT_TYPE,
        http::HeaderValue::from_static("application/json"),
    );
    headers
}

/// Serialise an [`ImageGenerateRequest`] to an `OpenAI` Images generations JSON body.
/// Only non-`None` optional fields are included.
pub(crate) fn build_image_generate_body(
    req: &ImageGenerateRequest,
    config: &ConnectionConfig,
) -> Bytes {
    let model = req
        .model
        .clone()
        .or_else(|| config.models.first().cloned())
        .unwrap_or_else(|| "dall-e-3".into());

    let mut body = Map::new();
    body.insert("prompt".into(), Value::String(req.prompt.clone()));
    body.insert("model".into(), Value::String(model));
    if let Some(n) = req.n {
        body.insert("n".into(), json!(n));
    }
    if let Some(size) = &req.size {
        body.insert("size".into(), Value::String(size.clone()));
    }
    if let Some(quality) = &req.quality {
        body.insert("quality".into(), Value::String(quality.clone()));
    }
    if let Some(style) = &req.style {
        body.insert("style".into(), Value::String(style.clone()));
    }
    if let Some(fmt) = &req.response_format {
        body.insert("response_format".into(), Value::String(fmt.clone()));
    }
    if let Some(user) = &req.user {
        body.insert("user".into(), Value::String(user.clone()));
    }
    Bytes::from(serde_json::to_vec(&Value::Object(body)).unwrap_or_default())
}

/// Serialise a [`VideoGenerateRequest`] to a video generations JSON body.
/// Only non-`None` optional fields are included.
pub(crate) fn build_video_generate_body(req: &VideoGenerateRequest) -> Bytes {
    let mut body = Map::new();
    body.insert("prompt".into(), Value::String(req.prompt.clone()));
    if let Some(model) = &req.model {
        body.insert("model".into(), Value::String(model.clone()));
    }
    if let Some(dur) = req.duration_secs {
        body.insert("duration_secs".into(), json!(dur));
    }
    if let Some(res) = &req.resolution {
        body.insert("resolution".into(), Value::String(res.clone()));
    }
    if let Some(style) = &req.style {
        body.insert("style".into(), Value::String(style.clone()));
    }
    if let Some(audio) = req.audio {
        body.insert("audio".into(), json!(audio));
    }
    if let Some(url) = &req.webhook_url {
        body.insert("webhook_url".into(), Value::String(url.clone()));
    }
    Bytes::from(serde_json::to_vec(&Value::Object(body)).unwrap_or_default())
}

/// Serialise a [`ConversationRequest`] to an `OpenAI` Chat Completions JSON body.
///
/// api.openai.com takes the output limit as `max_completion_tokens` (the only
/// spelling its reasoning models accept); a custom base URL is an
/// OpenAI-compatible server and keeps `max_tokens`.
fn build_body(req: &ConversationRequest, config: &ConnectionConfig) -> Bytes {
    // The model the client asked for. `config.models` holds route patterns, so a
    // connection matching `gpt-*` would otherwise send that glob upstream.
    let model = if req.model.is_empty() {
        config
            .models
            .first()
            .cloned()
            .unwrap_or_else(|| "gpt-4o".into())
    } else {
        req.model.clone()
    };
    let limit = match config.provider {
        ProviderKind::Custom { .. } => TokenLimitField::MaxTokens,
        _ => TokenLimitField::MaxCompletionTokens,
    };
    chat_completions_body_with(req, &model, limit)
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use vkdg_connections::{AuthKind, ConnectionConfig, ProviderKind};
    use vkdg_core::{CapabilitySet, ConnectionId};
    use vkdg_operations::{
        ContentBlock, ConversationRequest, ImageGenerateRequest, Message, MessageContent,
        Operation, Role, Tool,
    };

    // Shared prefixes: `gpt-4-1*` caught the old `gpt-4-1106-preview`, `o3*` caught `o3-pro`.
    #[test]
    fn list_prices_do_not_bleed_across_shared_prefixes() {
        let p = |m: &str| {
            vkdg_core::pricing::price_for(PRICES, m)
                .map(|p| (p.input_per_mtok / 1_000, p.output_per_mtok / 1_000))
        };
        assert_eq!(p("gpt-4.1"), Some((2_000, 8_000)));
        assert_eq!(p("gpt-4.1-2025-04-14"), Some((2_000, 8_000)));
        assert_eq!(p("gpt-4.1-mini"), Some((400, 1_600)));
        assert_eq!(p("gpt-4-1106-preview"), Some((10_000, 30_000)));
        assert_eq!(p("gpt-4o-mini"), Some((150, 600)));
        assert_eq!(p("o3-pro"), Some((20_000, 80_000)));
        assert_eq!(p("o3"), Some((2_000, 8_000)));
        assert_eq!(p("llama-3.1-70b"), None);
    }

    fn openai_config() -> ConnectionConfig {
        ConnectionConfig {
            id: ConnectionId("test".into()),
            provider: ProviderKind::OpenAI,
            auth: AuthKind::ApiKey {
                env_var: "OPENAI_API_KEY".into(),
            },
            models: vec!["gpt-4o".into()],
            max_concurrent: 4,
            weight: 1,
            tags: vec![],
            endpoint: None,
            capabilities: CapabilitySet::default(),
        }
    }

    fn custom_config(url: &str) -> ConnectionConfig {
        ConnectionConfig {
            id: ConnectionId("custom".into()),
            provider: ProviderKind::Custom {
                base_url: url.into(),
            },
            auth: AuthKind::ApiKey {
                env_var: "KEY".into(),
            },
            models: vec!["gpt-4o".into()],
            max_concurrent: 4,
            weight: 1,
            tags: vec![],
            endpoint: None,
            capabilities: CapabilitySet::default(),
        }
    }

    fn simple_request() -> ConversationRequest {
        ConversationRequest {
            model: "test-model".into(),
            messages: vec![Message {
                role: Role::User,
                content: MessageContent::Text("hello".into()),
            }],
            tools: vec![],
            max_tokens: None,
            temperature: None,
            stream: false,
            system: None,
            required_capabilities: CapabilitySet::default(),
            thinking: None,
            ..Default::default()
        }
    }

    /// Refutes: sending `config.models.first()` as the model id. That list holds
    /// route patterns, so a connection matching `gpt-*` would send the glob
    /// upstream, and a multi-model connection would pin every call to its first
    /// entry regardless of what the client asked for.
    #[test]
    fn body_uses_the_model_the_client_asked_for() {
        let req = simple_request();
        let body = build_body(&req, &openai_config());
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["model"], "test-model", "the request's model must win");
        assert_eq!(v["messages"][0]["role"], "user");
        assert_eq!(v["messages"][0]["content"], "hello");
    }

    /// Refutes: sending an empty model when a caller omitted it; the connection's
    /// first entry is the only sensible fallback there.
    #[test]
    fn empty_model_falls_back_to_the_connection() {
        let mut req = simple_request();
        req.model = String::new();
        let body = build_body(&req, &openai_config());
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["model"], "gpt-4o");
    }

    /// system Some(s) must appear as first message with role:system.
    #[test]
    fn prepare_system_injected() {
        let mut req = simple_request();
        req.system = Some("be concise".into());
        let body = build_body(&req, &openai_config());
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["messages"][0]["role"], "system");
        assert_eq!(v["messages"][0]["content"], "be concise");
        assert_eq!(v["messages"][1]["role"], "user");
    }

    /// Non-empty tools array must produce an `OpenAI` tools array with type:function entries.
    #[test]
    fn prepare_tools() {
        let mut req = simple_request();
        req.tools = vec![Tool {
            name: "get_weather".into(),
            description: Some("Return weather".into()),
            input_schema: json!({ "type": "object", "properties": {} }),
            cache_control: None,
        }];
        let body = build_body(&req, &openai_config());
        let v: Value = serde_json::from_slice(&body).unwrap();
        let tool = &v["tools"][0];
        assert_eq!(tool["type"], "function");
        assert_eq!(tool["function"]["name"], "get_weather");
        assert_eq!(tool["function"]["description"], "Return weather");
    }

    /// stream:true must include both stream:true and `stream_options:{include_usage:true`}.
    #[test]
    fn prepare_stream_options() {
        let mut req = simple_request();
        req.stream = true;
        let body = build_body(&req, &openai_config());
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["stream"], true);
        assert_eq!(v["stream_options"]["include_usage"], true);
    }

    /// An assistant message with `ToolUse` blocks must produce role:assistant with `tool_calls`.
    #[test]
    fn prepare_tool_use_in_assistant() {
        let mut req = simple_request();
        req.messages.push(Message {
            role: Role::Assistant,
            content: MessageContent::Blocks(vec![ContentBlock::ToolUse {
                id: "call_1".into(),
                name: "get_weather".into(),
                input: json!({ "location": "NYC" }),
                cache_control: None,
            }]),
        });
        let body = build_body(&req, &openai_config());
        let v: Value = serde_json::from_slice(&body).unwrap();
        let asst = &v["messages"][1];
        assert_eq!(asst["role"], "assistant");
        assert!(asst["tool_calls"].is_array());
        let tc = &asst["tool_calls"][0];
        assert_eq!(tc["id"], "call_1");
        assert_eq!(tc["type"], "function");
        assert_eq!(tc["function"]["name"], "get_weather");
        // arguments must be a JSON string
        let args: Value =
            serde_json::from_str(tc["function"]["arguments"].as_str().unwrap()).unwrap();
        assert_eq!(args["location"], "NYC");
    }

    // A tool result must come back as role:tool with its `tool_call_id`, directly
    // behind the assistant message whose call it answers (a lone tool message is
    // an orphan `OpenAI` rejects, so the old single-message form is not a contract).
    #[test]
    fn prepare_tool_result_message() {
        let mut req = simple_request();
        req.messages.push(Message {
            role: Role::Assistant,
            content: MessageContent::Blocks(vec![ContentBlock::ToolUse {
                id: "call_1".into(),
                name: "get_weather".into(),
                input: json!({}),
                cache_control: None,
            }]),
        });
        req.messages.push(Message {
            role: Role::Tool,
            content: MessageContent::Blocks(vec![ContentBlock::ToolResult {
                tool_use_id: "call_1".into(),
                content: "sunny, 22°C".into(),
                images: vec![],
                is_error: false,
                cache_control: None,
            }]),
        });
        let body = build_body(&req, &openai_config());
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["messages"][1]["tool_calls"][0]["id"], "call_1");
        assert_eq!(
            v["messages"][2],
            json!({ "role": "tool", "tool_call_id": "call_1", "content": "sunny, 22°C" })
        );
    }

    // Defeat: sending `max_tokens` to api.openai.com (reasoning models answer
    // 400 "use max_completion_tokens") or `max_completion_tokens` to a custom
    // OpenAI-compatible base URL that only knows `max_tokens`; or both at once.
    #[test]
    fn token_limit_field_follows_the_endpoint() {
        let mut req = simple_request();
        req.max_tokens = Some(300);
        let first_party: Value =
            serde_json::from_slice(&build_body(&req, &openai_config())).unwrap();
        assert_eq!(first_party["max_completion_tokens"], 300);
        assert!(first_party.get("max_tokens").is_none());
        let custom: Value =
            serde_json::from_slice(&build_body(&req, &custom_config("http://localhost:8080")))
                .unwrap();
        assert_eq!(custom["max_tokens"], 300);
        assert!(custom.get("max_completion_tokens").is_none());
    }

    // Defeat: the OpenAI adapter keeping a private copy of the body mapping that
    // ignores tool_choice / stop / top_p (each of the four copies once did).
    #[test]
    fn tool_choice_stop_and_top_p_reach_openai() {
        let mut req = simple_request();
        req.tools = vec![Tool {
            name: "get_weather".into(),
            description: None,
            input_schema: json!({ "type": "object" }),
            cache_control: None,
        }];
        req.tool_choice = Some(vkdg_operations::ToolChoice::Named("get_weather".into()));
        req.stop_sequences = vec!["END".into()];
        req.top_p = Some(0.5);
        let v: Value = serde_json::from_slice(&build_body(&req, &openai_config())).unwrap();
        assert_eq!(
            v["tool_choice"],
            json!({ "type": "function", "function": { "name": "get_weather" } })
        );
        assert_eq!(v["stop"], json!(["END"]));
        assert_eq!(v["top_p"], json!(0.5));
    }

    /// Authorization header must be Bearer <token>.
    #[test]
    fn prepare_auth_is_bearer() {
        let req = Operation::Conversation(simple_request());
        let adapter = OpenAIAdapter;
        let prepared = adapter
            .prepare(&req, &openai_config(), &Credential::bearer("sk-test123"))
            .unwrap();
        let auth = prepared
            .headers
            .get(http::header::AUTHORIZATION)
            .unwrap()
            .to_str()
            .unwrap();
        assert_eq!(auth, "Bearer sk-test123");
    }

    /// `ProviderKind::OpenAI` must produce a URL pointing to api.openai.com.
    #[test]
    fn prepare_url_openai() {
        let url = base_url(&openai_config());
        assert!(url.contains("api.openai.com"), "url={url}");
    }

    /// `ProviderKind::Custom` must use the supplied `base_url` verbatim.
    #[test]
    fn prepare_url_custom() {
        let cfg = custom_config("http://localhost:8080");
        let url = base_url(&cfg);
        assert!(url.starts_with("http://localhost:8080"), "url={url}");
    }

    // Defeat: build_image_generate_body includes None optional fields as JSON nulls,
    // causing OpenAI to reject the request or use unexpected defaults.
    #[test]
    fn prepare_image_generate_omits_none_fields() {
        let req = ImageGenerateRequest {
            prompt: "a cat".into(),
            model: None,
            n: None,
            size: None,
            quality: None,
            style: None,
            response_format: None,
            user: None,
        };
        let cfg = openai_config();
        let body = build_image_generate_body(&req, &cfg);
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert!(v.get("n").is_none(), "None n must not appear in body");
        assert!(v.get("size").is_none(), "None size must not appear in body");
        assert!(
            v.get("quality").is_none(),
            "None quality must not appear in body"
        );
        assert!(
            v.get("style").is_none(),
            "None style must not appear in body"
        );
        assert!(
            v.get("response_format").is_none(),
            "None response_format must not appear in body"
        );
        assert!(v.get("user").is_none(), "None user must not appear in body");
        assert_eq!(v["prompt"], "a cat");
    }

    // Defeat: prompt or size are serialized with wrong keys or types, causing
    // OpenAI to return 400 unrecognized_field.
    #[test]
    fn prepare_image_generate_body() {
        let req = ImageGenerateRequest {
            prompt: "a red barn".into(),
            model: Some("dall-e-3".into()),
            n: Some(1),
            size: Some("1024x1024".into()),
            quality: Some("hd".into()),
            style: Some("vivid".into()),
            response_format: Some("url".into()),
            user: None,
        };
        let cfg = openai_config();
        let body = build_image_generate_body(&req, &cfg);
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["prompt"], "a red barn");
        assert_eq!(v["model"], "dall-e-3");
        assert_eq!(v["n"], 1);
        assert_eq!(v["size"], "1024x1024");
        assert_eq!(v["quality"], "hd");
        assert_eq!(v["style"], "vivid");
        assert_eq!(v["response_format"], "url");
    }

    // Defeat: ImageGenerate prepare uses /v1/chat/completions URL instead of
    // the Images API endpoint, silently routing image requests to the wrong API.
    #[test]
    fn prepare_image_generate_url() {
        let op = Operation::ImageGenerate(ImageGenerateRequest {
            prompt: "a cat".into(),
            model: None,
            n: None,
            size: None,
            quality: None,
            style: None,
            response_format: None,
            user: None,
        });
        let adapter = OpenAIAdapter;
        let prepared = adapter
            .prepare(&op, &openai_config(), &Credential::bearer("sk-test"))
            .unwrap();
        assert!(
            prepared.url.contains("/v1/images/generations"),
            "url must contain /v1/images/generations, got: {}",
            prepared.url
        );
    }

    // Defeat: VideoGenerate prepare uses wrong URL (/v1/chat/completions or /v1/images/generations)
    // instead of the video generations endpoint, silently routing video requests to the wrong API.
    #[test]
    fn prepare_video_generate_url() {
        let op = Operation::VideoGenerate(VideoGenerateRequest {
            prompt: "a sunset timelapse".into(),
            model: None,
            duration_secs: None,
            resolution: None,
            style: None,
            reference_image: None,
            audio: None,
            webhook_url: None,
        });
        let adapter = OpenAIAdapter;
        let prepared = adapter
            .prepare(&op, &openai_config(), &Credential::bearer("sk-test"))
            .unwrap();
        assert!(
            prepared.url.contains("/v1/videos/generations"),
            "url must contain /v1/videos/generations, got: {}",
            prepared.url
        );
    }

    // Defeat: prompt is dropped or serialised under a different key, causing the
    // upstream to reject the request with a missing-required-field error.
    #[test]
    fn prepare_video_generate_body_prompt() {
        let req = VideoGenerateRequest {
            prompt: "dancing robots".into(),
            model: Some("sora".into()),
            duration_secs: Some(10),
            resolution: Some("1920x1080".into()),
            style: None,
            reference_image: None,
            audio: Some(true),
            webhook_url: None,
        };
        let body = build_video_generate_body(&req);
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            v["prompt"], "dancing robots",
            "prompt must be present in body"
        );
        assert_eq!(v["model"], "sora");
        assert_eq!(v["duration_secs"], 10);
        assert_eq!(v["resolution"], "1920x1080");
        assert_eq!(v["audio"], true);
        assert!(
            v.get("style").is_none(),
            "None style must not appear in body"
        );
        assert!(
            v.get("webhook_url").is_none(),
            "None webhook_url must not appear in body"
        );
    }
}
