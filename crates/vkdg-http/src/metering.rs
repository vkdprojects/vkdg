//! Token usage metering on the way out to the client.
//!
//! The meter reads the response the client actually receives, in the client's
//! dialect, so it covers every path (passthrough SSE, decoded provider streams,
//! JSON bodies, cache hits) with one parser and never depends on how a
//! provider was reached.
//!
//! Anthropic reports `usage.input_tokens` in `message_start` and a growing
//! `usage.output_tokens` in `message_delta`; `OpenAI` reports
//! `usage.prompt_tokens` / `completion_tokens` in the body or the final stream
//! chunk. Counts only grow, so the meter keeps the largest value seen per field.

use serde_json::Value;

/// Tokens a response reported. Zero means "not reported".
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TokenUsage {
    /// All input tokens, cached ones included.
    pub input: u64,
    pub output: u64,
    /// Part of `input` read from / written to the prompt cache (Anthropic).
    pub cache_read: u64,
    pub cache_write: u64,
}

impl TokenUsage {
    pub fn total(&self) -> u64 {
        self.input + self.output
    }

    pub fn billed(&self) -> vkdg_core::pricing::BilledTokens {
        vkdg_core::pricing::BilledTokens {
            input: self.input,
            cache_read: self.cache_read,
            cache_write: self.cache_write,
            output: self.output,
        }
    }
}

/// Tracks reported usage and logical completion without collecting SSE bodies.
#[derive(Debug, Default)]
pub struct UsageMeter {
    framer: vkdg_provider_sdk::SseFramer,
    json_body: Vec<u8>,
    sse: Option<bool>,
    state: MeterState,
}

#[derive(Debug, Default)]
struct MeterState {
    usage: TokenUsage,
    stop_reason: Option<String>,
    context_usage_pct: Option<f64>,
    end: crate::sse::StreamEnd,
    /// A streamed frame carried model output (see `is_content_delta`). Only
    /// streamed bodies ever set it.
    saw_content: bool,
}

const MAX_JSON_BODY: usize = 8 * 1024 * 1024;

impl UsageMeter {
    pub fn feed(&mut self, chunk: &[u8]) {
        if self.sse.is_none() {
            let Some(first) = chunk.iter().find(|b| !b.is_ascii_whitespace()) else {
                return;
            };
            self.sse = Some(!matches!(first, b'{' | b'['));
        }
        if self.sse == Some(false) {
            if self.json_body.len() + chunk.len() <= MAX_JSON_BODY {
                self.json_body.extend_from_slice(chunk);
            }
            return;
        }
        let state = &mut self.state;
        self.framer.push(chunk, |frame| match frame {
            Ok(frame) => {
                let value = serde_json::from_str::<Value>(&frame.data).ok();
                state.end.observe(frame.event, &frame.data, value.as_ref());
                if let Some(value) = value.as_ref() {
                    state.observe(value);
                    state.saw_content |= is_content_delta(value);
                }
            }
            Err(_) => state.end = crate::sse::StreamEnd::Failed,
        });
    }

    /// Flush reported usage, but never treat an unterminated SSE frame as a
    /// terminal event. A client can disconnect in the middle of `[DONE]`.
    pub fn finish(&mut self) -> TokenUsage {
        if self.sse == Some(true) {
            let state = &mut self.state;
            self.framer.finish(|frame| {
                if let Ok(frame) = frame {
                    if let Ok(value) = serde_json::from_str::<Value>(&frame.data) {
                        state.observe(&value);
                    }
                }
            });
        } else if let Ok(value) = serde_json::from_slice::<Value>(&self.json_body) {
            self.state.observe(&value);
        }
        self.state.usage
    }

    pub fn stop_reason(&self) -> Option<String> {
        self.state.stop_reason.clone()
    }

    pub fn context_usage_pct(&self) -> Option<f64> {
        self.state.context_usage_pct
    }

    /// Whether a streamed frame has carried model output yet: the moment the
    /// first content reached the client, as opposed to the first byte. A body
    /// that is not streamed never sets it.
    pub fn saw_content(&self) -> bool {
        self.state.saw_content
    }

    pub(crate) fn stream_end(&self) -> crate::sse::StreamEnd {
        self.state.end
    }
}

impl MeterState {
    fn observe(&mut self, value: &Value) {
        let usage = value
            .get("usage")
            .or_else(|| value.get("message").and_then(|m| m.get("usage")))
            .or_else(|| value.get("response").and_then(|r| r.get("usage")));
        if let Some(usage) = usage {
            let read = usage
                .get("cache_read_input_tokens")
                .and_then(Value::as_u64)
                .or_else(|| {
                    usage
                        .pointer("/prompt_tokens_details/cached_tokens")
                        .and_then(Value::as_u64)
                })
                .or_else(|| {
                    usage
                        .pointer("/input_tokens_details/cached_tokens")
                        .and_then(Value::as_u64)
                });
            let write = usage
                .get("cache_creation_input_tokens")
                .and_then(Value::as_u64);
            if let Some(n) = read {
                self.usage.cache_read = n;
            }
            if let Some(n) = write {
                self.usage.cache_write = n;
            }
            if let Some(n) = usage.get("prompt_tokens").and_then(Value::as_u64) {
                self.usage.input = n.saturating_add(self.usage.cache_write);
            } else if let Some(n) = usage.get("input_tokens").and_then(Value::as_u64) {
                self.usage.input = if usage.get("input_tokens_details").is_some() {
                    n
                } else {
                    n.saturating_add(self.usage.cache_read)
                        .saturating_add(self.usage.cache_write)
                };
            }
            if let Some(n) = usage
                .get("output_tokens")
                .or_else(|| usage.get("completion_tokens"))
                .and_then(Value::as_u64)
            {
                self.usage.output = n;
            }
        }
        let stop = value
            .pointer("/delta/stop_reason")
            .and_then(Value::as_str)
            .or_else(|| {
                value
                    .get("choices")
                    .and_then(Value::as_array)
                    .and_then(|choices| {
                        choices
                            .iter()
                            .find_map(|c| c.get("finish_reason").and_then(Value::as_str))
                    })
            })
            .or_else(|| value.get("stop_reason").and_then(Value::as_str));
        if let Some(stop) = stop.filter(|s| !s.is_empty()) {
            self.stop_reason = Some(stop.to_owned());
        }
        if value.get("type").and_then(Value::as_str) == Some("vkdg_context_usage") {
            self.context_usage_pct = value.get("pct").and_then(Value::as_f64);
        }
    }
}

/// Whether a streamed frame carries model output: a text, reasoning or
/// tool-call fragment, in the Anthropic, `OpenAI` chat or `OpenAI` responses
/// dialect. Frames that announce, close or account for the message
/// (`message_start`, an empty role delta, usage, `[DONE]`) do not, which is why
/// the first-content time is not the first-byte time.
fn is_content_delta(value: &Value) -> bool {
    let text = |v: Option<&Value>| v.and_then(Value::as_str).is_some_and(|s| !s.is_empty());
    match value.get("type").and_then(Value::as_str) {
        Some("content_block_delta") => value.get("delta").is_some_and(|d| {
            text(d.get("text")) || text(d.get("thinking")) || text(d.get("partial_json"))
        }),
        Some(
            "response.output_text.delta"
            | "response.refusal.delta"
            | "response.reasoning_text.delta"
            | "response.reasoning_summary_text.delta"
            | "response.function_call_arguments.delta",
        ) => text(value.get("delta")),
        _ => value
            .get("choices")
            .and_then(Value::as_array)
            .is_some_and(|choices| {
                choices.iter().filter_map(|c| c.get("delta")).any(|d| {
                    text(d.get("content"))
                        || text(d.get("reasoning_content"))
                        || text(d.get("reasoning"))
                        || d.get("tool_calls")
                            .and_then(Value::as_array)
                            .is_some_and(|calls| !calls.is_empty())
                })
            }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meter(chunks: &[&str]) -> TokenUsage {
        let mut m = UsageMeter::default();
        for c in chunks {
            m.feed(c.as_bytes());
        }
        m.finish()
    }

    #[test]
    fn anthropic_stream_sums_start_input_and_final_output() {
        let u = meter(&[
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":12,\"cache_read_input_tokens\":100,\"output_tokens\":1}}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\"}\n\n",
            // Split mid-line across chunks.
            "event: message_delta\ndata: {\"type\":\"message_delta\",\"usage\":{\"output_",
            "tokens\":42}}\n\n",
        ]);
        assert_eq!(
            u,
            TokenUsage {
                input: 112,
                output: 42,
                cache_read: 100,
                ..TokenUsage::default()
            }
        );
    }

    #[test]
    fn openai_stream_final_chunk_and_done() {
        let u = meter(&[
            "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":7,\"completion_tokens\":3}}\n\n",
            "data: [DONE]\n\n",
        ]);
        assert_eq!(
            u,
            TokenUsage {
                input: 7,
                output: 3,
                ..TokenUsage::default()
            }
        );
    }

    #[test]
    fn json_bodies_in_both_dialects() {
        assert_eq!(
            meter(&["{\"usage\":{\"input_tokens\":5,", "\"output_tokens\":9}}"]),
            TokenUsage {
                input: 5,
                output: 9,
                ..TokenUsage::default()
            }
        );
        assert_eq!(
            meter(&["{\"usage\":{\"prompt_tokens\":2,\"completion_tokens\":4}}"]),
            TokenUsage {
                input: 2,
                output: 4,
                ..TokenUsage::default()
            }
        );
    }

    // A client that disconnects mid-stream is still charged for what it got.
    #[test]
    fn partial_stream_reports_usage_seen_so_far() {
        let mut m = UsageMeter::default();
        m.feed(
            b"data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":30}}}\n",
        );
        assert_eq!(
            m.finish(),
            TokenUsage {
                input: 30,
                output: 0,
                ..TokenUsage::default()
            }
        );
    }

    #[test]
    fn unrelated_or_broken_bodies_report_zero() {
        assert_eq!(
            meter(&["{\"error\":{\"message\":\"x\"}}"]),
            TokenUsage::default()
        );
        assert_eq!(meter(&["not json"]), TokenUsage::default());
        assert_eq!(meter(&[]), TokenUsage::default());
    }
}

#[cfg(test)]
mod openai_cache_tests {
    use super::*;

    fn meter(chunks: &[&str]) -> TokenUsage {
        let mut m = UsageMeter::default();
        for c in chunks {
            m.feed(c.as_bytes());
        }
        m.finish()
    }

    // Refutes: treating the OpenAI shape like the Anthropic one. `prompt_tokens`
    // already counts the cached tokens, so adding a cache read on top bills them twice,
    // and ignoring `prompt_tokens_details.cached_tokens` bills them at the full price.
    // Cache creation is outside `prompt_tokens` (the gateway's own extension field).
    #[test]
    fn openai_usage_reads_cached_tokens_without_double_counting() {
        let u = meter(&[
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":112,\"completion_tokens\":3,\"total_tokens\":115,\"prompt_tokens_details\":{\"cached_tokens\":100},\"cache_creation_input_tokens\":20}}\n\n",
            "data: [DONE]\n\n",
        ]);
        assert_eq!(
            u,
            TokenUsage {
                input: 132,
                output: 3,
                cache_read: 100,
                cache_write: 20,
            }
        );
    }

    // Same shape in a non-streaming body.
    #[test]
    fn openai_json_body_reads_cached_tokens() {
        let u = meter(&[
            "{\"usage\":{\"prompt_tokens\":50,\"completion_tokens\":1,\"prompt_tokens_details\":{\"cached_tokens\":40}}}",
        ]);
        assert_eq!(
            u,
            TokenUsage {
                input: 50,
                output: 1,
                cache_read: 40,
                cache_write: 0,
            }
        );
    }
}

#[cfg(test)]
mod first_content_tests {
    use super::*;

    // Refutes: counting the message announcement, an empty role or text delta,
    // a signature, a usage frame or a finish chunk as the first token, and
    // missing reasoning, tool-call or OpenAI Responses output.
    #[test]
    fn only_model_output_frames_count_as_content() {
        let cases: &[(&str, &str, bool)] = &[
            (
                "anthropic message_start",
                r#"{"type":"message_start","message":{"usage":{"input_tokens":3}}}"#,
                false,
            ),
            (
                "anthropic empty text delta",
                r#"{"type":"content_block_delta","delta":{"type":"text_delta","text":""}}"#,
                false,
            ),
            (
                "anthropic text delta",
                r#"{"type":"content_block_delta","delta":{"type":"text_delta","text":"Hi"}}"#,
                true,
            ),
            (
                "anthropic thinking delta",
                r#"{"type":"content_block_delta","delta":{"type":"thinking_delta","thinking":"hm"}}"#,
                true,
            ),
            (
                "anthropic tool json delta",
                r#"{"type":"content_block_delta","delta":{"type":"input_json_delta","partial_json":"{\"a\""}}"#,
                true,
            ),
            (
                "anthropic empty tool json delta",
                r#"{"type":"content_block_delta","delta":{"type":"input_json_delta","partial_json":""}}"#,
                false,
            ),
            (
                "anthropic thinking signature",
                r#"{"type":"content_block_delta","delta":{"type":"signature_delta","signature":"abc"}}"#,
                false,
            ),
            (
                "anthropic message_delta usage",
                r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":4}}"#,
                false,
            ),
            (
                "openai role chunk",
                r#"{"choices":[{"delta":{"role":"assistant","content":""}}]}"#,
                false,
            ),
            (
                "openai text",
                r#"{"choices":[{"delta":{"content":"Hi"}}]}"#,
                true,
            ),
            (
                "openai reasoning",
                r#"{"choices":[{"delta":{"reasoning_content":"hm"}}]}"#,
                true,
            ),
            (
                "openai tool call",
                r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"name":"f"}}]}}]}"#,
                true,
            ),
            (
                "openai empty tool calls",
                r#"{"choices":[{"delta":{"tool_calls":[]}}]}"#,
                false,
            ),
            (
                "openai finish",
                r#"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#,
                false,
            ),
            (
                "openai usage only",
                r#"{"choices":[],"usage":{"prompt_tokens":7,"completion_tokens":3}}"#,
                false,
            ),
            (
                "responses created",
                r#"{"type":"response.created","response":{"id":"r"}}"#,
                false,
            ),
            (
                "responses text delta",
                r#"{"type":"response.output_text.delta","delta":"Hi"}"#,
                true,
            ),
            (
                "responses empty delta",
                r#"{"type":"response.output_text.delta","delta":""}"#,
                false,
            ),
        ];
        for (label, frame, expected) in cases {
            let mut m = UsageMeter::default();
            m.feed(format!("data: {frame}\n\n").as_bytes());
            assert_eq!(m.saw_content(), *expected, "{label}");
        }
    }

    // Refutes: a frame counted before its last byte arrived, and a body that
    // was never streamed reporting a first token.
    #[test]
    fn a_frame_counts_once_complete_and_a_json_body_never_counts() {
        let mut m = UsageMeter::default();
        m.feed(b"data: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"te");
        assert!(!m.saw_content(), "half a frame");
        m.feed(b"xt\":\"Hi\"}}\n\n");
        assert!(m.saw_content());

        let mut json = UsageMeter::default();
        json.feed(
            br#"{"content":[{"type":"text","text":"Hi"}],"choices":[{"delta":{"content":"Hi"}}]}"#,
        );
        json.finish();
        assert!(!json.saw_content());
    }
}
