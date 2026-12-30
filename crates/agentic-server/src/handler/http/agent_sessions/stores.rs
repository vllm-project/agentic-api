//! History and memory store routes share Sessions authentication, body limits and errors.

use agentic_core::executor::modes::agent_sessions::{AgentRecordType, SessionResult};
#[cfg(feature = "openapi")]
use agentic_core::types::agent_sessions::SessionResource;
#[cfg(feature = "openapi")]
use agentic_core::types::agent_sessions::history::{HistoryPage, HistoryStore, HistoryStoreDeleted};
use agentic_core::types::agent_sessions::history::{HistoryPageRequest, HistoryStoreParams};
use axum::Json;
use axum::extract::{Path, RawQuery, Request, State};
use axum::http::request::Parts;
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};

use super::{decode, error_response, owner, read_bytes};
use crate::app::AppState;

pub(super) fn response<T: Serialize>(result: SessionResult<T>) -> Response {
    match result {
        Ok(value) => Json(value).into_response(),
        Err(error) => error_response(error),
    }
}

/// Store endpoints accept these empty root values as `{}`; field decoding still uses the shared typed decoder.
#[derive(Deserialize)]
#[serde(untagged)]
enum EmptyBody {
    Null(()),
    Array([(); 0]),
    Text(String),
}

async fn read_params(req: Request, state: &AppState) -> Result<(Parts, HistoryStoreParams), Box<Response>> {
    let (parts, body) = req.into_parts();
    let bytes = read_bytes(body, state.max_request_body_size).await.map_err(Box::new)?;
    let empty = serde_json::from_slice::<EmptyBody>(&bytes).is_ok_and(|body| match body {
        EmptyBody::Null(()) | EmptyBody::Array([]) => true,
        EmptyBody::Text(text) => text.is_empty(),
    });
    let params = if empty {
        HistoryStoreParams::default()
    } else {
        decode(&bytes)?
    };
    Ok((parts, params))
}

async fn create(kind: AgentRecordType, state: &AppState, req: Request) -> Response {
    let (parts, params) = match read_params(req, state).await {
        Ok(value) => value,
        Err(error) => return *error,
    };
    let sessions = &state.exec_ctx.agent_sessions;
    response(sessions.create_store(kind, &owner(&parts.extensions), params).await)
}

async fn list(kind: AgentRecordType, state: &AppState, query: Option<&str>, tenant: &str) -> Response {
    let query = url::form_urlencoded::parse(query.unwrap_or_default().as_bytes());
    let page = match HistoryPageRequest::parse(query, kind.cursor_scope()) {
        Ok(page) => page,
        Err(error) => return error_response(error.into()),
    };
    response(state.exec_ctx.agent_sessions.list_stores(kind, tenant, &page).await)
}

async fn update(kind: AgentRecordType, state: &AppState, id: &str, req: Request) -> Response {
    let (parts, params) = match read_params(req, state).await {
        Ok(value) => value,
        Err(error) => return *error,
    };
    let sessions = &state.exec_ctx.agent_sessions;
    response(sessions.update_store(kind, &owner(&parts.extensions), id, params).await)
}

#[cfg_attr(feature = "openapi", utoipa::path(post, path = "/v1/agents/history_stores", tag = "History stores",
    request_body = HistoryStoreParams, responses((status = 200, description = "Create a history store.", body = HistoryStore)), security(("bearer_auth" = []))
))]
pub(crate) async fn create_history_store(State(state): State<AppState>, req: Request) -> Response {
    create(AgentRecordType::HistoryStore, &state, req).await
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
    let tenant = owner(req.extensions());
    list(AgentRecordType::HistoryStore, &state, query.as_deref(), &tenant).await
}

#[cfg_attr(feature = "openapi", utoipa::path(get, path = "/v1/agents/history_stores/{store_id}", tag = "History stores",
    params(("store_id" = String, Path)), responses((status = 200, description = "Retrieve a history store.", body = HistoryStore)), security(("bearer_auth" = []))
))]
pub(crate) async fn retrieve_history_store(
    State(state): State<AppState>,
    Path(id): Path<String>,
    req: Request,
) -> Response {
    let sessions = &state.exec_ctx.agent_sessions;
    let kind = AgentRecordType::HistoryStore;
    response(sessions.retrieve_store(kind, &owner(req.extensions()), &id).await)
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
    update(AgentRecordType::HistoryStore, &state, &id, req).await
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

#[cfg_attr(feature = "openapi", utoipa::path(post, path = "/v1/agents/memory_stores", tag = "Memory stores",
    request_body = HistoryStoreParams, responses((status = 200, description = "Create a memory store.", body = HistoryStore)), security(("bearer_auth" = []))
))]
pub(crate) async fn create_memory_store(State(state): State<AppState>, req: Request) -> Response {
    create(AgentRecordType::MemoryStore, &state, req).await
}

#[cfg_attr(feature = "openapi", utoipa::path(get, path = "/v1/agents/memory_stores", tag = "Memory stores",
    params(("limit" = Option<u32>, Query, minimum = 1, maximum = 100), ("page" = Option<String>, Query)),
    responses((status = 200, description = "Memory stores, oldest first. Continue with next.", body = HistoryPage<HistoryStore>)), security(("bearer_auth" = []))
))]
pub(crate) async fn list_memory_stores(
    State(state): State<AppState>,
    RawQuery(query): RawQuery,
    req: Request,
) -> Response {
    let tenant = owner(req.extensions());
    list(AgentRecordType::MemoryStore, &state, query.as_deref(), &tenant).await
}

#[cfg_attr(feature = "openapi", utoipa::path(get, path = "/v1/agents/memory_stores/{store_id}", tag = "Memory stores",
    params(("store_id" = String, Path)), responses((status = 200, description = "Retrieve a memory store.", body = HistoryStore)), security(("bearer_auth" = []))
))]
pub(crate) async fn retrieve_memory_store(
    State(state): State<AppState>,
    Path(id): Path<String>,
    req: Request,
) -> Response {
    let sessions = &state.exec_ctx.agent_sessions;
    let kind = AgentRecordType::MemoryStore;
    response(sessions.retrieve_store(kind, &owner(req.extensions()), &id).await)
}

#[cfg_attr(feature = "openapi", utoipa::path(post, path = "/v1/agents/memory_stores/{store_id}", tag = "Memory stores",
    params(("store_id" = String, Path)), request_body = HistoryStoreParams,
    responses((status = 200, description = "Rename a store or replace its metadata.", body = HistoryStore)), security(("bearer_auth" = []))
))]
pub(crate) async fn update_memory_store(
    State(state): State<AppState>,
    Path(id): Path<String>,
    req: Request,
) -> Response {
    update(AgentRecordType::MemoryStore, &state, &id, req).await
}
