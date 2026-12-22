//! Bounded MCP result presentation for Responses and Agents sessions.
use crate::tool::ToolError;
use crate::tool::handler::MAX_GATEWAY_TOOL_OUTPUT_BYTES;
use crate::types::tools::McpResultFormat;
use crate::utils::common::serialize_to_string;
use rmcp::model::CallToolResult;

pub(super) fn format_result(result: &CallToolResult, result_format: McpResultFormat) -> Result<String, ToolError> {
    let text = mcp_tool_result_text(result)?;
    match result_format {
        McpResultFormat::Text => Ok(text),
        McpResultFormat::Structured => {
            // Retain the original structured result for APIs that expose MCP content.
            let output = serialize_to_string(result).map_err(|error| ToolError::Execution(error.to_string()))?;
            ensure_mcp_output_size(output.len())?;
            Ok(output)
        }
    }
}

pub(super) fn mcp_tool_result_text(result: &CallToolResult) -> Result<String, ToolError> {
    let mut text = String::new();
    for part in result
        .content
        .iter()
        .filter_map(|content| content.as_text().map(|text| text.text.as_str()))
    {
        let separator_bytes = usize::from(!text.is_empty());
        ensure_mcp_output_size(text.len().saturating_add(separator_bytes).saturating_add(part.len()))?;
        if separator_bytes == 1 {
            text.push('\n');
        }
        text.push_str(part);
    }
    let output = if !text.is_empty() {
        text
    } else if let Some(structured_content) = &result.structured_content {
        let output = serialize_to_string(structured_content)
            .map_err(|error| ToolError::Execution(format!("failed to serialize MCP structured content: {error}")))?;
        ensure_mcp_output_size(output.len())?;
        output
    } else {
        let output = serialize_to_string(&result.content)
            .map_err(|error| ToolError::Execution(format!("failed to serialize MCP tool content: {error}")))?;
        ensure_mcp_output_size(output.len())?;
        output
    };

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
        assert_eq!(format_result(&result, McpResultFormat::Text).unwrap(), "one\ntwo");
        let stored: Value =
            serde_json::from_str(&format_result(&result, McpResultFormat::Structured).unwrap()).unwrap();
        for key in ["content", "structuredContent", "_meta"] {
            assert_eq!(stored[key], wire[key]);
        }
    }
}
