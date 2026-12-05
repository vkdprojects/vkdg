//! Test output filter pack.
//!
//! Handles `cargo test`, Jest, pytest and `go test` output. Drops only the lines that report a
//! passing test (and the build progress that precedes a run); failures, panics, summaries and
//! everything else stay verbatim. Each run of dropped lines is annotated with the bytes removed.

use crate::class::ContentClass;
use crate::mark::{collapse_repeats, render, Gaps, REPEAT_RUN};
use crate::noise::is_build_noise;
use crate::FilterPack;

/// Lines at each end of the output that a run of identical lines never eats into.
const WINDOW: usize = 5;

/// `tests/test_a.py::test_one PASSED [ 50%]`: a node id, the word `PASSED`, an optional
/// percentage. A failure detail that merely mentions PASSED (`E   assert status == PASSED`) is
/// not one.
fn is_pytest_passed(line: &str) -> bool {
    let Some(at) = line.rfind(" PASSED") else {
        return false;
    };
    let (id, after) = (&line[..at], line[at + " PASSED".len()..].trim());
    id.contains("::")
        && !id.starts_with(char::is_whitespace)
        && !id.starts_with("E ")
        && (after.is_empty() || (after.starts_with('[') && after.ends_with("%]")))
}

/// `tests/test_a.py ........ [ 14%]`: a file name followed by nothing but pass dots and an
/// optional percentage. A line with an `F`, `E` or `s` in it is not one.
fn is_pytest_dots(line: &str) -> bool {
    let Some((path, rest)) = line.split_once(' ') else {
        return false;
    };
    if !std::path::Path::new(path)
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("py"))
    {
        return false;
    }
    let rest = rest.trim_start();
    let dots = rest.bytes().take_while(|byte| *byte == b'.').count();
    let after = rest[dots..].trim();
    dots > 0 && (after.is_empty() || (after.starts_with('[') && after.ends_with("%]")))
}

/// `go test -v` chatter around each test: `=== RUN`, `=== PAUSE`, `=== CONT`, `=== NAME` and the
/// `--- PASS:` line. `--- FAIL:` and `--- SKIP:` lines, and the `ok`/`FAIL` line of each package,
/// are not chatter.
fn is_go_chatter(leading: &str) -> bool {
    ["--- PASS:", "=== RUN", "=== PAUSE", "=== CONT", "=== NAME"]
        .iter()
        .any(|prefix| leading.starts_with(prefix))
}

/// One passing test: `test x ... ok` (cargo), `PASS file` (Jest), `✓ case` (mocha/Jest verbose),
/// `... PASSED` or a row of dots (pytest) or the chatter of a passing `go test -v` case.
fn is_passing(line: &str) -> bool {
    let line = line.trim_end();
    let leading = line.trim_start();
    (line.starts_with("test ") && line.ends_with(" ... ok"))
        || line.starts_with("PASS ")
        || leading.starts_with('✓')
        || leading.starts_with('✔')
        || is_pytest_passed(line)
        || is_pytest_dots(line)
        || is_go_chatter(leading)
}

/// Removes the lines of passing tests, and the build progress before them, from test runner
/// output.
pub struct TestOutputPack;

impl FilterPack for TestOutputPack {
    fn id(&self) -> &'static str {
        "rtk:test-output"
    }

    fn handles(&self) -> ContentClass {
        ContentClass::TestOutput
    }

    fn description(&self) -> &'static str {
        "Drops passing-test lines from test output; failures and summaries stay verbatim"
    }

    fn estimated_reduction_pct(&self) -> u8 {
        80
    }

    fn apply(&self, text: &str) -> String {
        let lines: Vec<&str> = text.split_inclusive('\n').collect();
        let mut keep: Vec<bool> = lines
            .iter()
            .map(|line| !(is_passing(line) || is_build_noise(line)))
            .collect();
        collapse_repeats(&lines, &mut keep, REPEAT_RUN, WINDOW, WINDOW);
        render(&lines, &keep, Gaps::InPlace)
    }
}
