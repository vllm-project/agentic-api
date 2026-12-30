//! HTTP transport for managed agent sessions.

pub(crate) mod notes;
pub(crate) mod pages;
pub(crate) mod stores;

use std::sync::Arc;

#[cfg(feature = "openapi")]
use agentic_core::types::agent_sessions::SessionResource;
use axum::Json;
use axum::extract::{Path, RawQuery, Request, State};
use axum::response::{IntoResponse, Response};
use http::{Extensions, StatusCode, request::Parts};
use rand::distributions::{Alphanumeric, DistString};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Deserializer, Error as JsonError, Value};

use agentic_core::executor::modes::agent_sessions::{SessionError, SessionSubscription};
use agentic_core::proxy::{ProxyAuth, upstream_request_headers};
use agentic_core::types::agent_sessions::events::CreateSessionEvents;
use agentic_core::types::agent_sessions::requests::SessionRequestError;
use agentic_core::types::agent_sessions::tools::{AgentHistory, AgentMcp, AgentMemory, AgentWebSearch};
use agentic_core::types::agent_sessions::{AgentsRequestPayload, SessionEvent, UpdateSession};
use agentic_core::types::session_id::ScopedSessionId;
use agentic_core::types::tools::FunctionToolParam;

use super::super::common::{read_bytes, sse_response};
use super::session_identity::session_tenant;
use crate::app::AppState;

fn owner(extensions: &Extensions) -> String {
    ScopedSessionId::new(session_tenant(extensions), "agents")
        .as_str()
        .to_owned()
}

#[derive(Serialize)]
struct ErrorEnvelope {
    error: SessionRequestError,
}

fn error_response(error: SessionError) -> Response {
    let (status, error) = match error {
        SessionError::Request(error) => (StatusCode::BAD_REQUEST, error),
        SessionError::NotFound { .. } => (
            StatusCode::NOT_FOUND,
            SessionRequestError {
                kind: "not_found_error".into(),
                code: Some("not_found_error".into()),
                message: match &error {
                    SessionError::NotFound {
                        kind: "history store", ..
                    } => "History store not found.".into(),
                    SessionError::NotFound {
                        kind: "memory store", ..
                    } => "Memory store not found.".into(),
                    SessionError::NotFound {
                        kind: "memory note", ..
                    } => "Memory note not found.".into(),
                    _ => error.to_string(),
                },
                param: None,
            },
        ),
        SessionError::Conflict => (
            StatusCode::CONFLICT,
            SessionRequestError::invalid(error.to_string(), None),
        ),
        SessionError::NoteChanged => (
            StatusCode::CONFLICT,
            SessionRequestError {
                kind: "conflict_error".into(),
                code: Some("conflict_error".into()),
                message: error.to_string(),
                param: None,
            },
        ),
        SessionError::Failed => (
            StatusCode::CONFLICT,
            SessionRequestError {
                kind: "conflict_error".into(),
                code: Some("session_failed".into()),
                message: error.to_string(),
                param: None,
            },
        ),
        error => {
            tracing::warn!(%error, "managed session request failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                SessionRequestError {
                    kind: "server_error".into(),
                    code: Some("server_error".into()),
                    message: "Session request failed.".into(),
                    param: None,
                },
            )
        }
    };
    (status, Json(ErrorEnvelope { error })).into_response()
}

async fn read<T: DeserializeOwned>(req: Request, state: &AppState) -> Result<(Parts, T), Box<Response>> {
    let (parts, body) = req.into_parts();
    let bytes = read_bytes(body, state.max_request_body_size).await.map_err(Box::new)?;
    decode(&bytes).map(|value| (parts, value))
}

fn decode<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, Box<Response>> {
    let mut decoder = Deserializer::from_slice(bytes);
    let value = serde_path_to_error::deserialize(&mut decoder).map_err(|error| {
        let path = error.path().to_string();
        let message = error.inner().to_string();
        let rejection = if let Some(field) = message
            .strip_prefix("missing field `")
            .and_then(|rest| rest.split('`').next())
        {
            let param = if path == "." {
                field.to_owned()
            } else {
                format!("{path}.{field}")
            };
            SessionRequestError {
                kind: "invalid_request_error".into(),
                code: Some("missing_required_parameter".into()),
                message: format!("Missing required parameter: '{param}'."),
                param: Some(param),
            }
        } else {
            tool_field_error(bytes, &path)
                .or_else(|| wire_error(&path, &message))
                .or_else(|| invalid_tool_kind(&path, &message))
                .unwrap_or_else(|| SessionRequestError::invalid(message, None))
        };
        Box::new(error_response(rejection.into()))
    })?;
    decoder.end().map_err(|error| {
        Box::new(error_response(
            SessionRequestError::invalid(error.to_string(), None).into(),
        ))
    })?;
    Ok(value)
}

/// Serde's internally tagged enums lose the field path inside their variant. On rejection only,
/// diagnose the same derived payload type directly so errors identify the actual tool field.
fn tool_field_error(bytes: &[u8], path: &str) -> Option<SessionRequestError> {
    fn diagnose<T: DeserializeOwned>(tool: Value, path: &str) -> Option<SessionRequestError> {
        let error = serde_path_to_error::deserialize::<_, T>(tool).err()?;
        let field = error.path().to_string();
        let message = error.inner().to_string();
        if field == "." || !message.starts_with("invalid type: ") {
            return None;
        }
        wire_error(&format!("{path}.{field}"), &message)
    }
    let index = path
        .strip_prefix("agent.tools[")?
        .strip_suffix(']')?
        .parse::<usize>()
        .ok()?;
    let body: Value = serde_json::from_slice(bytes).ok()?;
    let mut tool = body.pointer(&format!("/agent/tools/{index}"))?.clone();
    let kind = tool.as_object_mut()?.remove("type")?;
    match kind.as_str()? {
        "function" => diagnose::<FunctionToolParam>(tool, path),
        "web_search" => diagnose::<AgentWebSearch>(tool, path),
        "mcp" => diagnose::<AgentMcp>(tool, path),
        "history" => diagnose::<AgentHistory>(tool, path),
        "memory" => diagnose::<AgentMemory>(tool, path),
        _ => None,
    }
}

fn wire_error(path: &str, message: &str) -> Option<SessionRequestError> {
    if let Some(field) = message
        .strip_prefix("unknown field `")
        .and_then(|rest| rest.split('`').next())
    {
        let param = if path == "." {
            field.into()
        } else {
            format!("{path}.{field}")
        };
        return Some(SessionRequestError {
            kind: "invalid_request_error".into(),
            code: Some("unknown_parameter".into()),
            message: format!("Unknown parameter: '{param}'."),
            param: Some(param),
        });
    }
    let invalid = message.strip_prefix("invalid type: ")?;
    let (actual, expected) = invalid.split_once(", expected ")?;
    let actual = if actual.starts_with("integer") {
        "an integer"
    } else if actual.starts_with("boolean") {
        "a boolean"
    } else if actual.starts_with("floating point") {
        "a number"
    } else if actual.starts_with("string") {
        "a string"
    } else if actual == "sequence" {
        "an array"
    } else if actual == "map" {
        "an object"
    } else if actual == "null" || actual == "unit" {
        "null"
    } else {
        return None;
    };
    let expected = if path == "metadata" {
        "an object with string keys and string values"
    } else if expected.starts_with("a string") {
        "a string"
    } else if expected.starts_with("i64") {
        "an integer"
    } else if path == "agent.tools" && expected.starts_with("a sequence") {
        "an array of objects"
    } else if expected.starts_with("an object") || expected.starts_with("a map") || expected.starts_with("struct ") {
        "an object"
    } else {
        return None;
    };
    let label = if path == "." {
        "Invalid type".into()
    } else {
        format!("Invalid type for '{path}'")
    };
    Some(SessionRequestError {
        kind: "invalid_request_error".into(),
        code: Some("invalid_type".into()),
        message: format!("{label}: expected {expected}, but got {actual} instead."),
        param: (path != ".").then(|| path.into()),
    })
}

fn invalid_tool_kind(path: &str, message: &str) -> Option<SessionRequestError> {
    let (index, field) = path.strip_prefix("agent.tools[")?.split_once(']')?;
    if !matches!(field, "" | ".type") {
        return None;
    }
    index.parse::<usize>().ok()?;
    let kind = message.strip_prefix("unknown variant `")?.split('`').next()?;
    // The provider's wire kinds include capabilities outside this environment-free implementation.
    let supported = [
        "function",
        "tool_search",
        "programmatic_tool_calling",
        "mcp",
        "web_search",
        "computer_use",
        "automations",
        "memory",
        "history",
    ];
    let param = format!("agent.tools[{index}].type");
    if supported.contains(&kind) {
        return Some(SessionRequestError {
            kind: "invalid_request_error".into(),
            code: Some("unsupported_value".into()),
            message: format!("Session tool '{kind}' is not supported yet."),
            param: Some(param),
        });
    }
    Some(SessionRequestError {
        kind: "invalid_request_error".into(),
        code: Some("invalid_value".into()),
        message: format!(
            "Invalid value: '{kind}'. Supported values are: 'function', 'tool_search', 'programmatic_tool_calling', 'mcp', 'web_search', 'computer_use', 'automations', 'memory', and 'history'."
        ),
        param: Some(param),
    })
}

#[derive(Serialize)]
struct StreamEvent<'a> {
    #[serde(flatten)]
    event: &'a SessionEvent,
    #[serde(skip_serializing_if = "Option::is_none")]
    obfuscation: Option<String>,
}

fn encode_event(event: &SessionEvent, obfuscate: bool) -> Result<String, JsonError> {
    let mut envelope = StreamEvent {
        event,
        obfuscation: obfuscate.then(String::new),
    };
    let json = serde_json::to_string(&envelope)?;
    if obfuscate {
        // OpenAI captures pad compact event JSON to a multiple of sixteen bytes.
        let padding = (16 - json.len() % 16) % 16;
        envelope.obfuscation = Some(Alphanumeric.sample_string(&mut rand::thread_rng(), padding));
        serde_json::to_string(&envelope)
    } else {
        Ok(json)
    }
}

fn stream(mut subscription: SessionSubscription, obfuscate: bool) -> Response {
    sse_response(Box::pin(async_stream::stream! {
        while let Some(event) = subscription.next().await {
            match encode_event(event.as_ref(), obfuscate) {
                Ok(json) => yield format!("event: {}\ndata: {json}\n\n", event.data.event_type()),
                Err(error) => { tracing::warn!(%error, "cannot serialize session event"); break; }
            }
        }
    }))
}

#[cfg_attr(feature = "openapi", utoipa::path(post, path = "/v1/agents/sessions", tag = "Agents sessions", request_body = AgentsRequestPayload,
    responses((status = 201, description = "Create a session with no execution environment. Set stream=true for SSE.", body = SessionResource)), security(("bearer_auth" = []))
))]
pub(crate) async fn create(State(state): State<AppState>, req: Request) -> Response {
    let (parts, request) = match read::<AgentsRequestPayload>(req, &state).await {
        Ok(value) => value,
        Err(error) => return *error,
    };
    let tenant = owner(&parts.extensions);
    let headers = upstream_request_headers(&parts.headers, &state.proxy_state.config, ProxyAuth::OpenAiBearer);
    let obfuscate = request
        .stream_options
        .as_ref()
        .is_none_or(|options| options.include_obfuscation);
    match state
        .exec_ctx
        .agent_sessions
        .create(tenant, request, Arc::clone(&state.exec_ctx), headers)
        .await
    {
        Ok((session, subscription)) => {
            let mut response = subscription.map_or_else(
                || Json(session).into_response(),
                |subscription| stream(subscription, obfuscate),
            );
            *response.status_mut() = StatusCode::CREATED;
            response
        }
        Err(error) => error_response(error),
    }
}

#[cfg_attr(feature = "openapi", utoipa::path(get, path = "/v1/agents/sessions/{id}", tag = "Agents sessions",  params(("id" = String, Path, description = "Session ID")),
    responses((status = 200, description = "Retrieve a managed session.", body = SessionResource)), security(("bearer_auth" = []))
))]
pub(crate) async fn retrieve(State(state): State<AppState>, Path(id): Path<String>, req: Request) -> Response {
    match state
        .exec_ctx
        .agent_sessions
        .retrieve(&owner(req.extensions()), &id)
        .await
    {
        Ok(session) => Json(session).into_response(),
        Err(error) => error_response(error),
    }
}

#[cfg_attr(feature = "openapi", utoipa::path(post, path = "/v1/agents/sessions/{id}", tag = "Agents sessions", request_body = UpdateSession, params(("id" = String, Path, description = "Session ID")),
    responses((status = 200, description = "Update mutable agent settings and metadata.", body = SessionResource)), security(("bearer_auth" = []))
))]
pub(crate) async fn update(State(state): State<AppState>, Path(id): Path<String>, req: Request) -> Response {
    let (parts, request) = match read::<UpdateSession>(req, &state).await {
        Ok(value) => value,
        Err(error) => return *error,
    };
    match state
        .exec_ctx
        .agent_sessions
        .update(&owner(&parts.extensions), &id, request)
        .await
    {
        Ok(session) => Json(session).into_response(),
        Err(error) => error_response(error),
    }
}

#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub(crate) struct DeletedSession {
    id: String,
    object: &'static str,
    deleted: bool,
}

#[cfg_attr(feature = "openapi", utoipa::path(delete, path = "/v1/agents/sessions/{id}", tag = "Agents sessions",  params(("id" = String, Path, description = "Session ID")),
    responses((status = 200, description = "Delete a session and its history.", body = DeletedSession)), security(("bearer_auth" = []))
))]
pub(crate) async fn delete(State(state): State<AppState>, Path(id): Path<String>, req: Request) -> Response {
    match state
        .exec_ctx
        .agent_sessions
        .delete(&owner(req.extensions()), &id)
        .await
    {
        Ok(()) => Json(DeletedSession {
            id,
            object: "agent.session.deleted",
            deleted: true,
        })
        .into_response(),
        Err(error) => error_response(error),
    }
}

#[cfg_attr(feature = "openapi", utoipa::path(get, path = "/v1/agents/sessions/{id}/events", tag = "Agents sessions",  params(("id" = String, Path, description = "Session ID")),
    responses((status = 200, description = "Subscribe to live session events. Earlier events are not replayed.", body = String, content_type = "text/event-stream")), security(("bearer_auth" = []))
))]
pub(crate) async fn events(
    State(state): State<AppState>,
    Path(id): Path<String>,
    RawQuery(query): RawQuery,
    req: Request,
) -> Response {
    let mut obfuscate = true;
    for (key, value) in url::form_urlencoded::parse(query.as_deref().unwrap_or_default().as_bytes()) {
        if key == "include_obfuscation" {
            match value.as_ref() {
                "true" => obfuscate = true,
                "false" => obfuscate = false,
                _ => {
                    return error_response(
                        SessionRequestError::invalid(
                            "include_obfuscation must be a boolean",
                            Some("include_obfuscation"),
                        )
                        .into(),
                    );
                }
            }
        }
    }
    match state
        .exec_ctx
        .agent_sessions
        .subscribe(
            &owner(req.extensions()),
            &id,
            state.exec_ctx.responses_config.max_stream_event_bytes,
        )
        .await
    {
        Ok(subscription) => stream(subscription, obfuscate),
        Err(error) => error_response(error),
    }
}

#[cfg_attr(feature = "openapi", utoipa::path(post, path = "/v1/agents/sessions/{id}/events", tag = "Agents sessions", request_body = CreateSessionEvents, params(("id" = String, Path, description = "Session ID")),
    responses((status = 202, description = "Submit messages, cancellation, or client tool results. Idempotency-Key acknowledges retries.")), security(("bearer_auth" = []))
))]
pub(crate) async fn submit(State(state): State<AppState>, Path(id): Path<String>, req: Request) -> Response {
    let (parts, request) = match read::<CreateSessionEvents>(req, &state).await {
        Ok(value) => value,
        Err(error) => return *error,
    };
    let tenant = owner(&parts.extensions);
    let headers = upstream_request_headers(&parts.headers, &state.proxy_state.config, ProxyAuth::OpenAiBearer);
    match state
        .exec_ctx
        .agent_sessions
        .submit(
            tenant,
            &id,
            request,
            Arc::clone(&state.exec_ctx),
            headers,
            parts
                .headers
                .get("idempotency-key")
                .and_then(|value| value.to_str().ok()),
        )
        .await
    {
        Ok(()) => StatusCode::ACCEPTED.into_response(),
        Err(error) => error_response(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentic_core::types::agent_sessions::SessionEventData;
    use serde_json::Value;

    #[test]
    fn stream_padding_matches_recorded_openai_boundaries() {
        let event = SessionEvent::new(SessionEventData::TextDelta {
            session_id: "sess_test".into(),
            turn_id: "turn_test".into(),
            item_id: "msg_test".into(),
            output_index: 0,
            content_index: 0,
            delta: "héllo".into(),
        });
        let padded = encode_event(&event, true).unwrap();
        assert_eq!(padded.len() % 16, 0);
        let padded: Value = serde_json::from_str(&padded).unwrap();
        assert!(
            padded["obfuscation"]
                .as_str()
                .unwrap()
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric())
        );
        let unpadded: Value = serde_json::from_str(&encode_event(&event, false).unwrap()).unwrap();
        assert!(unpadded.get("obfuscation").is_none());
        assert_eq!(padded["event_id"], unpadded["event_id"]);
        assert_eq!(padded["delta"], "héllo");
    }
}
