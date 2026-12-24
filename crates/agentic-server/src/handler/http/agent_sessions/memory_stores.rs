//! Memory-store routes, with the authentication, body limit and errors of the session routes.

use agentic_core::executor::modes::agent_sessions::SessionResult;
use agentic_core::types::agent_sessions::stores::StoreParams;
#[cfg(feature = "openapi")]
use agentic_core::types::agent_sessions::stores::{StorePage, StoreResource};
use axum::Json;
use axum::extract::{Path, RawQuery, Request, State};
use axum::response::{IntoResponse, Response};
use serde::Serialize;

use super::pages::{DEFAULT_LIMIT, parse_limit};
use super::{error_response, owner, read};
use crate::app::AppState;

fn respond<T: Serialize>(result: SessionResult<T>) -> Response {
    result.map_or_else(error_response, |value| Json(value).into_response())
}

#[cfg_attr(feature = "openapi", utoipa::path(post, path = "/v1/agents/memory_stores", tag = "Agents memory stores", request_body = StoreParams,
    responses((status = 200, description = "Create a memory store.", body = StoreResource)), security(("bearer_auth" = []))
))]
pub(crate) async fn create(State(state): State<AppState>, req: Request) -> Response {
    let (parts, params) = match read::<StoreParams>(req, &state).await {
        Ok(value) => value,
        Err(error) => return *error,
    };
    let sessions = &state.exec_ctx.agent_sessions;
    respond(sessions.create_memory_store(&owner(&parts.extensions), params).await)
}

/// Lists stores from the oldest on. Parameters other than `limit` and `page` have no effect.
#[cfg_attr(feature = "openapi", utoipa::path(get, path = "/v1/agents/memory_stores", tag = "Agents memory stores",
    params(("limit" = Option<u32>, Query, minimum = 1, maximum = 100), ("page" = Option<String>, Query, description = "The `next` value of the previous page")),
    responses((status = 200, description = "A page of memory stores, oldest first.", body = StorePage)), security(("bearer_auth" = []))
))]
pub(crate) async fn list(State(state): State<AppState>, RawQuery(query): RawQuery, req: Request) -> Response {
    let (mut limit, mut page) = (DEFAULT_LIMIT, None);
    for (key, value) in url::form_urlencoded::parse(query.as_deref().unwrap_or_default().as_bytes()) {
        match key.as_ref() {
            "limit" => match parse_limit(&value) {
                Ok(parsed) => limit = parsed,
                Err(error) => return error_response(error),
            },
            "page" => page = Some(value.into_owned()),
            _ => {}
        }
    }
    let sessions = &state.exec_ctx.agent_sessions;
    respond(
        sessions
            .memory_stores(&owner(req.extensions()), page.as_deref(), limit)
            .await,
    )
}

#[cfg_attr(feature = "openapi", utoipa::path(get, path = "/v1/agents/memory_stores/{id}", tag = "Agents memory stores", params(("id" = String, Path, description = "Memory store ID")),
    responses((status = 200, description = "Retrieve a memory store.", body = StoreResource)), security(("bearer_auth" = []))
))]
pub(crate) async fn retrieve(State(state): State<AppState>, Path(id): Path<String>, req: Request) -> Response {
    let sessions = &state.exec_ctx.agent_sessions;
    respond(sessions.memory_store(&owner(req.extensions()), &id).await)
}

#[cfg_attr(feature = "openapi", utoipa::path(post, path = "/v1/agents/memory_stores/{id}", tag = "Agents memory stores", request_body = StoreParams, params(("id" = String, Path, description = "Memory store ID")),
    responses((status = 200, description = "Rename a memory store or replace its metadata. Omitted fields keep their value.", body = StoreResource)), security(("bearer_auth" = []))
))]
pub(crate) async fn update(State(state): State<AppState>, Path(id): Path<String>, req: Request) -> Response {
    let (parts, params) = match read::<StoreParams>(req, &state).await {
        Ok(value) => value,
        Err(error) => return *error,
    };
    let sessions = &state.exec_ctx.agent_sessions;
    respond(
        sessions
            .update_memory_store(&owner(&parts.extensions), &id, params)
            .await,
    )
}
