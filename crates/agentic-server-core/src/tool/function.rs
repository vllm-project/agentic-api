use std::collections::HashMap;

use crate::types::io::{AllowedTool, FunctionTool, FunctionToolType, MultiAgentAction, ToolChoice};
use crate::types::tools::FunctionToolParam;

use super::async_execution::async_description;
use super::codex::NamespaceMap;
use super::declaration::ToolDeclaration;
use super::handler::{ToolError, ToolHandler};
use super::registry::{ToolEntry, ToolType};

/// Whether MCP discovery has filled in the tools of the request's declared MCP servers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum McpDiscoveryState {
    /// Request preparation, before `tools/list`: a server with no discovered tools yet may still offer any
    /// `mcp__`-prefixed name, so such a selector is checked again after discovery.
    PreDiscovery,
    /// Upstream lowering, after discovery: only a tool the server exposes to the model is accepted.
    Discovered,
}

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
    /// [`ToolChoice::Function`] or an [`AllowedTool::Function`] entry — names a function the model is offered: a
    /// declared function tool, a flattened Codex namespace member, a discovered MCP tool the server exposes, or, when
    /// `collaboration` is on, a multi-agent collaboration tool the executor adds.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError::Config`] when the named function is absent from
    /// `declarations`.
    pub(crate) fn validate_tool_choice(
        declarations: Option<&[ToolDeclaration]>,
        namespace_map: Option<&NamespaceMap>,
        choice: &ToolChoice,
        mcp_discovery: McpDiscoveryState,
        collaboration: bool,
    ) -> Result<(), ToolError> {
        let has_tools = declarations.is_some_and(|tools| !tools.is_empty());
        let has_undiscovered_mcp = mcp_discovery == McpDiscoveryState::PreDiscovery
            && declarations.is_some_and(|tools| {
                tools
                    .iter()
                    .any(|tool| matches!(tool, ToolDeclaration::Mcp(param) if param.discovered_tools.is_empty()))
            });
        let is_declared_function = |name: &str| {
            declarations.is_some_and(|tools| {
                tools.iter().any(|tool| match tool {
                    ToolDeclaration::Function(param) => param.name.as_str() == name,
                    ToolDeclaration::Mcp(param) => param.exposed_tools().any(|tool| tool.internal_name == name),
                    // Namespace members resolve through `namespace_map`; the other kinds are not functions.
                    ToolDeclaration::ToolSearch(_)
                    | ToolDeclaration::WebSearch(_)
                    | ToolDeclaration::WebFetch(_)
                    | ToolDeclaration::FileSearch(_)
                    | ToolDeclaration::CodeInterpreter(_)
                    | ToolDeclaration::Shell(_)
                    | ToolDeclaration::Namespace(_)
                    | ToolDeclaration::Custom(_)
                    | ToolDeclaration::Unsupported => false,
                })
            }) || namespace_map.is_some_and(|map| map.public_member(name).is_some())
                || (has_undiscovered_mcp && name.starts_with("mcp__"))
                || (collaboration && MultiAgentAction::from_tool_name(name).is_some())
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
    use crate::types::io::ToolChoiceOrigin;
    use crate::types::io::input::ResolvedFiles;
    use crate::types::request_response::RequestPayload;
    use crate::types::tools::{McpDiscoveredToolParam, ResponsesTool};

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
                json!({"type": "function", "name": "lookup_customer"}),
                "Tool choice 'lookup_customer' not found in 'tools' parameter.",
            ),
            (
                json!({"type": "allowed_tools", "mode": "auto", "tools": [{"type": "function", "name": "lookup_customer"}]}),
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

    /// The Responses API has no `tool_choice.namespace` (it rejects the parameter); the gateway reads one to force a
    /// Codex namespace member and reuses the undeclared-tool message when the namespace and member do not match.
    #[test]
    fn mismatched_namespace_selector_reuses_the_undeclared_tool_message() {
        let tools = json!([
            {"type": "function", "name": "get_weather", "parameters": {"type": "object"}},
            {"type": "namespace", "name": "crm", "description": "CRM", "tools": [
                {"type": "function", "name": "lookup_customer", "parameters": {"type": "object"}}
            ]}
        ]);
        for (choice, expected) in [
            (
                json!({"type": "function", "namespace": "crm", "name": "not_declared"}),
                "Tool choice 'not_declared' not found in 'tools' parameter.",
            ),
            (
                json!({"type": "function", "namespace": "other", "name": "lookup_customer"}),
                "Tool choice 'lookup_customer' not found in 'tools' parameter.",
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
            for request in [
                json!({"model": "test", "input": "hi", "tool_choice": choice}),
                json!({"model": "test", "input": "hi", "tools": [], "tool_choice": choice}),
            ] {
                let error = upstream_error(request);
                assert!(
                    error.contains(expected),
                    "{choice}: `{error}` should contain `{expected}`"
                );
            }
        }
    }

    #[test]
    fn mcp_internal_function_selectors_follow_discovery_and_loaded_state() {
        let mut payload: RequestPayload = serde_json::from_value(json!({
            "model": "test",
            "input": "hi",
            "tools": [{"type": "mcp", "server_label": "stub", "server_url": "https://example.com/mcp"}],
            "tool_choice": {"type": "function", "name": "mcp__stub__echo"}
        }))
        .expect("request parses");

        payload
            .validate_function_tool_choice(ToolChoiceOrigin::Request)
            .expect("pre-discovery defers mcp__ selector");

        let undeclared_with_mcp: RequestPayload = serde_json::from_value(json!({
            "model": "test",
            "input": "hi",
            "tools": [{"type": "mcp", "server_label": "stub", "server_url": "https://example.com/mcp"}],
            "tool_choice": {"type": "function", "name": "not_declared"}
        }))
        .expect("request parses");
        assert!(
            undeclared_with_mcp
                .validate_function_tool_choice(ToolChoiceOrigin::Request)
                .unwrap_err()
                .to_string()
                .contains("Tool choice 'not_declared' not found in 'tools' parameter.")
        );

        if let Some(ResponsesTool::Mcp(server)) = payload.tools.as_deref_mut().and_then(|tools| tools.first_mut()) {
            server.discovered_tools.push(McpDiscoveredToolParam {
                server_label: "stub".to_owned(),
                tool_name: "echo".to_owned(),
                internal_name: "mcp__stub__echo".to_owned(),
                tool: serde_json::from_value(json!({
                    "name": "echo",
                    "inputSchema": {"type": "object"}
                }))
                .expect("discovered MCP tool"),
            });
        }
        payload
            .to_upstream_request(false, &ResolvedFiles::default())
            .expect("discovered MCP tool is accepted");

        if let Some(ResponsesTool::Mcp(server)) = payload.tools.as_deref_mut().and_then(|tools| tools.first_mut()) {
            server.loaded_tool_names = Some(Vec::new());
        }
        assert!(
            payload.to_upstream_request(false, &ResolvedFiles::default()).is_err(),
            "unloaded deferred MCP tool must be rejected post-discovery"
        );
    }

    #[test]
    fn collaboration_tool_selectors_need_multi_agent() {
        for choice in [
            json!({"type": "function", "name": "spawn_agent"}),
            json!({"type": "allowed_tools", "mode": "required", "tools": [{"type": "function", "name": "wait_agent"}]}),
        ] {
            let request = json!({"model": "test", "input": "hi", "tools": [], "tool_choice": choice});
            let error = upstream_error(request.clone());
            assert!(error.contains("not found in 'tools' parameter."), "{choice}: {error}");

            let mut multi_agent = request;
            multi_agent["multi_agent"] = json!({"enabled": true});
            let payload: RequestPayload = serde_json::from_value(multi_agent).expect("request parses");
            payload
                .validate_function_tool_choice(ToolChoiceOrigin::Request)
                .expect("collaboration tool is offered during preparation");
            payload
                .to_upstream_request(false, &ResolvedFiles::default())
                .expect("collaboration tool is offered upstream");
        }
    }

    #[test]
    fn inherited_selector_skips_only_the_function_check() {
        let payload: RequestPayload = serde_json::from_value(json!({
            "model": "test",
            "input": "hi",
            "tools": [{"type": "function", "name": "get_weather", "parameters": {"type": "object"}}],
            "tool_choice": {"type": "allowed_tools", "mode": "auto", "tools": [{"type": "function", "name": "not_declared"}]}
        }))
        .expect("request parses");
        assert!(
            payload
                .validate_function_tool_choice(ToolChoiceOrigin::Request)
                .is_err()
        );
        payload
            .validate_function_tool_choice(ToolChoiceOrigin::Stored)
            .expect("a stored selector continues");
        let upstream = payload
            .to_upstream_request_with_origin(false, &ResolvedFiles::default(), ToolChoiceOrigin::Stored)
            .expect("a stored selector is forwarded as before");
        assert_eq!(
            serde_json::to_value(upstream.tool_choice).expect("tool_choice serializes")["tools"][0]["name"],
            "not_declared"
        );

        let custom: RequestPayload = serde_json::from_value(json!({
            "model": "test",
            "input": "hi",
            "tools": [{"type": "function", "name": "get_weather", "parameters": {"type": "object"}}],
            "tool_choice": {"type": "custom", "name": "not_declared"}
        }))
        .expect("request parses");
        assert!(
            custom
                .to_upstream_request_with_origin(false, &ResolvedFiles::default(), ToolChoiceOrigin::Stored)
                .is_err(),
            "other selector checks still apply to a stored selector"
        );
    }
}
