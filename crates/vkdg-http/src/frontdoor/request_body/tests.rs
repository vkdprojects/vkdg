//! Request-body decoding: the supported codings, the refusals, and the two caps.
//!
//! Expected bytes come from the plain input, never from calling the decoder; the zstd window
//! fixtures are built by hand from RFC 8878.

use std::io::Write as _;

use flate2::write::{DeflateEncoder, GzEncoder, ZlibEncoder};
use flate2::Compression;
use http::HeaderName;

use super::*;

/// A limit no test body comes near.
const ROOMY: u64 = 64 * 1024 * 1024;

const CODINGS: [&str; 3] = ["gzip", "deflate", "zstd"];

fn gzip(data: &[u8]) -> Vec<u8> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(data).unwrap();
    encoder.finish().unwrap()
}

fn zlib(data: &[u8]) -> Vec<u8> {
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(data).unwrap();
    encoder.finish().unwrap()
}

fn raw_deflate(data: &[u8]) -> Vec<u8> {
    let mut encoder = DeflateEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(data).unwrap();
    encoder.finish().unwrap()
}

fn zstd_frame(data: &[u8]) -> Vec<u8> {
    zstd::stream::encode_all(data, 3).unwrap()
}

/// `data` in the coding the `Content-Encoding` token `coding` names.
fn encode(coding: &str, data: &[u8]) -> Vec<u8> {
    match coding {
        "gzip" => gzip(data),
        "deflate" => zlib(data),
        "zstd" => zstd_frame(data),
        other => panic!("no encoder for {other}"),
    }
}

/// A zstd frame holding `payload` as one raw block and declaring a window of `2^log` bytes.
fn zstd_frame_declaring_window(log: u32, payload: &[u8]) -> Vec<u8> {
    // Frame header descriptor 0: no checksum, no dictionary, no content size, so the window
    // descriptor follows (exponent in the top five bits, mantissa 0).
    let window = u8::try_from((log - 10) << 3).unwrap();
    // Block header: size in the top 21 bits, type 0 (raw), last-block bit set.
    let block = (u32::try_from(payload.len()).unwrap() << 3) | 1;
    let mut frame = vec![0x28, 0xB5, 0x2F, 0xFD, 0x00, window];
    frame.extend_from_slice(&block.to_le_bytes()[..3]);
    frame.extend_from_slice(payload);
    frame
}

/// A conversation-shaped JSON body: repetitive, like the history a client resends.
fn json_body(turns: usize) -> Vec<u8> {
    use std::fmt::Write as _;
    let mut json = String::from(r#"{"model":"claude-sonnet-4-5","max_tokens":64,"messages":["#);
    for turn in 0..turns {
        if turn > 0 {
            json.push(',');
        }
        write!(
            json,
            r#"{{"role":"user","content":"turn {turn}: read src/main.rs"}}"#
        )
        .unwrap();
    }
    json.push_str("]}");
    json.into_bytes()
}

/// Pseudo-random bytes: they do not compress, so the wire form is as big as the body.
fn noise(len: usize) -> Vec<u8> {
    let mut state = 0x9E37_79B9_7F4A_7C15_u64;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state.to_le_bytes()[3]
        })
        .collect()
}

/// `wire` with its last byte inverted.
fn flip_last(wire: &[u8]) -> Vec<u8> {
    let mut copy = wire.to_vec();
    if let Some(last) = copy.last_mut() {
        *last ^= 0xFF;
    }
    copy
}

fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
    let mut map = HeaderMap::new();
    for &(name, value) in pairs {
        map.append(
            HeaderName::from_static(name),
            HeaderValue::from_str(value).unwrap(),
        );
    }
    map
}

async fn read(map: &mut HeaderMap, wire: &[u8], limit: u64) -> Result<RequestBody, VkdgError> {
    read_body(map, Body::from(Bytes::copy_from_slice(wire)), limit).await
}

/// `read` with a single `Content-Encoding` header.
async fn read_as(encoding: &str, wire: &[u8], limit: u64) -> Result<RequestBody, VkdgError> {
    let mut map = headers(&[("content-encoding", encoding)]);
    read(&mut map, wire, limit).await
}

fn as_u64(len: usize) -> u64 {
    u64::try_from(len).unwrap()
}

/// The text of header `name`, which must be present.
fn header_text<'a>(map: &'a HeaderMap, name: &str) -> &'a str {
    map.get(name).unwrap().to_str().unwrap()
}

// Plausible wrong impl refuted: a decoder that ignores `Content-Encoding` (the JSON parser then
// sees compressed bytes), supports only gzip, treats `x-gzip`, an upper-case token or padding
// around it as unsupported, reads `deflate` as gzip or raw deflate, or loses bytes on the
// blocking-pool path or on the in-place fallthrough (a small wire form that inflates past the
// in-place budget).
#[tokio::test]
async fn every_supported_coding_decodes_to_the_identity_bytes() {
    let bodies = [json_body(1), json_body(3_000), noise(150_000)];
    for plain in &bodies {
        let encoded = [
            ("gzip", "gzip", gzip(plain)),
            ("x-gzip", "gzip", gzip(plain)),
            ("GZIP", "gzip", gzip(plain)),
            ("deflate", "deflate", zlib(plain)),
            ("Zstd", "zstd", zstd_frame(plain)),
            (" zstd ", "zstd", zstd_frame(plain)),
        ];
        for (token, canonical, wire) in encoded {
            let body = read_as(token, &wire, ROOMY).await.unwrap();
            assert!(
                body.bytes == plain.as_slice(),
                "{token}: {} plain bytes did not round-trip",
                plain.len()
            );
            let facts = body.wire.expect("an encoded body reports how it arrived");
            assert_eq!(facts.coding, canonical, "{token}");
            assert_eq!(facts.wire_bytes, as_u64(wire.len()), "{token}");
            assert_eq!(facts.decoded_bytes, as_u64(plain.len()), "{token}");
        }
    }
}

// Plausible wrong impl refuted: sniffing the gzip magic instead of trusting the header (a plain
// body that merely starts 1f 8b would be unpacked), decoding or rejecting `identity`, or
// reporting an encoding for a body that never had one.
#[tokio::test]
async fn identity_and_absent_headers_return_the_wire_bytes_untouched() {
    let gzip_lookalike = gzip(b"{}");
    for value in [None, Some("identity"), Some("IDENTITY"), Some("")] {
        let mut map = value.map_or_else(HeaderMap::new, |v| headers(&[("content-encoding", v)]));
        let body = read(&mut map, &gzip_lookalike, ROOMY).await.unwrap();
        assert!(body.bytes == gzip_lookalike.as_slice(), "{value:?}");
        assert!(body.wire.is_none(), "{value:?}");
        assert!(!map.contains_key(header::CONTENT_ENCODING), "{value:?}");
    }
}

// Plausible wrong impl refuted: an unknown coding falls back to identity (compressed bytes reach
// the JSON parser and come back as a confusing 400), only one element of a stack is honored, the
// refusal is a 400, the list it names drifts from what is accepted, or the client's own header
// text is echoed back.
#[tokio::test]
async fn unsupported_and_stacked_codings_are_415_and_never_echoed() {
    let wire = gzip(b"{}");
    let one_line = [
        ("br", Some("br")),
        ("compress", Some("compress")),
        ("x-compress", Some("x-compress")),
        ("dcz", Some("dcz")),
        ("gzip, zstd", None),
        ("gzip,identity", None),
        ("identity, gzip", None),
        ("gzip;q=1", None),
        ("gzip gzip", None),
    ];
    let mut refused = Vec::new();
    for (line, unknown) in one_line {
        refused.push((
            read_as(line, &wire, ROOMY).await.unwrap_err(),
            line,
            unknown,
        ));
    }
    let mut two_lines = headers(&[("content-encoding", "gzip"), ("content-encoding", "gzip")]);
    refused.push((
        read(&mut two_lines, &wire, ROOMY).await.unwrap_err(),
        "two lines",
        None,
    ));
    let mut not_text = HeaderMap::new();
    not_text.insert(
        header::CONTENT_ENCODING,
        HeaderValue::from_bytes(b"gz\xFF").unwrap(),
    );
    refused.push((
        read(&mut not_text, &wire, ROOMY).await.unwrap_err(),
        "not text",
        None,
    ));

    for (err, what, unknown) in refused {
        assert!(
            matches!(err, VkdgError::UnsupportedContentEncoding { .. }),
            "{what}: {err:?}"
        );
        assert_eq!(err.http_status(), 415, "{what}");
        assert_eq!(
            err.to_string(),
            "unsupported content-encoding; supported: gzip, x-gzip, deflate, zstd, identity",
            "{what}"
        );
        if let Some(unknown) = unknown {
            assert!(
                !err.to_string().contains(unknown),
                "{what}: the refusal echoes the client"
            );
        }
    }
}

// Plausible wrong impl refuted: a truncated stream accepted as a shorter body (the decoder's
// error swallowed), bytes after the end of the stream ignored, a damaged trailer unnoticed, a
// stream of raw deflate accepted or answered with a 500, or an error text that quotes decoded
// bytes.
#[tokio::test]
async fn truncated_corrupt_and_padded_streams_are_400() {
    let plain = json_body(40);
    let gzip_wire = gzip(&plain);
    let zlib_wire = zlib(&plain);
    let zstd_wire = zstd_frame(&plain);
    let cases = [
        (
            "gzip",
            "half the stream",
            gzip_wire[..gzip_wire.len() / 2].to_vec(),
        ),
        (
            "gzip",
            "last byte missing",
            gzip_wire[..gzip_wire.len() - 1].to_vec(),
        ),
        ("gzip", "damaged trailer", flip_last(&gzip_wire)),
        (
            "gzip",
            "bytes after the member",
            [gzip_wire.as_slice(), b"junk".as_slice()].concat(),
        ),
        ("gzip", "not gzip", plain.clone()),
        ("gzip", "empty", Vec::new()),
        (
            "deflate",
            "half the stream",
            zlib_wire[..zlib_wire.len() / 2].to_vec(),
        ),
        (
            "deflate",
            "last byte missing",
            zlib_wire[..zlib_wire.len() - 1].to_vec(),
        ),
        ("deflate", "damaged checksum", flip_last(&zlib_wire)),
        (
            "deflate",
            "bytes after the stream",
            [zlib_wire.as_slice(), b"junk".as_slice()].concat(),
        ),
        (
            "deflate",
            "two streams",
            [zlib_wire.as_slice(), zlib_wire.as_slice()].concat(),
        ),
        (
            "deflate",
            "raw deflate, no zlib framing",
            raw_deflate(&plain),
        ),
        ("deflate", "empty", Vec::new()),
        (
            "zstd",
            "half the stream",
            zstd_wire[..zstd_wire.len() / 2].to_vec(),
        ),
        (
            "zstd",
            "last byte missing",
            zstd_wire[..zstd_wire.len() - 1].to_vec(),
        ),
        (
            "zstd",
            "bytes after the frame",
            [zstd_wire.as_slice(), b"junk".as_slice()].concat(),
        ),
        ("zstd", "not zstd", gzip_wire),
        ("zstd", "empty", Vec::new()),
    ];
    for (coding, what, wire) in cases {
        let err = read_as(coding, &wire, ROOMY).await.unwrap_err();
        let VkdgError::ConfigInvalid { field, message } = &err else {
            panic!("{coding}, {what}: expected a 400, got {err:?}");
        };
        assert_eq!(err.http_status(), 400, "{coding}, {what}");
        assert_eq!(field, "body", "{coding}, {what}");
        assert!(message.contains(coding), "{coding}, {what}: {message}");
        assert!(
            !message.contains("read src/main.rs"),
            "{coding}, {what}: {message}"
        );
    }
}

// Plausible wrong impl refuted: only the wire size is checked (a few KB of zeros expand past the
// cap), or the stream is decoded to its end before the size is compared. The bombs are a few KB;
// each is judged on both decode paths, since a small wire form starts in place.
#[tokio::test]
async fn a_bomb_is_refused_at_the_decoded_cap() {
    const CAP: u64 = 1024 * 1024;
    let zeros = vec![0_u8; 8 * 1024 * 1024];
    for coding in CODINGS {
        let wire = encode(coding, &zeros);
        assert!(
            wire.len() < 16 * 1024,
            "{coding}: a bomb is a few KB, this one is {}",
            wire.len()
        );
        let err = read_as(coding, &wire, CAP).await.unwrap_err();
        assert!(
            matches!(err, VkdgError::BodyTooLarge { limit_bytes: CAP }),
            "{coding}: {err:?}"
        );
    }
}

// Plausible wrong impl refuted: an off-by-one at the decoded cap, in place (a cap under the
// in-place budget) or on the blocking pool (a cap over it). `limit` bytes are accepted, as they
// are for an identity body; `limit + 1` is not.
#[tokio::test]
async fn the_decoded_cap_is_inclusive_on_both_decode_paths() {
    for limit in [4_096_u64, 300_000] {
        let size = usize::try_from(limit).unwrap();
        for coding in CODINGS {
            let at_cap = vec![b'a'; size];
            let wire = encode(coding, &at_cap);
            let body = read_as(coding, &wire, limit).await.unwrap();
            assert_eq!(as_u64(body.bytes.len()), limit, "{coding}, limit {limit}");

            let over_cap = vec![b'a'; size + 1];
            let wire = encode(coding, &over_cap);
            let err = read_as(coding, &wire, limit).await.unwrap_err();
            assert!(
                matches!(err, VkdgError::BodyTooLarge { limit_bytes } if limit_bytes == limit),
                "{coding}, limit {limit}: {err:?}"
            );
        }
    }
}

// Plausible wrong impl refuted: sizing the output buffer from the limit (`with_capacity(limit)`
// or `limit + 1`) aborts or reserves gigabytes for a huge limit.
#[tokio::test]
async fn a_huge_limit_reserves_nothing_up_front() {
    for coding in CODINGS {
        let wire = encode(coding, b"{}");
        let body = read_as(coding, &wire, u64::MAX).await.unwrap();
        assert!(body.bytes == b"{}".as_slice(), "{coding}");
    }
}

// Plausible wrong impl refuted: dropping the wire cap for encoded bodies and checking only the
// decoded size. Noise does not shrink, so its wire form passes the limit while the decoded body
// just fits it.
#[tokio::test]
async fn the_wire_cap_still_applies_to_an_encoded_body() {
    let plain = noise(8_192);
    let limit = as_u64(plain.len());
    for coding in CODINGS {
        let wire = encode(coding, &plain);
        assert!(
            as_u64(wire.len()) > limit,
            "{coding}: noise must not shrink"
        );
        let err = read_as(coding, &wire, limit).await.unwrap_err();
        assert!(
            matches!(err, VkdgError::BodyTooLarge { limit_bytes } if limit_bytes == limit),
            "{coding}: {err:?}"
        );
    }
}

// Plausible wrong impl refuted: sizes taken from what the client says (a lying `Content-Length`,
// gzip's own size field), the header's spelling recorded instead of the coding, or fields set
// for a body that arrived plain.
#[tokio::test]
async fn the_report_counts_the_bytes_it_saw_and_only_for_encoded_bodies() {
    let plain = json_body(40);
    let wire = gzip(&plain);
    let mut map = headers(&[("content-encoding", "X-GZIP"), ("content-length", "1")]);
    let body = read(&mut map, &wire, ROOMY).await.unwrap();
    let mut report = OptimizationReport::default();
    body.record_into(&mut report);
    assert_eq!(report.request_encoding.as_deref(), Some("gzip"));
    assert_eq!(report.request_wire_bytes, Some(as_u64(wire.len())));
    assert_eq!(report.request_decoded_bytes, Some(as_u64(plain.len())));

    let mut map = headers(&[("content-length", "7")]);
    let body = read(&mut map, br#"{"a":1}"#, ROOMY).await.unwrap();
    let mut report = OptimizationReport::default();
    body.record_into(&mut report);
    assert_eq!(report.request_encoding, None);
    assert_eq!(report.request_wire_bytes, None);
    assert_eq!(report.request_decoded_bytes, None);
}

// Plausible wrong impl refuted: a stale `Content-Encoding`, or the wire `Content-Length`, left
// behind for later code to believe; a `Content-Length` invented for a body that had none;
// a client's other headers disturbed.
#[tokio::test]
async fn headers_describe_the_decoded_body_afterwards() {
    let plain = json_body(40);
    let wire = gzip(&plain);
    let wire_length = wire.len().to_string();
    let mut map = headers(&[
        ("content-encoding", "gzip"),
        ("content-length", wire_length.as_str()),
        ("x-session-id", "abc"),
    ]);
    read(&mut map, &wire, ROOMY).await.unwrap();
    assert!(
        !map.contains_key(header::CONTENT_ENCODING),
        "a stale Content-Encoding is left"
    );
    assert_eq!(header_text(&map, "content-length"), plain.len().to_string());
    assert_eq!(header_text(&map, "x-session-id"), "abc");

    let mut chunked = headers(&[("content-encoding", "zstd")]);
    read(&mut chunked, &zstd_frame(&plain), ROOMY)
        .await
        .unwrap();
    assert!(
        !chunked.contains_key(header::CONTENT_LENGTH),
        "a Content-Length was invented"
    );

    let mut plain_headers = headers(&[("content-length", "7"), ("content-encoding", "identity")]);
    read(&mut plain_headers, br#"{"a":1}"#, ROOMY)
        .await
        .unwrap();
    assert!(!plain_headers.contains_key(header::CONTENT_ENCODING));
    assert_eq!(header_text(&plain_headers, "content-length"), "7");
}

// Plausible wrong impl refuted: a single-member gzip decoder (or a single-frame zstd decoder)
// stops after the first member and answers with the front of the body.
#[tokio::test]
async fn concatenated_members_and_frames_decode_as_one_body() {
    let head = json_body(5);
    let tail = vec![b' '; 70_000];
    let plain = [head.as_slice(), tail.as_slice()].concat();
    for coding in ["gzip", "zstd"] {
        let wire = [encode(coding, &head), encode(coding, &tail)].concat();
        let body = read_as(coding, &wire, ROOMY).await.unwrap();
        assert!(body.bytes == plain.as_slice(), "{coding}");
    }
}

// Plausible wrong impl refuted: no limit on the zstd window a frame declares (the decoder's
// default is 128 MiB, so a few bytes could claim that much memory). 8 MiB is RFC 9659's limit.
#[tokio::test]
async fn a_zstd_window_over_8_mib_is_refused() {
    let plain = br#"{"hello":"world"}"#;
    let at_limit = zstd_frame_declaring_window(23, plain);
    let past_limit = zstd_frame_declaring_window(24, plain);
    let body = read_as("zstd", &at_limit, ROOMY).await.unwrap();
    assert!(body.bytes == plain.as_slice());
    let err = read_as("zstd", &past_limit, ROOMY).await.unwrap_err();
    assert!(matches!(err, VkdgError::ConfigInvalid { .. }), "{err:?}");
}

// Plausible wrong impl refuted: inflating a multi-megabyte body on the async worker, or (the
// other way round) paying a thread hop for every tiny body. The runtime has one blocking thread
// and the test holds it: a decode sent to the blocking pool cannot finish until the test lets
// go, so a task still unfinished after one scheduler turn was offloaded, and a finished one ran
// in place. The big-output case has a small wire form, so it must be offloaded after the
// in-place budget runs out.
#[test]
fn only_big_decodes_leave_the_async_worker() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    runtime.block_on(async {
        let shapes = [
            ("tiny body", json_body(1), false),
            ("big wire form", noise(150_000), true),
            (
                "small wire form, big output",
                vec![b'a'; 4 * 1024 * 1024],
                true,
            ),
        ];
        for (what, plain, offloaded) in shapes {
            let (release, hold) = std::sync::mpsc::channel::<()>();
            let blocker = tokio::task::spawn_blocking(move || {
                hold.recv().ok();
            });
            let wire = gzip(&plain);
            let reading = tokio::spawn(async move {
                let mut map = headers(&[("content-encoding", "gzip")]);
                read(&mut map, &wire, ROOMY).await
            });
            tokio::task::yield_now().await;
            assert_eq!(reading.is_finished(), !offloaded, "{what}");
            release.send(()).unwrap();
            blocker.await.unwrap();
            let body = reading.await.unwrap().unwrap();
            assert!(body.bytes == plain.as_slice(), "{what}");
        }
    });
}

/// Counts what a decoder pulled out of a reader.
struct Counting<R> {
    inner: R,
    served: usize,
}

impl<R: Read> Read for Counting<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let count = self.inner.read(buf)?;
        self.served += count;
        Ok(count)
    }
}

// Plausible wrong impl refuted: draining the whole stream before comparing its size, so a
// bomb is decoded to the end (this one would be a gigabyte).
#[test]
fn a_bomb_is_abandoned_at_the_cap_not_decoded_to_the_end() {
    let mut source = Counting {
        inner: io::repeat(0).take(1 << 30),
        served: 0,
    };
    assert_eq!(drain(&mut source, 1_000, 0), Err(Failure::TooLarge));
    assert!(
        source.served <= 1_000 + DRAIN_CHUNK,
        "decoded {} bytes before giving up",
        source.served
    );
}

// Plausible wrong impl refuted: letting the output buffer double past the cap (a plain `Vec`
// grows by doubling), so a body that fits the cap holds up to twice its size.
#[test]
fn the_output_buffer_never_outgrows_the_cap() {
    for cap in [1_usize, 100_000, 1 << 20] {
        let mut source = io::repeat(7).take(as_u64(cap));
        let out = drain(&mut source, cap, 0).unwrap();
        assert_eq!(out.len(), cap);
        assert!(
            out.capacity() <= cap,
            "cap {cap}: capacity {}",
            out.capacity()
        );
    }
}

// Plausible wrong impl refuted: a derived `Debug` that prints the prompt into a log line or a
// panic message.
#[test]
fn debug_output_never_contains_the_body() {
    let body = RequestBody {
        bytes: Bytes::from_static(b"PROMPT-MARKER"),
        wire: None,
    };
    assert!(!format!("{body:?}").contains("PROMPT-MARKER"));
}
