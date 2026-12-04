# vkdg-policy-compress

Context compression for conversation requests, written in Rust, with no knowledge of HTTP, credentials, routing or configuration. Every function is pure: the same request always produces the same bytes, which is what keeps a provider's prompt cache valid across turns.

It does two jobs. RTK shortens the text of single tool results (test logs, stack traces, file listings). Compaction drops or summarizes the oldest whole turns of a conversation. Nothing here runs unless the caller asks, and nothing here makes a network call.

## RTK: per tool result

```rust
let rtk = RtkCompressor::with_min_chars(500);
// None means "send it unchanged". Depends only on the text, the flag and the options.
let shorter: Option<String> = rtk.compress_tool_result(&content, is_error);
// Or walk a request, leaving the first `protected_prefix` messages exactly as sent.
let (req, report) = rtk.compress_from(req, protected_prefix);
```

The decision is per result: where it sits in the conversation, how long the conversation is and any budget play no part. A result seen again on the next turn comes out byte for byte the same.

Left alone, always:

- results flagged `is_error`, and anything shorter than `min_chars` characters (default 500)
- JSON, source code and unified diffs. Whitespace-only JSON minification is an explicit opt-in (`with_json_minification(true)`); keys, numbers and strings keep their exact text
- text that matches no known class, and text that already carries an `[rtk: N bytes removed]` marker, which is what makes a second pass a no-op
- anything a pack cannot shrink by at least 10%; a rewrite never grows a result

Every cut says how many bytes it removed, in the place it cut: `[rtk: 2240 bytes removed]`. Only `ToolResult` text is rewritten. User, assistant and system text, tool call inputs, images, ids and cache markers are never touched.

Packs keep what an agent acts on. The test-output pack drops only the lines of passing tests, so failures and panics stay verbatim. Stack traces keep the header, every `Caused by` line and the first and last frames of each run. Log-like packs keep lines that look like failures even from the middle of a cut. How much any of this saves depends on the output; `tests/fixtures.rs` prints a before and after table for synthetic fixtures:

```bash
cargo test -p vkdg-policy-compress --test fixtures -- --nocapture
```

## Compaction: oldest turns

A turn is one message, or an assistant message with tool calls plus every message that carries their results, parallel calls included. A cut falls between turns, never inside one, so no tool call or result is orphaned.

```rust
// Drop the oldest turns until the request fits. Err(BudgetExhausted) when no valid tail fits.
let plan = plan_truncation(&req, &TruncateOptions::new(max_tokens))?;
// Replace them with a summary the caller got from a model (this crate never calls one).
let plan = plan_summary(&req, &SummaryOptions::new(target_tokens, summary_tokens))?;
```

Plans are plain values (`Clone`, `Serialize`). `apply_truncation_in_place` and `apply_summary_in_place` replay a stored plan against a later, longer conversation: they check the span fingerprint and the turn boundaries before changing anything, and a refused plan leaves the request untouched.

A summary enters the conversation as one user message framed as untrusted data (`<earlier_conversation_summary untrusted="true">`), never as a system message. Control characters are stripped and the frame tags are neutralized, so summary text cannot close its own frame. `SUMMARIZER_INSTRUCTIONS` is the system prompt for the model call; the transcript to summarize is `SummaryPlan::transcript`.

## Invariants

- System-role messages in `messages` are never removed; `system` and `tools` are never edited
- The newest user message is never dropped, and a retained tail starts with a user message
- `protected_prefix` messages stay byte-identical (rounded up to a turn boundary)
- Token counts are estimates (`ceil(bytes / 4)`, 1000 per image), not tokenizer output

## Limitations

- Estimates are rough. A budget tuned to the byte is wrong for CJK text and for dense code.
- Plain truncation cannot cut inside a single long agent loop: with one user message and 200 tool calls there is no valid tail. Use a summary, which can cut between tool exchanges.
- A summary is model output. It can be wrong, and the crate can only refuse an empty or oversized one.
- Source-code detection is a line heuristic. It errs toward "code, leave it alone", so some compressible output goes unshortened.

## Focal test

```bash
cargo test -p vkdg-policy-compress
```

## Used by

`vkdg-http` (pipeline compression stage), `bin/vkdg`.
