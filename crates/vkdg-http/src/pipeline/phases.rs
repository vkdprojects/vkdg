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
                                    applied: true,
                                    duplicate_results: 0,
                                    duplicate_bytes: 0,
                                    by_class: Vec::new(),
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
            // Shadow mode: when no stage above changed the request, measure what the RTK stage
            // would have removed and keep it as a not-applied outcome. The request goes out
            // exactly as it is. A request that compaction did change keeps that outcome: a
            // measurement of the original cannot be added to a change that really happened.
            if report.compression.is_none() && matches!(profile, "auto" | "rtk") {
                report.compression = snapshot.compression.measure(request, envelope);
            }
        }
    }
    // `x-vkdg-tokens-saved` is built from these metrics, so only what was really removed counts:
    // a shadow measurement (`applied: false`) stays in the report and never reaches them.
    let compression_metrics = report
        .compression
        .as_ref()
        .filter(|outcome| outcome.applied)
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

/// Folds the outcome of a later stage into the one already recorded. Both are applied: a
/// measurement (`applied: false`) is only recorded when no stage changed the request, so it is
/// never merged. The class and duplicate figures stay those of the first stage, which saw the
/// tool results before compaction dropped any turn.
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

/// Records, before the request is sent, what it is expected to cost in input tokens: the plain
/// estimate of `operation` exactly as it will go upstream (after compression, compaction and
/// injected context, so figures from before and after compression are never mixed) and, once
/// earlier responses taught enough, a calibrated prediction for this key, connection and model.
/// The model is the one that goes upstream, which a combo's own model has already replaced.
///
/// Metadata only: provider usage, quotas and prices are never read from it. Without a request
/// log there is nothing to settle it against, so nothing is recorded.
pub(super) fn record_input_estimate(
    pipeline: &PipelineState,
    ctx: &mut vkdg_core::pipeline::PipelineCtx,
    operation: &Operation,
    connection_id: &ConnectionId,
) {
    let (Some(log), Operation::Conversation(request)) = (&pipeline.request_log, operation) else {
        return;
    };
    let raw_tokens = vkdg_policy_compress::estimate_request_tokens(request);
    ctx.optimization.input_estimate = Some(log.predict_input(
        &ctx.envelope.client_id.0,
        &connection_id.0,
        &request.model,
        raw_tokens,
    ));
    ctx.optimization.upstream_model = Some(request.model.clone());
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

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;
    use vkdg_connections::{ConnectionCatalog, CredentialManager};
    use vkdg_core::efficiency::{CompressionConfig, EfficiencyConfig};
    use vkdg_core::{ApiType, ClientId, RequestId, SessionKey, TenantId};
    use vkdg_observe::DecisionRecordExporter;
    use vkdg_operations::{ContentBlock, ConversationRequest, Message};
    use vkdg_provider_sdk::ProviderRegistry;
    use vkdg_routing::Router;

    use super::*;
    use crate::efficiency::EfficiencyRuntime;

    fn pipeline_with(compression: CompressionConfig) -> PipelineState {
        let mut pipeline = PipelineState::minimal(
            Arc::new(crate::AdmissionGuard::new(1)),
            Arc::new(Router::new(vec![])),
            Arc::new(ConnectionCatalog::new(vec![])),
            Arc::new(CredentialManager::new()),
            Arc::new(crate::HttpClient::new()),
            Arc::new(DecisionRecordExporter::new()),
            Arc::new(ProviderRegistry::empty()),
        );
        let config = EfficiencyConfig {
            compression,
            ..EfficiencyConfig::default()
        };
        pipeline.efficiency = Arc::new(EfficiencyRuntime::new(config).expect("a valid policy"));
        pipeline
    }

    fn envelope() -> RequestEnvelope {
        RequestEnvelope {
            request_id: RequestId::new(),
            client_id: ClientId("client".into()),
            tenant_id: TenantId("tenant".into()),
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

    /// One tool result: 120 passing tests and a summary, which RTK cuts to a few lines.
    fn request() -> ConversationRequest {
        let passing = (0..120).fold(String::new(), |mut acc, i| {
            let _ = writeln!(acc, "test suite::case_{i:03} ... ok");
            acc
        });
        ConversationRequest {
            messages: vec![Message {
                role: Role::User,
                content: MessageContent::Blocks(vec![ContentBlock::ToolResult {
                    tool_use_id: "toolu_1".into(),
                    content: format!(
                        "running tests\n{passing}\ntest result: ok. 120 passed; 0 failed; 0 ignored\n"
                    ),
                    images: vec![],
                    is_error: false,
                    cache_control: None,
                }]),
            }],
            ..Default::default()
        }
    }

    async fn prepare(
        pipeline: &PipelineState,
        original: &ConversationRequest,
    ) -> (
        ConversationRequest,
        OptimizationReport,
        Option<CompressionMetrics>,
    ) {
        let mut report = OptimizationReport::default();
        let (operation, metrics) = prepare_operation(
            pipeline,
            Operation::Conversation(original.clone()),
            &envelope(),
            0,
            None,
            &mut report,
        )
        .await
        .expect("the operation is prepared");
        let Operation::Conversation(prepared) = operation else {
            panic!("a conversation stays a conversation");
        };
        (prepared, report, metrics)
    }

    fn json(request: &ConversationRequest) -> String {
        serde_json::to_string(request).unwrap()
    }

    // Plausible wrong impl refuted: a shadow run that hands the pipeline a changed request,
    // loses its outcome, records it as applied, or lets the `x-vkdg-tokens-saved` header claim
    // tokens that were never removed.
    #[tokio::test]
    async fn shadow_mode_records_what_would_be_removed_and_sends_the_request_unchanged() {
        let pipeline = pipeline_with(CompressionConfig {
            shadow: true,
            ..CompressionConfig::default()
        });
        let original = request();
        let (sent, report, metrics) = prepare(&pipeline, &original).await;
        assert_eq!(json(&sent), json(&original));
        let outcome = report.compression.expect("a shadow outcome is recorded");
        assert!(!outcome.applied);
        assert!(outcome.input_bytes_after < outcome.input_bytes_before);
        assert!(outcome.estimated_tokens_after < outcome.estimated_tokens_before);
        assert_eq!(outcome.by_class.len(), 1);
        assert_eq!(outcome.by_class[0].class, "test_output");
        assert!(
            metrics.is_none(),
            "nothing was saved, so nothing is advertised"
        );
    }

    // Plausible wrong impl refuted: a shadow flag that keeps measuring once compression is
    // enabled (the savings would be recorded as not applied), or applied compression that no
    // longer reports the tokens it removed.
    #[tokio::test]
    async fn enabled_compression_changes_the_request_and_reports_the_tokens_removed() {
        let pipeline = pipeline_with(CompressionConfig {
            enabled: true,
            shadow: true,
            ..CompressionConfig::default()
        });
        let original = request();
        let (sent, report, metrics) = prepare(&pipeline, &original).await;
        assert_ne!(json(&sent), json(&original));
        let outcome = report.compression.expect("an applied outcome is recorded");
        assert!(outcome.applied);
        assert_eq!(
            json(&sent).len() as u64,
            outcome.input_bytes_after,
            "the outcome describes the request that is sent"
        );
        let metrics = metrics.expect("a real change is advertised");
        assert!(metrics.estimated_tokens_removed > 0);
        assert_eq!(
            metrics.estimated_tokens_removed,
            outcome.estimated_tokens_before - outcome.estimated_tokens_after
        );
    }

    // Plausible wrong impl refuted: measuring by default, which would put a compression outcome
    // on every history row of a deployment that never asked for one.
    #[tokio::test]
    async fn the_default_policy_neither_changes_nor_measures_a_request() {
        let pipeline = pipeline_with(CompressionConfig::default());
        let original = request();
        let (sent, report, metrics) = prepare(&pipeline, &original).await;
        assert_eq!(json(&sent), json(&original));
        assert!(report.compression.is_none());
        assert!(metrics.is_none());
    }
}
