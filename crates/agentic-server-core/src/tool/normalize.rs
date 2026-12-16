use crate::types::event::MessageStatus;
use crate::types::io::FunctionTool;
use crate::types::io::input::{
    FunctionToolResultMessage, InputImageContent, InputTextContent, ToolCallOutput, ToolOutputContent,
};
use crate::utils::uuid7_str;

use super::code_interpreter::CodeInterpreterHandler;
use super::codex::CodexNamespaceHandler;
use super::computer::ComputerHandler;
use super::custom::CustomHandler;
use super::declaration::ToolDeclaration;
use super::file_search::handler::FileSearchHandler;
use super::function::FunctionHandler;
use super::handler::{ToolError, ToolHandler, ToolOutput};
use super::mcp::McpHandler;
use super::registry::ToolType;
use super::shell::ShellHandler;
use super::tool_search::ToolSearchHandler;
use super::web_fetch::WebFetchHandler;
use super::web_search::{WebSearchHandler, web_search_function_tool};

#[cfg(not(feature = "embedded-code-interpreter"))]
const CODE_INTERPRETER_UNAVAILABLE: &str =
    "code_interpreter is disabled; rebuild with the embedded-code-interpreter feature";

#[cfg(feature = "embedded-code-interpreter")]
const CODE_INTERPRETER_UNAVAILABLE: &str =
    "code_interpreter is disabled by operator configuration or its embedded runtime is not ready";

pub(crate) fn code_interpreter_unavailable_error() -> ToolError {
    ToolError::Config(CODE_INTERPRETER_UNAVAILABLE.to_owned())
}

/// Declaration-level validation and normalization through the tool handlers.
/// Both APIs reach these on their converted declarations: the Responses
/// request path (`RequestPayload::to_upstream_request`) and request
/// validation, and the Messages registry build.
impl ToolDeclaration {
    /// Validate this declaration through its tool handler before normalization.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError::Config`] when the declaration cannot be safely
    /// represented by the corresponding model-visible tool.
    pub fn validate(&self) -> Result<(), ToolError> {
        match self {
            Self::Function(param) => FunctionHandler.validate(param),
            Self::Mcp(param) => McpHandler::spec_from_param(param).validate(param),
            Self::ToolSearch(param) => ToolSearchHandler.validate(param),
            Self::WebSearch(param) => WebSearchHandler::spec_only().validate(param),
            Self::WebFetch(param) => WebFetchHandler::spec_only().validate(param),
            Self::FileSearch(param) => FileSearchHandler::spec_only().validate(param),
            Self::Unsupported => Ok(()),
            // Runtime availability is checked before the request is normalized.
            Self::CodeInterpreter(param) => CodeInterpreterHandler.validate(param),
            Self::Shell(param) => ShellHandler.validate(param),
            Self::Computer(param) => ComputerHandler.validate(param),
            Self::Namespace(param) => CodexNamespaceHandler.validate(param),
            Self::Custom(param) => CustomHandler.validate(param),
        }
    }

    /// Whether this declaration carries `async` where it is not accepted.
    ///
    /// Async execution applies to function and custom tools that the client runs, including
    /// function members of a namespace. Like `OpenAI`, the gateway rejects `async` on a namespace
    /// itself, on client shell and tool search, and on every gateway-executed tool. `web_fetch` is
    /// declared only through the Messages API, which has no `async` parameter.
    #[must_use]
    pub fn declares_unsupported_async(&self) -> bool {
        match self {
            Self::Function(_) | Self::Custom(_) | Self::WebFetch(_) | Self::Unsupported => false,
            Self::ToolSearch(param) => param.unsupported_async.is_some(),
            Self::Mcp(param) => param.unsupported_async.is_some(),
            Self::WebSearch(param) => param.unsupported_async.is_some(),
            Self::FileSearch(param) => param.unsupported_async.is_some(),
            Self::CodeInterpreter(param) => param.unsupported_async.is_some(),
            Self::Shell(param) => param.unsupported_async.is_some(),
            Self::Computer(param) => param.unsupported_async.is_some(),
            Self::Namespace(param) => param.unsupported_async.is_some(),
        }
    }

    /// Return the gateway routing type this declaration would register as.
    #[must_use]
    pub fn tool_type(&self) -> Option<ToolType> {
        match self {
            Self::Function(_) => Some(ToolType::Function),
            Self::ToolSearch(_) => Some(ToolType::ToolSearch),
            Self::Mcp(_) => Some(ToolType::Mcp),
            Self::WebSearch(_) => Some(ToolType::WebSearch),
            Self::WebFetch(_) => Some(ToolType::WebFetch),
            Self::FileSearch(_) => Some(ToolType::FileSearch),
            Self::CodeInterpreter(_) => Some(ToolType::CodeInterpreter),
            Self::Namespace(_) => Some(ToolType::CodexNamespace),
            Self::Custom(_) => Some(ToolType::Custom),
            Self::Shell(_) => Some(ToolType::Shell),
            Self::Computer(_) => Some(ToolType::Computer),
            Self::Unsupported => None,
        }
    }

    #[must_use]
    pub fn is_gateway_owned(&self) -> bool {
        match self {
            // The declaration, not the tool kind, says where a search runs.
            Self::ToolSearch(param) => param.is_hosted(),
            // Likewise for a computer: the client runs its actions unless the declaration asks the gateway to.
            Self::Computer(param) => param.is_server_executed(),
            _ => self.tool_type().is_some_and(ToolType::is_gateway_owned),
        }
    }

    /// Normalise function-like tool declarations to the `FunctionTool` wire format that vLLM understands.
    ///
    /// - `Function` variants convert via [`From<&FunctionToolParam>`] for `FunctionTool`.
    ///   Returns an empty list and logs at `debug` level if the name is empty.
    /// - `ToolSearch` variants lower through [`ToolSearchHandler`] to the
    ///   synthetic client-executed function understood by vLLM.
    /// - `Mcp` variants convert gateway MCP built-ins to the function specs
    ///   vLLM can call.
    /// - Unformatted `Custom` variants become function tools with one string
    ///   `input` parameter; formatted declarations are rejected by the request
    ///   path because normalization cannot preserve constrained decoding.
    /// - `CodeInterpreter` lowers to its fixed function contract in every build;
    ///   supported request flows reject an unavailable runtime before calling
    ///   this conversion.
    /// - `FileSearch` lowers to a gateway-executed built-in function tool.
    ///
    /// `RequestPayload::to_upstream_request()` uses this conversion for
    /// all model-visible tools.
    ///
    /// [`From<&FunctionToolParam>`]: crate::types::tools::FunctionToolParam
    #[must_use]
    pub fn to_function_tools(&self) -> Vec<FunctionTool> {
        match self {
            // name is NonEmptyToolName — empty names are rejected by serde at
            // deserialization time, so no runtime check is needed here.
            Self::Function(param) => FunctionHandler.normalize(param).into_iter().take(1).collect(),
            Self::Mcp(param) => McpHandler::spec_from_param(param).normalize(param),
            Self::ToolSearch(param) => ToolSearchHandler.normalize(param).into_iter().take(1).collect(),
            Self::WebSearch(_) => vec![web_search_function_tool()],
            Self::WebFetch(param) => WebFetchHandler::spec_only().normalize(param),
            Self::FileSearch(param) => FileSearchHandler::spec_only().normalize(param),
            Self::CodeInterpreter(param) => CodeInterpreterHandler.normalize(param),
            Self::Shell(param) => ShellHandler.normalize(param),
            Self::Computer(param) => ComputerHandler.normalize(param),
            Self::Namespace(param) => CodexNamespaceHandler.normalize(param),
            Self::Custom(param) => CustomHandler.normalize(param),
            Self::Unsupported => {
                tracing::debug!("unsupported tool skipped in normalize");
                vec![]
            }
        }
    }
}

impl From<ToolOutput> for FunctionToolResultMessage {
    /// Text alone stays a string output; an image follows the text as an `input_image` part.
    fn from(o: ToolOutput) -> Self {
        let output = match o.image {
            None => o.output.into(),
            Some(image) => {
                let text =
                    (!o.output.is_empty()).then(|| ToolOutputContent::InputText(InputTextContent::new(o.output)));
                let image = ToolOutputContent::InputImage(InputImageContent {
                    file_id: None,
                    image_url: Some(image.data_url),
                    detail: Some("auto".to_owned()),
                    extra: serde_json::Map::new(),
                });
                ToolCallOutput::Content(text.into_iter().chain([image]).collect())
            }
        };
        Self {
            id: Some(uuid7_str("fc_")),
            status: Some(MessageStatus::Completed),
            call_id: o.call_id,
            output,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::tools::ResponsesTool;

    /// One search kind; the declaration's `execution` says whether the gateway owns it.
    #[test]
    fn tool_search_is_one_kind_owned_where_its_declaration_runs() {
        for (declaration, gateway) in [
            (serde_json::json!({"type": "tool_search", "execution": "client"}), false),
            (serde_json::json!({"type": "tool_search", "execution": "server"}), true),
            (serde_json::json!({"type": "tool_search"}), true),
        ] {
            let tool: ResponsesTool = serde_json::from_value(declaration.clone()).expect("tool parses");
            let declaration = ToolDeclaration::from(tool);
            assert_eq!(declaration.tool_type(), Some(ToolType::ToolSearch));
            assert_eq!(declaration.is_gateway_owned(), gateway);
        }
    }

    #[test]
    fn file_search_normalizes_to_executable_function() {
        let tool: ResponsesTool = serde_json::from_value(serde_json::json!({
            "type": "file_search", "vector_store_ids": ["vs_documents"]
        }))
        .unwrap();
        let declaration = ToolDeclaration::from(tool);
        declaration.validate().unwrap();
        let functions = declaration.to_function_tools();
        assert_eq!(functions.len(), 1);
        assert_eq!(functions[0].name, "file_search");
    }

    #[test]
    fn file_search_rejects_empty_stores_and_invalid_limits() {
        for declaration in [
            serde_json::json!({"type": "file_search"}),
            serde_json::json!({"type": "file_search", "vector_store_ids": []}),
            serde_json::json!({"type": "file_search", "vector_store_ids": [" "]}),
            serde_json::json!({"type": "file_search", "vector_store_ids": ["vs_1"], "max_num_results": 0}),
            serde_json::json!({"type": "file_search", "vector_store_ids": ["vs_1"], "max_num_results": 51}),
            serde_json::json!({"type": "file_search", "vector_store_ids": ["vs_1"], "ranking_options": {"ranker":"neural"}}),
            serde_json::json!({"type": "file_search", "vector_store_ids": ["vs_1"], "ranking_options": {"score_threshold":2.0}}),
        ] {
            let tool: ResponsesTool = serde_json::from_value(declaration).unwrap();
            assert!(ToolDeclaration::from(tool).validate().is_err());
        }
    }

    #[test]
    fn code_interpreter_normalizes_to_its_fixed_function_contract() {
        let tool: ResponsesTool = serde_json::from_value(serde_json::json!({
            "type": "code_interpreter",
            "container": {"type": "auto"}
        }))
        .expect("tool parses");

        let [function] = ToolDeclaration::from(tool)
            .to_function_tools()
            .try_into()
            .expect("normalization emits exactly one function");
        assert_eq!(function.name, "code_interpreter");
        assert_eq!(function.strict, Some(true));
    }

    #[test]
    fn a_web_fetch_declaration_validates_and_normalizes_through_its_handler() {
        let declaration = ToolDeclaration::WebFetch(crate::types::tools::WebFetchToolParam::default());
        assert!(declaration.validate().is_ok());
        assert_eq!(declaration.tool_type(), Some(ToolType::WebFetch));
        assert!(declaration.is_gateway_owned());
        let [function] = declaration
            .to_function_tools()
            .try_into()
            .expect("normalization emits exactly one function");
        assert_eq!(function.name, "web_fetch");

        let invalid = ToolDeclaration::WebFetch(crate::types::tools::WebFetchToolParam {
            filters: Some(crate::types::tools::DomainFilters {
                allowed_domains: Some(vec![".".to_owned()]),
                blocked_domains: None,
            }),
            max_content_tokens: None,
        });
        let error = invalid.validate().unwrap_err();
        assert!(error.to_string().contains("is not a host name"), "{error}");
    }
}
