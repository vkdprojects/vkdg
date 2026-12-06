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
//!
//! Cache writes arrive as a total (`cache_creation_input_tokens`) and, from
//! Anthropic, split by lifetime in `usage.cache_creation`. The gateway repeats
//! that object in the `OpenAI` dialect, so the split survives translation. A
//! usage object that leaves a field out leaves what an earlier one reported in
//! place, and a lifetime nobody reported stays `None`: never a zero.

use serde_json::Value;

/// Tokens a response reported. Zero means "not reported", except for the cache
/// write lifetimes, where `None` does.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TokenUsage {
    /// All input tokens, cached ones included.
    pub input: u64,
    pub output: u64,
    /// Part of `input` read from / written to the prompt cache (Anthropic).
    /// `cache_write` is the total over every lifetime.
    pub cache_read: u64,
    pub cache_write: u64,
    /// Part of `cache_write` the response said it wrote with the 5-minute
    /// lifetime. `None` = it did not say, which is not a reported 0.
    pub cache_write_5m: Option<u64>,
    /// Part of `cache_write` written with the 1-hour lifetime; `None` as above.
    pub cache_write_1h: Option<u64>,
}

impl TokenUsage {
    pub fn total(&self) -> u64 {
        self.input.saturating_add(self.output)
    }

    pub fn billed(&self) -> vkdg_core::pricing::BilledTokens {
        vkdg_core::pricing::BilledTokens {
            input: self.input,
            cache_read: self.cache_read,
            cache_write: self.cache_write,
            cache_write_5m: self.cache_write_5m,
            cache_write_1h: self.cache_write_1h,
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
            let (five_minute_tokens, hourly) = cache_write_lifetimes(usage);
            if let Some(n) = read {
                self.usage.cache_read = n;
            }
            if let Some(n) = write {
                self.usage.cache_write = n;
            }
            // A usage object that leaves a lifetime out keeps what an earlier one said.
            self.usage.cache_write_5m = five_minute_tokens.or(self.usage.cache_write_5m);
            self.usage.cache_write_1h = hourly.or(self.usage.cache_write_1h);
            // The total counts every lifetime, so it is never below the parts
            // reported for it: `input` below includes the writes and must not miss any.
            let attributed = self
                .usage
                .cache_write_5m
                .unwrap_or(0)
                .saturating_add(self.usage.cache_write_1h.unwrap_or(0));
            self.usage.cache_write = self.usage.cache_write.max(attributed);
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

/// The cache writes by lifetime a usage object reports: Anthropic's
/// `cache_creation.ephemeral_5m_input_tokens` and `ephemeral_1h_input_tokens`,
/// which the gateway repeats in the `OpenAI` dialect. A lifetime the object does
/// not carry (or carries as anything but a count) is `None`.
fn cache_write_lifetimes(usage: &Value) -> (Option<u64>, Option<u64>) {
    let by_lifetime = usage.get("cache_creation");
    let tokens = |key: &str| by_lifetime.and_then(|c| c.get(key)).and_then(Value::as_u64);
    (
        tokens("ephemeral_5m_input_tokens"),
        tokens("ephemeral_1h_input_tokens"),
    )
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
                ..TokenUsage::default()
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
                ..TokenUsage::default()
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

#[cfg(test)]
mod cache_write_lifetime_tests {
    use bytes::Bytes;
    use vkdg_core::pricing::{CacheWriteSplit, ModelPrice, PriceSnapshot};
    use vkdg_core::{ApiType, RequestId};
    use vkdg_operations::{StreamContext, WireFormat};

    use super::*;

    fn meter(chunks: &[&str]) -> TokenUsage {
        let mut m = UsageMeter::default();
        for c in chunks {
            m.feed(c.as_bytes());
        }
        m.finish()
    }

    /// One byte per chunk: where a frame, a key or a number is cut must not change what is read.
    fn meter_bytewise(body: &str) -> TokenUsage {
        let mut m = UsageMeter::default();
        for byte in body.as_bytes() {
            m.feed(std::slice::from_ref(byte));
        }
        m.finish()
    }

    /// SSE `data:` frames, as an upstream or the encoders write them.
    fn sse(frames: &[&str]) -> String {
        use std::fmt::Write as _;
        frames.iter().fold(String::new(), |mut body, frame| {
            let _ = write!(body, "data: {frame}\n\n");
            body
        })
    }

    const START: &str = r#"{"type":"message_start","message":{"usage":{"input_tokens":12,"cache_read_input_tokens":100,"cache_creation_input_tokens":90,"cache_creation":{"ephemeral_5m_input_tokens":60,"ephemeral_1h_input_tokens":30},"output_tokens":1}}}"#;
    const OUTPUT_ONLY: &str = r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":42}}"#;

    /// What `START` then `OUTPUT_ONLY` mean: 12 fresh + 100 read + 90 written (60 for 5 minutes,
    /// 30 for an hour) and 42 out.
    fn mixed() -> TokenUsage {
        TokenUsage {
            input: 202,
            output: 42,
            cache_read: 100,
            cache_write: 90,
            cache_write_5m: Some(60),
            cache_write_1h: Some(30),
        }
    }

    // Refutes: an output-only message_delta wiping (or zeroing) the split the start reported,
    // a split read from the wrong keys, and the cut of a frame, key or number mattering.
    #[test]
    fn the_split_survives_an_output_only_delta_wherever_the_bytes_are_cut() {
        let body = sse(&[START, OUTPUT_ONLY]);
        assert_eq!(meter(&[&body]), mixed());
        assert_eq!(meter_bytewise(&body), mixed());
    }

    // Refutes: a cumulative usage object that restates one lifetime replacing or clearing the
    // other, and a total reported above its parts being clipped to them: the 20 the parts do
    // not explain must stay visible as unattributed.
    #[test]
    fn a_later_usage_object_replaces_only_the_lifetimes_it_carries() {
        let delta = r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"cache_creation_input_tokens":150,"cache_creation":{"ephemeral_1h_input_tokens":70},"output_tokens":9}}"#;
        let u = meter(&[&sse(&[START, delta])]);
        assert_eq!(
            (u.cache_write, u.cache_write_5m, u.cache_write_1h),
            (150, Some(60), Some(70))
        );
        assert_eq!(
            u.billed().cache_write_split(),
            CacheWriteSplit {
                five_minute: 60,
                one_hour: 70,
                unspecified: 20,
            }
        );
    }

    // Refutes: defaulting an unreported lifetime to zero (which prices "none was 5-minute" as a
    // fact), reading a non-count as one, and dropping a reported zero as if it were unsaid.
    #[test]
    fn unreported_lifetimes_stay_none_and_reported_zeros_stay_zero() {
        let body = |usage: &str| format!(r#"{{"type":"message","usage":{usage}}}"#);
        let cases = [
            (
                r#"{"input_tokens":5,"cache_creation_input_tokens":40}"#,
                (40, None, None),
            ),
            (r#"{"input_tokens":5}"#, (0, None, None)),
            (
                r#"{"input_tokens":5,"cache_creation_input_tokens":40,"cache_creation":null}"#,
                (40, None, None),
            ),
            (
                r#"{"input_tokens":5,"cache_creation_input_tokens":40,"cache_creation":{"ephemeral_1h_input_tokens":"40"}}"#,
                (40, None, None),
            ),
            (
                r#"{"input_tokens":5,"cache_creation_input_tokens":40,"cache_creation":{"ephemeral_1h_input_tokens":-1}}"#,
                (40, None, None),
            ),
            (
                r#"{"input_tokens":5,"cache_creation_input_tokens":40,"cache_creation":{"ephemeral_1h_input_tokens":1.5}}"#,
                (40, None, None),
            ),
            (
                r#"{"input_tokens":5,"cache_creation_input_tokens":40,"cache_creation":{"ephemeral_1h_input_tokens":40}}"#,
                (40, None, Some(40)),
            ),
            (
                r#"{"input_tokens":5,"cache_creation_input_tokens":0,"cache_creation":{"ephemeral_5m_input_tokens":0,"ephemeral_1h_input_tokens":0}}"#,
                (0, Some(0), Some(0)),
            ),
        ];
        for (usage, (write, five, hour)) in cases {
            let u = meter(&[&body(usage)]);
            assert_eq!(
                (u.cache_write, u.cache_write_5m, u.cache_write_1h),
                (write, five, hour),
                "{usage}"
            );
            assert_eq!(meter_bytewise(&body(usage)), u, "{usage}");
        }
    }

    // Refutes: a total that stays at zero while the split says 100 (both the row's write count
    // and `input` short by what was written), and the split added on top of a total that
    // already holds it.
    #[test]
    fn a_split_without_its_total_raises_the_total_and_a_split_within_it_does_not() {
        let alone = meter(&[
            r#"{"usage":{"input_tokens":10,"cache_creation":{"ephemeral_5m_input_tokens":60,"ephemeral_1h_input_tokens":40}}}"#,
        ]);
        assert_eq!((alone.cache_write, alone.input), (100, 110));
        let within = meter(&[
            r#"{"usage":{"input_tokens":10,"cache_creation_input_tokens":100,"cache_creation":{"ephemeral_5m_input_tokens":60,"ephemeral_1h_input_tokens":40}}}"#,
        ]);
        assert_eq!((within.cache_write, within.input), (100, 110));
    }

    // Refutes: the OpenAI-dialect usage the gateway writes losing the split in a stream or a
    // body (a translated client's response would then bill every write at 5 minutes).
    #[test]
    fn openai_usage_carries_the_split_in_a_stream_and_in_a_body() {
        let usage = r#""usage":{"prompt_tokens":112,"completion_tokens":42,"prompt_tokens_details":{"cached_tokens":100},"cache_creation_input_tokens":90,"cache_creation":{"ephemeral_5m_input_tokens":60,"ephemeral_1h_input_tokens":30}}"#;
        let stream = sse(&[&format!(r#"{{"choices":[],{usage}}}"#), "[DONE]"]);
        let body = format!(r#"{{"choices":[{{"message":{{"content":"x"}}}}],{usage}}}"#);
        assert_eq!(meter_bytewise(&stream), mixed());
        assert_eq!(meter_bytewise(&body), mixed());
    }

    // Refutes: summing with plain `+` (a debug-build panic, a release-build wrap to a small
    // number), and a count past u64 being wrapped or read as something else instead of ignored.
    #[test]
    fn counts_at_the_limit_saturate_through_the_meter_and_the_price() {
        let max = u64::MAX;
        let body = format!(
            r#"{{"usage":{{"input_tokens":{max},"output_tokens":{max},"cache_read_input_tokens":{max},"cache_creation_input_tokens":{max},"cache_creation":{{"ephemeral_5m_input_tokens":{max},"ephemeral_1h_input_tokens":{max}}}}}}}"#
        );
        let u = meter(&[&body]);
        assert_eq!(
            u,
            TokenUsage {
                input: max,
                output: max,
                cache_read: max,
                cache_write: max,
                cache_write_5m: Some(max),
                cache_write_1h: Some(max),
            }
        );
        assert_eq!(u.total(), max);
        let price = ModelPrice::new("m", 3_000_000, 15_000_000);
        assert_eq!(price.cost_microdollars(u.billed()), max);

        let past = meter(&[
            r#"{"usage":{"input_tokens":1,"output_tokens":18446744073709551616,"cache_creation":{"ephemeral_1h_input_tokens":18446744073709551616}}}"#,
        ]);
        assert_eq!((past.input, past.output, past.cache_write_1h), (1, 0, None));
    }

    // Refutes: costing a metered response with the lifetimes lost or counted twice.
    #[test]
    fn a_metered_mixed_lifetime_response_costs_each_write_at_its_own_rate() {
        let price = ModelPrice::new("m", 3_000_000, 15_000_000);
        let u = meter(&[&sse(&[START, OUTPUT_ONLY])]);
        // 12 fresh x $3 + 100 reads x $0.30 + 60 x $3.75 + 30 x $6 + 42 out x $15, per million.
        assert_eq!(
            price.cost_microdollars(u.billed()),
            36 + 30 + 225 + 180 + 630
        );
        assert_eq!(price.snapshot().cost_microdollars(u.billed()), 1_101);
        // The same response without its split is the old estimate: every write at 1.25x
        // (337.5 for the 90, 405 with the hour at 2x), rounded up as a whole.
        let unsplit = TokenUsage {
            cache_write_5m: None,
            cache_write_1h: None,
            ..u
        };
        assert_eq!(price.cost_microdollars(unsplit.billed()), 1_034);
    }

    fn upstream_stream() -> String {
        sse(&[
            START,
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hi"}}"#,
            r#"{"type":"content_block_stop","index":0}"#,
            OUTPUT_ONLY,
            r#"{"type":"message_stop"}"#,
        ])
    }

    const UPSTREAM_BODY: &str = r#"{"id":"msg_1","type":"message","role":"assistant","model":"claude-x","content":[{"type":"text","text":"Hi"}],"stop_reason":"end_turn","usage":{"input_tokens":12,"output_tokens":42,"cache_read_input_tokens":100,"cache_creation_input_tokens":90,"cache_creation":{"ephemeral_5m_input_tokens":60,"ephemeral_1h_input_tokens":30}}}"#;

    /// What the relay does to an Anthropic stream for `client`: decode to events, encode again.
    fn translated_stream(upstream: &str, client: &ApiType) -> String {
        let mut decoder = vkdg_provider_sdk::sse_decoder_for(WireFormat::AnthropicMessages);
        let request_id = RequestId::new();
        let ctx = StreamContext {
            model: "m",
            request_id: &request_id,
        };
        let mut encoder = vkdg_operations::stream_encoder_for(client, &ctx);
        let mut out = Vec::new();
        for chunk in upstream.as_bytes().chunks(7) {
            for event in decoder.feed(Bytes::copy_from_slice(chunk)) {
                out.extend(encoder.encode(&event));
            }
        }
        for event in decoder.finish() {
            out.extend(encoder.encode(&event));
        }
        out.extend(encoder.finish());
        String::from_utf8(out).expect("encoders write UTF-8")
    }

    /// The same for a complete body.
    fn translated_body(upstream: &str, client: &ApiType) -> String {
        let events =
            vkdg_provider_sdk::json_decoder_for(WireFormat::AnthropicMessages)(upstream.as_bytes())
                .expect("a valid Anthropic message");
        let request_id = RequestId::new();
        let ctx = StreamContext {
            model: "m",
            request_id: &request_id,
        };
        let mut encoder = vkdg_operations::json_encoder_for(client, &ctx);
        for event in &events {
            encoder.push(event);
        }
        String::from_utf8(encoder.finish().expect("encodable")).expect("encoders write UTF-8")
    }

    // Refutes: the translated response losing what the direct one reports (a client of the other
    // dialect, or an Anthropic client behind the decoder, billed every write at 5 minutes), in a
    // stream or in a body, and the two dialects disagreeing about what was written.
    #[test]
    fn the_split_survives_translation_to_either_dialect_in_streams_and_bodies() {
        let stream = upstream_stream();
        assert_eq!(meter(&[&stream]), mixed(), "stream, untranslated");
        assert_eq!(meter(&[UPSTREAM_BODY]), mixed(), "body, untranslated");
        for client in [ApiType::AnthropicMessages, ApiType::OpenAiChatCompletions] {
            assert_eq!(
                meter_bytewise(&translated_stream(&stream, &client)),
                mixed(),
                "stream to {client:?}"
            );
            assert_eq!(
                meter_bytewise(&translated_body(UPSTREAM_BODY, &client)),
                mixed(),
                "body to {client:?}"
            );
        }
    }

    // Refutes: a snapshot whose JSON drifts from the documented fields (a renamed or dropped
    // rate), which would leave the rates a history row was costed with unreadable by the
    // console, and a snapshot that does not read back as written.
    #[test]
    fn a_price_snapshot_is_written_and_read_back_with_its_documented_fields() {
        let snapshot =
            ModelPrice::new_with_cache_read("claude-opus-5-5", 4_000_000, 20_000_000, 200_000)
                .snapshot();
        let json = serde_json::to_value(&snapshot).expect("plain owned data serializes");
        assert_eq!(
            json,
            serde_json::json!({
                "pattern": "claude-opus-5-5",
                "input_per_mtok": 4_000_000,
                "output_per_mtok": 20_000_000,
                "cache_read_per_mtok": 200_000,
                "cache_write_5m_per_mtok": 5_000_000,
                "cache_write_1h_per_mtok": 8_000_000,
                "revision": "ttl-v1:c75122b4588987bd",
            })
        );
        assert_eq!(
            serde_json::from_value::<PriceSnapshot>(json).expect("reads back"),
            snapshot
        );
    }
}
