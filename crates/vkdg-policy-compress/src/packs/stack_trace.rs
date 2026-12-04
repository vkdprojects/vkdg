//! Stack trace filter pack.
//!
//! Handles JVM (`\tat ...`), Node (`    at ...`) and Python (`File "..."`) stack traces. The error
//! header, every cause line and the first and last frames of each run of frames stay; the frames
//! in between are cut and annotated with the bytes removed.

use crate::class::{is_frame, ContentClass};
use crate::mark::{render, Gaps};
use crate::FilterPack;

const HEAD: usize = 5;
const TAIL: usize = 2;

/// Compresses stack trace output.
///
/// Within each run of consecutive frames only the first 5 and the last 2 stay. A Python frame
/// travels with the source lines printed under it.
pub struct StackTracePack;

/// Python prints the source line under a `File` frame, indented deeper than the frame itself.
fn is_frame_detail(line: &str) -> bool {
    line.starts_with("    ") && !is_frame(line)
}

/// Flags every frame of `run` except the first `HEAD` and the last `TAIL` for removal.
fn cut_run(run: &mut Vec<(usize, usize)>, keep: &mut [bool]) {
    if run.len() > HEAD + TAIL {
        for &(from, to) in &run[HEAD..run.len() - TAIL] {
            keep[from..to].fill(false);
        }
    }
    run.clear();
}

impl FilterPack for StackTracePack {
    fn id(&self) -> &'static str {
        "rtk:stack-trace"
    }

    fn handles(&self) -> ContentClass {
        ContentClass::StackTrace
    }

    fn description(&self) -> &'static str {
        "Shortens stack traces; keeps the header, cause lines and the first/last frames of each run"
    }

    fn estimated_reduction_pct(&self) -> u8 {
        70
    }

    fn apply(&self, text: &str) -> String {
        let lines: Vec<&str> = text.split_inclusive('\n').collect();
        let mut keep = vec![true; lines.len()];
        // Line ranges of the frames in the current run.
        let mut run: Vec<(usize, usize)> = Vec::new();
        let mut index = 0;
        while index < lines.len() {
            if is_frame(lines[index]) {
                let from = index;
                index += 1;
                while index < lines.len() && is_frame_detail(lines[index]) {
                    index += 1;
                }
                run.push((from, index));
            } else {
                cut_run(&mut run, &mut keep);
                index += 1;
            }
        }
        cut_run(&mut run, &mut keep);
        render(&lines, &keep, Gaps::InPlace)
    }
}
