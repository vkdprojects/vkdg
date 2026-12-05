//! The one place a request body is read.
//!
//! [`read_body`] caps the bytes on the wire, undoes a `Content-Encoding` (`gzip`, `x-gzip`,
//! `deflate`, `zstd`), caps the decoded bytes at the same limit, and reports how the body
//! arrived. Every ingress reads through it, so no handler sees an encoded body or a stale
//! `Content-Encoding` header.
//!
//! This saves upload bandwidth and latency; a provider bills tokens, so a compressed request
//! costs what the same plain request costs. The gateway does not compress what it sends to
//! providers (compressed request bodies are not a documented provider feature) or the SSE
//! responses it streams back (that adds latency, and the proxy in front keeps gzip off).

use std::io::{self, Read};

use axum::body::Body;
use bytes::Bytes;
use flate2::bufread::{MultiGzDecoder, ZlibDecoder};
use http::{header, HeaderMap, HeaderValue};
use vkdg_core::efficiency::OptimizationReport;
use vkdg_core::VkdgError;
use zstd::stream::read::Decoder as ZstdDecoder;

/// Wire size and decoded size, in bytes, up to which a body is decoded on the async worker.
/// Past either, the work moves to the blocking pool, so a multi-megabyte inflate never holds a
/// worker.
const INLINE_BYTES: usize = 64 * 1024;

/// Decoder output read per call. The scratch buffer is a stack array, so it stays small.
const DRAIN_CHUNK: usize = 8 * 1024;

/// Largest zstd window a body may declare, as a power of two: 2^23 = 8 MiB, the limit RFC 9659
/// sets for `Content-Encoding: zstd`. The decoder allocates what the frame header declares, so
/// without it a few bytes could ask for 128 MiB.
const ZSTD_WINDOW_LOG_MAX: u32 = 23;

/// A `Content-Encoding` the gateway can undo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Coding {
    Gzip,
    /// zlib framing, which is what RFC 9110 means by `deflate`. A bare deflate stream is refused.
    Deflate,
    Zstd,
}

impl Coding {
    /// The name recorded in the request report.
    const fn name(self) -> &'static str {
        match self {
            Self::Gzip => "gzip",
            Self::Deflate => "deflate",
            Self::Zstd => "zstd",
        }
    }

    /// Why a stream of this coding was refused. Nothing from the body is in it.
    const fn corrupt_message(self) -> &'static str {
        match self {
            Self::Gzip => "request body is truncated or not valid gzip data",
            Self::Deflate => {
                "request body is truncated or not valid zlib data (deflate means zlib framing)"
            }
            Self::Zstd => {
                "request body is truncated, not valid zstd data, or declares a window over 8 MiB"
            }
        }
    }
}

/// Every `Content-Encoding` token accepted, in the order the 415 lists them. `None` is identity.
const ACCEPTED: [(&str, Option<Coding>); 5] = [
    ("gzip", Some(Coding::Gzip)),
    ("x-gzip", Some(Coding::Gzip)),
    ("deflate", Some(Coding::Deflate)),
    ("zstd", Some(Coding::Zstd)),
    ("identity", None),
];

/// A request body as a handler sees it: decoded, with how it crossed the wire.
pub struct RequestBody {
    /// What the client meant to send. Never encoded.
    pub bytes: Bytes,
    /// Set only when the body arrived with a `Content-Encoding`.
    pub wire: Option<WireEncoding>,
}

impl std::fmt::Debug for RequestBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The payload is a prompt: print its size, never its bytes.
        f.debug_struct("RequestBody")
            .field("len", &self.bytes.len())
            .field("wire", &self.wire)
            .finish_non_exhaustive()
    }
}

/// How an encoded body crossed the wire. The gateway counts both sizes itself, from the bytes it
/// read and the bytes it decoded; neither comes from a client header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WireEncoding {
    /// The coding, normalized: `gzip` (also for `x-gzip`), `deflate` or `zstd`.
    pub coding: &'static str,
    /// Bytes read from the connection.
    pub wire_bytes: u64,
    /// Bytes after decoding.
    pub decoded_bytes: u64,
}

impl RequestBody {
    /// Record how this body arrived on `report`. An identity body leaves the report as it was,
    /// so a report shows an encoding only when one was used.
    pub fn record_into(&self, report: &mut OptimizationReport) {
        if let Some(wire) = &self.wire {
            report.request_encoding = Some(wire.coding.to_owned());
            report.request_wire_bytes = Some(wire.wire_bytes);
            report.request_decoded_bytes = Some(wire.decoded_bytes);
        }
    }
}

/// Read a request body, capped at `limit` bytes on the wire and again after decoding.
///
/// A `Content-Encoding` of `gzip`, `x-gzip`, `deflate` (zlib framing) or `zstd`, in any case, is
/// decoded; `identity` or no header leaves the body as it came. Any other coding, and any list
/// of codings, is [`VkdgError::UnsupportedContentEncoding`] (415), decided from the headers
/// before the body is read. On success `headers` describe the bytes returned: `Content-Encoding`
/// is gone and a `Content-Length` the client sent now holds the decoded length.
///
/// Over the cap, on the wire or decoded, is [`VkdgError::BodyTooLarge`] (413), so a client can
/// tell "too big" from "malformed". A truncated or corrupt stream is `ConfigInvalid` (400) with
/// a message that names the coding and nothing from the body; so is any other read failure.
///
/// Decoding stops at the first byte past the cap and never holds more than `limit` bytes, so a
/// few kilobytes that expand without bound cost the cap at most. Bodies that are small both ways
/// decode in place; anything bigger decodes on the blocking pool.
pub async fn read_body(
    headers: &mut HeaderMap,
    body: Body,
    limit: u64,
) -> Result<RequestBody, VkdgError> {
    use http_body_util::BodyExt;

    // An encoding we cannot undo is refused before a byte of the body is read.
    let coding = declared_coding(headers)?;
    let cap = usize::try_from(limit).unwrap_or(usize::MAX);
    let wire = match http_body_util::Limited::new(body, cap).collect().await {
        Ok(collected) => collected.to_bytes(),
        Err(e) if e.is::<http_body_util::LengthLimitError>() => {
            return Err(VkdgError::BodyTooLarge { limit_bytes: limit });
        }
        Err(e) => {
            return Err(VkdgError::ConfigInvalid {
                field: "body".into(),
                message: format!("unreadable body: {e}"),
            });
        }
    };
    // Whatever follows, the headers must not say the body is still encoded.
    headers.remove(header::CONTENT_ENCODING);
    let Some(coding) = coding else {
        return Ok(RequestBody {
            bytes: wire,
            wire: None,
        });
    };

    let wire_bytes = u64::try_from(wire.len()).unwrap_or(u64::MAX);
    let decoded = decode(coding, wire, limit).await?;
    let decoded_bytes = u64::try_from(decoded.len()).unwrap_or(u64::MAX);
    if let Some(length) = headers.get_mut(header::CONTENT_LENGTH) {
        *length = HeaderValue::from(decoded_bytes);
    }
    Ok(RequestBody {
        bytes: Bytes::from(decoded),
        wire: Some(WireEncoding {
            coding: coding.name(),
            wire_bytes,
            decoded_bytes,
        }),
    })
}

/// The coding the request declares: `None` for no `Content-Encoding`, or `identity`.
///
/// Every header line and every comma-separated element counts, so `gzip, zstd` and two `gzip`
/// lines are stacked codings, which are refused. Empty elements are ignored (RFC 9110 list
/// syntax). The refusal never echoes the client's value.
fn declared_coding(headers: &HeaderMap) -> Result<Option<Coding>, VkdgError> {
    let mut tokens = headers
        .get_all(header::CONTENT_ENCODING)
        .iter()
        // A value that is not text cannot name a coding; "?" stands in and matches none.
        .flat_map(|value| value.to_str().unwrap_or("?").split(','))
        .map(str::trim)
        .filter(|token| !token.is_empty());
    let Some(token) = tokens.next() else {
        return Ok(None);
    };
    let alone = tokens.next().is_none();
    let accepted = ACCEPTED
        .iter()
        .find(|(name, _)| token.eq_ignore_ascii_case(name));
    match accepted {
        Some((_, coding)) if alone => Ok(*coding),
        _ => Err(unsupported_encoding()),
    }
}

fn unsupported_encoding() -> VkdgError {
    let names: Vec<&str> = ACCEPTED.iter().map(|(name, _)| *name).collect();
    VkdgError::UnsupportedContentEncoding {
        supported: names.join(", "),
    }
}

/// Why a stream did not decode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Failure {
    /// The output would pass the cap.
    TooLarge,
    /// Truncated, malformed, or followed by bytes that are not part of the stream.
    Corrupt,
}

impl Failure {
    fn into_error(self, coding: Coding, limit: u64) -> VkdgError {
        match self {
            Self::TooLarge => VkdgError::BodyTooLarge { limit_bytes: limit },
            Self::Corrupt => VkdgError::ConfigInvalid {
                field: "body".into(),
                message: coding.corrupt_message().into(),
            },
        }
    }
}

/// Decode `wire` into at most `limit` bytes, off the async worker unless the work is small.
async fn decode(coding: Coding, wire: Bytes, limit: u64) -> Result<Vec<u8>, VkdgError> {
    let cap = usize::try_from(limit).unwrap_or(usize::MAX);
    if wire.len() <= INLINE_BYTES {
        // The wire size alone cannot predict the work (1 KB of zeros inflates to 1 MB), so a
        // small body decodes in place only while its output stays small too.
        let attempt = inflate(coding, &wire, cap.min(INLINE_BYTES));
        // Running out of the in-place budget, while the real cap is larger, is the only
        // outcome that is not final.
        let out_of_room = cap > INLINE_BYTES && matches!(attempt, Err(Failure::TooLarge));
        if !out_of_room {
            return attempt.map_err(|failure| failure.into_error(coding, limit));
        }
    }
    tokio::task::spawn_blocking(move || inflate(coding, &wire, cap))
        .await
        .map_err(|_| VkdgError::Internal("request body decoder did not finish".into()))?
        .map_err(|failure| failure.into_error(coding, limit))
}

/// Decode one complete `coding` stream, holding at most `cap` bytes of output.
fn inflate(coding: Coding, wire: &[u8], cap: usize) -> Result<Vec<u8>, Failure> {
    // Typical JSON shrinks 4:1 or better. A body that lies about that costs this much memory,
    // never the cap.
    let hint = wire.len().saturating_mul(4);
    match coding {
        // Concatenated members are one gzip stream (RFC 1952); bytes that are not another
        // member are an error.
        Coding::Gzip => drain(&mut MultiGzDecoder::new(wire), cap, hint),
        Coding::Deflate => {
            let mut decoder = ZlibDecoder::new(wire);
            let inflated = drain(&mut decoder, cap, hint)?;
            // The decoder stops at the end of the first stream and leaves the rest unread.
            if decoder.get_ref().is_empty() {
                Ok(inflated)
            } else {
                Err(Failure::Corrupt)
            }
        }
        Coding::Zstd => {
            let mut decoder = ZstdDecoder::with_buffer(wire).map_err(|_| Failure::Corrupt)?;
            decoder
                .window_log_max(ZSTD_WINDOW_LOG_MAX)
                .map_err(|_| Failure::Corrupt)?;
            // Concatenated frames decode as one body; trailing bytes that are not a frame error.
            drain(&mut decoder, cap, hint)
        }
    }
}

/// Read `source` to its end, holding at most `cap` bytes of output.
///
/// Stops at the first read that would pass the cap, so a bomb is abandoned after at most
/// `cap + DRAIN_CHUNK` bytes of decoding. `hint` only sizes the first allocation: the buffer
/// grows with the output actually produced, and never past `cap` (a plain `Vec` would double
/// beyond it).
fn drain(source: &mut impl Read, cap: usize, hint: usize) -> Result<Vec<u8>, Failure> {
    let mut out = Vec::with_capacity(hint.min(cap));
    let mut chunk = [0_u8; DRAIN_CHUNK];
    loop {
        let read = match source.read(&mut chunk) {
            Ok(0) => {
                // The buffer was sized from a guess, and a body lives as long as its request.
                out.shrink_to_fit();
                return Ok(out);
            }
            Ok(read) => read,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return Err(Failure::Corrupt),
        };
        // `out` never holds more than `cap`, so this cannot underflow.
        if read > cap - out.len() {
            return Err(Failure::TooLarge);
        }
        if read > out.capacity() - out.len() {
            let doubled = out.capacity().saturating_mul(2);
            let target = doubled.max(out.len() + read).min(cap);
            out.reserve_exact(target - out.len());
        }
        out.extend_from_slice(&chunk[..read]);
    }
}

#[cfg(test)]
mod tests;
