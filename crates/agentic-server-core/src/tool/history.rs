//! Model-facing history calls. The session mode supplies the query provider and authenticated access grant.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use futures::future::BoxFuture;
use serde_json::json;

use crate::tool::{GatewayExecutor, ToolError, ToolHandler, ToolOutput, ToolType};
use crate::types::agent_sessions::history::tool::{HistoryAccess, HistoryAnswer, HistoryOperation, HistoryQuery};
use crate::types::event::MessageStatus;
use crate::types::io::{FunctionTool, FunctionToolCall, FunctionToolType, GatewayCallStatus, OutputItem};
use crate::utils::common::serialize_to_string;

/// Typed query interface; the provider owns access checks and persistence.
pub(crate) trait HistoryProvider: Send + Sync + 'static {
    fn query_history(
        &self,
        access: Arc<HistoryAccess>,
        query: HistoryQuery,
    ) -> BoxFuture<'_, Result<Option<HistoryAnswer>, ToolError>>;
}

pub(crate) struct HistoryHandler {
    provider: Option<Arc<dyn HistoryProvider>>,
}

impl HistoryHandler {
    pub(crate) fn new(provider: Arc<dyn HistoryProvider>) -> Self {
        Self {
            provider: Some(provider),
        }
    }

    pub(crate) const fn spec_only() -> Self {
        Self { provider: None }
    }
}

impl ToolHandler for HistoryHandler {
    type ToolParams = HistoryAccess;

    fn tool_type(&self) -> ToolType {
        ToolType::History
    }

    fn validate(&self, params: &HistoryAccess) -> Result<(), ToolError> {
        if params.stores.is_empty() {
            return Err(ToolError::Config("History requires an admitted store binding".into()));
        }
        Ok(())
    }

    fn normalize(&self, _: &HistoryAccess) -> Vec<FunctionTool> {
        HistoryOperation::ALL
            .into_iter()
            .map(HistoryOperation::function_tool)
            .collect()
    }
}

impl GatewayExecutor for HistoryHandler {
    type ExecutionParams = (Arc<HistoryAccess>, HistoryOperation);

    fn execute(
        &self,
        call_id: &str,
        _: &str,
        arguments: &str,
        params: &Self::ExecutionParams,
    ) -> Pin<Box<dyn Future<Output = Result<ToolOutput, ToolError>> + Send + '_>> {
        let query = params.1.parse(arguments);
        let access = Arc::clone(&params.0);
        let call_id = call_id.to_owned();
        Box::pin(async move {
            let query = query.map_err(|message| ToolError::Execution(message.into()))?;
            let provider = self
                .provider
                .as_ref()
                .ok_or_else(|| ToolError::Config("History query provider is unavailable".into()))?;
            let answer = provider
                .query_history(access, query)
                .await?
                .ok_or_else(|| ToolError::Execution("History session is unavailable".into()))?;
            let text = serialize_to_string(&answer)
                .map_err(|_| ToolError::Execution("History message could not be encoded.".into()))?;
            Ok(ToolOutput::success(call_id, text))
        })
    }

    fn supports_parallel_execution(&self) -> bool {
        true
    }

    fn started_output(&self, call: &FunctionToolCall, _: &Self::ExecutionParams) -> Option<OutputItem> {
        Some(function_item(call, MessageStatus::InProgress))
    }

    fn public_output(
        &self,
        call: &FunctionToolCall,
        _: &ToolOutput,
        _: GatewayCallStatus,
        _: &Self::ExecutionParams,
    ) -> Option<OutputItem> {
        Some(function_item(call, call.status.ended()))
    }
}

/// A function call that the gateway runs stays a public function call.
pub(super) fn function_item(call: &FunctionToolCall, status: MessageStatus) -> OutputItem {
    OutputItem::FunctionCall(FunctionToolCall { status, ..call.clone() })
}

impl HistoryOperation {
    fn function_tool(self) -> FunctionTool {
        let (description, properties, required) = match self {
            Self::Search => (
                "Search messages in attached sessions. Optionally restrict to a session ID.",
                json!({"query":{"type":"string","minLength":1},"session_id":{"type":"string"},"limit":{"type":"integer","minimum":1,"maximum":100},"cursor":{"type":"string"}}),
                vec!["query"],
            ),
            Self::List => (
                "List message references and snippets in a session. Continue using next_cursor.",
                json!({"session_id":{"type":"string"},"limit":{"type":"integer","minimum":1,"maximum":100},"cursor":{"type":"string"}}),
                vec!["session_id"],
            ),
            Self::Read => (
                "Read the original message using the exact reference from history.search or history.list.",
                json!({"ref":{"type":"object","properties":{"session_id":{"type":"string"},"turn_id":{"type":"string"},"item_id":{"type":"string"}},"required":["session_id","turn_id","item_id"],"additionalProperties":false},"offset":{"type":"integer","minimum":0},"limit_chars":{"type":"integer","minimum":1}}),
                vec!["ref"],
            ),
        };
        FunctionTool {
            type_: FunctionToolType::Function,
            name: self.name().into(),
            description: Some(description.into()),
            parameters: Some(
                json!({"type":"object","properties":properties,"required":required,"additionalProperties":false}),
            ),
            strict: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::modes::agent_sessions::AgentSessionHandler;
    use crate::storage::AgentStore;
    use crate::tool::{GatewayExecutors, ToolOwnership, ToolRegistry};
    use crate::types::io::input::ResolvedFiles;
    use crate::types::request_response::RequestPayload;
    use serde_json::json;
    use std::collections::BTreeSet;

    #[tokio::test]
    async fn history_access_cannot_be_supplied_by_json_or_a_function_name() {
        let request: RequestPayload = serde_json::from_value(json!({
            "model":"test", "input":"hello", "history_access":{
                "tenant":"owner","session":"sess_private","stores":["histstore_private"]
            },
            "tools":[{"type":"function","name":"history.search","parameters":{"type":"object"}}]
        }))
        .unwrap();
        assert!(request.history_access.is_none());
        let mut declarations = request.tool_declarations().unwrap();
        let registry = ToolRegistry::build_with_handlers(&mut declarations, &mut GatewayExecutors::default())
            .await
            .unwrap();
        let entry = registry.lookup("history.search").unwrap();
        assert!(matches!(entry.ownership, ToolOwnership::Client));
        assert!(registry.lookup("history.list").is_none());
    }

    #[test]
    fn admitted_history_is_normalized_but_compaction_offers_no_tools() {
        let request = RequestPayload {
            model: "test".into(),
            history_access: Some(Arc::new(HistoryAccess {
                tenant: "owner".into(),
                session: "sess_reader".into(),
                stores: BTreeSet::from(["histstore_private".into()]),
            })),
            ..RequestPayload::default()
        };
        let files = ResolvedFiles::default();
        let upstream = serde_json::to_value(request.to_upstream_request(false, &files).unwrap()).unwrap();
        assert_eq!(upstream["tools"].as_array().unwrap().len(), 3);
        assert_eq!(
            upstream["tools"][0]["parameters"]["properties"]["cursor"]["type"],
            "string"
        );
        assert!(!upstream.to_string().contains("histstore_private"));
        let summary = request.summary_settings();
        assert!(summary.history_access.is_none());
        let upstream = serde_json::to_value(summary.to_upstream_request(false, &files).unwrap()).unwrap();
        assert!(upstream["tools"].is_null());
    }

    fn list_params() -> (Arc<HistoryAccess>, HistoryOperation) {
        let access = HistoryAccess {
            tenant: "owner".into(),
            session: "sess_reader".into(),
            stores: BTreeSet::from(["histstore_one".into()]),
        };
        (Arc::new(access), HistoryOperation::List)
    }

    #[test]
    fn history_preserves_the_calling_agent_and_call_identity() {
        let handler = HistoryHandler::new(Arc::new(AgentSessionHandler::new(AgentStore::disabled())));
        let params = list_params();
        let call = serde_json::from_value(json!({
            "id":"fc_lookup","call_id":"call_lookup","name":"history.list","arguments":"{}",
            "agent":{"agent_name":"/root/planner"},"status":"in_progress"
        }))
        .unwrap();
        let result = ToolOutput::success("call_lookup", "{}");
        for frame in [
            handler.started_output(&call, &params),
            handler.public_output(&call, &result, GatewayCallStatus::Completed, &params),
        ] {
            let Some(OutputItem::FunctionCall(item)) = frame else {
                panic!("missing history call")
            };
            assert_eq!(item.agent.unwrap().agent_name, "/root/planner");
            assert_eq!(item.call_id, "call_lookup");
        }
    }

    #[test]
    fn a_cut_off_history_call_stays_incomplete() {
        let handler = HistoryHandler::new(Arc::new(AgentSessionHandler::new(AgentStore::disabled())));
        let params = list_params();
        let call = serde_json::from_value(json!({
            "id":"fc_lookup","call_id":"call_lookup","name":"history.list","arguments":"{}","status":"incomplete"
        }))
        .unwrap();
        let result = ToolOutput::failure("call_lookup", "cut off");
        let item = handler.public_output(&call, &result, GatewayCallStatus::Failed, &params);
        assert!(matches!(item, Some(OutputItem::FunctionCall(call)) if call.status == MessageStatus::Incomplete));
    }
}
