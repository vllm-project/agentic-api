//! A request-scoped binding. The authenticated session fixes the tenant and stores before inference.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use super::AgentSessionHandler;
use crate::tool::{FunctionHandler, GatewayExecutor, ToolError, ToolHandler, ToolOutput, ToolRegistry, ToolType};
use crate::types::agent_sessions::history::tool::{HistoryAccess, HistoryOperation};
use crate::types::event::MessageStatus;
use crate::types::io::{FunctionTool, FunctionToolCall, GatewayCallStatus, OutputItem};
use crate::types::tools::FunctionToolParam;
use crate::utils::common::serialize_to_string;

struct HistoryHandler {
    sessions: AgentSessionHandler,
    access: Arc<HistoryAccess>,
}

impl AgentSessionHandler {
    pub(crate) fn bind_history(
        &self,
        registry: &mut ToolRegistry,
        access: &Arc<HistoryAccess>,
    ) -> Result<(), ToolError> {
        registry.attach_history(HistoryHandler {
            sessions: self.clone(),
            access: Arc::clone(access),
        })
    }
}

impl ToolHandler for HistoryHandler {
    type ToolParams = FunctionToolParam;

    fn tool_type(&self) -> ToolType {
        ToolType::History
    }

    fn validate(&self, params: &FunctionToolParam) -> Result<(), ToolError> {
        FunctionHandler.validate(params)
    }

    fn normalize(&self, params: &FunctionToolParam) -> Vec<FunctionTool> {
        FunctionHandler.normalize(params)
    }
}

impl GatewayExecutor for HistoryHandler {
    type ExecutionParams = HistoryOperation;

    fn execute(
        &self,
        call_id: &str,
        _: &str,
        arguments: &str,
        operation: &HistoryOperation,
    ) -> Pin<Box<dyn Future<Output = Result<ToolOutput, ToolError>> + Send + '_>> {
        let query = operation.parse(arguments);
        let call_id = call_id.to_owned();
        Box::pin(async move {
            let query = query.map_err(|message| ToolError::Execution(message.into()))?;
            let answer = self
                .sessions
                .store
                .query_history(&self.access, &query)
                .await
                .map_err(|_| ToolError::Execution("History is unavailable.".into()))?
                .ok_or_else(|| ToolError::Execution("History session is unavailable".into()))?;
            let text = serialize_to_string(&answer)
                .map_err(|_| ToolError::Execution("History message could not be encoded.".into()))?;
            Ok(ToolOutput::success(call_id, text))
        })
    }

    fn supports_parallel_execution(&self) -> bool {
        true
    }

    fn started_output(&self, call: &FunctionToolCall, _: &HistoryOperation) -> Option<OutputItem> {
        let mut call = call.clone();
        call.status = MessageStatus::InProgress;
        Some(OutputItem::FunctionCall(call))
    }

    fn public_output(
        &self,
        call: &FunctionToolCall,
        _: &ToolOutput,
        _: GatewayCallStatus,
        _: &HistoryOperation,
    ) -> Option<OutputItem> {
        let mut call = call.clone();
        call.status = MessageStatus::Completed;
        Some(OutputItem::FunctionCall(call))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::AgentStore;
    use serde_json::json;
    use std::collections::BTreeSet;

    #[test]
    fn history_preserves_the_calling_agent_and_call_identity() {
        let handler = HistoryHandler {
            sessions: AgentSessionHandler::new(AgentStore::disabled()),
            access: Arc::new(HistoryAccess {
                tenant: "owner".into(),
                session: "sess_reader".into(),
                stores: BTreeSet::new(),
            }),
        };
        let call = serde_json::from_value(json!({
            "id":"fc_lookup","call_id":"call_lookup","name":"history.list","arguments":"{}",
            "agent":{"agent_name":"/root/planner"},"status":"in_progress"
        }))
        .unwrap();
        let result = ToolOutput::success("call_lookup", "{}");
        for frame in [
            handler.started_output(&call, &HistoryOperation::List),
            handler.public_output(&call, &result, GatewayCallStatus::Completed, &HistoryOperation::List),
        ] {
            let Some(OutputItem::FunctionCall(item)) = frame else {
                panic!("missing history call")
            };
            assert_eq!(item.agent.unwrap().agent_name, "/root/planner");
            assert_eq!(item.call_id, "call_lookup");
        }
    }
}
