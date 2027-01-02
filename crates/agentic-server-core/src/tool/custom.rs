use std::collections::HashMap;

use serde_json::Value;

use super::async_execution::async_description;
use super::declaration::ToolDeclaration;
use crate::types::event::MessageStatus;
use crate::types::io::{
    AllowedTool, CustomToolCall, FunctionTool, FunctionToolCall, FunctionToolType, OutputItem, ToolChoice,
};
use crate::types::tools::CustomToolParam;
use crate::utils::partial_json::{decode_string_prefix, stops_early};

use super::{ToolEntry, ToolError, ToolHandler, ToolType};

/// Request-scoped mapping from normalized function names to their original
/// public custom-tool declarations.
#[derive(Clone, Debug, Default)]
pub(crate) struct CustomToolMap {
    declarations: HashMap<String, CustomToolParam>,
}

impl CustomToolMap {
    fn from_tools(tools: &[ToolDeclaration]) -> Option<Self> {
        let declarations = tools
            .iter()
            .filter_map(|tool| match tool {
                ToolDeclaration::Custom(param) => Some((param.name.as_str().to_owned(), param.clone())),
                _ => None,
            })
            .collect::<HashMap<_, _>>();
        (!declarations.is_empty()).then_some(Self { declarations })
    }

    pub(crate) fn declaration(&self, name: &str) -> Option<&CustomToolParam> {
        self.declarations.get(name)
    }
}

/// Handler for client-owned `type: "custom"` tools.
///
/// Custom tools are normalized for the model but are executed by the client,
/// so this intentionally implements [`ToolHandler`] without
/// [`super::GatewayExecutor`].
#[derive(Debug)]
pub struct CustomHandler;

impl CustomHandler {
    #[must_use]
    pub(crate) fn build_tool_map(tools: &[ToolDeclaration]) -> Option<CustomToolMap> {
        CustomToolMap::from_tools(tools)
    }

    pub(crate) fn validate_tool_choice(
        tools: Option<&[ToolDeclaration]>,
        tool_choice: &ToolChoice,
    ) -> Result<(), ToolError> {
        let map = tools.and_then(CustomToolMap::from_tools);
        match tool_choice {
            ToolChoice::Custom { name } => validate_custom_selector(map.as_ref(), name.as_str()),
            ToolChoice::AllowedTools { tools, .. } => {
                for tool in tools {
                    if let AllowedTool::Custom { name } = tool {
                        validate_custom_selector(map.as_ref(), name.as_str())?;
                    }
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    #[must_use]
    pub fn to_function_call(param: &CustomToolParam) -> FunctionTool {
        FunctionTool {
            type_: FunctionToolType::Function,
            name: param.name.as_str().to_owned(),
            description: Some(model_visible_description(param)),
            parameters: Some(serde_json::json!({
                "type": "object",
                "properties": {
                    "input": {
                        "type": "string",
                        "description": "Raw custom tool input. Follow the tool description and declared format exactly."
                    }
                },
                "required": ["input"],
                "additionalProperties": false
            })),
            strict: Some(true),
        }
    }

    #[must_use]
    pub(crate) fn output_item(call: &FunctionToolCall) -> OutputItem {
        OutputItem::CustomToolCall(CustomToolCall {
            agent: call.agent.clone(),
            id: public_item_id(&call.id),
            status: Some(call.status),
            call_id: call.call_id.clone(),
            name: call.name.clone(),
            input: input_from_arguments(&call.arguments, call.status),
            async_execution: call.async_execution,
        })
    }
}

fn validate_custom_selector(map: Option<&CustomToolMap>, name: &str) -> Result<(), ToolError> {
    if map.and_then(|map| map.declaration(name)).is_some() {
        return Ok(());
    }
    Err(ToolError::Config(format!(
        "tool_choice selects custom tool '{name}', but no matching custom tool is declared"
    )))
}

fn model_visible_description(param: &CustomToolParam) -> String {
    let mut fragments = Vec::new();
    if let Some(description) = param
        .description
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        fragments.push(description.to_owned());
    }

    fragments.push("Provide the raw tool input in the `input` string field.".to_owned());

    if !param.extra.is_empty()
        && let Ok(extra) = serde_json::to_string(&param.extra)
    {
        fragments.push(format!(
            "Additional custom tool declaration fields that must be respected:\n{extra}"
        ));
    }

    let description = fragments.join("\n\n");
    if param.is_async() {
        async_description(Some(&description))
    } else {
        description
    }
}

impl ToolHandler for CustomHandler {
    type ToolParams = CustomToolParam;

    fn tool_type(&self) -> ToolType {
        ToolType::Custom
    }

    fn validate(&self, params: &CustomToolParam) -> Result<(), ToolError> {
        if params.defer_loading == Some(true) {
            return Err(ToolError::Config(format!(
                "custom tool '{}' cannot use defer_loading because deferred custom tools are not supported",
                params.name
            )));
        }
        if params
            .format
            .as_ref()
            .is_some_and(|format| format.get("type").and_then(Value::as_str) != Some("text"))
        {
            return Err(ToolError::Config(format!(
                "custom tool '{}' uses an unsupported format; gateway normalization cannot preserve constrained decoding",
                params.name
            )));
        }
        Ok(())
    }

    fn normalize(&self, params: &CustomToolParam) -> Vec<FunctionTool> {
        vec![Self::to_function_call(params)]
    }
}

pub(crate) fn insert_custom_entry(entries: &mut HashMap<String, ToolEntry>, param: &CustomToolParam) {
    entries.insert(
        param.name.as_str().to_owned(),
        ToolEntry::client(ToolType::Custom, None).with_async_execution(param.is_async()),
    );
}

pub(crate) fn public_item_id(item_id: &str) -> String {
    if item_id.starts_with("ctc_") {
        return item_id.to_owned();
    }
    if let Some(suffix) = item_id.strip_prefix("fc_").filter(|suffix| !suffix.is_empty()) {
        return format!("ctc_{suffix}");
    }
    format!("ctc_{:016x}", stable_name_hash(item_id))
}

fn stable_name_hash(value: &str) -> u64 {
    value.as_bytes().iter().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

/// The raw input in a call's arguments. For a call that was cut off, it is the input that arrived.
pub(crate) fn input_from_arguments(arguments: &str, status: MessageStatus) -> String {
    let input = match status {
        MessageStatus::Incomplete => cut_off_input(arguments),
        MessageStatus::InProgress | MessageStatus::Completed => try_input_from_arguments(arguments),
    };
    input.unwrap_or_else(|| {
        tracing::debug!(
            argument_bytes = arguments.len(),
            "custom tool arguments did not match the normalized input envelope; forwarding raw arguments"
        );
        arguments.to_owned()
    })
}

/// The input in arguments that may stop early, or `None` when they are raw text.
fn cut_off_input(arguments: &str) -> Option<String> {
    if let Some(input) = try_input_from_arguments(arguments) {
        return Some(input);
    }
    let encoded = match custom_input_start(arguments) {
        Some(start) => &arguments[start..],
        None if stops_before_input(arguments) => "",
        None if stops_early(arguments) => arguments.trim_start().strip_prefix('"')?,
        None => return None,
    };
    let input = decode_string_prefix(encoded).ok()?;
    Some(input.map_or_else(String::new, |(input, _)| input))
}

fn stops_before_input(arguments: &str) -> bool {
    let compact: String = arguments.split_whitespace().collect();
    // vLLM can put `{}` before the arguments, or report partial ones as `{}`.
    r#"{"input":"#.starts_with(compact.strip_prefix("{}").unwrap_or(&compact))
}

/// Where the text of the `input` string starts in arguments that may stop early.
pub(crate) fn custom_input_start(arguments: &str) -> Option<usize> {
    let original_len = arguments.len();
    let arguments = arguments.trim_start();
    let arguments = arguments.strip_prefix("{}").unwrap_or(arguments).trim_start();
    let encoded = arguments
        .strip_prefix('{')?
        .trim_start()
        .strip_prefix("\"input\"")?
        .trim_start()
        .strip_prefix(':')?
        .trim_start()
        .strip_prefix('"')?;
    Some(original_len.saturating_sub(encoded.len()))
}

pub(crate) fn try_input_from_arguments(arguments: &str) -> Option<String> {
    match serde_json::from_str::<serde_json::Value>(arguments).ok()? {
        serde_json::Value::String(input) => Some(input),
        serde_json::Value::Object(fields) => fields
            .get("input")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cut_off_input_is_what_arrived() {
        for (arguments, input) in [
            ("{}", ""),
            (r#"{ "inp"#, ""),
            (r#"{"input":""#, ""),
            (r#"{"input":"  "#, "  "),
            (r#"{"input":"Once \"up\u00"#, "Once \"up"),
            (r#"{}{"inp"#, ""),
            (r#"{}{"input":"Once"#, "Once"),
            (r#""Once upon"#, "Once upon"),
            (r#""Once" upon"#, r#""Once" upon"#),
            (r#"{"content":"Once"#, r#"{"content":"Once"#),
            ("[1, 2", "[1, 2"),
            ("Once upon", "Once upon"),
        ] {
            assert_eq!(input_from_arguments(arguments, MessageStatus::Incomplete), input);
            assert_eq!(input_from_arguments(arguments, MessageStatus::Completed), arguments);
        }
    }

    #[test]
    fn function_fallback_uses_public_custom_tool_shape() {
        let call = FunctionToolCall {
            async_execution: false,
            agent: None,
            id: "fc_1".to_owned(),
            call_id: "call_1".to_owned(),
            name: "raw_echo".to_owned(),
            namespace: None,
            arguments: r#"{"input":"hello"}"#.to_owned(),
            status: MessageStatus::Completed,
        };

        let OutputItem::CustomToolCall(completed) = CustomHandler::output_item(&call) else {
            panic!("expected custom output item");
        };
        assert_eq!(completed.id, "ctc_1");
        assert_eq!(completed.input, "hello");
        assert_eq!(completed.status, Some(MessageStatus::Completed));
    }

    #[test]
    fn custom_call_id_is_stable_for_every_source_item_id() {
        assert_eq!(public_item_id("fc_item"), "ctc_item");
        assert_eq!(public_item_id("ctc_item"), "ctc_item");
        assert_eq!(public_item_id("provider_item"), public_item_id("provider_item"));
    }

    #[test]
    fn custom_declaration_normalizes_to_function_with_raw_input() {
        let param = serde_json::from_value::<CustomToolParam>(serde_json::json!({
            "name": "raw_echo",
            "description": "Echo raw input.",
            "x-provider-field": {"mode": "strict"}
        }))
        .expect("custom tool");

        let mut tools = CustomHandler.normalize(&param);
        let tool = tools.pop().expect("normalized custom tool");

        assert_eq!(serde_json::to_value(&tool).unwrap()["type"], "function");
        assert_eq!(tool.name, "raw_echo");
        assert_eq!(
            tool.parameters.as_ref().unwrap()["properties"]["input"]["type"],
            "string"
        );
        assert_eq!(tool.parameters.as_ref().unwrap()["required"][0], "input");
        let description = tool.description.as_deref().expect("model-visible description");
        assert!(description.contains("Echo raw input."));
        assert!(description.contains("raw tool input in the `input` string field"));
        assert!(description.contains("x-provider-field"));
        assert!(description.contains("strict"));
    }

    #[test]
    fn grammar_formats_are_rejected() {
        for syntax in ["lark", "regex"] {
            let param = serde_json::from_value::<CustomToolParam>(serde_json::json!({
                "name": "constrained_input",
                "format": {
                    "type": "grammar",
                    "syntax": syntax,
                    "definition": "start: value"
                }
            }))
            .expect("custom tool");

            let error = CustomHandler.validate(&param).expect_err("grammar must be rejected");
            assert!(error.to_string().contains("cannot preserve constrained decoding"));
        }
    }

    #[test]
    fn explicit_text_format_is_supported() {
        let param = serde_json::from_value::<CustomToolParam>(serde_json::json!({
            "name": "freeform",
            "format": {"type": "text"}
        }))
        .expect("custom tool");

        CustomHandler
            .validate(&param)
            .expect("unconstrained text is representable");
    }

    #[test]
    fn deferred_custom_tools_are_rejected() {
        let param = serde_json::from_value::<CustomToolParam>(serde_json::json!({
            "name": "freeform",
            "defer_loading": true
        }))
        .expect("custom tool");

        let error = CustomHandler
            .validate(&param)
            .expect_err("deferred custom tools are not supported");
        assert!(error.to_string().contains("deferred custom tools are not supported"));
    }
}
