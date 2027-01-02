//! Explicit request-scoped tool preparation after public rehydration.

use crate::executor::error::{ExecutorError, ExecutorResult};
use crate::executor::rehydrate::apply_effective_settings;
use crate::executor::request::{ExecutionContext, RequestContext};
use crate::tool::{McpDiscoveryState, ToolSearchHandler, ToolSearchState};
use crate::types::request_response::RequestPayload;
use crate::types::tools::ResponsesTool;

/// Validate a rehydrated request and prepare the shared inference/tool path.
pub(super) async fn prepare_execution(
    ctx: RequestContext,
    exec: &ExecutionContext,
    controlled: bool,
) -> ExecutorResult<(RequestContext, Option<ToolSearchState>)> {
    if controlled
        && (!ctx.original_request.stream
            || !ctx.enriched_request.multi_agent_enabled()
            || ctx.original_request.input.has_compaction_trigger())
    {
        return Err(ExecutorError::InvalidRequest(
            "run control requires streaming multi-agent inference".into(),
        ));
    }
    // Fail before any tool preparation or response event if the model can't be given this input:
    // a missing referenced file returns its JSON 404 and a mismatched file type its 400 first.
    let files = exec.file_handler.resolve(&ctx.enriched_request.input).await?;
    ctx.enriched_request.input.normalized_model_input(&[], &files)?;
    let (ctx, tools) = prepare_request_tools(ctx)?;
    // Fails before a stream reports success or a background job is queued; MCP names are checked once a turn
    // discovers them. A multi-agent run checks each agent once its searched tools are loaded, before its first event;
    // a compaction turn runs no agent, so it is checked here.
    if ctx.original_request.input.has_compaction_trigger() || !ctx.enriched_request.multi_agent_enabled() {
        ctx.validate_function_tool_choice(McpDiscoveryState::PreDiscovery)?;
    } else {
        // An MCP server label needs no agent's tools, so it is checked before any MCP listing here too.
        ctx.enriched_request.validate_mcp_tool_choice_servers()?;
    }
    // Resolve file-search resources before a streaming response can report success.
    for tool in ctx.enriched_request.tools.iter().flatten() {
        if let ResponsesTool::FileSearch(params) = tool {
            exec.gateway_executors.file_search_handler().prepare(params).await?;
        }
    }
    Ok((ctx, tools))
}

/// Prepare the tool-search projection for a fully rehydrated public request.
///
/// Compaction may remove the call/output pair that records which deferred definitions were loaded; the metadata
/// rehydration loaded for the continued turn still records them, so preparation reads no storage.
///
/// # Errors
/// Returns an error when the public tool-search history or effective tool selection is invalid.
pub(crate) fn prepare_request_tools(
    mut ctx: RequestContext,
) -> ExecutorResult<(RequestContext, Option<ToolSearchState>)> {
    if ctx.enriched_request.multi_agent_enabled() {
        // Each agent prepares its own search view from its canonical checkpoint.
        return Ok((ctx, None));
    }
    let restored_loaded_tools = restored_loaded_tools(&mut ctx);
    let restore_only_declared = ctx.original_request.tools.is_some();
    let state =
        ToolSearchHandler::prepare_request(&mut ctx.enriched_request, &restored_loaded_tools, restore_only_declared)?;
    Ok((ctx, state))
}

/// The request a generating turn would lower, including the definitions its tool search loaded, for a turn that does
/// not generate to check its `tool_choice` against. The turn's own request keeps its public tools and input; a
/// compacted conversation turn has its stored settings applied, as [`prepare_request_tools`] applies them.
///
/// # Errors
/// Returns an error when the public tool-search history or effective tool selection is invalid.
pub(crate) fn prepared_tool_view(ctx: &mut RequestContext) -> ExecutorResult<RequestPayload> {
    let restored_loaded_tools = restored_loaded_tools(ctx);
    let mut view = ctx.enriched_request.clone();
    ToolSearchHandler::prepare_request(&mut view, &restored_loaded_tools, ctx.original_request.tools.is_some())?;
    Ok(view)
}

fn restored_loaded_tools(ctx: &mut RequestContext) -> Vec<ResponsesTool> {
    if !ctx.enriched_request.input.contains_compaction() {
        return Vec::new();
    }
    let Some(loaded) = ctx
        .checkpoint
        .as_ref()
        .and_then(|checkpoint| checkpoint.metadata.tool_search_loaded_tools.clone())
    else {
        return Vec::new();
    };
    // A response continuation already applied its parent's settings during rehydration; a conversation turn
    // applies them only when compaction made it depend on the loaded definitions.
    if ctx.original_request.conversation.is_some()
        && let Some(checkpoint) = ctx.checkpoint.take()
    {
        apply_effective_settings(ctx, &checkpoint.metadata);
        ctx.checkpoint = Some(checkpoint);
    }
    loaded
}

#[cfg(test)]
mod tests {

    use super::*;
    use crate::storage::{ResponseCheckpoint, ResponseMetadata};
    use crate::types::request_response::RequestPayload;

    #[test]
    fn compacted_session_restores_loaded_tools_without_durable_storage() {
        let loaded: ResponsesTool = serde_json::from_value(serde_json::json!({
            "type": "function", "name": "weather", "parameters": {"type": "object"}
        }))
        .unwrap();
        // The session parent as rehydration records it: not durable, history not kept on the checkpoint.
        let checkpoint = ResponseCheckpoint {
            response_id: Some("resp_parent".to_owned()),
            metadata: ResponseMetadata {
                tool_search_loaded_tools: Some(vec![loaded.clone()]),
                ..ResponseMetadata::default()
            },
            ..ResponseCheckpoint::default()
        };
        let request: RequestPayload = serde_json::from_value(serde_json::json!({
            "model": "test", "store": false, "previous_response_id": "resp_parent",
            "input": [{"type": "compaction", "id": "cmp_1", "encrypted_content": "summary"}]
        }))
        .unwrap();
        let mut ctx = RequestContext {
            multi_agent_tree: None,
            original_request: request.clone(),
            enriched_request: request,
            new_input_items: Vec::new(),
            response_id: "resp_child".to_owned(),
            tenant_id: "default_tenant".to_owned(),
            conversation_id: None,
            checkpoint: Some(checkpoint),
            continuation: None,
            approved_mcp_calls: None,
        };
        let restored = restored_loaded_tools(&mut ctx);
        assert_eq!(serde_json::to_value(restored).unwrap(), serde_json::json!([loaded]));
    }
}
