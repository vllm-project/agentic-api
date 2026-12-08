//! SSE keep-alive comments for idle event streams.
//!
//! A proxy or load balancer commonly closes an idle HTTP connection after
//! 30–60 seconds. A gateway turn can legitimately stay silent for longer while
//! an upstream thinks or a gateway tool runs, so the transport writes a
//! comment frame that every SSE client ignores. Comments are added at the
//! response body, after the executor has finished assembling events, so they
//! never change event order, sequence numbers, or terminal handling.

use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::{Request, State};
use axum::http::header::CONTENT_TYPE;
use axum::middleware::Next;
use axum::response::Response;
use futures::{Stream, StreamExt as _};
use tokio::time::timeout;

/// A comment frame; SSE parsers ignore a line starting with `:`.
const KEEP_ALIVE_FRAME: &[u8] = b": keep-alive\n\n";

/// Frames after which the stream is over: the Responses end marker and the
/// Messages terminal event. No keep-alive follows them, even if the producer
/// leaves the body open.
const TERMINAL_MARKERS: [&[u8]; 2] = [b"[DONE]", b"event: message_stop"];

/// Wrap an event-stream response so a silent stream receives keep-alive
/// comments every `interval`. Other responses pass through untouched.
pub(crate) async fn keep_alive(State(interval): State<Duration>, request: Request, next: Next) -> Response {
    let response = next.run(request).await;
    if !is_event_stream(&response) {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    // Comments lengthen a body that was framed with a known length; let the
    // transport frame the wrapped stream instead.
    parts.headers.remove(axum::http::header::CONTENT_LENGTH);
    Response::from_parts(parts, Body::from_stream(keep_alive_frames(body, interval)))
}

fn is_event_stream(response: &Response) -> bool {
    response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("text/event-stream"))
}

fn keep_alive_frames(body: Body, interval: Duration) -> impl Stream<Item = Result<Bytes, axum::Error>> + Send {
    let mut body = body.into_data_stream();
    async_stream::stream! {
        let mut terminal = false;
        loop {
            if terminal {
                match body.next().await {
                    Some(Ok(bytes)) => yield Ok(bytes),
                    Some(Err(error)) => {
                        yield Err(error);
                        break;
                    }
                    None => break,
                }
                continue;
            }
            match timeout(interval, body.next()).await {
                Ok(Some(Ok(bytes))) => {
                    terminal = is_terminal(&bytes);
                    yield Ok(bytes);
                }
                Ok(Some(Err(error))) => {
                    yield Err(error);
                    break;
                }
                Ok(None) => break,
                Err(_) => yield Ok(Bytes::from_static(KEEP_ALIVE_FRAME)),
            }
        }
    }
}

fn is_terminal(bytes: &[u8]) -> bool {
    TERMINAL_MARKERS
        .iter()
        .any(|marker| bytes.windows(marker.len()).any(|window| window == *marker))
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;

    use super::*;

    #[tokio::test(start_paused = true)]
    async fn an_idle_stream_receives_comments_and_never_after_the_terminal_frame() {
        let body = Body::from_stream(async_stream::stream! {
            yield Ok::<_, Infallible>(Bytes::from_static(b"event: message_start\ndata: {}\n\n"));
            // Stay silent longer than one interval before the terminal frame.
            tokio::time::sleep(Duration::from_millis(1500)).await;
            yield Ok(Bytes::from_static(b"event: message_stop\ndata: {}\n\n"));
        });
        let mut frames = Box::pin(keep_alive_frames(body, Duration::from_secs(1)));
        // The first chunk is ready, so no comment precedes it.
        assert_eq!(
            frames.next().await.unwrap().unwrap(),
            Bytes::from_static(b"event: message_start\ndata: {}\n\n")
        );
        // The producer is silent: one comment arrives at the interval.
        assert_eq!(
            frames.next().await.unwrap().unwrap(),
            Bytes::from_static(KEEP_ALIVE_FRAME)
        );
        // The terminal frame is forwarded, and the stream ends without another comment.
        assert_eq!(
            frames.next().await.unwrap().unwrap(),
            Bytes::from_static(b"event: message_stop\ndata: {}\n\n")
        );
        assert!(frames.next().await.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn a_stream_that_stays_open_after_done_receives_no_more_comments() {
        let body = Body::from_stream(
            futures::stream::once(async { Ok::<_, Infallible>(Bytes::from_static(b"data: [DONE]\n\n")) })
                .chain(futures::stream::pending()),
        );
        let mut frames = Box::pin(keep_alive_frames(body, Duration::from_secs(1)));
        assert_eq!(
            frames.next().await.unwrap().unwrap(),
            Bytes::from_static(b"data: [DONE]\n\n")
        );
        // The pending producer would otherwise produce comments forever; after
        // the terminal marker the wrapper forwards without adding any.
        assert!(
            tokio::time::timeout(Duration::from_secs(10), frames.next())
                .await
                .is_err()
        );
    }

    #[test]
    fn only_event_stream_responses_are_wrapped() {
        let sse = Response::builder()
            .header(CONTENT_TYPE, "text/event-stream; charset=utf-8")
            .body(Body::empty())
            .unwrap();
        assert!(is_event_stream(&sse));
        let json = Response::builder()
            .header(CONTENT_TYPE, "application/json")
            .body(Body::empty())
            .unwrap();
        assert!(!is_event_stream(&json));
    }
}
