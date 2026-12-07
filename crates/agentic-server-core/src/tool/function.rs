use std::collections::HashMap;

use crate::types::io::{AllowedTool, FunctionTool, FunctionToolType, ToolChoice};
use crate::types::tools::FunctionToolParam;

use super::async_execution::async_description;
use super::codex::NamespaceMap;
use super::declaration::ToolDeclaration;
use super::handler::{ToolError, ToolHandler};
use super::registry::{ToolEntry, ToolType};

impl From<&FunctionToolParam> for FunctionTool {
    fn from(p: &FunctionToolParam) -> Self {
        Self {
            type_: FunctionToolType::Function,
            name: p.name.as_str().to_owned(),
            description: p.description.clone(),
            parameters: p.parameters.clone(),
            strict: p.strict,
        }
    }
}

/// Handler for `type: "function"` tools.
///
/// Function tools are client-owned: the gateway normalises them for vLLM but
/// never executes them. `FunctionHandler` intentionally implements only
/// [`ToolHandler`], not [`super::handler::GatewayExecutor`] — the type system
/// makes it impossible to call `execute()` on a client-owned tool.
#[derive(Debug)]
pub struct FunctionHandler;

impl ToolHandler for FunctionHandler {
    type ToolParams = FunctionToolParam;

    fn tool_type(&self) -> ToolType {
        ToolType::Function
    }

    fn validate(&self, params: &FunctionToolParam) -> Result<(), ToolError> {
        if params.name.as_str().is_empty() {
            Err(ToolError::Config("function tool must have a non-empty name".into()))
        } else {
            Ok(())
        }
    }

    fn normalize(&self, params: &FunctionToolParam) -> Vec<FunctionTool> {
        vec![Self::model_visible_tool(params)]
    }
}

impl FunctionHandler {
    /// Validates that any `function` selector in `choice` — either a single
    /// [`ToolChoice::Function`] or an [`AllowedTool::Function`] entry — names a
    /// declared function tool or a flattened Codex namespace member.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError::Config`] when the named function is absent from
    /// `declarations`.
    pub(crate) fn validate_tool_choice(
        declarations: Option<&[ToolDeclaration]>,
        namespace_map: Option<&NamespaceMap>,
        choice: &ToolChoice,
    ) -> Result<(), ToolError> {
        let has_tools = declarations.is_some_and(|tools| !tools.is_empty());
        let is_declared_function = |name: &str| {
            declarations.is_some_and(|tools| {
                tools
                    .iter()
                    .any(|tool| matches!(tool, ToolDeclaration::Function(param) if param.name.as_str() == name))
            }) || namespace_map.is_some_and(|map| map.public_member(name).is_some())
        };
        let missing = |name: &str| {
            let label = if has_tools { name } else { "function" };
            ToolError::Config(format!("Tool choice '{label}' not found in 'tools' parameter."))
        };
        match choice {
            ToolChoice::Function {
                namespace: Some(_),
                name,
            } => Err(missing(name.as_str())),
            ToolChoice::Function { namespace: None, name } if !is_declared_function(name.as_str()) => {
                Err(missing(name.as_str()))
            }
            ToolChoice::AllowedTools { tools, .. } => {
                for tool in tools {
                    if let AllowedTool::Function { name } = tool
                        && !is_declared_function(name.as_str())
                    {
                        return Err(missing(name.as_str()));
                    }
                }
                Ok(())
            }
            ToolChoice::Auto
            | ToolChoice::None
            | ToolChoice::Required
            | ToolChoice::Shell
            | ToolChoice::FileSearch
            | ToolChoice::WebSearch
            | ToolChoice::Custom { .. }
            | ToolChoice::Mcp { .. }
            | ToolChoice::Function { namespace: None, .. } => Ok(()),
        }
    }

    /// The declaration the model sees: the public function, with the background-execution hint
    /// when the function is async. Namespace members are normalized through this as well.
    pub(crate) fn model_visible_tool(params: &FunctionToolParam) -> FunctionTool {
        let mut tool = FunctionTool::from(params);
        if params.is_async() {
            tool.description = Some(async_description(tool.description.as_deref()));
        }
        tool
    }
}

pub(crate) fn insert_function_entry(entries: &mut HashMap<String, ToolEntry>, p: &FunctionToolParam) {
    // p.name is NonEmptyToolName — empty names are impossible here
    // (serde rejects them at deserialization time).
    if entries
        .insert(
            p.name.as_str().to_owned(),
            ToolEntry::client(ToolType::Function, None).with_async_execution(p.is_async()),
        )
        .is_some()
    {
        tracing::warn!(name = %p.name, "duplicate tool name — previous definition overwritten");
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use crate::tool::upstream::UpstreamRequestError;
    use crate::types::io::input::ResolvedFiles;
    use crate::types::request_response::RequestPayload;

    fn upstream_error(request: serde_json::Value) -> String {
        let payload: RequestPayload = serde_json::from_value(request).expect("request parses");
        let Err(UpstreamRequestError::Tool(error)) = payload.to_upstream_request(false, &ResolvedFiles::default())
        else {
            panic!("expected tool validation error");
        };
        error.to_string()
    }

    #[test]
    fn declared_function_and_namespace_member_selectors_are_accepted() {
        let tools = json!([
            {"type": "function", "name": "get_weather", "parameters": {"type": "object"}},
            {"type": "namespace", "name": "crm", "description": "CRM", "tools": [
                {"type": "function", "name": "lookup_customer", "parameters": {"type": "object"}}
            ]}
        ]);
        for choice in [
            json!({"type": "function", "name": "get_weather"}),
            json!({"type": "function", "namespace": "crm", "name": "lookup_customer"}),
            json!({"type": "allowed_tools", "mode": "auto", "tools": [{"type": "function", "name": "get_weather"}]}),
            json!({
                "type": "allowed_tools",
                "mode": "auto",
                "tools": [{"type": "function", "name": "agentic_ns__crm__lookup_customer"}]
            }),
        ] {
            let payload: RequestPayload =
                serde_json::from_value(json!({"model": "test", "input": "hi", "tools": tools, "tool_choice": choice}))
                    .expect("request parses");
            payload
                .to_upstream_request(false, &ResolvedFiles::default())
                .expect("declared function choice is accepted");
        }
    }

    #[test]
    fn undeclared_function_selector_matches_responses_api_message() {
        let tools = json!([
            {"type": "function", "name": "get_weather", "parameters": {"type": "object"}},
            {"type": "web_search"},
            {"type": "custom", "name": "raw_patch"},
            {"type": "namespace", "name": "crm", "description": "CRM", "tools": [
                {"type": "function", "name": "lookup_customer", "parameters": {"type": "object"}}
            ]}
        ]);

        for (choice, expected) in [
            (
                json!({"type": "function", "name": "not_declared"}),
                "Tool choice 'not_declared' not found in 'tools' parameter.",
            ),
            (
                json!({"type": "function", "namespace": "crm", "name": "not_declared"}),
                "Tool choice 'not_declared' not found in 'tools' parameter.",
            ),
            (
                json!({"type": "function", "namespace": "other", "name": "lookup_customer"}),
                "Tool choice 'lookup_customer' not found in 'tools' parameter.",
            ),
            (
                json!({"type": "function", "name": "web_search"}),
                "Tool choice 'web_search' not found in 'tools' parameter.",
            ),
            (
                json!({"type": "function", "name": "raw_patch"}),
                "Tool choice 'raw_patch' not found in 'tools' parameter.",
            ),
            (
                json!({"type": "allowed_tools", "mode": "auto", "tools": [{"type": "function", "name": "not_declared"}]}),
                "Tool choice 'not_declared' not found in 'tools' parameter.",
            ),
            (
                json!({
                    "type": "allowed_tools",
                    "mode": "auto",
                    "tools": [{"type": "function", "name": "agentic_ns__crm__not_declared"}]
                }),
                "Tool choice 'agentic_ns__crm__not_declared' not found in 'tools' parameter.",
            ),
        ] {
            let error = upstream_error(json!({"model": "test", "input": "hi", "tools": tools, "tool_choice": choice}));
            assert!(
                error.contains(expected),
                "{choice}: `{error}` should contain `{expected}`"
            );
        }
    }

    #[test]
    fn function_selector_without_declared_tools_names_function_type() {
        let expected = "Tool choice 'function' not found in 'tools' parameter.";
        for choice in [
            json!({"type": "function", "name": "not_declared"}),
            json!({"type": "allowed_tools", "mode": "auto", "tools": [{"type": "function", "name": "not_declared"}]}),
        ] {
            let error = upstream_error(json!({"model": "test", "input": "hi", "tool_choice": choice}));
            assert!(
                error.contains(expected),
                "{choice}: `{error}` should contain `{expected}`"
            );
        }
    }
}
