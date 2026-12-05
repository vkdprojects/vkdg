//! Cache key derivation, shared by the response cache and request dedup.
//!
//! One function decides whether two requests are "the same": the key is the
//! SHA-256 of a versioned JSON document holding the caller's scope (tenant, client
//! key, model, dialect, response shaping) and every field of the conversation
//! request that can change the answer. Exactly two things are left out, on
//! purpose: prompt-cache markers (`cache_control`, a hint to the provider) and the
//! derived session key `cache_key` (a digest of the conversation, sent upstream
//! as a routing hint).
//!
//! `request_view` destructures the request without `..`, so adding a field to
//! `ConversationRequest` stops compiling here until someone decides whether it can
//! change the answer. A key that silently ignored a new field would hand one
//! client's answer to a request that asked for something else.

use std::io::Write;

use serde::Serialize;
use sha2::{Digest, Sha256};
use vkdg_core::{ApiType, VkdgError};
use vkdg_operations::{
    without_cache_control, ConversationRequest, Message, ServerTool, SystemBlock, ThinkingRequest,
    Tool, ToolChoice,
};

/// Bumped whenever the document layout changes, so entries written under the old
/// layout are never read as hits.
const KEY_VERSION: &str = "vkdg-response-key-v1";

/// Prefix of every key; the version is visible to backends and operators.
const KEY_PREFIX: &str = "v1:";

/// Who is asking, and how the answer will be shaped.
#[derive(Debug, Clone, Copy)]
pub struct KeyScope<'a> {
    pub tenant_id: &'a str,
    /// The virtual key id: two keys of one tenant never share an entry.
    pub client_id: &'a str,
    /// The model that goes upstream (after combo resolution), not the alias the
    /// client wrote.
    pub model: &'a str,
    /// The client's dialect: the stored body is dialect-shaped.
    pub api_type: &'a ApiType,
    /// `X-VKDG-Think-Tags: include` changes the reply bytes.
    pub include_think_tags: bool,
    /// `X-VKDG-Mode` steers routing, so another mode is another request.
    pub mode_pack: Option<&'a str>,
}

/// The hashed document. Field order is the hashed order.
#[derive(Serialize)]
struct Document<'a> {
    version: &'static str,
    tenant: &'a str,
    client: &'a str,
    dialect: &'static str,
    model: &'a str,
    think_tags: bool,
    mode_pack: Option<&'a str>,
    request: RequestView<'a>,
}

#[derive(Serialize)]
struct RequestView<'a> {
    model: &'a str,
    messages: &'a [Message],
    tools: Vec<ToolView<'a>>,
    server_tools: &'a [ServerTool],
    max_tokens: Option<u32>,
    temperature: Option<f32>,
    stream: bool,
    system: Option<&'a str>,
    system_blocks: Vec<&'a str>,
    required_capabilities: Vec<String>,
    thinking: Option<&'a ThinkingRequest>,
    session_id: Option<&'a str>,
    tool_choice: Option<&'a ToolChoice>,
    stop_sequences: &'a [String],
    top_p: Option<f32>,
    disable_parallel_tool_use: bool,
}

#[derive(Serialize)]
struct ToolView<'a> {
    name: &'a str,
    description: Option<&'a str>,
    input_schema: &'a serde_json::Value,
}

/// Feeds serialized JSON straight into the hash: no intermediate buffer.
struct HashWriter<'a>(&'a mut Sha256);

impl Write for HashWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.update(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The key of `request` for `scope`: `v1:` and 64 lowercase hex digits.
///
/// # Errors
/// A request that cannot be hashed faithfully (a non-finite sampling parameter,
/// a serializer failure) has no key. The caller must skip the cache and dedup for
/// it, never substitute a coarser key: that would let unlike requests share an
/// answer.
pub fn cache_key(scope: &KeyScope<'_>, request: &ConversationRequest) -> Result<String, VkdgError> {
    if matches!(request.temperature, Some(t) if !t.is_finite())
        || matches!(request.top_p, Some(p) if !p.is_finite())
    {
        return Err(unkeyable("a sampling parameter is not a finite number"));
    }
    let messages = without_cache_control(&request.messages);
    let document = Document {
        version: KEY_VERSION,
        tenant: scope.tenant_id,
        client: scope.client_id,
        dialect: dialect(scope.api_type),
        model: scope.model,
        think_tags: scope.include_think_tags,
        mode_pack: scope.mode_pack,
        request: request_view(request, &messages),
    };
    let mut hasher = Sha256::new();
    serde_json::to_writer(HashWriter(&mut hasher), &document)
        .map_err(|e| unkeyable(&e.to_string()))?;
    Ok(format!("{KEY_PREFIX}{:x}", hasher.finalize()))
}

fn unkeyable(why: &str) -> VkdgError {
    VkdgError::Internal(format!("response cache key: {why}"))
}

/// A stable label per dialect; `Debug` output is not a contract.
fn dialect(api_type: &ApiType) -> &'static str {
    match api_type {
        ApiType::VkdgNative => "vkdg-native",
        ApiType::AnthropicMessages => "anthropic-messages",
        ApiType::OpenAiChatCompletions => "openai-chat",
        ApiType::OpenAiResponses => "openai-responses",
        ApiType::OpenAiImages => "openai-images",
    }
}

fn request_view<'a>(request: &'a ConversationRequest, messages: &'a [Message]) -> RequestView<'a> {
    // Exhaustive on purpose: see the module docs.
    let ConversationRequest {
        model,
        messages: _,
        tools,
        server_tools,
        max_tokens,
        temperature,
        stream,
        system,
        system_blocks,
        required_capabilities,
        thinking,
        session_id,
        // A digest of the conversation sent upstream as a routing hint: it varies
        // with the session, not with what is asked.
        cache_key: _,
        tool_choice,
        stop_sequences,
        top_p,
        disable_parallel_tool_use,
    } = request;
    // Capabilities encode intent the wire fields do not carry (OpenAI
    // `response_format: json_object` becomes `JsonSchema`); a set has no order.
    let mut capabilities: Vec<String> = required_capabilities
        .0
        .iter()
        .map(|c| format!("{c:?}"))
        .collect();
    capabilities.sort_unstable();
    RequestView {
        model,
        messages,
        tools: tools.iter().map(tool_view).collect(),
        server_tools,
        max_tokens: *max_tokens,
        temperature: *temperature,
        stream: *stream,
        system: system.as_deref(),
        // Block boundaries are part of the prompt; their `cache_control` is not.
        system_blocks: system_blocks
            .iter()
            .map(
                |SystemBlock {
                     text,
                     cache_control: _,
                 }| text.as_str(),
            )
            .collect(),
        required_capabilities: capabilities,
        thinking: thinking.as_ref(),
        session_id: session_id.as_deref(),
        tool_choice: tool_choice.as_ref(),
        stop_sequences,
        top_p: *top_p,
        disable_parallel_tool_use: *disable_parallel_tool_use,
    }
}

fn tool_view(tool: &Tool) -> ToolView<'_> {
    let Tool {
        name,
        description,
        input_schema,
        cache_control: _,
    } = tool;
    ToolView {
        name,
        description: description.as_deref(),
        input_schema,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use vkdg_core::Capability;
    use vkdg_operations::{CacheControl, ContentBlock, MessageContent, Role};

    use super::*;

    fn scope() -> KeyScope<'static> {
        KeyScope {
            tenant_id: "tenant-a",
            client_id: "key-1",
            model: "claude-3-5-haiku-20241022",
            api_type: &ApiType::AnthropicMessages,
            include_think_tags: false,
            mode_pack: None,
        }
    }

    fn request(text: &str) -> ConversationRequest {
        ConversationRequest {
            model: "claude-3-5-haiku-20241022".into(),
            messages: vec![Message {
                role: Role::User,
                content: MessageContent::Text(text.into()),
            }],
            temperature: Some(0.0),
            ..Default::default()
        }
    }

    fn key(scope: &KeyScope<'_>, req: &ConversationRequest) -> String {
        cache_key(scope, req).expect("a plain request has a key")
    }

    // Refutes a key that is not a stable, versioned digest: backends index it as
    // an opaque string and operators read the version prefix.
    #[test]
    fn key_is_a_versioned_stable_digest() {
        let k = key(&scope(), &request("hello"));
        assert_eq!(k, key(&scope(), &request("hello")));
        let digest = k.strip_prefix("v1:").expect("version prefix");
        assert_eq!(digest.len(), 64);
        assert!(digest
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
    }

    // Refutes a key missing any scope dimension: tenant A's answer would reach
    // tenant B, one API key would read another's prompts' answers, a model or
    // dialect would be served the wrong shape.
    #[test]
    fn every_scope_dimension_separates_entries() {
        let req = request("hello");
        let base = key(&scope(), &req);
        let variants: Vec<(&str, KeyScope<'_>)> = vec![
            (
                "tenant",
                KeyScope {
                    tenant_id: "tenant-b",
                    ..scope()
                },
            ),
            (
                "client key",
                KeyScope {
                    client_id: "key-2",
                    ..scope()
                },
            ),
            (
                "resolved model",
                KeyScope {
                    model: "claude-3-5-sonnet-20241022",
                    ..scope()
                },
            ),
            (
                "dialect",
                KeyScope {
                    api_type: &ApiType::OpenAiChatCompletions,
                    ..scope()
                },
            ),
            (
                "think tags",
                KeyScope {
                    include_think_tags: true,
                    ..scope()
                },
            ),
            (
                "mode pack",
                KeyScope {
                    mode_pack: Some("fast"),
                    ..scope()
                },
            ),
        ];
        for (what, s) in variants {
            assert_ne!(key(&s, &req), base, "{what} must change the key");
        }
    }

    // Refutes concatenation without delimiters: tenant `a` + client `bc` must not
    // collide with tenant `ab` + client `c`.
    #[test]
    fn adjacent_scope_fields_cannot_blend() {
        let req = request("hello");
        let one = KeyScope {
            tenant_id: "a",
            client_id: "bc",
            ..scope()
        };
        let two = KeyScope {
            tenant_id: "ab",
            client_id: "c",
            ..scope()
        };
        assert_ne!(key(&one, &req), key(&two, &req));
    }

    // Refutes a key that ignores a response-affecting request field: two requests
    // that ask for different things would share one cached answer.
    #[test]
    fn every_response_affecting_request_field_changes_the_key() {
        let base_req = request("hello");
        let base = key(&scope(), &base_req);
        type Mutation = fn(&mut ConversationRequest);
        let variants: [(&str, Mutation); 16] = [
            ("messages", |r: &mut ConversationRequest| {
                r.messages[0].content = MessageContent::Text("goodbye".into());
            }),
            ("model", |r: &mut ConversationRequest| {
                r.model = "other".into();
            }),
            ("max_tokens", |r: &mut ConversationRequest| {
                r.max_tokens = Some(7);
            }),
            ("temperature", |r: &mut ConversationRequest| {
                r.temperature = Some(0.5);
            }),
            ("stream", |r: &mut ConversationRequest| r.stream = true),
            ("system", |r: &mut ConversationRequest| {
                r.system = Some("be brief".into());
            }),
            ("system_blocks", |r: &mut ConversationRequest| {
                r.system_blocks = vec![SystemBlock {
                    text: "be brief".into(),
                    cache_control: None,
                }];
            }),
            ("tools", |r: &mut ConversationRequest| {
                r.tools = vec![Tool {
                    name: "read".into(),
                    description: None,
                    input_schema: json!({"type": "object"}),
                    cache_control: None,
                }];
            }),
            ("server_tools", |r: &mut ConversationRequest| {
                r.server_tools = vec![ServerTool {
                    name: "web_search".into(),
                    declaration: json!({"type": "web_search_20250305"}),
                }];
            }),
            ("required_capabilities", |r: &mut ConversationRequest| {
                r.required_capabilities.insert(Capability::JsonSchema);
            }),
            ("thinking", |r: &mut ConversationRequest| {
                r.thinking = Some(ThinkingRequest::default());
            }),
            ("session_id", |r: &mut ConversationRequest| {
                r.session_id = Some("session-1".into());
            }),
            ("tool_choice", |r: &mut ConversationRequest| {
                r.tool_choice = Some(ToolChoice::Disabled);
            }),
            ("stop_sequences", |r: &mut ConversationRequest| {
                r.stop_sequences = vec!["END".into()];
            }),
            ("top_p", |r: &mut ConversationRequest| r.top_p = Some(0.9)),
            (
                "disable_parallel_tool_use",
                |r: &mut ConversationRequest| {
                    r.disable_parallel_tool_use = true;
                },
            ),
        ];
        for (field, change) in variants {
            let mut changed = base_req.clone();
            change(&mut changed);
            assert_ne!(
                key(&scope(), &changed),
                base,
                "`{field}` can change the answer, so it must change the key"
            );
        }
    }

    // Plausible wrong impl refuted: folding an absent temperature into zero when the key
    // is built (`unwrap_or(0.0)`). A request that sets none is sampled with the
    // provider's default and a listed model replays it, so it must neither read nor
    // write the entry of a request that asked for temperature zero.
    #[test]
    fn an_absent_temperature_is_not_temperature_zero() {
        let mut zero = request("hello");
        zero.temperature = Some(0.0);
        let mut absent = zero.clone();
        absent.temperature = None;
        assert_ne!(key(&scope(), &absent), key(&scope(), &zero));
    }

    // Refutes keying on a hint: a prompt-cache marker or the derived session key
    // would split identical questions into separate entries (false misses).
    #[test]
    fn provider_cache_hints_and_the_derived_session_key_do_not_change_the_key() {
        let block = |cache_control| Message {
            role: Role::User,
            content: MessageContent::Blocks(vec![ContentBlock::Text {
                text: "hello".into(),
                cache_control,
            }]),
        };
        let mut plain = request("x");
        plain.messages = vec![block(None)];
        plain.system = Some("sys".into());
        plain.system_blocks = vec![SystemBlock {
            text: "sys".into(),
            cache_control: None,
        }];
        let mut marked = plain.clone();
        marked.messages = vec![block(Some(CacheControl {
            ttl: Some("1h".into()),
        }))];
        marked.system_blocks = vec![SystemBlock {
            text: "sys".into(),
            cache_control: Some(CacheControl::default()),
        }];
        marked.cache_key = Some("derived-session-digest".into());
        assert_eq!(key(&scope(), &plain), key(&scope(), &marked));
    }

    // Refutes order-dependent hashing of the capability set: a `HashSet` iterates
    // in a different order per instance, which would make equal requests miss.
    #[test]
    fn capability_order_does_not_change_the_key() {
        let all = [
            Capability::Tools,
            Capability::Reasoning,
            Capability::Vision,
            Capability::JsonSchema,
        ];
        let mut forward = request("hello");
        let mut backward = request("hello");
        for c in all.iter().cloned() {
            forward.required_capabilities.insert(c);
        }
        for c in all.iter().rev().cloned() {
            backward.required_capabilities.insert(c);
        }
        assert_eq!(key(&scope(), &forward), key(&scope(), &backward));
    }

    // Refutes the blind fallback: a request that cannot be hashed faithfully must
    // have no key (and so skip the cache), never share a degenerate one.
    #[test]
    fn a_request_that_cannot_be_hashed_has_no_key() {
        for bad in [f32::NAN, f32::INFINITY] {
            let mut req = request("secret prompt text");
            req.temperature = Some(bad);
            let err = cache_key(&scope(), &req).expect_err("no key for a non-finite parameter");
            assert!(!err.to_string().contains("secret prompt text"), "{err}");
            let mut req = request("hello");
            req.top_p = Some(bad);
            assert!(cache_key(&scope(), &req).is_err());
        }
    }
}
