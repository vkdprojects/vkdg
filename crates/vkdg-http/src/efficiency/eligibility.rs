//! Which requests may touch the response cache or be deduplicated, and which
//! replies may be kept.
//!
//! The first release is deliberately narrow. A request qualifies only when its
//! answer is a pure function of text the gateway fully understands: a single-turn,
//! non-streaming, tool-free, thinking-free, text-only conversation sampled at
//! temperature zero. A model that rejects `temperature` can never send zero, so a
//! model the operator lists (`response_cache.unset_temperature_models`) qualifies
//! with no temperature at all. Anything else (images whose URL contents can change,
//! tool traffic, multi-turn history, sampling) goes upstream as it always did.

use std::borrow::Cow;

use vkdg_core::{ApiType, RequestEnvelope};
use vkdg_operations::{ContentBlock, ConversationRequest, MessageContent, Role};

/// Why `request` must bypass the cache and dedup, or `None` when it may use them.
///
/// `unset_temperature_models` is the live policy's `response_cache.unset_temperature_models`,
/// matched against `request.model`: the model that goes upstream after combo resolution,
/// which is also what the cache key covers.
///
/// The reasons are content-free labels: they are recorded on the request.
pub(super) fn skip_reason(
    envelope: &RequestEnvelope,
    request: &ConversationRequest,
    unset_temperature_models: &[String],
) -> Option<&'static str> {
    // `X-VKDG-Cache: none`, a `no_log` key, and request fields the gateway cannot
    // represent all arrive as this one flag.
    if envelope.cache_bypass {
        return Some("bypass_requested");
    }
    if !matches!(
        envelope.api_type,
        ApiType::AnthropicMessages | ApiType::OpenAiChatCompletions
    ) {
        return Some("unsupported_dialect");
    }
    if request.stream {
        return Some("streaming");
    }
    if !request.tools.is_empty()
        || !request.server_tools.is_empty()
        || request.tool_choice.is_some()
    {
        return Some("tools");
    }
    if request.thinking.is_some() {
        return Some("thinking");
    }
    if let Some(reason) = temperature_skip(request, unset_temperature_models) {
        return Some(reason);
    }
    if request.messages.is_empty() {
        return Some("empty_conversation");
    }
    for message in &request.messages {
        // One question, no history: an assistant or tool turn makes the answer
        // depend on earlier output.
        if !matches!(message.role, Role::User | Role::System) {
            return Some("multi_turn");
        }
        if let MessageContent::Blocks(blocks) = &message.content {
            for block in blocks {
                match block {
                    ContentBlock::Text { .. } => {}
                    ContentBlock::Image { .. } => return Some("multimodal"),
                    ContentBlock::ToolUse { .. } | ContentBlock::ToolResult { .. } => {
                        return Some("tool_blocks")
                    }
                    ContentBlock::Thinking { .. } | ContentBlock::RedactedThinking { .. } => {
                        return Some("thinking")
                    }
                }
            }
        }
    }
    None
}

/// Why the temperature of `request` rules out a replay, or `None` when it allows one.
///
/// Only temperature zero is deterministic. An unset temperature is the provider's
/// default, which samples, so it qualifies only for a model the operator listed as one
/// that rejects the parameter (and so can never send zero); an explicit non-zero
/// temperature never does. With nothing listed, an unset temperature keeps the label it
/// always had.
fn temperature_skip(request: &ConversationRequest, listed: &[String]) -> Option<&'static str> {
    match request.temperature {
        Some(t) if t.abs() < f32::EPSILON => None,
        None if lists_model(listed, &request.model) => None,
        None if !listed.is_empty() => Some("temperature_unset_not_allowed"),
        _ => Some("non_deterministic"),
    }
}

/// True when one of `patterns` covers `model`.
///
/// Clients spell versions both ways (`claude-sonnet-5.5`, `claude-sonnet-5-5`), so the
/// name and the patterns are compared with `.` read as `-`, as prices and connection
/// model lists are. Pattern syntax is that of [`vkdg_core::glob`].
fn lists_model(patterns: &[String], model: &str) -> bool {
    if patterns.is_empty() {
        return false;
    }
    let model = dash_form(model);
    patterns
        .iter()
        .any(|pattern| vkdg_core::glob::matches(&dash_form(pattern), &model))
}

/// `name` with every `.` read as `-`; borrowed when it has no dot.
fn dash_form(name: &str) -> Cow<'_, str> {
    if name.contains('.') {
        Cow::Owned(name.replace('.', "-"))
    } else {
        Cow::Borrowed(name)
    }
}

/// True when `body` (the client-facing response in `api_type`'s dialect) is a
/// finished, plain assistant text reply: text only, no tool call, no reasoning, no
/// refusal, and a natural stop. Only such a reply is kept for replay.
pub(super) fn is_plain_reply(api_type: &ApiType, body: &[u8]) -> bool {
    let Ok(reply) = serde_json::from_slice::<serde_json::Value>(body) else {
        return false;
    };
    match api_type {
        ApiType::AnthropicMessages => anthropic_plain(&reply),
        ApiType::OpenAiChatCompletions => openai_plain(&reply),
        _ => false,
    }
}

fn anthropic_plain(reply: &serde_json::Value) -> bool {
    reply["type"] == "message"
        && reply["role"] == "assistant"
        && matches!(
            reply["stop_reason"].as_str(),
            Some("end_turn" | "stop_sequence")
        )
        && reply["content"].as_array().is_some_and(|blocks| {
            !blocks.is_empty()
                && blocks
                    .iter()
                    .all(|b| b["type"] == "text" && b["text"].is_string())
        })
}

fn openai_plain(reply: &serde_json::Value) -> bool {
    let Some([choice]) = reply["choices"].as_array().map(Vec::as_slice) else {
        return false;
    };
    let message = &choice["message"];
    let absent = |field: &str| message[field].is_null();
    choice["finish_reason"] == "stop"
        && message["role"] == "assistant"
        && message["content"]
            .as_str()
            .is_some_and(|text| !text.is_empty())
        && absent("tool_calls")
        && absent("function_call")
        && absent("refusal")
        && absent("reasoning_content")
        && absent("reasoning")
        && absent("audio")
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use vkdg_core::{ClientId, RequestId, TenantId};
    use vkdg_operations::{ImageData, Message, ServerTool, ThinkingRequest, Tool, ToolChoice};

    use super::*;

    fn envelope(api_type: ApiType) -> RequestEnvelope {
        RequestEnvelope {
            request_id: RequestId::new(),
            client_id: ClientId("key-1".into()),
            tenant_id: TenantId("tenant".into()),
            session_key: None,
            api_type,
            model_requested: "m".into(),
            deadline: None,
            mode_pack_override: None,
            compression_override: None,
            cache_bypass: false,
            content_storage_bypass: false,
            include_think_tags: false,
            client_ip: None,
        }
    }

    fn eligible() -> ConversationRequest {
        ConversationRequest {
            model: "m".into(),
            messages: vec![Message {
                role: Role::User,
                content: MessageContent::Text("hello".into()),
            }],
            temperature: Some(0.0),
            ..Default::default()
        }
    }

    fn skip(
        mutate: impl FnOnce(&mut ConversationRequest, &mut RequestEnvelope),
    ) -> Option<&'static str> {
        skip_under(&[], mutate)
    }

    /// `skip` under a policy that lists `patterns` as `unset_temperature_models`.
    fn skip_under(
        patterns: &[&str],
        mutate: impl FnOnce(&mut ConversationRequest, &mut RequestEnvelope),
    ) -> Option<&'static str> {
        let patterns: Vec<String> = patterns.iter().map(|&p| p.to_owned()).collect();
        let mut request = eligible();
        let mut env = envelope(ApiType::AnthropicMessages);
        mutate(&mut request, &mut env);
        skip_reason(&env, &request, &patterns)
    }

    fn blocks(role: Role, blocks: Vec<ContentBlock>) -> Message {
        Message {
            role,
            content: MessageContent::Blocks(blocks),
        }
    }

    // Refutes widening the first release beyond plain deterministic text: each
    // row is a request class whose replay could be wrong or stale.
    #[test]
    fn only_plain_single_turn_deterministic_text_may_be_replayed() {
        assert_eq!(skip(|_, _| {}), None);
        assert_eq!(
            skip(|r, _| {
                r.messages = vec![
                    Message {
                        role: Role::System,
                        content: MessageContent::Text("be brief".into()),
                    },
                    blocks(
                        Role::User,
                        vec![ContentBlock::Text {
                            text: "hello".into(),
                            cache_control: None,
                        }],
                    ),
                ];
            }),
            None,
            "text blocks and a system message stay eligible"
        );

        let cases: Vec<(&str, Option<&str>)> = vec![
            ("bypass", skip(|_, e| e.cache_bypass = true)),
            (
                "dialect",
                skip(|_, e| e.api_type = ApiType::OpenAiResponses),
            ),
            ("stream", skip(|r, _| r.stream = true)),
            (
                "tools",
                skip(|r, _| {
                    r.tools = vec![Tool {
                        name: "read".into(),
                        description: None,
                        input_schema: json!({}),
                        cache_control: None,
                    }];
                }),
            ),
            (
                "server tools",
                skip(|r, _| {
                    r.server_tools = vec![ServerTool {
                        name: "web_search".into(),
                        declaration: json!({}),
                    }];
                }),
            ),
            (
                "tool choice",
                skip(|r, _| r.tool_choice = Some(ToolChoice::Disabled)),
            ),
            (
                "thinking",
                skip(|r, _| r.thinking = Some(ThinkingRequest::default())),
            ),
            ("unset temperature", skip(|r, _| r.temperature = None)),
            ("sampled", skip(|r, _| r.temperature = Some(0.7))),
            ("no messages", skip(|r, _| r.messages.clear())),
            (
                "assistant turn",
                skip(|r, _| {
                    r.messages.push(Message {
                        role: Role::Assistant,
                        content: MessageContent::Text("hi".into()),
                    });
                }),
            ),
            (
                "image",
                skip(|r, _| {
                    r.messages = vec![blocks(
                        Role::User,
                        vec![ContentBlock::Image {
                            media_type: "image/png".into(),
                            data: ImageData::Url {
                                url: "https://example.test/a.png".into(),
                            },
                            cache_control: None,
                        }],
                    )];
                }),
            ),
            (
                "tool block",
                skip(|r, _| {
                    r.messages = vec![blocks(
                        Role::User,
                        vec![ContentBlock::ToolResult {
                            tool_use_id: "t".into(),
                            content: "x".into(),
                            images: vec![],
                            is_error: false,
                            cache_control: None,
                        }],
                    )];
                }),
            ),
            (
                "thinking block",
                skip(|r, _| {
                    r.messages = vec![blocks(
                        Role::User,
                        vec![ContentBlock::Thinking {
                            thinking: "hm".into(),
                            signature: None,
                        }],
                    )];
                }),
            ),
        ];
        for (what, reason) in cases {
            assert!(reason.is_some(), "`{what}` must bypass the cache and dedup");
        }
    }

    // The reason labels are what operators see; pin the ones that distinguish the
    // classes, so a reordered check cannot relabel one class as another.
    #[test]
    fn the_first_failing_rule_names_the_reason() {
        assert_eq!(skip(|_, e| e.cache_bypass = true), Some("bypass_requested"));
        assert_eq!(skip(|r, _| r.stream = true), Some("streaming"));
        assert_eq!(
            skip(|r, _| r.temperature = Some(1.0)),
            Some("non_deterministic")
        );
        assert_eq!(
            skip(|r, _| {
                r.messages.push(Message {
                    role: Role::Assistant,
                    content: MessageContent::Text("a".into()),
                });
            }),
            Some("multi_turn")
        );
    }

    /// The verdict for a request to `model` that sets `temperature`, under `patterns`.
    fn verdict(patterns: &[&str], model: &str, temperature: Option<f32>) -> Option<&'static str> {
        skip_under(patterns, |r, _| {
            r.model = model.into();
            r.temperature = temperature;
        })
    }

    // Plausible wrong impl refuted: a policy that is ignored (a listed model is never
    // replayed), one that covers unlisted models or models that merely share a prefix,
    // one that admits sampled requests (`unwrap_or(0.0)` on the temperature), one that
    // narrows `temperature: 0` to the listed models, raw-spelling comparison
    // (`claude-sonnet-5.5` against `claude-sonnet-5-*`), or one that reads only the
    // first pattern. An empty list must leave the old rule and its label alone.
    #[test]
    fn an_unset_temperature_qualifies_only_for_a_listed_model() {
        let listed = ["claude-sonnet-5-*"];
        let replayable = [
            (
                "listed model, no temperature",
                verdict(&listed, "claude-sonnet-5-5", None),
            ),
            (
                "listed model, temperature zero",
                verdict(&listed, "claude-sonnet-5-5", Some(0.0)),
            ),
            (
                "unlisted model, temperature zero",
                verdict(&listed, "claude-sonnet-4-5", Some(0.0)),
            ),
            (
                "nothing listed, temperature zero",
                verdict(&[], "claude-sonnet-5-5", Some(0.0)),
            ),
            (
                "dotted model, dashed pattern",
                verdict(&listed, "claude-sonnet-5.5", None),
            ),
            (
                "dashed model, dotted pattern",
                verdict(&["claude-sonnet-5.*"], "claude-sonnet-5-5", None),
            ),
            (
                "dotted model, dotted pattern",
                verdict(&["claude-sonnet-5.5"], "claude-sonnet-5.5", None),
            ),
            (
                "a later pattern",
                verdict(&["gpt-*", "claude-sonnet-5-*"], "claude-sonnet-5-5", None),
            ),
        ];
        for (what, reason) in replayable {
            assert_eq!(reason, None, "{what} may be replayed");
        }

        let refused = [
            (
                "unlisted model, no temperature",
                verdict(&listed, "claude-sonnet-4-5", None),
                "temperature_unset_not_allowed",
            ),
            (
                "a pattern with no wildcard names one model",
                verdict(&["claude-sonnet-5"], "claude-sonnet-5-5", None),
                "temperature_unset_not_allowed",
            ),
            (
                "listed model, sampled",
                verdict(&listed, "claude-sonnet-5-5", Some(0.7)),
                "non_deterministic",
            ),
            (
                "nothing listed, no temperature",
                verdict(&[], "claude-sonnet-5-5", None),
                "non_deterministic",
            ),
            (
                "nothing listed, sampled",
                verdict(&[], "claude-sonnet-5-5", Some(0.7)),
                "non_deterministic",
            ),
        ];
        for (what, reason, label) in refused {
            assert_eq!(
                reason,
                Some(label),
                "{what} must bypass the cache and dedup"
            );
        }
    }

    // Plausible wrong impl refuted: matching the policy against the model the client
    // asked for (`model_requested`, possibly a combo id) instead of the model that goes
    // upstream, which is the one the cache key covers.
    #[test]
    fn the_policy_matches_the_model_that_goes_upstream_not_the_name_asked_for() {
        let listed = ["claude-sonnet-5-*"];
        let combo_to_listed = skip_under(&listed, |r, e| {
            e.model_requested = "coding-fast".into();
            r.model = "claude-sonnet-5-5".into();
            r.temperature = None;
        });
        assert_eq!(combo_to_listed, None);
        let listed_name_to_unlisted = skip_under(&listed, |r, e| {
            e.model_requested = "claude-sonnet-5-5".into();
            r.model = "claude-sonnet-4-5".into();
            r.temperature = None;
        });
        assert_eq!(
            listed_name_to_unlisted,
            Some("temperature_unset_not_allowed")
        );
    }

    // Plausible wrong impl refuted: answering "eligible" as soon as a listed model has no
    // temperature, before the remaining rules run, so a listed model's streaming, tool,
    // image, history or opted-out traffic would be replayed.
    #[test]
    fn a_listed_model_without_temperature_still_obeys_every_other_rule() {
        type Change = fn(&mut ConversationRequest, &mut RequestEnvelope);
        let unset_and = |change: Change| {
            skip_under(&["claude-sonnet-5-*"], |r, e| {
                r.model = "claude-sonnet-5-5".into();
                r.temperature = None;
                change(r, e);
            })
        };
        assert_eq!(unset_and(|_, _| {}), None, "the control is replayable");

        let cases: [(&str, Change, &str); 8] = [
            ("bypass", |_, e| e.cache_bypass = true, "bypass_requested"),
            (
                "dialect",
                |_, e| e.api_type = ApiType::OpenAiResponses,
                "unsupported_dialect",
            ),
            ("stream", |r, _| r.stream = true, "streaming"),
            (
                "tools",
                |r, _| {
                    r.tools = vec![Tool {
                        name: "read".into(),
                        description: None,
                        input_schema: json!({}),
                        cache_control: None,
                    }];
                },
                "tools",
            ),
            (
                "thinking",
                |r, _| r.thinking = Some(ThinkingRequest::default()),
                "thinking",
            ),
            (
                "no messages",
                |r, _| r.messages.clear(),
                "empty_conversation",
            ),
            (
                "assistant turn",
                |r, _| {
                    r.messages.push(Message {
                        role: Role::Assistant,
                        content: MessageContent::Text("hi".into()),
                    });
                },
                "multi_turn",
            ),
            (
                "image",
                |r, _| {
                    r.messages = vec![blocks(
                        Role::User,
                        vec![ContentBlock::Image {
                            media_type: "image/png".into(),
                            data: ImageData::Url {
                                url: "https://example.test/a.png".into(),
                            },
                            cache_control: None,
                        }],
                    )];
                },
                "multimodal",
            ),
        ];
        for (what, change, label) in cases {
            assert_eq!(unset_and(change), Some(label), "{what} must still bypass");
        }
    }

    fn anthropic(stop: &str, content: &serde_json::Value) -> Vec<u8> {
        serde_json::to_vec(&json!({
            "id": "msg_1", "type": "message", "role": "assistant", "model": "m",
            "content": content, "stop_reason": stop, "stop_sequence": null,
            "usage": {"input_tokens": 1, "output_tokens": 2}
        }))
        .unwrap()
    }

    fn openai(message: &serde_json::Value, finish: &str) -> Vec<u8> {
        serde_json::to_vec(&json!({
            "id": "chatcmpl-1", "object": "chat.completion", "created": 1, "model": "m",
            "choices": [{"index": 0, "message": message, "finish_reason": finish}]
        }))
        .unwrap()
    }

    // Refutes keeping a reply that is not a finished plain text answer: a cached
    // tool call or truncated text would be replayed as if it were complete.
    #[test]
    fn only_a_finished_plain_anthropic_text_reply_is_kept() {
        let a = &ApiType::AnthropicMessages;
        let text = json!([{"type": "text", "text": "hi"}]);
        assert!(is_plain_reply(a, &anthropic("end_turn", &text)));
        assert!(is_plain_reply(a, &anthropic("stop_sequence", &text)));
        assert!(
            !is_plain_reply(a, &anthropic("max_tokens", &text)),
            "truncated"
        );
        assert!(!is_plain_reply(a, &anthropic("tool_use", &text)));
        assert!(!is_plain_reply(a, &anthropic("refusal", &text)));
        assert!(
            !is_plain_reply(a, &anthropic("end_turn", &json!([]))),
            "no content"
        );
        let with_tool = json!([
            {"type": "text", "text": "let me look"},
            {"type": "tool_use", "id": "t", "name": "read", "input": {}}
        ]);
        assert!(!is_plain_reply(a, &anthropic("end_turn", &with_tool)));
        let with_thinking = json!([{"type": "thinking", "thinking": "hm", "signature": ""}]);
        assert!(!is_plain_reply(a, &anthropic("end_turn", &with_thinking)));
        assert!(!is_plain_reply(a, b"not json"));
        assert!(!is_plain_reply(
            a,
            br#"{"type":"error","error":{"message":"x"}}"#
        ));
    }

    #[test]
    fn only_a_finished_plain_openai_text_reply_is_kept() {
        let o = &ApiType::OpenAiChatCompletions;
        let plain = json!({"role": "assistant", "content": "hi"});
        assert!(is_plain_reply(o, &openai(&plain, "stop")));
        assert!(!is_plain_reply(o, &openai(&plain, "length")), "truncated");
        let calls = json!({"role": "assistant", "content": null,
            "tool_calls": [{"id": "c", "type": "function", "function": {"name": "f", "arguments": "{}"}}]});
        assert!(!is_plain_reply(o, &openai(&calls, "tool_calls")));
        let reasoning = json!({"role": "assistant", "content": "hi", "reasoning_content": "hm"});
        assert!(!is_plain_reply(o, &openai(&reasoning, "stop")));
        let refusal = json!({"role": "assistant", "content": "no", "refusal": "policy"});
        assert!(!is_plain_reply(o, &openai(&refusal, "stop")));
        let empty = json!({"role": "assistant", "content": ""});
        assert!(!is_plain_reply(o, &openai(&empty, "stop")));
        let two = serde_json::to_vec(&json!({"choices": [
            {"message": {"role": "assistant", "content": "a"}, "finish_reason": "stop"},
            {"message": {"role": "assistant", "content": "b"}, "finish_reason": "stop"}
        ]}))
        .unwrap();
        assert!(!is_plain_reply(o, &two), "exactly one choice");
    }

    // A body in the other dialect's shape is not a reply this client can replay.
    #[test]
    fn a_reply_must_match_the_clients_dialect() {
        let body = anthropic("end_turn", &json!([{"type": "text", "text": "hi"}]));
        assert!(!is_plain_reply(&ApiType::OpenAiChatCompletions, &body));
        assert!(!is_plain_reply(&ApiType::OpenAiResponses, &body));
    }
}
