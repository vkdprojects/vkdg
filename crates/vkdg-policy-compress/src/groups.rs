//! Turn structure of a conversation: which messages belong together and where cutting is safe.
//!
//! A *turn* is an atomic group of messages: a single message, or an assistant message with
//! `ToolUse` blocks together with every following message that carries one of its `ToolResult`
//! blocks (Anthropic puts all results of a parallel call in one user message, `OpenAI` sends one
//! `tool` message per result; both are covered). Truncation and summary planning only ever cut
//! between turns, so a tool call and its results always leave or stay together.

use std::collections::HashSet;
use std::fmt::Write as _;
use std::io;

use sha2::{Digest, Sha256};
use vkdg_operations::{
    ContentBlock, ConversationRequest, ImageData, Message, MessageContent, Role,
};

use crate::estimate::{estimate_fixed_tokens, estimate_message_tokens};

/// What a turn is, as far as cutting is concerned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    /// A `Role::System` message. Never removed.
    System,
    /// A user message without tool results: the start of a user turn.
    User,
    /// An assistant message without tool calls.
    Assistant,
    /// An assistant message with tool calls and the message(s) carrying their results.
    Exchange,
    /// Tool results (or tool-role text) that no preceding call asked for, and nothing before
    /// them to attach to. Cannot start a retained tail.
    Dangling,
}

/// A turn: `messages[start..end)`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Group {
    pub start: usize,
    pub end: usize,
    pub kind: Kind,
}

fn blocks(message: &Message) -> &[ContentBlock] {
    match &message.content {
        MessageContent::Blocks(blocks) => blocks,
        MessageContent::Text(_) => &[],
    }
}

fn tool_use_ids(message: &Message) -> impl Iterator<Item = &str> {
    blocks(message).iter().filter_map(|block| match block {
        ContentBlock::ToolUse { id, .. } => Some(id.as_str()),
        _ => None,
    })
}

fn has_tool_result(message: &Message) -> bool {
    blocks(message)
        .iter()
        .any(|block| matches!(block, ContentBlock::ToolResult { .. }))
}

/// Removes from `pending` every call this message answers; true when it answered at least one.
fn answers(message: &Message, pending: &mut HashSet<&str>) -> bool {
    let mut answered = false;
    for block in blocks(message) {
        if let ContentBlock::ToolResult { tool_use_id, .. } = block {
            answered |= pending.remove(tool_use_id.as_str());
        }
    }
    answered
}

/// Partitions `messages` into turns, in order, covering every message exactly once.
pub(crate) fn groups(messages: &[Message]) -> Vec<Group> {
    let mut out: Vec<Group> = Vec::new();
    let mut index = 0;
    while index < messages.len() {
        let message = &messages[index];
        let start = index;
        index += 1;
        if message.role == Role::System {
            out.push(Group {
                start,
                end: index,
                kind: Kind::System,
            });
            continue;
        }
        let mut pending: HashSet<&str> = tool_use_ids(message).collect();
        if !pending.is_empty() {
            while index < messages.len()
                && !pending.is_empty()
                && answers(&messages[index], &mut pending)
            {
                index += 1;
            }
            out.push(Group {
                start,
                end: index,
                kind: Kind::Exchange,
            });
            continue;
        }
        let kind = match message.role {
            Role::User if !has_tool_result(message) => Kind::User,
            Role::Assistant if !has_tool_result(message) => Kind::Assistant,
            _ => Kind::Dangling,
        };
        match out.last_mut() {
            // Results nobody asked for stay with whatever precedes them.
            Some(last) if kind == Kind::Dangling && last.kind != Kind::System => last.end = index,
            _ => out.push(Group {
                start,
                end: index,
                kind,
            }),
        }
    }
    out
}

/// Rounds `requested` leading messages up to a turn boundary, so a protected prefix never ends
/// between a tool call and its results. Clamped to `messages.len()`.
pub fn protected_prefix_boundary(messages: &[Message], requested: usize) -> usize {
    let requested = requested.min(messages.len());
    if requested == 0 {
        return 0;
    }
    groups(messages)
        .iter()
        .find(|group| requested <= group.end)
        .map_or(messages.len(), |group| group.end)
}

/// A place where the oldest turns can end: `messages[start..end)` leave, `messages[end..]` stay.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Candidate {
    pub end: usize,
    /// Estimated size of the whole request after the cut (summary not included).
    pub tokens_after: u32,
}

/// Every legal cut for one request, cheapest cut first.
#[derive(Debug)]
pub(crate) struct Layout {
    /// First message that may be removed (the protected prefix, rounded to a turn boundary).
    pub start: usize,
    pub tokens_before: u32,
    /// Ascending `end`; `tokens_after` never increases along the list.
    pub candidates: Vec<Candidate>,
}

/// Lists the legal cuts. A cut ends at the start of a turn accepted by `can_start_tail`, leaves
/// at least `keep_recent` non-system turns in the tail and removes at least one non-system turn.
pub(crate) fn layout(
    req: &ConversationRequest,
    protected_prefix: usize,
    keep_recent: usize,
    can_start_tail: fn(Kind) -> bool,
) -> Layout {
    let messages = &req.messages;
    let start = protected_prefix_boundary(messages, protected_prefix);
    let turns = groups(messages);
    let fixed = estimate_fixed_tokens(req);
    let turn_tokens: Vec<u32> = turns
        .iter()
        .map(|turn| {
            messages[turn.start..turn.end]
                .iter()
                .map(estimate_message_tokens)
                .fold(0, u32::saturating_add)
        })
        .collect();

    let mut tail_tokens = vec![0_u32; turns.len() + 1];
    let mut tail_turns = vec![0_usize; turns.len() + 1];
    for (at, turn) in turns.iter().enumerate().rev() {
        tail_tokens[at] = tail_tokens[at + 1].saturating_add(turn_tokens[at]);
        tail_turns[at] = tail_turns[at + 1] + usize::from(turn.kind != Kind::System);
    }
    let prefix_tokens = messages[..start]
        .iter()
        .map(estimate_message_tokens)
        .fold(0, u32::saturating_add);

    let mut candidates = Vec::new();
    let mut kept_system = 0_u32; // system messages inside the removed span stay
    let mut removed_turns = 0_usize;
    for (at, turn) in turns.iter().enumerate() {
        if turn.start < start {
            continue;
        }
        if removed_turns > 0 && can_start_tail(turn.kind) && tail_turns[at] >= keep_recent {
            candidates.push(Candidate {
                end: turn.start,
                tokens_after: fixed
                    .saturating_add(prefix_tokens)
                    .saturating_add(kept_system)
                    .saturating_add(tail_tokens[at]),
            });
        }
        if turn.kind == Kind::System {
            kept_system = kept_system.saturating_add(turn_tokens[at]);
        } else {
            removed_turns += 1;
        }
    }
    Layout {
        start,
        tokens_before: fixed.saturating_add(tail_tokens[0]),
        candidates,
    }
}

/// Number of messages a cut over `messages[start..end)` really removes (system ones stay).
pub(crate) fn removed_count(messages: &[Message], start: usize, end: usize) -> usize {
    messages[start..end]
        .iter()
        .filter(|message| message.role != Role::System)
        .count()
}

/// True when `messages[start..end)` can still be replaced: both ends sit on turn boundaries, the
/// tail is not empty and begins with a turn `can_start_tail` accepts, and the span hashes to
/// `fingerprint`. Used to replay a stored plan against a later request.
pub(crate) fn verify_cut(
    messages: &[Message],
    start: usize,
    end: usize,
    fingerprint: &str,
    can_start_tail: fn(Kind) -> bool,
) -> bool {
    if start >= end || end >= messages.len() {
        return false;
    }
    let turns = groups(messages);
    let turn_at = |index: usize| turns.iter().find(|turn| turn.start == index);
    turn_at(start).is_some()
        && turn_at(end).is_some_and(|turn| can_start_tail(turn.kind))
        && fingerprint_messages(&messages[start..end]) == fingerprint
}

/// Removes the non-system messages of `start..end` from `messages` in place; `replacement` (if
/// any) takes the place of the removed span, right before the first retained message. The caller
/// has validated the span: nothing here can fail, and nothing is cloned.
pub(crate) fn splice_in_place(
    messages: &mut Vec<Message>,
    start: usize,
    end: usize,
    replacement: Option<Message>,
) {
    // System messages inside the span stay, so the first message after the span lands here.
    let first_after = start
        + messages[start..end]
            .iter()
            .filter(|message| message.role == Role::System)
            .count();
    let mut index = 0_usize;
    messages.retain(|message| {
        let removed = (start..end).contains(&index) && message.role != Role::System;
        index += 1;
        !removed
    });
    if let Some(replacement) = replacement {
        messages.insert(first_after, replacement);
    }
}

struct DigestWriter<'a>(&'a mut Sha256);

impl io::Write for DigestWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.update(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn feed_len(hasher: &mut Sha256, len: usize) {
    hasher.update(u64::try_from(len).unwrap_or(u64::MAX).to_le_bytes());
}

fn feed_str(hasher: &mut Sha256, text: &str) {
    feed_len(hasher, text.len());
    hasher.update(text.as_bytes());
}

fn feed_json(hasher: &mut Sha256, value: &serde_json::Value) {
    hasher.update([0xff_u8]);
    // Serialising a `Value` cannot fail.
    let _ = serde_json::to_writer(DigestWriter(hasher), value);
}

fn feed_image(hasher: &mut Sha256, media_type: &str, data: &ImageData) {
    feed_str(hasher, media_type);
    match data {
        ImageData::Base64 { data } => {
            hasher.update([0_u8]);
            feed_str(hasher, data);
        }
        ImageData::Url { url } => {
            hasher.update([1_u8]);
            feed_str(hasher, url);
        }
    }
}

fn feed_block(hasher: &mut Sha256, block: &ContentBlock) {
    match block {
        ContentBlock::Text { text, .. } => {
            hasher.update([1_u8]);
            feed_str(hasher, text);
        }
        ContentBlock::Image {
            media_type, data, ..
        } => {
            hasher.update([2_u8]);
            feed_image(hasher, media_type, data);
        }
        ContentBlock::ToolUse {
            id, name, input, ..
        } => {
            hasher.update([3_u8]);
            feed_str(hasher, id);
            feed_str(hasher, name);
            feed_json(hasher, input);
        }
        ContentBlock::ToolResult {
            tool_use_id,
            content,
            images,
            is_error,
            ..
        } => {
            hasher.update([4_u8]);
            feed_str(hasher, tool_use_id);
            feed_str(hasher, content);
            hasher.update([u8::from(*is_error)]);
            feed_len(hasher, images.len());
            for image in images {
                feed_image(hasher, &image.media_type, &image.data);
            }
        }
        ContentBlock::Thinking {
            thinking,
            signature,
        } => {
            hasher.update([5_u8]);
            feed_str(hasher, thinking);
            match signature {
                Some(signature) => {
                    hasher.update([1_u8]);
                    feed_str(hasher, signature);
                }
                None => hasher.update([0_u8]),
            }
        }
        ContentBlock::RedactedThinking { data } => {
            hasher.update([6_u8]);
            feed_str(hasher, data);
        }
    }
}

fn feed_message(hasher: &mut Sha256, message: &Message) {
    let role: u8 = match message.role {
        Role::System => 0,
        Role::User => 1,
        Role::Assistant => 2,
        Role::Tool => 3,
    };
    hasher.update([role]);
    match &message.content {
        MessageContent::Text(text) => {
            hasher.update([0_u8]);
            feed_str(hasher, text);
        }
        MessageContent::Blocks(blocks) => {
            hasher.update([1_u8]);
            feed_len(hasher, blocks.len());
            for block in blocks {
                feed_block(hasher, block);
            }
        }
    }
}

/// SHA-256 (hex) of what `messages` say. Prompt-cache markers (`cache_control`) are left out:
/// clients move them from turn to turn without changing the conversation.
pub(crate) fn fingerprint_messages(messages: &[Message]) -> String {
    let mut hasher = Sha256::new();
    feed_len(&mut hasher, messages.len());
    for message in messages {
        feed_message(&mut hasher, message);
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in &digest {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::{assistant, request, system, tool_call, tool_result, tool_results, user};
    use vkdg_operations::CacheControl;

    fn kinds(messages: &[Message]) -> Vec<(usize, usize, Kind)> {
        groups(messages)
            .iter()
            .map(|group| (group.start, group.end, group.kind))
            .collect()
    }

    #[test]
    fn plain_turns_are_single_messages() {
        let messages = vec![system("s"), user("a"), assistant("b"), user("c")];
        assert_eq!(
            kinds(&messages),
            vec![
                (0, 1, Kind::System),
                (1, 2, Kind::User),
                (2, 3, Kind::Assistant),
                (3, 4, Kind::User)
            ]
        );
    }

    #[test]
    fn anthropic_parallel_call_is_one_exchange() {
        let messages = vec![
            user("q"),
            tool_call(&[("a", "read"), ("b", "grep")]),
            tool_results(&[("a", "x"), ("b", "y")]),
            assistant("done"),
        ];
        assert_eq!(
            kinds(&messages),
            vec![
                (0, 1, Kind::User),
                (1, 3, Kind::Exchange),
                (3, 4, Kind::Assistant)
            ]
        );
    }

    #[test]
    fn openai_style_results_one_message_each_stay_in_the_exchange() {
        let messages = vec![
            user("q"),
            tool_call(&[("a", "read"), ("b", "grep")]),
            tool_result("b", "y"),
            tool_result("a", "x"),
            assistant("done"),
        ];
        assert_eq!(
            kinds(&messages),
            vec![
                (0, 1, Kind::User),
                (1, 4, Kind::Exchange),
                (4, 5, Kind::Assistant)
            ]
        );
    }

    #[test]
    fn unanswered_results_attach_to_the_previous_turn_or_dangle_at_the_start() {
        let messages = vec![
            tool_results(&[("ghost", "x")]),
            user("q"),
            tool_result("ghost2", "y"),
        ];
        assert_eq!(
            kinds(&messages),
            vec![(0, 1, Kind::Dangling), (1, 3, Kind::User)]
        );
    }

    #[test]
    fn a_call_with_missing_results_closes_at_the_first_unrelated_message() {
        let messages = vec![tool_call(&[("a", "read")]), user("next")];
        assert_eq!(
            kinds(&messages),
            vec![(0, 1, Kind::Exchange), (1, 2, Kind::User)]
        );
    }

    #[test]
    fn protected_prefix_never_ends_inside_an_exchange() {
        let messages = vec![
            user("q"),
            tool_call(&[("a", "read"), ("b", "grep")]),
            tool_results(&[("a", "x"), ("b", "y")]),
            assistant("done"),
        ];
        assert_eq!(protected_prefix_boundary(&messages, 0), 0);
        assert_eq!(protected_prefix_boundary(&messages, 1), 1);
        assert_eq!(protected_prefix_boundary(&messages, 2), 3);
        assert_eq!(protected_prefix_boundary(&messages, 3), 3);
        assert_eq!(protected_prefix_boundary(&messages, 4), 4);
        assert_eq!(protected_prefix_boundary(&messages, 99), 4);
    }

    #[test]
    fn layout_cuts_only_at_accepted_turn_starts_and_keeps_recent_turns() {
        let req = request(vec![
            user("q1"),
            assistant("a1"),
            user("q2"),
            tool_call(&[("a", "read")]),
            tool_results(&[("a", "x")]),
            assistant("a2"),
            user("q3"),
        ]);
        let users = layout(&req, 0, 1, |kind| kind == Kind::User);
        assert_eq!(
            users.candidates.iter().map(|c| c.end).collect::<Vec<_>>(),
            vec![2, 6]
        );
        let any = layout(&req, 0, 2, |kind| {
            kind != Kind::System && kind != Kind::Dangling
        });
        assert_eq!(
            any.candidates.iter().map(|c| c.end).collect::<Vec<_>>(),
            vec![1, 2, 3, 5]
        );
        assert!(users
            .candidates
            .windows(2)
            .all(|pair| pair[0].tokens_after >= pair[1].tokens_after));
    }

    #[test]
    fn layout_starts_after_the_protected_prefix_and_keeps_system_messages_in_the_estimate() {
        let req = request(vec![
            user("keep me"),
            assistant("a1"),
            system("pinned"),
            user("q2"),
            assistant("a2"),
            user("q3"),
        ]);
        let plain = layout(&req, 0, 1, |kind| kind == Kind::User);
        let protected = layout(&req, 2, 1, |kind| kind == Kind::User);
        assert_eq!(plain.start, 0);
        assert_eq!(protected.start, 2);
        assert_eq!(
            protected
                .candidates
                .iter()
                .map(|c| c.end)
                .collect::<Vec<_>>(),
            vec![5]
        );
        // Removing everything before q3 keeps the pinned system message in the result.
        let last = plain
            .candidates
            .last()
            .map(|c| c.tokens_after)
            .unwrap_or_default();
        let only_tail = estimate_message_tokens(&user("q3"));
        let pinned = estimate_message_tokens(&system("pinned"));
        assert_eq!(last, only_tail + pinned);
    }

    #[test]
    fn splice_keeps_system_messages_and_places_the_replacement_before_the_tail() {
        let mut messages = vec![user("a"), system("s"), assistant("b"), user("c")];
        splice_in_place(&mut messages, 0, 3, Some(user("summary")));
        let roles: Vec<_> = messages.iter().map(|m| m.role.clone()).collect();
        assert_eq!(roles, vec![Role::System, Role::User, Role::User]);
        match &messages[1].content {
            MessageContent::Text(text) => assert_eq!(text, "summary"),
            MessageContent::Blocks(_) => panic!("replacement must be the second message"),
        }
        match &messages[2].content {
            MessageContent::Text(text) => assert_eq!(text, "c"),
            MessageContent::Blocks(_) => panic!("the tail must follow the replacement"),
        }

        let mut plain = vec![user("a"), assistant("b"), user("c"), assistant("d")];
        splice_in_place(&mut plain, 1, 3, None);
        assert_eq!(crate::testkit::shape(&plain), ["U:a", "A:d"]);
    }

    #[test]
    fn fingerprint_tracks_content_but_not_cache_markers() {
        let plain = vec![user("hello"), assistant("world")];
        let mut marked = plain.clone();
        marked[0].content = MessageContent::Blocks(vec![ContentBlock::Text {
            text: "hello".into(),
            cache_control: Some(CacheControl::default()),
        }]);
        let mut unmarked = plain.clone();
        unmarked[0].content = MessageContent::Blocks(vec![ContentBlock::Text {
            text: "hello".into(),
            cache_control: None,
        }]);
        assert_eq!(
            fingerprint_messages(&marked),
            fingerprint_messages(&unmarked)
        );
        assert_ne!(
            fingerprint_messages(&plain),
            fingerprint_messages(&[user("hello"), assistant("worlds")])
        );
        assert_eq!(fingerprint_messages(&plain).len(), 64);
    }

    #[test]
    fn verify_cut_rejects_changed_spans_bad_boundaries_and_empty_tails() {
        let messages = vec![
            user("q1"),
            tool_call(&[("a", "read")]),
            tool_results(&[("a", "x")]),
            user("q2"),
        ];
        let fingerprint = fingerprint_messages(&messages[..3]);
        let user_only: fn(Kind) -> bool = |kind| kind == Kind::User;
        assert!(verify_cut(&messages, 0, 3, &fingerprint, user_only));
        assert!(!verify_cut(&messages, 0, 2, &fingerprint, user_only));
        assert!(!verify_cut(&messages, 0, 4, &fingerprint, user_only));
        assert!(!verify_cut(&messages, 0, 3, "00", user_only));
        let mut edited = messages;
        edited[0] = user("q1 edited");
        assert!(!verify_cut(&edited, 0, 3, &fingerprint, user_only));
    }
}
