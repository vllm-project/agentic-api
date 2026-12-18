use serde_json::json;

use super::*;
use crate::types::io::OutputItem;

#[test]
fn recorded_calls_round_trip_with_order_and_explicit_null_keys() {
    // Shapes from computer-openai-reference-loop-*: screenshot first, then a batched click and type.
    for wire in [
        json!({"id": "cu_1", "type": "computer_call", "status": "completed", "call_id": "call_1",
               "actions": [{"type": "screenshot"}]}),
        json!({"id": "cu_2", "type": "computer_call", "status": "completed", "call_id": "call_2",
               "actions": [{"type": "click", "button": "left", "keys": null, "x": 154, "y": 271},
                           {"type": "type", "text": "penguin"}]}),
    ] {
        let item: OutputItem = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(serde_json::to_value(&item).unwrap(), wire);
        let OutputItem::ComputerCall(call) = item else {
            panic!("expected a computer_call");
        };
        assert!(call.validate_input().is_ok());
    }
}

#[test]
fn every_documented_action_round_trips() {
    let actions = json!([
        {"type": "click", "button": "right", "x": 1, "y": 2, "keys": ["SHIFT"]},
        {"type": "click", "button": "wheel", "x": 1, "y": 2},
        {"type": "double_click", "x": 3, "y": 4, "keys": null},
        {"type": "drag", "path": [{"x": 0, "y": 0}, {"x": 10, "y": 20}]},
        {"type": "keypress", "keys": ["CTRL", "A"]},
        {"type": "move", "x": 5, "y": 6},
        {"type": "screenshot"},
        {"type": "scroll", "x": 7, "y": 8, "scroll_x": 0, "scroll_y": -120},
        {"type": "type", "text": "penguin"},
        {"type": "wait"}
    ]);
    let parsed: Vec<ComputerAction> = serde_json::from_value(actions.clone()).unwrap();
    assert_eq!(parsed.len(), 10);
    assert_eq!(serde_json::to_value(parsed).unwrap(), actions);
}

#[test]
fn undocumented_action_type_is_rejected() {
    // The provider answers 400 "Invalid value: 'zoom'. Supported values are: ..." (errors leg, t6).
    assert!(serde_json::from_value::<ComputerAction>(json!({"type": "zoom", "factor": 2})).is_err());
}

#[test]
fn replayed_call_needs_batched_actions() {
    for wire in [
        json!({"call_id": "call_1", "action": {"type": "click", "button": "left", "x": 1, "y": 2}}),
        json!({"call_id": "call_1", "status": "incomplete"}),
        json!({"call_id": "call_1", "actions": [], "action": {"type": "wait"}}),
    ] {
        let call: ComputerCall = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(call.validate_input(), Err(ComputerItemError::ActionsRequired), "{wire}");
    }
    let empty: ComputerCall = serde_json::from_value(json!({"call_id": "call_1", "actions": []})).unwrap();
    assert!(
        empty.validate_input().is_ok(),
        "an empty batch is accepted (errors leg, t8)"
    );
}

#[test]
fn screenshot_names_exactly_one_source_and_keeps_its_tag() {
    let output = |screenshot: Value| -> ComputerCallOutputMessage {
        serde_json::from_value(json!({"call_id": "call_1", "output": screenshot})).unwrap()
    };
    for valid in [
        json!({"type": "computer_screenshot", "image_url": "data:image/png;base64,AA==", "detail": "original"}),
        json!({"type": "computer_screenshot", "file_id": "file-1"}),
        json!({"type": "input_image", "image_url": "data:image/png;base64,AA=="}),
    ] {
        let message = output(valid.clone());
        assert!(message.validate_input().is_ok(), "{valid}");
        assert_eq!(serde_json::to_value(&message.output).unwrap(), valid);
    }
    for invalid in [
        json!({"type": "computer_screenshot"}),
        json!({"type": "computer_screenshot", "file_id": "file-1", "image_url": "data:image/png;base64,AA=="}),
    ] {
        assert_eq!(
            output(invalid.clone()).validate_input(),
            Err(ComputerItemError::ScreenshotSource),
            "{invalid}"
        );
    }
}

#[test]
fn output_keeps_safety_acknowledgements_and_provider_fields() {
    let wire = json!({
        "id": "cuo_1", "call_id": "call_1", "status": "completed", "current_url": null,
        "acknowledged_safety_checks": [{"id": "sc_1", "code": "malicious_instructions", "message": "check"}],
        "output": {"type": "computer_screenshot", "file_id": "file-1", "detail": "original"}
    });
    let message: ComputerCallOutputMessage = serde_json::from_value(wire.clone()).unwrap();
    assert_eq!(serde_json::to_value(message).unwrap(), wire);
}

#[test]
fn only_a_call_without_any_action_asks_for_nothing() {
    for (fields, lacks_actions) in [
        (json!({"status": "incomplete"}), true),
        (json!({"status": "in_progress"}), true),
        (json!({"status": "incomplete", "action": null}), true),
        (json!({"status": "completed", "actions": []}), false),
        (
            json!({"status": "incomplete", "actions": [{"type": "screenshot"}]}),
            false,
        ),
        (json!({"status": "completed", "action": {"type": "screenshot"}}), false),
    ] {
        let mut call = fields.clone();
        call["call_id"] = json!("call_1");
        let call: ComputerCall = serde_json::from_value(call).unwrap();
        assert_eq!(call.lacks_actions(), lacks_actions, "{fields}");
    }
}
