//! Messages connector discovery, upstream declaration normalization, and replay lowering.
mod replay;
use crate::executor::error::{ExecutorError, ExecutorResult};
use crate::executor::response_budget::ExecutorResponseBudget;
use crate::executor::{ExecutionContext, MessagesRequestContext, ParsedMessagesRequest};
use crate::tool::registry::MAX_MCP_DISCOVERY_BYTES;
use crate::tool::{ToolDeclaration, ToolError, ToolRegistry, registry_tools};
use crate::types::messages::content::KnownContentBlock;
use crate::types::messages::parameters::{McpServer, RequestField};
use crate::types::messages::tools::MessagesToolFields;
use crate::types::messages::{ContentBlock, MessageContent, MessageParam, ToolParam};
use crate::utils::common::serialize_to_value;
pub(super) use replay::{normalize_replayed_mcp, pending_mcp_calls};
use serde_json::Value;
use std::collections::HashSet;

/// Whether this request opts into local MCP execution or only replays completed local calls.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ConnectorMode {
    Passthrough,
    ReplayOnly,
    Local,
}

impl ConnectorMode {
    fn classify(has_toolset: bool, has_servers: bool, has_history: impl FnOnce() -> bool) -> Self {
        if has_toolset {
            Self::Local
        } else if !has_servers && has_history() {
            Self::ReplayOnly
        } else {
            Self::Passthrough
        }
    }

    pub(super) fn from_typed(tools: Option<&[ToolParam]>, has_servers: bool, messages: &[MessageParam]) -> Self {
        let has_toolset = tools
            .into_iter()
            .flatten()
            .any(|tool| matches!(tool, ToolParam::McpToolset(_)));
        Self::classify(has_toolset, has_servers, || {
            messages.iter().any(|message| {
                matches!(&message.content, MessageContent::Blocks(blocks) if blocks.iter().any(|block| {
                    matches!(
                        block,
                        ContentBlock::Known(KnownContentBlock::McpToolUse { .. } | KnownContentBlock::McpToolResult { .. })
                    )
                }))
            })
        })
    }

    /// A pre-admission routing probe for provider-owned or malformed input.
    pub(super) fn probe_raw(raw: &Value) -> Self {
        let has_toolset = raw["tools"]
            .as_array()
            .is_some_and(|tools| tools.iter().any(|tool| tool["type"] == "mcp_toolset"));
        Self::classify(has_toolset, has_raw_mcp_servers(raw), || has_raw_mcp_history(raw))
    }
}

pub(super) fn has_raw_mcp_servers(raw: &Value) -> bool {
    match raw.get("mcp_servers") {
        None | Some(Value::Null) => false,
        Some(Value::Array(servers)) => !servers.is_empty(),
        Some(_) => true,
    }
}

fn has_raw_mcp_history(raw: &Value) -> bool {
    raw["messages"].as_array().is_some_and(|messages| {
        messages.iter().any(|message| {
            message["content"].as_array().is_some_and(|blocks| {
                blocks
                    .iter()
                    .any(|block| matches!(block["type"].as_str(), Some("mcp_tool_use" | "mcp_tool_result")))
            })
        })
    })
}

/// Normalize the same declarations and replay history used by Messages without requiring generation fields.
///
/// # Errors
/// Returns local declaration, discovery, replay, and resource-admission failures before forwarding.
pub async fn prepare_messages_count_tokens(
    body: &[u8],
    exec_ctx: &ExecutionContext,
) -> ExecutorResult<Option<Vec<u8>>> {
    let Some(parsed) = ParsedMessagesRequest::parse_count_tokens(body, &exec_ctx.messages_upstream_server_tools)?
    else {
        return Ok(None);
    };
    let mut ctx = MessagesRequestContext::for_count_tokens(parsed, &exec_ctx.messages_upstream_server_tools)?;
    let registry = ctx.prepare_registry(exec_ctx).await?;
    ctx.replay_server_tool_blocks(exec_ctx.messages_result_key()?, &registry)?;
    ctx.prepared_count_tokens_body()
}

/// Shared registry admission for generation and token counting. Only local toolsets grant MCP execution.
pub(super) async fn prepare_registry(
    mode: ConnectorMode,
    raw: &mut Value,
    declared_tools: Option<&Vec<ToolParam>>,
    servers: Option<&[McpServer]>,
    exec_ctx: &ExecutionContext,
) -> ExecutorResult<ToolRegistry> {
    let map = &exec_ctx.messages_gateway_tools;
    let mut tools = registry_tools(
        declared_tools,
        map,
        &exec_ctx.messages_upstream_server_tools,
        if mode == ConnectorMode::Local {
            servers.unwrap_or_default()
        } else {
            &[]
        },
    )?;
    let mut executors = exec_ctx.gateway_executors.clone();
    let budget =
        ExecutorResponseBudget::with_limit(MAX_MCP_DISCOVERY_BYTES.min(exec_ctx.responses_config.max_retained_bytes));
    let registry = ToolRegistry::build_with_handlers_guarded(
        &mut tools,
        &mut executors,
        None,
        |bytes| budget.consume(bytes),
        || exec_ctx.gateway_scheduler_policy.acquire_materialization_permit(),
    )
    .await?;
    if mode == ConnectorMode::Local {
        validate_connector_discovery(&registry)?;
        normalize_connector(raw, declared_tools.map_or(&[], Vec::as_slice), &tools)?;
    }
    Ok(registry)
}

pub(super) fn validate_connector_discovery(registry: &ToolRegistry) -> ExecutorResult<()> {
    if let Some(failed) = registry.mcp_list_tool_items().find(|item| item.error.is_some()) {
        // Remote errors can include credentials; expose only the declared server identity.
        return Err(ToolError::Execution(format!(
            "MCP connector discovery failed for server '{}'",
            failed.server_label
        ))
        .into());
    }
    Ok(())
}

/// Expand connector declarations without changing history. Native server-tool
/// replay must retain each call/result pair in its original assistant message;
/// MCP history is lowered only after that replay has completed.
pub(super) fn normalize_connector(
    raw: &mut Value,
    declared_tools: &[ToolParam],
    tools: &[ToolDeclaration],
) -> ExecutorResult<()> {
    if let Some(body) = raw.as_object_mut() {
        body.remove("mcp_servers");
    }
    let upstream_tools = raw["tools"]
        .as_array_mut()
        .ok_or_else(|| ExecutorError::InvalidRequest("MCP connector requires tools".to_owned()))?;
    let mut has_hosted_search = false;
    for tool in declared_tools {
        if let Some(fields) = tool.fields().filter(|_| tool.is_hosted_tool_search()) {
            if fields.defer_loading()? == Some(true) {
                return Err(ExecutorError::InvalidRequest(
                    "the hosted tool search tool cannot be deferred".to_owned(),
                ));
            }
            has_hosted_search = true;
        }
    }
    let mut names = declared_tools
        .iter()
        .filter_map(|tool| tool.name().map(str::to_owned))
        .collect::<HashSet<_>>();
    let mut catalogs = tools.iter().filter_map(|tool| match tool {
        ToolDeclaration::Mcp(param) => Some((tool, param)),
        _ => None,
    });
    let mut expanded = Vec::new();
    let mut originals = std::mem::take(upstream_tools).into_iter();
    for declaration in declared_tools {
        let wire = originals.next().ok_or_else(|| {
            ToolError::Execution("Messages tool projection does not match typed declarations".to_owned())
        })?;
        let ToolParam::McpToolset(declaration) = declaration else {
            expanded.push(wire);
            continue;
        };
        let (catalog, param) = catalogs
            .next()
            .filter(|(_, param)| param.server_label == declaration.mcp_server_name)
            .ok_or_else(|| {
                ToolError::Execution("MCP toolset discovery order does not match declarations".to_owned())
            })?;
        let mut functions = catalog.to_function_tools().into_iter();
        // One toolset breakpoint belongs at the end of its enabled catalog,
        // keeping surrounding client tools and other toolsets in their original order.
        let last = param.discovered_tools.len().checked_sub(1);
        let mut cache_control = declaration.cache_control.clone();
        if last.is_none() && cache_control.as_ref().is_some() {
            return Err(ExecutorError::InvalidRequest(
                "cache_control on an empty MCP toolset has no upstream cache boundary".to_owned(),
            ));
        }
        for (index, discovered) in param.discovered_tools.iter().enumerate() {
            if !names.insert(discovered.internal_name.clone()) {
                return Err(ExecutorError::InvalidRequest(
                    "discovered MCP name conflicts with a declared Messages tool".to_owned(),
                ));
            }
            let deferred = declaration.defer_loading(&discovered.tool_name);
            if deferred && !has_hosted_search {
                return Err(ExecutorError::InvalidRequest(
                    "deferred MCP tools require an upstream-hosted tool search declaration".to_owned(),
                ));
            }
            let function = functions
                .next()
                .filter(|function| function.name == discovered.internal_name)
                .ok_or_else(|| ToolError::Execution("MCP normalization order does not match discovery".to_owned()))?;
            let mut fields = MessagesToolFields::from(function);
            if deferred {
                fields.defer();
            }
            fields.cache_control = if Some(index) == last {
                std::mem::take(&mut cache_control)
            } else {
                RequestField::Missing
            };
            let tool = ToolParam::Function(fields);
            expanded.push(serialize_to_value(&tool).map_err(ExecutorError::JsonError)?);
        }
        if functions.next().is_some() {
            return Err(ToolError::Execution("MCP normalization produced an unmatched tool".to_owned()).into());
        }
    }
    if catalogs.next().is_some() || originals.next().is_some() {
        return Err(ToolError::Execution("MCP discovery produced an unmatched declaration".to_owned()).into());
    }
    *upstream_tools = expanded;
    Ok(())
}
