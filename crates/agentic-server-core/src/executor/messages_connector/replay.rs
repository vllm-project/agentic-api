//! Typed connector history lowering and mixed-call continuation validation.
use crate::executor::error::{ExecutorError, ExecutorResult};
use crate::tool::ToolRegistry;
use crate::tool::messages::GatewayToolMap;
use crate::tool::messages::RoundBlockKind;
use crate::types::io::input::internal_mcp_tool_name;
use crate::types::messages::content::{ContentBlock, KnownContentBlock};
use crate::types::messages::parameters::RequestField;
use crate::types::messages::request::{MessageContent, MessageParam};
use crate::types::messages::tool_call::MessagesToolCall;
use serde_json::Value;
use std::collections::{HashMap, HashSet};

pub(in crate::executor) fn normalize_replayed_mcp(
    messages: &mut Vec<MessageParam>,
    upstream_tools: Option<&Vec<Value>>,
    registry: &ToolRegistry,
) -> ExecutorResult<()> {
    let available_tools: HashSet<&str> = upstream_tools
        .into_iter()
        .flatten()
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    let mut normalized = Vec::with_capacity(messages.len());
    let mut names = registry
        .mcp_tools()
        .map(|params| {
            (
                params.internal_name.clone(),
                (params.server_label.clone(), params.tool_name.clone()),
            )
        })
        .collect();
    for mut message in std::mem::take(messages) {
        let MessageContent::Blocks(blocks) = &mut message.content else {
            normalized.push(message);
            continue;
        };
        let mut segment_role = message.role.as_str();
        let mut segment = Vec::with_capacity(blocks.len());
        for block in std::mem::take(blocks) {
            // Preserve call/output order when a public assistant message also holds
            // MCP outputs, which the inference provider expects in a user message.
            let (block, is_result) = normalize_replayed_mcp_block(block, registry, &mut names, &available_tools)?;
            let role = if is_result { "user" } else { &message.role };
            if role != segment_role && !segment.is_empty() {
                normalized.push(MessageParam {
                    role: segment_role.to_owned(),
                    content: MessageContent::Blocks(std::mem::take(&mut segment)),
                    extra: message.extra.clone(),
                });
            }
            segment_role = role;
            segment.push(block);
        }
        if segment_role != message.role {
            "user".clone_into(&mut message.role);
        }
        message.content = MessageContent::Blocks(segment);
        normalized.push(message);
    }
    *messages = normalized;
    Ok(())
}

fn normalize_replayed_mcp_block(
    block: ContentBlock,
    registry: &ToolRegistry,
    names: &mut HashMap<String, (String, String)>,
    available_tools: &HashSet<&str>,
) -> ExecutorResult<(ContentBlock, bool)> {
    let (lowered, result) = match block {
        ContentBlock::Known(KnownContentBlock::McpToolUse {
            id,
            name,
            server_name,
            input,
            cache_control,
            extra,
        }) => {
            if id.is_empty() || name.is_empty() || server_name.is_empty() {
                return Err(ExecutorError::InvalidRequest(
                    "replayed MCP call requires id, server_name and name".to_owned(),
                ));
            }
            // Replaying an old call does not grant execution permission.
            let internal = registry.mcp_tool_by_identity(&server_name, &name).map_or_else(
                || internal_mcp_tool_name(&server_name, &name, names),
                |params| params.internal_name.clone(),
            );
            (
                KnownContentBlock::ToolUse {
                    id,
                    name: internal,
                    input: RequestField::Value(Value::Object(input)),
                    cache_control,
                    extra,
                },
                false,
            )
        }
        ContentBlock::Known(KnownContentBlock::McpToolResult {
            tool_use_id,
            is_error,
            content,
            cache_control,
            extra,
        }) => (
            KnownContentBlock::ToolResult {
                tool_use_id,
                is_error: RequestField::Value(is_error.unwrap_or(false)),
                content: RequestField::Value(content),
                cache_control,
                extra,
            },
            true,
        ),
        ContentBlock::Provider(mut provider) if provider.kind == "tool_search_tool_result" => {
            // Old names no longer exposed by the current declarations cannot be referenced.
            if let Some(references) = provider
                .fields
                .get_mut("content")
                .and_then(|content| content.get_mut("tool_references"))
                .and_then(Value::as_array_mut)
            {
                references.retain(|reference| {
                    reference["type"] != "tool_reference"
                        || reference["tool_name"]
                            .as_str()
                            .is_some_and(|name| available_tools.contains(name))
                });
            }
            return Ok((ContentBlock::Provider(provider), false));
        }
        other => return Ok((other, false)),
    };
    Ok((ContentBlock::Known(lowered), result))
}

/// Recognize an unresolved mixed turn before replay normalization loses MCP identity.
/// Historical completed calls never become execution grants.
pub(in crate::executor) fn pending_mcp_calls(
    messages: &[MessageParam],
    registry: &ToolRegistry,
    map: &GatewayToolMap,
) -> ExecutorResult<Vec<MessagesToolCall>> {
    let mut pending = HashMap::new();
    let mut seen = HashSet::new();
    for (index, message) in messages.iter().enumerate() {
        let MessageContent::Blocks(blocks) = &message.content else {
            continue;
        };
        for block in blocks {
            match block {
                ContentBlock::Known(KnownContentBlock::McpToolUse {
                    id, name, server_name, ..
                }) => {
                    if message.role != "assistant"
                        || id.is_empty()
                        || name.is_empty()
                        || server_name.is_empty()
                        || !seen.insert(id.as_str())
                    {
                        return Err(invalid_pending_continuation());
                    }
                    pending.insert(id.as_str(), index);
                }
                ContentBlock::Known(KnownContentBlock::McpToolResult { tool_use_id, .. }) => {
                    pending.remove(tool_use_id.as_str());
                }
                _ => {}
            }
        }
    }
    if pending.is_empty() {
        return Ok(Vec::new());
    }
    let assistant_index = messages.len().checked_sub(2).ok_or_else(invalid_pending_continuation)?;
    let assistant_turn = &messages[assistant_index];
    let user_turn = &messages[assistant_index + 1];
    if pending.values().any(|index| *index != assistant_index)
        || assistant_turn.role != "assistant"
        || user_turn.role != "user"
    {
        return Err(invalid_pending_continuation());
    }
    let (MessageContent::Blocks(assistant), MessageContent::Blocks(results)) =
        (&assistant_turn.content, &user_turn.content)
    else {
        return Err(invalid_pending_continuation());
    };
    validate_mixed_client_results(assistant, results, &seen, registry, map)?;
    // Preserve model order. Only unresolved calls are resolved against current executable bindings.
    let mut calls = Vec::with_capacity(pending.len());
    for block in assistant {
        if let ContentBlock::Known(KnownContentBlock::McpToolUse {
            id,
            name,
            server_name,
            input,
            ..
        }) = block
            && pending.contains_key(id.as_str())
        {
            let params = registry.mcp_tool_by_identity(server_name, name).ok_or_else(|| {
                ExecutorError::InvalidRequest(
                    "pending MCP tool must remain enabled in the continuation request".to_owned(),
                )
            })?;
            calls.push(MessagesToolCall {
                id: id.clone(),
                name: params.internal_name.clone(),
                input: Ok(input.clone()),
            });
        }
    }
    Ok(calls)
}

/// A mixed turn can resume only after every client call has one matching output.
fn validate_mixed_client_results(
    assistant: &[ContentBlock],
    results: &[ContentBlock],
    mcp_ids: &HashSet<&str>,
    registry: &ToolRegistry,
    map: &GatewayToolMap,
) -> ExecutorResult<()> {
    let mut clients = HashSet::new();
    for block in assistant {
        let ContentBlock::Known(KnownContentBlock::ToolUse { id, name, .. }) = block else {
            continue;
        };
        if name.is_empty() {
            return Err(invalid_pending_continuation());
        }
        if RoundBlockKind::for_tool_name(name, registry, map) == RoundBlockKind::ClientTool
            && (id.is_empty() || mcp_ids.contains(id.as_str()) || !clients.insert(id.as_str()))
        {
            return Err(invalid_pending_continuation());
        }
    }
    if clients.is_empty() || results.len() != clients.len() {
        return Err(invalid_pending_continuation());
    }
    for block in results {
        let ContentBlock::Known(KnownContentBlock::ToolResult { tool_use_id, .. }) = block else {
            return Err(invalid_pending_continuation());
        };
        if !clients.remove(tool_use_id.as_str()) {
            return Err(invalid_pending_continuation());
        }
    }
    Ok(())
}

fn invalid_pending_continuation() -> ExecutorError {
    ExecutorError::InvalidRequest("invalid pending MCP continuation: provide all matching client tool_result blocks immediately after the mixed assistant turn".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn typed_replay_preserves_extensions_and_does_not_grant_execution() {
        let mut messages: Vec<MessageParam> =
            serde_json::from_value(json!([{"role":"assistant", "provider_message":true, "content":[
                {"type":"mcp_tool_use", "id":"call", "server_name":"s", "name":"echo",
                    "input":{"nested":[1,true]}, "cache_control":{"type":"ephemeral"}},
                {"type":"mcp_tool_result", "tool_use_id":"call", "is_error":false,
                    "content":[{"type":"text","text":"ok","provider_text":true}], "provider_result":42}
            ]}]))
            .unwrap();
        let registry = ToolRegistry::default();
        normalize_replayed_mcp(&mut messages, None, &registry).unwrap();
        let raw = serde_json::to_value(messages).unwrap();
        assert_eq!(raw[0]["role"], "assistant");
        assert_eq!(raw[1]["role"], "user");
        let call = &raw[0]["content"][0];
        assert_eq!(call["type"], "tool_use");
        assert_eq!(call["input"], json!({"nested":[1,true]}));
        assert_eq!(call["cache_control"], json!({"type":"ephemeral"}));
        assert!(!registry.is_gateway_owned_name(call["name"].as_str().unwrap()));
        let result = &raw[1]["content"][0];
        assert_eq!(result["type"], "tool_result");
        assert_eq!(result["provider_result"], 42);
        assert_eq!(result["content"][0]["provider_text"], true);
        assert_eq!(raw[1]["provider_message"], true);
    }
}
