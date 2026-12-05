//! Token counts gathered while decoding one upstream response.

use serde_json::Value;
use vkdg_operations::{ConversationEvent, UsageCount};

/// Counts reported so far. A later usage object only replaces the fields it
/// carries: Anthropic's `message_start` knows the input and `message_delta` may
/// report only the output, so the input must survive it.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct TokenCounts {
    pub(super) input: Option<u32>,
    pub(super) output: Option<u32>,
    pub(super) cache_read: Option<u32>,
    pub(super) cache_creation: Option<u32>,
    /// Parts of `cache_creation` by lifetime (Anthropic's `usage.cache_creation`).
    /// `None` = the provider did not split its writes, which is not a zero.
    pub(super) cache_creation_5m: Option<u32>,
    pub(super) cache_creation_1h: Option<u32>,
}

fn count_field(object: &Value, key: &str) -> Option<u32> {
    object
        .get(key)
        .and_then(Value::as_u64)
        .map(|n| u32::try_from(n).unwrap_or(u32::MAX))
}

/// Stores each count `object` carries under its key; false when it carries none.
fn take_counts<const N: usize>(object: &Value, fields: [(&mut Option<u32>, &str); N]) -> bool {
    let mut any = false;
    for (slot, key) in fields {
        if let Some(n) = count_field(object, key) {
            *slot = Some(n);
            any = true;
        }
    }
    any
}

impl TokenCounts {
    /// Merges the Anthropic `usage` object; false when it reported nothing.
    pub(super) fn merge_anthropic(&mut self, usage: &Value) -> bool {
        let totals = take_counts(
            usage,
            [
                (&mut self.input, "input_tokens"),
                (&mut self.output, "output_tokens"),
                (&mut self.cache_read, "cache_read_input_tokens"),
                // The `cache_creation` object (the lifetime split) is not the token count.
                (&mut self.cache_creation, "cache_creation_input_tokens"),
            ],
        );
        let split = self.merge_cache_creation(usage);
        totals || split
    }

    /// Merges the lifetime split of the cache writes, Anthropic's
    /// `usage.cache_creation`, which the gateway repeats in `OpenAI` usage; false
    /// when `usage` carries neither lifetime.
    fn merge_cache_creation(&mut self, usage: &Value) -> bool {
        let Some(split) = usage.get("cache_creation") else {
            return false;
        };
        take_counts(
            split,
            [
                (&mut self.cache_creation_5m, "ephemeral_5m_input_tokens"),
                (&mut self.cache_creation_1h, "ephemeral_1h_input_tokens"),
            ],
        )
    }

    /// Merges an `OpenAI` `usage` object into event semantics: `prompt_tokens`
    /// includes cached tokens, the event model's `input` does not.
    pub(super) fn merge_openai(&mut self, usage: &Value) -> bool {
        let prompt = count_field(usage, "prompt_tokens");
        let output = count_field(usage, "completion_tokens");
        let cached = usage
            .get("prompt_tokens_details")
            .and_then(|d| count_field(d, "cached_tokens"));
        let created = count_field(usage, "cache_creation_input_tokens");
        let split = self.merge_cache_creation(usage);
        if !split && prompt.is_none() && output.is_none() && cached.is_none() && created.is_none() {
            return false;
        }
        if let Some(prompt) = prompt {
            self.input = Some(prompt.saturating_sub(cached.unwrap_or(0)));
        }
        if let Some(output) = output {
            self.output = Some(output);
        }
        if let Some(cached) = cached {
            self.cache_read = Some(cached);
        }
        if let Some(created) = created {
            self.cache_creation = Some(created);
        }
        true
    }

    /// Responses input tokens include the cache, just like Chat prompt tokens.
    pub(super) fn merge_responses(&mut self, usage: &Value) -> bool {
        let input = count_field(usage, "input_tokens");
        let output = count_field(usage, "output_tokens");
        let cached = usage
            .get("input_tokens_details")
            .and_then(|details| count_field(details, "cached_tokens"));
        if input.is_none() && output.is_none() && cached.is_none() {
            return false;
        }
        if let Some(input) = input {
            self.input = Some(input.saturating_sub(cached.unwrap_or(0)));
        }
        if let Some(output) = output {
            self.output = Some(output);
        }
        if let Some(cached) = cached {
            self.cache_read = Some(cached);
        }
        true
    }

    pub(super) fn event(&self) -> ConversationEvent {
        let count = |n: Option<u32>| n.map_or(UsageCount::Unknown, UsageCount::Reported);
        ConversationEvent::Usage {
            input_tokens: count(self.input),
            output_tokens: count(self.output),
            cache_read_tokens: count(self.cache_read),
            cache_creation_tokens: count(self.cache_creation),
            cache_creation_5m_tokens: count(self.cache_creation_5m),
            cache_creation_1h_tokens: count(self.cache_creation_1h),
        }
    }
}
