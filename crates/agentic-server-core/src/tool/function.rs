use std::collections::HashMap;

use crate::types::io::{AllowedTool, FunctionTool, FunctionToolType, MultiAgentAction, ToolChoice};
use crate::types::tools::FunctionToolParam;

use super::async_execution::async_description;
use super::codex::NamespaceMap;
use super::declaration::ToolDeclaration;
use super::handler::{ToolChoiceSelector, ToolError, ToolHandler};
use super::registry::{ToolEntry, ToolType};

/// Whether MCP discovery has filled in the tools of the request's declared MCP servers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum McpDiscoveryState {
    /// Before `tools/list`: a server with no discovered tools yet may still offer any `mcp__`-prefixed name, so such a
    /// selector is accepted here and checked again after discovery.
    PreDiscovery,
    /// After discovery, or on a path that discovers nothing: only a tool a server exposes to the model is accepted.
    Discovered,
}

/// The prefix of the name a discovered MCP tool is offered to the model under.
const MCP_FUNCTION_PREFIX: &str = "mcp__";

/// Which of a selector's function names a check covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SelectedNames {
    /// Every name: a selector the request sends.
    All,
    /// Only discovered MCP tool names, which only this request's discovery can confirm: a selector inherited from a
    /// stored turn, whose other names the version that stored it accepted.
    Mcp,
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
    /// `collaboration` is on, a multi-agent collaboration tool the executor adds. `names` limits the check to the names
    /// it covers.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError::ToolChoiceNotFound`] when the named function is absent from
    /// `declarations`.
    pub(crate) fn validate_tool_choice(
        declarations: Option<&[ToolDeclaration]>,
        namespace_map: Option<&NamespaceMap>,
        choice: &ToolChoice,
        mcp_discovery: McpDiscoveryState,
        collaboration: bool,
        names: SelectedNames,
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
                    | ToolDeclaration::History(_)
                    | ToolDeclaration::Memory(_)
                    | ToolDeclaration::CodeInterpreter(_)
                    | ToolDeclaration::Shell(_)
                    | ToolDeclaration::Computer(_)
                    | ToolDeclaration::Namespace(_)
                    | ToolDeclaration::Custom(_)
                    | ToolDeclaration::Unsupported => false,
                })
            }) || namespace_map.is_some_and(|map| map.public_member(name).is_some())
                || (has_undiscovered_mcp && name.starts_with(MCP_FUNCTION_PREFIX))
                || (collaboration && MultiAgentAction::from_tool_name(name).is_some())
        };
        let unoffered = |name: &str| {
            (names == SelectedNames::All || name.starts_with(MCP_FUNCTION_PREFIX)) && !is_declared_function(name)
        };
        let missing = |name: &str, selector| ToolError::ToolChoiceNotFound {
            name: if has_tools { name } else { "function" }.to_owned(),
            selector,
        };
        match choice {
            // A namespace and member that did not resolve to a flattened member.
            ToolChoice::Function {
                namespace: Some(_),
                name,
            } if names == SelectedNames::All => Err(missing(name.as_str(), ToolChoiceSelector::Function)),
            ToolChoice::Function { namespace: None, name } if unoffered(name.as_str()) => {
                Err(missing(name.as_str(), ToolChoiceSelector::Function))
            }
            ToolChoice::AllowedTools { tools, .. } => {
                for tool in tools {
                    if let AllowedTool::Function { name } = tool
                        && unoffered(name.as_str())
                    {
                        return Err(missing(name.as_str(), ToolChoiceSelector::AllowedToolsEntry));
                    }
                }
                Ok(())
            }
            ToolChoice::Auto
            | ToolChoice::None
            | ToolChoice::Required
            | ToolChoice::Shell
            | ToolChoice::Computer
            | ToolChoice::FileSearch
            | ToolChoice::WebSearch
            | ToolChoice::Custom { .. }
            | ToolChoice::Mcp { .. }
            | ToolChoice::Function { .. } => Ok(()),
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

    use super::{McpDiscoveryState, SelectedNames};
    use crate::types::io::input::ResolvedFiles;
    use crate::types::request_response::RequestPayload;
    use crate::types::tools::{McpDiscoveredToolParam, ResponsesTool};

    fn selector_error(request: serde_json::Value) -> String {
        let payload: RequestPayload = serde_json::from_value(request).expect("request parses");
        payload
            .validate_function_tool_choice(McpDiscoveryState::Discovered, SelectedNames::All)
            .expect_err("expected a function selector error")
            .to_string()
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
                .validate_function_tool_choice(McpDiscoveryState::Discovered, SelectedNames::All)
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
            let error = selector_error(json!({"model": "test", "input": "hi", "tools": tools, "tool_choice": choice}));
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
            let error = selector_error(json!({"model": "test", "input": "hi", "tools": tools, "tool_choice": choice}));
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
                let error = selector_error(request);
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
            .validate_function_tool_choice(McpDiscoveryState::PreDiscovery, SelectedNames::All)
            .expect("pre-discovery defers mcp__ selector");
        assert!(
            payload
                .validate_function_tool_choice(McpDiscoveryState::Discovered, SelectedNames::All)
                .is_err(),
            "a path that discovers nothing offers no MCP tool"
        );

        let undeclared_with_mcp: RequestPayload = serde_json::from_value(json!({
            "model": "test",
            "input": "hi",
            "tools": [{"type": "mcp", "server_label": "stub", "server_url": "https://example.com/mcp"}],
            "tool_choice": {"type": "function", "name": "not_declared"}
        }))
        .expect("request parses");
        assert!(
            undeclared_with_mcp
                .validate_function_tool_choice(McpDiscoveryState::PreDiscovery, SelectedNames::All)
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
            .validate_function_tool_choice(McpDiscoveryState::Discovered, SelectedNames::All)
            .expect("discovered MCP tool is accepted");

        if let Some(ResponsesTool::Mcp(server)) = payload.tools.as_deref_mut().and_then(|tools| tools.first_mut()) {
            server.loaded_tool_names = Some(Vec::new());
        }
        assert!(
            payload
                .validate_function_tool_choice(McpDiscoveryState::Discovered, SelectedNames::All)
                .is_err(),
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
            let error = selector_error(request.clone());
            assert!(error.contains("not found in 'tools' parameter."), "{choice}: {error}");

            let mut multi_agent = request;
            multi_agent["multi_agent"] = json!({"enabled": true});
            let payload: RequestPayload = serde_json::from_value(multi_agent).expect("request parses");
            for discovery in [McpDiscoveryState::PreDiscovery, McpDiscoveryState::Discovered] {
                payload
                    .validate_function_tool_choice(discovery, SelectedNames::All)
                    .expect("collaboration tool is offered");
            }
        }
    }

    /// Lowering checks no function selector: the executor checks one the request sends and lets one inherited from a
    /// stored turn through, so such a selector reaches upstream as the version that stored it forwarded it.
    #[test]
    fn lowering_forwards_a_function_selector_unchecked() {
        let payload: RequestPayload = serde_json::from_value(json!({
            "model": "test",
            "input": "hi",
            "tools": [{"type": "function", "name": "get_weather", "parameters": {"type": "object"}}],
            "tool_choice": {"type": "allowed_tools", "mode": "auto", "tools": [{"type": "function", "name": "not_declared"}]}
        }))
        .expect("request parses");
        let upstream = payload
            .to_upstream_request(false, &ResolvedFiles::default())
            .expect("lowering leaves function selectors to the executor");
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
            custom.to_upstream_request(false, &ResolvedFiles::default()).is_err(),
            "lowering still checks the other selectors"
        );
    }

    /// An inherited selector has only its discovered MCP tool names checked, and only once discovery has run.
    #[test]
    fn inherited_selector_checks_only_mcp_names_after_discovery() {
        let mut payload: RequestPayload = serde_json::from_value(json!({
            "model": "test",
            "input": "hi",
            "tools": [{"type": "mcp", "server_label": "stub", "server_url": "https://example.com/mcp"}],
            "tool_choice": {"type": "allowed_tools", "mode": "auto", "tools": [
                {"type": "function", "name": "not_declared"},
                {"type": "function", "name": "mcp__stub__missing"}
            ]}
        }))
        .expect("request parses");
        payload
            .validate_function_tool_choice(McpDiscoveryState::PreDiscovery, SelectedNames::Mcp)
            .expect("before discovery an MCP name may still be offered");
        if let Some(ResponsesTool::Mcp(server)) = payload.tools.as_deref_mut().and_then(|tools| tools.first_mut()) {
            server.discovered_tools.push(McpDiscoveredToolParam {
                server_label: "stub".to_owned(),
                tool_name: "echo".to_owned(),
                internal_name: "mcp__stub__echo".to_owned(),
                tool: serde_json::from_value(json!({"name": "echo", "inputSchema": {"type": "object"}}))
                    .expect("discovered MCP tool"),
            });
        }
        let error = payload
            .validate_function_tool_choice(McpDiscoveryState::Discovered, SelectedNames::Mcp)
            .expect_err("an MCP tool the server does not expose is rejected");
        assert!(
            error
                .to_string()
                .contains("Tool choice 'mcp__stub__missing' not found in 'tools' parameter."),
            "{error}"
        );

        payload.tool_choice = Some(
            serde_json::from_value(json!({"type": "allowed_tools", "mode": "auto", "tools": [
                {"type": "function", "name": "not_declared"},
                {"type": "function", "name": "mcp__stub__echo"}
            ]}))
            .expect("selector parses"),
        );
        payload
            .validate_function_tool_choice(McpDiscoveryState::Discovered, SelectedNames::Mcp)
            .expect("other names of an inherited selector are left as stored");
        assert!(
            payload
                .validate_function_tool_choice(McpDiscoveryState::Discovered, SelectedNames::All)
                .is_err(),
            "a selector the request sends has every name checked"
        );
    }
}
