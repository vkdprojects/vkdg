//! Request bodies the client sent encoded (`gzip`, `deflate`, `zstd`).
//!
//! Counted by the gateway from the request itself. An encoded body saves
//! bandwidth and transfer time; it changes no token count and no cost. A row
//! records an encoding only when the body arrived encoded, so a row without one
//! is a body that was not compressed (rows an older build wrote included).

use super::{clip, rate, top_labels, Labeled};
use crate::handlers::requests::RequestRecord;
use serde::Serialize;
use std::collections::HashMap;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RequestBodyStats {
    /// Finished requests in the window.
    pub requests: u64,
    /// Requests whose body arrived with a `Content-Encoding`.
    pub encoded: u64,
    /// `encoded / requests`; `null` for an empty window.
    pub encoded_share: Option<f64>,
    /// The encodings seen, most requests first. The list is bounded by the
    /// caller's limit; `encoded` is not.
    pub by_encoding: Vec<Labeled>,
    /// Encoded requests that carried both byte counts. The sizes and the ratio
    /// below cover these only.
    pub measured: u64,
    /// Body bytes as they crossed the wire.
    pub wire_bytes: u64,
    /// The same bodies after decoding.
    pub decoded_bytes: u64,
    /// `wire_bytes / decoded_bytes`: `0.25` means the bodies crossed the wire at a
    /// quarter of their decoded size. Not capped: above `1`, encoding made them
    /// larger. `null` when no decoded byte was measured.
    pub wire_ratio: Option<f64>,
}

/// `wire / decoded`, or `None` when no decoded byte was measured.
#[allow(clippy::cast_precision_loss)] // byte sums stay far below 2^52
fn ratio(wire: u64, decoded: u64) -> Option<f64> {
    if decoded == 0 {
        None
    } else {
        Some(wire as f64 / decoded as f64)
    }
}

/// Running totals of the request-body figures over the window's rows.
#[derive(Default)]
pub(super) struct BodiesAcc {
    requests: u64,
    encodings: HashMap<String, u64>,
    measured: u64,
    wire: u64,
    decoded: u64,
}

impl BodiesAcc {
    pub(super) fn add(&mut self, r: &RequestRecord) {
        self.requests += 1;
        let Some(report) = r.optimization.as_ref() else {
            return;
        };
        let Some(encoding) = report.request_encoding.as_deref() else {
            return;
        };
        *self.encodings.entry(clip(encoding)).or_insert(0) += 1;
        if let (Some(wire), Some(decoded)) =
            (report.request_wire_bytes, report.request_decoded_bytes)
        {
            self.measured += 1;
            self.wire = self.wire.saturating_add(wire);
            self.decoded = self.decoded.saturating_add(decoded);
        }
    }

    /// `limit` bounds the list of encodings, never the counts.
    pub(super) fn finish(self, limit: usize) -> RequestBodyStats {
        let encoded: u64 = self.encodings.values().sum();
        RequestBodyStats {
            requests: self.requests,
            encoded,
            encoded_share: rate(encoded, self.requests),
            by_encoding: top_labels(self.encodings, limit),
            measured: self.measured,
            wire_bytes: self.wire,
            decoded_bytes: self.decoded,
            wire_ratio: ratio(self.wire, self.decoded),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handlers::efficiency_stats::fixtures::{row, stats, with};
    use crate::handlers::efficiency_stats::summarize;
    use serde_json::json;

    fn encoded(encoding: &str, wire: u64, decoded: u64) -> RequestRecord {
        with(json!({
            "request_encoding": encoding,
            "request_wire_bytes": wire,
            "request_decoded_bytes": decoded
        }))
    }

    // Plausible wrong impl refuted: plain requests counted as encoded, a request
    // that recorded an encoding but no sizes counted in the sizes, the ratio
    // inverted (decoded over wire) or taken over anything but the encoded bodies,
    // and one encoding's requests folded into another's.
    #[test]
    fn only_encoded_requests_are_counted_and_sized() {
        let rows = [
            row(json!({})),
            with(json!({"cache": "miss"})),
            encoded("gzip", 1_000, 4_000),
            encoded("gzip", 500, 1_000),
            encoded("zstd", 200, 3_000),
            with(json!({"request_encoding": "gzip"})),
        ];

        let b = stats(&rows).request_bodies;
        assert_eq!((b.requests, b.encoded), (6, 4));
        assert_eq!(b.encoded_share, Some(4.0 / 6.0));
        assert_eq!(
            b.by_encoding,
            [
                Labeled {
                    label: "gzip".into(),
                    requests: 3
                },
                Labeled {
                    label: "zstd".into(),
                    requests: 1
                }
            ]
        );
        assert_eq!(b.measured, 3, "the gzip request with no sizes is not sized");
        assert_eq!((b.wire_bytes, b.decoded_bytes), (1_700, 8_000));
        assert_eq!(b.wire_ratio, Some(1_700.0 / 8_000.0));
    }

    // Plausible wrong impl refuted: a ratio of 0 (or NaN) for a window in which
    // nothing was compressed, which would read as bodies shrunk to nothing, and
    // an empty window reporting a measured share.
    #[test]
    fn a_window_without_encoded_bodies_reports_none_not_a_ratio() {
        let b = stats(&[row(json!({})), with(json!({"cache": "hit"}))]).request_bodies;
        assert_eq!((b.requests, b.encoded, b.measured), (2, 0, 0));
        assert_eq!(b.encoded_share, Some(0.0), "two requests, none encoded");
        assert_eq!(b.by_encoding, Vec::<Labeled>::new());
        assert_eq!((b.wire_bytes, b.decoded_bytes), (0, 0));
        assert_eq!(b.wire_ratio, None);

        let empty = stats(&[]).request_bodies;
        assert_eq!((empty.requests, empty.encoded_share), (0, None));
    }

    // Plausible wrong impl refuted: a ratio capped at 1, which would hide that
    // encoding made a tiny body larger, and an encoded count taken from the
    // bounded list instead of every request.
    #[test]
    fn the_ratio_may_exceed_one_and_the_limit_bounds_only_the_list() {
        let grew = stats(&[encoded("gzip", 150, 100)]).request_bodies;
        assert_eq!(grew.wire_ratio, Some(1.5));

        let rows = [
            encoded("gzip", 10, 100),
            encoded("gzip", 10, 100),
            encoded("zstd", 10, 100),
        ];
        let b = summarize(&rows, 100, false, 1).request_bodies;
        assert_eq!(b.by_encoding.len(), 1);
        assert_eq!(b.by_encoding[0].label, "gzip");
        assert_eq!(b.encoded, 3, "the limit bounds the list, not the count");
    }
}
