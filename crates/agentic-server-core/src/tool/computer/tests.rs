use serde_json::json;

use super::*;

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
    insert_computer_entry(&mut entries);
    let entry = &entries[COMPUTER_FUNCTION_NAME];
    assert_eq!(entry.tool_type, ToolType::Computer);
    assert!(!entry.ownership.is_gateway());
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
fn only_arguments_that_stop_early_are_a_cut_off_call() {
    for (arguments, cut_off) in [
        ("", true),
        ("{}", true),
        (r#"{"actions": "#, true),
        (r#"{"actions": [{"type": "type", "text": "pen"#, true),
        (r#"{"actions": [{"type": "wait"}]"#, true),
        (r#"{"actions": [{"type": "wait"}]}"#, false),
        (r#"{"actions": []}"#, false),
        (r#"{"actions": [{"type": "zoom"}]}"#, false),
        (r#"{"action": {"type": "wait"}}"#, false),
        ("[]", false),
        ("not json", false),
    ] {
        let item = ComputerHandler::cut_off_item(&model_call(arguments));
        assert_eq!(
            item.map(|item| serde_json::to_value(item).unwrap()),
            cut_off.then(
                || json!({"type": "computer_call", "id": "cu_0123", "call_id": "call_1", "status": "incomplete"})
            ),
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
