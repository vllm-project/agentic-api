//! Which output items end a round and wait for the client.

use super::{ToolEntry, ToolRegistry};
use crate::tool::ToolOwnership;
use crate::types::io::McpApprovalRequest;
use crate::types::io::output::{FunctionToolCall, OutputItem};
use crate::types::tools::ToolSearchExecution;
use crate::utils::uuid7_str;

impl ToolRegistry {
    /// The entry that a call restored to its public form has under its bare name. A call with a namespace is the
    /// client's own function, so an entry sharing its bare name is another tool's and is not returned.
    pub(crate) fn lookup_call(&self, call: &FunctionToolCall) -> Option<&ToolEntry> {
        if call.namespace.is_some() {
            return None;
        }
        self.lookup(&call.name)
    }

    /// Turns each call of a round to an MCP tool that needs approval into the `mcp_approval_request` that asks for it.
    /// This is the only gate: a call the client approved later runs like any other. A request's ID is new, so it never
    /// repeats an ID the model server reused. A cut-off call never runs, so it asks for nothing.
    pub(crate) fn request_approvals(&self, output: &mut [OutputItem]) {
        for item in output {
            if let OutputItem::FunctionCall(call) = item
                && !call.is_cut_off()
                && let Some(entry) = self.lookup_call(call)
                && let ToolOwnership::Gateway(Some(binding)) = &entry.ownership
                && binding.needs_approval
                && let Some(tool) = binding.mcp_tool()
            {
                *item = OutputItem::McpApprovalRequest(McpApprovalRequest {
                    agent: call.agent.clone(),
                    id: uuid7_str("mcpr_"),
                    server_label: tool.server_label.clone(),
                    name: tool.tool_name.clone(),
                    arguments: call.arguments.clone(),
                });
            }
        }
    }

    /// Whether an output item waits for the client: a function call no gateway executor owns, an MCP approval request,
    /// a client-executed tool search, or a custom, shell or computer call.
    #[must_use]
    pub fn requires_client_action(&self, item: &OutputItem) -> bool {
        match item {
            OutputItem::FunctionCall(call) => self.lookup_call(call).is_none_or(|entry| !entry.ownership.is_gateway()),
            OutputItem::ToolSearchCall(call) => call.execution == ToolSearchExecution::Client,
            OutputItem::CustomToolCall(_)
            | OutputItem::ShellCall(_)
            | OutputItem::ComputerCall(_)
            | OutputItem::McpApprovalRequest(_) => true,
            OutputItem::Message(_)
            | OutputItem::ToolSearchOutput(_)
            | OutputItem::CodeInterpreterCall(_)
            | OutputItem::FileSearchCall(_)
            | OutputItem::WebSearchCall(_)
            | OutputItem::McpCall(_)
            | OutputItem::McpListTools(_)
            | OutputItem::Reasoning(_)
            | OutputItem::Compaction(_)
            | OutputItem::CreateSubagentCall(_)
            | OutputItem::SendSubagentInputCall(_)
            | OutputItem::WaitForSubagentsCall(_)
            | OutputItem::InterruptSubagentCall(_)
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
    use crate::tool::registry::hosted_search::insert_tool_search_entry;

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

    #[test]
    fn a_namespaced_call_is_the_clients_whatever_gateway_tool_shares_its_name() {
        let mut registry = ToolRegistry::default();
        let hosted = serde_json::from_value(serde_json::json!({"execution": "server"})).unwrap();
        insert_tool_search_entry(&mut registry.entries, &hosted);
        for (namespace, client) in [(None, false), (Some("inventory"), true)] {
            let call: OutputItem = serde_json::from_value(serde_json::json!({
                "type": "function_call", "id": "fc_1", "call_id": "call_1", "namespace": namespace,
                "name": "tool_search", "arguments": "{}", "status": "completed"
            }))
            .unwrap();
            assert_eq!(registry.requires_client_action(&call), client, "{namespace:?}");
            assert_eq!(
                registry.records_output_item(&call),
                client,
                "{namespace:?}: kept in history as the client's"
            );
        }
    }
}
