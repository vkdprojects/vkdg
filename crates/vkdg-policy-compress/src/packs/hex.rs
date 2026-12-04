//! Hex dump filter pack.
//!
//! Handles `xxd` / `hexdump` output. Keeps the first 8 rows (magic bytes and header region) and
//! annotates how many bytes of the rest were removed.

use crate::class::ContentClass;
use crate::mark::head_tail;
use crate::FilterPack;

const ROWS: usize = 8;

/// Shortens hex dump output to its first 8 rows.
pub struct HexDumpPack;

impl FilterPack for HexDumpPack {
    fn id(&self) -> &'static str {
        "rtk:hex-dump"
    }

    fn handles(&self) -> ContentClass {
        ContentClass::HexDump
    }

    fn description(&self) -> &'static str {
        "Shortens hex dumps; keeps the first 8 rows only"
    }

    fn estimated_reduction_pct(&self) -> u8 {
        88
    }

    fn apply(&self, text: &str) -> String {
        head_tail(text, ROWS, 0, 0)
    }
}
