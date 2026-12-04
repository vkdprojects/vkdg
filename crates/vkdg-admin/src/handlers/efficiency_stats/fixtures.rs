//! Rows built by hand for the statistics tests, in the JSON the history stores,
//! so the fixtures exercise the same wire the log and the console use.

use super::{summarize, EfficiencyStats};
use crate::handlers::requests::RequestRecord;
use serde_json::{json, Value};

/// A finished upstream row, with `extra` fields laid over it.
pub(super) fn row(extra: Value) -> RequestRecord {
    let mut base = json!({
        "request_id": "r",
        "model": "m",
        "api_type": "anthropic",
        "status": "completed",
        "started_at_ms": 1_000
    });
    if let (Some(base), Value::Object(extra)) = (base.as_object_mut(), extra) {
        base.extend(extra);
    }
    serde_json::from_value(base).expect("fixture row")
}

/// A finished row whose history entry carries the optimization `report`.
pub(super) fn with(report: Value) -> RequestRecord {
    let fields = std::iter::once(("optimization".to_owned(), report)).collect();
    row(Value::Object(fields))
}

/// Statistics over `rows` with a window of 100 and ten entries per ranked list.
pub(super) fn stats(rows: &[RequestRecord]) -> EfficiencyStats {
    summarize(rows, 100, false, 10)
}

/// A compression outcome as the history stores it, with `extra` fields laid
/// over it (`applied`, `by_class`, `duplicate_results`, ...). Without `applied`
/// it reads as a row written before shadow mode existed.
pub(super) fn outcome(bytes: (u64, u64), tokens: (u32, u32), extra: Value) -> Value {
    let mut base = json!({
        "strategy": "tool_result",
        "input_bytes_before": bytes.0,
        "input_bytes_after": bytes.1,
        "estimated_tokens_before": tokens.0,
        "estimated_tokens_after": tokens.1,
        "messages_before": 10,
        "messages_after": 10,
        "lossless": false,
        "elapsed_us": 300
    });
    if let (Some(base), Value::Object(extra)) = (base.as_object_mut(), extra) {
        base.extend(extra);
    }
    base
}
