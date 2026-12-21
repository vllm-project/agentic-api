//! HTTP transport for conversation item CRUD.

use axum::Extension;
use axum::extract::{Path, RawQuery, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};

use agentic_core::types::CreateItemRequest;
use agentic_core::types::io::ItemInclude;
#[cfg(feature = "openapi")]
use agentic_core::types::{ConversationResponse, InOutItem, ListItemsResponse};

use super::super::common::{error_response, executor_error_response, read_json};
use super::super::tenant::tenant_for;
use super::items::{IncludeQuery, ListItemsQuery};
use crate::app::AppState;
use crate::auth::AuthenticatedPrincipal;

#[cfg_attr(feature = "openapi", utoipa::path(
    post,
    path = "/v1/conversations/{conversation_id}/items",
    params(
        ("conversation_id" = String, Path, description = "Conversation ID")
    ),
    request_body = CreateItemRequest,
    responses(
        (status = 200, description = "Items created", body = ListItemsResponse),
        (status = 400, description = "Invalid request"),
        (status = 404, description = "Conversation not found"),
    ),
    security(("bearer_auth" = [])),
    tag = "conversations",
))]
pub async fn create_item(State(state): State<AppState>, Path(conversation_id): Path<String>, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let tenant = tenant_for(parts.extensions.get());
    let request: CreateItemRequest = match read_json(body, state.max_request_body_size).await {
        Ok(request) => request,
        Err(error) => return error,
    };

    match state
        .exec_ctx
        .conv_handler
        .create_items(&tenant, &conversation_id, request.items)
        .await
    {
        Ok(response) => IncludeQuery::parse(parts.uri.query()).response(response),
        Err(e) => executor_error_response(e),
    }
}

#[cfg_attr(feature = "openapi", utoipa::path(
    get,
    path = "/v1/conversations/{conversation_id}/items",
    params(
        ("conversation_id" = String, Path, description = "Conversation ID"),
        ListItemsQuery
    ),
    responses(
        (status = 200, description = "Items retrieved", body = ListItemsResponse),
        (status = 404, description = "Conversation not found"),
    ),
    security(("bearer_auth" = [])),
    tag = "conversations",
))]
pub async fn list_items(
    State(state): State<AppState>,
    Path(conversation_id): Path<String>,
    principal: Option<Extension<AuthenticatedPrincipal>>,
    RawQuery(raw): RawQuery,
) -> Response {
    let tenant = tenant_for(principal.as_deref());
    let query = match ListItemsQuery::parse(raw.as_deref()) {
        Ok(query) => query,
        Err(error) => return *error,
    };
    // ItemLimit validates the upper bound; conversations also require a nonzero limit.
    if query.limit.get() == 0 {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "limit must be between 1 and 100",
        );
    }
    // These expansions are present in the stored public items.
    if query.include.is_some_and(|include| {
        !matches!(
            include,
            ItemInclude::MessageOutputTextLogprobs
                | ItemInclude::FileSearchCallResults
                | ItemInclude::ComputerCallOutputImageUrl
        )
    }) {
        return error_response(StatusCode::BAD_REQUEST, "invalid_request", "unsupported include value");
    }

    match state
        .exec_ctx
        .conv_handler
        .list_items(&tenant, &conversation_id, query.page())
        .await
    {
        Ok(response) => IncludeQuery::from(query.include).response(response),
        Err(e) => executor_error_response(e),
    }
}

#[cfg_attr(feature = "openapi", utoipa::path(
    get,
    path = "/v1/conversations/{conversation_id}/items/{item_id}",
    params(
        ("conversation_id" = String, Path, description = "Conversation ID"),
        ("item_id" = String, Path, description = "Item ID")
    ),
    responses(
        (status = 200, description = "Item retrieved", body = InOutItem),
        (status = 404, description = "Item or conversation not found"),
    ),
    security(("bearer_auth" = [])),
    tag = "conversations",
))]
pub async fn retrieve_item(
    State(state): State<AppState>,
    Path((conversation_id, item_id)): Path<(String, String)>,
    principal: Option<Extension<AuthenticatedPrincipal>>,
    RawQuery(query): RawQuery,
) -> Response {
    let tenant = tenant_for(principal.as_deref());
    match state
        .exec_ctx
        .conv_handler
        .retrieve_item(&tenant, &conversation_id, &item_id)
        .await
    {
        Ok(response) => IncludeQuery::parse(query.as_deref()).response(response),
        Err(e) => executor_error_response(e),
    }
}

#[cfg_attr(feature = "openapi", utoipa::path(
    delete,
    path = "/v1/conversations/{conversation_id}/items/{item_id}",
    params(
        ("conversation_id" = String, Path, description = "Conversation ID"),
        ("item_id" = String, Path, description = "Item ID")
    ),
    responses(
        (status = 200, description = "Item deleted", body = ConversationResponse),
        (status = 404, description = "Item or conversation not found"),
    ),
    security(("bearer_auth" = [])),
    tag = "conversations",
))]
pub async fn delete_item(
    State(state): State<AppState>,
    Path((conversation_id, item_id)): Path<(String, String)>,
    principal: Option<Extension<AuthenticatedPrincipal>>,
) -> Response {
    let tenant = tenant_for(principal.as_deref());
    match state
        .exec_ctx
        .conv_handler
        .delete_item(&tenant, &conversation_id, &item_id)
        .await
    {
        Ok(conversation) => axum::Json(conversation).into_response(),
        Err(e) => executor_error_response(e),
    }
}
