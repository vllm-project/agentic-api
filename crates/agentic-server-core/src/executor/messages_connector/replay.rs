//! Typed connector history lowering and mixed-call continuation validation.
use crate::executor::error::{ExecutorError, ExecutorResult};
use crate::executor::messages_round::RoundBlockKind;
use crate::tool::ToolRegistry;
use crate::types::io::input::internal_mcp_tool_name;
use crate::types::messages::GatewayToolMap;
use crate::types::messages::content::KnownContentBlock;
use crate::types::messages::parameters::RequestField;
use crate::types::messages::tool_call::MessagesToolCall;
use serde::Deserialize;
use serde_json::Value;
use std::collections::{HashMap, HashSet};

pub(in crate::executor) fn normalize_replayed_mcp(raw: &mut Value, registry: &ToolRegistry) -> ExecutorResult<()> {
    let available_tools = raw["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|tool| tool["name"].as_str().map(str::to_owned))
        .collect::<HashSet<_>>();
    let Some(messages) = raw["messages"].as_array_mut() else {
        return Ok(());
    };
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
        let Some(blocks) = message["content"].as_array_mut() else {
            normalized.push(message);
            continue;
        };
        let blocks = std::mem::take(blocks);
        if blocks.is_empty() {
            normalized.push(message);
            continue;
        }
        let original_role = message["role"].as_str().unwrap_or_default().to_owned();
        let mut segment_role = original_role.as_str();
        let mut segment = Vec::new();
        for mut block in blocks {
            if block["type"] == "tool_search_tool_result"
                && let Some(references) = block["content"]["tool_references"].as_array_mut()
            {
                // Hosted search references must resolve to current definitions.
                // Removing a stale reference does not remove the historical call or output.
                references.retain(|reference| {
                    reference["type"] != "tool_reference"
                        || reference["tool_name"]
                            .as_str()
                            .is_some_and(|name| available_tools.contains(name))
                });
            }
            // Preserve the chronology: assistant calls, user outputs, then the
            // assistant's answer or next calls. Do not move the answer before its outputs.
            let is_mcp_result = normalize_replayed_mcp_block(&mut block, registry, &mut names)?;
            let role = if is_mcp_result { "user" } else { original_role.as_str() };
            if role != segment_role && !segment.is_empty() {
                normalized.push(replay_segment(&message, segment_role, std::mem::take(&mut segment)));
            }
            segment_role = role;
            segment.push(block);
        }
        normalized.push(replay_segment(&message, segment_role, segment));
    }
    *messages = normalized;
    Ok(())
}

fn replay_segment(message: &Value, role: &str, blocks: Vec<Value>) -> Value {
    let mut segment = message.clone();
    segment["role"] = Value::String(role.to_owned());
    segment["content"] = Value::Array(blocks);
    segment
}

fn normalize_replayed_mcp_block(
    block: &mut Value,
    registry: &ToolRegistry,
    names: &mut HashMap<String, (String, String)>,
) -> ExecutorResult<bool> {
    if !matches!(block["type"].as_str(), Some("mcp_tool_use" | "mcp_tool_result")) {
        return Ok(false);
    }
    let parsed = KnownContentBlock::deserialize(&*block).map_err(ExecutorError::JsonError)?;
    let (lowered, result) = match parsed {
        KnownContentBlock::McpToolUse {
            id,
            name,
            server_name,
            input,
            cache_control,
            extra,
        } => {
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
        KnownContentBlock::McpToolResult {
            tool_use_id,
            is_error,
            content,
            cache_control,
            extra,
        } => (
            KnownContentBlock::ToolResult {
                tool_use_id,
                is_error: RequestField::Value(is_error),
                content: RequestField::Value(content),
                cache_control,
                extra,
            },
            true,
        ),
        _ => return Ok(false),
    };
    *block = serde_json::to_value(lowered).map_err(ExecutorError::JsonError)?;
    Ok(result)
}

/// Recognize an unresolved mixed turn before replay normalization loses MCP identity.
/// Historical completed calls never become execution grants.
pub(in crate::executor) fn pending_mcp_calls(
    raw: &Value,
    registry: &ToolRegistry,
    map: &GatewayToolMap,
) -> ExecutorResult<Vec<MessagesToolCall>> {
    let Some(messages) = raw["messages"].as_array() else {
        return Ok(Vec::new());
    };
    let mut pending = HashMap::new();
    let mut seen = HashSet::new();
    for (index, message) in messages.iter().enumerate() {
        for block in message["content"].as_array().into_iter().flatten() {
            match block["type"].as_str() {
                Some("mcp_tool_use") => {
                    let call = KnownContentBlock::deserialize(block).map_err(|_| invalid_pending_continuation())?;
                    let KnownContentBlock::McpToolUse {
                        id, name, server_name, ..
                    } = &call
                    else {
                        return Err(invalid_pending_continuation());
                    };
                    if message["role"] != "assistant"
                        || id.is_empty()
                        || name.is_empty()
                        || server_name.is_empty()
                        || !seen.insert(id.clone())
                    {
                        return Err(invalid_pending_continuation());
                    }
                    pending.insert(id.clone(), (index, call));
                }
                Some("mcp_tool_result") => {
                    let KnownContentBlock::McpToolResult { tool_use_id, .. } =
                        KnownContentBlock::deserialize(block).map_err(|_| invalid_pending_continuation())?
                    else {
                        return Err(invalid_pending_continuation());
                    };
                    pending.remove(&tool_use_id);
                }
                _ => {}
            }
        }
    }
    if pending.is_empty() {
        return Ok(Vec::new());
    }
    let assistant_index = messages.len().checked_sub(2).ok_or_else(invalid_pending_continuation)?;
    if pending.values().any(|(index, _)| *index != assistant_index)
        || messages[assistant_index]["role"] != "assistant"
        || messages[assistant_index + 1]["role"] != "user"
    {
        return Err(invalid_pending_continuation());
    }
    let assistant = messages[assistant_index]["content"]
        .as_array()
        .ok_or_else(invalid_pending_continuation)?;
    let results = messages[assistant_index + 1]["content"]
        .as_array()
        .ok_or_else(invalid_pending_continuation)?;
    validate_mixed_client_results(assistant, results, &seen, registry, map)?;
    // Preserve model order. Only unresolved calls are resolved against current executable bindings.
    let mut calls = Vec::with_capacity(pending.len());
    for block in assistant {
        if let Some((_, call)) = block["id"].as_str().and_then(|id| pending.remove(id)) {
            let KnownContentBlock::McpToolUse {
                id,
                name,
                server_name,
                input,
                ..
            } = call
            else {
                return Err(invalid_pending_continuation());
            };
            let params = registry.mcp_tool_by_identity(&server_name, &name).ok_or_else(|| {
                ExecutorError::InvalidRequest(
                    "pending MCP tool must remain enabled in the continuation request".to_owned(),
                )
            })?;
            calls.push(MessagesToolCall {
                id,
                name: params.internal_name.clone(),
                input: Ok(input),
            });
        }
    }
    Ok(calls)
}

/// A mixed turn can resume only after every client call has one matching output.
fn validate_mixed_client_results(
    assistant: &[Value],
    results: &[Value],
    mcp_ids: &HashSet<String>,
    registry: &ToolRegistry,
    map: &GatewayToolMap,
) -> ExecutorResult<()> {
    let mut clients = HashSet::new();
    for block in assistant.iter().filter(|block| block["type"] == "tool_use") {
        let KnownContentBlock::ToolUse { id, name, .. } =
            KnownContentBlock::deserialize(block).map_err(|_| invalid_pending_continuation())?
        else {
            return Err(invalid_pending_continuation());
        };
        if name.is_empty() {
            return Err(invalid_pending_continuation());
        }
        if RoundBlockKind::classify(block, registry, map) == RoundBlockKind::ClientTool
            && (id.is_empty() || mcp_ids.contains(&id) || !clients.insert(id))
        {
            return Err(invalid_pending_continuation());
        }
    }
    if clients.is_empty() || results.len() != clients.len() {
        return Err(invalid_pending_continuation());
    }
    for result in results {
        let KnownContentBlock::ToolResult { tool_use_id, .. } =
            KnownContentBlock::deserialize(result).map_err(|_| invalid_pending_continuation())?
        else {
            return Err(invalid_pending_continuation());
        };
        if !clients.remove(&tool_use_id) {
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
        let mut raw = json!({"messages":[{"role":"assistant", "provider_message":true, "content":[
            {"type":"mcp_tool_use", "id":"call", "server_name":"s", "name":"echo",
                "input":{"nested":[1,true]}, "cache_control":{"type":"ephemeral"}},
            {"type":"mcp_tool_result", "tool_use_id":"call", "is_error":false,
                "content":[{"type":"text","text":"ok","provider_text":true}], "provider_result":42}
        ]}]});
        let registry = ToolRegistry::default();
        normalize_replayed_mcp(&mut raw, &registry).unwrap();
        assert_eq!(raw["messages"][0]["role"], "assistant");
        assert_eq!(raw["messages"][1]["role"], "user");
        let call = &raw["messages"][0]["content"][0];
        assert_eq!(call["type"], "tool_use");
        assert_eq!(call["input"], json!({"nested":[1,true]}));
        assert_eq!(call["cache_control"], json!({"type":"ephemeral"}));
        assert!(!registry.is_gateway_owned_name(call["name"].as_str().unwrap()));
        let result = &raw["messages"][1]["content"][0];
        assert_eq!(result["type"], "tool_result");
        assert_eq!(result["provider_result"], 42);
        assert_eq!(result["content"][0]["provider_text"], true);
        assert_eq!(raw["messages"][1]["provider_message"], true);
    }
}
