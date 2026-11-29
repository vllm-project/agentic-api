//! Native server tool calls in the client's stream.
//!
//! A native call is shown only when its round runs it, and the round's
//! outcome is known only at its terminal. So once a native call starts, it and
//! every later block of the round are held; the round's end releases them in
//! order, each native call as a `server_tool_use` block (start, one
//! `input_json_delta`, stop) when the round runs its calls, or hidden like any
//! unexecuted gateway call when it does not. The result blocks follow the
//! round's last block, each complete in one `content_block_start`. A released
//! block reaches the client through the same `forward` as a live one.

use serde::Serialize;
use serde_json::{Value, json};

use super::ingestion::Frame;
use super::wire::serialize_sse;
use super::{MessagesRoundDecision, MessagesStreamAccumulator, sse};
use crate::executor::error::ExecutorResult;
use crate::executor::messages_context::MessagesRequestContext;
use crate::executor::messages_round::validate_pending_mcp_inputs;
use crate::executor::messages_server_tools::{ClientToolUse, ServerToolView, project_pending_mcp};
use crate::executor::messages_tools::ExecutedCall;
use crate::executor::messages_tools::resume_pending_mcp;
use crate::executor::request::ExecutionContext;
use crate::types::messages::GatewayToolResult;
use crate::types::messages::tool_call::MessagesToolInputError;

impl MessagesStreamAccumulator {
    /// Resume the validated prior turn through the shared dispatcher before inference.
    pub(super) async fn resume_pending_mcp(
        &mut self,
        ctx: &mut MessagesRequestContext,
        exec_ctx: &ExecutionContext,
    ) -> ExecutorResult<()> {
        let view = ServerToolView {
            native: self.native,
            key: exec_ctx.messages_result_key()?,
        };
        self.pending_mcp_results = resume_pending_mcp(
            ctx,
            &self.registry,
            &self.gateway_map,
            view,
            &exec_ctx.gateway_scheduler_policy,
            &exec_ctx.metrics,
        )
        .await?;
        Ok(())
    }

    /// Validate the cached MCP arguments without another streamed JSON parse.
    pub(super) fn pending_mcp_inputs(&self) -> ExecutorResult<bool> {
        validate_pending_mcp_inputs(
            self.blocks
                .values()
                .filter(|block| {
                    block.is_gateway_tool
                        && self
                            .registry
                            .mcp_tool(block.block["name"].as_str().unwrap_or_default())
                            .is_some()
                })
                .map(|block| match &block.parsed_input {
                    Some(Ok(_)) => Ok(()),
                    Some(Err(error)) => Err(error),
                    None => Err(&MessagesToolInputError::MissingObject),
                }),
        )
    }

    /// The pending projection kept in a mixed turn's durable checkpoint.
    pub(super) fn pending_mcp_content(&mut self) -> ExecutorResult<Value> {
        let blocks = self
            .blocks
            .values_mut()
            .map(super::BufferedBlock::completed_block)
            .collect::<Vec<_>>();
        Ok(Value::Array(project_pending_mcp(
            &blocks,
            &self.registry,
            &self.gateway_map,
            true,
        )?))
    }

    /// Release the blocks held since the round's first native call, showing
    /// the native calls when `show_native_calls` (the round runs them).
    pub(super) fn release_held(&mut self, show_native_calls: bool, show_mcp_calls: bool) -> ExecutorResult<Vec<Frame>> {
        let held = std::mem::take(&mut self.held);
        let mut frames = Vec::with_capacity(held.len());
        for event in held {
            let up_index = event.get("index").and_then(Value::as_u64).unwrap_or(0);
            if self.suppressed_indices.contains(&up_index) {
                // Only a native call's start is held, to keep its place.
                let call = self.blocks.get_mut(&up_index).and_then(|block| {
                    if !show_native_calls && block.input().is_err() {
                        return None;
                    }
                    self.native
                        .client_tool_use(&block.completed_block(), &self.registry, show_native_calls)
                });
                if let Some(call) = call.filter(|call| show_mcp_calls || matches!(call, ClientToolUse::Native(_))) {
                    let index = self.next_client_index();
                    frames.extend(server_tool_use_frames(index, call)?);
                }
                continue;
            }
            frames.extend(self.forward(event));
        }
        Ok(frames)
    }

    /// The frames that end a round whose calls did not run: the held blocks,
    /// with the native calls hidden like any unexecuted gateway call, then the
    /// message's terminal.
    pub(super) fn terminal_frames(&mut self, decision: MessagesRoundDecision) -> ExecutorResult<Vec<Frame>> {
        let show_mcp = self.has_completed_round() && decision.shows_terminal_mcp();
        let mut frames = self.release_held(false, show_mcp)?;
        frames.extend(self.finish(decision).into_iter().map(|frame| (frame, false)));
        Ok(frames)
    }

    /// The result blocks of the round's executed native calls, in call order,
    /// and every call's `tool_result` for the next round; each call's server
    /// tool uses join the turn's usage.
    pub(super) fn record_executed(&mut self, executed: Vec<ExecutedCall>) -> (Vec<Frame>, Vec<GatewayToolResult>) {
        let mut frames = Vec::new();
        let mut tool_results = Vec::with_capacity(executed.len());
        for call in executed {
            self.usage.add_server_tool_uses(call.uses);
            if let Some(result) = call.server_result {
                let index = self.next_client_index();
                let start = json!({"type": "content_block_start", "index": index, "content_block": result});
                frames.push((sse("content_block_start", &start), false));
                frames.push((stop_frame(index), false));
            }
            tool_results.push(call.tool_result);
        }
        (frames, tool_results)
    }
    /// A resumed response starts with the prior calls' results, never repeats calls.
    pub(super) fn release_pending_results(&mut self) -> Vec<Frame> {
        if !self.message_started {
            return Vec::new();
        }
        let mut frames = Vec::new();
        for result in std::mem::take(&mut self.pending_mcp_results) {
            let index = self.next_client_index();
            let event = json!({"type":"content_block_start", "index":index,
                "content_block":result});
            frames.push((sse("content_block_start", &event), false));
            frames.push((stop_frame(index), false));
        }
        frames
    }
}

fn server_tool_use_frames(index: u32, call: ClientToolUse) -> ExecutorResult<[Frame; 3]> {
    #[derive(Serialize)]
    #[serde(tag = "type", rename = "content_block_start")]
    struct ToolUseStart {
        index: u32,
        content_block: ClientToolUse,
    }

    let (content_block, input) = call.split_for_stream()?;
    let start = serialize_sse("content_block_start", &ToolUseStart { index, content_block })?;
    let delta = json!({
        "type": "content_block_delta", "index": index,
        "delta": {"type": "input_json_delta", "partial_json": input}
    });
    Ok([
        (start, false),
        (sse("content_block_delta", &delta), false),
        (stop_frame(index), false),
    ])
}

fn stop_frame(index: u32) -> String {
    sse(
        "content_block_stop",
        &json!({"type": "content_block_stop", "index": index}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool::ToolRegistry;
    use crate::types::messages::{ServerToolUseBlock, content::KnownContentBlock};
    use std::sync::Arc;

    #[test]
    fn tool_use_start_keeps_metadata_and_encodes_arguments_only_in_the_delta() {
        let input = json!({"text": "snow 雪 \\", "nested": [1, true]});
        let native = ClientToolUse::Native(ServerToolUseBlock::new(
            "srvtoolu_gw_native".to_owned(),
            "web_search".to_owned(),
            input.clone(),
        ));
        let mcp_block = json!({
            "type": "mcp_tool_use", "id": "call", "server_name": "counter", "name": "echo",
            "input": input, "cache_control": null, "opaque": {"keep": true}
        });
        let mcp = ClientToolUse::Mcp(serde_json::from_value::<KnownContentBlock>(mcp_block.clone()).unwrap());
        for (call, mut expected_start) in [
            (
                native,
                json!({"type": "server_tool_use", "id": "srvtoolu_gw_native", "name": "web_search"}),
            ),
            (mcp, mcp_block),
        ] {
            expected_start["input"] = json!({});
            let [start, delta, stop] = server_tool_use_frames(7, call).unwrap().map(|(frame, text)| {
                assert!(!text);
                let mut lines = frame.lines();
                let event = lines.next().unwrap().strip_prefix("event: ").unwrap();
                let data = lines.next().unwrap().strip_prefix("data: ").unwrap();
                let data: Value = serde_json::from_str(data).unwrap();
                assert_eq!(data["type"], event);
                assert_eq!(data["index"], 7);
                data
            });
            assert_eq!(start["type"], "content_block_start");
            assert_eq!(start["content_block"], expected_start);
            assert_eq!(delta["type"], "content_block_delta");
            assert_eq!(delta["delta"]["type"], "input_json_delta");
            let arguments: Value = serde_json::from_str(delta["delta"]["partial_json"].as_str().unwrap()).unwrap();
            assert_eq!(arguments, input);
            assert_eq!(stop["type"], "content_block_stop");
        }
    }

    #[test]
    fn truncated_calls_keep_valid_arguments_public_without_empty_fallback_or_results() {
        for input in [r#"{"text":"你好"}"#, r#"{"text":"#] {
            let valid = input.ends_with('}');
            let mut acc = MessagesStreamAccumulator {
                registry: Arc::new(ToolRegistry::from_mcp_tools(vec![
                    serde_json::from_value(json!({
                        "internal_name":"mcp_echo", "server_label":"s", "tool_name":"echo",
                        "tool":{"name":"echo", "inputSchema":{"type":"object"}}
                    }))
                    .unwrap(),
                ])),
                ..MessagesStreamAccumulator::default()
            };
            acc.push(r#"data: {"type":"message_start","message":{"id":"m"}}"#);
            acc.push(r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"c","name":"mcp_echo","input":{}}}"#);
            acc.push(&format!(
                "data: {}",
                json!({"type":"content_block_delta", "index":0,
                "delta":{"type":"input_json_delta", "partial_json":input}})
            ));
            acc.push(r#"data: {"type":"content_block_stop","index":0}"#);
            acc.push(r#"data: {"type":"message_delta","delta":{"stop_reason":"max_tokens"}}"#);
            acc.push(r#"data: {"type":"message_stop"}"#);
            let frames = acc
                .terminal_frames(MessagesRoundDecision::Finish)
                .unwrap()
                .into_iter()
                .map(|(frame, _)| frame)
                .collect::<String>();
            assert_eq!(frames.contains("mcp_tool_use"), valid);
            assert!(!frames.contains("mcp_tool_result"));
            assert!(frames.contains("max_tokens"));
            if valid {
                assert!(frames.contains("你好"));
            }
        }
    }
}
