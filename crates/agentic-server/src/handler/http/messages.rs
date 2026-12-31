use std::error::Error as _;

use axum::extract::{Request, State};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use tracing::debug;

use agentic_core::executor::messages_context::MessagesTurn;
use agentic_core::executor::telemetry::Api;
use agentic_core::executor::{
    DecodedMessagesBody, ExecutorError, MessagesRequestContext, MessagesUpstream, prepare_messages_count_tokens,
};
use agentic_core::proxy::{ProxyAuth, ProxyRequest, error_response_for_auth, upstream_request_headers};
use agentic_core::utils::http::insert_retry_after;

use super::super::common::{
    convert_response, read_bytes_with_auth, sse_response_with_headers, upstream_error_response,
};
use super::session_identity::{scope_session_id, session_tenant};
use crate::app::AppState;

async fn proxy_messages(
    state: &AppState,
    parts: axum::http::request::Parts,
    body: Bytes,
    stream: bool,
    path: &'static str,
) -> Response {
    convert_response(
        crate::telemetry::proxy::trace_proxy_with_stream(
            Api::Messages,
            ProxyRequest {
                headers: parts.headers,
                body,
                query: parts.uri.query().map(str::to_owned),
            },
            path,
            stream,
            state,
        )
        .await,
    )
}

async fn read_messages(
    state: &AppState,
    request: Request,
) -> Result<(http::request::Parts, Bytes, DecodedMessagesBody), Box<Response>> {
    let (mut parts, body) = request.into_parts();
    let bytes = read_bytes_with_auth(body, ProxyAuth::Anthropic, state.max_request_body_size).await?;
    let decoded = DecodedMessagesBody::new(&bytes);
    scope_session_id(&mut parts, decoded.session_id()).map_err(Response::from)?;
    Ok((parts, bytes, decoded))
}

/// Preserve upstream Messages errors verbatim; render local executor failures
/// as an Anthropic error envelope, consistent with the proxy path (E14).
fn messages_error_response(err: ExecutorError) -> Response {
    if let ExecutorError::LLMRequest { status, body, headers } = err {
        return upstream_error_response(status, body, headers);
    }
    let mut response = error_response_for_auth(
        err.http_status(),
        err.error_code(),
        &err.to_string(),
        ProxyAuth::Anthropic,
    );
    if let ExecutorError::UpstreamCircuitOpen(rejected) = &err {
        insert_retry_after(&mut response.headers, rejected.retry_after());
    }
    convert_response(response)
}

#[cfg_attr(feature = "openapi", utoipa::path(
    post,
    path = "/v1/messages",
    request_body = agentic_core::types::messages::MessagesRequest,
    responses(
        (status = 200, description = "JSON when stream=false, SSE when stream=true",
            content(
                (crate::openapi::MessagesResponse = "application/json"),
                (() = "text/event-stream"),
            )),
        (status = 400, description = "Invalid request", body = crate::openapi::AnthropicErrorResponse),
        (status = 502, description = "Upstream error", body = crate::openapi::AnthropicErrorResponse),
    ),
    security(("bearer_auth" = [])),
    tag = "messages",
))]
pub async fn messages(State(state): State<AppState>, request: Request) -> Response {
    handle_messages(state, request).await.unwrap_or_else(|err| *err)
}

async fn handle_messages(state: AppState, request: Request) -> Result<Response, Box<Response>> {
    let (parts, bytes, mut body) = read_messages(&state, request).await?;
    let settings = &state.exec_ctx.messages;
    let stream = body.stream();
    let Some(parsed) = body
        .parse_for_gateway(&settings.gateway_tools, &settings.upstream_server_tools)
        .map_err(messages_error_response)?
    else {
        debug!(route = "proxy", "routing HTTP messages request");
        let bytes = body
            .replay_for_proxy(&state.exec_ctx)
            .map_err(messages_error_response)?
            .map_or(bytes, Bytes::from);
        return Ok(proxy_messages(&state, parts, bytes, stream, "/v1/messages").await);
    };
    debug!(route = "messages_loop", stream, "routing HTTP messages request");
    let mut forwarded = upstream_request_headers(&parts.headers, &state.proxy_state.config, ProxyAuth::Anthropic);
    let ctx = if parsed.is_thread() {
        let tenant = session_tenant(&parts.extensions);
        let prepared = settings
            .threads
            .prepare_request(parsed, tenant, &parts.headers, &mut forwarded)
            .await
            .map_err(|error| {
                let status = error.http_status();
                if status.is_server_error() {
                    tracing::error!(%error, source = ?error.source(), "Messages thread failure");
                }
                (status, axum::Json(error.into_body())).into_response()
            })?;
        prepared.into_context(&settings.upstream_server_tools)
    } else {
        MessagesRequestContext::new(parsed, &settings.upstream_server_tools)
    }
    .map_err(messages_error_response)?;
    let upstream = MessagesUpstream::new(&state.exec_ctx.llm_base_url, parts.uri.query(), forwarded);
    Ok(
        match ctx
            .execute(state.exec_ctx, upstream)
            .await
            .map_err(messages_error_response)?
        {
            MessagesTurn::Stream(response) => sse_response_with_headers(response.body, response.headers),
            MessagesTurn::Json(message) => {
                let mut response = (message.headers, message.body).into_response();
                response.headers_mut().insert(
                    http::header::CONTENT_TYPE,
                    http::HeaderValue::from_static("application/json"),
                );
                response
            }
        },
    )
}

#[cfg_attr(feature = "openapi", utoipa::path(
    post,
    path = "/v1/messages/count_tokens",
    request_body = crate::openapi::CountTokensRequest,
    responses(
        (status = 200, description = "Token count result", body = crate::openapi::CountTokensResponse),
        (status = 400, description = "Invalid request", body = crate::openapi::AnthropicErrorResponse),
        (status = 502, description = "Upstream error", body = crate::openapi::AnthropicErrorResponse),
    ),
    security(("bearer_auth" = [])),
    tag = "messages",
))]
pub async fn count_tokens(State(state): State<AppState>, request: Request) -> Response {
    let (parts, bytes, body) = match read_messages(&state, request).await {
        Ok(request) => request,
        Err(response) => return *response,
    };
    let stream = body.stream();
    match prepare_messages_count_tokens(body, &state.exec_ctx).await {
        Ok(prepared) => {
            proxy_messages(
                &state,
                parts,
                prepared.map_or(bytes, Bytes::from),
                stream,
                "/v1/messages/count_tokens",
            )
            .await
        }
        Err(error) => messages_error_response(error),
    }
}
