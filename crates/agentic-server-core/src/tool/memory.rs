//! Model-facing memory calls. The session mode supplies the notes and the authenticated access grant.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use futures::future::BoxFuture;
use serde_json::json;

use super::history::function_item;
use crate::tool::{GatewayExecutor, ToolError, ToolHandler, ToolOutput, ToolType};
use crate::types::agent_sessions::memory::tool::{MemoryAccess, MemoryAnswer, MemoryCall, MemoryOperation};
use crate::types::event::MessageStatus;
use crate::types::io::{FunctionTool, FunctionToolCall, FunctionToolType, GatewayCallStatus, OutputItem};
use crate::utils::common::serialize_to_string;

/// Typed access to the notes; the provider owns access checks and persistence.
pub(crate) trait MemoryProvider: Send + Sync + 'static {
    fn call_memory(
        &self,
        access: Arc<MemoryAccess>,
        call: MemoryCall,
    ) -> BoxFuture<'_, Result<MemoryAnswer, ToolError>>;
}

pub(crate) struct MemoryHandler {
    provider: Option<Arc<dyn MemoryProvider>>,
}

impl MemoryHandler {
    pub(crate) fn new(provider: Arc<dyn MemoryProvider>) -> Self {
        Self {
            provider: Some(provider),
        }
    }

    pub(crate) const fn spec_only() -> Self {
        Self { provider: None }
    }
}

impl ToolHandler for MemoryHandler {
    type ToolParams = MemoryAccess;

    fn tool_type(&self) -> ToolType {
        ToolType::Memory
    }

    fn validate(&self, _: &MemoryAccess) -> Result<(), ToolError> {
        Ok(())
    }

    fn normalize(&self, _: &MemoryAccess) -> Vec<FunctionTool> {
        MemoryOperation::ALL
            .into_iter()
            .map(MemoryOperation::function_tool)
            .collect()
    }
}

impl GatewayExecutor for MemoryHandler {
    type ExecutionParams = (Arc<MemoryAccess>, MemoryOperation);

    fn execute(
        &self,
        call_id: &str,
        _: &str,
        arguments: &str,
        params: &Self::ExecutionParams,
    ) -> Pin<Box<dyn Future<Output = Result<ToolOutput, ToolError>> + Send + '_>> {
        let call = params.1.parse(arguments);
        let access = Arc::clone(&params.0);
        let call_id = call_id.to_owned();
        Box::pin(async move {
            let call = call.map_err(|message| ToolError::Execution(message.into()))?;
            let provider = self
                .provider
                .as_ref()
                .ok_or_else(|| ToolError::Config("Memory provider is unavailable".into()))?;
            let answer = provider.call_memory(access, call).await?;
            let text = serialize_to_string(&answer)
                .map_err(|_| ToolError::Execution("Memory answer could not be encoded.".into()))?;
            Ok(ToolOutput::success(call_id, text))
        })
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

impl MemoryOperation {
    fn function_tool(self) -> FunctionTool {
        let path = json!({"type":"string","description":"Relative file path, for example preferences.md."});
        let (description, properties, required) = match self {
            Self::Search => (
                "Search the text of the saved notes. Returns matching lines with their line numbers.",
                json!({"query":{"type":"string"},"path_prefix":{"type":["string","null"]},"max_files":{"type":"integer","minimum":1,"default":20},"max_matches_per_file":{"type":"integer","minimum":1,"default":10},"recent_file_first":{"type":"boolean","default":true}}),
                vec!["query"],
            ),
            Self::List => (
                "List the saved notes with their size.",
                json!({"prefix":{"type":["string","null"]},"max_results":{"type":"integer","minimum":1,"default":100},"file_order_by":{"type":"string","enum":["updated_at","name"],"default":"updated_at"},"file_order":{"type":"string","enum":["ascending","descending"],"default":"descending"}}),
                vec![],
            ),
            Self::ReadFile => (
                "Read a saved note, or the inclusive range from start_line to stop_line. Positive lines count from 1; negative lines count back from the end.",
                json!({"path":path,"start_line":{"type":["integer","null"]},"stop_line":{"type":["integer","null"]}}),
                vec!["path"],
            ),
            Self::WriteFile => (
                "Save a note, replacing the whole text of an existing one. Read a note before you change it.",
                json!({"path":path,"text":{"type":"string"}}),
                vec!["path", "text"],
            ),
            Self::AppendToFile => (
                "Append text to a saved note, creating it if it does not exist. Text is appended without an extra newline.",
                json!({"path":path,"text":{"type":"string"}}),
                vec!["path", "text"],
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
    use crate::tool::ownership::GatewayBinding;

    #[tokio::test]
    async fn a_cut_off_note_is_not_written_and_its_call_stays_incomplete() {
        let access = MemoryAccess {
            tenant: "owner".into(),
            store: "memstore_one".into(),
        };
        let params = (Arc::new(access), MemoryOperation::WriteFile);
        let binding = GatewayBinding::new(Arc::new(MemoryHandler::spec_only()), params);
        let call = serde_json::from_value(json!({
            "id":"fc_note","call_id":"call_note","name":"notes.write_file",
            "arguments":r#"{"path":"a.md","text":"half"}"#,"status":"incomplete"
        }))
        .unwrap();
        let error = binding.execute(&call).await.unwrap_err();
        assert!(error.to_string().contains("cut off"), "{error}");
        let output = ToolOutput::failure("call_note", "cut off");
        let item = binding.public_output(&call, &output, GatewayCallStatus::Failed);
        assert!(matches!(item, Some(OutputItem::FunctionCall(call)) if call.status == MessageStatus::Incomplete));
    }
}
