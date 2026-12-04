//! Prefix-stable tool-output compression with bounded, scoped memory.
//!
//! Only the new tool-result tail is transformed. On later turns the identical
//! transformed bytes are restored into old results, rather than changing a
//! prefix the provider already processed. No user/system/assistant text is edited.

use std::collections::HashMap;
use std::io::{self, Write};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use sha2::{Digest, Sha256};
use vkdg_core::efficiency::{
    CompactionConfig, CompactionStrategy, CompressionConfig, CompressionOutcome,
};
use vkdg_core::RequestEnvelope;
use vkdg_operations::{ContentBlock, ConversationRequest, MessageContent, Role};
use vkdg_policy_compress::{
    apply_truncation_in_place, estimate_request_tokens, plan_truncation, protected_prefix_boundary,
    CompressionError, RtkCompressor, TruncateOptions, TruncationPlan,
};

#[derive(Clone)]
enum MemoValue {
    Tool(Arc<String>),
    Truncations(Arc<Vec<TruncationPlan>>),
}

impl MemoValue {
    fn bytes(&self) -> usize {
        match self {
            Self::Tool(text) => text.len(),
            Self::Truncations(plans) => plans
                .iter()
                .map(|plan| std::mem::size_of::<TruncationPlan>() + plan.fingerprint.len())
                .sum(),
        }
    }
}

struct MemoEntry {
    value: MemoValue,
    touched: Instant,
}

#[derive(Default)]
struct Memory {
    entries: HashMap<[u8; 32], MemoEntry>,
    bytes: usize,
}

impl Memory {
    fn remove(&mut self, key: &[u8; 32]) {
        if let Some(old) = self.entries.remove(key) {
            self.bytes = self.bytes.saturating_sub(old.value.bytes() + 32);
        }
    }

    fn value(&mut self, key: &[u8; 32], now: Instant, ttl: Duration) -> Option<MemoValue> {
        let entry = self.entries.get_mut(key)?;
        if now.saturating_duration_since(entry.touched) > ttl {
            self.remove(key);
            return None;
        }
        entry.touched = now;
        Some(entry.value.clone())
    }

    fn get(&mut self, key: &[u8; 32], now: Instant, ttl: Duration) -> Option<Arc<String>> {
        match self.value(key, now, ttl)? {
            MemoValue::Tool(text) => Some(text),
            MemoValue::Truncations(_) => None,
        }
    }

    fn insert(
        &mut self,
        key: [u8; 32],
        replacement: Arc<String>,
        config: &CompressionConfig,
        now: Instant,
    ) {
        self.insert_value(key, MemoValue::Tool(replacement), config, now);
    }

    fn insert_value(
        &mut self,
        key: [u8; 32],
        value: MemoValue,
        config: &CompressionConfig,
        now: Instant,
    ) {
        let size = value.bytes() + 32;
        if size > config.max_state_bytes {
            return;
        }
        self.remove(&key);
        while self.entries.len() >= config.max_state_entries
            || self.bytes.saturating_add(size) > config.max_state_bytes
        {
            let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.touched)
                .map(|(key, _)| *key)
            else {
                break;
            };
            self.remove(&oldest);
        }
        self.bytes += size;
        self.entries.insert(
            key,
            MemoEntry {
                value,
                touched: now,
            },
        );
    }
}

/// Per-policy state. A snapshot retains this instance for its in-flight requests.
pub struct CompressionRuntime {
    config: CompressionConfig,
    compressor: RtkCompressor,
    memory: Mutex<Memory>,
}

impl CompressionRuntime {
    pub fn new(config: &CompressionConfig) -> Self {
        Self {
            config: config.clone(),
            compressor: RtkCompressor::with_min_chars(config.min_chars),
            memory: Mutex::new(Memory::default()),
        }
    }

    /// Reuse only bytes derived from this tenant, key, session, tool id and exact
    /// original content. A no-retention request never enters or reads the memo.
    pub fn compress(
        &self,
        request: &mut ConversationRequest,
        envelope: &RequestEnvelope,
    ) -> Option<CompressionOutcome> {
        if !self.config.enabled {
            return None;
        }
        let started = Instant::now();
        let scoped = !envelope.content_storage_bypass && envelope.session_key.is_some();
        // Without retained state, use the same pure per-result transformation
        // on every turn. This is deterministic and retains no private content.
        let live_from = if scoped {
            request
                .messages
                .iter()
                .rposition(|m| matches!(m.role, Role::Assistant))
                .map_or(0, |i| i + 1)
        } else {
            0
        };
        let ttl = Duration::from_secs(self.config.state_ttl_secs);
        let mut changes: Vec<(usize, usize, Arc<String>)> = Vec::new();
        for (message_index, message) in request.messages.iter().enumerate() {
            if matches!(message.role, Role::System | Role::Assistant) {
                continue;
            }
            let MessageContent::Blocks(blocks) = &message.content else {
                continue;
            };
            for (block_index, block) in blocks.iter().enumerate() {
                let ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    images,
                    is_error,
                    cache_control,
                } = block
                else {
                    continue;
                };
                if *is_error || !images.is_empty() || content.len() < self.config.min_chars {
                    continue;
                }
                let key = scoped.then(|| memo_key(envelope, tool_use_id, content));
                let cached = key
                    .as_ref()
                    .and_then(|key| self.memory.lock().get(key, started, ttl));
                if let Some(replacement) = cached {
                    changes.push((message_index, block_index, replacement));
                    continue;
                }
                // An explicit cache breakpoint is a client instruction. It is
                // never rewritten for a first-time compression win.
                if message_index < live_from || cache_control.is_some() {
                    continue;
                }
                let Some(compressed) = self.compressor.compress_tool_result(content, false) else {
                    continue;
                };
                let replacement = Arc::new(compressed);
                if let Some(key) = key {
                    self.memory
                        .lock()
                        .insert(key, Arc::clone(&replacement), &self.config, started);
                }
                changes.push((message_index, block_index, replacement));
            }
        }
        if changes.is_empty() {
            return None;
        }
        let bytes_before = canonical_bytes(request);
        let tokens_before = estimate_request_tokens(request);
        for (message_index, block_index, replacement) in changes {
            if let MessageContent::Blocks(blocks) = &mut request.messages[message_index].content {
                if let ContentBlock::ToolResult { content, .. } = &mut blocks[block_index] {
                    // Every replacement is shorter than the exact original in
                    // the key, so the input allocation can be reused.
                    content.clear();
                    content.push_str(&replacement);
                }
            }
        }
        Some(CompressionOutcome {
            strategy: "rtk".into(),
            input_bytes_before: bytes_before,
            input_bytes_after: canonical_bytes(request),
            estimated_tokens_before: tokens_before,
            estimated_tokens_after: estimate_request_tokens(request),
            messages_before: request.messages.len(),
            messages_after: request.messages.len(),
            lossless: false,
            elapsed_us: u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX),
        })
    }

    /// Replay the prior truncation before checking the trigger. This hysteresis
    /// avoids discarding more history on every turn just to stay at the target.
    /// Memo entries contain hashes/ranges only and share the tool-output budget.
    pub fn truncate(
        &self,
        request: &mut ConversationRequest,
        envelope: &RequestEnvelope,
        config: &CompactionConfig,
    ) -> Result<Option<CompressionOutcome>, CompressionError> {
        if !config.enabled || config.strategy != CompactionStrategy::Truncate {
            return Ok(None);
        }
        let started = Instant::now();
        let key = (!envelope.content_storage_bypass && envelope.session_key.is_some()).then(|| {
            memo_key(
                envelope,
                "truncate-policy",
                &format!(
                    "{}:{}:{}",
                    config.trigger_tokens, config.target_tokens, config.keep_recent_turns
                ),
            )
        });
        let memo = key.as_ref().and_then(|key| {
            // Bind first so the lock is released before the match.
            let found = self.memory.lock().value(
                key,
                started,
                Duration::from_secs(self.config.state_ttl_secs),
            );
            match found {
                Some(MemoValue::Truncations(plans)) if plans.len() < 16 => Some(plans),
                _ => None,
            }
        });
        let tokens_before = estimate_request_tokens(request);
        if memo.is_none() && tokens_before < config.trigger_tokens {
            return Ok(None);
        }
        let bytes_before = canonical_bytes(request);
        let messages_before = request.messages.len();
        let old_plans = memo.as_ref().map_or(&[][..], |plans| plans.as_slice());
        let mut plans = std::borrow::Cow::Borrowed(old_plans);
        let mut changed_memo = false;
        for (applied, plan) in old_plans.iter().enumerate() {
            if apply_truncation_in_place(request, plan).is_err() {
                plans.to_mut().truncate(applied);
                changed_memo = true;
                break;
            }
        }
        if estimate_request_tokens(request) >= config.trigger_tokens {
            // Respect explicit client breakpoints; atomic planning rounds this
            // up instead of cutting a tool call/result group in half.
            let requested_prefix = request
                .messages
                .iter()
                .rposition(|message| match &message.content {
                    MessageContent::Blocks(blocks) => blocks.iter().any(|block| match block {
                        ContentBlock::Text { cache_control, .. }
                        | ContentBlock::Image { cache_control, .. }
                        | ContentBlock::ToolUse { cache_control, .. }
                        | ContentBlock::ToolResult { cache_control, .. } => cache_control.is_some(),
                        _ => false,
                    }),
                    MessageContent::Text(_) => false,
                })
                .map_or(0, |index| index + 1);
            let options = TruncateOptions {
                max_tokens: config.target_tokens,
                keep_recent_turns: config.keep_recent_turns,
                protected_prefix: protected_prefix_boundary(&request.messages, requested_prefix),
            };
            match plan_truncation(request, &options) {
                Ok(Some(plan)) => {
                    apply_truncation_in_place(request, &plan)?;
                    plans.to_mut().push(plan);
                    changed_memo = true;
                }
                Ok(None)
                | Err(CompressionError::BudgetExhausted { .. } | CompressionError::NotApplicable) =>
                    {}
                Err(error) => return Err(error),
            }
        }
        if let Some(key) = key {
            if changed_memo {
                if plans.is_empty() {
                    self.memory.lock().remove(&key);
                } else {
                    self.memory.lock().insert_value(
                        key,
                        MemoValue::Truncations(Arc::new(plans.into_owned())),
                        &self.config,
                        started,
                    );
                }
            }
        }
        if request.messages.len() == messages_before {
            return Ok(None);
        }
        Ok(Some(CompressionOutcome {
            strategy: "truncate".into(),
            input_bytes_before: bytes_before,
            input_bytes_after: canonical_bytes(request),
            estimated_tokens_before: tokens_before,
            estimated_tokens_after: estimate_request_tokens(request),
            messages_before,
            messages_after: request.messages.len(),
            lossless: false,
            elapsed_us: u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX),
        }))
    }
}

fn memo_key(envelope: &RequestEnvelope, tool: &str, content: &str) -> [u8; 32] {
    let mut hash = Sha256::new();
    for part in [
        envelope.tenant_id.0.as_str(),
        envelope.client_id.0.as_str(),
        envelope
            .session_key
            .as_ref()
            .map_or("", |key| key.0.as_str()),
        tool,
        content,
    ] {
        hash.update((part.len() as u64).to_le_bytes());
        hash.update(part.as_bytes());
    }
    hash.finalize().into()
}

/// Canonical JSON size without allocating/copying a serialized request. This
/// measures the canonical operation, not provider-specific framing on the wire.
pub(crate) fn canonical_bytes(request: &ConversationRequest) -> u64 {
    struct Counter(u64);
    impl Write for Counter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0 += bytes.len() as u64;
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut counter = Counter(0);
    // ConversationRequest contains only JSON-serializable values and this
    // writer cannot fail; no external map-key serializer or I/O is involved.
    serde_json::to_writer(&mut counter, request)
        .expect("canonical conversation serialization into a counting writer");
    counter.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use vkdg_core::{ApiType, ClientId, RequestId, SessionKey, TenantId};
    use vkdg_operations::Message;

    fn envelope(tenant: &str) -> RequestEnvelope {
        RequestEnvelope {
            request_id: RequestId::new(),
            client_id: ClientId("client".into()),
            tenant_id: TenantId(tenant.into()),
            session_key: Some(SessionKey("opaque".into())),
            api_type: ApiType::AnthropicMessages,
            model_requested: "model".into(),
            deadline: None,
            mode_pack_override: None,
            compression_override: None,
            cache_bypass: false,
            content_storage_bypass: false,
            include_think_tags: false,
            client_ip: None,
        }
    }

    fn result(content: &str) -> Message {
        Message {
            role: Role::User,
            content: MessageContent::Blocks(vec![ContentBlock::ToolResult {
                tool_use_id: "t1".into(),
                content: content.into(),
                images: vec![],
                is_error: false,
                cache_control: None,
            }]),
        }
    }

    fn text(request: &ConversationRequest, index: usize) -> &str {
        let MessageContent::Blocks(blocks) = &request.messages[index].content else {
            panic!("tool blocks")
        };
        let ContentBlock::ToolResult { content, .. } = &blocks[0] else {
            panic!("tool result")
        };
        content
    }

    // Refutes memo state shared across tenants or growing past its byte/key budgets.
    #[test]
    fn memo_is_scoped_bounded_and_expires_without_sleeping() {
        let config = CompressionConfig {
            max_state_entries: 1,
            max_state_bytes: 100,
            ..CompressionConfig::default()
        };
        let now = Instant::now();
        let mut memory = Memory::default();
        let a = memo_key(&envelope("a"), "tool", "private");
        let b = memo_key(&envelope("b"), "tool", "private");
        assert_ne!(a, b);
        memory.insert(a, Arc::new("compressed".into()), &config, now);
        assert!(memory.get(&b, now, Duration::from_secs(1)).is_none());
        memory.insert(b, Arc::new("replacement".into()), &config, now);
        assert_eq!(memory.entries.len(), 1);
        assert!(memory.get(&a, now, Duration::from_secs(1)).is_none());
        assert!(memory
            .get(&b, now + Duration::from_secs(2), Duration::from_secs(1))
            .is_none());
        assert_eq!(memory.bytes, 0);
    }

    // Refutes re-compressing old history differently on later turns and overwriting
    // an already-sent prefix. The memo is exercised independently of filter packs.
    #[test]
    fn an_old_transformation_is_replayed_but_unseen_old_history_is_untouched() {
        let config = CompressionConfig {
            enabled: true,
            ..CompressionConfig::default()
        };
        let runtime = CompressionRuntime::new(&config);
        let env = envelope("tenant");
        let old = "old output\n".repeat(100);
        let unseen = "unseen old output\n".repeat(100);
        let replacement = Arc::new("[rtk: bytes removed]\nsummary".to_owned());
        runtime.memory.lock().insert(
            memo_key(&env, "t1", &old),
            Arc::clone(&replacement),
            &config,
            Instant::now(),
        );
        let mut request = ConversationRequest {
            messages: vec![
                result(&old),
                result(&unseen),
                Message {
                    role: Role::Assistant,
                    content: MessageContent::Text("next turn".into()),
                },
            ],
            ..Default::default()
        };
        let report = runtime.compress(&mut request, &env).unwrap();
        assert_eq!(text(&request, 0), replacement.as_str());
        assert_eq!(text(&request, 1), unseen);
        assert!(report.input_bytes_after < report.input_bytes_before);
        assert_eq!(report.messages_before, report.messages_after);
    }

    // Refutes no-retention requests reading private retained context.
    #[test]
    fn bypass_never_reads_or_writes_prefix_memory() {
        let config = CompressionConfig {
            enabled: true,
            ..CompressionConfig::default()
        };
        let runtime = CompressionRuntime::new(&config);
        let mut env = envelope("tenant");
        let original = "old output\n".repeat(100);
        runtime.memory.lock().insert(
            memo_key(&env, "t1", &original),
            Arc::new("secret memo".into()),
            &config,
            Instant::now(),
        );
        env.content_storage_bypass = true;
        let mut request = ConversationRequest {
            messages: vec![result(&original)],
            ..Default::default()
        };
        runtime.compress(&mut request, &env);
        assert_ne!(text(&request, 0), "secret memo");
        let mut memory = runtime.memory.lock();
        assert_eq!(memory.entries.len(), 1);
        assert_eq!(
            memory
                .get(
                    &memo_key(&env, "t1", &original),
                    Instant::now(),
                    Duration::from_secs(3600)
                )
                .unwrap()
                .as_str(),
            "secret memo"
        );
    }

    // Refutes truncating back to the target on every turn, destroying a warm
    // prefix even while the replayed history is below the next trigger.
    #[test]
    fn truncation_replays_the_same_prefix_until_the_trigger_is_reached_again() {
        let runtime = CompressionRuntime::new(&CompressionConfig::default());
        let env = envelope("tenant");
        let config = CompactionConfig {
            enabled: true,
            trigger_tokens: 300,
            target_tokens: 200,
            keep_recent_turns: 1,
            ..Default::default()
        };
        let mut original = ConversationRequest {
            messages: (0..13)
                .map(|index| Message {
                    role: if index % 2 == 0 {
                        Role::User
                    } else {
                        Role::Assistant
                    },
                    content: MessageContent::Text(format!("{index}:{}", "a".repeat(120))),
                })
                .collect(),
            ..Default::default()
        };
        let mut first = original.clone();
        let first_report = runtime
            .truncate(&mut first, &env, &config)
            .unwrap()
            .unwrap();
        assert!(first_report.estimated_tokens_after <= config.target_tokens);
        original.messages.push(Message {
            role: Role::User,
            content: MessageContent::Text("n".repeat(240)),
        });
        let mut next = original;
        let next_report = runtime.truncate(&mut next, &env, &config).unwrap().unwrap();
        assert!(next_report.estimated_tokens_after > config.target_tokens);
        assert!(next_report.estimated_tokens_after < config.trigger_tokens);
        assert_eq!(
            serde_json::to_value(&next.messages[..first.messages.len()]).unwrap(),
            serde_json::to_value(&first.messages).unwrap()
        );
        assert_eq!(next.messages.len(), first.messages.len() + 1);
    }
}
