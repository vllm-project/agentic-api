//! Session list query parsing and resource presentation.

use std::collections::BTreeMap;

use axum::Json;
use axum::extract::{Path, RawQuery, Request, State};
use axum::response::{IntoResponse, Response};
use serde::Serialize;

use agentic_core::executor::modes::agent_sessions::{SessionError, SessionResult};
use agentic_core::types::agent_sessions::requests::SessionRequestError;
#[cfg(feature = "openapi")]
use agentic_core::types::agent_sessions::{SessionItem, SessionResource, SessionSubagent, SessionTurn};
use agentic_core::types::file_search::ListResponse;

use super::{error_response, owner};
use crate::app::AppState;

struct Page {
    scope: PageScope,
    limit: usize,
    ascending: bool,
    after: Option<String>,
    metadata: BTreeMap<String, String>,
}

/// Child item pagination has its own cursor errors and accepts unrecognized query fields.
enum PageScope {
    Resource(&'static str),
    SubagentItems,
    Subagents,
}

impl Page {
    fn parse(query: Option<&str>, scope: PageScope) -> SessionResult<Self> {
        let mut page = Self {
            scope,
            limit: 20,
            ascending: false,
            after: None,
            metadata: BTreeMap::new(),
        };
        for (key, value) in url::form_urlencoded::parse(query.unwrap_or_default().as_bytes()) {
            match key.as_ref() {
                "limit" => {
                    let limit: i64 = value.parse().map_err(|_| {
                        let message = match page.scope {
                            PageScope::Resource(_) => "Invalid integer for 'limit'.",
                            PageScope::SubagentItems | PageScope::Subagents => "Invalid type for 'limit': expected an integer, but got a string value that could not be converted into an integer.",
                        };
                        SessionRequestError::invalid(message, Some("limit"))
                    })?;
                    if !(1..=100).contains(&limit) {
                        let bound = if limit < 1 {
                            "below minimum value. Expected a value >= 1"
                        } else {
                            "above maximum value. Expected a value <= 100"
                        };
                        return Err(SessionRequestError::invalid(
                            format!("Invalid 'limit': integer {bound}, but got {limit} instead."),
                            Some("limit"),
                        )
                        .into());
                    }
                    page.limit = usize::try_from(limit).map_err(|_| SessionError::Unavailable)?;
                }
                "order" => {
                    page.ascending = match value.as_ref() {
                        "asc" => true,
                        "desc" => false,
                        _ => {
                            return Err(SessionRequestError::invalid(
                                format!("Invalid value: '{value}'. Supported values are: 'asc' and 'desc'."),
                                Some("order"),
                            )
                            .into());
                        }
                    }
                }
                "after" => page.after = Some(value.into_owned()),
                key if key.starts_with("metadata[") && key.ends_with(']') => {
                    page.metadata.insert(key[9..key.len() - 1].into(), value.into_owned());
                }
                _ if matches!(page.scope, PageScope::SubagentItems | PageScope::Subagents) => {}
                _ => {
                    return Err(SessionRequestError::invalid(
                        format!("Unsupported query parameter: '{key}'."),
                        Some(&key),
                    )
                    .into());
                }
            }
        }
        Ok(page)
    }

    fn response<T: Serialize>(self, mut data: Vec<T>, id: impl Fn(&T) -> &str) -> Response {
        if !self.ascending {
            data.reverse();
        }
        let start = if let Some(after) = self.after {
            let Some(index) = data.iter().position(|value| id(value) == after) else {
                return error_response(match self.scope {
                    PageScope::Resource(kind) => SessionError::NotFound { kind, id: after },
                    PageScope::Subagents => SessionRequestError::invalid("Invalid resource ID in `after`", None).into(),
                    PageScope::SubagentItems => {
                        SessionRequestError::invalid("Invalid session item ID in `after`", None).into()
                    }
                });
            };
            index + 1
        } else {
            0
        };
        let has_more = data.len().saturating_sub(start) > self.limit;
        let data: Vec<T> = data.into_iter().skip(start).take(self.limit).collect();
        Json(ListResponse {
            object: "list".into(),
            first_id: data.first().map(|value| id(value).to_owned()),
            last_id: data.last().map(|value| id(value).to_owned()),
            data,
            has_more,
        })
        .into_response()
    }
}

#[cfg_attr(feature = "openapi", utoipa::path(get, path = "/v1/agents/sessions", tag = "Agents sessions", params(("limit" = Option<u32>, Query, minimum = 1, maximum = 100),("order" = Option<String>, Query, description = "asc or desc; defaults to desc"),("after" = Option<String>, Query)),
    responses((status = 200, description = "Stored session resource page", body = ListResponse<SessionResource>)), security(("bearer_auth" = []))
))]
pub(crate) async fn sessions(State(state): State<AppState>, RawQuery(query): RawQuery, req: Request) -> Response {
    let page = match Page::parse(query.as_deref(), PageScope::Resource("session")) {
        Ok(page) => page,
        Err(error) => return error_response(error),
    };
    match state.exec_ctx.agent_sessions.list(&owner(req.extensions())).await {
        Ok(mut sessions) => {
            sessions.retain(|session| {
                page.metadata
                    .iter()
                    .all(|(key, value)| session.metadata.get(key) == Some(value.as_str()))
            });
            page.response(sessions, |session| &session.id)
        }
        Err(error) => error_response(error),
    }
}

#[cfg_attr(feature = "openapi", utoipa::path(get, path = "/v1/agents/sessions/{id}/turns", tag = "Agents sessions", params(("id" = String, Path),("limit" = Option<u32>, Query, minimum = 1, maximum = 100),("order" = Option<String>, Query, description = "asc or desc; defaults to desc"),("after" = Option<String>, Query)),
    responses((status = 200, description = "Stored session resource page", body = ListResponse<SessionTurn>)), security(("bearer_auth" = []))
))]
pub(crate) async fn turns(
    State(state): State<AppState>,
    Path(id): Path<String>,
    RawQuery(query): RawQuery,
    req: Request,
) -> Response {
    let page = match Page::parse(query.as_deref(), PageScope::Resource("turn")) {
        Ok(page) => page,
        Err(error) => return error_response(error),
    };
    match state.exec_ctx.agent_sessions.turns(&owner(req.extensions()), &id).await {
        Ok(turns) => page.response(turns, |turn| &turn.id),
        Err(error) => error_response(error),
    }
}

#[cfg_attr(feature = "openapi", utoipa::path(get, path = "/v1/agents/sessions/{id}/turns/{turn_id}", tag = "Agents sessions", params(("id" = String, Path),("turn_id" = String, Path)),
    responses((status = 200, description = "Stored session resource page", body = SessionTurn)), security(("bearer_auth" = []))
))]
pub(crate) async fn turn(
    State(state): State<AppState>,
    Path((id, turn_id)): Path<(String, String)>,
    req: Request,
) -> Response {
    match state
        .exec_ctx
        .agent_sessions
        .turn(&owner(req.extensions()), &id, &turn_id)
        .await
    {
        Ok(turn) => Json(turn).into_response(),
        Err(error) => error_response(error),
    }
}

#[cfg_attr(feature = "openapi", utoipa::path(get, path = "/v1/agents/sessions/{id}/items", tag = "Agents sessions", params(("id" = String, Path),("limit" = Option<u32>, Query, minimum = 1, maximum = 100),("order" = Option<String>, Query, description = "asc or desc; defaults to desc"),("after" = Option<String>, Query)),
    responses((status = 200, description = "Stored session resource page", body = ListResponse<SessionItem>)), security(("bearer_auth" = []))
))]
pub(crate) async fn items(
    State(state): State<AppState>,
    Path(id): Path<String>,
    RawQuery(query): RawQuery,
    req: Request,
) -> Response {
    list_items(&state, &owner(req.extensions()), &id, None, query.as_deref()).await
}

#[cfg_attr(feature = "openapi", utoipa::path(get, path = "/v1/agents/sessions/{id}/turns/{turn_id}/items", tag = "Agents sessions", params(("id" = String, Path),("turn_id" = String, Path),("limit" = Option<u32>, Query, minimum = 1, maximum = 100),("order" = Option<String>, Query, description = "asc or desc; defaults to desc"),("after" = Option<String>, Query)),
    responses((status = 200, description = "Stored session resource page", body = ListResponse<SessionItem>)), security(("bearer_auth" = []))
))]
pub(crate) async fn turn_items(
    State(state): State<AppState>,
    Path((id, turn_id)): Path<(String, String)>,
    RawQuery(query): RawQuery,
    req: Request,
) -> Response {
    let tenant = owner(req.extensions());
    match state.exec_ctx.agent_sessions.turn(&tenant, &id, &turn_id).await {
        Ok(turn) if turn.subagent_id.is_some() => {
            return error_response(SessionError::NotFound {
                kind: "resource",
                id: turn_id,
            });
        }
        Err(error) => return error_response(error),
        _ => {}
    }
    list_items(&state, &tenant, &id, Some(&turn_id), query.as_deref()).await
}

async fn list_items(state: &AppState, tenant: &str, id: &str, turn: Option<&str>, query: Option<&str>) -> Response {
    let page = match Page::parse(query, PageScope::Resource("item")) {
        Ok(page) => page,
        Err(error) => return error_response(error),
    };
    match state.exec_ctx.agent_sessions.items(tenant, id).await {
        Ok(mut items) => {
            items.retain(|item| turn.is_none_or(|turn| item.turn_id == turn));
            page.response(items, |item| &item.id)
        }
        Err(error) => error_response(error),
    }
}

#[cfg_attr(feature = "openapi", utoipa::path(get, path = "/v1/agents/sessions/{id}/subagents/{subagent_id}/items", tag = "Agents sessions", params(("id" = String, Path),("subagent_id" = String, Path),("limit" = Option<u32>, Query, minimum = 1, maximum = 100),("order" = Option<String>, Query),("after" = Option<String>, Query)),
    responses((status = 200, description = "Subagent history", body = ListResponse<SessionItem>)), security(("bearer_auth" = []))
))]
pub(crate) async fn subagent_items(
    State(state): State<AppState>,
    Path((id, subagent)): Path<(String, String)>,
    RawQuery(query): RawQuery,
    req: Request,
) -> Response {
    list_subagent_items(&state, &owner(req.extensions()), &id, &subagent, None, query.as_deref()).await
}

#[cfg_attr(feature = "openapi", utoipa::path(get, path = "/v1/agents/sessions/{id}/subagents/{subagent_id}/turns/{turn_id}/items", tag = "Agents sessions", params(("id" = String, Path),("subagent_id" = String, Path),("turn_id" = String, Path),("limit" = Option<u32>, Query, minimum = 1, maximum = 100),("order" = Option<String>, Query),("after" = Option<String>, Query)),
    responses((status = 200, description = "Subagent turn history", body = ListResponse<SessionItem>)), security(("bearer_auth" = []))
))]
pub(crate) async fn subagent_turn_items(
    State(state): State<AppState>,
    Path((id, subagent, turn)): Path<(String, String, String)>,
    RawQuery(query): RawQuery,
    req: Request,
) -> Response {
    list_subagent_items(
        &state,
        &owner(req.extensions()),
        &id,
        &subagent,
        Some(&turn),
        query.as_deref(),
    )
    .await
}

async fn list_subagent_items(
    state: &AppState,
    tenant: &str,
    id: &str,
    subagent: &str,
    turn: Option<&str>,
    query: Option<&str>,
) -> Response {
    let page = match Page::parse(query, PageScope::SubagentItems) {
        Ok(page) => page,
        Err(error) => return error_response(error),
    };
    match state
        .exec_ctx
        .agent_sessions
        .subagent_items(tenant, id, subagent, turn)
        .await
    {
        Ok(items) => page.response(items, |item| &item.id),
        Err(error) => error_response(error),
    }
}

#[cfg_attr(feature = "openapi", utoipa::path(get, path = "/v1/agents/sessions/{id}/subagents", tag = "Agents sessions", params(("id" = String, Path),("limit" = Option<u32>, Query, minimum = 1, maximum = 100),("order" = Option<String>, Query),("after" = Option<String>, Query)),
    responses((status = 200, description = "Session subagent page", body = ListResponse<SessionSubagent>)), security(("bearer_auth" = []))
))]
pub(crate) async fn subagents(
    State(state): State<AppState>,
    Path(id): Path<String>,
    RawQuery(query): RawQuery,
    req: Request,
) -> Response {
    let page = match Page::parse(query.as_deref(), PageScope::Subagents) {
        Ok(page) => page,
        Err(error) => return error_response(error),
    };
    match state
        .exec_ctx
        .agent_sessions
        .subagents(&owner(req.extensions()), &id)
        .await
    {
        Ok(agents) => page.response(agents, |agent| &agent.id),
        Err(error) => error_response(error),
    }
}
