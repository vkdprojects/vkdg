//! JSON output filter pack.
//!
//! Removes the whitespace between JSON tokens and nothing else. Keys keep their order, numbers
//! and strings keep their exact text (no parse-and-reserialise round trip), so the output means
//! exactly what the input meant. RTK does not apply this pack unless JSON minification is
//! switched on explicitly; JSON is protected content.

use serde::de::IgnoredAny;

use crate::class::ContentClass;
use crate::FilterPack;

/// Strips the insignificant whitespace (space, tab, line breaks outside strings) of a JSON
/// document. `None` when `text` is not a single valid JSON value.
pub fn minify(text: &str) -> Option<String> {
    serde_json::from_str::<IgnoredAny>(text).ok()?;
    let mut out = String::with_capacity(text.len());
    let mut in_string = false;
    let mut escaped = false;
    for ch in text.chars() {
        if in_string {
            out.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
        } else if ch == '"' {
            in_string = true;
            out.push(ch);
        } else if !matches!(ch, ' ' | '\t' | '\n' | '\r') {
            out.push(ch);
        }
    }
    Some(out)
}

/// Compacts pretty-printed JSON by removing whitespace between tokens.
///
/// Invalid JSON is returned trimmed but otherwise unchanged.
pub struct JsonOutputPack;

impl FilterPack for JsonOutputPack {
    fn id(&self) -> &'static str {
        "rtk:json-output"
    }

    fn handles(&self) -> ContentClass {
        ContentClass::JsonOutput
    }

    fn description(&self) -> &'static str {
        "Removes whitespace between JSON tokens; keys, numbers and strings are untouched"
    }

    fn estimated_reduction_pct(&self) -> u8 {
        40
    }

    fn apply(&self, text: &str) -> String {
        minify(text).unwrap_or_else(|| text.trim().to_owned())
    }
}
