//! Prefix-stable tool-output compression with bounded, scoped memory.
//!
//! Only the new tool-result tail is transformed. On later turns the identical
//! transformed bytes are restored into old results, rather than changing a
//! prefix the provider already processed. No user/system/assistant text is edited.
//!
//! Three things are decided for the tool results of a request, all from a shared borrow of the
//! request, and only then applied:
//!
//! - RTK shortens a new result and replays the remembered rewrite of an old one (the memo);
//! - with `dedupe_results`, a result byte-identical to an earlier one in the same request
//!   becomes a pointer to the first of them. The decision depends only on the messages before
//!   the result, so an old result keeps the same bytes on every later request without any memo;
//! - every result is counted into a content class, so an operator can see what the traffic is
//!   made of.
//!
//! In shadow mode (`shadow` while `enabled` is false) the same decisions are made and measured
//! but never applied: the request is sent as it came and nothing is written to the memo.

use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::io::{self, Write};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use sha2::{Digest, Sha256};
use vkdg_core::efficiency::{
    ClassBytes, CompactionConfig, CompactionStrategy, CompressionConfig, CompressionOutcome,
};
use vkdg_core::RequestEnvelope;
use vkdg_operations::{ContentBlock, ConversationRequest, MessageContent, Role};
use vkdg_policy_compress::{
    apply_truncation_in_place, classify_result, estimate_request_tokens, estimate_text_tokens,
    plan_truncation, protected_prefix_boundary, CompressionError, ResultClass, RtkCompressor,
    TruncateOptions, TruncationPlan,
};

/// What replaces a result that repeats an earlier one: this, the id of the first occurrence,
/// ` earlier in this conversation; <n> bytes omitted]`.
const POINTER_PREFIX: &str = "[vkdg: identical to the result of tool call ";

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

/// Whether a plan is applied to the request or only measured.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Apply,
    Measure,
}

/// One tool result to rewrite: where it is and what it becomes.
struct Change {
    message: usize,
    block: usize,
    replacement: Arc<String>,
}

/// Results of one content class: how many, and their text bytes before and after.
#[derive(Clone, Copy, Default)]
struct ClassTally {
    results: u32,
    before: u64,
    after: u64,
}

impl ClassTally {
    fn add(&mut self, before: usize, after: usize) {
        self.results = self.results.saturating_add(1);
        self.before = self.before.saturating_add(before as u64);
        self.after = self.after.saturating_add(after as u64);
    }
}

/// Size of the results that change, before and after, in the two units the outcome reports:
/// bytes of the canonical JSON request and estimated tokens.
#[derive(Default)]
struct Totals {
    json_before: u64,
    json_after: u64,
    tokens_before: u64,
    tokens_after: u64,
}

impl Totals {
    fn add(&mut self, before: &str, after: &str) {
        self.json_before = self
            .json_before
            .saturating_add(json_escaped_len(before) as u64);
        self.json_after = self
            .json_after
            .saturating_add(json_escaped_len(after) as u64);
        self.tokens_before = self
            .tokens_before
            .saturating_add(u64::from(estimate_text_tokens(before.len())));
        self.tokens_after = self
            .tokens_after
            .saturating_add(u64::from(estimate_text_tokens(after.len())));
    }
}

/// Everything decided for one request.
#[derive(Default)]
struct Plan {
    changes: Vec<Change>,
    classes: [ClassTally; ResultClass::COUNT],
    totals: Totals,
    /// Tool results looked at, changed or not.
    tool_results: u32,
    /// Results rewritten by RTK.
    rtk_results: u32,
    /// Results replaced by a pointer to an identical earlier one, and their text bytes.
    duplicate_results: u32,
    duplicate_bytes: u64,
}

impl Plan {
    /// `rtk`, `dedupe_results` or both; `rtk` for a measurement that found nothing to change.
    fn strategy(&self) -> &'static str {
        match (self.rtk_results > 0, self.duplicate_results > 0) {
            (true, true) => "rtk+dedupe_results",
            (false, true) => "dedupe_results",
            _ => "rtk",
        }
    }

    /// The classes that have results, in report order.
    fn by_class(&self) -> Vec<ClassBytes> {
        ResultClass::ALL
            .iter()
            .zip(&self.classes)
            .filter(|(_, tally)| tally.results > 0)
            .map(|(class, tally)| ClassBytes {
                class: class.as_str().to_owned(),
                results: tally.results,
                bytes_before: tally.before,
                bytes_after: tally.after,
            })
            .collect()
    }
}

/// A result that can be the target of a pointer: the first, so far, with this text.
struct Original<'a> {
    id: &'a str,
    content: &'a str,
}

/// A tool result as the planner sees it.
struct Site<'a> {
    message: usize,
    block: usize,
    id: &'a str,
    content: &'a str,
    /// The client put a prompt-cache breakpoint on it: never rewritten, though it can be the
    /// original of a later duplicate.
    marked: bool,
    /// An error or an image carrier: counted, never rewritten.
    exempt: bool,
}

/// The state of one pass over a request.
struct Scan<'a> {
    runtime: &'a CompressionRuntime,
    envelope: &'a RequestEnvelope,
    /// RTK may use the memo: retained, session-keyed, applied (not measured).
    scoped: bool,
    /// Index of the first message after the last assistant message when `scoped`: the new
    /// tail, the only place RTK first transforms a result. Everything is "new" otherwise.
    live_from: usize,
    now: Instant,
    ttl: Duration,
    first_seen: HashMap<u64, Original<'a>>,
    plan: Plan,
}

impl<'a> Scan<'a> {
    fn visit(&mut self, site: &Site<'a>, class: ResultClass) {
        self.plan.tool_results = self.plan.tool_results.saturating_add(1);
        let replacement = if site.exempt {
            None
        } else {
            self.replacement(site)
        };
        let before = site.content.len();
        let after = replacement.as_ref().map_or(before, |text| text.len());
        self.plan.classes[class.index()].add(before, after);
        if let Some(text) = replacement {
            self.plan.totals.add(site.content, &text);
            self.plan.changes.push(Change {
                message: site.message,
                block: site.block,
                replacement: text,
            });
        }
    }

    fn replacement(&mut self, site: &Site<'a>) -> Option<Arc<String>> {
        if let Some(pointer) = self.duplicate_pointer(site) {
            self.plan.duplicate_results = self.plan.duplicate_results.saturating_add(1);
            self.plan.duplicate_bytes = self
                .plan
                .duplicate_bytes
                .saturating_add(site.content.len() as u64);
            return Some(Arc::new(pointer));
        }
        let rewritten = self.rtk_replacement(site)?;
        self.plan.rtk_results = self.plan.rtk_results.saturating_add(1);
        Some(rewritten)
    }

    /// The pointer that replaces `site` when an earlier result has byte-identical text; records
    /// `site` as the original of its text when none has. The first occurrence is the only target,
    /// so a pointer never leads to an elided result.
    fn duplicate_pointer(&mut self, site: &Site<'a>) -> Option<String> {
        let config = &self.runtime.config;
        if !config.dedupe_results
            || !is_substantial(site.content, config.dedupe_min_chars)
            || site.content.starts_with(POINTER_PREFIX)
        {
            return None;
        }
        let key = content_hash(site.content);
        match self.first_seen.get(&key) {
            Some(original) if original.content == site.content => {
                if site.marked {
                    return None;
                }
                let pointer = pointer_text(original.id, site.content.len());
                (pointer.len() < site.content.len()).then_some(pointer)
            }
            // A hash collision between different texts: leave both whole.
            Some(_) => None,
            None => {
                if is_plain_id(site.id) {
                    self.first_seen.insert(
                        key,
                        Original {
                            id: site.id,
                            content: site.content,
                        },
                    );
                }
                None
            }
        }
    }

    /// The RTK rewrite of `site`: the remembered one when there is one (so a prefix already sent
    /// is reproduced), a fresh one for a new, unmarked result.
    fn rtk_replacement(&self, site: &Site<'a>) -> Option<Arc<String>> {
        let runtime = self.runtime;
        if site.content.len() < runtime.config.min_chars {
            return None;
        }
        let key = self
            .scoped
            .then(|| memo_key(self.envelope, site.id, site.content));
        let cached = key
            .as_ref()
            .and_then(|key| runtime.memory.lock().get(key, self.now, self.ttl));
        if cached.is_some() {
            return cached;
        }
        // An explicit cache breakpoint is a client instruction. It is never rewritten for a
        // first-time compression win.
        if site.message < self.live_from || site.marked {
            return None;
        }
        let compressed = runtime
            .compressor
            .compress_tool_result(site.content, false)?;
        let replacement = Arc::new(compressed);
        if let Some(key) = key {
            runtime
                .memory
                .lock()
                .insert(key, Arc::clone(&replacement), &runtime.config, self.now);
        }
        Some(replacement)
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

    /// Rewrite the tool results of `request` in place when `enabled`; `None` otherwise, or when
    /// nothing changed.
    ///
    /// Reuse only bytes derived from this tenant, key, session, tool id and exact original
    /// content. A no-retention request never enters or reads the memo.
    ///
    /// A result is replaced by a pointer when `dedupe_results` is set and an earlier result of
    /// the request has the same text; that rule reads only earlier messages, so it is applied to
    /// every result, old or new, and gives an old result the same bytes on every later request.
    /// Turning it on rewrites the duplicates of a conversation that is already running, once,
    /// so the provider writes that conversation's cache again from the first duplicate. It
    /// assumes a client does not move a prompt-cache marker onto a result it has already sent:
    /// a marked result is never replaced, so one that gains a marker later returns to full
    /// text.
    pub fn compress(
        &self,
        request: &mut ConversationRequest,
        envelope: &RequestEnvelope,
    ) -> Option<CompressionOutcome> {
        if !self.config.enabled {
            return None;
        }
        let started = Instant::now();
        let plan = self.plan(request, envelope, Mode::Apply, started);
        if plan.changes.is_empty() {
            return None;
        }
        let mut outcome = describe(request, &plan, true);
        apply(request, plan.changes);
        outcome.elapsed_us = micros_since(started);
        Some(outcome)
    }

    /// Shadow mode: what `compress` would remove from `request`, as an outcome with
    /// `applied: false`. `None` unless `enabled` is false and `shadow` is true, and when the
    /// request has no tool result.
    ///
    /// The request is never copied or changed and the memo is never read or written. The figures
    /// assume the policy had been on since the conversation began: every result is measured,
    /// not only the new tail that `compress` first rewrites, so they are an upper bound for the
    /// first requests after compression is enabled on a running conversation. A measured
    /// request with nothing to remove still gets an outcome (its `by_class` says what the
    /// request is made of); an applied request that changed nothing gets none.
    pub fn measure(
        &self,
        request: &ConversationRequest,
        envelope: &RequestEnvelope,
    ) -> Option<CompressionOutcome> {
        if self.config.enabled || !self.config.shadow {
            return None;
        }
        let started = Instant::now();
        let plan = self.plan(request, envelope, Mode::Measure, started);
        if plan.tool_results == 0 {
            return None;
        }
        let mut outcome = describe(request, &plan, false);
        outcome.elapsed_us = micros_since(started);
        Some(outcome)
    }

    fn plan<'a>(
        &'a self,
        request: &'a ConversationRequest,
        envelope: &'a RequestEnvelope,
        mode: Mode,
        now: Instant,
    ) -> Plan {
        // Without retained state (a measurement, or a no-retention request), use the same pure
        // per-result transformation on every turn. This is deterministic and retains no
        // private content.
        let scoped = mode == Mode::Apply
            && !envelope.content_storage_bypass
            && envelope.session_key.is_some();
        let live_from = if scoped {
            request
                .messages
                .iter()
                .rposition(|m| matches!(m.role, Role::Assistant))
                .map_or(0, |i| i + 1)
        } else {
            0
        };
        let mut scan = Scan {
            runtime: self,
            envelope,
            scoped,
            live_from,
            now,
            ttl: Duration::from_secs(self.config.state_ttl_secs),
            first_seen: HashMap::new(),
            plan: Plan::default(),
        };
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
                let class = if *is_error {
                    ResultClass::Error
                } else if images.is_empty() {
                    classify_result(content)
                } else {
                    ResultClass::Other
                };
                let site = Site {
                    message: message_index,
                    block: block_index,
                    id: tool_use_id,
                    content,
                    marked: cache_control.is_some(),
                    exempt: *is_error || !images.is_empty(),
                };
                scan.visit(&site, class);
            }
        }
        scan.plan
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
            elapsed_us: micros_since(started),
            applied: true,
            duplicate_results: 0,
            duplicate_bytes: 0,
            by_class: Vec::new(),
        }))
    }
}

/// The outcome of `plan`, measured on `request` as it is before the plan is applied. The size
/// after is the size before less what each change removes, counted in the same units as the
/// size before (canonical JSON bytes, estimated tokens), so it equals what measuring the
/// changed request would give.
fn describe(request: &ConversationRequest, plan: &Plan, applied: bool) -> CompressionOutcome {
    let bytes_before = canonical_bytes(request);
    let tokens_before = estimate_request_tokens(request);
    let totals = &plan.totals;
    let tokens_after = u64::from(tokens_before)
        .saturating_add(totals.tokens_after)
        .saturating_sub(totals.tokens_before);
    CompressionOutcome {
        strategy: plan.strategy().into(),
        input_bytes_before: bytes_before,
        input_bytes_after: bytes_before
            .saturating_add(totals.json_after)
            .saturating_sub(totals.json_before),
        estimated_tokens_before: tokens_before,
        estimated_tokens_after: u32::try_from(tokens_after).unwrap_or(u32::MAX),
        messages_before: request.messages.len(),
        messages_after: request.messages.len(),
        lossless: plan.changes.is_empty(),
        elapsed_us: 0,
        applied,
        duplicate_results: plan.duplicate_results,
        duplicate_bytes: plan.duplicate_bytes,
        by_class: plan.by_class(),
    }
}

/// Writes every change into `request`.
fn apply(request: &mut ConversationRequest, changes: Vec<Change>) {
    for change in changes {
        if let MessageContent::Blocks(blocks) = &mut request.messages[change.message].content {
            if let ContentBlock::ToolResult { content, .. } = &mut blocks[change.block] {
                // Every replacement is shorter than the exact original (a pointer is checked, an
                // RTK rewrite saves at least 10%, and a replayed one was made from this very
                // text), so the input allocation can be reused.
                content.clear();
                content.push_str(&change.replacement);
            }
        }
    }
}

fn micros_since(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX)
}

/// At least `min_chars` characters (not bytes: the unit the configuration is written in).
fn is_substantial(content: &str, min_chars: usize) -> bool {
    content.len() >= min_chars && content.chars().count() >= min_chars
}

/// A tool call id that can be written into a pointer without changing its shape: no brackets,
/// spaces or line breaks to confuse a reader, and bounded.
fn is_plain_id(id: &str) -> bool {
    (1..=128).contains(&id.len())
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.' | b':'))
}

/// A fast hash to find candidates; equality of the texts is always checked, never assumed.
fn content_hash(content: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    content.hash(&mut hasher);
    hasher.finish()
}

fn pointer_text(first_id: &str, omitted_bytes: usize) -> String {
    format!(
        "{POINTER_PREFIX}{first_id} earlier in this conversation; {omitted_bytes} bytes omitted]"
    )
}

/// Bytes `text` takes inside a JSON string (quotes not counted), as `serde_json` writes it: a
/// quote, a backslash and the common control characters take two, the other control
/// characters six, everything else its own length.
fn json_escaped_len(text: &str) -> usize {
    text.bytes()
        .map(|byte| match byte {
            b'"' | b'\\' | b'\n' | b'\r' | b'\t' | 0x08 | 0x0c => 2,
            0x00..=0x1f => 6,
            _ => 1,
        })
        .sum()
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
    use std::fmt::Write as _;
    use vkdg_core::{ApiType, ClientId, RequestId, SessionKey, TenantId};
    use vkdg_operations::{CacheControl, ImageData, Message, ToolResultImage};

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

    fn result_as(id: &str, content: &str) -> Message {
        Message {
            role: Role::User,
            content: MessageContent::Blocks(vec![ContentBlock::ToolResult {
                tool_use_id: id.into(),
                content: content.into(),
                images: vec![],
                is_error: false,
                cache_control: None,
            }]),
        }
    }

    fn result(content: &str) -> Message {
        result_as("t1", content)
    }

    fn assistant(content: &str) -> Message {
        Message {
            role: Role::Assistant,
            content: MessageContent::Text(content.into()),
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

    fn request_of(messages: Vec<Message>) -> ConversationRequest {
        ConversationRequest {
            messages,
            ..Default::default()
        }
    }

    fn json_of(request: &ConversationRequest) -> String {
        serde_json::to_string(request).unwrap()
    }

    fn encoded(request: &ConversationRequest) -> Vec<String> {
        request
            .messages
            .iter()
            .map(|message| serde_json::to_string(message).unwrap())
            .collect()
    }

    /// Distinct lines, so neither RTK nor the duplicate rule sees anything but whole results.
    fn prose(seed: usize, lines: usize) -> String {
        (0..lines).fold(String::new(), |mut acc, i| {
            let _ = writeln!(acc, "report {seed} sentence {i:03} says nothing new");
            acc
        })
    }

    /// `n` passing tests and a summary: RTK drops the passing lines.
    fn cargo_log(n: usize) -> String {
        let passing = (0..n).fold(String::new(), |mut acc, i| {
            let _ = writeln!(acc, "test suite::case_{i:03} ... ok");
            acc
        });
        format!("running tests\n{passing}\ntest result: ok. {n} passed; 0 failed; 0 ignored\n")
    }

    /// Sixty progress lines and the end of a build: RTK drops the progress in the middle.
    fn build_log() -> String {
        let mut out = (0..60).fold(String::new(), |mut acc, i| {
            let _ = writeln!(acc, "   Compiling crate{i:02} v1.{i}.0");
            acc
        });
        out.push_str("    Finished dev profile in 3s\n");
        out
    }

    fn json_text() -> String {
        let items: Vec<serde_json::Value> = (0..40)
            .map(|i| serde_json::json!({ "id": i, "name": format!("item {i}") }))
            .collect();
        serde_json::to_string_pretty(&serde_json::json!({ "items": items })).unwrap()
    }

    fn source_text() -> String {
        (0..12).fold(String::new(), |mut acc, i| {
            let _ = write!(
                acc,
                "pub fn handler_{i}(input: &str) -> String {{\n    format!(\"{{input}}-{i}\")\n}}\n\n"
            );
            acc
        })
    }

    fn dedupe_runtime() -> CompressionRuntime {
        CompressionRuntime::new(&CompressionConfig {
            enabled: true,
            dedupe_results: true,
            ..CompressionConfig::default()
        })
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
        assert!(report.applied);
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
        assert!(first_report.applied && next_report.applied);
    }

    // Plausible wrong impl refuted: a shadow mode that edits the request it measures, writes the
    // memo, reports its figures as applied, or measures something other than what enabling
    // would do (the figures on the dashboard would then be a guess about the savings).
    #[test]
    fn shadow_measures_what_would_be_removed_without_touching_the_request_or_the_memo() {
        let shadow = CompressionRuntime::new(&CompressionConfig {
            shadow: true,
            ..CompressionConfig::default()
        });
        let enabled = CompressionRuntime::new(&CompressionConfig {
            enabled: true,
            ..CompressionConfig::default()
        });
        let env = envelope("tenant");
        let request = request_of(vec![
            result_as("a", &cargo_log(120)),
            result_as("b", &build_log()),
            result_as("c", &prose(1, 120)),
        ]);
        let before = json_of(&request);
        let measured = shadow.measure(&request, &env).expect("measured");
        assert_eq!(json_of(&request), before, "the request is untouched");
        assert!(shadow.memory.lock().entries.is_empty(), "no memo write");
        assert!(!measured.applied);
        assert!(measured.input_bytes_after < measured.input_bytes_before);

        // Enabled removes exactly what shadow measured.
        let mut changed = request;
        let applied = enabled.compress(&mut changed, &env).expect("applied");
        assert!(applied.applied);
        assert_eq!(applied.input_bytes_after, canonical_bytes(&changed));
        assert_eq!(
            (
                measured.input_bytes_before,
                measured.input_bytes_after,
                measured.estimated_tokens_before,
                measured.estimated_tokens_after
            ),
            (
                applied.input_bytes_before,
                applied.input_bytes_after,
                applied.estimated_tokens_before,
                applied.estimated_tokens_after
            )
        );
        assert_eq!(measured.by_class, applied.by_class);
        assert_eq!(measured.strategy, applied.strategy);
    }

    // Plausible wrong impl refuted: measuring when compression is already on (the same savings
    // reported twice, once applied and once as a measurement), measuring without being asked,
    // or letting `shadow` apply anything while `enabled` is false.
    #[test]
    fn shadow_is_ignored_when_enabled_and_never_applies() {
        let env = envelope("tenant");
        let request = request_of(vec![result_as("a", &cargo_log(120))]);
        let both = CompressionRuntime::new(&CompressionConfig {
            enabled: true,
            shadow: true,
            ..CompressionConfig::default()
        });
        assert!(both.measure(&request, &env).is_none());
        let mut applied = request.clone();
        assert!(both.compress(&mut applied, &env).unwrap().applied);

        let neither = CompressionRuntime::new(&CompressionConfig::default());
        assert!(neither.measure(&request, &env).is_none());
        let mut untouched = request.clone();
        assert!(neither.compress(&mut untouched, &env).is_none());

        let shadow = CompressionRuntime::new(&CompressionConfig {
            shadow: true,
            ..CompressionConfig::default()
        });
        let mut still = request.clone();
        assert!(shadow.compress(&mut still, &env).is_none());
        assert_eq!(json_of(&still), json_of(&request));
        // A request with no tool result has nothing to measure.
        assert!(shadow
            .measure(&request_of(vec![assistant("hello")]), &env)
            .is_none());
    }

    // Plausible wrong impl refuted: a shadow that copies the enabled mode's "new tail only" rule
    // and so reports a fraction of what the policy removes in steady state, when older results
    // would already have been rewritten on the turns they were new.
    #[test]
    fn shadow_measures_every_result_while_enabled_changes_only_the_new_tail() {
        let env = envelope("tenant");
        let request = request_of(vec![
            result_as("old", &cargo_log(120)),
            assistant("noted"),
            result_as("new", &build_log()),
        ]);
        let shadow = CompressionRuntime::new(&CompressionConfig {
            shadow: true,
            ..CompressionConfig::default()
        });
        let measured = shadow.measure(&request, &env).unwrap();
        let enabled = CompressionRuntime::new(&CompressionConfig {
            enabled: true,
            ..CompressionConfig::default()
        });
        let mut changed = request;
        let applied = enabled.compress(&mut changed, &env).unwrap();
        assert_eq!(
            text(&changed, 0),
            cargo_log(120),
            "old history is not rewritten"
        );
        assert_ne!(text(&changed, 2), build_log());
        let removed =
            |outcome: &CompressionOutcome| outcome.input_bytes_before - outcome.input_bytes_after;
        assert!(removed(&measured) > removed(&applied));
        let test_output = measured
            .by_class
            .iter()
            .find(|class| class.class == "test_output")
            .unwrap();
        assert!(test_output.bytes_after < test_output.bytes_before);
    }

    // Plausible wrong impl refuted: eliding relative to the newest copy (a later duplicate would
    // change the bytes of an earlier pointer), pointing at an elided result, a pointer text that
    // differs from the documented one, or a rule that needs the memo.
    #[test]
    fn a_duplicate_points_at_the_first_occurrence_and_never_at_an_elided_result() {
        let runtime = dedupe_runtime();
        let env = envelope("tenant");
        let body = prose(1, 120);
        let mut request = request_of(vec![
            result_as("toolu_a", &body),
            assistant("again"),
            result_as("toolu_b", &body),
            assistant("and again"),
            result_as("toolu_c", &body),
        ]);
        let outcome = runtime.compress(&mut request, &env).unwrap();
        let pointer = format!(
            "[vkdg: identical to the result of tool call toolu_a earlier in this conversation; {} bytes omitted]",
            body.len()
        );
        assert_eq!(text(&request, 0), body);
        // Position does not matter, only earlier messages: the older duplicate is elided too.
        assert_eq!(text(&request, 2), pointer);
        assert_eq!(text(&request, 4), pointer);
        assert_eq!(outcome.duplicate_results, 2);
        assert_eq!(outcome.duplicate_bytes, 2 * body.len() as u64);
        assert_eq!(outcome.strategy, "dedupe_results");
        assert!(!outcome.lossless && outcome.applied);
        assert_eq!(outcome.input_bytes_after, canonical_bytes(&request));
        assert!(
            runtime.memory.lock().entries.is_empty(),
            "no memo is needed"
        );
        let text_class = outcome
            .by_class
            .iter()
            .find(|class| class.class == "text")
            .unwrap();
        assert_eq!(text_class.results, 3);
        assert_eq!(text_class.bytes_before, 3 * body.len() as u64);
        assert_eq!(
            text_class.bytes_after,
            body.len() as u64 + 2 * pointer.len() as u64
        );
        // A second pass over the changed request changes nothing.
        assert!(runtime.compress(&mut request, &env).is_none());
    }

    // Plausible wrong impl refuted: shortening a duplicate with RTK instead of pointing it at the
    // first copy (the model would read the same cut text twice), or counting only one of the two
    // reductions in the strategy and the class figures.
    #[test]
    fn a_duplicate_of_a_shortened_result_becomes_a_pointer_and_both_reductions_are_counted() {
        let runtime = dedupe_runtime();
        let log = cargo_log(120);
        let mut request = request_of(vec![result_as("first", &log), result_as("again", &log)]);
        let outcome = runtime.compress(&mut request, &envelope("tenant")).unwrap();
        let pointer = format!(
            "[vkdg: identical to the result of tool call first earlier in this conversation; {} bytes omitted]",
            log.len()
        );
        assert!(
            text(&request, 0).contains("[rtk: "),
            "the first copy is shortened"
        );
        assert!(text(&request, 0).len() < log.len());
        assert_eq!(text(&request, 1), pointer);
        assert_eq!(outcome.strategy, "rtk+dedupe_results");
        assert_eq!(outcome.duplicate_results, 1);
        assert_eq!(outcome.duplicate_bytes, log.len() as u64);
        let class = &outcome.by_class[0];
        assert_eq!(class.class, "test_output");
        assert_eq!(class.results, 2);
        assert_eq!(class.bytes_before, 2 * log.len() as u64);
        assert_eq!(
            class.bytes_after,
            (text(&request, 0).len() + pointer.len()) as u64
        );
    }

    // Plausible wrong impl refuted: eliding a result that must stay whole: an error, one with
    // images, one the client marked with a cache breakpoint, a short one, or one that differs
    // from the original by a single byte.
    #[test]
    fn results_that_must_stay_whole_are_never_elided() {
        let runtime = dedupe_runtime();
        let env = envelope("tenant");
        let body = prose(1, 120);
        let tool = |id: &str,
                    content: &str,
                    is_error: bool,
                    images: Vec<ToolResultImage>,
                    marked: bool| Message {
            role: Role::User,
            content: MessageContent::Blocks(vec![ContentBlock::ToolResult {
                tool_use_id: id.into(),
                content: content.into(),
                images,
                is_error,
                cache_control: marked.then(CacheControl::default),
            }]),
        };
        let image = ToolResultImage {
            media_type: "image/png".into(),
            data: ImageData::Base64 {
                data: "AAAA".into(),
            },
        };
        let near = format!("{body}!");
        let short = prose(2, 10);
        let cases = [
            (
                "error",
                vec![
                    result_as("first", &body),
                    tool("e", &body, true, vec![], false),
                ],
            ),
            (
                "image",
                vec![
                    result_as("first", &body),
                    tool("i", &body, false, vec![image], false),
                ],
            ),
            (
                "marked",
                vec![
                    result_as("first", &body),
                    tool("m", &body, false, vec![], true),
                ],
            ),
            (
                "one byte more",
                vec![result_as("first", &body), result_as("n", &near)],
            ),
            (
                "short",
                vec![result_as("first", &short), result_as("s", &short)],
            ),
        ];
        for (name, messages) in cases {
            let mut request = request_of(messages);
            let before = json_of(&request);
            assert!(runtime.compress(&mut request, &env).is_none(), "{name}");
            assert_eq!(json_of(&request), before, "{name}");
        }
    }

    // Plausible wrong impl refuted: pointing at an error result (the pointer would claim the
    // later result is the same failure), at an id that cannot be written into the pointer
    // safely, or refusing to point at a result the client marked, which is never rewritten.
    #[test]
    fn only_plain_successful_results_are_originals_and_a_marked_one_can_be() {
        let runtime = dedupe_runtime();
        let env = envelope("tenant");
        let body = prose(1, 120);
        let error = Message {
            role: Role::User,
            content: MessageContent::Blocks(vec![ContentBlock::ToolResult {
                tool_use_id: "e".into(),
                content: body.clone(),
                images: vec![],
                is_error: true,
                cache_control: None,
            }]),
        };
        let mut request = request_of(vec![error, result_as("ok", &body)]);
        assert!(runtime.compress(&mut request, &env).is_none());
        assert_eq!(text(&request, 1), body, "an error is not an original");

        let marked = Message {
            role: Role::User,
            content: MessageContent::Blocks(vec![ContentBlock::ToolResult {
                tool_use_id: "m".into(),
                content: body.clone(),
                images: vec![],
                is_error: false,
                cache_control: Some(CacheControl::default()),
            }]),
        };
        let mut request = request_of(vec![marked, result_as("later", &body)]);
        runtime.compress(&mut request, &env).unwrap();
        assert!(text(&request, 1).contains("tool call m earlier"));

        let mut request = request_of(vec![
            result_as("bad id]\n", &body),
            result_as("good", &body),
            result_as("third", &body),
        ]);
        runtime.compress(&mut request, &env).unwrap();
        assert_eq!(text(&request, 0), body);
        assert_eq!(
            text(&request, 1),
            body,
            "the unsafe id was never an original"
        );
        assert!(text(&request, 2).contains("tool call good earlier"));
    }

    // Plausible wrong impl refuted: an elision that depends on messages after the result (so the
    // same old result gets other bytes on the next request and the provider's cached prefix is
    // written again), that points at the latest copy instead of the first, or at an elided one.
    // The same transformation runs on request n and on request n + 1; the first n messages must
    // be byte-identical, with the memo (retained session) and without it (no retention).
    #[test]
    fn eliding_duplicates_keeps_every_older_message_byte_for_byte_on_the_next_request() {
        let body = prose(1, 120);
        let other = prose(2, 130);
        let kinds = [
            "u0", "body", "u2", "body", "other", "body", "other", "body", "u8", "other",
        ];
        let conversation = |turns: usize| {
            let mut messages = Vec::new();
            for (turn, kind) in kinds.iter().enumerate().take(turns) {
                messages.push(assistant(&format!("step {turn}")));
                let content = match *kind {
                    "body" => body.clone(),
                    "other" => other.clone(),
                    unique => prose(100 + turn, 120 + turn) + unique,
                };
                messages.push(result_as(&format!("toolu_{turn}"), &content));
            }
            request_of(messages)
        };
        for bypass in [false, true] {
            let runtime = dedupe_runtime();
            let mut env = envelope("tenant");
            env.content_storage_bypass = bypass;
            let run = |turns: usize| {
                let mut request = conversation(turns);
                runtime.compress(&mut request, &env);
                encoded(&request)
            };
            let base = run(6);
            // Turn 3 and turn 5 repeat turn 1; the pointers name turn 1, not turn 3.
            assert!(
                base[7].contains("tool call toolu_1 earlier"),
                "retention bypass {bypass}"
            );
            assert!(base[11].contains("tool call toolu_1 earlier"));
            assert!(!base[11].contains("toolu_3"));
            for turns in 7..=10 {
                let grown = run(turns);
                assert_eq!(
                    &grown[..base.len()],
                    &base[..],
                    "prefix changed at {turns} turns (bypass {bypass})"
                );
            }
            // The turn that repeats `other` points at its first copy, turn 4.
            let last = run(10);
            assert!(last[13].contains("tool call toolu_4 earlier"));
            assert!(
                runtime.memory.lock().entries.is_empty(),
                "no memo is involved"
            );
        }
    }

    // Plausible wrong impl refuted: eliding without the flag, or a shadow run that applies the
    // elision (the request sent would no longer be the original), or one that does not count it.
    #[test]
    fn eliding_needs_the_flag_and_a_shadow_run_only_counts_it() {
        let env = envelope("tenant");
        let body = prose(1, 120);
        let request = request_of(vec![result_as("a", &body), result_as("b", &body)]);

        let without_flag = CompressionRuntime::new(&CompressionConfig {
            enabled: true,
            ..CompressionConfig::default()
        });
        let mut untouched = request.clone();
        assert!(without_flag.compress(&mut untouched, &env).is_none());
        assert_eq!(json_of(&untouched), json_of(&request));

        let shadow = CompressionRuntime::new(&CompressionConfig {
            shadow: true,
            dedupe_results: true,
            ..CompressionConfig::default()
        });
        let measured = shadow.measure(&request, &env).unwrap();
        assert!(!measured.applied);
        assert_eq!(measured.duplicate_results, 1);
        assert_eq!(measured.duplicate_bytes, body.len() as u64);
        assert!(measured.input_bytes_after < measured.input_bytes_before);
        assert_eq!(measured.strategy, "dedupe_results");
        assert_eq!(
            json_of(&request),
            json_of(&request_of(vec![
                result_as("a", &body),
                result_as("b", &body)
            ]))
        );
    }

    // Plausible wrong impl refuted: a pointer that replaces text shorter than itself, which
    // grows the request (reachable only by a threshold below the validated minimum).
    #[test]
    fn a_pointer_never_replaces_text_shorter_than_itself() {
        let runtime = CompressionRuntime::new(&CompressionConfig {
            enabled: true,
            dedupe_results: true,
            dedupe_min_chars: 5,
            ..CompressionConfig::default()
        });
        let mut request = request_of(vec![
            result_as("a", "same short text"),
            result_as("b", "same short text"),
        ]);
        assert!(runtime
            .compress(&mut request, &envelope("tenant"))
            .is_none());
        assert_eq!(text(&request, 1), "same short text");
    }

    // Plausible wrong impl refuted: counting only the results that changed, or a class report
    // whose bytes do not add up to what the request really lost.
    #[test]
    fn by_class_counts_every_result_with_its_size_before_and_after() {
        let runtime = CompressionRuntime::new(&CompressionConfig {
            enabled: true,
            ..CompressionConfig::default()
        });
        let env = envelope("tenant");
        let contents = [
            ("log", build_log()),
            ("test_output", cargo_log(120)),
            ("source_code", source_text()),
            ("json", json_text()),
            ("text", prose(1, 60)),
        ];
        let errored = prose(3, 60);
        let mut messages: Vec<Message> = contents
            .iter()
            .enumerate()
            .map(|(index, (_, content))| result_as(&format!("t{index}"), content))
            .collect();
        messages.push(Message {
            role: Role::User,
            content: MessageContent::Blocks(vec![
                ContentBlock::ToolResult {
                    tool_use_id: "err".into(),
                    content: errored.clone(),
                    images: vec![],
                    is_error: true,
                    cache_control: None,
                },
                ContentBlock::ToolResult {
                    tool_use_id: "shot".into(),
                    content: "a screenshot".into(),
                    images: vec![ToolResultImage {
                        media_type: "image/png".into(),
                        data: ImageData::Base64 {
                            data: "AAAA".into(),
                        },
                    }],
                    is_error: false,
                    cache_control: None,
                },
            ]),
        });
        let mut request = request_of(messages);
        let originals: Vec<usize> = contents
            .iter()
            .map(|(_, content)| content.len())
            .chain([errored.len(), "a screenshot".len()])
            .collect();
        let outcome = runtime.compress(&mut request, &env).unwrap();

        let names: Vec<&str> = outcome.by_class.iter().map(|c| c.class.as_str()).collect();
        assert_eq!(
            names,
            [
                "log",
                "test_output",
                "source_code",
                "json",
                "error",
                "text",
                "other"
            ]
        );
        assert!(outcome.by_class.len() <= 8);
        assert!(outcome.by_class.iter().all(|c| c.results == 1));
        let by = |name: &str| outcome.by_class.iter().find(|c| c.class == name).unwrap();
        for (index, (name, content)) in contents.iter().enumerate() {
            assert_eq!(by(name).bytes_before, content.len() as u64, "{name} before");
            assert_eq!(
                by(name).bytes_after,
                text(&request, index).len() as u64,
                "{name} after is what the request now holds"
            );
        }
        assert!(by("log").bytes_after < by("log").bytes_before);
        assert!(by("test_output").bytes_after < by("test_output").bytes_before);
        for untouched in ["source_code", "json", "text", "error", "other"] {
            assert_eq!(
                by(untouched).bytes_after,
                by(untouched).bytes_before,
                "{untouched}"
            );
        }
        // The class figures add up to what the request lost.
        let (before, after): (u64, u64) = outcome
            .by_class
            .iter()
            .fold((0, 0), |(b, a), c| (b + c.bytes_before, a + c.bytes_after));
        assert_eq!(before, originals.iter().sum::<usize>() as u64);
        assert!(after < before);
    }

    // Plausible wrong impl refuted: sizing a change by raw bytes while the request is measured
    // as JSON, where quotes, backslashes, line breaks and control characters grow when escaped,
    // so the reported size after drifts from what the changed request really measures.
    #[test]
    fn the_outcome_equals_the_canonical_measurements_even_with_escapes() {
        let passing = (0..120).fold(String::new(), |mut acc, i| {
            let _ = writeln!(acc, "test suite::\"q\"\\case_{i:03}\t\u{1}\u{e9} ... ok");
            acc
        });
        let tricky =
            format!("running tests\n{passing}\ntest result: ok. 120 passed; 0 failed; 0 ignored\n");
        let runtime = CompressionRuntime::new(&CompressionConfig {
            enabled: true,
            ..CompressionConfig::default()
        });
        let original = request_of(vec![
            Message {
                role: Role::User,
                content: MessageContent::Text("please \"run\" it\n".into()),
            },
            result_as("t\"1", &tricky),
        ]);
        let mut request = original.clone();
        let outcome = runtime.compress(&mut request, &envelope("tenant")).unwrap();
        assert_eq!(outcome.input_bytes_before, canonical_bytes(&original));
        assert_eq!(outcome.input_bytes_after, canonical_bytes(&request));
        assert_eq!(
            outcome.estimated_tokens_before,
            estimate_request_tokens(&original)
        );
        assert_eq!(
            outcome.estimated_tokens_after,
            estimate_request_tokens(&request)
        );
        assert!(outcome.input_bytes_after < outcome.input_bytes_before);
    }

    // Plausible wrong impl refuted: an escape table that differs from serde_json's (the DEL
    // character, the two-byte forms), which would put every figure off by a few bytes.
    #[test]
    fn json_escaped_len_matches_what_serde_json_writes() {
        let mut every_ascii = String::new();
        for code in 0_u8..=127 {
            every_ascii.push(char::from(code));
        }
        every_ascii.push_str("é€😀");
        for sample in [
            every_ascii.as_str(),
            "",
            "plain",
            "line\nbreak\r\n\ttab \"q\" back\\slash",
        ] {
            let written = serde_json::to_string(sample).unwrap();
            assert_eq!(json_escaped_len(sample), written.len() - 2, "{sample:?}");
        }
    }
}
