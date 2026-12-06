//! Gzip changes transport bytes only. Adapters opt in before dispatch; bodies remain plain
//! through policy, metering and estimation. Response streaming is independent.

use std::io::{self, Write};
use std::time::Instant;

use bytes::Bytes;
use flate2::{write::GzEncoder, Compression};
use http::{header, HeaderMap, HeaderValue};
use vkdg_core::VkdgError;

const MIN_BYTES: usize = 1024;
const INLINE_BYTES: usize = 64 * 1024;

pub(super) struct EncodedBody {
    pub body: Bytes,
    /// Cheap reference to the original bytes, only when we actually changed the encoding.
    pub original: Option<Bytes>,
}

pub(super) async fn encode(
    body: Bytes,
    headers: &mut HeaderMap,
    enabled: bool,
) -> Result<EncodedBody, VkdgError> {
    if !enabled || body.len() < MIN_BYTES || headers.contains_key(header::CONTENT_ENCODING) {
        return Ok(EncodedBody {
            body,
            original: None,
        });
    }
    let started = Instant::now();
    let raw_bytes = body.len();
    let original = body.clone();
    let compressed = if raw_bytes > INLINE_BYTES {
        tokio::task::spawn_blocking(move || gzip(&body))
            .await
            .map_err(|e| VkdgError::Internal(format!("request gzip worker failed: {e}")))?
    } else {
        gzip(&body)
    }
    .map_err(|e| VkdgError::Internal(format!("request gzip failed: {e}")))?;

    let Some(body) = compressed else {
        return Ok(EncodedBody {
            body: original,
            original: None,
        });
    };
    headers.remove(header::CONTENT_LENGTH);
    headers.insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
    tracing::debug!(
        event = "upstream_request_gzip",
        raw_bytes,
        sent_bytes = body.len(),
        saved_bytes = raw_bytes - body.len(),
        compression_us = %started.elapsed().as_micros(),
        "compressed upstream request"
    );
    Ok(EncodedBody {
        body,
        original: Some(original),
    })
}

// Output can never retain as many bytes as the plain body. Incompressible input exits early
// instead of allocating another unbounded copy or sending an inflated gzip representation.
struct SmallerBody {
    bytes: Vec<u8>,
    limit: usize,
}

impl Write for SmallerBody {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > self.limit - self.bytes.len() {
            return Err(io::ErrorKind::WriteZero.into());
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn gzip(body: &[u8]) -> io::Result<Option<Bytes>> {
    let output = SmallerBody {
        bytes: Vec::with_capacity(body.len().min(INLINE_BYTES)),
        limit: body.len() - 1,
    };
    let mut encoder = GzEncoder::new(output, Compression::fast());
    let result = encoder.write_all(body).and_then(|()| encoder.finish());
    match result {
        Ok(output) => Ok(Some(Bytes::from(output.bytes))),
        Err(e) if e.kind() == io::ErrorKind::WriteZero => Ok(None),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests;
