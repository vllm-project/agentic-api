use axum::Extension;
use axum::extract::{Path, Request, State};
use axum::response::{IntoResponse, Response};

use agentic_core::executor::ExecutorError;
use agentic_core::types::conversations::ConversationMetadata;
use agentic_core::types::request_response::{RejectedValue, UnsupportedParameterError};
#[cfg(feature = "openapi")]
use agentic_core::types::{ConversationResponse, CreateConversationRequest};
use agentic_core::types::{DeletedResponse, InOutItem, RequestField, UpdateConversationRequest};

use super::super::common::{executor_error_response, extract_json, read_bytes, read_json};
use super::super::tenant::tenant_for;
use crate::app::AppState;
use crate::auth::AuthenticatedPrincipal;

/// Decodes `POST /v1/conversations` in a single pass so an explicit
/// `"store": false` can be rejected without re-parsing the body or adding
/// `store` to the public `OpenAPI` `CreateConversationRequest` schema.
#[derive(Default, serde::Deserialize)]
struct CreateConversationPayload {
    /// Detection only: Sessions history cannot be selected through conversation creation.
    #[serde(default)]
    session_id: RequestField<RejectedValue>,
    /// Conversations contain items; tool declarations belong to execution requests.
    #[serde(default)]
    tools: RequestField<RejectedValue>,
    #[serde(default)]
    store: Option<serde_json::Value>,
    #[serde(default)]
    metadata: Option<ConversationMetadata>,
    #[serde(default)]
    items: Option<Vec<InOutItem>>,
}

/// Create a new conversation with optional metadata and initial items.
#[cfg_attr(feature = "openapi", utoipa::path(
    post,
    path = "/v1/conversations",
    request_body(content = Option<CreateConversationRequest>, content_type = "application/json"),
    responses(
        (status = 200, description = "Conversation created", body = ConversationResponse),
        (status = 400, description = "Invalid request"),
    ),
    security(("bearer_auth" = [])),
    tag = "conversations",
))]
pub async fn create_conversation(State(state): State<AppState>, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let tenant = tenant_for(parts.extensions.get());
    let bytes = match read_bytes(body, state.max_request_body_size).await {
        Ok(b) => b,
        Err(e) => return e,
    };

    let payload: CreateConversationPayload = if bytes.is_empty() {
        CreateConversationPayload::default()
    } else {
        match extract_json(&bytes) {
            Ok(payload) => payload,
            Err(error) => return error,
        }
    };

    if !payload.session_id.is_missing() {
        return executor_error_response(UnsupportedParameterError::UnknownParameter("session_id").into());
    }
    if !payload.tools.is_missing() {
        return executor_error_response(UnsupportedParameterError::UnknownParameter("tools").into());
    }
    if payload.store.as_ref().and_then(serde_json::Value::as_bool) == Some(false) {
        return executor_error_response(ExecutorError::InvalidRequest("conversations require store=true".into()));
    }

    match state
        .exec_ctx
        .conv_handler
        .create(
            &tenant,
            &payload.metadata.unwrap_or_default(),
            &payload.items.unwrap_or_default(),
        )
        .await
    {
        Ok(conversation) => axum::Json(conversation).into_response(),
        Err(error) => executor_error_response(error),
    }
}

/// Retrieve a conversation by ID.
#[cfg_attr(feature = "openapi", utoipa::path(
    get,
    path = "/v1/conversations/{conversation_id}",
    params(
        ("conversation_id" = String, Path, description = "Conversation ID")
    ),
    responses(
        (status = 200, description = "Conversation retrieved", body = ConversationResponse),
        (status = 404, description = "Conversation not found"),
    ),
    security(("bearer_auth" = [])),
    tag = "conversations",
))]
pub async fn retrieve_conversation(
    State(state): State<AppState>,
    Path(conversation_id): Path<String>,
    principal: Option<Extension<AuthenticatedPrincipal>>,
) -> Response {
    let tenant = tenant_for(principal.as_deref());
    match state.exec_ctx.conv_handler.retrieve(&tenant, &conversation_id).await {
        Ok(conversation) => axum::Json(conversation).into_response(),
        Err(error) => executor_error_response(error),
    }
}

/// Update a conversation's metadata.
#[cfg_attr(feature = "openapi", utoipa::path(
    post,
    path = "/v1/conversations/{conversation_id}",
    params(
        ("conversation_id" = String, Path, description = "Conversation ID")
    ),
    request_body = UpdateConversationRequest,
    responses(
        (status = 200, description = "Conversation updated", body = ConversationResponse),
        (status = 404, description = "Conversation not found"),
    ),
    security(("bearer_auth" = [])),
    tag = "conversations",
))]
pub async fn update_conversation(
    State(state): State<AppState>,
    Path(conversation_id): Path<String>,
    principal: Option<Extension<AuthenticatedPrincipal>>,
    req: Request,
) -> Response {
    let tenant = tenant_for(principal.as_deref());
    let request: UpdateConversationRequest = match read_json(req.into_body(), state.max_request_body_size).await {
        Ok(r) => r,
        Err(e) => return e,
    };

    match state
        .exec_ctx
        .conv_handler
        .update_metadata(&tenant, &conversation_id, request.metadata)
        .await
    {
        Ok(conversation) => axum::Json(conversation).into_response(),
        Err(error) => executor_error_response(error),
    }
}

/// Delete a conversation by ID.
#[cfg_attr(feature = "openapi", utoipa::path(
    delete,
    path = "/v1/conversations/{conversation_id}",
    params(
        ("conversation_id" = String, Path, description = "Conversation ID")
    ),
    responses(
        (status = 200, description = "Conversation deleted", body = DeletedResponse),
        (status = 404, description = "Conversation not found"),
    ),
    security(("bearer_auth" = [])),
    tag = "conversations",
))]
pub async fn delete_conversation(
    State(state): State<AppState>,
    Path(conversation_id): Path<String>,
    principal: Option<Extension<AuthenticatedPrincipal>>,
) -> Response {
    let tenant = tenant_for(principal.as_deref());
    match state.exec_ctx.conv_handler.delete(&tenant, &conversation_id).await {
        Ok(()) => {
            let response = DeletedResponse::conversation(conversation_id);
            axum::Json(response).into_response()
        }
        Err(error) => executor_error_response(error),
    }
}
