//! Check live native/HTTP captures against the same public item, storage and SSE contract.
//! Model-generated wording and token counts may differ between frontend implementations.

use std::collections::{HashSet, VecDeque};
use std::sync::atomic::Ordering;

use agentic_core::types::io::OutputItem;
use agentic_core::types::request_response::ResponsePayload;
use reqwest::RequestBuilder;
use serde_json::{Value, json};

use super::gateway::{self, Generation};
use super::{array, client, events, output, streamed, text, value_str};

const STOP_HTTP: &str = include_str!("../cassettes/stopping/http.yaml");
const STOP_NATIVE: &str = include_str!("../cassettes/stopping/native.yaml");

pub(super) fn response(turn: &Value) -> Value {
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

fn empty_assistant(response: &Value) -> &Value {
    assert_eq!(response["status"], "completed");
    let item = output(response);
    assert!(value_str(&item["id"]).starts_with("msg_"));
    assert_eq!(item["type"], "message");
    assert_eq!(item["role"], "assistant");
    assert_eq!(item["status"], "completed");
    assert_eq!(item["content"], json!([]));
    item
}

fn check_stop_continuation(parent: &Value, stored: &Value, child: &Value, history: &Value) {
    let item = output(parent);
    assert_eq!(stored["id"], parent["id"]);
    assert_eq!(stored["output"], parent["output"]);
    assert_eq!(stored["usage"], parent["usage"]);
    assert_eq!(child["previous_response_id"], parent["id"]);
    assert_eq!(text(output(child)), "alpha beta gamma");
    let [first, retained, last] = array(&history["data"]) else {
        panic!("unexpected history: {history}")
    };
    assert_eq!(first["role"], "user");
    assert_eq!(retained, item);
    assert_eq!(last["role"], "user");
}

async fn checked_json(request: RequestBuilder) -> Value {
    request
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap()
}

fn immediate_stop_stream(frames: &[Value]) -> &Value {
    let [created, progress, added, done, completed] = frames else {
        panic!("unexpected immediate-stop lifecycle: {frames:?}");
    };
    for (sequence, (frame, kind)) in frames
        .iter()
        .zip([
            "response.created",
            "response.in_progress",
            "response.output_item.added",
            "response.output_item.done",
            "response.completed",
        ])
        .enumerate()
    {
        assert_eq!(frame["sequence_number"], sequence);
        assert_eq!(frame["type"], kind);
    }
    let result = &completed["response"];
    let item = empty_assistant(result);
    assert_eq!(created["response"]["id"], result["id"]);
    assert_eq!(progress["response"]["id"], result["id"]);
    assert_eq!(added["output_index"], 0);
    assert_eq!(done["output_index"], 0);
    let mut opening = item.clone();
    opening["status"] = json!("in_progress");
    assert_eq!(added["item"], opening);
    assert_eq!(&done["item"], item);
    result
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

#[test]
fn native_and_http_recordings_agree_on_stop_conditions() {
    for (capture, native) in [(STOP_HTTP, false), (STOP_NATIVE, true)] {
        let cassette: Value = serde_yaml::from_str(capture).unwrap();
        let turns = array(&cassette["turns"]);
        assert_eq!(turns.len(), 20);
        for (index, expected, sampled_tokens) in [
            (0, "alpha beta gamma", 4),
            (1, "alpha b", 3),
            (3, "alpha beta gamma", 4),
            (5, "alpha beta ga", 3),
            (6, "alpha", 2),
            (7, "alpha beta", 2),
        ] {
            let turn = &turns[index];
            let result = response(turn);
            assert_eq!(result["status"], "completed");
            assert_eq!(result["usage"]["output_tokens"], sampled_tokens);
            assert_eq!(text(output(&result)), expected);
            if turn["request"]["body"]["stream"] == true {
                let frames = events(
                    array(&turn["response"]["sse"])
                        .iter()
                        .flat_map(|raw| value_str(raw).lines()),
                );
                let deltas: String = frames
                    .iter()
                    .filter(|frame| frame["type"] == "response.output_text.delta")
                    .map(|frame| value_str(&frame["delta"]))
                    .collect();
                assert_eq!(deltas, expected);
            }
        }
        let stopped = response(&turns[1]);
        let immediate = response(&turns[8]);
        assert_eq!(turns[8]["request"]["body"]["stop"], "alpha");
        assert_eq!(immediate["usage"]["output_tokens"], 1);
        empty_assistant(&immediate);
        assert_eq!(turns[9]["response"]["status_code"], 400);
        assert_eq!(turns[9]["response"]["body"]["error"]["param"], "stop_token_ids");
        let invalid = &turns[10];
        assert_eq!(invalid["request"]["body"]["stream"], true);
        assert_eq!(array(&invalid["request"]["body"]["stop"]).len(), 5);
        assert_eq!(invalid["response"]["status_code"], 400);
        assert_eq!(invalid["response"]["headers"]["content-type"], "application/json");
        assert_eq!(
            invalid["response"]["body"]["error"]["param"],
            if native { "stop" } else { "body.stop" }
        );
        let streamed_stop = &turns[14];
        assert_eq!(streamed_stop["request"]["body"]["stop_token_ids"], json!([7141]));
        assert_eq!(streamed_stop["request"]["body"]["stream"], true);
        let frames = events(
            array(&streamed_stop["response"]["sse"])
                .iter()
                .flat_map(|raw| value_str(raw).lines()),
        );
        let streamed = immediate_stop_stream(&frames);
        assert_eq!(streamed["usage"]["output_tokens"], 1);
        for (parent, chain) in [
            (&stopped, &turns[2..5]),
            (&immediate, &turns[11..14]),
            (streamed, &turns[15..18]),
        ] {
            assert_eq!(chain[1]["request"]["body"]["previous_response_id"], parent["id"]);
            let child = response(&chain[1]);
            assert_eq!(
                chain[2]["request"]["path"],
                format!("/v1/responses/{}/input_items", value_str(&child["id"]))
            );
            check_stop_continuation(parent, &response(&chain[0]), &child, &response(&chain[2]));
        }
        let stateless = response(&turns[18]);
        let request = &turns[19]["request"]["body"];
        assert_eq!(turns[18]["request"]["body"]["store"], false);
        assert_eq!(request["store"], false);
        assert!(request.get("previous_response_id").is_none());
        assert_eq!(&request["input"][1], empty_assistant(&stateless));
        assert_eq!(text(output(&response(&turns[19]))), "alpha beta gamma");
    }
}

#[tokio::test]
async fn stopped_text_survives_streaming_retrieval_and_continuation() {
    let cassette: Value = serde_yaml::from_str(STOP_HTTP).unwrap();
    let turns = array(&cassette["turns"]);
    let control = response(&turns[0]);
    // The fixture always generates the full control text. "eta g" straddles its two token batches.
    let sample = || Generation::text(text(output(&control)));
    let mut continued = sample();
    continued.previous_message = Some(text(output(&response(&turns[1]))).to_owned());
    let model = value_str(&turns[0]["request"]["body"]["model"]);
    let (url, queue, observations, server) =
        gateway::start(VecDeque::from([sample(), continued, sample()]), model, |_| {}).await;
    let client = client();
    let mut parent = Value::Null;
    for index in [1, 3, 5] {
        let mut body = turns[index]["request"]["body"].clone();
        if index == 3 {
            body["previous_response_id"] = parent["id"].clone();
        }
        let reply = client
            .post(format!("{url}/v1/responses"))
            .json(&body)
            .send()
            .await
            .unwrap();
        let reply = reply.error_for_status().unwrap();
        let actual = if body["stream"] == true {
            streamed(reply.text().await.unwrap().lines())
        } else {
            reply.json().await.unwrap()
        };
        assert_eq!(actual["status"], "completed");
        assert_eq!(text(output(&actual)), text(output(&response(&turns[index]))));
        let id = value_str(&actual["id"]);
        if index == 1 {
            let stored = checked_json(client.get(format!("{url}/v1/responses/{id}"))).await;
            assert_eq!(stored["output"], actual["output"]);
            parent = actual;
        } else if index == 3 {
            let history = checked_json(client.get(format!("{url}/v1/responses/{id}/input_items"))).await;
            assert!(array(&history["data"]).contains(output(&parent)));
        }
    }
    for (param, mut invalid) in [
        ("stop_token_ids", turns[9]["request"]["body"].clone()),
        ("stop", json!({"model": model, "input": "hi", "stop": ""})),
    ] {
        for stream in [false, true] {
            invalid["stream"] = stream.into();
            let reply = client
                .post(format!("{url}/v1/responses"))
                .json(&invalid)
                .send()
                .await
                .unwrap();
            assert_eq!(reply.status(), 400);
            assert!(
                reply.headers()["content-type"]
                    .to_str()
                    .unwrap()
                    .starts_with("application/json")
            );
            let error = reply.json::<Value>().await.unwrap();
            assert_eq!(error["error"]["type"], "invalid_request_error");
            assert_eq!(error["error"]["param"], param);
        }
    }
    assert!(queue.lock().unwrap().is_empty());
    assert_eq!(observations.admitted.load(Ordering::SeqCst), 3);
    server.abort();
}

#[tokio::test]
async fn immediate_stop_message_survives_streaming_retrieval_and_continuation() {
    let sample = || Generation::text("alpha beta gamma");
    let steps = [false, true]
        .into_iter()
        .flat_map(|_| {
            let mut child = sample();
            child.previous_message = Some(String::new());
            [sample(), child]
        })
        .collect();
    let (url, queue, _, server) = gateway::start(steps, "test", |_| {}).await;
    let responses = format!("{url}/v1/responses");
    let client = client();
    for stream in [false, true] {
        let reply = client
            .post(&responses)
            .json(&json!({"model":"test","input":"repeat","stop":"alpha","store":true,"stream":stream}))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        let parent: Value = if stream {
            immediate_stop_stream(&events(reply.text().await.unwrap().lines())).clone()
        } else {
            reply.json().await.unwrap()
        };
        empty_assistant(&parent);
        let parent_id = value_str(&parent["id"]);
        let stored = checked_json(client.get(format!("{responses}/{parent_id}"))).await;
        let child = checked_json(
            client
                .post(&responses)
                .json(&json!({"model":"test","input":"again","previous_response_id":parent_id,"store":true})),
        )
        .await;
        let history = checked_json(client.get(format!("{responses}/{}/input_items", value_str(&child["id"])))).await;
        check_stop_continuation(&parent, &stored, &child, &history);
    }
    assert!(queue.lock().unwrap().is_empty());
    server.abort();
}

#[tokio::test]
async fn client_can_replay_an_immediate_stop_message_without_storage() {
    let mut replay = Generation::text("alpha beta gamma");
    replay.previous_message = Some(String::new());
    let steps = VecDeque::from([Generation::text("alpha beta gamma"), replay]);
    let (url, queue, _, server) = gateway::start(steps, "test", |_| {}).await;
    let responses = format!("{url}/v1/responses");
    let client = client();
    let parent = checked_json(client.post(&responses).json(&json!({
        "model":"test","input":"repeat","stop":"alpha","store":false
    })))
    .await;
    let message = empty_assistant(&parent);
    let child = checked_json(client.post(&responses).json(&json!({
        "model":"test","input":[{"role":"user","content":"repeat"},message,{"role":"user","content":"again"}],
        "store":false
    })))
    .await;
    assert_eq!(text(output(&child)), "alpha beta gamma");
    for response in [parent, child] {
        let id = value_str(&response["id"]);
        assert_eq!(
            client.get(format!("{responses}/{id}")).send().await.unwrap().status(),
            404
        );
    }
    assert!(queue.lock().unwrap().is_empty());
    server.abort();
}
