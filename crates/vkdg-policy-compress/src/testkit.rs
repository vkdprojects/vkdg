//! Shared builders and assertions for the unit tests of this crate.

use std::collections::HashSet;
use std::fmt::Write as _;

use vkdg_operations::{ContentBlock, ConversationRequest, Message, MessageContent, Role};

pub fn request(messages: Vec<Message>) -> ConversationRequest {
    ConversationRequest {
        model: "test-model".into(),
        messages,
        ..Default::default()
    }
}

pub fn text(role: Role, text: &str) -> Message {
    Message {
        role,
        content: MessageContent::Text(text.into()),
    }
}

pub fn user(content: &str) -> Message {
    text(Role::User, content)
}

pub fn assistant(content: &str) -> Message {
    text(Role::Assistant, content)
}

pub fn system(content: &str) -> Message {
    text(Role::System, content)
}

/// An assistant message calling the given `(id, tool name)` pairs.
pub fn tool_call(calls: &[(&str, &str)]) -> Message {
    Message {
        role: Role::Assistant,
        content: MessageContent::Blocks(
            calls
                .iter()
                .map(|(id, name)| ContentBlock::ToolUse {
                    id: (*id).into(),
                    name: (*name).into(),
                    input: serde_json::json!({ "q": 1 }),
                    cache_control: None,
                })
                .collect(),
        ),
    }
}

pub fn result_block(id: &str, content: &str, is_error: bool) -> ContentBlock {
    ContentBlock::ToolResult {
        tool_use_id: id.into(),
        content: content.into(),
        images: vec![],
        is_error,
        cache_control: None,
    }
}

/// One user message carrying several results (Anthropic style).
pub fn tool_results(results: &[(&str, &str)]) -> Message {
    Message {
        role: Role::User,
        content: MessageContent::Blocks(
            results
                .iter()
                .map(|(id, content)| result_block(id, content, false))
                .collect(),
        ),
    }
}

/// One `tool` message carrying a single result (`OpenAI` style).
pub fn tool_result(id: &str, content: &str) -> Message {
    Message {
        role: Role::Tool,
        content: MessageContent::Blocks(vec![result_block(id, content, false)]),
    }
}

fn describe(block: &ContentBlock) -> String {
    match block {
        ContentBlock::Text { text, .. } => {
            format!("text({})", text.chars().take(16).collect::<String>())
        }
        ContentBlock::Image { .. } => "img".into(),
        ContentBlock::ToolUse { id, .. } => format!("use({id})"),
        ContentBlock::ToolResult { tool_use_id, .. } => format!("res({tool_use_id})"),
        ContentBlock::Thinking { .. } => "think".into(),
        ContentBlock::RedactedThinking { .. } => "redacted".into(),
    }
}

/// One short line per message, e.g. `U:hello`, `A:use(a)+use(b)`, `U:res(a)+res(b)`.
pub fn shape(messages: &[Message]) -> Vec<String> {
    messages
        .iter()
        .map(|message| {
            let role = match message.role {
                Role::System => 'S',
                Role::User => 'U',
                Role::Assistant => 'A',
                Role::Tool => 'T',
            };
            let body = match &message.content {
                MessageContent::Text(text) => text.chars().take(16).collect::<String>(),
                MessageContent::Blocks(blocks) => {
                    blocks.iter().map(describe).collect::<Vec<_>>().join("+")
                }
            };
            format!("{role}:{body}")
        })
        .collect()
}

/// Panics unless the conversation is a valid tail: it starts (after system messages) with a user
/// message that carries no tool result, every tool result answers an earlier call and every call
/// is answered.
pub fn assert_well_formed(messages: &[Message]) {
    let first = messages
        .iter()
        .find(|message| message.role != Role::System)
        .expect("a conversation needs at least one non-system message");
    assert_eq!(
        first.role,
        Role::User,
        "tail must start with a user message"
    );
    let mut calls: HashSet<String> = HashSet::new();
    let mut answered: HashSet<String> = HashSet::new();
    for message in messages {
        if let MessageContent::Blocks(blocks) = &message.content {
            for block in blocks {
                match block {
                    ContentBlock::ToolUse { id, .. } => {
                        calls.insert(id.clone());
                    }
                    ContentBlock::ToolResult { tool_use_id, .. } => {
                        assert!(
                            calls.contains(tool_use_id),
                            "orphan tool result {tool_use_id}"
                        );
                        answered.insert(tool_use_id.clone());
                    }
                    _ => {}
                }
            }
        }
    }
    assert_eq!(calls, answered, "every tool call needs its result");
}

/// True when the kept text of `output` plus the bytes its markers claim were removed add up to
/// the length of `original`: every cut is stated exactly. A marker standing on its own line goes
/// together with its line break; one inside a line goes alone.
///
/// Read with a regular expression, on purpose: it must not share code with the accounting the
/// compressor does for itself.
pub fn accounted(original: &str, output: &str) -> bool {
    let own_line = regex::Regex::new(r"(?m)^\[rtk: (\d+) bytes removed\](?:\n|\z)").unwrap();
    let inline = regex::Regex::new(r"\[rtk: (\d+) bytes removed\]").unwrap();
    let claim = |text: &str, pattern: &regex::Regex| -> usize {
        pattern
            .captures_iter(text)
            .map(|found| found[1].parse::<usize>().unwrap())
            .sum()
    };
    let after_own_lines = own_line.replace_all(output, "");
    let claimed = claim(output, &own_line) + claim(&after_own_lines, &inline);
    let kept = inline.replace_all(&after_own_lines, "").len();
    kept + claimed == original.len()
}

/// `f(0)`, `f(1)`, ... `f(count - 1)` concatenated.
pub fn repeat(count: usize, f: impl Fn(usize) -> String) -> String {
    let mut out = String::new();
    for index in 0..count {
        out.push_str(&f(index));
    }
    out
}

/// Every line of `text` prefixed with its 1-based number and `separator`, as file-read tools
/// print code.
pub fn number_lines(text: &str, separator: &str) -> String {
    let mut out = String::new();
    for (index, line) in text.lines().enumerate() {
        let _ = writeln!(out, "{:>6}{separator}{line}", index + 1);
    }
    out
}
