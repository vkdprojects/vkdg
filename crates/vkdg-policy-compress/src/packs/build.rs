//! Build and install log filter pack.
//!
//! Handles the output of `cargo build`, `npm install`, `pip install`, `go build` and the like:
//! hundreds of progress lines around a few lines that matter. Drops the progress lines and keeps
//! every other line, so warnings, errors, summaries and the first and last lines stay verbatim.
//! Each run of dropped lines is annotated with the bytes removed.

use crate::class::ContentClass;
use crate::mark::{collapse_repeats, render, Gaps, REPEAT_RUN};
use crate::noise::is_build_noise;
use crate::FilterPack;

/// Lines kept at the start of the output whatever they are (the command, the first fetches).
const HEAD: usize = 8;
/// Lines kept at the end (`Finished`, the installer's summary, the final error).
const TAIL: usize = 15;

/// Drops build and install progress lines from the middle of a log.
///
/// A line is progress when it is a cargo status line, a package fetched or unpacked, or a
/// progress bar (see `is_build_noise`). Everything else is kept, as are the first 8 and the last
/// 15 lines whatever they are.
pub struct BuildLogPack;

impl FilterPack for BuildLogPack {
    fn id(&self) -> &'static str {
        "rtk:build-log"
    }

    fn handles(&self) -> ContentClass {
        ContentClass::BuildLog
    }

    fn description(&self) -> &'static str {
        "Drops build and install progress lines; warnings, errors and summaries stay verbatim"
    }

    fn estimated_reduction_pct(&self) -> u8 {
        70
    }

    fn apply(&self, text: &str) -> String {
        let lines: Vec<&str> = text.split_inclusive('\n').collect();
        let total = lines.len();
        let mut keep: Vec<bool> = lines
            .iter()
            .enumerate()
            .map(|(index, line)| index < HEAD || index + TAIL >= total || !is_build_noise(line))
            .collect();
        collapse_repeats(&lines, &mut keep, REPEAT_RUN, HEAD, TAIL);
        render(&lines, &keep, Gaps::InPlace)
    }
}
