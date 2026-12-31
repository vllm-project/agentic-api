//! Memory note routes share Sessions authentication, body limits and errors.

use std::num::IntErrorKind;

use agentic_core::types::agent_sessions::history::HistoryPageRequest;
#[cfg(feature = "openapi")]
use agentic_core::types::agent_sessions::history::HistoryStoreDeleted;
#[cfg(feature = "openapi")]
use agentic_core::types::agent_sessions::memory::MemoryNote;
use agentic_core::types::agent_sessions::memory::{CreateMemoryNote, UpdateMemoryNote};
use agentic_core::types::agent_sessions::requests::SessionRequestError;
#[cfg(feature = "openapi")]
use agentic_core::types::file_search::ListResponse;
use axum::extract::{Path, RawQuery, Request, State};
use axum::response::Response;

use super::stores::response;
use super::{error_response, owner, read};
use crate::app::AppState;

#[cfg_attr(feature = "openapi", utoipa::path(post, path = "/v1/agents/memory_stores/{store_id}/notes", tag = "Memory stores",
    params(("store_id" = String, Path)), request_body = CreateMemoryNote,
    responses((status = 200, description = "Create a note at a path without one.", body = MemoryNote)), security(("bearer_auth" = []))
))]
pub(crate) async fn create_note(State(state): State<AppState>, Path(store): Path<String>, req: Request) -> Response {
    let (parts, params) = match read::<CreateMemoryNote>(req, &state).await {
        Ok(value) => value,
        Err(error) => return *error,
    };
    let sessions = &state.exec_ctx.agent_sessions;
    response(sessions.create_note(&owner(&parts.extensions), &store, params).await)
}

#[cfg_attr(feature = "openapi", utoipa::path(get, path = "/v1/agents/memory_stores/{store_id}/notes", tag = "Memory stores",
    params(("store_id" = String, Path), ("limit" = Option<u32>, Query, minimum = 1, maximum = 100), ("after" = Option<String>, Query)),
    responses((status = 200, description = "Notes without their content. Continue with after=last_id.", body = ListResponse<MemoryNote>)), security(("bearer_auth" = []))
))]
pub(crate) async fn list_notes(
    State(state): State<AppState>,
    Path(store): Path<String>,
    RawQuery(query): RawQuery,
    req: Request,
) -> Response {
    let query = url::form_urlencoded::parse(query.as_deref().unwrap_or_default().as_bytes());
    let after = query.clone().find(|(key, _)| key == "after");
    let after = after.map(|(_, value)| value.into_owned());
    let page = match HistoryPageRequest::parse(query.filter(|(key, _)| key == "limit"), "notes") {
        Ok(page) => page,
        Err(error) => return error_response(error.into()),
    };
    let sessions = &state.exec_ctx.agent_sessions;
    let tenant = owner(req.extensions());
    response(sessions.list_notes(&tenant, &store, &page, after.as_deref()).await)
}

#[cfg_attr(feature = "openapi", utoipa::path(get, path = "/v1/agents/memory_stores/{store_id}/notes/{note_id}", tag = "Memory stores",
    params(("store_id" = String, Path), ("note_id" = String, Path)),
    responses((status = 200, description = "Retrieve a note with its content.", body = MemoryNote)), security(("bearer_auth" = []))
))]
pub(crate) async fn retrieve_note(
    State(state): State<AppState>,
    Path((store, id)): Path<(String, String)>,
    req: Request,
) -> Response {
    let sessions = &state.exec_ctx.agent_sessions;
    response(sessions.retrieve_note(&owner(req.extensions()), &store, &id).await)
}

#[cfg_attr(feature = "openapi", utoipa::path(post, path = "/v1/agents/memory_stores/{store_id}/notes/{note_id}", tag = "Memory stores",
    params(("store_id" = String, Path), ("note_id" = String, Path)), request_body = UpdateMemoryNote,
    responses((status = 200, description = "Replace the content of the expected revision.", body = MemoryNote)), security(("bearer_auth" = []))
))]
pub(crate) async fn update_note(
    State(state): State<AppState>,
    Path((store, id)): Path<(String, String)>,
    req: Request,
) -> Response {
    let (parts, params) = match read::<UpdateMemoryNote>(req, &state).await {
        Ok(value) => value,
        Err(error) => return *error,
    };
    let sessions = &state.exec_ctx.agent_sessions;
    response(
        sessions
            .update_note(&owner(&parts.extensions), &store, &id, params)
            .await,
    )
}

#[cfg_attr(feature = "openapi", utoipa::path(delete, path = "/v1/agents/memory_stores/{store_id}/notes/{note_id}", tag = "Memory stores",
    params(("store_id" = String, Path), ("note_id" = String, Path), ("expected_revision" = i64, Query, minimum = 0)),
    responses((status = 200, description = "Delete the expected revision of a note.", body = HistoryStoreDeleted)), security(("bearer_auth" = []))
))]
pub(crate) async fn delete_note(
    State(state): State<AppState>,
    Path((store, id)): Path<(String, String)>,
    RawQuery(query): RawQuery,
    req: Request,
) -> Response {
    const REVISION: &str = "expected_revision";
    let mut query = url::form_urlencoded::parse(query.as_deref().unwrap_or_default().as_bytes());
    let Some((_, value)) = query.find(|(key, _)| key == REVISION) else {
        let message = format!("Missing required parameter: '{REVISION}'.");
        return error_response(SessionRequestError::invalid(message, Some(REVISION)).into());
    };
    let revision = match value.parse::<i64>() {
        Ok(revision) => revision,
        Err(error) => {
            let message = match error.kind() {
                IntErrorKind::PosOverflow => format!(
                    "Invalid '{REVISION}': integer above maximum value. Expected a value <= {}, but got {value} instead.",
                    i64::MAX
                ),
                IntErrorKind::NegOverflow => format!(
                    "Invalid '{REVISION}': integer below minimum value. Expected a value >= 0, but got {value} instead."
                ),
                _ => format!(
                    "Invalid type for '{REVISION}': expected an integer, but got a string value that could not be converted into an integer."
                ),
            };
            return error_response(SessionRequestError::invalid(message, Some(REVISION)).into());
        }
    };
    let sessions = &state.exec_ctx.agent_sessions;
    let tenant = owner(req.extensions());
    response(sessions.delete_note(&tenant, &store, id, revision).await)
}
