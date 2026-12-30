//! The request's upstream view: its declared tools as the tool layer's declarations, the function tools offered
//! upstream, the input as the model reads it, and the `tool_choice` lowered once.
//!
//! `RequestPayload` and `UpstreamRequest` are wire shapes in `types`; this inherent impl lives in the tool layer
//! because every step reads tool declarations and handlers. A live round, a continuation, a replay and a compaction
//! summary show the model its history the same way.

use std::borrow::Cow;
use std::sync::Arc;

use super::async_execution::lower_async_calls;
use super::computer::ComputerHandler;
use super::file_search::FileSearchHandler;
use super::{
    CodexNamespaceHandler, CustomHandler, FunctionHandler, McpDiscoveryState, McpHandler, NamespaceMap, SelectedNames,
    ToolDeclaration, ToolError, responses_declarations, validate_allowed_built_in_tools,
    validate_web_search_tool_choice,
};
use crate::types::io::input::{HistoryNaming, InputValidationError, ResolvedFiles};
use crate::types::io::{AllowedTool, ResponsesInput, ToolChoice};
use crate::types::request_response::{RequestPayload, UnsupportedParameterError, UpstreamRequest, UpstreamTool};
use crate::types::tools::{BuiltInTool, NonEmptyToolName};

/// Validation failures while constructing a typed upstream request.
#[derive(Debug, thiserror::Error)]
pub enum UpstreamRequestError {
    #[error(transparent)]
    Parameter(#[from] UnsupportedParameterError),
    #[error(transparent)]
    Input(#[from] InputValidationError),
    #[error(transparent)]
    Tool(#[from] ToolError),
}

impl RequestPayload {
    /// The adapter boundary: wire tools and admitted Agents history and memory become shared declarations.
    /// Private access never enters the Responses wire tool enum.
    #[must_use]
    pub fn tool_declarations(&self) -> Option<Vec<ToolDeclaration>> {
        let mut declarations = self.tools.as_deref().map(responses_declarations);
        if let Some(access) = &self.history_access {
            declarations
                .get_or_insert_with(Vec::new)
                .push(ToolDeclaration::History(Arc::clone(access)));
        }
        if let Some(access) = &self.memory_access {
            declarations
                .get_or_insert_with(Vec::new)
                .push(ToolDeclaration::Memory(Arc::clone(access)));
        }
        declarations
    }

    /// Validates the selectors in `tool_choice` that reach the upstream as functions. `function` selectors — a single
    /// [`ToolChoice::Function`] or [`AllowedTool::Function`] entries — must name a function the model is offered:
    /// a declared function, a Codex namespace member, a discovered MCP tool a server exposes, or with `multi_agent` on
    /// a collaboration tool. `mcp` selectors are checked by [`McpHandler::validate_tool_choice`].
    /// `discovery` says whether MCP discovery has filled in the declared servers' tools; `names` which function names
    /// to check.
    ///
    /// Lowering does not run the function check: the executor runs it before a request's first event and again after
    /// discovery. For a selector inherited from a stored turn it checks only discovered MCP tool names, since the
    /// version that stored the selector accepted its other names. An `mcp` selector is checked in full either way.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError::ToolChoiceNotFound`] when a `function` selector names a function the model is not offered,
    /// or the error [`McpHandler::validate_tool_choice`] returns for an `mcp` selector.
    pub(crate) fn validate_function_tool_choice(
        &self,
        discovery: McpDiscoveryState,
        names: SelectedNames,
    ) -> Result<(), ToolError> {
        let Some(choice) = self.tool_choice.as_ref() else {
            return Ok(());
        };
        let has_function_selector = match choice {
            ToolChoice::Function { .. } => true,
            ToolChoice::AllowedTools { tools, .. } => {
                tools.iter().any(|tool| matches!(tool, AllowedTool::Function { .. }))
            }
            ToolChoice::Auto
            | ToolChoice::None
            | ToolChoice::Required
            | ToolChoice::Shell
            | ToolChoice::Computer
            | ToolChoice::FileSearch
            | ToolChoice::WebSearch
            | ToolChoice::Custom { .. }
            | ToolChoice::Mcp { .. } => false,
        };
        let has_mcp_selector = McpHandler::selects_mcp(choice);
        if !has_function_selector && !has_mcp_selector {
            return Ok(());
        }
        let declarations = self.tool_declarations();
        if has_mcp_selector {
            McpHandler::validate_tool_choice(declarations.as_deref(), choice, discovery)?;
        }
        if !has_function_selector {
            return Ok(());
        }
        let namespace_map = CodexNamespaceHandler.build_namespace_map(declarations.as_deref())?;
        let resolved = CodexNamespaceHandler.resolve_tool_choice(namespace_map.as_ref(), Some(choice));
        FunctionHandler::validate_tool_choice(
            declarations.as_deref(),
            namespace_map.as_ref(),
            &resolved,
            discovery,
            self.multi_agent_enabled(),
            names,
        )
    }

    /// Checks only that each `mcp` selector or `allowed_tools` entry in `tool_choice` names a declared server, the part
    /// of [`Self::validate_function_tool_choice`] that needs no discovered or loaded tools.
    ///
    /// # Errors
    ///
    /// [`ToolError::ToolChoiceNotFound`] for an undeclared server.
    pub(crate) fn validate_mcp_tool_choice_servers(&self) -> Result<(), ToolError> {
        match self.tool_choice.as_ref() {
            Some(choice) if McpHandler::selects_mcp(choice) => McpHandler::validate_tool_choice(
                self.tool_declarations().as_deref(),
                choice,
                McpDiscoveryState::PreDiscovery,
            ),
            _ => Ok(()),
        }
    }

    /// Construct an `UpstreamRequest` suitable for forwarding to vLLM.
    ///
    /// Codex `namespace` tools' members are first renamed to their flat,
    /// model-visible names via [`CodexNamespaceHandler::resolve_namespace_members`].
    /// Namespace, gateway, and custom tools are then normalized to function
    /// declarations. `tool_choice` is resolved the same way via
    /// [`CodexNamespaceHandler::resolve_tool_choice`], validated against the declarations (function
    /// selectors excepted, see [`Self::validate_function_tool_choice`]), and
    /// then lowered once, so `UpstreamRequest::tool_choice` holds function selectors where the
    /// declarations became functions.
    ///
    /// `files` is the per-request lookup the file handler resolved from the final
    /// input; it is used only for this model-facing projection and is never stored.
    ///
    /// # Errors
    ///
    /// Rejects unsupported message content before normalization. Returns a tool
    /// validation error when a Codex namespace member's generated
    /// flat name collides with a top-level function tool or another namespace
    /// member, or when a custom tool declares a format whose constrained
    /// decoding cannot be preserved upstream.
    pub fn to_upstream_request(
        &self,
        stream: bool,
        files: &ResolvedFiles,
    ) -> Result<UpstreamRequest<'_>, UpstreamRequestError> {
        self.validate_modeled_extensions()?;
        self.input.validate()?;
        // This is only the upstream model-generation preference: it controls
        // whether the model may emit parallel calls, not how the gateway
        // schedules calls after inference. Forward an explicit client value;
        // preserve this gateway's existing default of `false` when omitted.
        // `GatewayScheduler` independently applies its bounded fan-out and each
        // handler's same-tool parallel-safety policy to whatever calls appear.
        let parallel_tool_calls = Some(self.parallel_tool_calls.unwrap_or(false));

        let declarations = self.tool_declarations();
        let tools = Self::upstream_tools(declarations.as_deref())?;
        let namespace_map = CodexNamespaceHandler.build_namespace_map(declarations.as_deref())?;
        let history = HistoryNaming {
            functions: self.top_level_function_names(),
        };
        let input = self.upstream_input(namespace_map.as_ref(), &history, files)?;
        let tool_choice = CodexNamespaceHandler.resolve_tool_choice(namespace_map.as_ref(), self.tool_choice.as_ref());
        CustomHandler::validate_tool_choice(declarations.as_deref(), &tool_choice)?;
        FileSearchHandler::validate_tool_choice(declarations.as_deref(), &tool_choice)?;
        ComputerHandler::validate_tool_choice(declarations.as_deref(), &tool_choice)?;
        validate_web_search_tool_choice(declarations.as_deref(), &tool_choice)?;
        validate_allowed_built_in_tools(declarations.as_deref(), &tool_choice)?;
        // Lowered only after validation: a custom selector must still name a declared custom tool.
        let tool_choice = lower_tool_choice(
            McpHandler::lower_tool_choice(declarations.as_deref(), &tool_choice)?.unwrap_or(tool_choice),
        );
        Ok(UpstreamRequest {
            store: (!self.store).then_some(false),
            model: &self.model,
            input,
            stream,
            instructions: self.instructions.as_deref(),
            tools,
            tool_choice: Some(tool_choice),
            include: self.include.as_ref(),
            reasoning: self.reasoning.as_deref(),
            text: self.text.as_deref(),
            temperature: self.temperature,
            top_p: self.top_p,
            presence_penalty: self.presence_penalty,
            frequency_penalty: self.frequency_penalty,
            top_logprobs: &self.top_logprobs,
            max_output_tokens: self.max_output_tokens,
            ignore_eos: self.ignore_eos,
            truncation: self.truncation.as_deref(),
            metadata: self.metadata.as_ref(),
            parallel_tool_calls,
            safety_identifier: self.safety_identifier.as_deref(),
            prompt_cache_key: self.prompt_cache_key.as_deref(),
            prompt_cache_retention: self.prompt_cache_retention,
            prompt_cache_options: self.prompt_cache_options.as_ref(),
            service_tier: self.service_tier,
            cache_salt: self.cache_salt.as_deref(),
            extra: &self.extra,
        })
    }

    /// The function tools offered upstream for `declarations`, with namespace members under their flat names.
    ///
    /// # Errors
    ///
    /// Returns a tool error for a namespace member name collision or a declaration that cannot be lowered.
    fn upstream_tools(
        declarations: Option<&[ToolDeclaration]>,
    ) -> Result<Option<Vec<UpstreamTool>>, UpstreamRequestError> {
        let Some(renamed) = declarations
            .map(|tools| CodexNamespaceHandler.resolve_namespace_members(tools))
            .transpose()?
        else {
            return Ok(None);
        };
        for tool in &renamed {
            tool.validate()?;
        }
        let tools: Vec<UpstreamTool> = renamed
            .iter()
            .flat_map(ToolDeclaration::to_function_tools)
            .map(UpstreamTool::Function)
            .collect();
        Ok(Some(tools).filter(|tools| !tools.is_empty()))
    }

    /// The top-level functions this request knows: those it declares and those a search in its input loaded. A name the
    /// namespace map resolves as a member of its own namespace is left out: a live request reads such a call as
    /// that member, and so must its summary. The names are naming context only: declarations whose namespace
    /// members collide, which a generating request rejects, give no map to consult.
    #[must_use]
    pub(crate) fn top_level_function_names(&self) -> Vec<String> {
        let declarations = self.tool_declarations();
        let map = CodexNamespaceHandler
            .build_namespace_map(declarations.as_deref())
            .ok()
            .flatten();
        let declared = declarations.iter().flatten().filter_map(ToolDeclaration::function_name);
        let mut names: Vec<String> = self
            .input
            .searched_function_names()
            .into_iter()
            .chain(declared)
            .map(str::to_owned)
            .collect();
        names.sort_unstable();
        names.dedup();
        names.retain(|name| {
            map.as_ref()
                .is_none_or(|map| map.mapping_for_member(name, name).is_none())
        });
        names
    }

    /// The input as the model reads it, using the namespace map and naming context built from this request.
    ///
    /// # Errors
    ///
    /// Returns a file that cannot be converted to text or an unresolved `file_id`.
    fn upstream_input(
        &self,
        map: Option<&NamespaceMap>,
        history: &HistoryNaming,
        files: &ResolvedFiles,
    ) -> Result<Cow<'_, ResponsesInput>, InputValidationError> {
        let functions = history.functions.iter().map(String::as_str).collect();
        Ok(lower_async_calls(
            CodexNamespaceHandler.resolve_input(
                map,
                &functions,
                Cow::Owned(
                    self.input
                        .normalized_model_input(self.tools.as_deref().unwrap_or_default(), files)?,
                ),
            ),
        ))
    }
}

/// The choice as the upstream receives it: the shell, computer, file search, web search and custom selectors, and the
/// custom and built-in entries of an `allowed_tools` selector, become function selectors matching the function tools
/// the declarations are lowered to. MCP selectors were lowered before, by [`McpHandler::lower_tool_choice`].
fn lower_tool_choice(choice: ToolChoice) -> ToolChoice {
    let function = |tool: BuiltInTool| ToolChoice::Function {
        namespace: None,
        name: built_in_function_name(tool),
    };
    match choice {
        ToolChoice::Shell => function(BuiltInTool::Shell),
        ToolChoice::Computer => function(BuiltInTool::Computer),
        ToolChoice::FileSearch => function(BuiltInTool::FileSearch),
        ToolChoice::WebSearch => function(BuiltInTool::WebSearch),
        ToolChoice::Custom { name } => ToolChoice::Function { namespace: None, name },
        ToolChoice::AllowedTools { mode, tools } => ToolChoice::AllowedTools {
            mode,
            tools: tools.into_iter().map(lower_allowed_tool).collect(),
        },
        choice @ (ToolChoice::Auto
        | ToolChoice::None
        | ToolChoice::Required
        | ToolChoice::Function { .. }
        | ToolChoice::Mcp { .. }) => choice,
    }
}

/// The entry as the upstream receives it: custom tools and built-in tools are function tools upstream, so their
/// entries name those functions.
fn lower_allowed_tool(tool: AllowedTool) -> AllowedTool {
    match tool {
        AllowedTool::Custom { name } => AllowedTool::Function { name },
        AllowedTool::BuiltIn(selector) => AllowedTool::Function {
            name: built_in_function_name(selector.tool()),
        },
        tool @ (AllowedTool::Function { .. }
        | AllowedTool::Mcp { .. }
        | AllowedTool::ImageGeneration
        | AllowedTool::Other(_)) => tool,
    }
}

/// The function a built-in tool is offered to the model as.
fn built_in_function_name(tool: BuiltInTool) -> NonEmptyToolName {
    NonEmptyToolName::try_from(tool.model_visible_name()).expect("a built-in tool's model-visible name is non-empty")
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::types::RequestField;

    #[test]
    fn built_in_allowed_tool_entries_lower_to_their_functions() {
        for (entry, function) in [
            ("shell", "shell"),
            ("computer", "computer"),
            ("code_interpreter", "code_interpreter"),
            ("file_search", "file_search"),
            ("web_search", "web_search"),
            ("web_search_preview", "web_search"),
            ("web_search_preview_2025_03_11", "web_search"),
        ] {
            let choice: ToolChoice = serde_json::from_value(
                serde_json::json!({"type": "allowed_tools", "mode": "auto", "tools": [{"type": entry}]}),
            )
            .unwrap();
            assert_eq!(
                serde_json::to_value(lower_tool_choice(choice)).unwrap()["tools"],
                serde_json::json!([{"type": "function", "name": function}]),
                "{entry}"
            );
        }
    }

    #[test]
    fn lowers_built_in_and_allowed_tool_selectors() {
        for (public, lowered) in [
            (
                json!({"type":"file_search"}),
                json!({"type":"function","name":"file_search"}),
            ),
            (
                json!({"type":"web_search"}),
                json!({"type":"function","name":"web_search"}),
            ),
            (
                json!({"type":"allowed_tools","mode":"required","tools":[{"type":"file_search"},{"type":"function","name":"weather"}]}),
                json!({"type":"allowed_tools","mode":"required","tools":[{"type":"function","name":"file_search"},{"type":"function","name":"weather"}]}),
            ),
        ] {
            let choice: ToolChoice = serde_json::from_value(public).unwrap();
            assert_eq!(serde_json::to_value(lower_tool_choice(choice)).unwrap(), lowered);
        }
    }

    #[test]
    fn programmatic_extension_cannot_bypass_admission_or_duplicate_a_typed_upstream_key() {
        for typed in [RequestField::Missing, RequestField::Null, RequestField::Value(3)] {
            for extension in [Value::Null, json!(10), json!("invalid")] {
                let request = RequestPayload {
                    top_logprobs: typed.clone(),
                    extra: [("top_logprobs".to_owned(), extension)].into(),
                    ..Default::default()
                };
                assert_eq!(
                    request.ensure_supported_parameters(None, true),
                    Err(UnsupportedParameterError::TopLogprobsExtension)
                );
                assert!(matches!(
                    request.to_upstream_request(false, &ResolvedFiles::default()),
                    Err(UpstreamRequestError::Parameter(
                        UnsupportedParameterError::TopLogprobsExtension
                    ))
                ));
            }
        }
    }

    #[test]
    fn programmatic_tool_calling_is_rejected_before_inference_for_every_transport() {
        // A declared PTC request carries the capability in the wire body, which lands in `extra`.
        // The gateway must reject it rather than forwarding it to an upstream whose PTC contract
        // has not been established. `null` is the surrounding Option and stays allowed.
        let parse = |value: Value| -> RequestPayload {
            serde_json::from_value(json!({
                "model": "test", "input": "hello", "programmatic_tool_calling": value
            }))
            .unwrap()
        };
        for value in [json!(true), json!({}), json!([]), json!("auto")] {
            let request = parse(value);
            assert_eq!(
                request.ensure_supported_parameters(None, true),
                Err(UnsupportedParameterError::ProgrammaticToolCalling)
            );
            for stream in [false, true] {
                assert!(matches!(
                    request.to_upstream_request(stream, &ResolvedFiles::default()),
                    Err(UpstreamRequestError::Parameter(
                        UnsupportedParameterError::ProgrammaticToolCalling
                    ))
                ));
            }
            let error = request.ensure_supported_parameters(None, true).unwrap_err();
            assert_eq!(
                (error.param(), error.code()),
                ("programmatic_tool_calling", "unsupported_parameter")
            );
        }
        assert_eq!(parse(Value::Null).ensure_supported_parameters(None, true), Ok(()));
    }
}
