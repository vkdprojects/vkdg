//! Behaviour of the built-in packs on realistic text: what stays, what goes, and that every cut
//! is annotated with its exact size.

use std::fmt::Write as _;

use crate::packs::build::BuildLogPack;
use crate::packs::command::CommandOutputPack;
use crate::packs::diff::DiffPack;
use crate::packs::docker::DockerLogPack;
use crate::packs::file_list::FileListPack;
use crate::packs::generic::GenericPack;
use crate::packs::git::{GitLogPack, GitStatusPack};
use crate::packs::grep::GrepOutputPack;
use crate::packs::hex::HexDumpPack;
use crate::packs::json::{minify, JsonOutputPack};
use crate::packs::lint::{EslintOutputPack, NpmAuditPack};
use crate::packs::stack_trace::StackTracePack;
use crate::packs::tests::TestOutputPack;
use crate::packs::typescript::TypeScriptBuildPack;
use crate::testkit::{accounted, repeat};
use crate::FilterPack;

fn markers(text: &str) -> usize {
    text.matches("[rtk: ").count()
}

#[test]
fn command_output_keeps_the_ends_and_the_failures_of_the_middle() {
    let mut text = String::from("$ make\n");
    for i in 0..100 {
        if i == 60 {
            text.push_str("error: linker failed at step 60\n");
        } else {
            let _ = writeln!(text, "compile unit {i:03}");
        }
    }
    let out = CommandOutputPack.apply(&text);
    assert!(out.starts_with("$ make\n"));
    assert!(out.contains("error: linker failed at step 60"));
    assert!(out.ends_with("compile unit 099\n"));
    assert!(!out.contains("compile unit 030"));
    assert_eq!(
        markers(&out),
        2,
        "one cut before and one after the failure line"
    );
    assert!(accounted(&text, &out));
}

#[test]
fn command_output_of_fifty_lines_or_less_is_untouched() {
    let text = repeat(50, |i| format!("line {i}\n"));
    assert_eq!(CommandOutputPack.apply(&text), text);
}

#[test]
fn python_frames_travel_with_their_source_lines() {
    let mut text = String::from("Traceback (most recent call last):\n");
    for i in 0..20 {
        let _ = write!(
            text,
            "  File \"app/mod{i}.py\", line {}, in fn{i}\n    call_{i}()\n",
            i + 1
        );
    }
    text.push_str("ValueError: bad value\n");
    let out = StackTracePack.apply(&text);
    assert!(out.starts_with("Traceback (most recent call last):\n"));
    assert!(out.ends_with("ValueError: bad value\n"));
    assert_eq!(out.matches("File \"").count(), 7);
    assert_eq!(
        out.lines().filter(|l| l.starts_with("    call_")).count(),
        7
    );
    assert!(out.contains("fn0") && out.contains("fn19") && !out.contains("fn10"));
    assert!(accounted(&text, &out));
}

#[test]
fn short_stack_traces_are_untouched() {
    let text = "Error: boom\n    at a (a.js:1:1)\n    at b (b.js:2:2)\n    at c (c.js:3:3)\n";
    assert_eq!(StackTracePack.apply(text), text);
}

#[test]
fn file_lists_keep_the_first_thirty_paths_and_the_last_ten() {
    let text = repeat(100, |i| format!("./src/module_{i:03}/lib.rs\n"));
    let out = FileListPack.apply(&text);
    assert_eq!(out.lines().count(), 30 + 1 + 10);
    // Each path is 23 bytes plus its line break; paths 30 to 89, sixty of them, go.
    assert_eq!(out.lines().nth(30), Some("[rtk: 1440 bytes removed]"));
    assert!(out.starts_with("./src/module_000/lib.rs\n"));
    assert!(out.ends_with("./src/module_099/lib.rs\n"));
    assert!(accounted(&text, &out));
    let forty = repeat(40, |i| format!("./src/module_{i:03}/lib.rs\n"));
    assert_eq!(FileListPack.apply(&forty), forty);
}

// Plausible wrong impl refuted: dropping a `find` failure message with the paths around it, or
// the opposite, keeping every path whose name contains `error` and so never shortening a
// listing of a project that has an `error.rs` in each directory.
#[test]
fn file_lists_keep_failure_messages_but_not_paths_that_merely_say_error() {
    let mut text = String::new();
    for i in 0..100 {
        if i == 50 {
            text.push_str("find: './secret': Permission denied\n");
        }
        let _ = writeln!(text, "./src/error_{i:03}/fail_fast.rs");
    }
    let out = FileListPack.apply(&text);
    assert!(out.contains("find: './secret': Permission denied"));
    assert!(!out.contains("./src/error_050/") && !out.contains("./src/error_040/"));
    // Thirty paths, the message, ten paths and the two markers on either side of the message.
    assert_eq!(
        out.lines().filter(|l| !l.starts_with("[rtk: ")).count(),
        30 + 1 + 10
    );
    assert_eq!(markers(&out), 2);
    assert!(accounted(&text, &out));
}

#[test]
fn git_status_caps_every_section_but_keeps_its_headers() {
    let mut text = String::from("On branch main\nChanges not staged for commit:\n  (use \"git add <file>...\" to update what will be committed)\n");
    for i in 0..25 {
        let _ = writeln!(text, "\tmodified:   src/f{i}.rs");
    }
    text.push_str(
        "\nUntracked files:\n  (use \"git add <file>...\" to include in what will be committed)\n",
    );
    for i in 0..25 {
        let _ = writeln!(text, "\tscratch/u{i}.txt");
    }
    text.push_str("\nno changes added to commit (use \"git add\" and/or \"git commit -a\")\n");
    let out = GitStatusPack.apply(&text);
    assert_eq!(out.matches("\tmodified:").count(), 10);
    assert_eq!(out.matches("\tscratch/").count(), 10);
    assert_eq!(markers(&out), 2);
    assert!(out.contains("On branch main") && out.contains("Untracked files:"));
    assert!(out.contains("no changes added to commit"));
    assert!(accounted(&text, &out));
}

#[test]
fn git_log_keeps_the_newest_twenty_commits_and_the_oldest_three() {
    let text = repeat(50, |i| format!("{:07x} message {i}\n", 0x00ab_c000 + i));
    let out = GitLogPack.apply(&text);
    assert_eq!(out.lines().count(), 20 + 1 + 3);
    // Commits 20 to 46 go: 27 lines of 19 bytes (a two-digit message number).
    assert_eq!(out.lines().nth(20), Some("[rtk: 513 bytes removed]"));
    assert!(out.contains("message 19") && out.contains("message 47") && out.contains("message 49"));
    assert!(!out.contains("message 20\n") && !out.contains("message 46\n"));
    assert!(accounted(&text, &out));
}

#[test]
fn typescript_keeps_twenty_errors_with_their_details_and_the_summary() {
    let mut text = String::from("Starting compilation...\n");
    for i in 0..50 {
        let _ = writeln!(
            text,
            "src/a{i}.ts(1,1): error TS2322: Type 'string' is not assignable to type 'number'."
        );
        let _ = writeln!(text, "  Detail line for error {i}");
    }
    text.push_str("\nFound 50 errors in 50 files.\n\nWatching for file changes.\n");
    let out = TypeScriptBuildPack.apply(&text);
    assert_eq!(out.lines().filter(|l| l.contains("error TS")).count(), 20);
    assert!(out.contains("Detail line for error 19") && !out.contains("Detail line for error 20"));
    assert!(out.contains("Found 50 errors in 50 files."));
    assert!(!out.contains("Starting compilation") && !out.contains("Watching for"));
    assert_eq!(markers(&out), 1);
    assert!(accounted(&text, &out));
}

#[test]
fn eslint_keeps_the_summary_and_the_headers_of_kept_diagnostics_only() {
    let mut text = String::new();
    for file in 0..5 {
        let _ = writeln!(text, "/src/f{file}.js");
        for n in 0..10 {
            let _ = writeln!(
                text,
                "  {n}:1  error  'v{n}' is defined but never used  no-unused-vars"
            );
        }
        text.push('\n');
    }
    text.push_str("/src/clean.js\n\n✖ 50 problems (50 errors, 0 warnings)\n");
    let out = EslintOutputPack.apply(&text);
    assert_eq!(out.matches("  error  ").count(), 30);
    assert!(out.contains("/src/f0.js") && out.contains("/src/f2.js"));
    assert!(!out.contains("/src/f3.js") && !out.contains("/src/clean.js"));
    assert!(out.contains("✖ 50 problems (50 errors, 0 warnings)"));
    assert!(accounted(&text, &out));
}

#[test]
fn npm_audit_keeps_the_start_and_the_end() {
    let mut text = String::from("# npm audit report\n");
    for i in 0..100 {
        let _ = writeln!(text, "pkg-{i}  <1.{i}.0");
    }
    text.push_str(
        "100 vulnerabilities (3 low, 97 high)\nTo address all issues, run:\n  npm audit fix\n",
    );
    let out = NpmAuditPack.apply(&text);
    assert!(out.starts_with("# npm audit report\n"));
    assert!(out.contains("100 vulnerabilities") && out.contains("npm audit fix"));
    assert_eq!(out.lines().count(), 40 + 1 + 10);
    assert!(accounted(&text, &out));
}

#[test]
fn docker_logs_keep_each_services_ends_and_the_failures() {
    let mut text = String::from("migrate exited with code 0\n");
    for i in 0..30 {
        let _ = writeln!(text, "web-1  | GET /page/{i} 200");
        let _ = writeln!(text, "db-1   | checkpoint {i} complete");
        if i == 15 {
            text.push_str("db-1   | ERROR: deadlock detected\n");
        }
    }
    let out = DockerLogPack.apply(&text);
    assert!(out.contains("migrate exited with code 0"));
    assert_eq!(out.lines().filter(|l| l.starts_with("web-1")).count(), 5);
    assert_eq!(out.lines().filter(|l| l.starts_with("db-1")).count(), 6);
    assert!(out.contains("GET /page/0 ") && out.contains("GET /page/29 "));
    assert!(!out.contains("GET /page/10 "));
    assert!(out.contains("ERROR: deadlock detected"));
    assert_eq!(markers(&out), 1);
    assert!(accounted(&text, &out));
}

#[test]
fn test_output_drops_only_the_passing_lines() {
    let mut text = String::from("running 60 tests\n");
    for i in 0..58 {
        let _ = writeln!(text, "test suite::t{i:03} ... ok");
    }
    text.push_str("test suite::bad ... FAILED\ntest suite::ignored ... ignored\n\nfailures:\n\n---- suite::bad stdout ----\nthread 'suite::bad' panicked at src/lib.rs:5:9:\nassertion `left == right` failed\n  left: 1\n right: 2\n\nfailures:\n    suite::bad\n\ntest result: FAILED. 58 passed; 1 failed; 1 ignored\n");
    let out = TestOutputPack.apply(&text);
    assert!(!out.contains(" ... ok"));
    for kept in [
        "running 60 tests",
        "test suite::bad ... FAILED",
        "test suite::ignored ... ignored",
        "panicked at src/lib.rs:5:9",
        "  left: 1",
        " right: 2",
        "    suite::bad",
        "test result: FAILED. 58 passed; 1 failed; 1 ignored",
    ] {
        assert!(out.contains(kept), "missing {kept:?}");
    }
    assert_eq!(markers(&out), 1);
    assert!(accounted(&text, &out));
}

#[test]
fn jest_and_pytest_passes_go_failures_stay() {
    let jest = "PASS src/a.test.ts\nPASS src/c.test.ts\nFAIL src/b.test.ts\n  ● suite › case\n    expect(received).toBe(expected)\nTests:       1 failed, 2 passed, 3 total\n";
    let out = TestOutputPack.apply(jest);
    assert!(
        !out.contains("PASS src")
            && out.contains("FAIL src/b.test.ts")
            && out.contains("expect(received)")
    );
    assert!(accounted(jest, &out));

    let pytest = "tests/test_a.py::test_one PASSED [ 50%]\ntests/test_b.py::test_two FAILED [100%]\nE   assert 1 == 2\n==== 1 failed, 1 passed in 0.1s ====\n";
    let out = TestOutputPack.apply(pytest);
    assert!(
        !out.contains("test_one")
            && out.contains("test_two FAILED")
            && out.contains("assert 1 == 2")
    );
    assert!(accounted(pytest, &out));
}

#[test]
fn hex_dumps_keep_the_first_eight_rows_and_the_last_two() {
    let text = repeat(30, |i| {
        format!(
            "{:08x}: 4865 6c6c 6f20 776f 726c 6421 0a00 0000  Hello world!....\n",
            i * 16
        )
    });
    let out = HexDumpPack.apply(&text);
    assert_eq!(out.lines().count(), 8 + 1 + 2);
    // Twenty rows of 68 bytes go.
    assert_eq!(out.lines().nth(8), Some("[rtk: 1360 bytes removed]"));
    assert!(out.ends_with("000001d0: 4865 6c6c 6f20 776f 726c 6421 0a00 0000  Hello world!....\n"));
    assert!(accounted(&text, &out));
}

#[test]
fn json_minification_only_removes_whitespace_between_tokens() {
    let doc =
        "{ \"a\": \"x\\\\\", \"b\": \"y z\",\n  \"c\": [ 1,  2.50, 1e3 ] ,\t\"d\": \"q\\\" r\" }\n";
    assert_eq!(
        minify(doc).unwrap(),
        "{\"a\":\"x\\\\\",\"b\":\"y z\",\"c\":[1,2.50,1e3],\"d\":\"q\\\" r\"}"
    );
    assert_eq!(JsonOutputPack.apply(doc), minify(doc).unwrap());
    assert!(minify("{\"a\": 1").is_none());
    assert!(minify("{\"a\": 1} {\"b\": 2}").is_none());
    assert_eq!(JsonOutputPack.apply("  not json  "), "not json");
}

#[test]
fn diff_and_generic_packs_keep_their_documented_behaviour() {
    let mut diff = String::from("diff --git a/x b/x\n@@ -1,60 +1,60 @@\n");
    for i in 0..100 {
        let _ = writeln!(diff, "+line{i}");
    }
    let out = DiffPack.apply(&diff);
    assert_eq!(out.lines().count(), 2 + 40 + 1);
    assert!(out.contains("... [diff truncated] ..."));

    // Blank lines are content, not a run to collapse.
    assert_eq!(GenericPack.apply("a\n\n\n\nb"), "a\n\n\n\nb");
    let text = format!("one\ntwo\nthree\n{}four\nfive\nsix\n", "same\n".repeat(12));
    // Twelve identical lines: the first stays, the other eleven of 5 bytes go.
    assert_eq!(
        GenericPack.apply(&text),
        "one\ntwo\nthree\nsame\n[rtk: 55 bytes removed]\nfour\nfive\nsix\n"
    );
}

// Plausible wrong impl refuted: a cap on the failure lines kept from the middle (the old limit
// was twenty), which drops the failure an agent needs once a log has many.
#[test]
fn command_output_keeps_every_failure_line_of_the_middle_and_one_of_a_repeated_run() {
    let mut text = String::from("$ make\n");
    for i in 0..100 {
        if i % 2 == 0 {
            let _ = writeln!(text, "error: step {i} failed");
        } else {
            let _ = writeln!(text, "compile unit {i:03}");
        }
    }
    let out = CommandOutputPack.apply(&text);
    for i in (0..100).step_by(2) {
        assert!(out.contains(&format!("error: step {i} failed")), "lost {i}");
    }
    assert!(!out.contains("compile unit 051"));
    assert!(accounted(&text, &out));

    // The same failure printed forty times in a row is kept once, in the middle of the output.
    let mut looped = String::from("$ run\n");
    for i in 0..30 {
        let _ = writeln!(looped, "start {i:02}");
    }
    looped.push_str(&"error: connection refused\n".repeat(40));
    for i in 0..30 {
        let _ = writeln!(looped, "retry {i:02}");
    }
    let out = CommandOutputPack.apply(&looped);
    assert_eq!(out.matches("error: connection refused").count(), 1);
    assert!(accounted(&looped, &out));
}

// Plausible wrong impl refuted: dropping the warning blocks and the error with the progress,
// or keeping the progress; or cutting the head and tail context (the first and last lines).
#[test]
fn build_logs_lose_their_progress_and_keep_warnings_errors_and_the_ends() {
    let mut text = repeat(60, |i| format!("   Compiling crate{i:02} v1.{i}.0\n"));
    text.push_str("warning: unused variable: `x`\n --> src/lib.rs:3:9\n  |\n3 |     let x = 1;\n  |         ^ help: if this is intentional, prefix it with an underscore\n");
    text.push_str(&repeat(60, |i| {
        format!("   Compiling dep{i:02} v0.{i}.1\n")
    }));
    text.push_str("error[E0308]: mismatched types\n --> src/main.rs:5:18\n  |\n5 |     let n: u32 = \"a\";\n  |            ---   ^^^ expected `u32`, found `&str`\n\nerror: could not compile `app` (bin \"app\") due to 1 previous error\n");
    let out = BuildLogPack.apply(&text);
    for kept in [
        "warning: unused variable: `x`",
        "  |         ^ help: if this is intentional",
        "error[E0308]: mismatched types",
        "--> src/main.rs:5:18",
        "expected `u32`, found `&str`",
        "error: could not compile `app` (bin \"app\") due to 1 previous error",
        "Compiling crate00 v1.0.0",
        "Compiling crate07 v1.7.0",
        "Compiling dep52 v0.52.1",
        "Compiling dep59 v0.59.1",
    ] {
        assert!(out.contains(kept), "missing {kept:?}");
    }
    assert!(!out.contains("Compiling crate08 ") && !out.contains("Compiling dep51 "));
    // crate08..crate59: two lines of 28 bytes and fifty of 29; dep00..dep51: ten of 26, forty-two of 27.
    assert_eq!(markers(&out), 2);
    assert!(out.contains("[rtk: 1506 bytes removed]"));
    assert!(out.contains("[rtk: 1394 bytes removed]"));
    assert!(accounted(&text, &out));
}

// Plausible wrong impl refuted: capping hits by position alone (the first lines of the output),
// so most files that matched disappear; or dropping grep's own failure messages with the hits.
#[test]
fn search_output_shows_every_early_file_a_few_hits_and_keeps_grep_failures() {
    let mut text = String::new();
    for file in 0..20 {
        for hit in 0..10 {
            let _ = writeln!(text, "src/f{file:02}.rs:{}:    call_{hit}();", hit + 1);
        }
        if file == 12 {
            text.push_str("grep: src/secret.rs: Permission denied\n");
        }
    }
    let out = GrepOutputPack.apply(&text);
    // The head window holds f00, f01 and the first five hits of f02.
    assert!(out.contains("src/f00.rs:10:") && out.contains("src/f02.rs:5:"));
    assert!(!out.contains("src/f02.rs:6:"));
    // In between, three hits per file for f03..f15 and the first of f16: forty lines.
    assert!(out.contains("src/f03.rs:3:") && !out.contains("src/f03.rs:4:"));
    assert!(out.contains("src/f16.rs:1:") && !out.contains("src/f16.rs:2:"));
    assert!(!out.contains("src/f17.rs") && !out.contains("src/f18.rs"));
    // The tail window is all of f19; grep's own message is kept, not counted as a hit.
    assert!(out.contains("src/f19.rs:1:") && out.contains("src/f19.rs:10:"));
    assert!(out.contains("grep: src/secret.rs: Permission denied"));
    assert_eq!(
        out.lines()
            .filter(|line| !line.starts_with("[rtk: "))
            .count(),
        25 + 40 + 10 + 1
    );
    assert!(accounted(&text, &out));
    // A short result is left whole.
    let short = repeat(30, |i| format!("src/f{i:02}.rs:1:    call();\n"));
    assert_eq!(GrepOutputPack.apply(&short), short);
}

// Plausible wrong impl refuted: dropping `go test -v` chatter together with the failure of the
// test it surrounds, or leaving the chatter of passing tests in place.
#[test]
fn go_test_chatter_goes_and_failures_and_package_lines_stay() {
    let mut text = repeat(100, |i| {
        format!("=== RUN   Test{i:03}\n--- PASS: Test{i:03} (0.00s)\n")
    });
    text.push_str("=== RUN   TestBroken\n    broken_test.go:12: expected 3, got 4\n--- FAIL: TestBroken (0.00s)\nFAIL\nFAIL\tgithub.com/acme/app/pkg\t0.012s\n");
    let out = TestOutputPack.apply(&text);
    assert!(!out.contains("=== RUN") && !out.contains("--- PASS"));
    for kept in [
        "    broken_test.go:12: expected 3, got 4",
        "--- FAIL: TestBroken (0.00s)",
        "FAIL\tgithub.com/acme/app/pkg\t0.012s",
    ] {
        assert!(out.contains(kept), "missing {kept:?}");
    }
    // 100 pairs of 18 + 26 bytes and the `=== RUN   TestBroken` line of 21.
    assert_eq!(markers(&out), 1);
    assert!(out.starts_with("[rtk: 4421 bytes removed]\n"));
    assert!(accounted(&text, &out));
}

// Plausible wrong impl refuted: dropping pytest's progress lines without regard to what is on
// them, which loses the line with the `F`; or reading any mention of PASSED as a passing test.
#[test]
fn pytest_progress_dots_go_and_a_line_with_a_failure_stays() {
    let mut text = String::from("============================= test session starts =============================\ncollected 600 items\n\n");
    for i in 0..50 {
        if i == 25 {
            text.push_str("tests/test_mod25.py ....F....... [100%]\n");
        } else {
            let _ = writeln!(text, "tests/test_mod{i:02}.py ............ [100%]");
        }
    }
    text.push_str("\n=================================== FAILURES ===================================\nE   AssertionError: status was PASSED\ntests/test_mod25.py:12: AssertionError\n=========================== short test summary info ============================\nFAILED tests/test_mod25.py::test_x - AssertionError\n======================== 1 failed, 599 passed in 3.21s =========================\n");
    let out = TestOutputPack.apply(&text);
    for kept in [
        "collected 600 items",
        "tests/test_mod25.py ....F....... [100%]",
        "E   AssertionError: status was PASSED",
        "FAILED tests/test_mod25.py::test_x - AssertionError",
        "1 failed, 599 passed in 3.21s",
    ] {
        assert!(out.contains(kept), "missing {kept:?}");
    }
    assert!(!out.contains("tests/test_mod00.py") && !out.contains("tests/test_mod49.py"));
    // Lines 0..24 (25 of 40 bytes) and 26..49 (24 of 40 bytes) go.
    assert!(out.contains("[rtk: 1000 bytes removed]") && out.contains("[rtk: 960 bytes removed]"));
    assert!(accounted(&text, &out));
}

// Plausible wrong impl refuted: a git log pack that only understands `--oneline`, or one that
// cuts in the middle of a commit and leaves a header without its message.
#[test]
fn full_format_git_log_keeps_whole_commits_at_both_ends() {
    let text = repeat(40, |i| {
        format!("commit {i:040x}\nAuthor: A Dev <dev@example.test>\nDate:   Mon Nov 3 10:00:00 2025 +0000\n\n    Fix thing {i:02}\n\n")
    });
    let out = GitLogPack.apply(&text);
    let hash = |i: usize| format!("commit {i:040x}");
    for kept in [0, 19, 37, 38, 39] {
        assert!(out.contains(&hash(kept)), "missing commit {kept}");
        assert!(out.contains(&format!("Fix thing {kept:02}\n")));
    }
    for gone in [20, 30, 36] {
        assert!(!out.contains(&hash(gone)) && !out.contains(&format!("Fix thing {gone:02}\n")));
    }
    // Commits 20 to 36, seventeen blocks of 138 bytes, go.
    assert_eq!(markers(&out), 1);
    assert!(out.contains("[rtk: 2346 bytes removed]"));
    assert!(accounted(&text, &out));
}

// Plausible wrong impl refuted: capping errors by count alone, so a new kind of error that
// first appears after the twentieth line is invisible to the agent.
#[test]
fn typescript_and_eslint_keep_the_first_error_of_every_kind() {
    let mut tsc = String::new();
    for i in 0..30 {
        let code = match i {
            25 => "TS2304",
            27 => "TS7006",
            _ => "TS2322",
        };
        let _ = writeln!(tsc, "src/a{i}.ts(1,1): error {code}: Something is wrong");
        let _ = writeln!(tsc, "  Detail {i}");
    }
    tsc.push_str("\nFound 30 errors in 30 files.\n");
    let out = TypeScriptBuildPack.apply(&tsc);
    assert_eq!(out.lines().filter(|l| l.contains("error TS")).count(), 22);
    assert!(out.contains("TS2304") && out.contains("Detail 25") && out.contains("TS7006"));
    assert!(!out.contains("src/a24.ts") && !out.contains("src/a28.ts"));
    assert!(out.contains("Found 30 errors in 30 files."));
    assert!(accounted(&tsc, &out));

    let mut lint = String::from("/src/a.js\n");
    for n in 0..35 {
        let _ = writeln!(
            lint,
            "  {n}:1  error  'v{n}' is defined but never used  no-unused-vars"
        );
    }
    lint.push_str("  40:3  error  Expected '===' and instead saw '=='  eqeqeq\n\n✖ 36 problems (36 errors, 0 warnings)\n");
    let out = EslintOutputPack.apply(&lint);
    assert_eq!(out.matches("no-unused-vars").count(), 30);
    assert!(out.contains("eqeqeq") && out.contains("/src/a.js"));
    assert!(out.contains("✖ 36 problems (36 errors, 0 warnings)"));
    assert!(accounted(&lint, &out));
}

// Plausible wrong impl refuted: a cap on the failure lines a docker log keeps per run (the old
// limit was thirty), which drops the thirty-first failure of a noisy service.
#[test]
fn docker_logs_keep_every_failure_line() {
    let mut text = String::new();
    for i in 0..100 {
        if i % 2 == 1 && (10..90).contains(&i) {
            let _ = writeln!(text, "app-1  | ERROR: attempt {i} failed");
        } else {
            let _ = writeln!(text, "app-1  | tick {i}");
        }
    }
    let out = DockerLogPack.apply(&text);
    for i in (11..90).step_by(2) {
        assert!(
            out.contains(&format!("ERROR: attempt {i} failed")),
            "lost {i}"
        );
    }
    assert!(!out.contains("tick 50\n"));
    assert!(accounted(&text, &out));
}
