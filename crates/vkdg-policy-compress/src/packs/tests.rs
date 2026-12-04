//! Test output filter pack.
//!
//! Handles `cargo test`, Jest and pytest output. Drops only the lines that report a passing
//! test; failures, panics, summaries and everything else stay verbatim. Each run of dropped
//! lines is annotated with the bytes removed.

use crate::class::ContentClass;
use crate::mark::{render, Gaps};
use crate::FilterPack;

/// One passing test: `test x ... ok` (cargo), `PASS file` (Jest), `✓ case` (mocha/Jest verbose)
/// or `... PASSED` (pytest -v).
fn is_passing(line: &str) -> bool {
    let line = line.trim_end();
    let leading = line.trim_start();
    (line.starts_with("test ") && line.ends_with(" ... ok"))
        || line.starts_with("PASS ")
        || leading.starts_with('✓')
        || leading.starts_with('✔')
        || (line.contains(" PASSED") && !line.contains("FAILED"))
}

/// Removes the lines of passing tests from test runner output.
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
        let keep: Vec<bool> = lines.iter().map(|line| !is_passing(line)).collect();
        render(&lines, &keep, Gaps::InPlace)
    }
}
