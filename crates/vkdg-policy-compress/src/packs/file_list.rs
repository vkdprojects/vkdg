//! File list filter pack.
//!
//! Handles outputs that are purely file/directory paths (one per line), `find` and `tree`. Keeps
//! the first 30 entries and the last 10 (the summary line of `tree` is at the end), plus any line
//! that is not a path and looks like a failure (`find: ... Permission denied`), and annotates how
//! many bytes of the rest were removed.

use crate::class::{is_listed_path, ContentClass};
use crate::mark::{is_signal, render, Gaps};
use crate::FilterPack;

const HEAD: usize = 30;
const TAIL: usize = 10;

/// Shortens file/directory listing output to its first 30 and last 10 entries.
///
/// A path stays or goes by its place alone, even when its name says `error` or `fail`
/// (`./src/error.rs`): it is a name, not a failure. A line that is not a path and reads like a
/// failure stays wherever it is.
pub struct FileListPack;

impl FilterPack for FileListPack {
    fn id(&self) -> &'static str {
        "rtk:file-list"
    }

    fn handles(&self) -> ContentClass {
        ContentClass::FileList
    }

    fn description(&self) -> &'static str {
        "Shortens file listings; keeps the first 30 and the last 10 paths and any failure message"
    }

    fn estimated_reduction_pct(&self) -> u8 {
        65
    }

    fn apply(&self, text: &str) -> String {
        let lines: Vec<&str> = text.split_inclusive('\n').collect();
        let total = lines.len();
        if total <= HEAD + TAIL {
            return text.to_owned();
        }
        let keep: Vec<bool> = lines
            .iter()
            .copied()
            .enumerate()
            .map(|(index, line)| {
                index < HEAD || index + TAIL >= total || (!is_listed_path(line) && is_signal(line))
            })
            .collect();
        render(&lines, &keep, Gaps::InPlace)
    }
}
