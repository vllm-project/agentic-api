use std::num::NonZeroUsize;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll, ready};

use axum::body::{Body, BodyDataStream};
use axum::extract::Request;
use axum::http::HeaderMap;
use axum::response::Response;
use bytes::Bytes;
use futures::{Stream, StreamExt};
use http::StatusCode;
use serde::de::DeserializeOwned;
use tracing::{debug, warn};

use agentic_core::executor::telemetry::Api;
use agentic_core::executor::{BoxStream, ExecutorError};
use agentic_core::proxy::{
    ProxyAuth, ProxyBody, ProxyRequest, ProxyResponse, ProxyStreamRequest, error_response_for_auth,
    proxy_stream_with_path,
};
use agentic_core::types::error_envelope::AnthropicErrorEnvelope;
use agentic_core::utils::http::insert_retry_after;

use crate::app::AppState;

/// # Panics
/// Panics if the response builder produces an invalid response (unreachable in practice).
pub fn convert_response(resp: ProxyResponse) -> Response {
    let mut builder = Response::builder().status(resp.status);
    for (name, value) in &resp.headers {
        builder = builder.header(name, value);
    }
    match resp.body {
        ProxyBody::Full(bytes) => builder.body(Body::from(bytes)).expect("valid response"),
        ProxyBody::Stream(stream) => builder.body(Body::from_stream(stream)).expect("valid response"),
    }
}

/// Forward an upstream error verbatim: its status, body, and processed metadata headers.
///
/// The headers were already filtered by `processed_response_headers` when the inference
/// call captured them, so hop-by-hop and stale representation headers are gone while
/// `retry-after`, request IDs, and rate-limit metadata remain. `content-type` is only
/// defaulted to JSON when the upstream did not label its body, so a plain-text error is
/// not relabelled as JSON.
pub fn upstream_error_response(status: StatusCode, body: String, mut headers: HeaderMap) -> Response {
    headers
        .entry(http::header::CONTENT_TYPE)
        .or_insert(http::HeaderValue::from_static("application/json"));
    convert_response(ProxyResponse {
        status,
        headers,
        body: ProxyBody::Full(Bytes::from(body)),
    })
}

/// # Panics
/// Panics if the response builder produces an invalid response (unreachable in practice).
pub fn executor_error_response(err: ExecutorError) -> Response {
    if let ExecutorError::LLMRequest { status, body, headers } = err {
        return upstream_error_response(status, body, headers);
    }
    let status = err.http_status();
    // An open upstream circuit rejects every request; its transitions are logged once instead.
    if status.is_client_error() || matches!(err, ExecutorError::UpstreamCircuitOpen(_)) {
        debug!("executor error ({status}): {err}");
    } else {
        warn!("executor error ({status}): {err}");
    }
    let retry_after = match &err {
        ExecutorError::UpstreamCircuitOpen(rejected) => Some(rejected.retry_after()),
        _ => None,
    };
    let mut response = Response::builder()
        .status(status)
        .header("Content-Type", "application/json")
        .body(Body::from(err.into_response_body()))
        .expect("valid error response");
    if let Some(wait) = retry_after {
        insert_retry_after(response.headers_mut(), wait);
    }
    response
}

#[allow(clippy::result_large_err)]
pub(super) async fn read_bytes(body: Body, limit: NonZeroUsize) -> Result<Bytes, Response> {
    read_bytes_with_auth(body, ProxyAuth::OpenAiBearer, limit).await
}

#[allow(clippy::result_large_err)]
pub(super) async fn read_bytes_with_auth(body: Body, auth: ProxyAuth, limit: NonZeroUsize) -> Result<Bytes, Response> {
    axum::body::to_bytes(body, limit.get())
        .await
        .map_err(|_| body_too_large(auth))
}

pub(super) fn body_too_large(auth: ProxyAuth) -> Response {
    match auth {
        ProxyAuth::OpenAiBearer => {
            executor_error_response(ExecutorError::PayloadTooLarge("request body too large".into()))
        }
        ProxyAuth::Anthropic => convert_response(error_response_for_auth(
            StatusCode::PAYLOAD_TOO_LARGE,
            "body_too_large",
            "request body too large",
            auth,
        )),
    }
}

/// Forward one request body to `path` on the configured upstream, unchanged.
///
/// For the stateless endpoints the gateway does not own: no translation, no state, no
/// gateway tool loop. Streaming responses are relayed as they arrive.
pub(super) async fn passthrough(state: &AppState, req: Request, path: &'static str, api: Api) -> Response {
    let (parts, body) = req.into_parts();
    let body = match read_bytes(body, state.max_request_body_size).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    convert_response(
        crate::telemetry::proxy::trace_proxy_request(
            api,
            ProxyRequest {
                headers: parts.headers,
                body,
                query: parts.uri.query().map(str::to_owned),
            },
            path,
            state,
        )
        .await,
    )
}

/// Forward one request to `path` on the configured upstream, streaming its body as it arrives.
///
/// For uploads the gateway does not own, such as multipart audio: the body is never held in
/// memory whole, yet the same request-size limit applies. A declared length over the limit is
/// rejected before the upstream is called; an undeclared one is cut off once it passes it.
pub(super) async fn stream_passthrough(state: &AppState, req: Request, path: &'static str) -> Response {
    let limit = state.max_request_body_size.get();
    let (parts, body) = req.into_parts();
    let content_length = parts
        .headers
        .get(http::header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok()?.parse::<u64>().ok());
    if content_length.is_some_and(|length| length > u64::try_from(limit).unwrap_or(u64::MAX)) {
        return body_too_large(ProxyAuth::OpenAiBearer);
    }

    let (upload, overflow) = LimitedUpload::new(body, limit);
    let response = proxy_stream_with_path(
        ProxyStreamRequest {
            headers: parts.headers,
            body: upload,
            content_length,
            query: parts.uri.query().map(str::to_owned),
        },
        path,
        ProxyAuth::OpenAiBearer,
        &state.proxy_state,
    )
    .await;
    // The upstream request fails once the limit trips; report that as the client's error.
    if overflow.occurred() {
        return body_too_large(ProxyAuth::OpenAiBearer);
    }
    convert_response(response)
}

/// A request body streamed upstream as it arrives, which fails once more than `limit` bytes have
/// passed through it.
///
/// The byte count and the overflow signal stay private: [`LimitedUpload::new`] hands the caller a
/// read-only [`UploadOverflow`] that can only observe this stream's limit.
struct LimitedUpload {
    body: BodyDataStream,
    limit: usize,
    received: usize,
    overflow: Arc<AtomicBool>,
}

impl LimitedUpload {
    /// Wrap `body`, returning the stream to forward and the handle that reports its overflow.
    fn new(body: Body, limit: usize) -> (Self, UploadOverflow) {
        let overflow = Arc::new(AtomicBool::new(false));
        let upload = Self {
            body: body.into_data_stream(),
            limit,
            received: 0,
            overflow: Arc::clone(&overflow),
        };
        (upload, UploadOverflow(overflow))
    }
}

impl Stream for LimitedUpload {
    type Item = Result<Bytes, std::io::Error>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if this.overflow.load(Ordering::Acquire) {
            return Poll::Ready(None);
        }
        let chunk = match ready!(this.body.poll_next_unpin(cx)) {
            Some(Ok(chunk)) => chunk,
            Some(Err(error)) => return Poll::Ready(Some(Err(std::io::Error::other(error)))),
            None => return Poll::Ready(None),
        };
        this.received = this.received.saturating_add(chunk.len());
        if this.received > this.limit {
            // The chunk that crosses the limit is never forwarded.
            this.overflow.store(true, Ordering::Release);
            return Poll::Ready(Some(Err(std::io::Error::other("request body too large"))));
        }
        Poll::Ready(Some(Ok(chunk)))
    }
}

/// Read-only view of whether a [`LimitedUpload`] passed its limit.
struct UploadOverflow(Arc<AtomicBool>);

impl UploadOverflow {
    fn occurred(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

#[allow(clippy::result_large_err)]
pub(super) async fn read_json<T: DeserializeOwned>(body: Body, limit: NonZeroUsize) -> Result<T, Response> {
    let bytes = read_bytes(body, limit).await?;
    extract_json(&bytes)
}

#[allow(clippy::result_large_err)]
pub(super) fn extract_json<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, Response> {
    let mut decoder = serde_json::Deserializer::from_slice(bytes);
    let value = serde_path_to_error::deserialize(&mut decoder).map_err(|error| {
        let path = error.path().to_string();
        let message = error.inner().to_string();
        let rejection =
            invalid_responses_tool(&path, &message).unwrap_or_else(|| ExecutorError::from(error.into_inner()));
        executor_error_response(rejection)
    })?;
    decoder.end().map_err(|error| executor_error_response(error.into()))?;
    Ok(value)
}

/// Preserve the recorded Responses error for a tool kind outside its wire enum.
fn invalid_responses_tool(path: &str, message: &str) -> Option<ExecutorError> {
    let index = path.strip_prefix("tools[")?.strip_suffix("].type")?;
    index.parse::<usize>().ok()?;
    let kind = message.strip_prefix("unknown variant `")?.split('`').next()?;
    Some(ExecutorError::UnsupportedValue {
        param: Some(format!("tools[{index}].type")),
        code: Some("invalid_value"),
        message: format!(
            "Invalid value: '{kind}'. Supported values are: 'code_interpreter', 'programmatic_tool_calling', 'function', 'namespace', 'tool_search', 'file_search', 'web_search_preview', 'web_search_preview_2025_03_11', 'image_generation', 'mcp', 'custom', 'computer', 'computer_use_preview', 'shell', and 'apply_patch'."
        ),
    })
}

pub(super) fn error_response(status: StatusCode, error_type: &str, message: &str) -> Response {
    let body = AnthropicErrorEnvelope::json_bytes(error_type, message, None);
    Response::builder()
        .status(status)
        .header("Content-Type", "application/json")
        .body(Body::from(body))
        .expect("valid error response")
}

pub(super) fn sse_response(stream: BoxStream) -> Response {
    sse_response_with_headers(stream, HeaderMap::new())
}

pub(super) fn sse_response_with_headers(stream: BoxStream, mut headers: HeaderMap) -> Response {
    let byte_stream = stream.map(|line| Ok::<Bytes, std::convert::Infallible>(Bytes::from(line)));
    headers.insert(
        http::header::CONTENT_TYPE,
        http::HeaderValue::from_static("text/event-stream; charset=utf-8"),
    );
    headers.insert(http::header::CACHE_CONTROL, http::HeaderValue::from_static("no-cache"));
    headers.insert("x-accel-buffering", http::HeaderValue::from_static("no"));
    let mut builder = Response::builder().status(StatusCode::OK);
    for (name, value) in &headers {
        builder = builder.header(name, value);
    }
    builder
        .body(Body::from_stream(byte_stream))
        .expect("valid SSE response")
}
