//! Detects calls in an item sequence that never received a resolving output.
//!
//! Gateway-owned calls are always resolved within the same turn (their
//! output is appended before the turn ends), so anything still unresolved
//! after scanning a full item sequence is, by construction, something the
//! *client* owed a resolution for.
//!
//! A call that was cut off (`status: incomplete`) needs no output, but accepts one.
//! An async call (`async: true` on its call item) may stay unresolved across
//! requests, and later outputs for it are accepted again, as `OpenAI` does. Its
//! marker is read from the call item, so re-declaring the tool without `async`
//! does not change a call already made.
//!
//! An MCP call that needs approval waits for the client too. The history is its only state: the
//! `mcp_approval_request`, the client's answer, and the `mcp_call` that then ran and names the request. A stored
//! response, a conversation and a history the client sends therefore resume the same way.

use indexmap::IndexMap;
use indexmap::map::Entry;
#[cfg(test)]
use std::borrow::Cow;

use super::{ExecutorError, ExecutorResult};
use crate::tool::{McpApprovalError, ToolError};
use crate::types::client_calls::{ClientCallId, ClientCallKind};
use crate::types::io::{InputItem, McpApprovalRequest, McpApprovalResponse};
use crate::types::tools::names::{COMPUTER_FUNCTION_NAME, SHELL_FUNCTION_NAME};
use crate::types::tools::{ResponsesTool, ToolSearchExecution};
use crate::types::websocket::SteeringRequiredInput;

/// A client-owned call (plain `function`, Codex `namespace` member, or
/// `custom` tool) with no later matching output in the same item sequence.
#[derive(Debug)]
pub(super) struct PendingCall {
    pub(super) call_id: ClientCallId,
    pub(super) kind: ClientCallKind,
    function_name: Option<String>,
    namespaced: bool,
    /// The conversation may continue without the output (see [`InputItem::output_is_optional`]).
    pub(super) output_optional: bool,
}

impl PendingCall {
    /// Canonical history normalizes public custom, shell and computer calls into functions. Restore
    /// only their output kind from the same parent's public tool declarations;
    /// namespace members remain functions even when their member name matches.
    /// A function call recorded without its name retains its original identity. This
    /// projection neither admits steering nor accepts tool outputs.
    pub(super) fn into_steering_required_input(self, tools: &[ResponsesTool]) -> Result<SteeringRequiredInput, Self> {
        let call_id = self.call_id;
        match self.kind {
            ClientCallKind::Function => {
                let Some(name) = self.function_name else {
                    return Err(Self {
                        call_id,
                        function_name: None,
                        ..self
                    });
                };
                if !self.namespaced {
                    for tool in tools {
                        match tool {
                            ResponsesTool::Shell(_) if name == SHELL_FUNCTION_NAME => {
                                return Ok(SteeringRequiredInput::Shell { call_id });
                            }
                            ResponsesTool::Computer(_) if name == COMPUTER_FUNCTION_NAME => {
                                return Ok(SteeringRequiredInput::Computer { call_id });
                            }
                            ResponsesTool::Custom(declaration) if declaration.name.as_str() == name => {
                                return Ok(SteeringRequiredInput::Custom { call_id });
                            }
                            _ => {}
                        }
                    }
                }
                Ok(SteeringRequiredInput::Function { call_id, name })
            }
            ClientCallKind::Custom => Ok(SteeringRequiredInput::Custom { call_id }),
            ClientCallKind::Shell => Ok(SteeringRequiredInput::Shell { call_id }),
            ClientCallKind::Computer => Ok(SteeringRequiredInput::Computer { call_id }),
            ClientCallKind::ToolSearch => Ok(SteeringRequiredInput::ToolSearch {
                call_id,
                execution: ToolSearchExecution::Client,
            }),
            // Steering is for streams, which have no approval step yet.
            ClientCallKind::McpApproval => Err(Self { call_id, ..self }),
        }
    }
}

#[derive(Debug)]
struct CallRecord<'a> {
    kind: ClientCallKind,
    function_name: Option<String>,
    namespaced: bool,
    output_optional: bool,
    resolved: bool,
    /// The approval request, until its call has run.
    approval_request: Option<&'a McpApprovalRequest>,
    /// Index of the item that approved the request.
    approved_at: Option<usize>,
}

/// Every call in an item sequence, in emission order, with its resolution state.
#[derive(Debug, Default)]
pub(super) struct CallLedger<'a> {
    calls: IndexMap<ClientCallId, CallRecord<'a>>,
    unresolved_required: usize,
    resolved_prefix: usize,
    /// The first approval answer that names no earlier request.
    unmatched_approval: Option<&'a str>,
}

impl<'a> CallLedger<'a> {
    /// Scans `items` in order. Calls and outputs must have non-empty IDs, and an output must match an earlier call of
    /// the same kind. As on `OpenAI`, a `call_id` may repeat: a repeated call adds nothing, except that one
    /// needing an output makes an open call with an optional output need it too. A call is answered once any output for
    /// its `call_id` follows it, and further outputs are accepted. An approval request takes one answer.
    /// Namespace member calls are represented as `InputItem::FunctionCall`, so they're covered by the plain function
    /// check.
    pub(super) fn scan(items: &'a [InputItem]) -> ExecutorResult<Self> {
        let mut ledger = Self::default();
        for (index, item) in items.iter().enumerate() {
            let output_optional = item.output_is_optional();
            match item {
                InputItem::FunctionCall(call) => {
                    ledger.add_call(
                        &call.call_id,
                        ClientCallKind::Function,
                        output_optional,
                        Some(&call.name),
                        call.namespace.is_some(),
                    )?;
                }
                InputItem::CustomToolCall(call) => {
                    ledger.add_call(&call.call_id, ClientCallKind::Custom, output_optional, None, false)?;
                }
                InputItem::FunctionCallOutput(output) => {
                    ledger.resolve_call(&output.call_id, ClientCallKind::Function)?;
                }
                InputItem::CustomToolCallOutput(output) => {
                    ledger.resolve_call(&output.call_id, ClientCallKind::Custom)?;
                }
                InputItem::ShellCall(call) => {
                    ledger.add_call(&call.call_id, ClientCallKind::Shell, output_optional, None, false)?;
                }
                InputItem::ShellCallOutput(output) => ledger.resolve_call(&output.call_id, ClientCallKind::Shell)?,
                // Nothing to run, so nothing to answer.
                InputItem::ComputerCall(call) if call.lacks_actions() => {}
                InputItem::ComputerCall(call) => {
                    ledger.add_call(&call.call_id, ClientCallKind::Computer, output_optional, None, false)?;
                }
                InputItem::ComputerCallOutput(output) => {
                    ledger.resolve_call(&output.call_id, ClientCallKind::Computer)?;
                }
                // A hosted search (no call id) is resolved by the gateway, not the client.
                InputItem::ToolSearchCall(call) => {
                    if let Some(call_id) = call.call_id.as_deref() {
                        ledger.add_call(call_id, ClientCallKind::ToolSearch, output_optional, None, false)?;
                    }
                }
                InputItem::ToolSearchOutput(output) => {
                    if let Some(call_id) = output.call_id.as_deref() {
                        ledger.resolve_call(call_id, ClientCallKind::ToolSearch)?;
                    }
                }
                // The first request with an ID counts: a copy sent later cannot change what the client approves.
                InputItem::McpApprovalRequest(request) => {
                    if let Some(record) =
                        ledger.add_call(&request.id, ClientCallKind::McpApproval, false, None, false)?
                    {
                        record.approval_request = Some(request);
                    }
                }
                InputItem::McpApprovalResponse(answer) => ledger.answer_approval(answer, index)?,
                InputItem::McpCall(call) => {
                    if let Some(id) = call.approval_request_id.as_deref()
                        && let Some(record) = ledger.calls.get_mut(id)
                    {
                        record.approval_request = None;
                    }
                }
                InputItem::Message(_)
                | InputItem::CodeInterpreterCall(_)
                | InputItem::Reasoning(_)
                | InputItem::McpListTools(_)
                | InputItem::Compaction(_)
                | InputItem::ItemReference { .. }
                | InputItem::CompactionTrigger
                | InputItem::CreateSubagentCall(_)
                | InputItem::SendSubagentInputCall(_)
                | InputItem::WaitForSubagentsCall(_)
                | InputItem::InterruptSubagentCall(_)
                | InputItem::MultiAgentCall(_)
                | InputItem::MultiAgentCallOutput(_)
                | InputItem::AgentMessage(_)
                | InputItem::FileSearchCall(_)
                | InputItem::WebSearchCall(_) => {}
            }
            if ledger.unresolved_required == 0 {
                ledger.resolved_prefix = index + 1;
            }
        }
        Ok(ledger)
    }

    /// Whether a call that needs an output, or an approval request, is left for the client to answer before the
    /// conversation can continue. Calls whose output is optional do not count.
    pub(super) fn awaits_output(&self) -> bool {
        self.unresolved_required > 0
    }

    /// Refuses a sequence with a call that still needs an output, naming the first such call. If that is an approval
    /// request, the error names every open one. An answer to a request the sequence does not hold is refused after
    /// those: as on `OpenAI`, an answer meant for another history is told which request of this one it left open.
    pub(super) fn require_answered(&self) -> ExecutorResult<()> {
        let open = || {
            self.calls
                .iter()
                .filter(|(_, record)| !record.resolved && !record.output_optional)
        };
        match open().next() {
            Some((_, record)) if record.kind == ClientCallKind::McpApproval => {
                let ids = open()
                    .filter(|(_, record)| record.kind == ClientCallKind::McpApproval)
                    .map(|(id, _)| id.as_str().to_owned())
                    .collect();
                Err(ToolError::from(McpApprovalError::Unanswered { ids }).into())
            }
            Some((call_id, _)) => Err(ToolError::MissingOutput {
                call_id: call_id.as_str().to_owned(),
            }
            .into()),
            None => match self.unmatched_approval {
                Some(id) => Err(ToolError::from(McpApprovalError::UnknownRequest { id: id.to_owned() }).into()),
                None => Ok(()),
            },
        }
    }

    /// The approval requests that the items from `start` on approve and whose call has not run, in the order the model
    /// made them. An approval from an earlier turn starts nothing now, also when `max_tool_calls` refused its call
    /// then.
    pub(super) fn approved_since(&self, start: usize) -> Vec<McpApprovalRequest> {
        self.calls
            .values()
            .filter(|record| record.approved_at.is_some_and(|index| index >= start))
            .filter_map(|record| record.approval_request.cloned())
            .collect()
    }

    /// Largest prefix whose calls all have the outputs they need inside it.
    /// Pending calls whose output is optional do not end the prefix; see
    /// [`optional_output_records`](crate::types::io::input::optional_output_records).
    pub(super) fn resolved_prefix_len(&self) -> usize {
        self.resolved_prefix
    }

    /// Every call left unresolved, in emission order.
    pub(super) fn pending(self) -> impl Iterator<Item = PendingCall> {
        self.calls
            .into_iter()
            .filter(|(_, record)| !record.resolved)
            .map(|(call_id, record)| PendingCall {
                call_id,
                kind: record.kind,
                function_name: record.function_name,
                namespaced: record.namespaced,
                output_optional: record.output_optional,
            })
    }

    /// Adds a call and returns its record, or `None` for a repeated `call_id`.
    fn add_call(
        &mut self,
        call_id: &str,
        kind: ClientCallKind,
        output_optional: bool,
        function_name: Option<&str>,
        namespaced: bool,
    ) -> ExecutorResult<Option<&mut CallRecord<'a>>> {
        let Ok(call_id) = ClientCallId::try_from(call_id.to_owned()) else {
            return Err(ExecutorError::InvalidRequest(format!(
                "{} call_id must not be empty",
                kind.call_item_name()
            )));
        };
        let entry = match self.calls.entry(call_id) {
            Entry::Vacant(entry) => entry,
            Entry::Occupied(mut entry) => {
                let record = entry.get_mut();
                if record.output_optional && !record.resolved && !output_optional {
                    record.output_optional = false;
                    self.unresolved_required += 1;
                }
                return Ok(None);
            }
        };
        if !output_optional {
            self.unresolved_required += 1;
        }
        Ok(Some(entry.insert(CallRecord {
            kind,
            function_name: function_name.map(str::to_owned),
            namespaced,
            output_optional,
            resolved: false,
            approval_request: None,
            approved_at: None,
        })))
    }

    /// Records the client's answer, the item at `index`, to an approval request.
    fn answer_approval(&mut self, answer: &'a McpApprovalResponse, index: usize) -> ExecutorResult<()> {
        let id = answer.approval_request_id.as_str();
        let Some(record) = self
            .calls
            .get_mut(id)
            .filter(|record| record.kind == ClientCallKind::McpApproval)
        else {
            self.unmatched_approval.get_or_insert(id);
            return Ok(());
        };
        if record.resolved {
            return Err(ToolError::from(McpApprovalError::AlreadyAnswered { id: id.to_owned() }).into());
        }
        record.resolved = true;
        record.approved_at = answer.approve.then_some(index);
        self.unresolved_required -= 1;
        Ok(())
    }

    fn resolve_call(&mut self, call_id: &str, output_kind: ClientCallKind) -> ExecutorResult<()> {
        if call_id.is_empty() {
            return Err(ExecutorError::InvalidRequest(format!(
                "{} call_id must not be empty",
                output_kind.output_item_name()
            )));
        }
        let Some(record) = self.calls.get_mut(call_id) else {
            return Err(ToolError::UnknownCallOutput {
                call_id: call_id.to_owned(),
            }
            .into());
        };
        if record.kind != output_kind {
            return Err(ExecutorError::InvalidRequest(format!(
                "{} cannot resolve {} call_id '{call_id}'",
                output_kind.output_item_name(),
                record.kind.call_item_name()
            )));
        }
        // OpenAI accepts repeated and conflicting outputs for a call.
        if !record.resolved {
            record.resolved = true;
            if !record.output_optional {
                self.unresolved_required -= 1;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};

    use super::*;
    use crate::types::io::input::{open_async_call_ids, optional_output_records};

    fn pending_calls(items: &[InputItem]) -> ExecutorResult<Vec<PendingCall>> {
        CallLedger::scan(items).map(|ledger| ledger.pending().collect())
    }

    fn resolved_prefix_len(items: &[InputItem]) -> ExecutorResult<usize> {
        CallLedger::scan(items).map(|ledger| ledger.resolved_prefix_len())
    }

    #[test]
    fn compaction_prefix_never_splits_interleaved_calls_and_outputs() {
        let items = vec![
            InputItem::CompactionTrigger,
            function_call("a"),
            function_call("b"),
            function_call_output("a"),
            InputItem::CompactionTrigger,
        ];
        assert_eq!(resolved_prefix_len(&items).unwrap(), 1);
        let mut resolved = items;
        resolved.push(function_call_output("b"));
        assert_eq!(resolved_prefix_len(&resolved).unwrap(), resolved.len());
    }
    use crate::types::io::{
        CustomToolCall, CustomToolCallOutputMessage, FunctionToolResultMessage, InputFunctionToolCall,
        InputToolSearchCall, ResponsesInput, ShellCall, ShellCallAction, ShellCallOutputMessage, ToolCallOutput,
    };
    use crate::types::tools::{ToolSearchExecution, ToolSearchStatus};

    fn function_call(call_id: &str) -> InputItem {
        named_function_call(call_id, "get_weather", None)
    }

    fn named_function_call(call_id: &str, name: &str, namespace: Option<&str>) -> InputItem {
        InputItem::FunctionCall(InputFunctionToolCall {
            async_execution: false,
            agent: None,
            id: None,
            call_id: call_id.to_owned(),
            name: name.to_owned(),
            namespace: namespace.map(str::to_owned),
            arguments: "{}".to_owned(),
            status: None,
        })
    }

    fn function_call_output(call_id: &str) -> InputItem {
        InputItem::FunctionCallOutput(FunctionToolResultMessage {
            id: None,
            status: None,
            call_id: call_id.to_owned(),
            output: ToolCallOutput::Text(String::new()),
        })
    }

    fn custom_tool_call(call_id: &str) -> InputItem {
        InputItem::CustomToolCall(CustomToolCall {
            async_execution: false,
            agent: None,
            id: String::new(),
            status: None,
            call_id: call_id.to_owned(),
            name: "freeform".to_owned(),
            input: String::new(),
        })
    }

    fn custom_tool_call_output(call_id: &str) -> InputItem {
        InputItem::CustomToolCallOutput(CustomToolCallOutputMessage {
            status: None,
            id: None,
            call_id: call_id.to_owned(),
            name: None,
            output: ToolCallOutput::Text(String::new()),
        })
    }

    fn shell_call(call_id: &str) -> InputItem {
        InputItem::ShellCall(ShellCall {
            agent: None,
            id: None,
            call_id: call_id.to_owned(),
            action: ShellCallAction {
                commands: vec!["pwd".to_owned()],
                timeout_ms: None,
                max_output_length: None,
                extra: std::collections::HashMap::new(),
            },
            status: None,
            extra: std::collections::HashMap::new(),
        })
    }

    fn shell_call_output(call_id: &str) -> InputItem {
        InputItem::ShellCallOutput(ShellCallOutputMessage {
            id: None,
            call_id: call_id.to_owned(),
            max_output_length: None,
            output: Vec::new(),
            status: None,
            extra: std::collections::HashMap::new(),
        })
    }

    #[test]
    fn resolved_calls_are_not_pending() {
        let items = vec![function_call("call_1"), function_call_output("call_1")];
        assert!(pending_calls(&items).expect("valid call/output pair").is_empty());
    }

    #[test]
    fn unresolved_function_call_is_reported_in_order() {
        let items = vec![
            function_call("call_1"),
            function_call("call_2"),
            function_call_output("call_1"),
        ];
        let pending = pending_calls(&items).expect("valid partial call/output sequence");
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].call_id.as_str(), "call_2");
    }

    #[test]
    fn unresolved_custom_tool_call_is_reported() {
        let items = vec![custom_tool_call("call_1")];
        let pending = pending_calls(&items).expect("valid unresolved custom call");
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].call_id.as_str(), "call_1");
    }

    #[test]
    fn custom_tool_call_output_resolves_custom_tool_call() {
        let items = vec![custom_tool_call("call_1"), custom_tool_call_output("call_1")];
        assert!(pending_calls(&items).expect("valid custom call/output pair").is_empty());
    }

    #[test]
    fn shell_call_output_resolves_shell_call() {
        let items = vec![shell_call("call_1"), shell_call_output("call_1")];
        assert!(pending_calls(&items).expect("valid shell call/output pair").is_empty());
    }

    #[test]
    fn empty_items_have_no_pending_calls() {
        assert!(pending_calls(&[]).expect("empty history is valid").is_empty());
    }

    #[test]
    fn steering_stubs_preserve_function_names_and_unresolved_emission_order() {
        let mut items = vec![
            function_call("resolved"),
            function_call("weather"),
            custom_tool_call("custom"),
            named_function_call("deadline", "get_deadline", Some("project")),
            function_call_output("resolved"),
        ];
        items.extend(Vec::<InputItem>::from(&ResponsesInput::Text(
            "change the scope".to_owned(),
        )));
        let required = pending_calls(&items)
            .unwrap()
            .into_iter()
            .map(|pending| pending.into_steering_required_input(&[]))
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(required.len(), 3);
        assert!(matches!(&required[0], SteeringRequiredInput::Function { call_id, name }
            if call_id.as_str() == "weather" && name == "get_weather"));
        assert!(matches!(&required[1], SteeringRequiredInput::Custom { call_id }
            if call_id.as_str() == "custom"));
        assert!(matches!(&required[2], SteeringRequiredInput::Function { call_id, name }
            if call_id.as_str() == "deadline" && name == "get_deadline"));

        // Out-of-order resolution removes only the matching obligation. User
        // steering never supplies or substitutes for these owed tool outputs.
        items.push(function_call_output("deadline"));
        items.push(custom_tool_call_output("custom"));
        let required = pending_calls(&items)
            .unwrap()
            .into_iter()
            .map(|pending| pending.into_steering_required_input(&[]))
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(required.len(), 1);
        assert!(matches!(&required[0], SteeringRequiredInput::Function { call_id, name }
            if call_id.as_str() == "weather" && name == "get_weather"));
    }

    /// A hosted search is answered by the gateway in the same response, so its public pair owes
    /// the client nothing and a compaction prefix keeps the call with its output.
    #[test]
    fn hosted_search_pair_is_never_pending() {
        let items: Vec<InputItem> = serde_json::from_value(serde_json::json!([
            {"type": "message", "role": "user", "content": "weather?"},
            {"type": "tool_search_call", "id": "tsc_h", "call_id": null, "execution": "server",
                "arguments": {"paths": ["get_weather"]}, "status": "completed"},
            {"type": "tool_search_output", "id": "tso_h", "call_id": null, "execution": "server",
                "status": "completed", "tools": []}
        ]))
        .unwrap();
        assert!(pending_calls(&items).unwrap().is_empty());
        assert_eq!(resolved_prefix_len(&items).unwrap(), items.len());
        assert_eq!(resolved_prefix_len(&items[..2]).unwrap(), 2);
    }

    #[test]
    fn shell_and_search_steering_obligations_preserve_public_output_kinds() {
        let search = InputItem::ToolSearchCall(InputToolSearchCall {
            agent: None,
            id: "ts_search".to_owned(),
            call_id: Some("search".to_owned()),
            execution: ToolSearchExecution::Client,
            arguments: serde_json::json!({}),
            status: ToolSearchStatus::Completed,
        });
        for (item, expected) in [
            (
                shell_call("shell"),
                serde_json::json!({"type":"shell_call_output", "call_id":"shell"}),
            ),
            (
                search,
                serde_json::json!({"type":"tool_search_output", "call_id":"search", "execution":"client"}),
            ),
        ] {
            let pending = pending_calls(&[item]).unwrap().pop().unwrap();
            let required = pending.into_steering_required_input(&[]).unwrap();
            assert_eq!(crate::utils::common::serialize_to_value(&required).unwrap(), expected);
        }
    }

    #[test]
    fn steering_projection_restores_custom_kind_without_changing_canonical_resolution() {
        let tools: Vec<ResponsesTool> = crate::utils::common::deserialize_from_value(serde_json::json!([
            {"type":"custom", "name":"set_temperature_unit"}
        ]))
        .unwrap();
        let mut items = vec![
            named_function_call("custom", "set_temperature_unit", None),
            function_call("weather"),
            named_function_call("namespace", "set_temperature_unit", Some("units")),
        ];
        let required = pending_calls(&items)
            .unwrap()
            .into_iter()
            .map(|pending| pending.into_steering_required_input(&tools))
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert!(matches!(&required[0], SteeringRequiredInput::Custom { call_id }
            if call_id.as_str() == "custom"));
        assert!(matches!(&required[1], SteeringRequiredInput::Function { call_id, name }
            if call_id.as_str() == "weather" && name == "get_weather"));
        assert!(matches!(&required[2], SteeringRequiredInput::Function { call_id, name }
            if call_id.as_str() == "namespace" && name == "set_temperature_unit"));

        // Public custom output normalization still resolves the canonical
        // function obligation. Projection must not change scanner semantics.
        items.push(function_call_output("custom"));
        let pending = pending_calls(&items).unwrap();
        assert_eq!(pending.len(), 2);
        assert_eq!(pending[0].call_id.as_str(), "weather");
        assert_eq!(pending[1].call_id.as_str(), "namespace");
    }

    #[test]
    fn steering_conversion_returns_a_function_call_without_its_name_unchanged() {
        let rejected = PendingCall {
            output_optional: false,
            call_id: ClientCallId::try_from("missing-name".to_owned()).unwrap(),
            kind: ClientCallKind::Function,
            function_name: None,
            namespaced: false,
        }
        .into_steering_required_input(&[])
        .unwrap_err();
        assert_eq!(rejected.kind, ClientCallKind::Function);
        assert_eq!(rejected.call_id.as_str(), "missing-name");
        assert_eq!(rejected.function_name, None);
    }

    #[test]
    fn normalized_shell_stubs_require_the_public_shell_declaration() {
        let tools: Vec<ResponsesTool> = crate::utils::common::deserialize_from_value(serde_json::json!([
            {"type":"shell", "environment":{"type":"local"}}
        ]))
        .unwrap();
        for (name, namespace, declarations, shell) in [
            ("shell", None, tools.as_slice(), true),
            ("shell", Some("project"), tools.as_slice(), false),
            ("shell", None, &[][..], false),
            ("get_weather", None, tools.as_slice(), false),
        ] {
            let pending = pending_calls(&[named_function_call("call_tool", name, namespace)])
                .unwrap()
                .pop()
                .unwrap();
            let required = pending.into_steering_required_input(declarations).unwrap();
            assert_eq!(matches!(required, SteeringRequiredInput::Shell { .. }), shell);
            if !shell {
                assert!(matches!(required, SteeringRequiredInput::Function { name: actual, .. } if actual == name));
            }
        }
    }

    #[test]
    fn recorded_client_calls_keep_public_obligations_after_normalization() {
        use crate::utils::common::{deserialize_from_value, serialize_to_value};

        let directory = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/cassettes/multi_agent");
        for (provider, model) in [
            ("openai-reference", "gpt-5.6-sol"),
            ("gateway", "Qwen-Qwen3.6-35B-A3B-FP8"),
        ] {
            let mut seen = HashSet::new();
            for scenario in ["client-owned-tools", "mixed-tools"] {
                let path = directory.join(format!("multi-agent-{provider}-{scenario}-{model}-nonstreaming.yaml"));
                let cassette: serde_json::Value =
                    serde_yaml::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
                for turn in cassette["turns"].as_array().unwrap() {
                    let tools: Vec<ResponsesTool> =
                        deserialize_from_value(turn["request"]["body"]["tools"].clone()).unwrap();
                    for item in turn["response"]["body"]["output"].as_array().unwrap() {
                        let output_type = match item["type"].as_str().unwrap() {
                            "function_call" => "function_call_output",
                            "custom_tool_call" => "custom_tool_call_output",
                            "shell_call" => "shell_call_output",
                            "tool_search_call" => "tool_search_output",
                            _ => continue,
                        };
                        let mut expected = serde_json::json!({"type": output_type, "call_id": item["call_id"]});
                        if output_type == "function_call_output" {
                            expected["name"] = item["name"].clone();
                        }
                        if output_type == "tool_search_output" {
                            expected["execution"] = serde_json::json!("client");
                        }
                        let input =
                            ResponsesInput::from(vec![deserialize_from_value::<InputItem>(item.clone()).unwrap()]);
                        let normalized = input.normalized_model_input(&[], &HashMap::default()).unwrap();
                        // Only the upstream projection lowers a search call; the session history that steering reads
                        // keeps it public, so its obligation is read from the public history alone.
                        let histories = if output_type == "tool_search_output" {
                            vec![&input]
                        } else {
                            vec![&input, &normalized]
                        };
                        for history in histories {
                            let required =
                                pending_calls(&history.input_items().map(Cow::into_owned).collect::<Vec<_>>())
                                    .unwrap()
                                    .pop()
                                    .unwrap()
                                    .into_steering_required_input(&tools)
                                    .unwrap();
                            assert_eq!(
                                serialize_to_value(&required).unwrap(),
                                expected,
                                "{provider} {scenario}"
                            );
                        }
                        seen.insert(output_type);
                    }
                }
            }
            assert_eq!(
                seen,
                HashSet::from([
                    "function_call_output",
                    "custom_tool_call_output",
                    "shell_call_output",
                    "tool_search_output",
                ]),
                "{provider}"
            );
        }
    }

    fn assert_invalid(items: &[InputItem], expected: &str) {
        let error = pending_calls(items).expect_err("invalid call/output sequence must be rejected");
        assert!(error.to_string().contains(expected), "unexpected error: {error}");
    }

    #[test]
    fn empty_call_ids_are_rejected() {
        assert_invalid(&[function_call("")], "function_call call_id must not be empty");
        assert_invalid(&[custom_tool_call("")], "custom_tool_call call_id must not be empty");
        assert_invalid(&[shell_call("")], "shell_call call_id must not be empty");
    }

    /// Recorded `OpenAI` behavior: a `call_id` may repeat across calls and outputs; one output answers it.
    #[test]
    fn repeated_call_ids_are_accepted() {
        for items in [
            vec![
                function_call("call_1"),
                function_call("call_1"),
                function_call_output("call_1"),
            ],
            vec![
                function_call("call_1"),
                function_call_output("call_1"),
                function_call("call_1"),
            ],
            vec![
                function_call("call_1"),
                function_call_output("call_1"),
                function_call_output("call_1"),
            ],
            vec![
                function_call("call_1"),
                function_call_output("call_1"),
                function_call("call_1"),
                function_call_output("call_1"),
            ],
        ] {
            let ledger = CallLedger::scan(&items).unwrap();
            assert!(!ledger.awaits_output());
            ledger.require_answered().unwrap();
        }
    }

    #[test]
    fn a_finished_call_that_reuses_a_cut_off_call_id_needs_its_output() {
        let mut items = vec![
            serde_json::from_value(serde_json::json!({
                "type": "function_call", "call_id": "call_1", "name": "poll", "arguments": "{", "status": "incomplete"
            }))
            .unwrap(),
            function_call("call_1"),
        ];
        let ledger = CallLedger::scan(&items).unwrap();
        assert_eq!(ledger.resolved_prefix_len(), 1);
        assert!(matches!(
            ledger.require_answered(),
            Err(ExecutorError::Tool(ToolError::MissingOutput { call_id })) if call_id == "call_1"
        ));

        items.push(function_call_output("call_1"));
        let ledger = CallLedger::scan(&items).unwrap();
        assert_eq!(ledger.resolved_prefix_len(), 3);
        ledger.require_answered().unwrap();
    }

    #[test]
    fn outputs_must_resolve_an_earlier_call_of_the_same_kind() {
        assert_invalid(
            &[function_call_output("")],
            "function_call_output call_id must not be empty",
        );
        // OpenAI's wording for an output whose call does not exist.
        assert_invalid(
            &[function_call_output("call_1")],
            "No tool call found for function call output with call_id call_1.",
        );
        assert_invalid(
            &[function_call("call_1"), custom_tool_call_output("call_1")],
            "cannot resolve function_call call_id 'call_1'",
        );
        assert_invalid(
            &[shell_call("call_1"), function_call_output("call_1")],
            "cannot resolve shell_call call_id 'call_1'",
        );
    }

    fn async_function_call(call_id: &str) -> InputItem {
        let InputItem::FunctionCall(mut call) = function_call(call_id) else {
            unreachable!("function call helper");
        };
        call.async_execution = true;
        InputItem::FunctionCall(call)
    }

    fn async_custom_tool_call(call_id: &str) -> InputItem {
        let InputItem::CustomToolCall(mut call) = custom_tool_call(call_id) else {
            unreachable!("custom call helper");
        };
        call.async_execution = true;
        InputItem::CustomToolCall(call)
    }

    /// A pending async call does not block a follow-up; a synchronous one still does.
    #[test]
    fn only_synchronous_calls_must_be_answered_before_continuing() {
        let items = vec![async_function_call("call_async"), async_custom_tool_call("call_custom")];
        let pending = pending_calls(&items).unwrap();
        assert_eq!(pending.len(), 2);
        assert!(pending.iter().all(|call| call.output_optional));
        let ledger = CallLedger::scan(&items).unwrap();
        assert!(!ledger.awaits_output());
        ledger.require_answered().unwrap();

        let mut with_sync = items;
        with_sync.push(function_call("call_sync"));
        let ledger = CallLedger::scan(&with_sync).unwrap();
        assert!(ledger.awaits_output());
        assert!(matches!(
            ledger.require_answered(),
            Err(ExecutorError::Tool(ToolError::MissingOutput { call_id })) if call_id == "call_sync"
        ));
    }

    /// Recorded `OpenAI` behavior: repeated and conflicting outputs for an async call are accepted.
    #[test]
    fn async_calls_accept_repeated_outputs() {
        let items = vec![
            async_function_call("call_1"),
            function_call_output("call_1"),
            function_call_output("call_1"),
            async_custom_tool_call("call_2"),
            custom_tool_call_output("call_2"),
            custom_tool_call_output("call_2"),
        ];
        assert!(pending_calls(&items).unwrap().is_empty());
        assert_invalid(
            &[async_function_call("call_1"), custom_tool_call_output("call_1")],
            "cannot resolve function_call call_id 'call_1'",
        );
    }

    #[test]
    fn unknown_output_is_reported_as_an_unknown_call() {
        let error = pending_calls(&[async_function_call("call_1"), function_call_output("call_other")]).unwrap_err();
        assert!(matches!(
            error,
            ExecutorError::Tool(ToolError::UnknownCallOutput { call_id }) if call_id == "call_other"
        ));
    }

    #[test]
    fn pending_async_calls_do_not_end_the_resolved_prefix() {
        let items = vec![
            InputItem::CompactionTrigger,
            async_function_call("call_async"),
            InputItem::CompactionTrigger,
            function_call("call_sync"),
            InputItem::CompactionTrigger,
        ];
        assert_eq!(
            resolved_prefix_len(&items).unwrap(),
            3,
            "only the sync call ends the prefix"
        );
    }

    /// Repeated outputs for one async call do not accumulate across compactions: a retained history
    /// keeps the call and its latest output, so its size stays bounded per call.
    #[test]
    fn retained_history_keeps_one_output_per_async_call_across_compactions() {
        let compaction = |id: &str| -> InputItem {
            serde_json::from_value(serde_json::json!({"type": "compaction", "id": id, "encrypted_content": "summary"}))
                .unwrap()
        };
        let mut history = vec![async_function_call("call_poll")];
        for round in 0..20 {
            history.push(function_call_output("call_poll"));
            history.push(compaction(&format!("cmp_{round}")));
            history = crate::types::io::input::retain_window(history);
        }
        let kinds: Vec<&str> = history
            .iter()
            .map(|item| match item {
                InputItem::FunctionCall(_) => "call",
                InputItem::FunctionCallOutput(_) => "output",
                InputItem::Compaction(_) => "compaction",
                _ => "other",
            })
            .collect();
        assert_eq!(kinds, ["call", "output", "compaction"]);
    }

    /// Compaction keeps every async call and the last output that answers it; the open ones are
    /// those without an output in the prefix.
    #[test]
    fn call_records_and_open_calls_in_a_prefix() {
        let prefix = vec![
            async_function_call("call_open"),
            async_function_call("call_answered"),
            function_call_output("call_answered"),
            function_call_output("call_answered"),
            function_call("call_sync"),
            function_call_output("call_sync"),
            async_custom_tool_call("call_custom_open"),
        ];
        assert_eq!(
            open_async_call_ids(&prefix),
            HashSet::from(["call_open", "call_custom_open"])
        );
        assert_eq!(
            optional_output_records(&prefix),
            [true, true, false, true, false, false, true],
            "only the last output of the answered call is kept"
        );
    }

    #[test]
    fn a_computer_call_without_actions_awaits_no_output() {
        for (actions, awaits) in [(None, false), (Some(serde_json::json!([{"type": "screenshot"}])), true)] {
            let mut call = serde_json::json!({"type": "computer_call", "id": "cu_1", "call_id": "call_1"});
            call.as_object_mut()
                .unwrap()
                .extend(actions.map(|actions| ("actions".to_owned(), actions)));
            let items = [serde_json::from_value(call).unwrap()];
            let ledger = CallLedger::scan(&items).unwrap();
            assert_eq!(ledger.awaits_output(), awaits);
            assert_eq!(ledger.pending().count(), usize::from(awaits));
        }
    }

    fn items(value: serde_json::Value) -> Vec<InputItem> {
        serde_json::from_value(value).unwrap()
    }

    fn asked(id: &str, record: &str) -> serde_json::Value {
        serde_json::json!({"type": "mcp_approval_request", "id": id, "server_label": "records", "name": "update_record",
            "arguments": serde_json::json!({"record": record}).to_string()})
    }

    fn answered(id: &str, approve: bool) -> serde_json::Value {
        serde_json::json!({"type": "mcp_approval_response", "approval_request_id": id, "approve": approve})
    }

    /// The approved request IDs when the turn's own items are the last `sent` of `history`.
    fn approved_ids(history: &[InputItem], sent: usize) -> Vec<String> {
        let approved = CallLedger::scan(history).unwrap().approved_since(history.len() - sent);
        approved.into_iter().map(|request| request.id).collect()
    }

    fn approval_refusal(history: &[InputItem]) -> McpApprovalError {
        match CallLedger::scan(history).and_then(|ledger| ledger.require_answered()) {
            Err(ExecutorError::Tool(ToolError::McpApproval(error))) => error,
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    #[test]
    fn only_approved_calls_that_have_not_run_are_left() {
        let history = items(serde_json::json!([
            asked("mcpr_ran", "A"), asked("mcpr_denied", "B"), asked("mcpr_open", "C"), asked("mcpr_waiting", "D"),
            answered("mcpr_ran", true),
            {"type": "mcp_call", "id": "mcp_1", "server_label": "records", "name": "update_record",
             "arguments": "{}", "approval_request_id": "mcpr_ran", "output": "ok"},
            answered("mcpr_denied", false), answered("mcpr_open", true)
        ]));
        assert_eq!(
            approved_ids(&history, history.len()),
            ["mcpr_open"],
            "a client that resends its whole history does not run a call again"
        );
        assert!(
            approved_ids(&history[..4], 4).is_empty(),
            "a request alone approves nothing"
        );
    }

    /// `max_tool_calls` can refuse an approved call, which then leaves no `mcp_call` behind.
    #[test]
    fn an_approval_from_an_earlier_turn_starts_nothing() {
        let history = items(serde_json::json!([
            asked("mcpr_1", "A"),
            asked("mcpr_2", "B"),
            answered("mcpr_1", true),
            answered("mcpr_2", true)
        ]));
        assert_eq!(approved_ids(&history, 1), ["mcpr_2"]);
    }

    #[test]
    fn every_approval_request_takes_one_answer() {
        let id = || "mcpr_1".to_owned();
        let unknown = items(serde_json::json!([answered("mcpr_1", true)]));
        assert_eq!(
            approval_refusal(&unknown),
            McpApprovalError::UnknownRequest { id: id() }
        );
        let two = [asked("mcpr_1", "A"), asked("mcpr_2", "B")];
        for (answers, open) in [
            (vec![], vec!["mcpr_1", "mcpr_2"]),
            (vec![answered("mcpr_2", false)], vec!["mcpr_1"]),
            (vec![answered("mcpr_other", true)], vec!["mcpr_1", "mcpr_2"]),
        ] {
            let history = items(two.iter().cloned().chain(answers).collect());
            assert!(CallLedger::scan(&history).unwrap().awaits_output());
            let ids = open.into_iter().map(str::to_owned).collect();
            assert_eq!(approval_refusal(&history), McpApprovalError::Unanswered { ids });
        }
        let early = items(serde_json::json!([answered("mcpr_1", true), asked("mcpr_1", "A")]));
        assert_eq!(
            approval_refusal(&early),
            McpApprovalError::Unanswered { ids: vec![id()] }
        );
        for again in [true, false] {
            let twice = items(serde_json::json!([
                asked("mcpr_1", "A"),
                answered("mcpr_1", true),
                answered("mcpr_1", again)
            ]));
            assert_eq!(approval_refusal(&twice), McpApprovalError::AlreadyAnswered { id: id() });
        }
    }

    /// An answer names a request, never a call that happens to have the same ID.
    #[test]
    fn an_approval_does_not_answer_a_function_call() {
        let history = [
            vec![function_call("call_1")],
            items(serde_json::json!([answered("call_1", true)])),
        ]
        .concat();
        let ledger = CallLedger::scan(&history).unwrap();
        assert!(matches!(
            ledger.require_answered(),
            Err(ExecutorError::Tool(ToolError::MissingOutput { call_id })) if call_id == "call_1"
        ));
        assert!(ledger.approved_since(0).is_empty());
    }

    #[test]
    fn a_copy_of_a_request_does_not_change_what_was_approved() {
        let history = items(serde_json::json!([
            asked("mcpr_1", "A"),
            asked("mcpr_1", "B"),
            answered("mcpr_1", true)
        ]));
        let approved = CallLedger::scan(&history).unwrap().approved_since(0);
        assert_eq!(approved.len(), 1);
        assert_eq!(approved[0].arguments, r#"{"record":"A"}"#);
    }
}
