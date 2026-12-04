# vkdg-policy-compress

Context compression for conversation requests, written in Rust, with no knowledge of HTTP, credentials, routing or configuration. Every function is pure: the same request always produces the same bytes, which is what keeps a provider's prompt cache valid across turns.

It does three jobs. RTK shortens the text of single tool results (test logs, build logs, stack traces, file listings, search output). Compaction drops or summarizes the oldest whole turns of a conversation. Accounting says what the tool results of a request are made of. Nothing here runs unless the caller asks, and nothing here makes a network call.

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
- JSON, source code and unified diffs (`git diff`, `git log -p`). Whitespace-only JSON minification is an explicit opt-in (`with_json_minification(true)`); keys, numbers and strings keep their exact text
- text that already carries an `[rtk: N bytes removed]` marker, which is what makes a second pass a no-op
- anything a pack cannot shrink by at least 10%; a rewrite never grows a result

Before a result is classified, ANSI colour codes are removed and a line that redraws itself with carriage returns (a progress bar) is reduced to its last frame, so coloured test output is still recognised and a coloured diff is still protected. A line longer than 16 KiB keeps its first 8 KiB and last 2 KiB. Text that matches no known class is only tidied this way, plus runs of ten or more identical lines collapse to the first of them; nothing else about it changes.

Every cut says how many bytes it removed, in the place it cut: `[rtk: 2240 bytes removed]`, and the figures add up: what is kept plus what the markers claim is exactly the original length. Only `ToolResult` text is rewritten. User, assistant and system text, tool call inputs, images, ids and cache markers are never touched.

Packs keep what an agent acts on, and the first and last lines of every output:

| Class | What goes |
| --- | --- |
| test output (`cargo test`, `go test`, `pytest`, `jest`) | the lines of passing tests and the build progress before them; failures, panics and summaries stay verbatim |
| build and install logs (`cargo build`, `npm install`, `pip install`, `go build`) | progress lines (`Compiling`, `Downloaded`, a deprecation warning per package); warnings, errors and summaries stay verbatim |
| command output (`$ cmd` transcripts) | the middle, except every line that looks like a failure; a failure repeated six times in a row is kept once |
| search output (`grep -rn`, `rg -n`) | hits beyond the first 25 lines and the last 10, except three hits per file up to 40 lines, so each early file still shows up; grep's own failure messages stay |
| file listings (`find`, `tree`) | paths beyond the first 30 and the last 10; a `Permission denied` line stays |
| `git log` (default and `--oneline`) | all but the newest 20 and the oldest 3 commits |
| stack traces, `tsc`, ESLint, docker logs, `git status`, `npm audit`, hex dumps | see each pack; `tsc` and ESLint also keep the first error of every other code or rule |

How much any of this saves depends on the output. `tests/fixtures.rs` and `tests/agent_output.rs` print a before and after table for synthetic fixtures (generated output of that shape, not real traffic):

```bash
cargo test -p vkdg-policy-compress --test fixtures --test agent_output -- --nocapture
```

## Accounting: what a result is made of

```rust
// A bounded sample (the first 4 KiB and the last 1 KiB), one pass over its lines. Never reads the middle of a long text.
let class: ResultClass = classify_result(&content);
let name: &str = class.as_str(); // log, test_output, source_code, json, diff, error, text, other
```

An estimate for reporting: it need not agree with what RTK decides about the same text. `estimate_text_tokens(bytes)` prices one result with the same `ceil(bytes / 4)` the request estimators use.

## Not used by the gateway: Caveman

`CavemanCompressor` strips filler phrases from user and assistant prose. No efficiency policy calls it: prose is a small share of an agent prompt, so there is little to gain, and rewriting what a person or a model said risks changing its meaning. It stays available for a caller that chooses it.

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
- Class detection reads line signatures, so output from a tool it does not know (`ls -R`, a custom CLI) is only tidied, not shortened. A line that starts with a build status word (`Compiling ...`) counts as progress wherever it appears in a build log.
- A cut is lossy even when it is annotated. A model that needs a hit RTK dropped from a long search has to run the search again, narrower; the marker only says how many bytes are missing.
- Lines over 16 KiB are cut whatever they hold: a minified bundle read in one line keeps its ends only.

## Focal test

```bash
cargo test -p vkdg-policy-compress
```

## Used by

`vkdg-http` (pipeline compression stage), `bin/vkdg`.
