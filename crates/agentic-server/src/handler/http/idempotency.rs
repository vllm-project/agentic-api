//! `Idempotency-Key` on `POST /v1/responses`.
//!
//! Off unless the deployment sets an idempotency record lifetime. Then a keyed
//! `store: true` request claims its key after authentication and before
//! inference, and the key is not forwarded upstream. A key belongs to the
//! verified OIDC principal; without one, to the credential forwarded upstream.
//! A retry with the same body is answered from the stored response it created.
//! A streamed request is recorded when its stream ends, whether it ended in
//! `response.completed` or `response.failed`, and is not replayed.

use std::pin::Pin;
use std::task::{Context, Poll, ready};

use axum::http::request::Parts;
use axum::response::Response;
use futures::{Stream, StreamExt};
use http::{HeaderMap, HeaderValue, header};

use agentic_core::executor::{BoxStream, ExecutorError, IdempotencyClaim, IdempotencyError, IdempotentRequest};
use agentic_core::types::idempotency::{IdempotencyScope, RequestHash};
use agentic_core::types::request_response::RequestPayload;
use agentic_core::types::session_id::SessionTenant;

use super::super::common::executor_error_response;
use super::items::IncludeQuery;
use super::session_identity::session_tenant;
use crate::app::AppState;

const IDEMPOTENCY_KEY: &str = "idempotency-key";
/// The one route that honours the header; part of every key's scope.
const ROUTE: &str = "/v1/responses";
/// Clients send a UUID; the bound only rejects unbounded input.
const MAX_KEY_LEN: usize = 255;

#[derive(Debug, Eq, PartialEq, thiserror::Error)]
enum KeyError {
    #[error("Idempotency-Key must not be sent with different values")]
    Conflict,
    #[error("Idempotency-Key must contain only visible ASCII characters")]
    NotVisibleAscii,
    #[error("Idempotency-Key must be at most {} bytes", MAX_KEY_LEN)]
    TooLong,
}

/// Read the client's key, including repeated lines. Surrounding whitespace is
/// ignored and empty values count as absent; every other value must be identical.
fn client_key(headers: &HeaderMap) -> Result<Option<&str>, KeyError> {
    let mut key = None;
    for value in headers.get_all(IDEMPOTENCY_KEY) {
        let value = value.to_str().map_err(|_| KeyError::NotVisibleAscii)?.trim_ascii();
        if value.is_empty() {
            continue;
        }
        if value.len() > MAX_KEY_LEN {
            return Err(KeyError::TooLong);
        }
        match key {
            None => key = Some(value),
            Some(seen) if seen == value => {}
            Some(_) => return Err(KeyError::Conflict),
        }
    }
    Ok(key)
}

/// What the Responses handler does with a decoded request.
pub(super) enum Admission {
    /// Run the request, completing the claim when it holds one.
    Run(Option<IdempotencyClaim>),
    /// Answer without running it: a replay or a rejection.
    Respond(Response),
}

/// Claim the request's key, or answer from the earlier request that used it.
pub(super) async fn admit(
    state: &AppState,
    parts: &Parts,
    forwarded: &mut reqwest::header::HeaderMap,
    body: &[u8],
    payload: &RequestPayload,
) -> Admission {
    let idempotency = &state.exec_ctx.idempotency;
    if !idempotency.is_enabled() || !payload.store {
        return Admission::Run(None);
    }
    let key = match client_key(&parts.headers) {
        Ok(Some(key)) => key,
        Ok(None) => return Admission::Run(None),
        Err(error) => {
            return Admission::Respond(executor_error_response(ExecutorError::InvalidRequest(
                error.to_string(),
            )));
        }
    };
    let scope = key_scope(session_tenant(&parts.extensions), forwarded, key);
    forwarded.remove(IDEMPOTENCY_KEY);
    match idempotency.claim(&scope, &RequestHash::new(body)).await {
        Ok(IdempotentRequest::Run(claim)) => Admission::Run(Some(claim)),
        Ok(IdempotentRequest::Replay { response_id }) => {
            Admission::Respond(match state.exec_ctx.resp_handler.get_snapshot(&response_id).await {
                Ok(snapshot) => IncludeQuery::from_request(payload.include.as_deref()).response(snapshot),
                Err(error) => executor_error_response(error),
            })
        }
        Err(error) => Admission::Respond(rejection(error)),
    }
}

/// A verified principal owns its keys; without one, the credential forwarded upstream does.
fn key_scope(tenant: SessionTenant<'_>, forwarded: &reqwest::header::HeaderMap, key: &str) -> IdempotencyScope {
    let credential = match tenant {
        // OIDC removes the caller's credential, so the forwarded one is the gateway's own key.
        SessionTenant::Principal { .. } => None,
        SessionTenant::Default => forwarded
            .get(reqwest::header::AUTHORIZATION)
            .or_else(|| forwarded.get("x-api-key")),
    };
    IdempotencyScope::new(ROUTE, tenant, credential.map_or(&[][..], |value| value.as_bytes()), key)
}

fn rejection(error: ExecutorError) -> Response {
    let in_flight = matches!(error, ExecutorError::Idempotency(IdempotencyError::InFlight));
    let mut response = executor_error_response(error);
    if in_flight {
        response
            .headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
    }
    response
}

/// Complete the claim once the stream has ended; dropping the stream first frees the key.
pub(super) fn complete_at_end(stream: BoxStream, claim: Option<IdempotencyClaim>) -> BoxStream {
    match claim {
        Some(claim) => Box::pin(CompleteAtEnd {
            stream,
            claim: Some(claim),
        }),
        None => stream,
    }
}

struct CompleteAtEnd {
    stream: BoxStream,
    claim: Option<IdempotencyClaim>,
}

impl Stream for CompleteAtEnd {
    type Item = String;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<String>> {
        let item = ready!(self.stream.poll_next_unpin(cx));
        if item.is_none()
            && let Some(claim) = self.claim.take()
        {
            // The write starts now and logs its own failure; nothing waits for it.
            drop(claim.complete(None));
        }
        Poll::Ready(item)
    }
}

#[cfg(test)]
mod tests {
    use http::{HeaderMap, HeaderValue};

    use agentic_core::types::session_id::SessionTenant;

    use super::{KeyError, MAX_KEY_LEN, client_key, key_scope};

    fn bearer(token: &str) -> reqwest::header::HeaderMap {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            reqwest::header::AUTHORIZATION,
            reqwest::header::HeaderValue::from_str(&format!("Bearer {token}")).unwrap(),
        );
        headers
    }

    #[test]
    fn principal_keys_ignore_the_forwarded_credential_and_default_keys_follow_it() {
        let alice = SessionTenant::Principal {
            issuer: "https://issuer.example",
            subject: "alice",
        };
        let bob = SessionTenant::Principal {
            issuer: "https://issuer.example",
            subject: "bob",
        };
        assert_eq!(
            key_scope(alice, &bearer("first"), "k1"),
            key_scope(alice, &bearer("refreshed"), "k1")
        );
        assert_ne!(key_scope(alice, &bearer("t"), "k1"), key_scope(bob, &bearer("t"), "k1"));
        assert_ne!(
            key_scope(SessionTenant::Default, &bearer("a"), "k1"),
            key_scope(SessionTenant::Default, &bearer("b"), "k1")
        );
        assert_ne!(
            key_scope(alice, &bearer("t"), "k1"),
            key_scope(SessionTenant::Default, &bearer("t"), "k1")
        );
    }

    fn headers(values: &[&[u8]]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for value in values {
            headers.append("idempotency-key", HeaderValue::from_bytes(value).unwrap());
        }
        headers
    }

    #[test]
    fn key_is_one_visible_ascii_value_of_bounded_length() {
        assert_eq!(client_key(&headers(&[])), Ok(None));
        assert_eq!(client_key(&headers(&[b"  "])), Ok(None));
        assert_eq!(client_key(&headers(&[b" k1 ", b"k1", b""])), Ok(Some("k1")));
        assert_eq!(client_key(&headers(&[b"k1", b"k2"])), Err(KeyError::Conflict));
        assert_eq!(client_key(&headers(&[b"caf\xc3\xa9"])), Err(KeyError::NotVisibleAscii));
        let longest = "k".repeat(MAX_KEY_LEN);
        assert_eq!(client_key(&headers(&[longest.as_bytes()])), Ok(Some(longest.as_str())));
        let longer = "k".repeat(MAX_KEY_LEN + 1);
        assert_eq!(client_key(&headers(&[longer.as_bytes()])), Err(KeyError::TooLong));
    }
}
