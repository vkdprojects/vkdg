//! Cheap content classes of tool results, for traffic accounting.
//!
//! [`classify_result`] answers "what kind of output is this?" from a bounded sample of the text,
//! in one pass over the sampled lines: the first 4 KiB and, for a long text, the last 1 KiB. It
//! costs the same for a 2 KB result and a 2 MB one. The answer is a heuristic for reporting, an
//! estimate: it is not the decision RTK makes about a result (RTK classifies the whole text with
//! `detect_class`), and the two can disagree on borderline inputs.

use serde::de::IgnoredAny;

use crate::class::{
    grep_path, is_code_line, is_commit_line, is_frame, is_hunk_header, is_listed_path,
};
use crate::noise::is_build_noise;

/// Bytes read from the start of a result.
const HEAD_BYTES: usize = 4096;
/// Bytes read from the end of a result that is longer than the head sample plus this many.
const TAIL_BYTES: usize = 1024;
/// A text starting a line with a log level or timestamp within this many bytes counts as a log line.
const LEVEL_WINDOW_BYTES: usize = 48;

/// What a tool result is made of, coarsely. Eight classes keep a report small.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ResultClass {
    /// Command, build, listing and search output: line-oriented text RTK may shorten.
    Log,
    /// Test runner output (cargo, go, pytest, jest).
    TestOutput,
    /// Program text. Never rewritten.
    SourceCode,
    /// A JSON document or JSON lines. Never rewritten.
    Json,
    /// A unified diff. Never rewritten.
    Diff,
    /// A result the tool flagged as an error. Never rewritten.
    Error,
    /// Prose or other text no signature matches.
    Text,
    /// Nothing to classify: empty, an opaque blob, a hex dump, or a result carrying images.
    Other,
}

impl ResultClass {
    /// The number of classes.
    pub const COUNT: usize = 8;

    /// Every class, in the order a report lists them.
    pub const ALL: [Self; Self::COUNT] = [
        Self::Log,
        Self::TestOutput,
        Self::SourceCode,
        Self::Json,
        Self::Diff,
        Self::Error,
        Self::Text,
        Self::Other,
    ];

    /// The name a report uses: `log`, `test_output`, `source_code`, `json`, `diff`, `error`,
    /// `text` or `other`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Log => "log",
            Self::TestOutput => "test_output",
            Self::SourceCode => "source_code",
            Self::Json => "json",
            Self::Diff => "diff",
            Self::Error => "error",
            Self::Text => "text",
            Self::Other => "other",
        }
    }

    /// Position in [`Self::ALL`].
    pub const fn index(self) -> usize {
        self as usize
    }
}

fn prefix(text: &str, bytes: usize) -> &str {
    let mut end = bytes.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn suffix(text: &str, bytes: usize) -> &str {
    let mut start = text.len().saturating_sub(bytes);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}

/// A document that opens and closes like JSON. A short one is parsed to be sure; for a long one
/// the sample cannot be parsed, so what follows the opening bracket has to look like JSON.
fn looks_like_json(trimmed: &str) -> bool {
    let (Some(first), Some(last)) = (trimmed.chars().next(), trimmed.chars().next_back()) else {
        return false;
    };
    if !matches!((first, last), ('{', '}') | ('[', ']')) {
        return false;
    }
    if trimmed.len() <= HEAD_BYTES {
        return serde_json::from_str::<IgnoredAny>(trimmed).is_ok();
    }
    let next = trimmed[1..].trim_start().chars().next();
    if first == '{' {
        matches!(next, Some('"' | '}'))
    } else {
        matches!(
            next,
            Some('"' | '{' | '[' | ']' | '-' | '0'..='9' | 't' | 'f' | 'n')
        )
    }
}

fn is_diff_line(line: &str) -> bool {
    line.starts_with("diff --git ") || is_hunk_header(line)
}

fn is_cargo_test_line(line: &str) -> bool {
    let leading = line.trim_start();
    line.starts_with("test result:")
        || (line.starts_with("test ") && line.contains(" ... "))
        || (leading.starts_with("running ")
            && (leading.ends_with(" tests") || leading.ends_with(" test")))
}

fn is_go_test_line(line: &str) -> bool {
    let leading = line.trim_start();
    leading.starts_with("--- PASS")
        || leading.starts_with("--- FAIL")
        || line.starts_with("=== RUN")
        || line.starts_with("ok  \t")
        || line.starts_with("FAIL\t")
}

fn is_pytest_line(line: &str) -> bool {
    let banner = line.starts_with("==")
        && (line.contains(" passed")
            || line.contains(" failed")
            || line.contains("test session starts"));
    let progress = line.starts_with("collected ") && line.ends_with(" items");
    let verbose = line.contains("::")
        && (line.ends_with(" PASSED")
            || line.ends_with(" FAILED")
            || line.contains(" PASSED [")
            || line.contains(" FAILED ["));
    banner || progress || verbose
}

fn is_jest_line(line: &str) -> bool {
    let leading = line.trim_start();
    line.starts_with("PASS ")
        || line.starts_with("FAIL ")
        || line.starts_with("Tests:")
        || line.starts_with("Test Suites:")
        || leading.starts_with('✓')
        || leading.starts_with('✔')
}

fn is_test_line(line: &str) -> bool {
    is_cargo_test_line(line) || is_go_test_line(line) || is_pytest_line(line) || is_jest_line(line)
}

/// `2024-06-01T10:00:00Z ...`, `2024-06-01 10:00:00 ...`, `[2024-06-01 ...]` or `10:00:00 ...`.
fn starts_with_timestamp(line: &str) -> bool {
    let bytes = line.strip_prefix('[').unwrap_or(line).as_bytes();
    let digits = |from: usize, count: usize| {
        bytes.len() >= from + count && bytes[from..from + count].iter().all(u8::is_ascii_digit)
    };
    let date =
        digits(0, 4) && bytes.get(4) == Some(&b'-') && digits(5, 2) && bytes.get(7) == Some(&b'-');
    let time =
        digits(0, 2) && bytes.get(2) == Some(&b':') && digits(3, 2) && bytes.get(5) == Some(&b':');
    date || time
}

/// An upper-case level word near the start of the line (`INFO`, `ERROR`, ...).
fn has_level_tag(leading: &str) -> bool {
    let head = prefix(leading, LEVEL_WINDOW_BYTES);
    ["INFO", "WARN", "ERROR", "DEBUG", "TRACE", "FATAL"]
        .iter()
        .any(|tag| head.contains(tag))
}

/// The start of a diagnostic, a package-manager line, a git status or log line.
fn is_diagnostic_start(leading: &str) -> bool {
    [
        "error",
        "warning",
        "Error:",
        "npm ",
        "--> ",
        "On branch ",
        "Author: ",
    ]
    .iter()
    .any(|start| leading.starts_with(start))
}

/// A line of command, build, listing or search output.
fn is_log_line(line: &str) -> bool {
    let leading = line.trim_start();
    is_frame(line)
        || leading.starts_with("$ ")
        || starts_with_timestamp(leading)
        || has_level_tag(leading)
        || is_build_noise(line)
        || is_diagnostic_start(leading)
        || grep_path(line).is_some()
        || is_listed_path(line)
        || is_commit_line(line)
}

/// A row of a hex dump: an offset of eight or more hex digits, then `:` or two spaces.
fn is_hex_row(line: &str) -> bool {
    let offset = line.bytes().take_while(u8::is_ascii_hexdigit).count();
    offset >= 8 && (line[offset..].starts_with(':') || line[offset..].starts_with("  "))
}

/// Counts of the signatures seen on the sampled lines.
#[derive(Default)]
struct Scan {
    lines: usize,
    diff: usize,
    test: usize,
    log: usize,
    code: usize,
    json: usize,
    hex: usize,
    /// The first line is one long token without whitespace: a base64 body or a minified blob.
    opaque_first: bool,
}

impl Scan {
    fn observe(&mut self, line: &str) {
        let line = line.trim_end();
        if line.is_empty() {
            return;
        }
        self.lines += 1;
        if self.lines == 1 {
            self.opaque_first = line.len() >= 200 && !line.contains(char::is_whitespace);
        }
        self.diff += usize::from(is_diff_line(line));
        self.test += usize::from(is_test_line(line));
        self.log += usize::from(is_log_line(line));
        self.code += usize::from(is_code_line(line));
        self.json += usize::from(line.starts_with("{\"") && line.ends_with('}'));
        self.hex += usize::from(is_hex_row(line));
    }

    fn class(&self) -> ResultClass {
        let lines = self.lines;
        if self.diff > 0 {
            ResultClass::Diff
        } else if self.test >= 2 {
            ResultClass::TestOutput
        } else if self.json >= 3 && self.json * 10 >= lines * 8 {
            ResultClass::Json
        } else if lines >= 5 && self.log * 3 >= lines {
            ResultClass::Log
        } else if self.code >= 4 && self.code * 100 >= lines * 35 {
            ResultClass::SourceCode
        } else if (lines == 1 && self.opaque_first) || (self.hex >= 4 && self.hex * 2 >= lines) {
            ResultClass::Other
        } else {
            ResultClass::Text
        }
    }
}

/// The class of the text of a tool result that did not fail and carries no image. For a result
/// flagged as an error the caller uses [`ResultClass::Error`] without looking at the text.
pub fn classify_result(text: &str) -> ResultClass {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return ResultClass::Other;
    }
    if looks_like_json(trimmed) {
        return ResultClass::Json;
    }
    let mut scan = Scan::default();
    for line in prefix(text, HEAD_BYTES).lines() {
        scan.observe(line);
    }
    if text.len() > HEAD_BYTES + TAIL_BYTES {
        // The first line of the tail sample is usually cut in half.
        for line in suffix(text, TAIL_BYTES).lines().skip(1) {
            scan.observe(line);
        }
    }
    scan.class()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::repeat;

    const RUST: &str = "use std::fmt;\n\n/// A point.\npub struct Point {\n    x: i32,\n    y: i32,\n}\n\nimpl Point {\n    pub fn new(x: i32, y: i32) -> Self {\n        Self { x, y }\n    }\n}\n";

    // Plausible wrong impl refuted: one signature per class that real agent output does not
    // match, so the report would call a build log "text" and a test run "log".
    #[test]
    fn typical_agent_outputs_land_in_the_expected_class() {
        let cases: Vec<(&str, String, ResultClass)> = vec![
            (
                "cargo build",
                repeat(30, |i| format!("   Compiling crate{i} v1.0.0\n"))
                    + "    Finished dev profile in 3s\n",
                ResultClass::Log,
            ),
            (
                "cargo test",
                "running 3 tests\ntest a ... ok\ntest b ... ok\ntest c ... FAILED\n\ntest result: FAILED. 2 passed; 1 failed\n".into(),
                ResultClass::TestOutput,
            ),
            (
                "go test",
                "=== RUN   TestA\n--- PASS: TestA (0.00s)\nPASS\nok  \tgithub.com/a/b\t0.01s\n".into(),
                ResultClass::TestOutput,
            ),
            (
                "pytest",
                "============ test session starts ============\ncollected 3 items\n\ntests/test_a.py ...  [100%]\n\n============ 3 passed in 0.1s ============\n".into(),
                ResultClass::TestOutput,
            ),
            ("rust source", RUST.into(), ResultClass::SourceCode),
            (
                "json document",
                "{\n  \"a\": 1,\n  \"b\": [1, 2, 3]\n}\n".into(),
                ResultClass::Json,
            ),
            (
                "json lines",
                repeat(4, |i| format!("{{\"level\":\"info\",\"n\":{i}}}\n")),
                ResultClass::Json,
            ),
            (
                "diff",
                "diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -1,2 +1,2 @@\n-old\n+new\n".into(),
                ResultClass::Diff,
            ),
            (
                "grep hits",
                repeat(30, |i| format!("src/m{i}.rs:{}:    call();\n", i + 1)),
                ResultClass::Log,
            ),
            (
                "find paths",
                repeat(30, |i| format!("./src/dir{i}/file.rs\n")),
                ResultClass::Log,
            ),
            (
                "git log",
                repeat(8, |i| {
                    format!("commit {i:040x}\nAuthor: A Dev <dev@example.test>\nDate:   Mon Nov 3 10:00:00 2025 +0000\n\n    Fix thing {i}\n\n")
                }),
                ResultClass::Log,
            ),
            (
                "timestamped log",
                repeat(20, |i| format!("2024-06-01T10:00:{i:02}Z INFO request {i} served\n")),
                ResultClass::Log,
            ),
            (
                "prose",
                "The quick brown fox jumps over the lazy dog.\nA second line of ordinary prose follows here.\nAnd a third.\nAnd a fourth line.\nAnd a fifth.\n".into(),
                ResultClass::Text,
            ),
            (
                "yaml",
                "name: demo\nversion: 1\nitems:\n  - a\n  - b\n".into(),
                ResultClass::Text,
            ),
            ("empty", "  \n".into(), ResultClass::Other),
            ("opaque blob", "A".repeat(5_000), ResultClass::Other),
        ];
        for (name, text, expected) in cases {
            assert_eq!(classify_result(&text), expected, "{name}");
        }
    }

    // Plausible wrong impl refuted: scanning the whole text, whose cost then grows with the
    // result and which sees the log in the middle of a document that opens and closes as prose.
    #[test]
    fn only_the_start_and_the_end_of_a_long_text_are_read() {
        let prose = repeat(130, |i| {
            format!("Plain prose sentence number {i:03} goes here.\n")
        });
        let log = "2024-06-01T10:00:00Z INFO tick\n".repeat(1_000);
        let closing = repeat(60, |i| {
            format!("More plain prose, sentence {i:03}, to close.\n")
        });
        let text = format!("{prose}{log}{closing}");
        assert!(text.len() > HEAD_BYTES + TAIL_BYTES + log.len() / 2);
        assert_eq!(classify_result(&text), ResultClass::Text);
        // The same log as the whole result is a log.
        assert_eq!(classify_result(&log), ResultClass::Log);
    }

    // Plausible wrong impl refuted: a JSON test that only checks the first character, so a log
    // line list that starts with a bracket is reported as JSON, or a long JSON array is not.
    #[test]
    fn json_needs_to_look_like_json_whatever_its_size() {
        assert_eq!(
            classify_result("[INFO] started\n[INFO] ready\n[WARN] slow\n[INFO] done\n[INFO] bye\n"),
            ResultClass::Log
        );
        let long_array = format!(
            "[{}]",
            repeat(900, |i| format!("{{\"id\":{i},\"v\":\"x\"}},")) + "null"
        );
        assert!(long_array.len() > HEAD_BYTES * 2);
        assert_eq!(classify_result(&long_array), ResultClass::Json);
        let long_object = format!("{{\"items\":{long_array}}}");
        assert_eq!(classify_result(&long_object), ResultClass::Json);
        assert_eq!(classify_result("{ not json at all }"), ResultClass::Text);
    }

    // Plausible wrong impl refuted: log lines in a clock format (`12:30:45 ...`) read as search
    // hits and reported as something else; or a class list whose order drifts from the enum, so
    // the accounting array index and the report names disagree.
    #[test]
    fn names_and_order_are_the_documented_ones_and_clock_logs_are_logs() {
        let names: Vec<&str> = ResultClass::ALL
            .iter()
            .map(|class| class.as_str())
            .collect();
        assert_eq!(
            names,
            [
                "log",
                "test_output",
                "source_code",
                "json",
                "diff",
                "error",
                "text",
                "other"
            ]
        );
        for (position, class) in ResultClass::ALL.iter().enumerate() {
            assert_eq!(class.index(), position);
        }
        let clock = repeat(12, |i| format!("12:30:{i:02} request {i} served\n"));
        assert_eq!(classify_result(&clock), ResultClass::Log);
    }
}
