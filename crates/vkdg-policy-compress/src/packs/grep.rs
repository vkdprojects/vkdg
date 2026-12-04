//! Search output filter pack.
//!
//! Handles `grep -rn` and `rg -n` output, `path:line:text`. A long result keeps the start and the
//! end and, in between, the first few hits of each file, so every file that matched still shows
//! up. Lines that are not hits (grep's own `Permission denied` messages) are kept when they look
//! like failures. Every omitted run is annotated with the bytes removed.

use std::collections::HashMap;

use crate::class::{grep_path, ContentClass};
use crate::mark::{is_signal, render, Gaps};
use crate::FilterPack;

const HEAD: usize = 25;
const TAIL: usize = 10;
/// Hits of one file kept (the head and tail windows count too).
const PER_FILE: usize = 3;
/// Hits kept in between the windows, over all files.
const MAX_MIDDLE: usize = 40;

/// Shortens recursive search output.
///
/// Outputs of at most 35 lines are untouched. Longer ones keep the first 25 and the last 10 lines
/// and, in between, at most 3 hits per file up to 40 lines altogether. A hit is a hit even when
/// its text says `error`: it is the answer to the search, not a failure of the search.
pub struct GrepOutputPack;

impl FilterPack for GrepOutputPack {
    fn id(&self) -> &'static str {
        "rtk:grep-output"
    }

    fn handles(&self) -> ContentClass {
        ContentClass::GrepOutput
    }

    fn description(&self) -> &'static str {
        "Shortens search output; keeps the first 25 and last 10 lines and 3 hits per file in between"
    }

    fn estimated_reduction_pct(&self) -> u8 {
        75
    }

    fn apply(&self, text: &str) -> String {
        let lines: Vec<&str> = text.split_inclusive('\n').collect();
        let total = lines.len();
        if total <= HEAD + TAIL {
            return text.to_owned();
        }
        let mut hits_per_file: HashMap<&str, usize> = HashMap::new();
        let mut middle_kept = 0_usize;
        let keep: Vec<bool> = lines
            .iter()
            .copied()
            .enumerate()
            .map(|(index, line)| {
                let hits_so_far = grep_path(line).map(|path| {
                    let hits = hits_per_file.entry(path).or_insert(0);
                    *hits += 1;
                    *hits
                });
                if index < HEAD || index + TAIL >= total {
                    return true;
                }
                match hits_so_far {
                    Some(hits) if hits <= PER_FILE && middle_kept < MAX_MIDDLE => {
                        middle_kept += 1;
                        true
                    }
                    Some(_) => false,
                    None => is_signal(line),
                }
            })
            .collect();
        render(&lines, &keep, Gaps::InPlace)
    }
}
