//! Deterministic fixtures: what RTK and compaction save on synthetic tool output, what they must
//! never touch, and that a conversation compresses identically from one turn to the next.
//!
//! The numbers asserted here are floors for these synthetic inputs, not promises about real
//! traffic. Run with `--nocapture` to print the comparison table.

use std::collections::HashSet;
use std::fmt::Write as _;

use vkdg_operations::{ContentBlock, ConversationRequest, Message, MessageContent, Role};
use vkdg_policy_compress::{
    apply_summary, apply_truncation, apply_truncation_in_place, estimate_request_tokens,
    plan_summary, plan_truncation, Compressor, RtkCompressor, SummaryOptions, TruncateOptions,
};

/// `f(0)`, `f(1)`, ... `f(count - 1)` concatenated.
fn repeat(count: usize, f: impl Fn(usize) -> String) -> String {
    let mut out = String::new();
    for index in 0..count {
        out.push_str(&f(index));
    }
    out
}

// ── fixtures ────────────────────────────────────────────────────────────────

fn cargo_output(seed: usize) -> String {
    let mut out = String::from("running 151 tests\n");
    for i in 0..150 {
        let _ = writeln!(out, "test mod_{seed}::case_{i:03} ... ok");
    }
    let _ = write!(
        out,
        "test mod_{seed}::broken_parse ... FAILED\n\nfailures:\n\n---- mod_{seed}::broken_parse stdout ----\nthread 'mod_{seed}::broken_parse' panicked at src/parse.rs:42:9:\nassertion `left == right` failed\n  left: \"a\"\n right: \"b\"\n\nfailures:\n    mod_{seed}::broken_parse\n\ntest result: FAILED. 150 passed; 1 failed; 0 ignored\n"
    );
    out
}

fn tsc_output() -> String {
    let mut out = String::from("Starting compilation in watch mode...\n");
    for i in 0..120 {
        let _ = write!(
            out,
            "src/feature{i}/file{i}.ts({},{}): error TS2322: Type 'string' is not assignable to type 'number'.\n  The expected type comes from property 'count' which is declared here on type 'Props'\n",
            i % 90 + 1,
            i % 40 + 1
        );
    }
    out.push_str("\nFound 120 errors in 120 files.\n");
    out
}

fn java_trace() -> String {
    let mut out = String::from(
        "Exception in thread \"main\" java.lang.IllegalStateException: pool exhausted\n",
    );
    for i in 0..60 {
        let _ = writeln!(
            out,
            "\tat com.example.service.Worker.step{i}(Worker.java:{})",
            100 + i
        );
    }
    out.push_str("Caused by: java.sql.SQLTransientConnectionException: connection timed out\n");
    for i in 0..40 {
        let _ = writeln!(
            out,
            "\tat org.pool.Connection.acquire{i}(Connection.java:{})",
            20 + i
        );
    }
    out
}

fn python_traceback() -> String {
    let mut out = String::from("Traceback (most recent call last):\n");
    for i in 0..40 {
        let _ = write!(
            out,
            "  File \"/app/services/module_{i}.py\", line {}, in handler_{i}\n    return next_handler_{i}(request, context)\n",
            10 + i
        );
    }
    out.push_str("KeyError: 'session_id'\n");
    out
}

fn docker_logs() -> String {
    let mut out = String::new();
    for i in 0..150 {
        let _ = writeln!(
            out,
            "web-1     | 2024-06-01T10:{:02}:00Z GET /api/items/{i} 200 12ms",
            i % 60
        );
        let _ = writeln!(
            out,
            "db-1      | 2024-06-01T10:{:02}:01Z checkpoint {i} complete",
            i % 60
        );
        let _ = writeln!(
            out,
            "worker-1  | 2024-06-01T10:{:02}:02Z job {i} finished in 31ms",
            i % 60
        );
        if i == 70 {
            out.push_str(
                "db-1      | 2024-06-01T10:10:01Z ERROR: deadlock detected on relation orders\n",
            );
        }
    }
    out
}

fn git_status() -> String {
    let mut out = String::from("On branch feature/compression\nChanges not staged for commit:\n  (use \"git add <file>...\" to update what will be committed)\n");
    for i in 0..80 {
        let _ = writeln!(
            out,
            "\tmodified:   crates/vkdg-core/src/module_{i:02}/mod.rs"
        );
    }
    out.push_str(
        "\nUntracked files:\n  (use \"git add <file>...\" to include in what will be committed)\n",
    );
    for i in 0..40 {
        let _ = writeln!(out, "\ttarget/debug/build/artifact_{i:02}.o");
    }
    out.push_str("\nno changes added to commit (use \"git add\" and/or \"git commit -a\")\n");
    out
}

fn file_list() -> String {
    repeat(400, |i| {
        format!(
            "./packages/pkg{:03}/src/components/widget{i}/index.ts\n",
            i % 40
        )
    })
}

fn eslint_output() -> String {
    let mut out = String::new();
    for file in 0..8 {
        let _ = writeln!(out, "/work/src/components/file{file}.tsx");
        for n in 0..15 {
            let _ = writeln!(
                out,
                "  {}:{}  error  'value{n}' is assigned a value but never used  @typescript-eslint/no-unused-vars",
                n + 3,
                n % 7 + 1
            );
        }
        out.push('\n');
    }
    out.push_str("✖ 120 problems (120 errors, 0 warnings)\n");
    out
}

fn command_output() -> String {
    let mut out = String::from("$ npm run build\n");
    for i in 0..300 {
        if i == 150 {
            out.push_str("ERROR in ./src/app.js Module not found: Can't resolve './missing'\n");
        } else {
            let _ = writeln!(
                out,
                "[build] processing asset {i:03} from ./src/assets/{i:03}.png"
            );
        }
    }
    out
}

fn json_document() -> String {
    let items: Vec<serde_json::Value> = (0..300)
        .map(|i| serde_json::json!({ "id": i, "name": format!("item {i}"), "tags": ["a", "b"], "price": 12.5 }))
        .collect();
    serde_json::to_string_pretty(&serde_json::json!({ "items": items })).unwrap()
}

fn rust_source() -> String {
    repeat(60, |i| {
        format!("pub fn handler_{i}(input: &str) -> Result<String, Error> {{\n    let value = format!(\"{{input}}-{i}\");\n    Ok(value)\n}}\n\n")
    })
}

fn typescript_source() -> String {
    repeat(60, |i| {
        format!("export function total{i}(items: number[]): number {{\n  let sum = 0;\n  for (const item of items) {{ sum += item; }}\n  return sum;\n}}\n\n")
    })
}

fn unified_diff() -> String {
    let mut out = String::from("diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1,120 +1,120 @@\n");
    for i in 0..120 {
        let _ = writeln!(out, "-    let old_{i} = {i};\n+    let new_{i} = {i} + 1;");
    }
    out
}

// ── conversation builders ───────────────────────────────────────────────────

fn text(role: Role, content: &str) -> Message {
    Message {
        role,
        content: MessageContent::Text(content.into()),
    }
}

fn call(id: &str) -> Message {
    Message {
        role: Role::Assistant,
        content: MessageContent::Blocks(vec![ContentBlock::ToolUse {
            id: id.into(),
            name: "bash".into(),
            input: serde_json::json!({ "command": "cargo test" }),
            cache_control: None,
        }]),
    }
}

fn result(id: &str, content: &str) -> Message {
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

/// `turns` user turns; each asks something and runs three commands whose output is bulky.
fn session(turns: usize) -> ConversationRequest {
    let mut messages = Vec::new();
    for turn in 0..turns {
        messages.push(text(
            Role::User,
            &format!("Turn {turn}: run the checks and tell me what failed."),
        ));
        for step in 0..3 {
            let id = format!("toolu_{turn}_{step}");
            messages.push(call(&id));
            messages.push(result(&id, &cargo_output(turn * 3 + step)));
        }
        messages.push(text(
            Role::Assistant,
            &format!("Turn {turn}: one test fails, see the panic above."),
        ));
    }
    ConversationRequest {
        model: "test-model".into(),
        messages,
        ..Default::default()
    }
}

fn encoded(messages: &[Message]) -> Vec<String> {
    messages
        .iter()
        .map(|m| serde_json::to_string(m).unwrap())
        .collect()
}

/// Panics unless the conversation is a valid tail: starts with a clean user message and has no
/// orphan tool call or result.
fn assert_valid(messages: &[Message]) {
    let first = messages
        .iter()
        .find(|m| m.role != Role::System)
        .expect("non-empty");
    assert_eq!(first.role, Role::User);
    let mut calls = HashSet::new();
    let mut answered = HashSet::new();
    for message in messages {
        if let MessageContent::Blocks(blocks) = &message.content {
            for block in blocks {
                match block {
                    ContentBlock::ToolUse { id, .. } => {
                        calls.insert(id.clone());
                    }
                    ContentBlock::ToolResult { tool_use_id, .. } => {
                        assert!(calls.contains(tool_use_id), "orphan result {tool_use_id}");
                        answered.insert(tool_use_id.clone());
                    }
                    _ => {}
                }
            }
        }
    }
    assert_eq!(calls, answered, "unanswered tool call");
}

// ── RTK on single results ───────────────────────────────────────────────────

struct Case {
    name: &'static str,
    text: String,
    /// Substrings that must survive: the signal an agent needs.
    keep: &'static [&'static str],
    /// Least saving (percent of bytes) these synthetic inputs must show.
    floor_percent: usize,
}

fn compressible() -> Vec<Case> {
    vec![
        Case {
            name: "cargo test",
            text: cargo_output(7),
            keep: &[
                "running 151 tests",
                "test mod_7::broken_parse ... FAILED",
                "panicked at src/parse.rs:42:9",
                "  left: \"a\"",
                " right: \"b\"",
                "test result: FAILED. 150 passed; 1 failed; 0 ignored",
            ],
            floor_percent: 80,
        },
        Case {
            name: "tsc",
            text: tsc_output(),
            keep: &[
                "src/feature0/file0.ts(1,1): error TS2322",
                "Found 120 errors in 120 files.",
            ],
            floor_percent: 60,
        },
        Case {
            name: "java trace",
            text: java_trace(),
            keep: &[
                "Exception in thread \"main\" java.lang.IllegalStateException: pool exhausted",
                "Worker.step0(",
                "Caused by: java.sql.SQLTransientConnectionException: connection timed out",
                "Connection.acquire0(",
            ],
            floor_percent: 60,
        },
        Case {
            name: "python traceback",
            text: python_traceback(),
            keep: &[
                "Traceback (most recent call last):",
                "handler_0",
                "handler_39",
                "KeyError: 'session_id'",
            ],
            floor_percent: 60,
        },
        Case {
            name: "docker logs",
            text: docker_logs(),
            keep: &[
                "GET /api/items/0 ",
                "GET /api/items/149 ",
                "ERROR: deadlock detected on relation orders",
            ],
            floor_percent: 80,
        },
        Case {
            name: "git status",
            text: git_status(),
            keep: &[
                "On branch feature/compression",
                "Untracked files:",
                "no changes added to commit",
            ],
            floor_percent: 50,
        },
        Case {
            name: "file list",
            text: file_list(),
            keep: &["./packages/pkg000/src/components/widget0/index.ts"],
            floor_percent: 80,
        },
        Case {
            name: "eslint",
            text: eslint_output(),
            keep: &[
                "/work/src/components/file0.tsx",
                "✖ 120 problems (120 errors, 0 warnings)",
            ],
            floor_percent: 50,
        },
        Case {
            name: "command output",
            text: command_output(),
            keep: &[
                "$ npm run build",
                "ERROR in ./src/app.js Module not found",
                "processing asset 299",
            ],
            floor_percent: 60,
        },
    ]
}

fn protected() -> Vec<(&'static str, String)> {
    vec![
        ("json", json_document()),
        ("rust", rust_source()),
        ("typescript", typescript_source()),
        ("diff", unified_diff()),
    ]
}

#[test]
fn bulky_tool_output_shrinks_and_keeps_its_signal() {
    let rtk = RtkCompressor::default();
    let mut table = String::from("\ncase              before    after   saved\n");
    let (mut before_total, mut after_total) = (0_usize, 0_usize);
    for case in compressible() {
        let out = rtk
            .compress_tool_result(&case.text, false)
            .unwrap_or_else(|| panic!("{} should be compressed", case.name));
        let saved = (case.text.len() - out.len()) * 100 / case.text.len();
        let _ = writeln!(
            table,
            "{:<16} {:>8} {:>8} {saved:>6}%",
            case.name,
            case.text.len(),
            out.len()
        );
        assert!(
            saved >= case.floor_percent,
            "{}: saved only {saved}% (floor {}%)",
            case.name,
            case.floor_percent
        );
        for needle in case.keep {
            assert!(
                out.contains(needle),
                "{}: lost {needle:?}\n{out}",
                case.name
            );
        }
        assert!(
            out.contains("[rtk: "),
            "{}: a cut must be annotated",
            case.name
        );
        before_total += case.text.len();
        after_total += out.len();
    }
    let _ = writeln!(
        table,
        "{:<16} {before_total:>8} {after_total:>8} {:>6}%",
        "total",
        (before_total - after_total) * 100 / before_total
    );
    eprintln!("{table}");
    assert!(
        after_total * 3 < before_total,
        "the mix must shrink by more than two thirds"
    );
}

#[test]
fn json_code_and_diffs_are_never_rewritten() {
    for (name, text) in protected() {
        assert!(text.len() > 500, "{name} fixture is big");
        assert!(
            RtkCompressor::default()
                .compress_tool_result(&text, false)
                .is_none(),
            "{name}"
        );
        assert!(
            RtkCompressor::with_min_chars(0)
                .compress_tool_result(&text, false)
                .is_none(),
            "{name} (no size floor)"
        );
    }
}

#[test]
fn errors_short_results_and_repeats_are_never_rewritten() {
    let rtk = RtkCompressor::default();
    let big = cargo_output(1);
    assert!(rtk.compress_tool_result(&big, true).is_none(), "is_error");
    assert!(rtk.compress_tool_result("ok\n", false).is_none(), "short");
    let once = rtk.compress_tool_result(&big, false).unwrap();
    assert!(
        rtk.compress_tool_result(&once, false).is_none(),
        "already compressed"
    );
}

#[test]
fn every_fixture_compresses_deterministically_and_idempotently() {
    let rtk = RtkCompressor::default();
    for case in compressible() {
        let first = rtk.compress_tool_result(&case.text, false).unwrap();
        assert_eq!(
            rtk.compress_tool_result(&case.text, false).unwrap(),
            first,
            "{}",
            case.name
        );
        assert!(
            rtk.compress_tool_result(&first, false).is_none(),
            "{}",
            case.name
        );
        assert!(first.len() < case.text.len(), "{} must not grow", case.name);
    }
}

// ── compaction on whole conversations ───────────────────────────────────────

#[test]
fn compressed_prefix_is_byte_identical_as_the_conversation_grows() {
    let rtk = RtkCompressor::default();
    let base = encoded(&rtk.compress_from(session(5), 0).0.messages);
    for turns in 6..=12 {
        let grown = encoded(&rtk.compress_from(session(turns), 0).0.messages);
        assert_eq!(
            &grown[..base.len()],
            &base[..],
            "prefix changed at {turns} turns"
        );
    }
}

#[test]
fn rtk_alone_removes_most_of_the_conversation_and_never_the_questions() {
    let rtk = RtkCompressor::default();
    let original = session(10);
    let (compressed, report) = rtk.compress_from(original.clone(), 0);
    let (before, after) = (
        estimate_request_tokens(&original),
        estimate_request_tokens(&compressed),
    );
    eprintln!(
        "session(10): {before} -> {after} estimated tokens, {} of {} results rewritten",
        report.rewritten, report.tool_results
    );
    assert_eq!(report.rewritten, report.tool_results);
    assert!(after * 3 < before);
    assert_eq!(compressed.messages.len(), original.messages.len());
    for (index, message) in original.messages.iter().enumerate() {
        if let MessageContent::Text(question) = &message.content {
            match &compressed.messages[index].content {
                MessageContent::Text(kept) => assert_eq!(kept, question),
                MessageContent::Blocks(_) => panic!("text message {index} changed shape"),
            }
        }
    }
    // The protected prefix argument keeps the first messages exactly as sent.
    let (partial, _) = rtk.compress_from(original.clone(), 8);
    assert_eq!(
        encoded(&partial.messages[..8]),
        encoded(&original.messages[..8])
    );
    assert_ne!(
        encoded(&partial.messages[8..]),
        encoded(&original.messages[8..])
    );
}

#[test]
fn truncation_after_rtk_fits_the_budget_and_replays_on_a_longer_conversation() {
    let rtk = RtkCompressor::default();
    let at = |turns: usize| rtk.compress_from(session(turns), 0).0;
    let eight = at(8);
    let target = estimate_request_tokens(&eight) * 6 / 10;
    let plan = plan_truncation(&eight, &TruncateOptions::new(target))
        .unwrap()
        .expect("over budget");
    let first = apply_truncation(eight.clone(), &plan).unwrap();
    assert!(plan.tokens_after <= target && estimate_request_tokens(&first) <= target);
    assert_valid(&first.messages);
    eprintln!(
        "truncate: {} -> {} messages, {} -> {} tokens",
        eight.messages.len(),
        first.messages.len(),
        plan.tokens_before,
        plan.tokens_after
    );

    let kept = encoded(&first.messages);
    for turns in 9..=12 {
        let replayed = apply_truncation(at(turns), &plan).unwrap();
        assert_valid(&replayed.messages);
        assert_eq!(
            &encoded(&replayed.messages)[..kept.len()],
            &kept[..],
            "prefix changed at {turns} turns"
        );
    }
}

#[test]
fn a_summary_replaces_the_oldest_turns_and_replays_byte_for_byte() {
    let rtk = RtkCompressor::default();
    let at = |turns: usize| rtk.compress_from(session(turns), 0).0;
    let nine = at(9);
    let options = SummaryOptions::new(estimate_request_tokens(&nine) / 2, 200);
    let plan = plan_summary(&nine, &options).unwrap();
    assert!(plan.fits_target);
    assert!(plan.transcript.len() <= options.max_input_bytes);
    let summary = "The user is running the test suite every turn; one parse test fails with a left/right mismatch at src/parse.rs:42.";
    let first = apply_summary(nine.clone(), &plan, summary).unwrap();
    assert_valid(&first.messages);
    assert!(estimate_request_tokens(&first) <= options.target_tokens);
    assert_eq!(
        first.messages[0].role,
        Role::User,
        "the summary is never a system message"
    );
    eprintln!(
        "summary: {} -> {} messages, {} -> {} tokens",
        nine.messages.len(),
        first.messages.len(),
        plan.tokens_before,
        plan.tokens_after
    );

    let kept = encoded(&first.messages);
    for turns in 10..=12 {
        let replayed = apply_summary(at(turns), &plan, summary).unwrap();
        assert_valid(&replayed.messages);
        assert_eq!(
            &encoded(&replayed.messages)[..kept.len()],
            &kept[..],
            "prefix changed at {turns} turns"
        );
    }
}

#[test]
fn the_compressor_trait_ignores_the_budget_argument() {
    let rtk = RtkCompressor::default();
    let (a, _) = rtk.compress(session(4), 0).unwrap();
    let (b, _) = rtk.compress(session(4), u32::MAX).unwrap();
    assert_eq!(encoded(&a.messages), encoded(&b.messages));
}

/// Cost of each step on a large synthetic conversation (120 turns, about 1.7 MB of tool output).
/// Timings depend on the machine, so this prints them and asserts nothing about speed:
/// `cargo test -p vkdg-policy-compress --test fixtures --release -- --ignored --nocapture`.
#[test]
#[ignore = "prints machine-dependent timings"]
fn throughput_on_a_large_conversation() {
    use std::time::Instant;

    let rtk = RtkCompressor::default();
    let original = session(120);
    let bytes: usize = original
        .messages
        .iter()
        .map(|m| serde_json::to_string(m).unwrap().len())
        .sum();

    let started = Instant::now();
    let (compressed, report) = rtk.compress_from(original.clone(), 0);
    let rtk_time = started.elapsed();
    assert_eq!(report.rewritten, report.tool_results);

    let target = estimate_request_tokens(&compressed) / 2;
    let started = Instant::now();
    let plan = plan_truncation(&compressed, &TruncateOptions::new(target))
        .unwrap()
        .unwrap();
    let truncate_plan_time = started.elapsed();

    let started = Instant::now();
    let mut replay = compressed.clone();
    apply_truncation_in_place(&mut replay, &plan).unwrap();
    let truncate_apply_time = started.elapsed();

    let started = Instant::now();
    let summary_plan = plan_summary(&compressed, &SummaryOptions::new(target, 500));
    let summary_plan_time = started.elapsed();

    eprintln!(
        "{bytes} bytes, {} messages\n  rtk compress_from        {rtk_time:?} ({} -> {} content bytes)\n  plan_truncation          {truncate_plan_time:?}\n  apply_truncation_in_place {truncate_apply_time:?}\n  plan_summary             {summary_plan_time:?} (transcript {} bytes)",
        original.messages.len(),
        report.bytes_before,
        report.bytes_after,
        summary_plan.as_ref().map_or(0, |plan| plan.transcript.len())
    );
}
