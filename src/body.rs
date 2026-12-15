//! Bounded response body reads.

use bytes::Bytes;

use crate::error::{Error, Result};

/// Read a response body, refusing to buffer more than `limit` bytes.
///
/// The length hint is checked first so an oversized `Content-Length` is
/// rejected before a single byte of body is pulled, then the stream is
/// counted as it arrives because chunked responses carry no usable hint.
pub async fn read_bounded(mut response: reqwest::Response, limit: usize) -> Result<Bytes> {
    if let Some(length) = response.content_length() {
        if length > limit as u64 {
            return Err(Error::BodyTooLarge(limit));
        }
    }
    let mut buffer: Vec<u8> = Vec::with_capacity(8 * 1024);
    while let Some(chunk) = response.chunk().await? {
        if buffer.len() + chunk.len() > limit {
            return Err(Error::BodyTooLarge(limit));
        }
        buffer.extend_from_slice(&chunk);
    }
    Ok(Bytes::from(buffer))
}

/// Read a body as UTF-8, replacing invalid sequences.
pub async fn read_text_bounded(response: reqwest::Response, limit: usize) -> Result<String> {
    let bytes = read_bounded(response, limit).await?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}
