//! History store routes share Sessions authentication, body limits and errors.

use agentic_core::executor::modes::agent_sessions::SessionResult;
#[cfg(feature = "openapi")]
use agentic_core::types::agent_sessions::SessionResource;
#[cfg(feature = "openapi")]
use agentic_core::types::agent_sessions::history::{HistoryPage, HistoryStore, HistoryStoreDeleted};
use agentic_core::types::agent_sessions::history::{HistoryPageRequest, HistoryStoreParams, HistoryStoreRequest};
use axum::Json;
use axum::extract::{Path, RawQuery, Request, State};
use axum::response::{IntoResponse, Response};
use serde::Serialize;

use super::{error_response, owner, read};
use crate::app::AppState;

fn response<T: Serialize>(result: SessionResult<T>) -> Response {
    match result {
        Ok(value) => Json(value).into_response(),
        Err(error) => error_response(error),
    }
}

#[cfg_attr(feature = "openapi", utoipa::path(post, path = "/v1/agents/history_stores", tag = "History stores",
    request_body = HistoryStoreParams, responses((status = 200, description = "Create a history store.", body = HistoryStore)), security(("bearer_auth" = []))
))]
pub(crate) async fn create_history_store(State(state): State<AppState>, req: Request) -> Response {
    let (parts, params) = match read::<HistoryStoreRequest>(req, &state).await {
        Ok(value) => value,
        Err(error) => return *error,
    };
    response(
        state
            .exec_ctx
            .agent_sessions
            .create_store(&owner(&parts.extensions), params.0)
            .await,
    )
}

#[cfg_attr(feature = "openapi", utoipa::path(get, path = "/v1/agents/history_stores", tag = "History stores",
    params(("limit" = Option<u32>, Query, minimum = 1, maximum = 100), ("page" = Option<String>, Query)),
    responses((status = 200, description = "Continue with next, even on an empty page.", body = HistoryPage<HistoryStore>)), security(("bearer_auth" = []))
))]
pub(crate) async fn list_history_stores(
    State(state): State<AppState>,
    RawQuery(query): RawQuery,
    req: Request,
) -> Response {
    let query = url::form_urlencoded::parse(query.as_deref().unwrap_or_default().as_bytes());
    let page = match HistoryPageRequest::parse(query, "stores") {
        Ok(page) => page,
        Err(error) => return error_response(error.into()),
    };
    response(
        state
            .exec_ctx
            .agent_sessions
            .list_stores(&owner(req.extensions()), &page)
            .await,
    )
}

#[cfg_attr(feature = "openapi", utoipa::path(get, path = "/v1/agents/history_stores/{store_id}", tag = "History stores",
    params(("store_id" = String, Path)), responses((status = 200, description = "Retrieve a history store.", body = HistoryStore)), security(("bearer_auth" = []))
))]
pub(crate) async fn retrieve_history_store(
    State(state): State<AppState>,
    Path(id): Path<String>,
    req: Request,
) -> Response {
    response(
        state
            .exec_ctx
            .agent_sessions
            .retrieve_store(&owner(req.extensions()), &id)
            .await,
    )
}

#[cfg_attr(feature = "openapi", utoipa::path(post, path = "/v1/agents/history_stores/{store_id}", tag = "History stores",
    params(("store_id" = String, Path)), request_body = HistoryStoreParams,
    responses((status = 200, description = "Rename a store or replace its metadata.", body = HistoryStore)), security(("bearer_auth" = []))
))]
pub(crate) async fn update_history_store(
    State(state): State<AppState>,
    Path(id): Path<String>,
    req: Request,
) -> Response {
    let (parts, params) = match read::<HistoryStoreRequest>(req, &state).await {
        Ok(value) => value,
        Err(error) => return *error,
    };
    response(
        state
            .exec_ctx
            .agent_sessions
            .update_store(&owner(&parts.extensions), &id, params.0)
            .await,
    )
}

#[cfg_attr(feature = "openapi", utoipa::path(delete, path = "/v1/agents/history_stores/{store_id}", tag = "History stores",
    params(("store_id" = String, Path)), responses((status = 200, description = "Delete the store and retain its sessions.", body = HistoryStoreDeleted)), security(("bearer_auth" = []))
))]
pub(crate) async fn delete_history_store(
    State(state): State<AppState>,
    Path(id): Path<String>,
    req: Request,
) -> Response {
    response(
        state
            .exec_ctx
            .agent_sessions
            .delete_store(&owner(req.extensions()), id)
            .await,
    )
}

#[cfg_attr(feature = "openapi", utoipa::path(get, path = "/v1/agents/history_stores/{store_id}/sessions", tag = "History stores",
    params(("store_id" = String, Path), ("limit" = Option<u32>, Query, minimum = 1, maximum = 100), ("page" = Option<String>, Query)),
    responses((status = 200, description = "Full sessions enrolled in a history store.", body = HistoryPage<SessionResource>)), security(("bearer_auth" = []))
))]
pub(crate) async fn list_history_members(
    State(state): State<AppState>,
    Path(id): Path<String>,
    RawQuery(query): RawQuery,
    req: Request,
) -> Response {
    let query = url::form_urlencoded::parse(query.as_deref().unwrap_or_default().as_bytes());
    let page = match HistoryPageRequest::parse(query, &id) {
        Ok(page) => page,
        Err(error) => return error_response(error.into()),
    };
    response(
        state
            .exec_ctx
            .agent_sessions
            .list_members(&owner(req.extensions()), &id, &page)
            .await,
    )
}
