//! MCP `tool_choice` selectors. An `mcp` selector or `allowed_tools` entry names a declared server and, optionally,
//! one of its tools; the upstream receives it as the functions the server's discovered tools are offered as.

use super::McpHandler;
use crate::tool::declaration::ToolDeclaration;
use crate::tool::function::McpDiscoveryState;
use crate::tool::handler::{NOT_LOADED_MESSAGE, ToolChoiceSelector, ToolError};
use crate::types::io::{AllowedTool, AllowedToolsMode, ToolChoice};
use crate::types::tools::{McpToolParam, NonEmptyToolName};

impl McpHandler {
    /// Whether `choice` is an `mcp` selector or an `allowed_tools` selector with an `mcp` entry.
    pub(crate) fn selects_mcp(choice: &ToolChoice) -> bool {
        match choice {
            ToolChoice::Mcp { .. } => true,
            ToolChoice::AllowedTools { tools, .. } => tools.iter().any(|tool| matches!(tool, AllowedTool::Mcp { .. })),
            ToolChoice::Auto
            | ToolChoice::None
            | ToolChoice::Required
            | ToolChoice::Shell
            | ToolChoice::Computer
            | ToolChoice::FileSearch
            | ToolChoice::WebSearch
            | ToolChoice::Function { .. }
            | ToolChoice::Custom { .. } => false,
        }
    }

    /// Checks the `mcp` selector or `allowed_tools` entries in `choice`: each must name a declared server, and once
    /// discovery has run, a single selector must name a tool the server offers the model.
    ///
    /// # Errors
    ///
    /// The [`ToolError`] [`Self::lower_tool_choice`] returns, or before discovery
    /// [`ToolError::ToolChoiceNotFound`] for an undeclared server alone.
    pub(crate) fn validate_tool_choice(
        declarations: Option<&[ToolDeclaration]>,
        choice: &ToolChoice,
        discovery: McpDiscoveryState,
    ) -> Result<(), ToolError> {
        match discovery {
            // A server's tools are known only after discovery, so only its label is checked here.
            McpDiscoveryState::PreDiscovery => match choice {
                ToolChoice::Mcp { server_label, .. } => declared_server(declarations, server_label).map(drop),
                ToolChoice::AllowedTools { tools, .. } => tools.iter().try_for_each(|tool| match tool {
                    AllowedTool::Mcp { server_label, .. } => declared_server(declarations, server_label).map(drop),
                    AllowedTool::Function { .. }
                    | AllowedTool::Custom { .. }
                    | AllowedTool::BuiltIn(_)
                    | AllowedTool::ImageGeneration
                    | AllowedTool::Other(_) => Ok(()),
                }),
                ToolChoice::Auto
                | ToolChoice::None
                | ToolChoice::Required
                | ToolChoice::Shell
                | ToolChoice::Computer
                | ToolChoice::FileSearch
                | ToolChoice::WebSearch
                | ToolChoice::Function { .. }
                | ToolChoice::Custom { .. } => Ok(()),
            },
            McpDiscoveryState::Discovered => Self::lower_tool_choice(declarations, choice).map(drop),
        }
    }

    /// The choice with its MCP selectors replaced by the functions they pick, or `None` when it has none.
    ///
    /// A single selector naming a tool becomes that function. One naming only a server becomes the server's one
    /// offered function, or an `allowed_tools` selector in `required` mode over all of them. An `allowed_tools`
    /// entry becomes the offered functions it matches, possibly none. An `allowed_tools` selector left with no
    /// entries becomes `none` in `auto` mode.
    ///
    /// # Errors
    ///
    /// [`ToolError::ToolChoiceNotFound`] for an undeclared server, or a single selector naming a tool the server does
    /// not offer.
    /// [`ToolError::Config`] for a single selector whose tools are deferred and not loaded yet, one whose server offers
    /// no tools, or an `allowed_tools` selector in `required` mode left with no entries.
    pub(crate) fn lower_tool_choice(
        declarations: Option<&[ToolDeclaration]>,
        choice: &ToolChoice,
    ) -> Result<Option<ToolChoice>, ToolError> {
        match choice {
            ToolChoice::Mcp { server_label, name } => {
                lower_single(declared_server(declarations, server_label)?, name.as_ref()).map(Some)
            }
            ToolChoice::AllowedTools { mode, tools }
                if tools.iter().any(|tool| matches!(tool, AllowedTool::Mcp { .. })) =>
            {
                let mut lowered: Vec<AllowedTool> = Vec::with_capacity(tools.len());
                // Entries that pick the same function, such as a server and one of its tools, name it once.
                let mut push = |entry: AllowedTool| {
                    if !lowered.contains(&entry) {
                        lowered.push(entry);
                    }
                };
                for tool in tools {
                    match tool {
                        AllowedTool::Mcp { server_label, name } => {
                            let server = declared_server(declarations, server_label)?;
                            for tool in server
                                .exposed_tools()
                                .filter(|tool| name.as_ref().is_none_or(|name| tool.tool_name == name.as_str()))
                            {
                                push(AllowedTool::Function {
                                    name: function_name(&tool.internal_name)?,
                                });
                            }
                        }
                        other => push(other.clone()),
                    }
                }
                match (lowered.is_empty(), mode) {
                    (true, AllowedToolsMode::Auto) => Ok(Some(ToolChoice::None)),
                    (true, AllowedToolsMode::Required) => Err(ToolError::Config(
                        "tool_choice allowed_tools names no tool the model is offered".to_owned(),
                    )),
                    (false, _) => Ok(Some(ToolChoice::AllowedTools {
                        mode: *mode,
                        tools: lowered,
                    })),
                }
            }
            ToolChoice::Auto
            | ToolChoice::None
            | ToolChoice::Required
            | ToolChoice::Shell
            | ToolChoice::Computer
            | ToolChoice::FileSearch
            | ToolChoice::WebSearch
            | ToolChoice::Function { .. }
            | ToolChoice::Custom { .. }
            | ToolChoice::AllowedTools { .. } => Ok(None),
        }
    }
}

/// The declared server `server_label` names.
fn declared_server<'a>(
    declarations: Option<&'a [ToolDeclaration]>,
    server_label: &str,
) -> Result<&'a McpToolParam, ToolError> {
    declarations
        .unwrap_or_default()
        .iter()
        .find_map(|tool| match tool {
            ToolDeclaration::Mcp(server) if server.server_label.trim() == server_label.trim() => Some(server),
            _ => None,
        })
        .ok_or_else(|| ToolError::ToolChoiceNotFound {
            name: server_label.to_owned(),
            selector: ToolChoiceSelector::McpServer,
        })
}

/// The function a single `mcp` selector on `server` lowers to.
fn lower_single(server: &McpToolParam, name: Option<&NonEmptyToolName>) -> Result<ToolChoice, ToolError> {
    let not_loaded = || ToolError::Config(NOT_LOADED_MESSAGE.to_owned());
    if let Some(name) = name {
        let tool = server
            .discovered_tools
            .iter()
            .find(|tool| tool.tool_name == name.as_str())
            .ok_or_else(|| ToolError::ToolChoiceNotFound {
                name: name.as_str().to_owned(),
                selector: ToolChoiceSelector::McpTool {
                    server_label: server.server_label.clone(),
                },
            })?;
        if !server
            .exposed_tools()
            .any(|exposed| exposed.tool_name == tool.tool_name)
        {
            return Err(not_loaded());
        }
        return Ok(ToolChoice::Function {
            namespace: None,
            name: function_name(&tool.internal_name)?,
        });
    }
    let mut functions = server
        .exposed_tools()
        .map(|tool| function_name(&tool.internal_name))
        .collect::<Result<Vec<_>, _>>()?;
    match functions.len() {
        0 if server.discovered_tools.is_empty() => Err(ToolError::Config(format!(
            "tool_choice names MCP server '{}', which offers no tools",
            server.server_label
        ))),
        0 => Err(not_loaded()),
        1 => Ok(ToolChoice::Function {
            namespace: None,
            name: functions.swap_remove(0),
        }),
        _ => Ok(ToolChoice::AllowedTools {
            mode: AllowedToolsMode::Required,
            tools: functions
                .into_iter()
                .map(|name| AllowedTool::Function { name })
                .collect(),
        }),
    }
}

fn function_name(internal_name: &str) -> Result<NonEmptyToolName, ToolError> {
    NonEmptyToolName::try_from(internal_name)
        .map_err(|error| ToolError::Config(format!("discovered MCP tool has an invalid name: {error}")))
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::McpHandler;
    use crate::tool::declaration::{ToolDeclaration, responses_declarations};
    use crate::tool::function::McpDiscoveryState;
    use crate::types::io::ToolChoice;
    use crate::types::tools::{McpDiscoveredToolParam, ResponsesTool};

    /// A function tool and the `docs` MCP server, discovered with `search` and `fetch`; `loaded` marks the server
    /// deferred with those tools loaded.
    fn declarations(loaded: Option<&[&str]>) -> Vec<ToolDeclaration> {
        let mut tools: Vec<ResponsesTool> = serde_json::from_value(json!([
            {"type": "mcp", "server_label": "docs", "server_url": "https://example.com/mcp"},
            {"type": "function", "name": "get_weather", "parameters": {"type": "object"}}
        ]))
        .expect("tools parse");
        if let ResponsesTool::Mcp(server) = &mut tools[0] {
            for name in ["search", "fetch"] {
                server.discovered_tools.push(McpDiscoveredToolParam {
                    server_label: "docs".to_owned(),
                    tool_name: name.to_owned(),
                    internal_name: format!("mcp__docs__{name}"),
                    tool: serde_json::from_value(json!({"name": name, "inputSchema": {"type": "object"}}))
                        .expect("discovered MCP tool"),
                });
            }
            server.loaded_tool_names = loaded.map(|names| names.iter().map(|name| (*name).to_owned()).collect());
        }
        responses_declarations(&tools)
    }

    fn lower(declarations: &[ToolDeclaration], choice: Value) -> Result<Value, String> {
        let choice: ToolChoice = serde_json::from_value(choice).expect("tool_choice parses");
        McpHandler::lower_tool_choice(Some(declarations), &choice)
            .map(|lowered| serde_json::to_value(lowered.unwrap_or(choice)).expect("serializes"))
            .map_err(|error| error.to_string())
    }

    #[test]
    fn selectors_lower_to_the_functions_the_server_offers() {
        let declarations = declarations(None);
        let entries = |mode: &str, tools: Value| json!({"type": "allowed_tools", "mode": mode, "tools": tools});
        for (choice, expected) in [
            (
                json!({"type": "mcp", "server_label": "docs", "name": "search"}),
                json!({"type": "function", "name": "mcp__docs__search"}),
            ),
            (
                json!({"type": "mcp", "server_label": "docs"}),
                entries(
                    "required",
                    json!([{"type": "function", "name": "mcp__docs__search"},
                        {"type": "function", "name": "mcp__docs__fetch"}]),
                ),
            ),
            (
                entries(
                    "auto",
                    json!([{"type": "mcp", "server_label": "docs", "name": "fetch"},
                        {"type": "function", "name": "get_weather"}]),
                ),
                entries(
                    "auto",
                    json!([{"type": "function", "name": "mcp__docs__fetch"},
                        {"type": "function", "name": "get_weather"}]),
                ),
            ),
            (
                entries(
                    "auto",
                    json!([{"type": "mcp", "server_label": "docs", "name": "missing"}]),
                ),
                json!("none"),
            ),
            // A label is matched trimmed, as the rest of the MCP code matches it; a function picked twice is named
            // once.
            (
                entries(
                    "auto",
                    json!([{"type": "mcp", "server_label": " docs ", "name": "fetch"},
                        {"type": "mcp", "server_label": "docs"},
                        {"type": "function", "name": "mcp__docs__search"}]),
                ),
                entries(
                    "auto",
                    json!([{"type": "function", "name": "mcp__docs__fetch"},
                        {"type": "function", "name": "mcp__docs__search"}]),
                ),
            ),
            (json!("required"), json!("required")),
        ] {
            assert_eq!(lower(&declarations, choice.clone()), Ok(expected), "{choice}");
        }
    }

    #[test]
    fn selectors_naming_nothing_the_server_offers_are_rejected() {
        let not_loaded = "invalid tool config: tool_choice targets a function before its definition is loaded";
        for (loaded, choice, expected) in [
            (
                None,
                json!({"type": "mcp", "server_label": "other"}),
                "MCP server 'other' not found in 'tools' parameter.",
            ),
            (
                None,
                json!({"type": "allowed_tools", "mode": "auto", "tools": [{"type": "mcp", "server_label": "other"}]}),
                "MCP server 'other' not found in 'tools' parameter.",
            ),
            (
                None,
                json!({"type": "mcp", "server_label": "docs", "name": "missing"}),
                "Tool choice 'missing' MCP tool not found for MCP server 'docs'",
            ),
            (
                None,
                json!({"type": "allowed_tools", "mode": "required",
                    "tools": [{"type": "mcp", "server_label": "docs", "name": "missing"}]}),
                "invalid tool config: tool_choice allowed_tools names no tool the model is offered",
            ),
            (
                Some(&[][..]),
                json!({"type": "mcp", "server_label": "docs", "name": "search"}),
                not_loaded,
            ),
            (
                Some(&[][..]),
                json!({"type": "mcp", "server_label": "docs"}),
                not_loaded,
            ),
        ] {
            assert_eq!(
                lower(&declarations(loaded), choice.clone()),
                Err(expected.to_owned()),
                "{choice}"
            );
        }
        // A deferred server offers only its loaded tools.
        assert_eq!(
            lower(
                &declarations(Some(&["fetch"])),
                json!({"type": "mcp", "server_label": "docs"})
            ),
            Ok(json!({"type": "function", "name": "mcp__docs__fetch"}))
        );
    }

    #[test]
    fn before_discovery_only_the_server_label_is_checked() {
        let choice: ToolChoice =
            serde_json::from_value(json!({"type": "mcp", "server_label": "docs", "name": "missing"})).expect("parses");
        let declarations = declarations(None);
        McpHandler::validate_tool_choice(Some(&declarations), &choice, McpDiscoveryState::PreDiscovery)
            .expect("the tool is checked once discovery has run");
        McpHandler::validate_tool_choice(Some(&declarations), &choice, McpDiscoveryState::Discovered)
            .expect_err("after discovery the tool must be offered");
        McpHandler::validate_tool_choice(Some(&[]), &choice, McpDiscoveryState::PreDiscovery)
            .expect_err("an undeclared server fails before discovery");
    }
}
