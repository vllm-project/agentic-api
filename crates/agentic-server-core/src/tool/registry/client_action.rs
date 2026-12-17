//! Which output items end a round and wait for the client.

use super::ToolRegistry;
use crate::types::io::output::OutputItem;
use crate::types::tools::ToolSearchExecution;
use crate::types::tools::names::COMPUTER_FUNCTION_NAME;

impl ToolRegistry {
    /// Whether an output item waits for the client: a function call no gateway executor owns, a client-executed
    /// tool search, or a custom, shell or computer call.
    #[must_use]
    pub fn requires_client_action(&self, item: &OutputItem) -> bool {
        match item {
            OutputItem::FunctionCall(call) => self
                .lookup(&call.name)
                .is_none_or(|entry| !entry.ownership.is_gateway()),
            OutputItem::ToolSearchCall(call) => call.execution == ToolSearchExecution::Client,
            OutputItem::CustomToolCall(_) | OutputItem::ShellCall(_) => true,
            // A gateway-executed computer call is answered by the gateway in the same response.
            OutputItem::ComputerCall(_) => self
                .lookup(COMPUTER_FUNCTION_NAME)
                .is_none_or(|entry| !entry.ownership.is_gateway()),
            OutputItem::Message(_)
            | OutputItem::ComputerCallOutput(_)
            | OutputItem::ToolSearchOutput(_)
            | OutputItem::CodeInterpreterCall(_)
            | OutputItem::FileSearchCall(_)
            | OutputItem::WebSearchCall(_)
            | OutputItem::McpCall(_)
            | OutputItem::McpListTools(_)
            | OutputItem::Reasoning(_)
            | OutputItem::Compaction(_)
            | OutputItem::MultiAgentCall(_)
            | OutputItem::MultiAgentCallOutput(_)
            | OutputItem::AgentMessage(_)
            | OutputItem::Unknown => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requires_client_action_by_output_item_kind() {
        let registry = ToolRegistry::default();
        for (wire, expected) in [
            (
                serde_json::json!({
                    "type": "file_search_call", "id": "fs_1", "status": "completed",
                    "queries": ["policy"], "results": [{"file_id": "file_1", "filename": "policy.txt",
                        "score": 0.9, "attributes": {}, "text": "Policy text"}]
                }),
                false,
            ),
            (
                serde_json::json!({
                    "type": "tool_search_call",
                    "id": "provider_item_1",
                    "call_id": "call_search_1",
                    "execution": "client",
                    "arguments": ["weather", "timezone"],
                    "status": "completed"
                }),
                true,
            ),
            (
                serde_json::json!({"id": "cmp_1", "type": "compaction", "encrypted_content": "durable summary"}),
                false,
            ),
            (
                serde_json::json!({
                    "id": "ctc_1",
                    "type": "custom_tool_call",
                    "status": "completed",
                    "call_id": "call_1",
                    "name": "apply_patch",
                    "input": "*** Begin Patch\n*** End Patch"
                }),
                true,
            ),
            (
                serde_json::json!({
                    "type": "shell_call",
                    "id": "sh_1",
                    "call_id": "call_1",
                    "action": {"commands": ["pwd"], "timeout_ms": 1000, "max_output_length": 4096},
                    "status": "completed"
                }),
                true,
            ),
            (
                serde_json::json!({"type": "multi_agent_call", "id": "mac_test", "call_id": "call_test",
                    "action": "send_message", "arguments": "{ \"message\": \"opaque\" }",
                    "agent": {"agent_name": "/root"}}),
                false,
            ),
            (
                serde_json::json!({"type": "multi_agent_call_output", "id": "maco_test", "call_id": "call_test",
                    "action": "send_message", "output": [{"type": "output_text", "text": "", "logprobs": []}]}),
                false,
            ),
            (
                serde_json::json!({"type": "agent_message", "id": "amsg_test", "author": "/root",
                    "recipient": "/root/review", "agent": {"agent_name": "/root/review"},
                    "content": [{"type": "encrypted_content", "encrypted_content": "opaque"}]}),
                false,
            ),
        ] {
            let item: OutputItem = serde_json::from_value(wire.clone()).unwrap();
            assert_eq!(registry.requires_client_action(&item), expected, "{wire}");
        }
    }
}
