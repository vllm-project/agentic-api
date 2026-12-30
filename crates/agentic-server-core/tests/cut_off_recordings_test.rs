//! Recorded output cut off by `max_output_tokens`, each followed by a text-only turn
//! (`record_responses_api_cassettes.sh`, scenario `cut-off`).
use agentic_core::types::request_response::RequestPayload;
use serde_json::{Value, json};

mod support;

const CASES: [&str; 4] = ["function", "custom", "shell", "message"];

/// Each case with its cut-off turn and the turn that continues it, in recorded order.
fn recording(name: &str) -> Vec<(&'static str, [support::Turn; 2])> {
    let path = format!("{}/tests/cassettes/responses/{name}.yaml", env!("CARGO_MANIFEST_DIR"));
    let mut turns = support::load_cassette(&path).turns.into_iter();
    let cases = CASES
        .into_iter()
        .map(|case| (case, [turns.next().unwrap(), turns.next().unwrap()]))
        .collect();
    assert!(turns.next().is_none(), "{name}: unexpected turns");
    cases
}

fn final_response(turn: &support::Turn) -> Value {
    match &turn.response.body {
        Some(body) => body.clone(),
        None => support::recorded_named_sse_events(turn).pop().unwrap()["response"].take(),
    }
}

fn cut_off_item(response: &Value) -> &Value {
    response["output"].as_array().unwrap().last().unwrap()
}

/// The response status, the cut-off item's type and status, and the HTTP status of the next turn.
fn outcome([cut_off, next]: &[support::Turn; 2]) -> Value {
    let response = final_response(cut_off);
    let item = cut_off_item(&response);
    json!([
        response["status"],
        item["type"],
        item["status"],
        next.response.status_code
    ])
}

#[test]
fn the_recorded_gateway_stream_matches_the_reference_except_for_shell() {
    let reference = recording("response-cut-off-stream-openai");
    let gateway = recording("response-cut-off-stream-gateway");
    for ((case, reference), (_, gateway)) in reference.iter().zip(&gateway) {
        let (reference, gateway) = (outcome(reference), outcome(gateway));
        if *case == "shell" {
            assert_eq!(reference, json!(["incomplete", "shell_call", "completed", 400]));
            assert_eq!(gateway, json!(["incomplete", "shell_call", "incomplete", 200]));
        } else {
            assert_eq!(gateway, reference, "{case}");
        }
    }
}

/// vLLM's blocking response reports a cut-off call as the text generated so far.
#[test]
fn the_recorded_blocking_gateway_keeps_the_cut_off_text() {
    for (case, turns) in recording("response-cut-off-gateway") {
        assert_eq!(
            outcome(&turns),
            json!(["incomplete", "message", "incomplete", 200]),
            "{case}"
        );
        let response = final_response(&turns[0]);
        let text = &cut_off_item(&response)["content"][0]["text"];
        assert!(text.as_str().is_some_and(|text| !text.is_empty()), "{case}");
    }
}

fn request(turn: &support::Turn, previous_response_id: Option<&str>) -> RequestPayload {
    let body = &turn.request.body;
    serde_json::from_value(json!({
        "model": body.model, "input": body.input, "store": body.store, "stream": body.stream, "tools": body.tools,
        "max_output_tokens": body.max_output_tokens, "previous_response_id": previous_response_id
    }))
    .unwrap()
}

/// Not `shell`: `OpenAI` marks its cut-off call `completed` and refuses the next turn.
#[tokio::test]
async fn a_reference_cut_off_item_passes_through_and_the_next_turn_succeeds() {
    for name in ["response-cut-off-openai", "response-cut-off-stream-openai"] {
        for (case, turns) in recording(name).into_iter().filter(|(case, _)| *case != "shell") {
            let fixture = support::TestFixture::new(&turns.each_ref()).await;
            let [cut_off, next] = &turns;

            let (first, _) = support::run_to_end(request(cut_off, None), &fixture.exec_ctx).await;
            assert_eq!(first.status, "incomplete", "{name} {case}");
            let actual = serde_json::to_value(first.output.last()).unwrap();
            let response = final_response(cut_off);
            let expected = cut_off_item(&response);
            assert_eq!(actual["status"], "incomplete", "{name} {case}");
            for field in ["type", "call_id", "name", "arguments", "input"] {
                assert_eq!(actual[field], expected[field], "{name} {case} {field}");
            }
            assert_eq!(
                actual["content"][0]["text"], expected["content"][0]["text"],
                "{name} {case}"
            );

            let (answer, _) = support::run_to_end(request(next, Some(&first.id)), &fixture.exec_ctx).await;
            assert_eq!(answer.status, "completed", "{name} {case}");
        }
    }
}
