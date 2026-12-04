//! Conservative replay guard for wire options the canonical operation cannot represent.
//!
//! Unknown response-affecting options must never disappear into a cached plain
//! reply. Read only root keys; message/tool bodies are skipped without allocating
//! a second request tree. Ingress already validated the complete JSON body.

use serde::de::{IgnoredAny, MapAccess, Visitor};
use serde::Deserializer;
use serde_json::Value;
use std::fmt;
use vkdg_core::ApiType;
use vkdg_operations::{ContentBlock, MessageContent, Operation};

/// Avoid a second JSON walk for requests already excluded from replay. Unknown
/// wire options only matter for otherwise replayable plain conversations.
pub fn requires_bypass(body: &[u8], dialect: &ApiType, operation: &Operation) -> bool {
    let Operation::Conversation(request) = operation else {
        return false;
    };
    if request.stream
        || !request.tools.is_empty()
        || !request.server_tools.is_empty()
        || request.thinking.is_some()
        || request
            .messages
            .iter()
            .any(|message| match &message.content {
                MessageContent::Blocks(blocks) => blocks
                    .iter()
                    .any(|block| !matches!(block, ContentBlock::Text { .. })),
                MessageContent::Text(_) => false,
            })
    {
        return false;
    }
    !safe_replay_contract(body, dialect)
}

/// Whether all root options have a canonical representation used by the exact
/// key. This is not the full eligibility policy: streaming, tools, multimodal,
/// sampling and authorization are checked by the pipeline as well.
pub fn safe_replay_contract(body: &[u8], dialect: &ApiType) -> bool {
    let (allowed, text_format): (&[&str], bool) = match dialect {
        ApiType::OpenAiChatCompletions => (
            &[
                "model",
                "messages",
                "stream",
                "tools",
                "max_tokens",
                "max_completion_tokens",
                "temperature",
                "top_p",
                "n",
                "reasoning_effort",
                "tool_choice",
                "parallel_tool_calls",
                "stop",
            ],
            true,
        ),
        ApiType::AnthropicMessages => (
            &[
                "model",
                "messages",
                "system",
                "max_tokens",
                "temperature",
                "stream",
                "tools",
                "thinking",
                "tool_choice",
                "stop_sequences",
                "top_p",
            ],
            false,
        ),
        _ => return false,
    };
    struct Root<'a> {
        allowed: &'a [&'a str],
        text_format: bool,
    }
    impl<'de> Visitor<'de> for Root<'_> {
        type Value = bool;
        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a conversation request object")
        }
        fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<bool, M::Error> {
            let mut safe = true;
            while let Some(key) = map.next_key::<String>()? {
                if self.text_format && key == "response_format" {
                    let format: Value = map.next_value()?;
                    safe &= format.is_null()
                        || format.as_object().is_some_and(|object| {
                            object.len() == 1
                                && object.get("type").and_then(Value::as_str) == Some("text")
                        });
                } else {
                    safe &= self.allowed.contains(&key.as_str());
                    map.next_value::<IgnoredAny>()?;
                }
            }
            Ok(safe)
        }
    }
    let mut json = serde_json::Deserializer::from_slice(body);
    matches!(
        json.deserialize_map(Root {
            allowed,
            text_format
        }),
        Ok(true)
    ) && json.end().is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    // Refutes ignored structured-output/sampling extensions sharing the plain
    // cache key, and a future unknown option becoming replayable by accident.
    #[test]
    fn unrepresented_contract_options_bypass_plain_replay() {
        for option in [
            r#""response_format":{"type":"json_object"}"#,
            r#""response_format":{"type":"json_schema","json_schema":{"name":"answer","schema":{"type":"object"}}}"#,
            r#""seed":42"#,
            r#""logit_bias":{"123":-100}"#,
            r#""future_contract":{"required":true}"#,
        ] {
            let body = format!(
                r#"{{"model":"m","messages":[{{"role":"user","content":"same prompt"}}],{option}}}"#
            );
            assert!(
                !safe_replay_contract(body.as_bytes(), &ApiType::OpenAiChatCompletions),
                "{option}"
            );
        }
        assert!(!safe_replay_contract(
            br#"{"model":"m","messages":[],"output_config":{"format":{"type":"json_schema"}}}"#,
            &ApiType::AnthropicMessages
        ));
    }

    // Refutes disabling ordinary deterministic text requests, or accepting a
    // malformed/trailing JSON object rather than leaving it to ingress errors.
    #[test]
    fn represented_plain_text_contracts_are_allowed() {
        assert!(safe_replay_contract(
            br#"{"model":"m","messages":[],"max_tokens":100,"temperature":0}"#,
            &ApiType::OpenAiChatCompletions
        ));
        assert!(safe_replay_contract(
            br#"{"model":"m","messages":[],"response_format":{"type":"text"}}"#,
            &ApiType::OpenAiChatCompletions
        ));
        assert!(safe_replay_contract(
            br#"{"model":"m","messages":[],"system":"rules","max_tokens":100}"#,
            &ApiType::AnthropicMessages
        ));
        assert!(!safe_replay_contract(
            br#"{"model":"m"} trailing"#,
            &ApiType::OpenAiChatCompletions
        ));
        assert!(!safe_replay_contract(
            b"not JSON",
            &ApiType::AnthropicMessages
        ));
    }
}
