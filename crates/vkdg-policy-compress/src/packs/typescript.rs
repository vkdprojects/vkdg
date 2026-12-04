//! TypeScript build output filter pack.
//!
//! Handles `tsc` compiler output: keeps the first 20 errors with their continuation lines and the
//! `Found N errors` summary, and annotates the bytes of everything else with one trailing marker.

use crate::class::ContentClass;
use crate::mark::{render, Gaps};
use crate::FilterPack;

const MAX_ERRORS: usize = 20;

/// Shortens TypeScript compiler (`tsc`) output.
///
/// An error is a line containing `error TS` or `error:`. The first 20 stay together with the
/// indented lines that explain them; later errors and unrelated lines are cut.
pub struct TypeScriptBuildPack;

impl FilterPack for TypeScriptBuildPack {
    fn id(&self) -> &'static str {
        "rtk:typescript-build"
    }

    fn handles(&self) -> ContentClass {
        ContentClass::TypeScriptBuild
    }

    fn description(&self) -> &'static str {
        "Shortens tsc output; keeps the first 20 errors and the summary line"
    }

    fn estimated_reduction_pct(&self) -> u8 {
        75
    }

    fn apply(&self, text: &str) -> String {
        let lines: Vec<&str> = text.split_inclusive('\n').collect();
        let mut errors = 0_usize;
        let mut in_kept_error = false;
        let keep: Vec<bool> = lines
            .iter()
            .map(|line| {
                if line.contains("error TS") || line.contains("error:") {
                    errors += 1;
                    in_kept_error = errors <= MAX_ERRORS;
                    in_kept_error
                } else if line.starts_with(char::is_whitespace) && !line.trim().is_empty() {
                    in_kept_error
                } else {
                    line.starts_with("Found ") || line.starts_with("Errors ")
                }
            })
            .collect();
        render(&lines, &keep, Gaps::Trailing)
    }
}
