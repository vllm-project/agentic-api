use axum::extract::{Path, RawQuery, Request, State};
use axum::response::{IntoResponse, Response};
use either::Either;
use tracing::debug;

use std::sync::Arc;

use agentic_core::executor::{
    BackgroundError, ExecuteRequest, IdempotencyClaim, compact_response as execute_compaction,
};
use agentic_core::proxy::{ProxyAuth, upstream_request_headers};
use agentic_core::types::io::DeletedResponse;
use agentic_core::types::request_response::{CompactRequest, RequestPayload};

use super::super::common::{executor_error_response, extract_json, read_bytes, read_json, sse_response};
use super::idempotency::{self, Admission, complete_at_end};
use super::items::{IncludeQuery, ListItemsQuery};
use crate::app::AppState;

async fn execute_responses(
    state: &AppState,
    headers: reqwest::header::HeaderMap,
    payload: RequestPayload,
    claim: Option<IdempotencyClaim>,
) -> Response {
    match ExecuteRequest::new(payload, Arc::clone(&state.exec_ctx))
        .with_upstream_headers(headers)
        .run_http()
        .await
    {
        Ok(Either::Left(response_payload)) => {
            if let Some(claim) = claim {
                claim.complete(Some(response_payload.id.clone())).await;
            }
            axum::Json(response_payload).into_response()
        }
        Ok(Either::Right(stream)) => sse_response(complete_at_end(stream, claim)),
        Err(e) => {
            if let Some(claim) = claim {
                claim.release().await;
            }
            executor_error_response(e)
        }
    }
}

#[cfg_attr(feature = "openapi", utoipa::path(
    post,
    path = "/v1/responses",
    request_body = agentic_core::types::request_response::RequestPayload,
    responses(
        (status = 200, description = "JSON when stream=false, SSE when stream=true",
            content(
                (agentic_core::types::request_response::ResponsePayload = "application/json"),
                (() = "text/event-stream"),
            )),
        (status = 400, description = "Invalid request", body = crate::openapi::ApiErrorResponse),
        (status = 409, description = "This `Idempotency-Key` was used with a different request body, its request is in progress (with `Retry-After`), or it finished as a stream, which is not replayed", body = crate::openapi::ApiErrorResponse),
        (status = 502, description = "Upstream error", body = crate::openapi::ApiErrorResponse),
    ),
    params(
        ("Idempotency-Key" = Option<String>, Header, description = "When the deployment keeps idempotency records, a retry of a `store: true` request with the same key and body returns the stored response instead of running it again"),
    ),
    security(("bearer_auth" = [])),
    tag = "responses",
))]
pub async fn responses(State(state): State<AppState>, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let bytes = match read_bytes(body, state.max_request_body_size).await {
        Ok(bytes) => bytes,
        Err(response) => return response,
    };
    let payload: RequestPayload = match extract_json(&bytes) {
        Ok(payload) => payload,
        Err(response) => return response,
    };

    debug!(
        route = "executor",
        store = payload.store,
        stream = payload.stream,
        has_previous_response_id = payload.previous_response_id.is_some(),
        has_conversation_id = payload.conversation.is_some(),
        has_compaction = payload.input.contains_compaction(),
        has_compaction_trigger = payload.input.has_compaction_trigger(),
        context_management = payload.context_management.as_ref().map_or(0, Vec::len),
        tools = payload.tools.as_ref().map_or(0, Vec::len),
        "executing HTTP responses request"
    );

    let mut headers = upstream_request_headers(&parts.headers, &state.proxy_state.config, ProxyAuth::OpenAiBearer);
    let admission = idempotency::admit(&state, &parts, &mut headers, &bytes, &payload).await;
    drop(bytes);
    match admission {
        Admission::Run(claim) => execute_responses(&state, headers, payload, claim).await,
        Admission::Respond(response) => response,
    }
}

#[cfg_attr(feature = "openapi", utoipa::path(
    post,
    path = "/v1/responses/compact",
    request_body = agentic_core::types::request_response::CompactRequest,
    responses(
        (status = 200, description = "Compacted response", body = agentic_core::types::request_response::CompactedResponse),
        (status = 400, description = "Invalid request", body = crate::openapi::ApiErrorResponse),
        (status = 502, description = "Upstream error", body = crate::openapi::ApiErrorResponse),
    ),
    security(("bearer_auth" = [])),
    tag = "responses",
))]
pub async fn compact_response(State(state): State<AppState>, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let request: CompactRequest = match read_json(body, state.max_request_body_size).await {
        Ok(request) => request,
        Err(response) => return response,
    };
    let headers = upstream_request_headers(&parts.headers, &state.proxy_state.config, ProxyAuth::OpenAiBearer);
    match execute_compaction(request, state.exec_ctx.as_ref(), Some(headers)).await {
        Ok(response) => axum::Json(response).into_response(),
        Err(error) => executor_error_response(error),
    }
}

/// Whether a retrieval asks for an event stream. `starting_after` without it is ignored, as `OpenAI` ignores it.
fn streamed_retrieval(query: Option<&str>) -> bool {
    url::form_urlencoded::parse(query.unwrap_or_default().as_bytes())
        .any(|(key, value)| key == "stream" && !matches!(value.as_ref(), "false" | "0"))
}

/// Return a locally persisted Responses payload without invoking inference.
///
/// A background response reports its current status, including `queued` and `in_progress`.
#[cfg_attr(feature = "openapi", utoipa::path(
    get,
    path = "/v1/responses/{response_id}",
    params(("response_id" = String, Path, description = "Stored response ID")),
    responses(
        (status = 200, description = "Stored response", body = agentic_core::types::request_response::ResponsePayload),
        (status = 400, description = "`stream=true`: a foreground response cannot be streamed, and streaming a background response is not supported yet", body = crate::openapi::ApiErrorResponse),
        (status = 401, description = "Missing or invalid bearer token", body = crate::openapi::ApiErrorResponse),
        (status = 404, description = "Response not found", body = crate::openapi::ApiErrorResponse),
        (status = 409, description = "Legacy response has no retrievable payload", body = crate::openapi::ApiErrorResponse),
    ),
    security(("bearer_auth" = [])),
    tag = "responses",
))]
pub async fn retrieve_response(
    State(state): State<AppState>,
    Path(response_id): Path<String>,
    RawQuery(query): RawQuery,
) -> Response {
    match state.exec_ctx.resp_handler.get_snapshot(&response_id).await {
        Ok(payload) if streamed_retrieval(query.as_deref()) => {
            executor_error_response(BackgroundError::streamed_retrieval(&payload).into())
        }
        Ok(payload) => IncludeQuery::parse(query.as_deref()).response(payload),
        Err(error) => executor_error_response(error),
    }
}

/// Cancel a background response, on whichever gateway instance runs it.
///
/// Cancelling a cancelled response returns it again.
#[cfg_attr(feature = "openapi", utoipa::path(
    post,
    path = "/v1/responses/{response_id}/cancel",
    params(("response_id" = String, Path, description = "Background response ID")),
    responses(
        (status = 200, description = "Cancelled response", body = agentic_core::types::request_response::ResponsePayload),
        (status = 400, description = "Not a background response, or already completed, incomplete, or failed", body = crate::openapi::ApiErrorResponse),
        (status = 401, description = "Missing or invalid bearer token", body = crate::openapi::ApiErrorResponse),
        (status = 404, description = "Response not found", body = crate::openapi::ApiErrorResponse),
    ),
    security(("bearer_auth" = [])),
    tag = "responses",
))]
pub async fn cancel_response(State(state): State<AppState>, Path(response_id): Path<String>) -> Response {
    match state.exec_ctx.background_jobs().cancel(&response_id).await {
        Ok(payload) => axum::Json(payload).into_response(),
        Err(error) => executor_error_response(error),
    }
}

/// Delete a locally persisted response without invoking inference.
///
/// Descendants created with `previous_response_id` stay retrievable; a new request
/// naming the deleted ID as `previous_response_id` is rejected as not found.
#[cfg_attr(feature = "openapi", utoipa::path(
    delete,
    path = "/v1/responses/{response_id}",
    params(("response_id" = String, Path, description = "Stored response ID")),
    responses(
        (status = 200, description = "Response deleted", body = agentic_core::types::io::DeletedResponse),
        (status = 401, description = "Missing or invalid bearer token", body = crate::openapi::ApiErrorResponse),
        (status = 404, description = "Response not found", body = crate::openapi::ApiErrorResponse),
    ),
    security(("bearer_auth" = [])),
    tag = "responses",
))]
pub async fn delete_response(State(state): State<AppState>, Path(response_id): Path<String>) -> Response {
    match state.exec_ctx.resp_handler.delete(&response_id).await {
        Ok(()) => {
            // A job running here stops now; one on another instance stops at its next lease renewal.
            state.exec_ctx.background_jobs().stop_local(&response_id);
            axum::Json(DeletedResponse::response(response_id)).into_response()
        }
        Err(error) => executor_error_response(error),
    }
}

/// List the input items of a locally persisted response.
///
/// The list is the full context the response was generated from — items inherited
/// through `previous_response_id` or its conversation, then this turn's input —
/// without the response's own output.
#[cfg_attr(feature = "openapi", utoipa::path(
    get,
    path = "/v1/responses/{response_id}/input_items",
    params(
        ("response_id" = String, Path, description = "Stored response ID"),
        ListItemsQuery
    ),
    responses(
        (status = 200, description = "Input items", body = agentic_core::types::ListItemsResponse),
        (status = 400, description = "Invalid pagination parameters", body = crate::openapi::ApiErrorResponse),
        (status = 401, description = "Missing or invalid bearer token", body = crate::openapi::ApiErrorResponse),
        (status = 404, description = "Response not found", body = crate::openapi::ApiErrorResponse),
        (status = 409, description = "Legacy response has no retrievable payload", body = crate::openapi::ApiErrorResponse),
    ),
    security(("bearer_auth" = [])),
    tag = "responses",
))]
pub async fn list_input_items(
    State(state): State<AppState>,
    Path(response_id): Path<String>,
    RawQuery(query): RawQuery,
) -> Response {
    let query = match ListItemsQuery::parse(query.as_deref()) {
        Ok(query) => query,
        Err(error) => return *error,
    };
    match state
        .exec_ctx
        .resp_handler
        .list_input_items(&response_id, query.page())
        .await
    {
        Ok(page) => IncludeQuery::from(query.include).response(page),
        Err(error) => executor_error_response(error),
    }
}
