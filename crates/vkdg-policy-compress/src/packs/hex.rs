//! Hex dump filter pack.
//!
//! Handles `xxd` / `hexdump` output. Keeps the first 8 rows (magic bytes and header region) and
//! the last 2 (the final offset says how long the dump is) and annotates how many bytes of the
//! middle were removed.

use crate::class::ContentClass;
use crate::mark::head_tail;
use crate::FilterPack;

const HEAD_ROWS: usize = 8;
const TAIL_ROWS: usize = 2;

/// Shortens hex dump output to its first 8 and last 2 rows.
pub struct HexDumpPack;

impl FilterPack for HexDumpPack {
    fn id(&self) -> &'static str {
        "rtk:hex-dump"
    }

    fn handles(&self) -> ContentClass {
        ContentClass::HexDump
    }

    fn description(&self) -> &'static str {
        "Shortens hex dumps; keeps the first 8 and the last 2 rows"
    }

    fn estimated_reduction_pct(&self) -> u8 {
        88
    }

    fn apply(&self, text: &str) -> String {
        head_tail(text, HEAD_ROWS, TAIL_ROWS, false)
    }
}
