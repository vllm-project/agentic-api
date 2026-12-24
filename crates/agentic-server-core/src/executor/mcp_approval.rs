//! MCP approvals across turns: which gated calls a history asks for, how the client answered, and which approved calls
//! still have to run.
//!
//! The history is the only state. A gated call is stored as its `mcp_approval_request`, the answer as the turn's input,
//! and the call that then ran as an `mcp_call` naming the request, so a stored response and a conversation resume the
//! same way.

use std::collections::HashSet;

use indexmap::IndexMap;

use crate::executor::error::{ExecutorError, ExecutorResult};
use crate::tool::{McpApprovalError, ToolError, ToolRegistry};
use crate::types::event::MessageStatus;
use crate::types::io::{
    FunctionToolCall, InputItem, McpApprovalRequest, McpApprovalResponse, OutputItem, ResponsesInput,
};
use crate::utils::uuid7_str;

#[derive(Debug)]
struct ApprovalRecord<'a> {
    request: &'a McpApprovalRequest,
    answer: Option<&'a McpApprovalResponse>,
    ran: bool,
}

/// The approval requests in a sequence of items, by ID, in the order the model made them.
#[derive(Debug, Default)]
pub(super) struct ApprovalLedger<'a> {
    requests: IndexMap<&'a str, ApprovalRecord<'a>>,
    /// The first answer that names no earlier request.
    unmatched: Option<&'a str>,
}

impl<'a> ApprovalLedger<'a> {
    /// Scans `items` in order. A request takes one answer.
    pub(super) fn scan(items: impl IntoIterator<Item = &'a InputItem>) -> ExecutorResult<Self> {
        let mut ledger = Self::default();
        for item in items {
            match item {
                // The first request with an ID counts: a copy the client sends later cannot change what it approves.
                InputItem::McpApprovalRequest(request) => {
                    ledger.requests.entry(&request.id).or_insert(ApprovalRecord {
                        request,
                        answer: None,
                        ran: false,
                    });
                }
                InputItem::McpApprovalResponse(answer) => ledger.answer(answer)?,
                InputItem::McpCall(call) => {
                    if let Some(id) = call.approval_request_id.as_deref()
                        && let Some(record) = ledger.requests.get_mut(id)
                    {
                        record.ran = true;
                    }
                }
                _ => {}
            }
        }
        Ok(ledger)
    }

    fn answer(&mut self, answer: &'a McpApprovalResponse) -> ExecutorResult<()> {
        let id = answer.approval_request_id.as_str();
        match self.requests.get_mut(id) {
            Some(record) if record.answer.is_some() => {
                return Err(refused(McpApprovalError::AlreadyAnswered { id: id.to_owned() }));
            }
            Some(record) => record.answer = Some(answer),
            None => {
                self.unmatched.get_or_insert(id);
            }
        }
        Ok(())
    }

    /// Refuses a sequence that leaves a request unanswered, or that answers a request it does not hold. As on `OpenAI`,
    /// an answer meant for another history is told which request of this one it left open.
    pub(super) fn require_answered(&self) -> ExecutorResult<()> {
        let open = self.requests.iter().filter(|(_, record)| record.answer.is_none());
        let ids: Vec<_> = open.map(|(id, _)| (*id).to_owned()).collect();
        if !ids.is_empty() {
            return Err(refused(McpApprovalError::Unanswered { ids }));
        }
        match self.unmatched {
            Some(id) => Err(refused(McpApprovalError::UnknownRequest { id: id.to_owned() })),
            None => Ok(()),
        }
    }

    /// The requests that `input`, the turn's own items, approves and whose call has not run, in the order the model
    /// made them. An approval from an earlier turn starts nothing now, also when `max_tool_calls` refused its call
    /// then.
    pub(super) fn approved_by(&self, input: &ResponsesInput) -> Vec<&'a McpApprovalRequest> {
        let answered: HashSet<_> = input
            .mcp_approval_responses()
            .map(|answer| answer.approval_request_id.as_str())
            .collect();
        self.requests
            .iter()
            .filter(|(id, record)| {
                answered.contains(*id) && !record.ran && record.answer.is_some_and(|answer| answer.approve)
            })
            .map(|(_, record)| record.request)
            .collect()
    }
}

fn refused(error: McpApprovalError) -> ExecutorError {
    ToolError::from(error).into()
}

/// The call an approved request asks for, under the name its tool has in this request's registry. The arguments are the
/// ones the client approved.
///
/// # Errors
/// [`McpApprovalError::ToolUnavailable`] when the request no longer declares the server or allows the tool, or when no
/// tool search has loaded it.
pub(super) fn approved_call(request: &McpApprovalRequest, registry: &ToolRegistry) -> ExecutorResult<OutputItem> {
    let tool = registry
        .mcp_tool_by_identity(&request.server_label, &request.name)
        .filter(|tool| !registry.is_deferred(&tool.internal_name))
        .ok_or_else(|| {
            refused(McpApprovalError::ToolUnavailable {
                server_label: request.server_label.clone(),
                tool_name: request.name.clone(),
            })
        })?;
    Ok(OutputItem::FunctionCall(FunctionToolCall {
        agent: None,
        id: uuid7_str("fc_"),
        call_id: uuid7_str("call_"),
        name: tool.internal_name.clone(),
        namespace: None,
        arguments: request.arguments.clone(),
        status: MessageStatus::Completed,
        async_execution: false,
    }))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn items(value: serde_json::Value) -> Vec<InputItem> {
        serde_json::from_value(value).unwrap()
    }

    fn asked(id: &str, record: &str) -> serde_json::Value {
        json!({"type": "mcp_approval_request", "id": id, "server_label": "records", "name": "update_record",
               "arguments": json!({"record": record}).to_string()})
    }

    fn answered(id: &str, approve: bool) -> serde_json::Value {
        json!({"type": "mcp_approval_response", "approval_request_id": id, "approve": approve})
    }

    /// The approved request IDs when the turn's own items are the last `sent` of `history`.
    fn approved_ids(history: &[InputItem], sent: usize) -> Vec<&str> {
        let input = ResponsesInput::from(history[history.len() - sent..].to_vec());
        ApprovalLedger::scan(history)
            .unwrap()
            .approved_by(&input)
            .into_iter()
            .map(|request| request.id.as_str())
            .collect()
    }

    fn refusal(history: &[InputItem]) -> McpApprovalError {
        match ApprovalLedger::scan(history).and_then(|ledger| ledger.require_answered()) {
            Err(ExecutorError::Tool(ToolError::McpApproval(error))) => error,
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    #[test]
    fn only_approved_calls_that_have_not_run_are_left() {
        let history = items(json!([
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
        let history = items(json!([
            asked("mcpr_1", "A"),
            asked("mcpr_2", "B"),
            answered("mcpr_1", true),
            answered("mcpr_2", true)
        ]));
        assert_eq!(approved_ids(&history, 1), ["mcpr_2"]);
    }

    #[test]
    fn every_request_takes_one_answer() {
        let id = || "mcpr_1".to_owned();
        let unknown = items(json!([answered("mcpr_1", true)]));
        assert_eq!(refusal(&unknown), McpApprovalError::UnknownRequest { id: id() });
        let two = [asked("mcpr_1", "A"), asked("mcpr_2", "B")];
        for (answers, open) in [
            (vec![], vec!["mcpr_1", "mcpr_2"]),
            (vec![answered("mcpr_2", false)], vec!["mcpr_1"]),
            (vec![answered("mcpr_other", true)], vec!["mcpr_1", "mcpr_2"]),
        ] {
            let history = items(two.iter().cloned().chain(answers).collect());
            let ids = open.into_iter().map(str::to_owned).collect();
            assert_eq!(refusal(&history), McpApprovalError::Unanswered { ids });
        }
        let early = items(json!([answered("mcpr_1", true), asked("mcpr_1", "A")]));
        assert_eq!(refusal(&early), McpApprovalError::Unanswered { ids: vec![id()] });
        for again in [true, false] {
            let twice = items(json!([
                asked("mcpr_1", "A"),
                answered("mcpr_1", true),
                answered("mcpr_1", again)
            ]));
            assert_eq!(refusal(&twice), McpApprovalError::AlreadyAnswered { id: id() });
        }
    }

    #[test]
    fn a_copy_of_a_request_does_not_change_what_was_approved() {
        let history = items(json!([
            asked("mcpr_1", "A"),
            asked("mcpr_1", "B"),
            answered("mcpr_1", true)
        ]));
        let input = ResponsesInput::from(history.clone());
        let approved = ApprovalLedger::scan(&history).unwrap().approved_by(&input);
        assert_eq!(approved.len(), 1);
        assert_eq!(approved[0].arguments, r#"{"record":"A"}"#);
    }
}
