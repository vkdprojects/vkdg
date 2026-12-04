//! Realistic coding-agent tool output: what RTK saves on it, what it must never lose, and what it
//! must never touch.
//!
//! Every fixture is generated, deterministic and synthetic. The percentages asserted below are
//! floors worked out by hand from the size of each fixture (the arithmetic is in the comment
//! next to it); they say what these fixtures shrink by, not what real traffic would. Run with
//! `--nocapture` to print the table:
//!
//! ```bash
//! cargo test -p vkdg-policy-compress --test agent_output -- --nocapture
//! ```

use std::fmt::Write as _;

use regex::Regex;
use vkdg_operations::{ContentBlock, ConversationRequest, Message, MessageContent, Role};
use vkdg_policy_compress::class::detect_class;
use vkdg_policy_compress::{ContentClass, RtkCompressor};

/// `f(0)`, `f(1)`, ... `f(count - 1)` concatenated.
fn repeat(count: usize, f: impl Fn(usize) -> String) -> String {
    let mut out = String::new();
    for index in 0..count {
        out.push_str(&f(index));
    }
    out
}

// ── fixtures ────────────────────────────────────────────────────────────────

/// `cargo build` of 482 progress lines around a warning and an error, and the final failure.
fn cargo_build_log() -> String {
    let mut out = String::from(
        "    Updating crates.io index\n     Locking 412 packages to latest compatible versions\n",
    );
    out.push_str(&repeat(80, |i| {
        format!("  Downloaded crate-{i:03} v1.{}.0\n", i % 17)
    }));
    out.push_str(&repeat(300, |i| {
        format!("   Compiling crate-{i:03} v1.{}.0\n", i % 17)
    }));
    out.push_str("warning: unused import: `std::fmt`\n --> src/lib.rs:2:5\n  |\n2 | use std::fmt;\n  |     ^^^^^^^^\n  |\n  = note: `#[warn(unused_imports)]` on by default\n\n");
    out.push_str(&repeat(80, |i| {
        format!("   Compiling crate-{:03} v1.{}.0\n", i + 300, i % 17)
    }));
    out.push_str("error[E0308]: mismatched types\n  --> src/main.rs:41:20\n   |\n41 |     let total: u32 = \"12\";\n   |                ---   ^^^^ expected `u32`, found `&str`\n   |                |\n   |                expected due to this\n\n");
    out.push_str(&repeat(20, |i| {
        format!("   Compiling crate-{:03} v1.{}.0\n", i + 380, i % 17)
    }));
    out.push_str("error: could not compile `app` (bin \"app\") due to 1 previous error\n");
    out
}

/// `cargo test`: 60 compile lines, 400 passing tests with a failure in the middle and one more at
/// the end, the failure reports and the summary.
fn cargo_test_log() -> String {
    let mut out = repeat(60, |i| format!("   Compiling dep-{i:02} v0.{i}.3\n"));
    out.push_str("    Finished `test` profile [unoptimized + debuginfo] target(s) in 38.12s\n     Running unittests src/lib.rs (target/debug/deps/app-7d1c2b)\n\nrunning 402 tests\n");
    out.push_str(&repeat(200, |i| {
        format!("test suite::module_{:02}::case_{i:03} ... ok\n", i % 12)
    }));
    out.push_str("test suite::parse::rejects_trailing_garbage ... FAILED\n");
    out.push_str(&repeat(200, |i| {
        format!(
            "test suite::module_{:02}::case_{:03} ... ok\n",
            i % 12,
            i + 200
        )
    }));
    out.push_str("test suite::parse::handles_unicode ... FAILED\n\nfailures:\n\n---- suite::parse::rejects_trailing_garbage stdout ----\nthread 'suite::parse::rejects_trailing_garbage' panicked at src/parse.rs:88:9:\nassertion `left == right` failed\n  left: Err(Trailing(3))\n right: Ok(())\nnote: run with `RUST_BACKTRACE=1` environment variable to display a backtrace\n\n---- suite::parse::handles_unicode stdout ----\nthread 'suite::parse::handles_unicode' panicked at src/parse.rs:104:14:\ncalled `Result::unwrap()` on an `Err` value: Utf8(2)\n\nfailures:\n    suite::parse::handles_unicode\n    suite::parse::rejects_trailing_garbage\n\ntest result: FAILED. 400 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.61s\n\nerror: test failed, to rerun pass `-p app --lib`\n");
    out
}

/// `npm install`: 140 deprecation warnings and the summary.
fn npm_install_log() -> String {
    let mut out = repeat(140, |i| {
        format!(
            "npm warn deprecated package-{i:03}@{}.{}.0: This package is no longer supported, use package-{i:03}-next instead\n",
            i % 9,
            i % 5
        )
    });
    out.push_str("\nadded 1043 packages, and audited 1044 packages in 41s\n\n162 packages are looking for funding\n  run `npm fund` for details\n\n7 vulnerabilities (2 moderate, 5 high)\n\nTo address all issues, run:\n  npm audit fix\n\nRun `npm audit` for details.\n");
    out
}

/// `jest`: 150 passing suites around one failing suite with its code frame and stack.
fn jest_log() -> String {
    let mut out = repeat(80, |i| {
        format!(
            "PASS src/components/widget{i:02}/widget{i:02}.test.tsx (3.{}s)\n",
            i % 10
        )
    });
    out.push_str("FAIL src/services/billing/invoice.test.ts\n  ● invoice › rounds to cents\n\n    expect(received).toBe(expected) // Object.is equality\n\n    Expected: 1999\n    Received: 1998\n\n      41 |   it('rounds to cents', () => {\n      42 |     const total = invoice.total([{ price: 19.99, qty: 1 }]);\n    > 43 |     expect(total).toBe(1999);\n         |                   ^\n      44 |   });\n\n      at Object.<anonymous> (src/services/billing/invoice.test.ts:43:19)\n      at Promise.then.completed (node_modules/jest-circus/build/utils.js:298:28)\n\n");
    out.push_str(&repeat(70, |i| {
        format!("PASS src/hooks/hook{i:02}/hook{i:02}.test.ts\n")
    }));
    out.push_str("Test Suites: 1 failed, 150 passed, 151 total\nTests:       1 failed, 842 passed, 843 total\nSnapshots:   0 total\nTime:        14.2 s\nRan all test suites.\n");
    out
}

/// `pytest`: 63 rows of pass dots, one row with two failures, the traceback and the summary.
fn pytest_log() -> String {
    let mut out = String::from("============================= test session starts ==============================\nplatform linux -- Python 3.12.1, pytest-8.0.0, pluggy-1.4.0\nrootdir: /work/app\ncollected 640 items\n\n");
    for i in 0..64 {
        if i == 31 {
            out.push_str("tests/test_api_31.py ....F....F [ 49%]\n");
        } else {
            let _ = writeln!(
                out,
                "tests/test_api_{i:02}.py .......... [{:>3}%]",
                (i + 1) * 100 / 64
            );
        }
    }
    out.push_str("\n=================================== FAILURES ===================================\n__________________________________ test_create __________________________________\n\n    def test_create(client):\n        response = client.post(\"/items\", json={\"name\": \"x\"})\n>       assert response.status_code == 201\nE       assert 500 == 201\nE        +  where 500 = <Response [500]>.status_code\n\ntests/test_api_31.py:18: AssertionError\n=========================== short test summary info ============================\nFAILED tests/test_api_31.py::test_create - assert 500 == 201\nFAILED tests/test_api_31.py::test_update - KeyError: 'id'\n======================== 2 failed, 638 passed in 21.07s ========================\n");
    out
}

/// `go test -v`: 300 passing tests (a `=== RUN` and a `--- PASS` line each) and one failing.
fn go_test_log() -> String {
    let mut out = String::new();
    for i in 0..300 {
        if i == 140 {
            out.push_str("=== RUN   TestRefund\n    refund_test.go:57: refund of 1999 cents, want 2000\n--- FAIL: TestRefund (0.00s)\n");
        }
        let _ = write!(
            out,
            "=== RUN   TestCase{i:03}\n--- PASS: TestCase{i:03} (0.00s)\n"
        );
    }
    out.push_str("FAIL\nFAIL\tgithub.com/acme/app/billing\t0.412s\nFAIL\n");
    out
}

/// `git log`: 150 commits in the default format.
fn git_log_full() -> String {
    repeat(150, |i| {
        format!(
            "commit {:040x}\nAuthor: A Dev <dev@example.test>\nDate:   Mon Nov 3 10:00:00 2025 +0000\n\n    Fix thing {i:03}\n\n",
            i * 7919 + 123_456_789
        )
    })
}

/// `find .`: 4000 paths and one `Permission denied` in the middle.
fn find_output() -> String {
    let mut out = String::new();
    for i in 0..4000 {
        if i == 2000 {
            out.push_str("find: './packages/pkg-007/private': Permission denied\n");
        }
        let _ = writeln!(
            out,
            "./packages/pkg-{:03}/src/components/widget-{i}/index.tsx",
            i % 40
        );
    }
    out
}

/// `grep -rn`: 3000 hits in 150 files.
fn grep_output() -> String {
    repeat(3000, |n| {
        format!(
            "src/feature_{:03}/handler.rs:{}:    let result = process_request(&ctx, {})?;\n",
            n / 20,
            (n % 20) * 7 + 3,
            n % 20
        )
    })
}

/// `wget` with colour codes and 100 redrawn progress frames on one line.
fn wget_progress() -> String {
    let frames: Vec<String> = (1..=100_usize)
        .map(|pct| {
            let filled = pct * 40 / 100;
            format!(
                "\u{1b}[2K{pct:>3}% [{}{}] {:>6}K 8.1MB/s",
                "=".repeat(filled),
                " ".repeat(40 - filled),
                pct * 512
            )
        })
        .collect();
    format!(
        "--2025-11-03 10:00:00--  https://example.test/archive.tar.gz\nResolving example.test... 93.184.216.34\nConnecting to example.test|93.184.216.34|:443... connected.\nHTTP request sent, awaiting response... 200 OK\nLength: 52428800 (50M) [application/gzip]\nSaving to: 'archive.tar.gz'\n\n{}\n\n2025-11-03 10:00:07 (7.9 MB/s) - 'archive.tar.gz' saved [52428800/52428800]\n",
        frames.join("\r")
    )
}

/// A worker that retried the same line 600 times before it connected.
fn retry_loop() -> String {
    format!(
        "starting worker pool\nconnecting to database\n{}database ready\nworker pool started with 8 threads\n",
        "database not ready, retrying in 1s\n".repeat(600)
    )
}

/// `cat dist/app.min.js`: 150 KB on one line.
fn minified_bundle() -> String {
    format!("{}\n", "var a=function(b){return b+1};".repeat(5_000))
}

/// An application log with a 60 KB error body on one line.
fn log_with_huge_line() -> String {
    let mut out = repeat(60, |i| {
        format!(
            "2025-11-03T10:00:{:02}Z INFO handled request {i} in 12ms\n",
            i % 60
        )
    });
    let _ = writeln!(
        out,
        "2025-11-03T10:01:00Z ERROR upstream replied: {{\"detail\":\"{}\"}}",
        "x".repeat(60_000)
    );
    out.push_str(&repeat(20, |i| {
        format!(
            "2025-11-03T10:01:{:02}Z INFO handled request {i} in 11ms\n",
            i + 1
        )
    }));
    out
}

/// `git diff` over three files, six hunks each.
fn git_diff() -> String {
    repeat(3, |file| {
        let mut diff = format!(
            "diff --git a/src/f{file}.rs b/src/f{file}.rs\nindex 83db48f..bf2a1c3 100644\n--- a/src/f{file}.rs\n+++ b/src/f{file}.rs\n"
        );
        for hunk in 0..6 {
            let _ = write!(
                diff,
                "@@ -{start},7 +{start},7 @@ fn handler_{hunk}()\n     let a = {hunk};\n     let b = {hunk} + 1;\n-    let c = compute_{hunk}(a, b);\n+    let c = compute_{hunk}(a, b, &ctx);\n     let d = c * 2;\n     return d;\n }}\n",
                start = hunk * 20 + 10
            );
        }
        diff
    })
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

// ── checks ──────────────────────────────────────────────────────────────────

/// True when the kept text of `output` plus the bytes its markers claim add up to the length of
/// `original`. A marker on its own line goes with its line break, one inside a line goes alone.
fn accounted(original: &str, output: &str) -> bool {
    let own_line = Regex::new(r"(?m)^\[rtk: (\d+) bytes removed\](?:\n|\z)").unwrap();
    let inline = Regex::new(r"\[rtk: (\d+) bytes removed\]").unwrap();
    let claim = |text: &str, pattern: &Regex| -> usize {
        pattern
            .captures_iter(text)
            .map(|found| found[1].parse::<usize>().unwrap())
            .sum()
    };
    let after_own_lines = own_line.replace_all(output, "");
    let claimed = claim(output, &own_line) + claim(&after_own_lines, &inline);
    let kept = inline.replace_all(&after_own_lines, "").len();
    kept + claimed == original.len()
}

struct Fixture {
    name: &'static str,
    text: String,
    class: ContentClass,
    /// Fragments the output must still contain: the signal an agent acts on, and the ends.
    keep: &'static [&'static str],
    /// Fragments that must be gone, or the fixture would not prove anything was cut.
    gone: &'static [&'static str],
    /// Least saving, in percent of the bytes, worked out by hand in the comment beside it.
    floor_percent: usize,
}

fn fixtures() -> Vec<Fixture> {
    vec![
        // 482 progress lines (2 + 80 + 300 + 80 + 20) of at least 30 bytes; the first 8 lines and
        // the last 15 stay, 22 of them progress, so at least 460 x 30 = 13_800 of 15_104 bytes go
        // (91.4%), less three markers of about 27 bytes (0.5%).
        Fixture {
            name: "cargo build",
            text: cargo_build_log(),
            class: ContentClass::BuildLog,
            keep: &[
                "    Updating crates.io index",
                "warning: unused import: `std::fmt`",
                "  = note: `#[warn(unused_imports)]` on by default",
                "error[E0308]: mismatched types",
                "  --> src/main.rs:41:20",
                "expected `u32`, found `&str`",
                "   Compiling crate-399 v1.2.0",
                "error: could not compile `app` (bin \"app\") due to 1 previous error",
            ],
            gone: &["Compiling crate-100 ", "Downloaded crate-050 "],
            floor_percent: 90,
        },
        // 400 passing lines of 39 bytes and 60 compile lines of at least 27: 15_600 + 1_620 =
        // 17_220 of 18_239 bytes (94.4%), less three markers (0.4%).
        Fixture {
            name: "cargo test",
            text: cargo_test_log(),
            class: ContentClass::TestOutput,
            keep: &[
                "running 402 tests",
                "test suite::parse::rejects_trailing_garbage ... FAILED",
                "test suite::parse::handles_unicode ... FAILED",
                "thread 'suite::parse::rejects_trailing_garbage' panicked at src/parse.rs:88:9:",
                "  left: Err(Trailing(3))",
                " right: Ok(())",
                "called `Result::unwrap()` on an `Err` value: Utf8(2)",
                "test result: FAILED. 400 passed; 2 failed; 0 ignored",
                "error: test failed, to rerun pass `-p app --lib`",
                "    Finished `test` profile",
            ],
            gone: &[" ... ok", "Compiling dep-"],
            floor_percent: 93,
        },
        // 140 lines of 105 bytes; the first 8 and the last 3 of them are in the windows, so
        // 129 x 105 = 13_545 of 14_937 bytes go (90.7%), less one marker.
        Fixture {
            name: "npm install",
            text: npm_install_log(),
            class: ContentClass::BuildLog,
            keep: &[
                "added 1043 packages, and audited 1044 packages in 41s",
                "7 vulnerabilities (2 moderate, 5 high)",
                "  npm audit fix",
                "npm warn deprecated package-000@0.0.0:",
                "npm warn deprecated package-139@4.4.0:",
            ],
            gone: &["npm warn deprecated package-070@"],
            floor_percent: 89,
        },
        // 80 suite lines of 54 bytes and 70 of 37: 4_320 + 2_590 = 6_910 of 7_597 bytes (91.0%),
        // less two markers (0.7%).
        Fixture {
            name: "jest",
            text: jest_log(),
            class: ContentClass::TestOutput,
            keep: &[
                "FAIL src/services/billing/invoice.test.ts",
                "  ● invoice › rounds to cents",
                "    Expected: 1999",
                "    Received: 1998",
                "    > 43 |     expect(total).toBe(1999);",
                "      at Object.<anonymous> (src/services/billing/invoice.test.ts:43:19)",
                "Test Suites: 1 failed, 150 passed, 151 total",
                "Tests:       1 failed, 842 passed, 843 total",
            ],
            gone: &["PASS src/components/widget10", "PASS src/hooks/hook10"],
            floor_percent: 89,
        },
        // 63 rows of 39 bytes: 2_457 of 3_376 bytes (72.8%), less two markers (1.6%).
        Fixture {
            name: "pytest",
            text: pytest_log(),
            class: ContentClass::TestOutput,
            keep: &[
                "collected 640 items",
                "tests/test_api_31.py ....F....F [ 49%]",
                ">       assert response.status_code == 201",
                "E       assert 500 == 201",
                "tests/test_api_31.py:18: AssertionError",
                "FAILED tests/test_api_31.py::test_create - assert 500 == 201",
                "FAILED tests/test_api_31.py::test_update - KeyError: 'id'",
                "2 failed, 638 passed in 21.07s",
            ],
            gone: &["tests/test_api_00.py", "tests/test_api_63.py"],
            floor_percent: 69,
        },
        // 300 pairs of 22 + 30 bytes and the 21-byte `=== RUN   TestRefund`: 15_621 of 15_755
        // bytes (99.1%), less two markers (0.3%).
        Fixture {
            name: "go test -v",
            text: go_test_log(),
            class: ContentClass::TestOutput,
            keep: &[
                "    refund_test.go:57: refund of 1999 cents, want 2000",
                "--- FAIL: TestRefund (0.00s)",
                "FAIL\tgithub.com/acme/app/billing\t0.412s",
            ],
            gone: &["=== RUN   TestCase", "--- PASS: TestCase"],
            floor_percent: 97,
        },
        // 150 commits of 139 bytes; the newest 20 and the oldest 3 stay, so 127 x 139 = 17_653 of
        // 20_850 bytes go (84.7%).
        Fixture {
            name: "git log",
            text: git_log_full(),
            class: ContentClass::GitLog,
            keep: &[
                "Fix thing 000",
                "Fix thing 019",
                "Fix thing 147",
                "Fix thing 149",
            ],
            gone: &["Fix thing 020", "Fix thing 146"],
            floor_percent: 83,
        },
        // 4001 lines of 53 to 56 bytes; 40 paths and the message stay (about 2_300 bytes with
        // two markers) of 222_944, so at least 98% go.
        Fixture {
            name: "find",
            text: find_output(),
            class: ContentClass::FileList,
            keep: &[
                "./packages/pkg-000/src/components/widget-0/index.tsx",
                "./packages/pkg-039/src/components/widget-3999/index.tsx",
                "find: './packages/pkg-007/private': Permission denied",
            ],
            gone: &["widget-2500/"],
            floor_percent: 98,
        },
        // At most 75 hit lines of at most 77 bytes (5_775) and 20 markers of at most 30 bytes
        // stay of 224_250 bytes: at most 2.9% stay, so at least 96% go.
        Fixture {
            name: "grep -rn",
            text: grep_output(),
            class: ContentClass::GrepOutput,
            keep: &[
                "src/feature_000/handler.rs:3:    let result = process_request(&ctx, 0)?;",
                "src/feature_149/handler.rs:136:    let result = process_request(&ctx, 19)?;",
            ],
            gone: &["src/feature_100/handler.rs"],
            floor_percent: 96,
        },
        // 100 frames of 68 bytes with the colour code; the last frame stays without its code and
        // its carriage return (63 bytes), so 6_800 - 63 = 6_737 of 7_156 bytes go (94.1%).
        Fixture {
            name: "wget progress",
            text: wget_progress(),
            class: ContentClass::Generic,
            keep: &[
                "Saving to: 'archive.tar.gz'",
                "100% [========================================]  51200K 8.1MB/s",
                "'archive.tar.gz' saved [52428800/52428800]",
            ],
            gone: &[" 50% [", "\u{1b}"],
            floor_percent: 92,
        },
        // 600 identical lines of 35 bytes; all but the first and the last of the run go
        // (598 x 35 = 20_930 of 21_094 bytes, 99.2%).
        Fixture {
            name: "retry loop",
            text: retry_loop(),
            class: ContentClass::Generic,
            keep: &[
                "starting worker pool",
                "connecting to database",
                "database ready",
                "worker pool started with 8 threads",
            ],
            gone: &[],
            floor_percent: 98,
        },
        // One line of 150_001 bytes with its terminator keeps 8_192 + 2_048: 139_761 of 150_001
        // bytes go (93.2%).
        Fixture {
            name: "minified bundle",
            text: minified_bundle(),
            class: ContentClass::Generic,
            keep: &["var a=function(b){return b+1};"],
            gone: &[],
            floor_percent: 92,
        },
        // The error line is 60_059 bytes with its terminator and keeps 8_192 + 2_048: 49_819 of
        // 64_279 bytes go (77.5%).
        Fixture {
            name: "log with a huge line",
            text: log_with_huge_line(),
            class: ContentClass::Generic,
            keep: &[
                "2025-11-03T10:00:00Z INFO handled request 0 in 12ms",
                "2025-11-03T10:01:00Z ERROR upstream replied: {\"detail\":\"",
                "2025-11-03T10:01:20Z INFO handled request 19 in 11ms",
            ],
            gone: &[],
            floor_percent: 76,
        },
    ]
}

#[test]
fn agent_output_shrinks_keeps_its_signal_and_states_every_byte_it_cut() {
    // Plausible wrong impl refuted: a pack that drops a failure with the noise around it, one
    // that cuts the head or tail context, one that leaves the noise in place, or a marker that
    // understates what was removed.
    let rtk = RtkCompressor::default();
    let mut table =
        String::from("\nfixture                 class            before    after   saved\n");
    let (mut before_total, mut after_total) = (0_usize, 0_usize);
    for fixture in fixtures() {
        let text = &fixture.text;
        assert_eq!(detect_class(text), fixture.class, "{} class", fixture.name);
        let out = rtk
            .compress_tool_result(text, false)
            .unwrap_or_else(|| panic!("{} should be compressed", fixture.name));
        let saved = (text.len() - out.len()) * 100 / text.len();
        let _ = writeln!(
            table,
            "{:<22} {:<14} {:>8} {:>8} {saved:>6}%",
            fixture.name,
            format!("{:?}", fixture.class),
            text.len(),
            out.len()
        );
        assert!(
            saved >= fixture.floor_percent,
            "{}: saved only {saved}% (floor {}%)",
            fixture.name,
            fixture.floor_percent
        );
        for needle in fixture.keep {
            assert!(out.contains(needle), "{}: lost {needle:?}", fixture.name);
        }
        for needle in fixture.gone {
            assert!(!out.contains(needle), "{}: kept {needle:?}", fixture.name);
        }
        assert!(
            accounted(text, &out),
            "{}: the markers do not add up",
            fixture.name
        );
        assert!(out.len() < text.len(), "{} must not grow", fixture.name);
        assert_eq!(
            rtk.compress_tool_result(text, false).as_deref(),
            Some(out.as_str()),
            "{} is not deterministic",
            fixture.name
        );
        assert!(
            rtk.compress_tool_result(&out, false).is_none(),
            "{} is not idempotent",
            fixture.name
        );
        before_total += text.len();
        after_total += out.len();
    }
    let _ = writeln!(
        table,
        "{:<22} {:<14} {before_total:>8} {after_total:>8} {:>6}%",
        "total",
        "",
        (before_total - after_total) * 100 / before_total
    );
    eprintln!("{table}");
    assert!(
        after_total * 10 < before_total,
        "the mix must shrink by more than 90%"
    );
}

#[test]
fn output_that_must_not_change_is_left_alone() {
    // Plausible wrong impl refuted: a rewrite of a diff hunk, a JSON document, source code, an
    // error result or a short result because the text around it looks like a log.
    let rtk = RtkCompressor::default();
    let diff = git_diff();
    assert_eq!(detect_class(&diff), ContentClass::Diff);
    let json = json_document();
    let source = rust_source();
    for (name, text) in [("git diff", &diff), ("json", &json), ("source", &source)] {
        assert!(text.len() > 500, "{name} fixture is big");
        assert!(rtk.compress_tool_result(text, false).is_none(), "{name}");
        assert!(
            RtkCompressor::with_min_chars(0)
                .compress_tool_result(text, false)
                .is_none(),
            "{name} (no size floor)"
        );
    }
    // An error result is never rewritten, however noisy.
    let log = cargo_build_log();
    assert!(rtk.compress_tool_result(&log, false).is_some());
    assert!(rtk.compress_tool_result(&log, true).is_none());
    // Short output stays whole.
    assert!(rtk
        .compress_tool_result("   Compiling a v1.0.0\n    Finished dev in 1s\n", false)
        .is_none());
}

/// A log of `lines` noise lines in which line `at` is the one that matters, as the family says.
struct Family {
    name: &'static str,
    class: ContentClass,
    build: fn(usize, usize) -> String,
    /// What the line that matters looks like in the output.
    needle: fn(usize) -> String,
}

fn build_family(lines: usize, at: usize) -> String {
    repeat(lines, |i| {
        if i == at {
            format!("error: could not compile `crate-{i:03}` (lib) due to 1 previous error\n")
        } else {
            format!("   Compiling crate-{i:03} v1.0.0\n")
        }
    })
}

fn test_family(lines: usize, at: usize) -> String {
    let body = repeat(lines, |i| {
        if i == at {
            format!("test suite::case_{i:03} ... FAILED\n")
        } else {
            format!("test suite::case_{i:03} ... ok\n")
        }
    });
    format!(
        "running {lines} tests\n{body}\ntest result: FAILED. {} passed; 1 failed\n",
        lines - 1
    )
}

fn command_family(lines: usize, at: usize) -> String {
    let body = repeat(lines, |i| {
        if i == at {
            format!("error: step {i:03} failed\n")
        } else {
            format!("compile unit {i:03}\n")
        }
    });
    format!("$ make\n{body}")
}

fn go_family(lines: usize, at: usize) -> String {
    repeat(lines, |i| {
        if i == at {
            format!("=== RUN   Test{i:03}\n--- FAIL: Test{i:03} (0.00s)\n")
        } else {
            format!("=== RUN   Test{i:03}\n--- PASS: Test{i:03} (0.00s)\n")
        }
    })
}

#[test]
fn a_failure_survives_wherever_it_sits_in_the_noise() {
    // Plausible wrong impl refuted: keeping failures only up to a count, only near the ends, or
    // only when they are the first of their kind: a failure at any position of any family below
    // must be in the output, whatever else is cut.
    let families = [
        Family {
            name: "build log",
            class: ContentClass::BuildLog,
            build: build_family,
            needle: |i| {
                format!("error: could not compile `crate-{i:03}` (lib) due to 1 previous error")
            },
        },
        Family {
            name: "cargo test",
            class: ContentClass::TestOutput,
            build: test_family,
            needle: |i| format!("test suite::case_{i:03} ... FAILED"),
        },
        Family {
            name: "command output",
            class: ContentClass::CommandOutput,
            build: command_family,
            needle: |i| format!("error: step {i:03} failed"),
        },
        Family {
            name: "go test -v",
            class: ContentClass::TestOutput,
            build: go_family,
            needle: |i| format!("--- FAIL: Test{i:03} (0.00s)"),
        },
    ];
    let rtk = RtkCompressor::default();
    for family in &families {
        for at in (0..400).step_by(7) {
            let text = (family.build)(400, at);
            assert_eq!(
                detect_class(&text),
                family.class,
                "{} at {at}: class",
                family.name
            );
            let out = rtk
                .compress_tool_result(&text, false)
                .unwrap_or_else(|| panic!("{} at {at} should shrink", family.name));
            let needle = (family.needle)(at);
            assert!(
                out.contains(&needle),
                "{} at {at}: lost {needle:?}",
                family.name
            );
            assert!(accounted(&text, &out), "{} at {at}", family.name);
        }
    }
}

fn result_message(id: &str, content: &str) -> Message {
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

fn tool_call(id: &str) -> Message {
    Message {
        role: Role::Assistant,
        content: MessageContent::Blocks(vec![ContentBlock::ToolUse {
            id: id.into(),
            name: "bash".into(),
            input: serde_json::json!({ "command": "run" }),
            cache_control: None,
        }]),
    }
}

/// One conversation per call: a user turn, then a tool call and a result for each of the first
/// `results` fixtures, so each longer conversation extends the shorter one.
fn conversation(results: usize) -> ConversationRequest {
    let mut messages = vec![Message {
        role: Role::User,
        content: MessageContent::Text("Run the checks and tell me what failed.".into()),
    }];
    for (index, fixture) in fixtures().iter().take(results).enumerate() {
        let id = format!("toolu_{index}");
        messages.push(tool_call(&id));
        messages.push(result_message(&id, &fixture.text));
    }
    ConversationRequest {
        model: "test-model".into(),
        messages,
        ..Default::default()
    }
}

#[test]
fn a_compressed_conversation_keeps_its_prefix_as_results_are_added() {
    // Plausible wrong impl refuted: a tidy step whose output depends on the rest of the
    // conversation (or on the order results arrive in), which rewrites a prefix the provider
    // already cached.
    let rtk = RtkCompressor::default();
    let encoded = |request: &ConversationRequest| -> Vec<String> {
        rtk.compress_from(request.clone(), 0)
            .0
            .messages
            .iter()
            .map(|message| serde_json::to_string(message).unwrap())
            .collect()
    };
    let base = encoded(&conversation(8));
    for results in 9..=13 {
        let grown = encoded(&conversation(results));
        assert_eq!(
            &grown[..base.len()],
            &base[..],
            "prefix changed at {results} results"
        );
        assert!(grown.len() > base.len());
    }
    let (compressed, report) = rtk.compress_from(conversation(13), 0);
    assert_eq!(report.tool_results, 13);
    assert!(report.rewritten >= 12, "rewrote {}", report.rewritten);
    assert!(report.bytes_after * 10 < report.bytes_before);
    assert_eq!(compressed.messages.len(), conversation(13).messages.len());
}
