//! Lint output filter packs.
//!
//! Two packs cover common JS ecosystem output:
//! - `EslintOutputPack` — `ESLint` stylish output.
//! - `NpmAuditPack`     — `npm audit` vulnerability reports.
//!
//! Both keep the lines that carry the findings and annotate the bytes they cut.

use std::collections::HashSet;

use crate::class::ContentClass;
use crate::mark::{head_tail, render, Gaps};
use crate::FilterPack;

const MAX_DIAGNOSTICS: usize = 30;
const AUDIT_HEAD: usize = 40;
const AUDIT_TAIL: usize = 10;

/// The `✖ N problems (...)` line of the stylish formatter.
fn is_summary(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed.starts_with('✖') || trimmed.contains("problems (") || trimmed.contains("problem (")
}

/// The rule a diagnostic line names: its last word (`no-unused-vars`). Only indented lines are
/// diagnostics; file headers are not.
fn rule_of(line: &str) -> Option<&str> {
    if !line.starts_with(char::is_whitespace) {
        return None;
    }
    line.split_whitespace().last()
}

/// Shortens `ESLint` output.
///
/// Keeps the summary line, the first 30 diagnostics (lines mentioning `error` or `warning`), the
/// first diagnostic of every rule beyond that (so no kind of finding disappears) and the file
/// header above each kept diagnostic. Everything else is cut with one trailing marker.
pub struct EslintOutputPack;

impl FilterPack for EslintOutputPack {
    fn id(&self) -> &'static str {
        "rtk:eslint-output"
    }

    fn handles(&self) -> ContentClass {
        ContentClass::EslintOutput
    }

    fn description(&self) -> &'static str {
        "Shortens ESLint output; keeps the summary, the first 30 diagnostics, one per other rule, and their file headers"
    }

    fn estimated_reduction_pct(&self) -> u8 {
        70
    }

    fn apply(&self, text: &str) -> String {
        let lines: Vec<&str> = text.split_inclusive('\n').collect();
        let mut keep = vec![false; lines.len()];
        let mut header: Option<usize> = None;
        let mut diagnostics = 0_usize;
        let mut rules: HashSet<&str> = HashSet::new();
        for (index, line) in lines.iter().copied().enumerate() {
            if is_summary(line) {
                keep[index] = true;
                continue;
            }
            if !line.trim().is_empty() && !line.starts_with(char::is_whitespace) {
                header = Some(index);
            }
            if line.contains("error") || line.contains("warning") {
                let new_rule = rule_of(line).is_some_and(|rule| rules.insert(rule));
                if diagnostics < MAX_DIAGNOSTICS || new_rule {
                    diagnostics += 1;
                    keep[index] = true;
                    if let Some(at) = header {
                        keep[at] = true;
                    }
                }
            }
        }
        render(&lines, &keep, Gaps::Trailing)
    }
}

/// Shortens `npm audit` output to its first 40 and last 10 lines (the summary and the fix
/// command are at the end).
pub struct NpmAuditPack;

impl FilterPack for NpmAuditPack {
    fn id(&self) -> &'static str {
        "rtk:npm-audit"
    }

    fn handles(&self) -> ContentClass {
        ContentClass::NpmAudit
    }

    fn description(&self) -> &'static str {
        "Shortens npm audit output; keeps the first 40 and last 10 lines"
    }

    fn estimated_reduction_pct(&self) -> u8 {
        65
    }

    fn apply(&self, text: &str) -> String {
        head_tail(text, AUDIT_HEAD, AUDIT_TAIL, false)
    }
}
