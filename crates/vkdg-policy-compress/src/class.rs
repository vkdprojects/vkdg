//! Content class detection for RTK filter dispatch.
//!
//! `detect_class` looks for the signature of a known kind of tool output, strongest evidence
//! first, and answers `Generic` when it finds none. Structured data (JSON), diffs and source
//! code are recognised before any log-like class so that they are never mistaken for one:
//! those classes are *protected*, RTK leaves their exact bytes alone.

use serde::de::IgnoredAny;

/// Classifies a text blob so the correct `FilterPack` can be applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContentClass {
    CommandOutput,
    StackTrace,
    JsonOutput,
    FileList,
    Diff,
    Generic,
    GitStatus,
    GitLog,
    TypeScriptBuild,
    EslintOutput,
    NpmAudit,
    DockerLog,
    TestOutput,
    HexDump,
    /// Program text in any language. Detected so it is never mistaken for a log.
    SourceCode,
}

impl ContentClass {
    /// Classes whose exact bytes a model may need: structured data, diffs and code.
    /// RTK never rewrites them by default.
    pub fn is_protected(&self) -> bool {
        matches!(self, Self::JsonOutput | Self::Diff | Self::SourceCode)
    }
}

/// Detect the content class of `text`.
///
/// Every check is a line-level signature, not a substring hunt, so code or prose that merely
/// mentions a tool's vocabulary stays `Generic` or `SourceCode`. Runs in O(n) per check.
pub fn detect_class(text: &str) -> ContentClass {
    if is_json(text) {
        ContentClass::JsonOutput
    } else if is_diff(text) {
        ContentClass::Diff
    } else if is_stack_trace(text) {
        ContentClass::StackTrace
    } else if is_test_output(text) {
        ContentClass::TestOutput
    } else if is_typescript_build(text) {
        ContentClass::TypeScriptBuild
    } else if is_eslint(text) {
        ContentClass::EslintOutput
    } else if is_npm_audit(text) {
        ContentClass::NpmAudit
    } else if is_git_status(text) {
        ContentClass::GitStatus
    } else if looks_like_source(text) {
        ContentClass::SourceCode
    } else if is_git_log(text) {
        ContentClass::GitLog
    } else if is_docker_log(text) {
        ContentClass::DockerLog
    } else if is_hex_dump(text) {
        ContentClass::HexDump
    } else if is_file_list(text) {
        ContentClass::FileList
    } else if is_command_output(text) {
        ContentClass::CommandOutput
    } else {
        ContentClass::Generic
    }
}

fn nonblank(text: &str) -> impl Iterator<Item = &str> {
    text.lines().filter(|line| !line.trim().is_empty())
}

fn is_json(text: &str) -> bool {
    let trimmed = text.trim();
    let document = (trimmed.starts_with('{') || trimmed.starts_with('['))
        && serde_json::from_str::<IgnoredAny>(trimmed).is_ok();
    document || is_json_lines(trimmed)
}

/// One JSON object per line (NDJSON), at least two lines.
fn is_json_lines(text: &str) -> bool {
    let mut count = 0_usize;
    for line in nonblank(text) {
        let line = line.trim();
        if !line.starts_with('{') || serde_json::from_str::<IgnoredAny>(line).is_err() {
            return false;
        }
        count += 1;
    }
    count >= 2
}

/// `@@ -12,7 +12,8 @@` style hunk header.
fn is_hunk_header(line: &str) -> bool {
    line.strip_prefix("@@ -")
        .and_then(|rest| rest.split_once(" @@"))
        .is_some_and(|(ranges, _)| ranges.contains(" +"))
}

fn is_diff(text: &str) -> bool {
    let mut after_minus_header = false;
    for line in text.lines() {
        if line.starts_with("diff --git ") || is_hunk_header(line) {
            return true;
        }
        if after_minus_header && line.starts_with("+++ ") {
            return true;
        }
        after_minus_header = line.starts_with("--- ");
    }
    false
}

/// An indented `at ...` (JVM, Node) or `File "..."` (Python) stack frame line.
pub(crate) fn is_frame(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed.len() < line.len() && (trimmed.starts_with("at ") || trimmed.starts_with("File \""))
}

fn is_stack_trace(text: &str) -> bool {
    let frames = text.lines().filter(|line| is_frame(line)).take(3).count();
    frames == 3
        && (text
            .lines()
            .any(|line| line.starts_with("Traceback (most recent call"))
            || text.contains("Exception")
            || text.contains("Error"))
}

fn is_test_output(text: &str) -> bool {
    let cargo = text.lines().any(|line| line.starts_with("test result:"))
        && text
            .lines()
            .any(|line| line.starts_with("test ") && line.contains(" ... "));
    let jest = text
        .lines()
        .any(|line| line.starts_with("PASS ") || line.starts_with("FAIL "))
        && text.lines().any(|line| line.starts_with("Tests:"));
    let pytest = text.lines().any(|line| {
        line.starts_with("==") && (line.contains(" passed") || line.contains(" failed"))
    });
    cargo || jest || pytest
}

fn is_typescript_build(text: &str) -> bool {
    text.lines()
        .filter(|line| line.contains("error TS"))
        .take(2)
        .count()
        == 2
}

fn is_eslint(text: &str) -> bool {
    text.lines()
        .any(|line| line.trim_start().starts_with('✖') && line.contains("problem"))
}

fn is_npm_audit(text: &str) -> bool {
    text.contains("# npm audit report")
        || (text.contains("Severity:") && text.contains("npm audit fix"))
}

fn is_git_status(text: &str) -> bool {
    text.lines()
        .any(|line| line.starts_with("On branch ") || line.starts_with("HEAD detached "))
        && text.lines().any(|line| {
            let line = line.trim_start();
            [
                "modified:",
                "new file:",
                "deleted:",
                "renamed:",
                "Untracked files:",
                "Changes ",
            ]
            .iter()
            .any(|prefix| line.starts_with(prefix))
        })
}

/// Every non-blank line starts with an abbreviated commit hash and a space (`git log --oneline`).
fn is_git_log(text: &str) -> bool {
    let mut count = 0_usize;
    for line in nonblank(text) {
        let hash = line.bytes().take_while(u8::is_ascii_hexdigit).count();
        if !(7..=40).contains(&hash) || !line[hash..].starts_with(' ') {
            return false;
        }
        count += 1;
    }
    count >= 10
}

/// Most lines look like `service  | message` (`docker compose logs`).
fn is_docker_log(text: &str) -> bool {
    let mut total = 0_usize;
    let mut prefixed = 0_usize;
    for line in nonblank(text) {
        total += 1;
        if let Some((service, _)) = line.split_once('|') {
            let service = service.trim_end();
            if !service.is_empty()
                && service.len() <= 64
                && service
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
            {
                prefixed += 1;
            }
        }
    }
    total >= 10 && prefixed * 10 >= total * 8
}

/// Every line starts with an offset of 8 or more hex digits (`xxd`, `hexdump -C`).
fn is_hex_dump(text: &str) -> bool {
    let mut count = 0_usize;
    for line in nonblank(text) {
        let offset = line.bytes().take_while(u8::is_ascii_hexdigit).count();
        let rest = &line[offset..];
        if offset < 8 || !(rest.is_empty() || rest.starts_with(':') || rest.starts_with("  ")) {
            return false;
        }
        count += 1;
    }
    count >= 16
}

/// At least ten lines, every one a path without spaces.
fn is_file_list(text: &str) -> bool {
    let mut count = 0_usize;
    for line in nonblank(text) {
        let path = line.trim();
        let path_like = !path.contains(char::is_whitespace)
            && (path.starts_with('/')
                || path.starts_with("./")
                || path.starts_with("../")
                || (path.contains('/') && !path.contains("://")));
        if !path_like {
            return false;
        }
        count += 1;
    }
    count >= 10
}

/// A transcript that starts with a shell prompt line (`$ cmd`).
fn is_command_output(text: &str) -> bool {
    nonblank(text)
        .next()
        .is_some_and(|line| line.trim_start().starts_with("$ "))
}

const CODE_STARTS: &[&str] = &[
    "fn ",
    "pub ",
    "use ",
    "mod ",
    "impl ",
    "struct ",
    "enum ",
    "trait ",
    "let ",
    "const ",
    "static ",
    "async ",
    "match ",
    "#[",
    "#!",
    "def ",
    "class ",
    "import ",
    "elif ",
    "else:",
    "try:",
    "except ",
    "finally:",
    "function ",
    "export ",
    "module.exports",
    "require(",
    "var ",
    "package ",
    "public ",
    "private ",
    "protected ",
    "interface ",
    "namespace ",
    "using ",
    "func ",
    "#include",
    "#define",
    "#pragma",
    "<?php",
    "if (",
    "if(",
    "for (",
    "for(",
    "while (",
    "while(",
    "} else",
    "else {",
    "return ",
    "return;",
    "break;",
    "continue;",
    "try {",
    "catch (",
    "//",
    "/*",
    "*/",
];

/// Drops a leading line number as `cat -n`, editors and file-read tools print it.
fn strip_line_number(line: &str) -> &str {
    let digits = line.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 {
        return line;
    }
    let rest = &line[digits..];
    ["→", "\t", ": ", " | ", "| ", ":"]
        .iter()
        .find_map(|separator| rest.strip_prefix(separator))
        .map_or(line, str::trim_start)
}

fn is_code_line(line: &str) -> bool {
    let line = strip_line_number(line.trim());
    CODE_STARTS.iter().any(|prefix| line.starts_with(prefix))
        || (line.starts_with("from ") && line.contains(" import "))
        || (line.starts_with('@') && line.chars().nth(1).is_some_and(char::is_alphabetic))
        || (line.starts_with('<') && line.ends_with('>'))
        || matches!(line.chars().last(), Some('{' | '}' | ';'))
}

/// At least a third of the non-blank lines (and four of them) read like program text.
fn looks_like_source(text: &str) -> bool {
    let mut code = 0_usize;
    let mut total = 0_usize;
    for line in nonblank(text) {
        total += 1;
        if is_code_line(line) {
            code += 1;
        }
    }
    code >= 4 && code * 100 >= total * 35
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::{number_lines, repeat};

    const RUST: &str = "use std::fmt;\n\n/// A point.\npub struct Point {\n    x: i32,\n    y: i32,\n}\n\nimpl Point {\n    pub fn new(x: i32, y: i32) -> Self {\n        Self { x, y }\n    }\n}\n";
    const TYPESCRIPT: &str = "import { a } from './a';\n\nexport function total(items: number[]): number {\n  let sum = 0;\n  for (const item of items) {\n    sum += item;\n  }\n  return sum;\n}\n";
    const PYTHON: &str = "import os\nfrom pathlib import Path\n\ndef main():\n    path = Path(os.environ['HOME'])\n    if path.exists():\n        return 1\n    return 0\n";
    const GO: &str = "package main\n\nimport \"fmt\"\n\nfunc main() {\n\tfmt.Println(\"hi\")\n}\n";
    const JS_WITH_DOLLARS: &str = "const name = 'x';\nconst url = `https://example.test/${name}`;\nfunction run() {\n  console.log(`$ ${name}`);\n  return $('#id');\n}\nmodule.exports = run;\n";

    #[test]
    fn json_documents_and_json_lines_are_json() {
        assert_eq!(detect_class("{\n  \"a\": 1\n}"), ContentClass::JsonOutput);
        assert_eq!(detect_class("[1, 2, 3]"), ContentClass::JsonOutput);
        assert_eq!(
            detect_class("{\"a\":1}\n{\"a\":2}\n{\"a\":3}\n"),
            ContentClass::JsonOutput
        );
        // Broken or merely bracket-looking text is not JSON.
        assert_ne!(
            detect_class("[INFO] started\n[INFO] ready"),
            ContentClass::JsonOutput
        );
        assert_ne!(detect_class("{\"a\": 1"), ContentClass::JsonOutput);
    }

    #[test]
    fn diffs_are_recognised_by_their_structure() {
        let git = "diff --git a/x b/x\nindex 1..2 100644\n--- a/x\n+++ b/x\n@@ -1,2 +1,2 @@\n-old\n+new\n";
        assert_eq!(detect_class(git), ContentClass::Diff);
        assert_eq!(detect_class("--- a/x\n+++ b/x\n"), ContentClass::Diff);
        assert_eq!(
            detect_class("@@ -10,3 +10,4 @@ fn x\n ctx\n+add\n"),
            ContentClass::Diff
        );
        // A markdown rule or YAML document start is not a diff.
        assert_ne!(
            detect_class("--- \nsome text\n---\nmore"),
            ContentClass::Diff
        );
        assert_ne!(detect_class("@@ mention @@ in prose"), ContentClass::Diff);
    }

    #[test]
    fn source_code_is_never_command_output_even_with_dollars() {
        for (name, code) in [
            ("rust", RUST),
            ("typescript", TYPESCRIPT),
            ("python", PYTHON),
            ("go", GO),
            ("js", JS_WITH_DOLLARS),
        ] {
            assert_eq!(detect_class(code), ContentClass::SourceCode, "{name}");
        }
    }

    #[test]
    fn line_numbered_file_reads_are_still_source() {
        let numbered = number_lines(RUST, "\t");
        assert_eq!(detect_class(&numbered), ContentClass::SourceCode);
        let arrows = number_lines(TYPESCRIPT, "→");
        assert_eq!(detect_class(&arrows), ContentClass::SourceCode);
    }

    #[test]
    fn stack_traces_need_frames_and_an_error_word() {
        let java = "Exception in thread \"main\" java.lang.IllegalStateException: boom\n\tat a.B.c(B.java:1)\n\tat a.B.d(B.java:2)\n\tat a.B.e(B.java:3)\n";
        assert_eq!(detect_class(java), ContentClass::StackTrace);
        let node = "Error: boom\n    at f (/app/a.js:1:2)\n    at g (/app/b.js:3:4)\n    at h (/app/c.js:5:6)\n";
        assert_eq!(detect_class(node), ContentClass::StackTrace);
        let python = "Traceback (most recent call last):\n  File \"a.py\", line 1, in <module>\n    main()\n  File \"a.py\", line 2, in main\n    run()\n  File \"b.py\", line 3, in run\n    raise ValueError('x')\nValueError: x\n";
        assert_eq!(detect_class(python), ContentClass::StackTrace);
        assert_ne!(
            detect_class("Error: only a message\n"),
            ContentClass::StackTrace
        );
    }

    #[test]
    fn typescript_errors_detected_as_build_output() {
        let ts = "src/main.ts(42,5): error TS2345: Argument of type 'string'\nsrc/utils.ts(18,3): error TS2304: Cannot find name 'foo'\nFound 2 errors.";
        assert_eq!(detect_class(ts), ContentClass::TypeScriptBuild);
        assert_ne!(
            detect_class("one error TS2345 only"),
            ContentClass::TypeScriptBuild
        );
    }

    #[test]
    fn git_status_detected() {
        let status = "On branch main\nChanges not staged for commit:\n  modified: src/main.rs";
        assert_eq!(detect_class(status), ContentClass::GitStatus);
        assert_ne!(
            detect_class("modified: src/main.rs"),
            ContentClass::GitStatus
        );
    }

    #[test]
    fn test_runner_output_is_recognised() {
        let cargo = "running 2 tests\ntest a ... ok\ntest b ... FAILED\n\ntest result: FAILED. 1 passed; 1 failed";
        assert_eq!(detect_class(cargo), ContentClass::TestOutput);
        let jest =
            "PASS src/a.test.ts\nFAIL src/b.test.ts\nTests:       1 failed, 1 passed, 2 total\n";
        assert_eq!(detect_class(jest), ContentClass::TestOutput);
        let pytest = "collected 3 items\n\n==== 1 failed, 2 passed in 0.1s ====\n";
        assert_eq!(detect_class(pytest), ContentClass::TestOutput);
    }

    #[test]
    fn lint_and_audit_output_is_recognised() {
        let eslint = "/src/a.js\n  1:1  error  'x' is defined but never used  no-unused-vars\n\n✖ 1 problem (1 error, 0 warnings)\n";
        assert_eq!(detect_class(eslint), ContentClass::EslintOutput);
        let audit = "# npm audit report\n\nlodash  <4.17.21\nSeverity: high\nfix available via `npm audit fix`\n";
        assert_eq!(detect_class(audit), ContentClass::NpmAudit);
    }

    #[test]
    fn line_structured_classes_need_a_whole_text_of_matching_lines() {
        let log = repeat(12, |i| format!("{i:07x} commit message {i}\n"));
        assert_eq!(detect_class(&log), ContentClass::GitLog);
        let docker = repeat(12, |i| format!("web-1  | request {i} served\n"));
        assert_eq!(detect_class(&docker), ContentClass::DockerLog);
        let hex = repeat(20, |i| {
            format!(
                "{:08x}: 4865 6c6c 6f20 776f 726c 6421 0a00 0000  Hello world!....\n",
                i * 16
            )
        });
        assert_eq!(detect_class(&hex), ContentClass::HexDump);
        let files = repeat(12, |i| format!("./src/dir{i}/file.rs\n"));
        assert_eq!(detect_class(&files), ContentClass::FileList);
        assert_eq!(
            detect_class("$ ls\nfoo.txt\nbar.txt"),
            ContentClass::CommandOutput
        );

        // One odd line and the whole text is no longer that class.
        let mixed = format!("{files}this is not a path\n");
        assert_eq!(detect_class(&mixed), ContentClass::Generic);
    }

    #[test]
    fn prose_and_configs_stay_generic() {
        let prose = "The quick brown fox jumps over the lazy dog. $5 is the price.\nA second line of ordinary prose follows here.\nAnd a third.\n";
        assert_eq!(detect_class(prose), ContentClass::Generic);
        let yaml = "name: demo\nversion: 1\nitems:\n  - a\n  - b\n";
        assert_eq!(detect_class(yaml), ContentClass::Generic);
        assert_eq!(detect_class(""), ContentClass::Generic);
    }

    #[test]
    fn protected_classes_are_json_diff_and_source() {
        assert!(ContentClass::JsonOutput.is_protected());
        assert!(ContentClass::Diff.is_protected());
        assert!(ContentClass::SourceCode.is_protected());
        assert!(!ContentClass::TestOutput.is_protected());
        assert!(!ContentClass::Generic.is_protected());
    }
}
