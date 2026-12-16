use std::collections::HashMap;

use serde::Deserialize;
use serde_json::{Value, json};

use crate::types::io::computer::{SCREENSHOT_NOT_RETAINED, outdated_screenshots};
use crate::types::io::input::{InputTextContent, ToolCallOutput, ToolOutputContent};
use crate::types::io::{
    ComputerAction, ComputerCall, FunctionTool, FunctionToolCall, FunctionToolType, InOutItem, InputItem, OutputItem,
    ResponsesInput, ToolChoice,
};
use crate::types::tools::ComputerToolParam;
use crate::types::tools::names::COMPUTER_FUNCTION_NAME;
use crate::utils::common::{deserialize_from_str, stable_name_hash};

use super::executors::GatewayExecutors;
use super::handler::MAX_GATEWAY_TOOL_OUTPUT_BYTES;
use super::ownership::{GatewayBinding, ToolOwnership};
use super::registry::insert_unique_tool_entries;
use super::{ToolDeclaration, ToolEntry, ToolError, ToolHandler, ToolType};
use crate::config::ComputerConfig;
use std::time::Duration;

mod browser_events;
mod cdp;
mod commands;
pub(crate) mod executor;
mod input;
mod keys;
pub(crate) mod lease;
pub(crate) mod pool;
mod responder;
mod session;

pub use lease::ComputerSessionHold;

/// Handler for the `type: "computer"` tool.
///
/// The declaration is normalized to one `computer` function for inference. By default the model's call is restored
/// to a typed `computer_call` before it is returned to the client, which runs the actions and answers with a
/// `computer_call_output` screenshot. This handler does not implement `GatewayExecutor`: only a declaration with
/// `"execution": "server"`, on a gateway whose operator configured a browser, is bound to
/// [`executor::ComputerExecutor`] instead.
#[derive(Debug)]
pub struct ComputerHandler;

/// Fewest points a `drag` path has, as the action schema requires.
const MIN_DRAG_POINTS: usize = 2;

/// Fewest keys a `keypress` presses, as the action schema requires.
const MIN_KEYPRESS_KEYS: usize = 1;

/// The model-facing arguments of the normalized `computer` function.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ComputerArguments {
    actions: Vec<ComputerAction>,
}

impl ComputerArguments {
    /// Parses the model's arguments; `None` when they do not match the action schema. Qwen3.6 usually writes a point
    /// as `"x": [x, y]` with no `y`, despite the schema (recorded in `computer-gateway-*`); that one form is split
    /// into `x` and `y` before typed parsing.
    fn parse(arguments: &str) -> Option<Self> {
        let mut value: Value = deserialize_from_str(arguments).ok()?;
        if let Some(actions) = value.get_mut("actions").and_then(Value::as_array_mut) {
            for action in actions.iter_mut().filter_map(Value::as_object_mut) {
                if action.contains_key("y") {
                    continue;
                }
                let point = match action.get("x").and_then(Value::as_array).map(Vec::as_slice) {
                    Some([x, y]) if x.is_i64() && y.is_i64() => (x.clone(), y.clone()),
                    _ => continue,
                };
                tracing::debug!("splitting a computer action point written as \"x\": [x, y]");
                action.insert("x".to_owned(), point.0);
                action.insert("y".to_owned(), point.1);
            }
        }
        let arguments: Self = serde_json::from_value(value).ok()?;
        // Typed parsing checks every field but not the schema's array minimums.
        let short = |action: &ComputerAction| {
            matches!(action, ComputerAction::Drag { path, .. } if path.len() < MIN_DRAG_POINTS)
                || matches!(action, ComputerAction::Keypress { keys } if keys.len() < MIN_KEYPRESS_KEYS)
        };
        (!arguments.actions.iter().any(short)).then_some(arguments)
    }
}

impl ComputerHandler {
    /// The public `computer_call` for a model call; `None` when its arguments are not a valid action batch.
    #[must_use]
    pub(crate) fn output_item(call: &FunctionToolCall) -> Option<OutputItem> {
        let ComputerArguments { actions } = ComputerArguments::parse(&call.arguments)?;
        Some(OutputItem::ComputerCall(ComputerCall {
            agent: call.agent.clone(),
            id: Some(public_item_id(&call.id)),
            call_id: call.call_id.clone(),
            actions: Some(actions),
            pending_safety_checks: None,
            status: Some(call.status.into()),
            extra: HashMap::new(),
        }))
    }
}

impl ComputerHandler {
    /// A `computer` selector needs a declared computer tool; an `allowed_tools` entry is checked with the other
    /// built-in entries.
    ///
    /// # Errors
    /// [`ToolError::Config`] when the request selects the computer tool without declaring it.
    pub(crate) fn validate_tool_choice(
        declarations: Option<&[ToolDeclaration]>,
        choice: &ToolChoice,
    ) -> Result<(), ToolError> {
        if matches!(choice, ToolChoice::Computer)
            && !declarations.is_some_and(|tools| tools.iter().any(|tool| matches!(tool, ToolDeclaration::Computer(_))))
        {
            return Err(ToolError::Config(
                "computer tool_choice requires a declared computer tool".to_owned(),
            ));
        }
        Ok(())
    }
}

impl ToolHandler for ComputerHandler {
    type ToolParams = ComputerToolParam;

    fn tool_type(&self) -> ToolType {
        ToolType::Computer
    }

    /// `screenshot` says what a gateway-executed call keeps; a client-executed call has no screenshot of the gateway's.
    fn validate(&self, params: &ComputerToolParam) -> Result<(), ToolError> {
        if params.screenshot.is_some() && !params.is_server_executed() {
            return Err(ToolError::Config(
                "computer tool 'screenshot' requires \"execution\": \"server\"".to_owned(),
            ));
        }
        Ok(())
    }

    fn normalize(&self, params: &ComputerToolParam) -> Vec<FunctionTool> {
        let actor = if params.is_server_executed() {
            "Operate a web browser. The browser performs the actions in order, then returns a screenshot of the page \
             and a short report."
        } else {
            "Operate the caller's screen. The caller performs the actions in order, then returns a screenshot of the \
             screen."
        };
        vec![FunctionTool {
            type_: FunctionToolType::Function,
            name: COMPUTER_FUNCTION_NAME.to_owned(),
            description: Some(format!(
                "{actor} Coordinates are integer pixels in the latest screenshot: x counts from the left edge and y \
                 from the top edge, as two separate fields. Request a screenshot action first when the screen state is \
                 unknown."
            )),
            parameters: Some(arguments_schema()),
            strict: Some(true),
        }]
    }
}

/// The strict schema of the `computer` function's arguments.
///
/// Strict, because vLLM constrains a forced `computer` choice only for a strict function; without it Qwen3.6
/// invents argument shapes (probed against Qwen3.6 for #171). Strict mode requires every property, so a pointer
/// action's modifier `keys` is a required nullable array, which also matches the provider's `"keys": null`.
fn arguments_schema() -> Value {
    let x = json!({"type": "integer", "description": "Horizontal pixel coordinate, a single integer."});
    let y = json!({"type": "integer", "description": "Vertical pixel coordinate, a single integer."});
    let offset = json!({"type": "integer"});
    let keys = json!({
        "type": ["array", "null"], "items": {"type": "string"},
        "description": "null for an ordinary action; held modifier keys only when the task requires one."
    });
    let action = |kind: &str, properties: Value| {
        let mut properties = properties;
        properties["type"] = json!({"type": "string", "enum": [kind]});
        let required: Vec<&String> = properties
            .as_object()
            .map(|fields| fields.keys().collect())
            .unwrap_or_default();
        json!({"type": "object", "properties": properties, "required": required, "additionalProperties": false})
    };
    let point = json!({
        "type": "object", "properties": {"x": x, "y": y}, "required": ["x", "y"], "additionalProperties": false
    });
    json!({
        "type": "object",
        "properties": {
            "actions": {
                "type": "array",
                "description": "Actions to perform in order.",
                "items": {"anyOf": [
                    action("click", json!({
                        "button": {"type": "string", "enum": ["left", "right", "wheel", "back", "forward"]},
                        "x": x, "y": y, "keys": keys
                    })),
                    action("double_click", json!({"x": x, "y": y, "keys": keys})),
                    action("drag", json!({
                        "path": {"type": "array", "minItems": MIN_DRAG_POINTS, "items": point}, "keys": keys
                    })),
                    action("keypress", json!({
                        "keys": {"type": "array", "items": {"type": "string"}, "minItems": MIN_KEYPRESS_KEYS}
                    })),
                    action("move", json!({"x": x, "y": y, "keys": keys})),
                    action("screenshot", json!({})),
                    action("scroll", json!({"x": x, "y": y, "scroll_x": offset, "scroll_y": offset, "keys": keys})),
                    action("type", json!({"text": {"type": "string"}})),
                    action("wait", json!({}))
                ]}
            }
        },
        "required": ["actions"],
        "additionalProperties": false
    })
}

/// Registers the computer function: client-owned, or bound to the operator's browser for server execution.
///
/// # Errors
/// [`ToolError::Config`] when server execution is declared but no browser is configured, the declaration keeps
/// screenshots as files on a gateway without the Files API, or another tool already has the name.
pub(crate) fn insert_computer_entry(
    entries: &mut HashMap<String, ToolEntry>,
    executors: &GatewayExecutors,
    param: &ComputerToolParam,
) -> Result<(), ToolError> {
    let entry = if param.is_server_executed() {
        let (executor, params) = executors.computer_binding(param)?;
        ToolEntry {
            tool_type: ToolType::Computer,
            server_label: None,
            ownership: ToolOwnership::Gateway(Some(GatewayBinding::new(executor, params))),
            async_execution: false,
        }
    } else {
        ToolEntry::client(ToolType::Computer, None)
    };
    insert_unique_tool_entries(entries, |resolved| {
        resolved.insert(COMPUTER_FUNCTION_NAME.to_owned(), entry);
    })
}

/// Room left in a computer call's output for its report and the `data:` URL prefix; the screenshot gets the rest of
/// the gateway's tool output limit.
const REPORT_HEADROOM_BYTES: usize = 16 * 1024;

/// The session settings of a configuration with a browser; `None` when the operator configured none.
///
/// # Errors
/// [`ToolError::Config`] when the endpoint's TLS settings cannot be built.
pub(crate) fn cdp_settings(
    config: &ComputerConfig,
    command_timeout: Duration,
) -> Result<Option<session::SessionSettings>, ToolError> {
    let Some(endpoint) = config.endpoint.clone() else {
        return Ok(None);
    };
    let endpoint = cdp::CdpEndpoint::new(endpoint, config.auth_token.clone())
        .map_err(|error| ToolError::Config(format!("computer browser endpoint: {error}")))?;
    Ok(Some(session::SessionSettings {
        endpoint,
        policy: browser_events::UrlPolicy::new(&config.allowed_domains, &config.blocked_domains),
        start_url: config.start_url.clone(),
        width: config.display_width.get(),
        height: config.display_height.get(),
        command_timeout,
        max_screenshot_base64: MAX_GATEWAY_TOOL_OUTPUT_BYTES - REPORT_HEADROOM_BYTES,
    }))
}

/// Replaces the image of each of this response's gateway-executed computer outputs that the model is no longer sent
/// (see [`outdated_screenshots`]) with the "not retained" note. Returns the bytes of the images dropped.
pub(crate) fn retain_recent_screenshots(input: &mut ResponsesInput) -> usize {
    let ResponsesInput::Items(items) = input else {
        return 0;
    };
    let outdated = outdated_screenshots(items.iter().filter_map(|item| match item {
        InOutItem::Input(item) => Some(item),
        InOutItem::Output(_) => None,
    }));
    let mut dropped = 0;
    for item in items {
        let InOutItem::Input(InputItem::FunctionCallOutput(output)) = item else {
            continue;
        };
        let ToolCallOutput::Content(parts) = &mut output.output else {
            continue;
        };
        if !outdated.contains(&output.call_id) {
            continue;
        }
        for part in parts.iter_mut() {
            if let ToolOutputContent::InputImage(image) = part {
                dropped += image.image_url.as_ref().map_or(0, String::len);
                *part = ToolOutputContent::InputText(InputTextContent::new(SCREENSHOT_NOT_RETAINED));
            }
        }
    }
    dropped
}

/// The public `cu_` ID for a model call, keeping a native ID and translating a function call's `fc_` suffix.
#[must_use]
pub(crate) fn public_item_id(item_id: &str) -> String {
    if item_id.starts_with("cu_") {
        return item_id.to_owned();
    }
    if let Some(suffix) = item_id.strip_prefix("fc_").filter(|suffix| !suffix.is_empty()) {
        return format!("cu_{suffix}");
    }
    format!("cu_{:016x}", stable_name_hash(item_id))
}

#[cfg(test)]
mod executor_tests;
#[cfg(test)]
mod session_tests;
#[cfg(test)]
mod tests;
