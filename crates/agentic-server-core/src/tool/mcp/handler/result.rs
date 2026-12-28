//! Bounded MCP result presentation for Responses and Agents sessions.
use crate::tool::handler::MAX_GATEWAY_TOOL_OUTPUT_BYTES;
use crate::tool::{ToolError, ToolOutput};
use crate::types::tools::{McpResultFormat, mcp_result_text};
use crate::utils::common::serialize_to_string;
use rmcp::model::CallToolResult;

pub(super) fn format_result(
    call_id: String,
    result: &CallToolResult,
    result_format: McpResultFormat,
) -> Result<ToolOutput, ToolError> {
    let text = mcp_tool_result_text(result)?;
    let public_output = match result_format {
        McpResultFormat::Text => None,
        McpResultFormat::Structured => {
            // Retain the original structured result for APIs that expose MCP content; the model reads the text.
            let output = serialize_to_string(result).map_err(|error| ToolError::Execution(error.to_string()))?;
            ensure_mcp_output_size(output.len())?;
            Some(output)
        }
    };
    Ok(ToolOutput {
        public_output,
        ..ToolOutput::success(call_id, text)
    })
}

pub(super) fn mcp_tool_result_text(result: &CallToolResult) -> Result<String, ToolError> {
    let output = mcp_result_text(result)
        .map_err(|error| ToolError::Execution(format!("failed to serialize MCP tool content: {error}")))?;
    ensure_mcp_output_size(output.len())?;
    if result.is_error == Some(true) {
        Err(ToolError::Execution(output))
    } else {
        Ok(output)
    }
}

fn ensure_mcp_output_size(bytes: usize) -> Result<(), ToolError> {
    if bytes > MAX_GATEWAY_TOOL_OUTPUT_BYTES {
        return Err(ToolError::Execution(format!(
            "MCP tool output exceeded {MAX_GATEWAY_TOOL_OUTPUT_BYTES} bytes"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    #[test]
    fn sessions_keep_all_mcp_content_while_responses_keep_text() {
        let wire = serde_json::json!({"content":[{"type":"text","text":"one"},{"type":"image","data":"AA==","mimeType":"image/png"},{"type":"text","text":"two"}],"structuredContent":{"answer":42},"_meta":{"trace":"test"},"isError":false});
        let result: CallToolResult = serde_json::from_value(wire.clone()).unwrap();
        let text = format_result("call".to_owned(), &result, McpResultFormat::Text).unwrap();
        assert_eq!((text.output.as_str(), text.public_output), ("one\ntwo", None));
        let structured = format_result("call".to_owned(), &result, McpResultFormat::Structured).unwrap();
        assert_eq!(structured.output, "one\ntwo");
        let stored: Value = serde_json::from_str(&structured.public_output.unwrap()).unwrap();
        for key in ["content", "structuredContent", "_meta"] {
            assert_eq!(stored[key], wire[key]);
        }
    }
}
