//! File list filter pack.
//!
//! Handles outputs that are purely file/directory paths (one per line). Keeps the first 30
//! entries and annotates how many bytes of the rest were removed.

use crate::class::ContentClass;
use crate::mark::head_tail;
use crate::FilterPack;

const KEEP: usize = 30;

/// Shortens file/directory listing output to its first 30 paths.
pub struct FileListPack;

impl FilterPack for FileListPack {
    fn id(&self) -> &'static str {
        "rtk:file-list"
    }

    fn handles(&self) -> ContentClass {
        ContentClass::FileList
    }

    fn description(&self) -> &'static str {
        "Shortens file listings; keeps the first 30 paths"
    }

    fn estimated_reduction_pct(&self) -> u8 {
        65
    }

    fn apply(&self, text: &str) -> String {
        head_tail(text, KEEP, 0, 0)
    }
}
