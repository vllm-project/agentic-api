use std::collections::HashSet;

use serde_json::{Value, json};

use super::*;
use crate::types::file_search::FileObject;
use crate::types::io::input::{ResolvedFiles, file_references_except};
use crate::types::request_response::RequestPayload;

fn model_call(arguments: &str) -> FunctionToolCall {
    serde_json::from_value(json!({
        "type": "function_call", "id": "fc_0123", "call_id": "call_1", "name": COMPUTER_FUNCTION_NAME,
        "arguments": arguments, "status": "completed"
    }))
    .unwrap()
}

#[test]
fn computer_entry_uses_client_execution() {
    let mut entries = HashMap::new();
    insert_computer_entry(
        &mut entries,
        &GatewayExecutors::default(),
        &ComputerToolParam::default(),
    )
    .unwrap();
    let entry = &entries[COMPUTER_FUNCTION_NAME];
    assert_eq!(entry.tool_type, ToolType::Computer);
    assert!(!entry.ownership.is_gateway());
}

#[test]
fn server_execution_without_a_configured_browser_is_refused() {
    let param: ComputerToolParam = serde_json::from_value(json!({"execution": "server"})).unwrap();
    let error = insert_computer_entry(&mut HashMap::new(), &GatewayExecutors::default(), &param).unwrap_err();
    assert!(error.to_string().contains("no browser configured"), "{error}");
}

#[test]
fn the_declaration_fields_are_typed_and_checked() {
    let unknown = serde_json::from_value::<ComputerToolParam>(json!({"execution": "remote"}));
    assert!(unknown.is_err());
    let client_screenshot: ComputerToolParam = serde_json::from_value(json!({"screenshot": "file"})).unwrap();
    assert!(ComputerHandler.validate(&client_screenshot).is_err());
    let server: ComputerToolParam =
        serde_json::from_value(json!({"execution": "server", "screenshot": "file"})).unwrap();
    assert!(ComputerHandler.validate(&server).is_ok());
    assert_eq!(
        serde_json::to_value(&server).unwrap(),
        json!({"execution": "server", "screenshot": "file"})
    );
}

#[test]
fn public_ids_keep_native_ids_and_translate_function_ids() {
    assert_eq!(public_item_id("cu_0123"), "cu_0123");
    assert_eq!(public_item_id("fc_0123"), "cu_0123");
    assert!(public_item_id("provider-item").starts_with("cu_"));
}

#[test]
fn model_call_is_restored_as_an_ordered_computer_call() {
    let call = model_call(
        r#"{"actions":[{"type":"click","button":"left","x":123,"y":122},{"type":"type","text":"penguin"}]}"#,
    );
    let Some(OutputItem::ComputerCall(restored)) = ComputerHandler::output_item(&call) else {
        panic!("expected a computer_call");
    };
    assert_eq!(
        serde_json::to_value(&restored).unwrap(),
        json!({"id": "cu_0123", "call_id": "call_1", "status": "completed",
               "actions": [{"type": "click", "button": "left", "x": 123, "y": 122}, {"type": "type", "text": "penguin"}]})
    );
}

#[test]
fn malformed_model_arguments_are_not_restored() {
    for arguments in [
        r#"{"actions":[{"type":"zoom"}]}"#,
        r#"{"actions":[{"type":"click","x":1}]}"#,
        r#"{"action":{"type":"screenshot"}}"#,
        r#"{"actions":[],"extra":true}"#,
        r#"{"actions":[{"type":"drag","path":[{"x":1,"y":2}],"keys":null}]}"#,
        r#"{"actions":[{"type":"keypress","keys":[]}]}"#,
        "not json",
    ] {
        assert!(
            ComputerHandler::output_item(&model_call(arguments)).is_none(),
            "{arguments}"
        );
    }
    // The schema's minimums themselves are restored.
    for arguments in [
        r#"{"actions":[{"type":"drag","path":[{"x":1,"y":2},{"x":3,"y":4}],"keys":null}]}"#,
        r#"{"actions":[{"type":"keypress","keys":["ENTER"]}]}"#,
    ] {
        assert!(
            ComputerHandler::output_item(&model_call(arguments)).is_some(),
            "{arguments}"
        );
    }
}

#[test]
fn normalized_schema_names_every_documented_action() {
    let [tool] = ComputerHandler
        .normalize(&ComputerToolParam::default())
        .try_into()
        .unwrap();
    assert_eq!(tool.name, COMPUTER_FUNCTION_NAME);
    let variants = tool.parameters.unwrap()["properties"]["actions"]["items"]["anyOf"].clone();
    let kinds: Vec<_> = variants
        .as_array()
        .unwrap()
        .iter()
        .map(|variant| variant["properties"]["type"]["enum"][0].as_str().unwrap().to_owned())
        .collect();
    // Strict mode: every property of every action is required.
    for variant in variants.as_array().unwrap() {
        let properties = variant["properties"].as_object().unwrap();
        assert_eq!(
            variant["required"].as_array().unwrap().len(),
            properties.len(),
            "{variant}"
        );
    }
    assert_eq!(tool.strict, Some(true));
    assert_eq!(
        kinds,
        [
            "click",
            "double_click",
            "drag",
            "keypress",
            "move",
            "screenshot",
            "scroll",
            "type",
            "wait"
        ]
    );
}

#[test]
fn a_point_written_as_one_x_pair_is_split_into_x_and_y() {
    // Qwen3.6's recorded form: `"x": [x, y]` with no `y`.
    let call = model_call(r#"{"actions":[{"type":"click","button":"left","x":[149,125]}]}"#);
    let Some(OutputItem::ComputerCall(restored)) = ComputerHandler::output_item(&call) else {
        panic!("expected a computer_call");
    };
    assert_eq!(
        serde_json::to_value(restored.actions).unwrap(),
        json!([{"type": "click", "button": "left", "x": 149, "y": 125}])
    );
    for arguments in [
        r#"{"actions":[{"type":"click","button":"left","x":[149,125],"y":3}]}"#,
        r#"{"actions":[{"type":"click","button":"left","x":[149]}]}"#,
        r#"{"actions":[{"type":"click","button":"left","x":[1.5,2]}]}"#,
    ] {
        assert!(
            ComputerHandler::output_item(&model_call(arguments)).is_none(),
            "{arguments}"
        );
    }
}

/// A request continuing a computer call per entry of `inline`: its screenshot was sent inline when `true`, kept as a
/// file otherwise. With no `execution`, a turn that declares no computer tool.
fn lineage(execution: Option<&str>, inline: &[bool]) -> RequestPayload {
    let mut input = Vec::new();
    for (index, inline) in inline.iter().enumerate() {
        input.push(json!({"type": "computer_call", "call_id": format!("call_{index}"),
            "actions": [{"type": "screenshot"}], "status": "completed"}));
        let screenshot = if *inline {
            json!({"type": "computer_screenshot", "image_url": "data:image/png;base64,AA=="})
        } else {
            json!({"type": "computer_screenshot", "file_id": format!("file-{index}")})
        };
        input.push(json!({"type": "computer_call_output", "call_id": format!("call_{index}"), "output": screenshot}));
    }
    let tools = execution.map_or_else(Vec::new, |execution| {
        vec![json!({"type": "computer", "execution": execution})]
    });
    serde_json::from_value(json!({"model": "test-model", "input": input, "tools": tools})).unwrap()
}

/// Five calls whose screenshots were kept as files.
fn file_lineage(execution: Option<&str>) -> RequestPayload {
    lineage(execution, &[false; 5])
}

#[test]
fn only_the_latest_file_screenshots_are_resolved_and_sent_whoever_ran_the_computer() {
    // The gateway fetches every file, so a lineage is windowed on every turn: with the tool, without it, or with a
    // client-executed computer.
    for request in [
        file_lineage(Some("server")),
        file_lineage(None),
        file_lineage(Some("client")),
    ] {
        assert_lineage_is_windowed(&request);
    }
}

#[test]
fn a_screenshot_a_client_sent_inline_is_never_replaced_nor_counted() {
    for execution in [Some("client"), None] {
        assert!(lineage(execution, &[true; 5]).outdated_screenshots().is_empty());
    }
    // Only the four files count toward the three kept.
    let mixed = lineage(None, &[true, false, true, false, false, true, false]);
    assert_eq!(mixed.outdated_screenshots(), HashSet::from(["call_1".to_owned()]));
}

fn assert_lineage_is_windowed(request: &RequestPayload) {
    let outdated = request.outdated_screenshots();
    assert_eq!(
        outdated,
        HashSet::from(["call_0".to_owned(), "call_1".to_owned()]),
        "all but the last three"
    );
    let resolved: Vec<String> = file_references_except(&request.input, &outdated)
        .into_iter()
        .map(|reference| reference.file_id)
        .collect();
    assert_eq!(resolved, ["file-2", "file-3", "file-4"]);

    let file = |id: &str| {
        (
            id.to_owned(),
            (
                FileObject {
                    id: id.to_owned(),
                    object: "file".to_owned(),
                    bytes: 3,
                    created_at: 0,
                    filename: "screen.png".to_owned(),
                    purpose: "vision".to_owned(),
                    status: "processed".to_owned(),
                },
                b"png".to_vec(),
            ),
        )
    };
    let files = ResolvedFiles::from([file("file-2"), file("file-3"), file("file-4")]);
    let tools = request.tools.as_deref().unwrap_or_default();
    let model = serde_json::to_value(request.input.normalized_model_input(tools, &files).unwrap()).unwrap();
    let outputs: Vec<&Value> = model
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["type"] == "function_call_output")
        .map(|item| &item["output"])
        .collect();
    assert_eq!(outputs.len(), 5);
    for older in &outputs[..2] {
        assert_eq!(older.as_str(), Some(SCREENSHOT_NOT_RETAINED));
    }
    for latest in &outputs[2..] {
        assert_eq!(latest[0]["image_url"], "data:image/png;base64,cG5n");
    }
}
