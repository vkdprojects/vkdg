//! Atomic truncation: drop the oldest turns as one contiguous block.
//!
//! The retained conversation is always a valid conversation: the cut falls between turns (a tool
//! call and all of its results leave together or stay together, parallel calls included), the
//! tail starts with a clean user message, the newest user message is never dropped, and
//! system-role messages stay in their original order. When no such cut fits the budget the
//! caller gets [`CompressionError::BudgetExhausted`] instead of an invalid tail.

use crate::estimate::estimate_request_tokens;
use crate::groups::{
    fingerprint_messages, layout, removed_count, splice_in_place, verify_cut, Kind,
};
use crate::metrics::CompressionMetrics;
use crate::CompressionError;
use vkdg_operations::ConversationRequest;

/// Truncation policy: remove oldest messages until estimated token count <= `max_tokens`.
/// System messages are preserved. Oldest non-system turns are dropped first.
pub struct TruncatePolicy {
    pub max_tokens: u32,
}

pub struct TruncateResult {
    pub request: ConversationRequest,
    pub metrics: CompressionMetrics,
}

/// `Compressor` impl wrapping the truncation strategy.
pub struct TruncateCompressor {
    pub max_tokens: u32,
}

impl crate::Compressor for TruncateCompressor {
    fn name(&self) -> &'static str {
        "truncate"
    }

    fn estimate_tokens(&self, req: &ConversationRequest) -> u32 {
        estimate_request_tokens(req)
    }

    fn compress(
        &self,
        req: ConversationRequest,
        budget: u32,
    ) -> Result<(ConversationRequest, crate::CompressionMetrics), crate::CompressionError> {
        apply(req, self.max_tokens, budget)
    }
}

/// What [`plan_truncation`] may remove.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TruncateOptions {
    /// The request (messages, system prompt and tools, estimated) must fit in this many tokens.
    pub max_tokens: u32,
    /// Fewest trailing turns that must stay. Values below 1 count as 1.
    pub keep_recent_turns: usize,
    /// Leading messages that stay byte-identical (rounded up to a turn boundary).
    pub protected_prefix: usize,
}

impl TruncateOptions {
    /// Keep at least the newest turn, protect nothing.
    pub const fn new(max_tokens: u32) -> Self {
        Self {
            max_tokens,
            keep_recent_turns: 1,
            protected_prefix: 0,
        }
    }
}

/// A truncation decided by [`plan_truncation`]: `messages[start..end)` leave (system-role
/// messages inside the span stay). The plan can be stored and replayed with
/// [`apply_truncation`] against a later, longer version of the same conversation.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TruncationPlan {
    pub start: usize,
    pub end: usize,
    /// Messages actually removed (system messages inside the span are not counted).
    pub removed_messages: usize,
    /// SHA-256 (hex) of `messages[start..end)`; `cache_control` markers are ignored.
    pub fingerprint: String,
    pub tokens_before: u32,
    pub tokens_after: u32,
}

fn starts_user_turn(kind: Kind) -> bool {
    kind == Kind::User
}

/// Chooses the smallest cut that makes the request fit.
///
/// `Ok(None)`: it already fits. `Err(BudgetExhausted)`: even the largest legal cut (newest user
/// turn and what follows it, plus the pinned parts) is over `max_tokens`; `required` is the size
/// of that smallest legal result.
pub fn plan_truncation(
    req: &ConversationRequest,
    options: &TruncateOptions,
) -> Result<Option<TruncationPlan>, CompressionError> {
    let legal = layout(
        req,
        options.protected_prefix,
        options.keep_recent_turns.max(1),
        starts_user_turn,
    );
    if legal.tokens_before <= options.max_tokens {
        return Ok(None);
    }
    let Some(chosen) = legal
        .candidates
        .iter()
        .find(|candidate| candidate.tokens_after <= options.max_tokens)
    else {
        return Err(CompressionError::BudgetExhausted {
            required: legal
                .candidates
                .last()
                .map_or(legal.tokens_before, |candidate| candidate.tokens_after),
            available: options.max_tokens,
        });
    };
    Ok(Some(TruncationPlan {
        start: legal.start,
        end: chosen.end,
        removed_messages: removed_count(&req.messages, legal.start, chosen.end),
        fingerprint: fingerprint_messages(&req.messages[legal.start..chosen.end]),
        tokens_before: legal.tokens_before,
        tokens_after: chosen.tokens_after,
    }))
}

/// Removes the planned span from `req` in place, without cloning the conversation.
///
/// `Err(PlanMismatch)` when the request no longer matches the plan (the span changed, an end is
/// not on a turn boundary, or the tail would not start with a user message). The whole check runs
/// before the first change, so a refused plan leaves `req` exactly as it was.
pub fn apply_truncation_in_place(
    req: &mut ConversationRequest,
    plan: &TruncationPlan,
) -> Result<(), CompressionError> {
    if !verify_cut(
        &req.messages,
        plan.start,
        plan.end,
        &plan.fingerprint,
        starts_user_turn,
    ) {
        return Err(CompressionError::PlanMismatch);
    }
    splice_in_place(&mut req.messages, plan.start, plan.end, None);
    Ok(())
}

/// [`apply_truncation_in_place`] for a request the caller hands over.
pub fn apply_truncation(
    mut req: ConversationRequest,
    plan: &TruncationPlan,
) -> Result<ConversationRequest, CompressionError> {
    apply_truncation_in_place(&mut req, plan)?;
    Ok(req)
}

/// Apply truncation to a request: plan with [`TruncateOptions::new`] and splice.
///
/// Token estimates come from [`estimate_request_tokens`] (messages, system prompt and tools).
pub fn apply(
    req: ConversationRequest,
    max_tokens: u32,
    _budget: u32,
) -> Result<(ConversationRequest, CompressionMetrics), CompressionError> {
    let original_count = req.messages.len();
    let Some(plan) = plan_truncation(&req, &TruncateOptions::new(max_tokens))? else {
        return Ok((
            req,
            CompressionMetrics {
                original_message_count: original_count,
                compressed_message_count: original_count,
                estimated_tokens_removed: 0,
                strategy: "truncate".into(),
                lossless: true,
            },
        ));
    };
    let truncated = apply_truncation(req, &plan)?;
    let compressed_count = truncated.messages.len();
    Ok((
        truncated,
        CompressionMetrics {
            original_message_count: original_count,
            compressed_message_count: compressed_count,
            estimated_tokens_removed: plan.tokens_before.saturating_sub(plan.tokens_after),
            strategy: "truncate".into(),
            lossless: false,
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::{
        assert_well_formed, assistant, request, shape, system, text, tool_call, tool_result,
        tool_results, user,
    };
    use crate::{apply as policy_apply, CompressionStrategy, Compressor};
    use vkdg_operations::{ContentBlock, ImageData, Message, MessageContent, Role};

    fn big(chars: usize) -> String {
        "x".repeat(chars)
    }

    fn image_message(caption: &str) -> Message {
        Message {
            role: Role::User,
            content: MessageContent::Blocks(vec![
                ContentBlock::Image {
                    media_type: "image/png".into(),
                    data: ImageData::Base64 {
                        data: "AAAA".into(),
                    },
                    cache_control: None,
                },
                ContentBlock::Text {
                    text: caption.into(),
                    cache_control: None,
                },
            ]),
        }
    }

    #[test]
    fn truncate_noop_when_under_budget() {
        // Defeat: truncating even when not needed.
        let messages: Vec<Message> = (0..10).map(|i| user(&format!("msg {i}"))).collect();
        let (out, metrics) = apply(request(messages), 10_000, 10_000).unwrap();
        assert!(metrics.lossless, "should be lossless when under budget");
        assert_eq!(metrics.compressed_message_count, 10);
        assert_eq!(out.messages.len(), 10);
    }

    #[test]
    fn truncate_removes_oldest_first() {
        // Three ~104-token messages, budget 110: only the newest fits.
        // Defeat: removing newest messages instead of oldest.
        let messages = vec![
            user(&"A".repeat(400)),
            assistant(&"B".repeat(400)),
            user(&"C".repeat(400)),
        ];
        let (out, metrics) = apply(request(messages), 110, 110).unwrap();
        assert!(!metrics.lossless);
        assert_eq!(out.messages.len(), 1, "only newest should remain");
        match &out.messages[0].content {
            MessageContent::Text(s) => assert!(s.starts_with('C'), "newest (C) should be kept"),
            MessageContent::Blocks(_) => panic!("unexpected content type"),
        }
    }

    #[test]
    fn truncate_metrics_count_correct() {
        // 5 messages of 104 tokens; budget 220 fits the 2 newest.
        let messages: Vec<Message> = (0..5).map(|_| user(&"X".repeat(400))).collect();
        let (_out, metrics) = apply(request(messages), 220, 220).unwrap();
        assert_eq!(metrics.original_message_count, 5);
        assert_eq!(metrics.compressed_message_count, 2);
        assert!(!metrics.lossless);
        assert!(metrics.estimated_tokens_removed > 0);
    }

    #[test]
    fn system_messages_stay_in_original_order() {
        // [U1, S, A1, U2]: the system message sits inside the removed span and must survive.
        let messages = vec![user("q1"), system("mid"), assistant("a1"), user("q2")];
        let (out, _) = apply(request(messages), 12, 12).unwrap();
        assert_eq!(shape(&out.messages), ["S:mid", "U:q2"]);

        let messages = vec![
            system("sys"),
            user(&big(400)),
            assistant(&big(400)),
            user("q"),
        ];
        let (out, _) = apply(request(messages), 20, 20).unwrap();
        assert_eq!(shape(&out.messages), ["S:sys", "U:q"]);
    }

    #[test]
    fn unfit_budget_is_an_error_not_an_invalid_tail() {
        // Even system + newest user turn (509 tokens) cannot fit 5.
        let mut messages = vec![system("SSSS")];
        messages.extend((0..5).map(|i| user(&"U".repeat(400 * (i + 1)))));
        let err = apply(request(messages), 5, 5).unwrap_err();
        assert_eq!(
            err,
            CompressionError::BudgetExhausted {
                required: 509,
                available: 5
            }
        );
    }

    #[test]
    fn newest_user_turn_is_never_dropped_to_fit() {
        let messages = vec![user("q1"), assistant("a1"), user(&big(4_000))];
        let err = apply(request(messages), 500, 500).unwrap_err();
        assert_eq!(
            err,
            CompressionError::BudgetExhausted {
                required: 1_004,
                available: 500
            }
        );
    }

    #[test]
    fn tool_exchange_leaves_as_one_block() {
        let messages = vec![
            user("q1"),
            tool_call(&[("a", "read")]),
            tool_results(&[("a", &big(4_000))]),
            assistant("done"),
            user("q2"),
        ];
        let (out, _) = apply(request(messages), 200, 200).unwrap();
        assert_eq!(shape(&out.messages), ["U:q2"]);
        assert_well_formed(&out.messages);
    }

    #[test]
    fn parallel_openai_style_calls_stay_complete() {
        let messages = vec![
            user("q1"),
            tool_call(&[("a", "read"), ("b", "grep")]),
            tool_result("a", &big(400)),
            tool_result("b", &big(400)),
            assistant("done"),
            user("q2"),
            tool_call(&[("c", "read")]),
            tool_result("c", &big(400)),
            assistant("done2"),
            user("q3"),
        ];
        let (out, _) = apply(request(messages.clone()), 130, 130).unwrap();
        assert_eq!(
            shape(&out.messages),
            ["U:q2", "A:use(c)", "T:res(c)", "A:done2", "U:q3"]
        );
        assert_well_formed(&out.messages);

        let (out, _) = apply(request(messages), 120, 120).unwrap();
        assert_eq!(shape(&out.messages), ["U:q3"]);
    }

    #[test]
    fn parallel_anthropic_style_calls_stay_complete() {
        let messages = vec![
            user("q1"),
            tool_call(&[("a", "read"), ("b", "grep")]),
            tool_results(&[("a", &big(400)), ("b", &big(400))]),
            assistant("done"),
            user("q2"),
        ];
        let (out, _) = apply(request(messages.clone()), 50, 50).unwrap();
        assert_eq!(shape(&out.messages), ["U:q2"]);
        // Enough room for everything: untouched.
        let (out, metrics) = apply(request(messages), 10_000, 10_000).unwrap();
        assert!(metrics.lossless);
        assert_eq!(out.messages.len(), 5);
    }

    #[test]
    fn thinking_and_tool_use_leave_together() {
        let thinking_call = Message {
            role: Role::Assistant,
            content: MessageContent::Blocks(vec![
                ContentBlock::Thinking {
                    thinking: "hmm".into(),
                    signature: Some("sig".into()),
                },
                ContentBlock::ToolUse {
                    id: "a".into(),
                    name: "read".into(),
                    input: serde_json::json!({}),
                    cache_control: None,
                },
            ]),
        };
        let messages = vec![
            user("q1"),
            thinking_call,
            tool_results(&[("a", &big(2_000))]),
            assistant("done"),
            user("q2"),
        ];
        let (out, _) = apply(request(messages), 50, 50).unwrap();
        assert_eq!(shape(&out.messages), ["U:q2"]);
        assert_well_formed(&out.messages);
    }

    #[test]
    fn removal_is_one_contiguous_prefix_never_a_hole() {
        // The old algorithm kept small late messages around a dropped big one.
        let messages = vec![
            user("q1"),
            assistant(&big(4_000)),
            user("q2"),
            assistant("a2"),
            user("q3"),
        ];
        let (out, _) = apply(request(messages), 30, 30).unwrap();
        assert_eq!(shape(&out.messages), ["U:q2", "A:a2", "U:q3"]);
    }

    #[test]
    fn images_count_toward_the_budget() {
        let messages = vec![image_message("look"), assistant("ok"), user("next")];
        let (out, _) = apply(request(messages), 500, 500).unwrap();
        assert_eq!(shape(&out.messages), ["U:next"]);

        let messages = vec![user("q1"), assistant("a1"), image_message("see")];
        let err = apply(request(messages), 500, 500).unwrap_err();
        assert!(matches!(
            err,
            CompressionError::BudgetExhausted {
                required: 1_005,
                available: 500
            }
        ));
    }

    #[test]
    fn system_prompt_and_tools_are_a_fixed_cost() {
        let mut req = request(vec![user("q1"), assistant("a1"), user("q2")]);
        req.system = Some(big(400));
        assert!(plan_truncation(&req, &TruncateOptions::new(115))
            .unwrap()
            .is_none());
        let plan = plan_truncation(&req, &TruncateOptions::new(110))
            .unwrap()
            .unwrap();
        assert_eq!((plan.start, plan.end), (0, 2));
        assert_eq!((plan.tokens_before, plan.tokens_after), (115, 105));
        assert_eq!(
            plan_truncation(&req, &TruncateOptions::new(104)).unwrap_err(),
            CompressionError::BudgetExhausted {
                required: 105,
                available: 104
            }
        );
    }

    #[test]
    fn keep_recent_turns_is_a_floor_for_the_tail() {
        let messages: Vec<Message> = (1..=3)
            .flat_map(|i| [user(&format!("q{i}")), assistant(&format!("a{i}"))])
            .collect();
        let mut options = TruncateOptions::new(12);
        let plan = plan_truncation(&request(messages.clone()), &options)
            .unwrap()
            .unwrap();
        assert_eq!((plan.start, plan.end), (0, 4));

        options.keep_recent_turns = 4;
        let err = plan_truncation(&request(messages), &options).unwrap_err();
        assert_eq!(
            err,
            CompressionError::BudgetExhausted {
                required: 20,
                available: 12
            }
        );
    }

    #[test]
    fn protected_prefix_stays_and_removal_starts_after_it() {
        let messages = vec![
            user("task"),
            assistant("ack"),
            user("q1"),
            assistant("a1"),
            user("q2"),
            assistant("a2"),
            user("q3"),
        ];
        let options = TruncateOptions {
            max_tokens: 20,
            keep_recent_turns: 1,
            protected_prefix: 2,
        };
        let plan = plan_truncation(&request(messages.clone()), &options)
            .unwrap()
            .unwrap();
        assert_eq!((plan.start, plan.end, plan.removed_messages), (2, 6, 4));
        let out = apply_truncation(request(messages), &plan).unwrap();
        assert_eq!(shape(&out.messages), ["U:task", "A:ack", "U:q3"]);
    }

    #[test]
    fn plan_replays_on_a_longer_conversation_and_rejects_edited_history() {
        let messages = vec![
            user("q1"),
            assistant("a1"),
            user("q2"),
            assistant("a2"),
            user("q3"),
        ];
        let plan = plan_truncation(&request(messages.clone()), &TruncateOptions::new(10))
            .unwrap()
            .unwrap();
        assert_eq!((plan.start, plan.end), (0, 4));

        let mut grown = messages.clone();
        grown.extend([assistant("a3"), user("q4")]);
        let out = apply_truncation(request(grown), &plan).unwrap();
        assert_eq!(shape(&out.messages), ["U:q3", "A:a3", "U:q4"]);

        let mut edited = messages;
        edited[1] = assistant("a1 edited");
        assert_eq!(
            apply_truncation(request(edited), &plan).unwrap_err(),
            CompressionError::PlanMismatch
        );
    }

    #[test]
    fn plan_ending_on_an_assistant_turn_is_rejected() {
        let messages = vec![
            user("q1"),
            assistant("a1"),
            user("q2"),
            assistant("a2"),
            user("q3"),
        ];
        let mut plan = plan_truncation(&request(messages.clone()), &TruncateOptions::new(10))
            .unwrap()
            .unwrap();
        plan.end = 3;
        plan.fingerprint = crate::groups::fingerprint_messages(&messages[plan.start..plan.end]);
        assert_eq!(
            apply_truncation(request(messages), &plan).unwrap_err(),
            CompressionError::PlanMismatch
        );
    }

    #[test]
    fn compressor_trait_matches_the_free_function() {
        let c = TruncateCompressor { max_tokens: 110 };
        let req = request(vec![
            user(&"A".repeat(400)),
            assistant(&"B".repeat(400)),
            user(&"C".repeat(400)),
        ]);
        assert_eq!(c.estimate_tokens(&req), 312);
        let (out, metrics) = c.compress(req, 0).unwrap();
        assert_eq!(out.messages.len(), 1);
        assert_eq!(metrics.strategy, "truncate");
    }

    #[test]
    fn strategy_enum_dispatches_to_truncation() {
        let req = request(vec![text(Role::User, "hello")]);
        let (out, metrics) = policy_apply(
            &CompressionStrategy::Truncate { max_tokens: 1_000 },
            req,
            1_000,
        )
        .unwrap();
        assert_eq!(out.messages.len(), 1);
        assert!(metrics.lossless);
    }

    #[test]
    fn in_place_matches_by_value_and_a_refused_plan_leaves_the_request_untouched() {
        let messages = vec![
            user("q1"),
            system("pinned"),
            tool_call(&[("a", "read")]),
            tool_results(&[("a", "x")]),
            user("q2"),
            assistant("a2"),
            user("q3"),
        ];
        let plan = plan_truncation(&request(messages.clone()), &TruncateOptions::new(21))
            .unwrap()
            .unwrap();
        let by_value = apply_truncation(request(messages.clone()), &plan).unwrap();
        let mut in_place = request(messages.clone());
        apply_truncation_in_place(&mut in_place, &plan).unwrap();
        assert_eq!(
            serde_json::to_string(&in_place.messages).unwrap(),
            serde_json::to_string(&by_value.messages).unwrap()
        );
        assert_eq!(
            shape(&in_place.messages),
            ["S:pinned", "U:q2", "A:a2", "U:q3"]
        );

        // Every kind of mismatch is detected before anything moves.
        let before = serde_json::to_string(&messages).unwrap();
        let mut edited = messages.clone();
        edited[0] = user("q1 edited");
        let short = request(messages[..3].to_vec());
        let mut moved_end = plan.clone();
        moved_end.end = 3;
        for (mut req, bad_plan) in [
            (request(edited), plan.clone()),
            (short, plan.clone()),
            (request(messages.clone()), moved_end),
        ] {
            let snapshot = serde_json::to_string(&req.messages).unwrap();
            assert_eq!(
                apply_truncation_in_place(&mut req, &bad_plan).unwrap_err(),
                CompressionError::PlanMismatch
            );
            assert_eq!(serde_json::to_string(&req.messages).unwrap(), snapshot);
        }
        assert_eq!(serde_json::to_string(&messages).unwrap(), before);
    }
}
