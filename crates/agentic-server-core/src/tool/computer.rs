use std::collections::HashMap;

use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::types::io::{
    ComputerAction, ComputerCall, ComputerCallStatus, FunctionTool, FunctionToolCall, FunctionToolType, OutputItem,
    ToolChoice,
};
use crate::types::tools::ComputerToolParam;
use crate::types::tools::names::COMPUTER_FUNCTION_NAME;
use crate::utils::common::{deserialize_from_str, stable_name_hash};

use super::{ToolDeclaration, ToolEntry, ToolError, ToolHandler, ToolType};

/// Handler for the client-executed `type: "computer"` tool.
///
/// The declaration is normalized to one `computer` function for inference, and the model's call is restored to a
/// typed `computer_call` before it is returned to the client, which runs the actions and answers with a
/// `computer_call_output` screenshot. This handler does not implement `GatewayExecutor`: declaring the tool never
/// lets the gateway operate a screen.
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
        Some(Self::public_call(call, Some(actions), call.status.into()))
    }

    /// The public `computer_call`, incomplete and without actions, for a model call whose arguments stop before its
    /// action batch ends; `None` for any other arguments. The call's own status may not say:
    /// older vLLM versions mark a call cut off by the token limit `completed`.
    #[must_use]
    pub(crate) fn cut_off_item(call: &FunctionToolCall) -> Option<OutputItem> {
        let cut_off = match deserialize_from_str::<Value>(&call.arguments) {
            // vLLM's blocking response reports a partial batch as `{}`.
            Ok(arguments) => arguments.as_object().is_some_and(Map::is_empty),
            Err(error) => error.is_eof(),
        };
        cut_off.then(|| Self::public_call(call, None, ComputerCallStatus::Incomplete))
    }

    fn public_call(
        call: &FunctionToolCall,
        actions: Option<Vec<ComputerAction>>,
        status: ComputerCallStatus,
    ) -> OutputItem {
        OutputItem::ComputerCall(ComputerCall {
            agent: call.agent.clone(),
            id: Some(public_item_id(&call.id)),
            call_id: call.call_id.clone(),
            actions,
            pending_safety_checks: None,
            status: Some(status),
            extra: HashMap::new(),
        })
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

    fn validate(&self, _params: &ComputerToolParam) -> Result<(), ToolError> {
        Ok(())
    }

    fn normalize(&self, _params: &ComputerToolParam) -> Vec<FunctionTool> {
        vec![FunctionTool {
            type_: FunctionToolType::Function,
            name: COMPUTER_FUNCTION_NAME.to_owned(),
            description: Some(
                "Operate the caller's screen. The caller performs the actions in order, then returns a screenshot of \
                 the screen. Coordinates are integer pixels in the latest screenshot: x counts from the left edge and \
                 y from the top edge, as two separate fields. Request a screenshot action first when the screen state \
                 is unknown."
                    .to_owned(),
            ),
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

pub(crate) fn insert_computer_entry(entries: &mut HashMap<String, ToolEntry>) {
    entries.insert(
        COMPUTER_FUNCTION_NAME.to_owned(),
        ToolEntry::client(ToolType::Computer, None),
    );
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
mod tests;
