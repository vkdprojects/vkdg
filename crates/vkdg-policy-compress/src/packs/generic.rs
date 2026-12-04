//! Generic content filter pack.
//!
//! Fallback for content that does not match any specific class. It shortens one thing only: a run
//! of ten or more identical lines in a row (a retry loop, a heartbeat) keeps its first line, and
//! the first and last three lines of the text always stay. Everything else is preserved. Terminal
//! noise and very long lines are handled for every class before a pack runs.

use crate::class::ContentClass;
use crate::mark::{collapse_repeats, render, Gaps};
use crate::FilterPack;

/// Shorter runs of identical lines are left alone: text can repeat a line a few times.
const MIN_RUN: usize = 10;
/// Lines kept at each end of the text whatever they say.
const WINDOW: usize = 3;

/// Filter for unclassified content.
///
/// Collapses runs of at least ten identical non-blank lines to their first line, annotated with
/// the bytes removed. Never touches anything else.
pub struct GenericPack;

impl FilterPack for GenericPack {
    fn id(&self) -> &'static str {
        "rtk:generic"
    }

    fn handles(&self) -> ContentClass {
        ContentClass::Generic
    }

    fn description(&self) -> &'static str {
        "Fallback filter; collapses runs of ten or more identical lines and nothing else"
    }

    fn estimated_reduction_pct(&self) -> u8 {
        3
    }

    fn apply(&self, text: &str) -> String {
        let lines: Vec<&str> = text.split_inclusive('\n').collect();
        let mut keep = vec![true; lines.len()];
        collapse_repeats(&lines, &mut keep, MIN_RUN, WINDOW, WINDOW);
        render(&lines, &keep, Gaps::InPlace)
    }
}
