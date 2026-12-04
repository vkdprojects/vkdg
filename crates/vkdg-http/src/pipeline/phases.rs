use std::sync::Arc;

use vkdg_combos::BudgetPolicy;
use vkdg_core::efficiency::{CompactionStrategy, CompressionOutcome, OptimizationReport};
use vkdg_core::VkdgError;
use vkdg_core::{ConnectionId, RequestEnvelope};
use vkdg_memory::inject_memories;
use vkdg_operations::{MessageContent, Operation, Role};
use vkdg_policy_compress::CompressionMetrics;

use crate::PipelineState;

// ── Pipeline phase helpers ────────────────────────────────────────────────────

pub(super) struct ComboSessionResolution {
    /// Combo id for debug tracing.
    pub(super) combo_id: Option<String>,
    /// Upstream model of the matched combo, used when the request names it.
    pub(super) combo_model: Option<String>,
    pub(super) effective_compressor_id: Option<String>,
    pub(super) compression_threshold: u32,
    pub(super) session_preferred: Option<ConnectionId>,
    /// Budget policy from matched combo, if any.
    pub(super) budget_policy: Option<BudgetPolicy>,
}

pub(super) async fn resolve_combo_and_session(
    pipeline: &PipelineState,
    envelope: &RequestEnvelope,
) -> ComboSessionResolution {
    let combo = pipeline
        .combo_resolver
        .as_ref()
        .and_then(|r| r.resolve(&envelope.model_requested));

    if let Some(c) = &combo {
        tracing::debug!(combo_id = %c.id, "request resolved to combo");
    }

    let combo_compression = combo.as_ref().and_then(|c| c.compression.as_ref()).cloned();
    let budget_policy = combo.as_ref().and_then(|c| c.budget.as_ref()).cloned();
    let effective_compressor_id: Option<String> = envelope
        .compression_override
        .clone()
        .or_else(|| combo_compression.as_ref().map(|c| c.plugin_id.clone()));
    let compression_threshold: u32 = combo_compression
        .as_ref()
        .and_then(|c| c.auto_trigger_tokens)
        .unwrap_or(2000);

    let session_preferred = if let (Some(registry), Some(session_key)) =
        (&pipeline.session_registry, &envelope.session_key)
    {
        registry.get(&session_key.0).await
    } else {
        None
    };

    ComboSessionResolution {
        combo_model: combo.as_ref().and_then(|c| c.model.clone()),
        combo_id: combo.map(|c| c.id),
        effective_compressor_id,
        compression_threshold,
        session_preferred,
        budget_policy,
    }
}

pub(super) async fn prepare_operation(
    pipeline: &PipelineState,
    mut operation: Operation,
    envelope: &RequestEnvelope,
    _compression_threshold: u32,
    effective_compressor_id: Option<&str>,
    report: &mut OptimizationReport,
) -> Result<(Operation, Option<CompressionMetrics>), VkdgError> {
    let snapshot = pipeline.efficiency.snapshot();
    let profile = effective_compressor_id.unwrap_or("auto");
    if !matches!(profile, "none" | "auto" | "rtk" | "truncate" | "summarize") {
        return Err(VkdgError::ConfigInvalid {
            field: "compression.profile".into(),
            message: "supported profiles are none, auto, rtk, truncate and summarize; unavailable plugins are never silently substituted".into(),
        });
    }
    if matches!(profile, "truncate" | "summarize") {
        let required = if profile == "truncate" {
            CompactionStrategy::Truncate
        } else {
            CompactionStrategy::Summarize
        };
        if !snapshot.config.compaction.enabled || snapshot.config.compaction.strategy != required {
            return Err(VkdgError::ConfigInvalid {
                field: "efficiency.compaction".into(),
                message:
                    "the requested lossy profile must be explicitly enabled by the administrator"
                        .into(),
            });
        }
    }
    if profile != "none" {
        if let Operation::Conversation(request) = &mut operation {
            if matches!(profile, "auto" | "rtk") {
                report.compression = snapshot.compression.compress(request, envelope);
            }
            if matches!(profile, "auto" | "truncate" | "summarize") {
                match snapshot.config.compaction.strategy {
                    CompactionStrategy::Truncate => {
                        let next = snapshot
                            .compression
                            .truncate(request, envelope, &snapshot.config.compaction)
                            .map_err(|_| {
                                VkdgError::Internal("invalid atomic truncation plan".into())
                            })?;
                        merge_compression(&mut report.compression, next);
                    }
                    CompactionStrategy::Summarize if snapshot.config.compaction.enabled => {
                        let before_bytes = crate::compression::canonical_bytes(request);
                        let before_tokens = vkdg_policy_compress::estimate_request_tokens(request);
                        let before_messages = request.messages.len();
                        let started = std::time::Instant::now();
                        let result = snapshot
                            .summary
                            .summarize(pipeline, request, envelope, &snapshot.config.compaction)
                            .await;
                        if let Some(replacement) = result.request {
                            *request = replacement;
                            merge_compression(
                                &mut report.compression,
                                Some(CompressionOutcome {
                                    strategy: "summarize".into(),
                                    input_bytes_before: before_bytes,
                                    input_bytes_after: crate::compression::canonical_bytes(request),
                                    estimated_tokens_before: before_tokens,
                                    estimated_tokens_after:
                                        vkdg_policy_compress::estimate_request_tokens(request),
                                    messages_before: before_messages,
                                    messages_after: request.messages.len(),
                                    lossless: false,
                                    // Wall time includes the internal model call. Its latency
                                    // is a sub-measurement in summary, never added a second time.
                                    elapsed_us: u64::try_from(started.elapsed().as_micros())
                                        .unwrap_or(u64::MAX),
                                }),
                            );
                        }
                        let already_charged = report.summary.as_ref().is_some_and(|summary| {
                            summary.input_tokens.unwrap_or(0) > 0
                                || summary.output_tokens.unwrap_or(0) > 0
                                || summary.cost_microdollars.unwrap_or(0) > 0
                        });
                        if !already_charged {
                            report.summary = result.outcome;
                        }
                    }
                    CompactionStrategy::Summarize => {}
                }
            }
        }
    }
    let compression_metrics = report
        .compression
        .as_ref()
        .map(|outcome| CompressionMetrics {
            original_message_count: outcome.messages_before,
            compressed_message_count: outcome.messages_after,
            estimated_tokens_removed: outcome
                .estimated_tokens_before
                .saturating_sub(outcome.estimated_tokens_after),
            strategy: outcome.strategy.clone(),
            lossless: outcome.lossless,
        });

    // Global system prompt injection
    if let (Some(global_prompt), Operation::Conversation(conv_req)) =
        (&pipeline.global_system_prompt, &mut operation)
    {
        conv_req.prepend_system(global_prompt);
    }

    // Memory injection
    if let (Some(memory_store), Operation::Conversation(conv_req)) =
        (&pipeline.memory_store, &mut operation)
    {
        let query = conv_req
            .messages
            .last()
            .and_then(|m| match &m.content {
                MessageContent::Text(t) => Some(t.as_str()),
                MessageContent::Blocks(_) => None,
            })
            .unwrap_or("");
        let memories = memory_store.retrieve(&envelope.tenant_id.0, query, 5).await;
        if !memories.is_empty() {
            *conv_req = inject_memories(conv_req.clone(), &memories);
            tracing::debug!(count = memories.len(), "memories injected");
        }
    }

    Ok((operation, compression_metrics))
}

fn merge_compression(current: &mut Option<CompressionOutcome>, next: Option<CompressionOutcome>) {
    let Some(next) = next else { return };
    if let Some(current) = current {
        current.strategy.push('+');
        current.strategy.push_str(&next.strategy);
        current.input_bytes_after = next.input_bytes_after;
        current.estimated_tokens_after = next.estimated_tokens_after;
        current.messages_after = next.messages_after;
        current.lossless &= next.lossless;
        current.elapsed_us = current.elapsed_us.saturating_add(next.elapsed_us);
    } else {
        *current = Some(next);
    }
}

pub(super) async fn post_response_accounting(
    pipeline: &PipelineState,
    ctx: &vkdg_core::pipeline::PipelineCtx,
    response_body: Option<&bytes::Bytes>,
    start_time: std::time::Instant,
    operation: &Operation,
) {
    // Memory extraction: non-streaming only (fire-and-forget)
    if response_body.is_some() {
        if let (Some(memory_store), Operation::Conversation(conv_req)) =
            (&pipeline.memory_store, operation)
        {
            let facts = vkdg_memory::extract_facts(&conv_req.messages);
            if !facts.is_empty() {
                let tenant = ctx.envelope.tenant_id.0.clone();
                let session = ctx.envelope.session_key.as_ref().map(|s| s.0.clone());
                let memory_store = Arc::clone(memory_store);
                tokio::spawn(async move {
                    for fact in facts {
                        memory_store
                            .store(vkdg_memory::MemoryRecord {
                                id: uuid::Uuid::new_v4(),
                                tenant_id: tenant.clone(),
                                session_id: session.clone(),
                                fact,
                                source: "conversation".into(),
                                created_at: chrono::Utc::now(),
                                expires_at: Some(chrono::Utc::now() + chrono::Duration::days(30)),
                                tags: vec![],
                            })
                            .await;
                    }
                });
            }
        }
    }

    // Eval scoring: non-streaming only
    if let Some(body) = response_body {
        if pipeline.eval_enabled {
            let metrics = vkdg_eval::LatencyMetrics {
                latency_ms: u32::try_from(start_time.elapsed().as_millis()).unwrap_or(u32::MAX),
                ttft_ms: None, // Phase E: track TTFT in streaming
                token_count: u32::try_from(body.len() / 4).unwrap_or(u32::MAX),
            };
            let eval = vkdg_eval::EvalScorer::score(
                &ctx.envelope.request_id.0.to_string(),
                ctx.connection_id.as_ref().map_or("", |c| c.0.as_str()),
                &String::from_utf8_lossy(body),
                &metrics,
            );
            tracing::debug!(
                score = eval.score,
                status = ?eval.status,
                latency_ms = eval.latency_ms,
                "eval score",
            );
        }
    }

    // Quota: non-streaming only (needs the response body to estimate tokens)
    if let Some(approx_tokens) = response_body.map(|b| (b.len() / 4) as u64) {
        if let Some(tracker) = &pipeline.quota_tracker {
            if let Some(conn_id) = &ctx.connection_id {
                let tracker = Arc::clone(tracker);
                let conn_id = conn_id.clone();
                tokio::spawn(async move {
                    tracker.record_usage(&conn_id, approx_tokens).await;
                });
            }
        }
    }

    // Session pin: streaming and non-streaming alike, since agents stream. It is
    // awaited, not spawned: the next turn of the conversation can arrive before a
    // spawned task runs and would be routed afresh to another connection.
    if let (Some(registry), Some(session_key), Some(conn_id)) = (
        &pipeline.session_registry,
        &ctx.envelope.session_key,
        &ctx.connection_id,
    ) {
        registry.pin(session_key.0.clone(), conn_id.clone()).await;
    }

    // Latency recording (unconditional)
    if let (Some(tracker), Some(conn_id)) = (&pipeline.latency_tracker, &ctx.connection_id) {
        let latency_ms = u32::try_from(start_time.elapsed().as_millis()).unwrap_or(u32::MAX);
        let tracker = Arc::clone(tracker);
        let conn_id = conn_id.clone();
        tokio::spawn(async move {
            tracker.record(&conn_id, latency_ms).await;
        });
    }

    // Cooldown recovery: clear expired cooldown on success → recover to Healthy
    if let Some(conn_arc) = ctx
        .connection_id
        .as_ref()
        .and_then(|id| pipeline.catalog.get(id))
    {
        if let Ok(mut conn) = conn_arc.try_write() {
            conn.check_cooldown();
        }
    }
}

/// Inject conversation context into the operation when a session rotates to a
/// different connection.  Called when the pipeline detects that the actual
/// connection differs from the pinned session preference.
///
/// Prepends a `[Account rotation: A -> B. Recent context:]` block to the system
/// prompt so the new provider has the last N turns of conversation history.
/// Non-conversation operations are left unchanged.
pub fn relay_on_rotation(
    operation: &mut Operation,
    rotated_from: &ConnectionId,
    rotated_to: &ConnectionId,
) {
    let Operation::Conversation(conv_req) = operation else {
        return;
    };

    // Preserve last 4 messages (≈2 turns) as context; earlier history is less
    // relevant and keeping it short avoids blowing up the system prompt.
    let recent: Vec<String> = conv_req
        .messages
        .iter()
        .rev()
        .take(4)
        .rev()
        .map(|m| {
            let role = match m.role {
                Role::User => "user",
                Role::Assistant => "assistant",
                Role::System => "system",
                Role::Tool => "tool",
            };
            let content = match &m.content {
                MessageContent::Text(t) => t.chars().take(200).collect::<String>(),
                MessageContent::Blocks(_) => "[non-text content]".into(),
            };
            format!("{role}: {content}")
        })
        .collect();

    if recent.is_empty() {
        return;
    }

    let relay_block = format!(
        "[Account rotation: {} -> {}. Recent context:]\n{}",
        rotated_from.0,
        rotated_to.0,
        recent.join("\n")
    );

    tracing::info!(
        from = %rotated_from.0,
        to   = %rotated_to.0,
        messages = recent.len(),
        "context-relay on account rotation",
    );

    conv_req.prepend_system(&relay_block);
}
