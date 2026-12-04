//! Command output filter pack.
//!
//! Handles shell/CLI transcripts that start with a `$` prompt line. A long output keeps its first
//! and last lines and every line in between that looks like a failure; every omitted run is
//! annotated with the bytes removed. How much that saves depends entirely on the output.

use crate::class::ContentClass;
use crate::mark::head_tail;
use crate::FilterPack;

const HEAD: usize = 25;
const TAIL: usize = 25;

/// Shortens long shell/CLI output.
///
/// Outputs of at most 50 lines are untouched. Longer ones keep the first 25 and last 25 lines and
/// every failure-looking line (`error`, `fail`, `panic`, ...) from the middle, however many there
/// are; only a failure line repeated six or more times in a row is kept once.
pub struct CommandOutputPack;

impl FilterPack for CommandOutputPack {
    fn id(&self) -> &'static str {
        "rtk:command-output"
    }

    fn handles(&self) -> ContentClass {
        ContentClass::CommandOutput
    }

    fn description(&self) -> &'static str {
        "Shortens long command output; keeps first/last 25 lines and every failure-looking line"
    }

    fn estimated_reduction_pct(&self) -> u8 {
        45
    }

    fn apply(&self, text: &str) -> String {
        head_tail(text, HEAD, TAIL, true)
    }
}
