//! Bounded HTTP response body reading and retry hints shared across gateway crates.

use std::time::Duration;

use http::{HeaderMap, HeaderName, HeaderValue, header};

/// The millisecond retry hint `OpenAI` clients read before `retry-after`.
const RETRY_AFTER_MS: HeaderName = HeaderName::from_static("retry-after-ms");

/// Upper bound on initial buffer preallocation from an unverified `Content-Length` header.
const MAX_INITIAL_CAPACITY: usize = 64 * 1024;

/// Failure reading a bounded HTTP response body.
#[derive(Debug)]
pub enum BoundedBodyError {
    /// The advertised `Content-Length` or streamed bytes exceeded the caller's byte limit.
    TooLarge,
    /// Transport failure while reading response chunks.
    Transport(reqwest::Error),
}

/// Reads an HTTP response body into memory, failing immediately if the advertised
/// `Content-Length` or the accumulated streamed bytes exceed `max_bytes`.
///
/// # Errors
///
/// Returns [`BoundedBodyError::TooLarge`] if `Content-Length` or the streamed body exceeds
/// `max_bytes`, or [`BoundedBodyError::Transport`] if reading a response chunk fails.
pub async fn read_bounded_body(mut response: reqwest::Response, max_bytes: usize) -> Result<Vec<u8>, BoundedBodyError> {
    if response
        .content_length()
        .is_some_and(|length| length > max_bytes as u64)
    {
        return Err(BoundedBodyError::TooLarge);
    }

    let capacity = response
        .content_length()
        .and_then(|length| usize::try_from(length).ok())
        .unwrap_or_default()
        .min(max_bytes)
        .min(MAX_INITIAL_CAPACITY);
    let mut body = Vec::with_capacity(capacity);

    while let Some(chunk) = response.chunk().await.map_err(BoundedBodyError::Transport)? {
        if chunk.len() > max_bytes.saturating_sub(body.len()) {
            return Err(BoundedBodyError::TooLarge);
        }
        body.extend_from_slice(&chunk);
    }

    Ok(body)
}

/// Sets `retry-after` and `retry-after-ms` to `wait`, each rounded up.
pub fn insert_retry_after(headers: &mut HeaderMap, wait: Duration) {
    headers.insert(header::RETRY_AFTER, HeaderValue::from(retry_after_seconds(wait)));
    headers.insert(RETRY_AFTER_MS, HeaderValue::from(retry_after_millis(wait)));
}

/// Whole seconds a client should wait, for `retry-after`; never zero.
#[must_use]
pub fn retry_after_seconds(wait: Duration) -> u64 {
    ceiling(wait, Duration::from_secs(1))
}

/// Milliseconds a client should wait, for `retry-after-ms`; never zero.
#[must_use]
pub fn retry_after_millis(wait: Duration) -> u64 {
    ceiling(wait, Duration::from_millis(1))
}

/// Whole `unit`s covering `wait`, rounded up from nanoseconds so the hint is
/// never shorter than the wait; never zero.
fn ceiling(wait: Duration, unit: Duration) -> u64 {
    wait.as_nanos()
        .div_ceil(unit.as_nanos())
        .max(1)
        .try_into()
        .unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::{BoundedBodyError, read_bounded_body, retry_after_millis, retry_after_seconds};
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn serve_raw(raw_response: &'static [u8]) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut req_buf = [0u8; 1024];
            let _ = socket.read(&mut req_buf).await;
            let _ = socket.write_all(raw_response).await;
            let _ = socket.shutdown().await;
        });
        format!("http://{addr}/")
    }

    fn loopback_client() -> reqwest::Client {
        reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("build loopback reqwest client")
    }

    #[tokio::test]
    async fn accepts_body_at_exact_byte_limit() {
        let url = serve_raw(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello").await;
        let response = loopback_client().get(&url).send().await.expect("send");
        let body = read_bounded_body(response, 5).await.expect("within limit");
        assert_eq!(body, b"hello");
    }

    #[tokio::test]
    async fn rejects_oversized_content_length_before_reading() {
        let url = serve_raw(b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nhello!").await;
        let response = loopback_client().get(&url).send().await.expect("send");
        assert!(matches!(
            read_bounded_body(response, 5).await,
            Err(BoundedBodyError::TooLarge)
        ));
    }

    #[tokio::test]
    async fn rejects_oversized_chunked_body_without_content_length() {
        let url = serve_raw(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n3\r\nabc\r\n3\r\ndef\r\n0\r\n\r\n",
        )
        .await;
        let response = loopback_client().get(&url).send().await.expect("send");
        assert!(matches!(
            read_bounded_body(response, 5).await,
            Err(BoundedBodyError::TooLarge)
        ));
    }

    #[tokio::test]
    async fn surfaces_transport_error_on_truncated_chunked_stream() {
        let url = serve_raw(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n5\r\nab").await;
        let response = loopback_client().get(&url).send().await.expect("send");
        assert!(matches!(
            read_bounded_body(response, 16).await,
            Err(BoundedBodyError::Transport(_))
        ));
    }

    #[test]
    fn retry_hints_round_up() {
        assert_eq!(retry_after_seconds(Duration::from_millis(1)), 1);
        assert_eq!(retry_after_seconds(Duration::from_millis(1000)), 1);
        assert_eq!(retry_after_seconds(Duration::from_millis(1001)), 2);
        assert_eq!(retry_after_millis(Duration::from_micros(1500)), 2);
        assert_eq!(retry_after_seconds(Duration::ZERO), 1, "never zero");
        assert_eq!(retry_after_millis(Duration::ZERO), 1, "never zero");
        // A wait just past a boundary must not be advertised as shorter than it is.
        let nanosecond = Duration::from_nanos(1);
        assert_eq!(retry_after_seconds(Duration::from_secs(1) + nanosecond), 2);
        assert_eq!(retry_after_millis(Duration::from_millis(1) + nanosecond), 2);
        assert_eq!(retry_after_millis(Duration::from_millis(1)), 1);
    }
}
