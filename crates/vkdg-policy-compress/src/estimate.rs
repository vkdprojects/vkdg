//! Deterministic token estimates shared by truncation, summary planning and RTK.
//!
//! These are budgets, not tokenizer output: `ceil(bytes / 4)` for text-like payloads, a flat
//! cost per image and a small framing cost per message. The same request always yields the
//! same number, which keeps every cut decision reproducible.

use std::io;

use vkdg_operations::{ContentBlock, ConversationRequest, Message, MessageContent, Tool};

/// Flat estimate for one image, whatever its encoding.
pub const IMAGE_TOKENS: u32 = 1_000;
/// Framing cost of one message (role marker, separators).
pub const MESSAGE_OVERHEAD_TOKENS: u32 = 4;
const BYTES_PER_TOKEN: usize = 4;

/// Tokens for `bytes` of text-like payload.
pub(crate) fn text_tokens(bytes: usize) -> u32 {
    u32::try_from(bytes.div_ceil(BYTES_PER_TOKEN)).unwrap_or(u32::MAX)
}

/// Estimated tokens of `bytes` bytes of text (`ceil(bytes / 4)`): the figure the request
/// estimators use for one tool result, public so a caller can price a change to one result
/// without estimating the whole request again. An estimate, not tokenizer output.
pub fn estimate_text_tokens(bytes: usize) -> u32 {
    text_tokens(bytes)
}

/// Counts the bytes written to it; lets JSON values be measured without allocating.
struct ByteCounter(usize);

impl io::Write for ByteCounter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0 = self.0.saturating_add(buf.len());
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn json_bytes(value: &serde_json::Value) -> usize {
    let mut counter = ByteCounter(0);
    // Serialising a `Value` into a counter cannot fail.
    let _ = serde_json::to_writer(&mut counter, value);
    counter.0
}

fn block_tokens(block: &ContentBlock) -> u32 {
    match block {
        ContentBlock::Text { text, .. } => text_tokens(text.len()),
        ContentBlock::Image { .. } => IMAGE_TOKENS,
        ContentBlock::ToolUse { name, input, .. } => {
            text_tokens(name.len().saturating_add(json_bytes(input)))
        }
        ContentBlock::ToolResult {
            content, images, ..
        } => {
            let images = u32::try_from(images.len()).unwrap_or(u32::MAX);
            text_tokens(content.len()).saturating_add(IMAGE_TOKENS.saturating_mul(images))
        }
        ContentBlock::Thinking { thinking, .. } => text_tokens(thinking.len()),
        ContentBlock::RedactedThinking { data } => text_tokens(data.len()),
    }
}

/// Estimated tokens of one message, framing included.
pub fn estimate_message_tokens(msg: &Message) -> u32 {
    let body = match &msg.content {
        MessageContent::Text(text) => text_tokens(text.len()),
        MessageContent::Blocks(blocks) => {
            blocks.iter().map(block_tokens).fold(0, u32::saturating_add)
        }
    };
    body.saturating_add(MESSAGE_OVERHEAD_TOKENS)
}

/// Estimated tokens of a message list.
pub(crate) fn estimate_messages_tokens(messages: &[Message]) -> u32 {
    messages
        .iter()
        .map(estimate_message_tokens)
        .fold(0, u32::saturating_add)
}

fn tool_tokens(tool: &Tool) -> u32 {
    let description = tool.description.as_deref().map_or(0, str::len);
    text_tokens(
        tool.name
            .len()
            .saturating_add(description)
            .saturating_add(json_bytes(&tool.input_schema)),
    )
}

/// Tokens of everything in the request except `messages`: the system prompt and the tool
/// declarations. Compaction never touches these, so they are a fixed cost.
pub(crate) fn estimate_fixed_tokens(req: &ConversationRequest) -> u32 {
    let system = req.system.as_deref().map_or(0, |s| text_tokens(s.len()));
    let tools = req
        .tools
        .iter()
        .map(tool_tokens)
        .fold(0, u32::saturating_add);
    let server_tools = req
        .server_tools
        .iter()
        .map(|tool| text_tokens(json_bytes(&tool.declaration)))
        .fold(0, u32::saturating_add);
    system.saturating_add(tools).saturating_add(server_tools)
}

/// Estimated tokens of the whole request: messages, system prompt and tool declarations.
pub fn estimate_request_tokens(req: &ConversationRequest) -> u32 {
    estimate_messages_tokens(&req.messages).saturating_add(estimate_fixed_tokens(req))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::{assistant, request, tool_call, tool_results, user};
    use vkdg_operations::{ImageData, Role, ToolResultImage};

    #[test]
    fn text_is_a_quarter_of_its_bytes_rounded_up_plus_framing() {
        let msg = user(&"x".repeat(401));
        assert_eq!(estimate_message_tokens(&msg), 101 + MESSAGE_OVERHEAD_TOKENS);
    }

    #[test]
    fn images_count_flat_in_messages_and_tool_results() {
        let image = Message {
            role: Role::User,
            content: MessageContent::Blocks(vec![ContentBlock::Image {
                media_type: "image/png".into(),
                data: ImageData::Url {
                    url: "https://example.test/a.png".into(),
                },
                cache_control: None,
            }]),
        };
        assert_eq!(
            estimate_message_tokens(&image),
            IMAGE_TOKENS + MESSAGE_OVERHEAD_TOKENS
        );
        let result = Message {
            role: Role::User,
            content: MessageContent::Blocks(vec![ContentBlock::ToolResult {
                tool_use_id: "t".into(),
                content: String::new(),
                images: vec![ToolResultImage {
                    media_type: "image/png".into(),
                    data: ImageData::Base64 {
                        data: "AAAA".into(),
                    },
                }],
                is_error: false,
                cache_control: None,
            }]),
        };
        assert_eq!(
            estimate_message_tokens(&result),
            IMAGE_TOKENS + MESSAGE_OVERHEAD_TOKENS
        );
    }

    #[test]
    fn tool_calls_count_their_input() {
        let small = tool_call(&[("a", "read")]);
        let mut big = tool_call(&[("a", "read")]);
        if let MessageContent::Blocks(blocks) = &mut big.content {
            if let Some(ContentBlock::ToolUse { input, .. }) = blocks.first_mut() {
                *input = serde_json::json!({ "path": "x".repeat(4_000) });
            }
        }
        assert!(estimate_message_tokens(&big) > estimate_message_tokens(&small) + 900);
    }

    #[test]
    fn request_estimate_includes_system_prompt_and_tools() {
        let mut req = request(vec![user("hi"), assistant("hello")]);
        let messages_only = estimate_request_tokens(&req);
        req.system = Some("s".repeat(400));
        req.tools.push(Tool {
            name: "read".into(),
            description: Some("d".repeat(80)),
            input_schema: serde_json::json!({ "type": "object" }),
            cache_control: None,
        });
        assert!(estimate_request_tokens(&req) >= messages_only + 100 + 20);
    }

    #[test]
    fn tool_results_use_their_content_length() {
        let msg = tool_results(&[("a", &"y".repeat(800)), ("b", "ok")]);
        assert_eq!(
            estimate_message_tokens(&msg),
            200 + 1 + MESSAGE_OVERHEAD_TOKENS
        );
    }

    // Plausible wrong impl refuted: a public per-result estimate that rounds differently from
    // the request estimate, so a caller pricing one change by deltas drifts from the real total.
    #[test]
    fn the_text_estimate_prices_one_result_exactly_as_the_request_estimate_does() {
        let long = "z".repeat(2_001);
        let short = "z".repeat(333);
        let big = request(vec![user("go"), tool_results(&[("a", &long), ("b", "ok")])]);
        let small = request(vec![
            user("go"),
            tool_results(&[("a", &short), ("b", "ok")]),
        ]);
        assert_eq!(
            estimate_request_tokens(&big) - estimate_request_tokens(&small),
            estimate_text_tokens(long.len()) - estimate_text_tokens(short.len())
        );
        assert_eq!(estimate_text_tokens(0), 0);
        assert_eq!(estimate_text_tokens(1), 1);
        assert_eq!(estimate_text_tokens(4), 1);
        assert_eq!(estimate_text_tokens(5), 2);
    }
}
