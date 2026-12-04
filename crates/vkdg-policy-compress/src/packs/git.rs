//! Git output filter packs.
//!
//! Two packs cover the two most common git output classes:
//! - `GitStatusPack` — `git status` verbose output.
//! - `GitLogPack`    — `git log --oneline` output.
//!
//! Both keep what an agent needs (branch, section headers, the first entries) and annotate the
//! bytes they cut.

use crate::class::ContentClass;
use crate::mark::{head_tail, render, Gaps};
use crate::FilterPack;

const MAX_ENTRIES: usize = 10;
const MAX_COMMITS: usize = 20;

/// A changed-file line of `git status`: tab-indented, or `modified:`/`new file:`/... .
fn is_entry(line: &str) -> bool {
    let trimmed = line.trim_start();
    line.starts_with('\t')
        || [
            "modified:",
            "new file:",
            "deleted:",
            "renamed:",
            "typechange:",
        ]
        .iter()
        .any(|prefix| trimmed.starts_with(prefix))
}

/// Shortens `git status` output.
///
/// Every line that is not a file entry stays. Each run of file entries (one per status section)
/// keeps its first 10 lines; the rest is cut and annotated.
pub struct GitStatusPack;

impl FilterPack for GitStatusPack {
    fn id(&self) -> &'static str {
        "rtk:git-status"
    }

    fn handles(&self) -> ContentClass {
        ContentClass::GitStatus
    }

    fn description(&self) -> &'static str {
        "Shortens git status; keeps branch, headers and the first 10 entries of each section"
    }

    fn estimated_reduction_pct(&self) -> u8 {
        50
    }

    fn apply(&self, text: &str) -> String {
        let lines: Vec<&str> = text.split_inclusive('\n').collect();
        let mut entries_in_run = 0_usize;
        let keep: Vec<bool> = lines
            .iter()
            .map(|line| {
                if is_entry(line) {
                    entries_in_run += 1;
                    entries_in_run <= MAX_ENTRIES
                } else {
                    entries_in_run = 0;
                    true
                }
            })
            .collect();
        render(&lines, &keep, Gaps::InPlace)
    }
}

/// Shortens `git log --oneline` output to its first 20 commits.
pub struct GitLogPack;

impl FilterPack for GitLogPack {
    fn id(&self) -> &'static str {
        "rtk:git-log"
    }

    fn handles(&self) -> ContentClass {
        ContentClass::GitLog
    }

    fn description(&self) -> &'static str {
        "Shortens git log; keeps the first 20 commits"
    }

    fn estimated_reduction_pct(&self) -> u8 {
        65
    }

    fn apply(&self, text: &str) -> String {
        head_tail(text, MAX_COMMITS, 0, 0)
    }
}
