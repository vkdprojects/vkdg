//! Behaviour of the built-in packs on realistic text: what stays, what goes, and that every cut
//! is annotated with its exact size.

use std::fmt::Write as _;

use crate::packs::command::CommandOutputPack;
use crate::packs::diff::DiffPack;
use crate::packs::docker::DockerLogPack;
use crate::packs::file_list::FileListPack;
use crate::packs::generic::GenericPack;
use crate::packs::git::{GitLogPack, GitStatusPack};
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
fn file_lists_keep_thirty_paths() {
    let text = repeat(100, |i| format!("./src/module_{i:03}/lib.rs\n"));
    let out = FileListPack.apply(&text);
    assert_eq!(out.lines().count(), 31);
    assert!(out.lines().last().unwrap().starts_with("[rtk: "));
    assert!(accounted(&text, &out));
    let thirty = repeat(30, |i| format!("./src/module_{i:03}/lib.rs\n"));
    assert_eq!(FileListPack.apply(&thirty), thirty);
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
fn git_log_keeps_twenty_commits() {
    let text = repeat(50, |i| format!("{:07x} message {i}\n", 0x00ab_c000 + i));
    let out = GitLogPack.apply(&text);
    assert_eq!(out.lines().count(), 21);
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
fn hex_dumps_keep_eight_rows() {
    let text = repeat(30, |i| {
        format!(
            "{:08x}: 4865 6c6c 6f20 776f 726c 6421 0a00 0000  Hello world!....\n",
            i * 16
        )
    });
    let out = HexDumpPack.apply(&text);
    assert_eq!(out.lines().count(), 9);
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

    assert_eq!(GenericPack.apply("a\n\n\n\nb"), "a\n\nb");
}
