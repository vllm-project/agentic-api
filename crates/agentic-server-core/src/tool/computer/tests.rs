use std::borrow::Cow;

use serde_json::{Value, json};

use super::*;
use crate::types::file_search::FileObject;
use crate::types::io::computer::{SCREENSHOT_NOT_RETAINED, ScreenshotWindow};
use crate::types::io::input::{ResolvedFiles, model_file_references};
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

/// The call ids of the screenshots the model is no longer sent, in input order.
fn outdated(request: &RequestPayload) -> Vec<String> {
    let input = request.input.model_input();
    let items: Vec<InputItem> = input.input_items().map(Cow::into_owned).collect();
    let mut window = ScreenshotWindow::over(&items, request.declares_server_computer());
    items
        .iter()
        .filter(|item| window.outdated(item))
        .map(|item| match item {
            InputItem::ComputerCallOutput(output) => output.call_id.clone(),
            other => panic!("only computer outputs are windowed here: {other:?}"),
        })
        .collect()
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
        assert_eq!(outdated(&request), ["call_0", "call_1"], "all but the last three");
        assert_sends_the_latest_three(&request, &["file-0", "file-1", "file-2", "file-3", "file-4"]);
    }
}

#[test]
fn repeated_outputs_for_one_call_are_windowed_one_by_one() {
    // A replay may answer one call several times; only the oldest of its four file screenshots is outdated.
    let mut input = vec![json!({"type": "computer_call", "call_id": "call_0",
        "actions": [{"type": "screenshot"}], "status": "completed"})];
    for index in 0..4 {
        input.push(json!({"type": "computer_call_output", "call_id": "call_0",
            "output": {"type": "computer_screenshot", "file_id": format!("file-{index}")}}));
    }
    let request: RequestPayload = serde_json::from_value(json!({"model": "test-model", "input": input})).unwrap();
    assert_eq!(outdated(&request), ["call_0"]);
    assert_sends_the_latest_three(&request, &["file-0", "file-1", "file-2", "file-3"]);
}

#[test]
fn a_screenshot_a_client_sent_inline_is_never_replaced_nor_counted() {
    for execution in [Some("client"), None] {
        assert!(outdated(&lineage(execution, &[true; 5])).is_empty());
    }
    // Only the four files count toward the three kept.
    let mixed = lineage(None, &[true, false, true, false, false, true, false]);
    assert_eq!(outdated(&mixed), ["call_1"]);
}

/// Of a request whose screenshots are the files `file_ids`, in order, only the last three are read and sent as
/// images; the older ones reach the model as the note.
fn assert_sends_the_latest_three(request: &RequestPayload, file_ids: &[&str]) {
    let kept = file_ids.len() - 3;
    let resolved: Vec<String> = model_file_references(&request.input, request.declares_server_computer())
        .into_iter()
        .map(|reference| reference.file_id)
        .collect();
    assert_eq!(resolved, file_ids[kept..]);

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
    let files: ResolvedFiles = file_ids[kept..].iter().map(|id| file(id)).collect();
    let tools = request.tools.as_deref().unwrap_or_default();
    let model = serde_json::to_value(request.input.normalized_model_input(tools, &files).unwrap()).unwrap();
    let outputs: Vec<&Value> = model
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["type"] == "function_call_output")
        .map(|item| &item["output"])
        .collect();
    assert_eq!(outputs.len(), file_ids.len());
    for older in &outputs[..kept] {
        assert_eq!(older.as_str(), Some(SCREENSHOT_NOT_RETAINED));
    }
    for latest in &outputs[kept..] {
        assert_eq!(latest[0]["image_url"], "data:image/png;base64,cG5n");
    }
}

#[test]
fn an_outdated_computer_output_keeps_its_other_attachments() {
    // Four of this response's own computer outputs; the oldest also attaches a file, which the model is still sent.
    let mut input = Vec::new();
    for index in 0..4 {
        input.push(
            json!({"type": "function_call", "call_id": format!("call_{index}"), "name": COMPUTER_FUNCTION_NAME,
            "arguments": "{}"}),
        );
        let mut parts = vec![json!({"type": "input_image", "image_url": "data:image/png;base64,AA=="})];
        if index == 0 {
            parts = vec![
                json!({"type": "input_image", "file_id": "file-shot"}),
                json!({"type": "input_file", "file_id": "file-notes"}),
            ];
        }
        input.push(json!({"type": "function_call_output", "call_id": format!("call_{index}"), "output": parts}));
    }
    let request: RequestPayload = serde_json::from_value(json!({"model": "test-model", "input": input,
        "tools": [{"type": "computer", "execution": "server"}]}))
    .unwrap();

    let resolved: Vec<String> = model_file_references(&request.input, request.declares_server_computer())
        .into_iter()
        .map(|reference| reference.file_id)
        .collect();
    assert_eq!(
        resolved,
        ["file-notes"],
        "the outdated image is not read, its attachment is"
    );

    let notes = FileObject {
        id: "file-notes".to_owned(),
        object: "file".to_owned(),
        bytes: 5,
        created_at: 0,
        filename: "notes.txt".to_owned(),
        purpose: "assistants".to_owned(),
        status: "processed".to_owned(),
    };
    let files = ResolvedFiles::from([("file-notes".to_owned(), (notes, b"hello".to_vec()))]);
    let tools = request.tools.as_deref().unwrap_or_default();
    let model = serde_json::to_value(request.input.normalized_model_input(tools, &files).unwrap()).unwrap();
    let oldest = model[1]["output"].to_string();
    assert!(oldest.contains(SCREENSHOT_NOT_RETAINED), "{oldest}");
    assert!(!oldest.contains("input_image"), "{oldest}");
    assert!(oldest.contains("hello"), "the attachment is inlined: {oldest}");
}

#[test]
fn a_client_function_named_computer_is_sent_as_given() {
    // Without a gateway-run computer, a function named `computer` is the client's own: none of its five images, inline
    // or kept as files, is replaced, and every file is read.
    let mut input = Vec::new();
    for index in 0..5 {
        input.push(
            json!({"type": "function_call", "call_id": format!("call_{index}"), "name": COMPUTER_FUNCTION_NAME,
            "arguments": "{}"}),
        );
        let image = if index % 2 == 0 {
            json!({"type": "input_image", "image_url": "data:image/png;base64,AA=="})
        } else {
            json!({"type": "input_image", "file_id": format!("file-{index}")})
        };
        input.push(json!({"type": "function_call_output", "call_id": format!("call_{index}"), "output": [image]}));
    }
    for tools in [
        json!([{"type": "function", "name": COMPUTER_FUNCTION_NAME, "parameters": {}}]),
        json!([]),
    ] {
        let request: RequestPayload =
            serde_json::from_value(json!({"model": "test-model", "input": input, "tools": tools})).unwrap();
        assert!(!request.declares_server_computer());
        let resolved: Vec<String> = model_file_references(&request.input, request.declares_server_computer())
            .into_iter()
            .map(|reference| reference.file_id)
            .collect();
        assert_eq!(resolved, ["file-1", "file-3"], "every file is read");

        let file = |id: &str| {
            let object = FileObject {
                id: id.to_owned(),
                object: "file".to_owned(),
                bytes: 3,
                created_at: 0,
                filename: "screen.png".to_owned(),
                purpose: "vision".to_owned(),
                status: "processed".to_owned(),
            };
            (id.to_owned(), (object, b"png".to_vec()))
        };
        let files: ResolvedFiles = resolved.iter().map(|id| file(id)).collect();
        let tools = request.tools.as_deref().unwrap_or_default();
        let model = serde_json::to_value(request.input.normalized_model_input(tools, &files).unwrap()).unwrap();
        let model = model.to_string();
        assert!(!model.contains(SCREENSHOT_NOT_RETAINED), "{model}");
        assert_eq!(model.matches("input_image").count(), 5, "{model}");
    }
}
