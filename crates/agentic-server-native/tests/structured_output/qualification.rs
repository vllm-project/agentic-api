//! Check live native/HTTP captures against the same public item, storage and SSE contract.
//! Model-generated wording and token counts may differ between frontend implementations.

use std::collections::HashSet;

use agentic_core::types::io::OutputItem;
use agentic_core::types::request_response::ResponsePayload;
use serde_json::Value;

use super::{array, events, text, value_str};

fn response(turn: &Value) -> Value {
    assert_eq!(turn["response"]["status_code"], 200);
    if turn["request"]["body"]["stream"] != true {
        return turn["response"]["body"].clone();
    }
    let frames = events(
        array(&turn["response"]["sse"])
            .iter()
            .flat_map(|raw| value_str(raw).lines()),
    );
    assert_eq!(frames[0]["type"], "response.created");
    assert_eq!(frames.last().unwrap()["type"], "response.completed");
    let result = &frames.last().unwrap()["response"];
    assert_eq!(result["id"], frames[0]["response"]["id"]);
    let mut completed = Vec::new();
    for (sequence, frame) in frames.iter().enumerate() {
        assert_eq!(frame["sequence_number"], sequence);
        assert_ne!(frame["type"], "error");
        if frame["type"] == "response.completed" {
            assert_eq!(sequence + 1, frames.len());
        }
        if frame["type"] == "response.output_item.done" {
            assert_eq!(frame["output_index"], completed.len());
            let item: OutputItem = serde_json::from_value(frame["item"].clone()).unwrap();
            completed.push(item);
        }
    }
    // HTTP item-done envelopes retain optional upstream nulls. Compare through
    // the same typed public items used by final response assembly.
    let final_response: ResponsePayload = serde_json::from_value(result.clone()).unwrap();
    assert_eq!(
        serde_json::to_value(completed).unwrap(),
        serde_json::to_value(final_response.output).unwrap()
    );
    result.clone()
}

fn check(capture: &str) -> Vec<HashSet<String>> {
    let cassette: Value = serde_yaml::from_str(capture).unwrap();
    let turns = array(&cassette["turns"]);
    assert_eq!(turns.len(), 10);
    let responses: Vec<_> = turns.iter().map(response).collect();
    let mut kinds: Vec<HashSet<String>> = Vec::new();
    for index in [0, 2, 4, 5, 7] {
        let public = &responses[index];
        let typed: ResponsePayload = serde_json::from_value(public.clone()).unwrap();
        assert_eq!(typed.status, "completed");
        assert!(!typed.output.iter().any(|item| matches!(item, OutputItem::Unknown)));
        let usage = &public["usage"];
        let input = usage["input_tokens"].as_u64().unwrap();
        let output = usage["output_tokens"].as_u64().unwrap();
        assert!(input > 0 && output > 0);
        assert_eq!(usage["total_tokens"], input + output);
        if let Some(reasoning) = usage["output_tokens_details"]["reasoning_tokens"].as_u64() {
            assert!(reasoning <= output);
        }
        kinds.push(
            array(&public["output"])
                .iter()
                .map(|item| value_str(&item["type"]).to_owned())
                .collect(),
        );
    }
    assert!(kinds[0].contains("reasoning") && kinds[0].contains("message"));
    for (created, retrieved) in [(0, 1), (7, 8)] {
        for field in ["id", "output", "usage"] {
            assert_eq!(responses[created][field], responses[retrieved][field]);
        }
    }
    assert_eq!(responses[2]["previous_response_id"], responses[0]["id"]);
    let history = array(&responses[3]["data"]);
    for item in array(&responses[0]["output"]) {
        assert!(history.iter().any(|stored| stored == item));
    }
    let call = array(&responses[4]["output"])
        .iter()
        .find(|item| item["type"] == "function_call")
        .unwrap();
    assert_eq!(call["name"], "get_weather");
    let arguments: Value = serde_json::from_str(value_str(&call["arguments"])).unwrap();
    assert_eq!(arguments["city"], "Paris");
    assert_eq!(responses[5]["previous_response_id"], responses[4]["id"]);
    assert!(kinds[3].contains("message"));
    assert!(!kinds[3].contains("function_call"));
    let history = array(&responses[6]["data"]);
    assert!(history.iter().any(|item| item == call));
    let result = history
        .iter()
        .find(|item| item["type"] == "function_call_output")
        .unwrap();
    assert_eq!(result["call_id"], call["call_id"]);
    assert_eq!(result["output"], "Paris is 21 degrees Celsius.");
    let tool = array(&responses[7]["output"])
        .iter()
        .find(|item| item["type"] == "web_search_call")
        .unwrap();
    assert_eq!(tool["status"], "completed");
    assert!(kinds[4].contains("message"));
    assert!(!kinds[4].contains("function_call"));
    for (index, marker) in [(5, "21"), (7, "SAPPHIRE")] {
        assert!(
            array(&responses[index]["output"])
                .iter()
                .filter(|item| item["type"] == "message")
                .any(|item| text(item).contains(marker)),
            "tool result {marker} did not reach the final answer"
        );
    }
    kinds
}

#[test]
fn live_native_and_http_recordings_preserve_the_same_responses_contract() {
    let captures = [
        include_str!("../cassettes/qwen3/native-json.yaml"),
        include_str!("../cassettes/qwen3/native-sse.yaml"),
        include_str!("../cassettes/qwen3/http-json.yaml"),
        include_str!("../cassettes/qwen3/http-sse.yaml"),
    ];
    let expected = check(captures[0]);
    for capture in &captures[1..] {
        assert_eq!(check(capture), expected);
    }
}
