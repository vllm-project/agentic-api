//! Cassette-based integration tests for the Conversation API (cases 6–10).
//!
//! Mirrors `test_conversation_api.py`. Each conversation cassette includes a
//! `/v1/conversations` creation turn — mirrored here via `create_conversation()`.
//! `TestFixture` serves only `/v1/responses` turns on the mock HTTP server.

mod support;

use agentic_core::executor::{ExecuteRequest, ExecutionContext};
use agentic_core::storage::ConversationStore;
use agentic_core::types::conversations::ConversationMetadata;
use agentic_core::types::io::InOutItem;
use agentic_core::types::request_response::RequestPayload;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::sync::Arc;
use support::{
    TestFixture, collect_stream, expected_text, function_call_response, load_cassette, make_request, output_text,
    request_input_texts, responses_turns, text_response, tool_search_function_declarations, tool_search_output,
    tool_search_request, unwrap_blocking,
};

/// Create an empty conversation owned by the default tenant, as `POST /v1/conversations` does,
/// and return its ID.
async fn create_conversation(exec_ctx: &ExecutionContext) -> String {
    exec_ctx
        .conv_handler
        .create("default_tenant", &ConversationMetadata::new(), &[])
        .await
        .expect("create conversation")
        .id
}

const DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/cassettes/text_only/conversation");

fn item_ids(items: &Value) -> Vec<String> {
    items
        .as_array()
        .expect("item array")
        .iter()
        .filter_map(|item| item["id"].as_str().map(str::to_owned))
        .collect()
}

fn item_texts(items: &Value) -> Vec<String> {
    items
        .as_array()
        .expect("item array")
        .iter()
        .map(|item| match &item["content"] {
            Value::String(content) => content.clone(),
            Value::Array(parts) => parts.iter().filter_map(|part| part["text"].as_str()).collect(),
            _ => String::new(),
        })
        .collect()
}

fn item_roles(items: &Value) -> Vec<String> {
    items
        .as_array()
        .expect("item array")
        .iter()
        .map(|item| item["role"].as_str().unwrap_or_default().to_owned())
        .collect()
}

fn recorded_output(turn: &support::Turn) -> Value {
    if let Some(body) = &turn.response.body {
        return body["output"].clone();
    }
    support::recorded_named_sse_events(turn)
        .into_iter()
        .rev()
        .find(|event| event["type"] == "response.completed")
        .map(|event| event["response"]["output"].clone())
        .expect("recorded turn has a completed event")
}

/// A recorded two-turn conversation keeps the history clients and the model server see.
async fn assert_recorded_conversation_history(
    fixture: &TestFixture,
    conversation_id: &str,
    first: &support::Turn,
    second: &support::Turn,
) {
    let store = ConversationStore::new(Arc::clone(&fixture.pool));
    let items = store
        .rehydrate("default_tenant", conversation_id)
        .await
        .expect("rehydrate conversation");
    let history = Value::Array(
        items
            .items
            .iter()
            .map(|item| match item {
                InOutItem::Input(input) => serde_json::to_value(input).expect("serialize input item"),
                InOutItem::Output(output) => serde_json::to_value(output).expect("serialize output item"),
            })
            .collect(),
    );
    let first_output = recorded_output(first);
    let second_output = recorded_output(second);
    let first_prompt = first.request.body.input.as_str().unwrap_or_default();
    let second_prompt = second.request.body.input.as_str().unwrap_or_default();

    assert_eq!(
        item_ids(&history),
        item_ids(&first_output)
            .into_iter()
            .chain(item_ids(&second_output))
            .collect::<Vec<_>>()
    );
    assert_eq!(item_roles(&history), ["user", "assistant", "user", "assistant"]);
    assert_eq!(
        item_texts(&history),
        [
            first_prompt.to_owned(),
            expected_text(first),
            second_prompt.to_owned(),
            expected_text(second)
        ]
    );

    // Each row keeps the recorded public identity and its own primary key.
    let rows: Vec<(String, Option<String>)> =
        sqlx::query_as("SELECT id, public_id FROM items WHERE conversation_id = $1 ORDER BY seq")
            .bind(conversation_id)
            .fetch_all(fixture.pool.as_ref())
            .await
            .expect("list conversation rows");
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[1].0, item_ids(&first_output)[0]);
    assert_eq!(rows[3].0, item_ids(&second_output)[0]);
    assert_eq!(rows[1].1.as_deref(), Some(item_ids(&first_output)[0].as_str()));
    assert_eq!(rows[3].1.as_deref(), Some(item_ids(&second_output)[0].as_str()));
    assert_eq!(
        rows.iter().map(|row| &row.0).collect::<HashSet<_>>().len(),
        4,
        "conversation rows must not share a primary key"
    );

    // The second turn forwards the recorded history and the new input upstream.
    let bodies = fixture.request_bodies().await;
    assert_eq!(bodies.len(), 2);
    assert_eq!(item_ids(&bodies[1]["input"]), item_ids(&first_output));
    assert_eq!(
        item_texts(&bodies[1]["input"]),
        [first_prompt.to_owned(), expected_text(first), second_prompt.to_owned()]
    );
}

/// Case 6 — two turns, non-streaming, via `conversation_id`.
#[tokio::test]
async fn test_two_turn_nonstreaming_conversation() {
    // Arrange
    let cassette = load_cassette(&format!("{DIR}/conv-two-turn-gpt-4o-nonstreaming.yaml"));
    let all: Vec<_> = cassette.turns.iter().collect();
    let fixture = TestFixture::new(&all).await;
    let ctx = &fixture.exec_ctx;
    let resp = responses_turns(&cassette);
    let (t1, t2) = (resp[0], resp[1]);

    // Mirrors /v1/conversations creation turn
    let conv_id = create_conversation(ctx).await;

    // Act
    let p1 = unwrap_blocking(
        ExecuteRequest::new(
            make_request(&t1.request.body.input, true, false, None, Some(conv_id.clone())),
            Arc::clone(ctx),
        )
        .run()
        .await
        .expect("t1"),
    );
    let p2 = unwrap_blocking(
        ExecuteRequest::new(
            make_request(&t2.request.body.input, true, false, None, Some(conv_id.clone())),
            Arc::clone(ctx),
        )
        .run()
        .await
        .expect("t2"),
    );

    // Assert
    assert!(p1.id.starts_with("resp_"));
    assert_eq!(p1.status, "completed");
    assert_eq!(output_text(&p1), expected_text(t1));
    assert_ne!(p2.id, p1.id);
    assert_eq!(p2.status, "completed");
    assert_eq!(output_text(&p2), expected_text(t2));
    assert_recorded_conversation_history(&fixture, &conv_id, t1, t2).await;
}

#[tokio::test]
async fn tool_search_conversation_continuation_rebuilds_loaded_tools_from_history() {
    let fixture = TestFixture::new_with_responses(vec![
        function_call_response("fc_search", "call_search", "tool_search", r#"{"query":"weather"}"#),
        function_call_response("fc_weather", "call_weather", "get_weather", r#"{"city":"Paris"}"#),
        text_response("conversation weather complete"),
    ])
    .await;
    let conversation_id = create_conversation(&fixture.exec_ctx).await;
    let declarations = tool_search_function_declarations("get_weather", "Get weather");

    let first = unwrap_blocking(
        ExecuteRequest::new(
            tool_search_request(
                "find weather",
                Some(declarations),
                true,
                None,
                Some(conversation_id.clone()),
            ),
            Arc::clone(&fixture.exec_ctx),
        )
        .run()
        .await
        .expect("conversation search turn"),
    );
    assert_eq!(
        serde_json::to_value(&first.output[0]).unwrap()["type"],
        "tool_search_call"
    );

    let second = unwrap_blocking(
        ExecuteRequest::new(
            tool_search_request(
                json!([tool_search_output("call_search", "get_weather", "Get weather")]),
                None,
                true,
                None,
                Some(conversation_id.clone()),
            ),
            Arc::clone(&fixture.exec_ctx),
        )
        .run()
        .await
        .expect("conversation search output"),
    );
    assert_eq!(serde_json::to_value(&second.output[0]).unwrap()["name"], "get_weather");

    let third = unwrap_blocking(
        ExecuteRequest::new(
            tool_search_request(
                json!([{
                    "type": "function_call_output",
                    "call_id": "call_weather",
                    "output": "sunny"
                }]),
                None,
                true,
                None,
                Some(conversation_id),
            ),
            Arc::clone(&fixture.exec_ctx),
        )
        .run()
        .await
        .expect("conversation loaded-function output"),
    );
    assert_eq!(output_text(&third), "conversation weather complete");

    let requests = fixture.request_bodies().await;
    assert_eq!(requests.len(), 3);
    for request in &requests[1..] {
        assert!(
            request["tools"]
                .as_array()
                .expect("inherited tools")
                .iter()
                .any(|tool| { tool["name"] == "get_weather" && tool.get("defer_loading").is_none() })
        );
        assert!(
            request["tools"]
                .as_array()
                .unwrap()
                .iter()
                .all(|tool| tool["name"] != "tool_search")
        );
        assert!(!request.to_string().contains("tool_search_call"));
        assert!(!request.to_string().contains("tool_search_output"));
    }
}

#[tokio::test]
async fn tool_search_previous_response_branch_cannot_replace_conversation_history() {
    let fixture = TestFixture::new_with_responses(vec![
        function_call_response("fc_winner", "call_winner", "tool_search", r#"{"query":"winner"}"#),
        text_response("winner loaded"),
        text_response("winner checkpoint"),
        function_call_response("fc_branch", "call_branch", "tool_search", r#"{"query":"branch"}"#),
        text_response("branch loaded"),
        text_response("conversation resumed"),
    ])
    .await;
    let conversation_id = create_conversation(&fixture.exec_ctx).await;
    let run = |request| ExecuteRequest::new(request, Arc::clone(&fixture.exec_ctx)).run();

    let winner_search = unwrap_blocking(
        run(tool_search_request(
            "find winner",
            Some(tool_search_function_declarations("winner_tool", "Winner tool")),
            true,
            None,
            Some(conversation_id.clone()),
        ))
        .await
        .expect("conversation search call"),
    );
    assert_eq!(
        serde_json::to_value(&winner_search.output[0]).unwrap()["type"],
        "tool_search_call"
    );
    let winner = unwrap_blocking(
        run(tool_search_request(
            json!([tool_search_output("call_winner", "winner_tool", "Winner tool")]),
            None,
            true,
            None,
            Some(conversation_id.clone()),
        ))
        .await
        .expect("conversation loaded state"),
    );
    assert_eq!(output_text(&winner), "winner loaded");

    let checkpoint = unwrap_blocking(
        run(tool_search_request(
            "checkpoint winner",
            None,
            true,
            None,
            Some(conversation_id.clone()),
        ))
        .await
        .expect("conversation checkpoint"),
    );
    assert_eq!(output_text(&checkpoint), "winner checkpoint");

    let branch_search = unwrap_blocking(
        run(tool_search_request(
            "find branch",
            Some(tool_search_function_declarations("branch_tool", "Branch tool")),
            true,
            Some(checkpoint.id),
            None,
        ))
        .await
        .expect("response branch search call"),
    );
    let branch = unwrap_blocking(
        run(tool_search_request(
            json!([tool_search_output("call_branch", "branch_tool", "Branch tool")]),
            None,
            true,
            Some(branch_search.id),
            None,
        ))
        .await
        .expect("response branch loaded state"),
    );
    assert_eq!(output_text(&branch), "branch loaded");

    let resumed = unwrap_blocking(
        run(tool_search_request(
            "resume conversation",
            None,
            true,
            None,
            Some(conversation_id),
        ))
        .await
        .expect("conversation continuation"),
    );
    assert_eq!(output_text(&resumed), "conversation resumed");

    let requests = fixture.request_bodies().await;
    let resumed_tools = requests[5]["tools"].as_array().expect("conversation tools");
    assert!(resumed_tools.iter().any(|tool| tool["name"] == "winner_tool"));
    assert!(!resumed_tools.iter().any(|tool| tool["name"] == "branch_tool"));
    assert!(!requests[5].to_string().contains("branch loaded"));
}

/// Case 7 — two turns, streaming, via `conversation_id`.
#[tokio::test]
async fn test_two_turn_streaming_conversation() {
    // Arrange
    let cassette = load_cassette(&format!("{DIR}/conv-two-turn-gpt-4o-streaming.yaml"));
    let all: Vec<_> = cassette.turns.iter().collect();
    let fixture = TestFixture::new(&all).await;
    let ctx = &fixture.exec_ctx;
    let resp = responses_turns(&cassette);
    let (t1, t2) = (resp[0], resp[1]);

    let conv_id = create_conversation(ctx).await;

    // Act
    let p1 = collect_stream(
        ExecuteRequest::new(
            make_request(&t1.request.body.input, true, true, None, Some(conv_id.clone())),
            Arc::clone(ctx),
        )
        .run()
        .await
        .expect("t1"),
    )
    .await;
    let p2 = collect_stream(
        ExecuteRequest::new(
            make_request(&t2.request.body.input, true, true, None, Some(conv_id.clone())),
            Arc::clone(ctx),
        )
        .run()
        .await
        .expect("t2"),
    )
    .await;

    // Assert
    assert!(p1.id.starts_with("resp_"));
    assert_eq!(p1.status, "completed");
    assert_eq!(output_text(&p1), expected_text(t1));
    assert_ne!(p2.id, p1.id);
    assert_eq!(p2.status, "completed");
    assert_eq!(output_text(&p2), expected_text(t2));
    assert_recorded_conversation_history(&fixture, &conv_id, t1, t2).await;
}

/// Case 8 — two independent conversations must not share context.
#[tokio::test]
async fn test_conversation_isolation() {
    // Arrange
    let cassette = load_cassette(&format!("{DIR}/conv-isolation-gpt-4o-nonstreaming.yaml"));
    let all: Vec<_> = cassette.turns.iter().collect();
    let fixture = TestFixture::new(&all).await;
    let ctx = &fixture.exec_ctx;
    let resp = responses_turns(&cassette);
    let (ta1, ta2, ta3, tb1, tb2, tb3) = (resp[0], resp[1], resp[2], resp[3], resp[4], resp[5]);

    // Conv A
    let conv_a = create_conversation(ctx).await;
    let pa1 = unwrap_blocking(
        ExecuteRequest::new(
            make_request(&ta1.request.body.input, true, false, None, Some(conv_a.clone())),
            Arc::clone(ctx),
        )
        .run()
        .await
        .expect("a1"),
    );
    assert_eq!(output_text(&pa1), expected_text(ta1));
    let pa2 = unwrap_blocking(
        ExecuteRequest::new(
            make_request(&ta2.request.body.input, true, false, None, Some(conv_a.clone())),
            Arc::clone(ctx),
        )
        .run()
        .await
        .expect("a2"),
    );
    assert_eq!(output_text(&pa2), expected_text(ta2));
    let pa3 = unwrap_blocking(
        ExecuteRequest::new(
            make_request(&ta3.request.body.input, true, false, None, Some(conv_a.clone())),
            Arc::clone(ctx),
        )
        .run()
        .await
        .expect("a3"),
    );
    assert_eq!(output_text(&pa3), expected_text(ta3));

    // Conv B
    let conv_b = create_conversation(ctx).await;
    let pb1 = unwrap_blocking(
        ExecuteRequest::new(
            make_request(&tb1.request.body.input, true, false, None, Some(conv_b.clone())),
            Arc::clone(ctx),
        )
        .run()
        .await
        .expect("b1"),
    );
    assert_eq!(output_text(&pb1), expected_text(tb1));
    let pb2 = unwrap_blocking(
        ExecuteRequest::new(
            make_request(&tb2.request.body.input, true, false, None, Some(conv_b.clone())),
            Arc::clone(ctx),
        )
        .run()
        .await
        .expect("b2"),
    );
    assert_eq!(output_text(&pb2), expected_text(tb2));
    let pb3 = unwrap_blocking(
        ExecuteRequest::new(
            make_request(&tb3.request.body.input, true, false, None, Some(conv_b.clone())),
            Arc::clone(ctx),
        )
        .run()
        .await
        .expect("b3"),
    );
    assert_eq!(output_text(&pb3), expected_text(tb3));

    // Assert — conversations are isolated
    assert_ne!(conv_a, conv_b, "conversations must not share an id");
}

/// Case 9 — 3-turn chain then branch off turn 1 via `previous_response_id`.
#[tokio::test]
async fn test_branch_off_turn_1() {
    // Arrange
    let cassette = load_cassette(&format!("{DIR}/conv-multi-turn-single-branch-gpt-4o-nonstreaming.yaml"));
    let all: Vec<_> = cassette.turns.iter().collect();
    let fixture = TestFixture::new(&all).await;
    let ctx = &fixture.exec_ctx;
    let resp = responses_turns(&cassette);
    let (t1, t2, t3, t4) = (resp[0], resp[1], resp[2], resp[3]);

    let conv_id = create_conversation(ctx).await;

    // Main chain
    let p1 = unwrap_blocking(
        ExecuteRequest::new(
            make_request(&t1.request.body.input, true, false, None, Some(conv_id.clone())),
            Arc::clone(ctx),
        )
        .run()
        .await
        .expect("t1"),
    );
    assert_eq!(output_text(&p1), expected_text(t1));
    let r1_id = p1.id.clone();

    let p2 = unwrap_blocking(
        ExecuteRequest::new(
            make_request(&t2.request.body.input, true, false, None, Some(conv_id.clone())),
            Arc::clone(ctx),
        )
        .run()
        .await
        .expect("t2"),
    );
    assert_eq!(output_text(&p2), expected_text(t2));

    let p3 = unwrap_blocking(
        ExecuteRequest::new(
            make_request(&t3.request.body.input, true, false, None, Some(conv_id)),
            Arc::clone(ctx),
        )
        .run()
        .await
        .expect("t3"),
    );
    assert_eq!(output_text(&p3), expected_text(t3));

    // Branch off turn 1 — only turn 1 context visible
    let p4 = unwrap_blocking(
        ExecuteRequest::new(
            make_request(&t4.request.body.input, true, false, Some(r1_id), None),
            Arc::clone(ctx),
        )
        .run()
        .await
        .expect("t4"),
    );
    assert_eq!(p4.status, "completed");
    assert_eq!(output_text(&p4), expected_text(t4));
}

/// Case 10 — 5-turn chain with 2 inline branches.
#[tokio::test]
async fn test_multi_branch() {
    // Arrange
    let cassette = load_cassette(&format!("{DIR}/conv-multi-branch-multi-turn-gpt-4o-nonstreaming.yaml"));
    let all: Vec<_> = cassette.turns.iter().collect();
    let fixture = TestFixture::new(&all).await;
    let ctx = &fixture.exec_ctx;
    let resp = responses_turns(&cassette);
    let (t1, t2, t3, t4, t5) = (resp[0], resp[1], resp[2], resp[3], resp[4]);

    let conv_id = create_conversation(ctx).await;

    // Turn 1
    let p1 = unwrap_blocking(
        ExecuteRequest::new(
            make_request(&t1.request.body.input, true, false, None, Some(conv_id.clone())),
            Arc::clone(ctx),
        )
        .run()
        .await
        .expect("t1"),
    );
    assert_eq!(output_text(&p1), expected_text(t1));
    let r1_id = p1.id.clone();

    // Turn 2 (main branch)
    let p2 = unwrap_blocking(
        ExecuteRequest::new(
            make_request(&t2.request.body.input, true, false, None, Some(conv_id.clone())),
            Arc::clone(ctx),
        )
        .run()
        .await
        .expect("t2"),
    );
    assert_eq!(output_text(&p2), expected_text(t2));
    let r2_id = p2.id.clone();

    // Branch 1 — off turn 1
    let p3 = unwrap_blocking(
        ExecuteRequest::new(
            make_request(&t3.request.body.input, true, false, Some(r1_id), None),
            Arc::clone(ctx),
        )
        .run()
        .await
        .expect("t3"),
    );
    assert_eq!(p3.status, "completed");
    assert_eq!(output_text(&p3), expected_text(t3));
    assert!(p3.conversation.is_none());

    let p4 = unwrap_blocking(
        ExecuteRequest::new(
            make_request(&t4.request.body.input, true, false, Some(p3.id.clone()), None),
            Arc::clone(ctx),
        )
        .run()
        .await
        .expect("t4"),
    );
    assert_eq!(p4.status, "completed");
    assert_eq!(output_text(&p4), expected_text(t4));
    assert!(p4.conversation.is_none());

    // Branch 2 — off turn 2
    let p5 = unwrap_blocking(
        ExecuteRequest::new(
            make_request(&t5.request.body.input, true, false, Some(r2_id), None),
            Arc::clone(ctx),
        )
        .run()
        .await
        .expect("t5"),
    );
    assert_eq!(p5.status, "completed");
    assert_eq!(output_text(&p5), expected_text(t5));
    assert!(p5.conversation.is_none());
}

#[tokio::test]
async fn test_store_false_with_conversation_id_hydrates_without_persisting() {
    let cassette = load_cassette(&format!("{DIR}/conv-store-false-followup-gpt-4o-nonstreaming.yaml"));
    let all: Vec<_> = cassette.turns.iter().collect();
    let fixture = TestFixture::new(&all).await;
    let ctx = &fixture.exec_ctx;
    let resp = responses_turns(&cassette);
    let (t1, t2) = (resp[0], resp[1]);

    let conv_id = create_conversation(ctx).await;

    // Turn 1: store=true
    let p1 = unwrap_blocking(
        ExecuteRequest::new(
            make_request(
                &t1.request.body.input,
                t1.request.body.store,
                false,
                None,
                Some(conv_id.clone()),
            ),
            Arc::clone(ctx),
        )
        .run()
        .await
        .expect("t1"),
    );
    assert_eq!(p1.status, "completed");
    assert_eq!(output_text(&p1), expected_text(t1));

    // Turn 2 reads the stored history but must not append to it.
    let store = ConversationStore::new(Arc::clone(&fixture.pool));
    let before = store.rehydrate("default_tenant", &conv_id).await.unwrap().items;
    let p2 = unwrap_blocking(
        ExecuteRequest::new(
            make_request(
                &t2.request.body.input,
                t2.request.body.store,
                false,
                None,
                Some(conv_id.clone()),
            ),
            Arc::clone(ctx),
        )
        .run()
        .await
        .expect("t2"),
    );
    assert_eq!(p2.status, "completed");
    assert_eq!(output_text(&p2), expected_text(t2));
    assert_eq!(store.rehydrate("default_tenant", &conv_id).await.unwrap().items, before);

    // Turn 2 was sent the full history from turn 1 (rehydrated correctly)
    let requests = fixture.request_bodies().await;
    assert_eq!(requests.len(), 2);
    assert_eq!(
        request_input_texts(&requests[1]),
        vec![
            t1.request.body.input.as_str().expect("text cassette input"),
            expected_text(t1).as_str(),
            t2.request.body.input.as_str().expect("text cassette input")
        ]
    );
}

fn weather_tools() -> Value {
    json!([{"type": "function", "name": "get_weather", "parameters": {"type": "object", "properties": {}}}])
}

fn weather_output() -> Value {
    json!({"type": "function_call_output", "call_id": "call_weather", "output": "sunny"})
}

/// Sends `request` with the `get_weather` tool. Returns what the client receives and how many inference requests the
/// turn made.
async fn weather_turn(fixture: &TestFixture, mut request: RequestPayload) -> (Value, usize) {
    request.tools = Some(serde_json::from_value(weather_tools()).expect("function tool"));
    let before = fixture.request_bodies().await.len();
    let outcome = match ExecuteRequest::new(request, Arc::clone(&fixture.exec_ctx)).run().await {
        Err(error) => {
            let status = error.http_status().as_u16();
            let body: Value = serde_json::from_slice(&error.into_response_body()).expect("error body");
            json!({"status": status, "body": body})
        }
        Ok(either::Either::Left(payload)) => json!({"status": 200, "id": payload.id, "output": payload.output}),
        Ok(either::Either::Right(mut events)) => {
            let mut types = Vec::new();
            while let Some(chunk) = futures::StreamExt::next(&mut events).await {
                types.extend(support::streamed_sse_event(&chunk).map(|event| event["type"].clone()));
            }
            json!({"status": 200, "events": types})
        }
    };
    (outcome, fixture.request_bodies().await.len() - before)
}

/// Runs a stored first turn, in the conversation when one is given, in which the model calls `get_weather`. Returns
/// the response's ID and the client's own history after the turn, as the function-calling guide keeps it: the user
/// message, then the output.
async fn awaiting_weather(fixture: &TestFixture, conversation_id: Option<&str>) -> (String, Vec<Value>) {
    let user = json!({"role": "user", "content": "What is the weather?"});
    let request = make_request(
        vec![user.clone()],
        true,
        false,
        None,
        conversation_id.map(str::to_owned),
    );
    let (outcome, _) = weather_turn(fixture, request).await;
    assert_eq!(outcome["output"][0]["id"], "fc_weather", "{outcome}");
    let mut history = vec![user];
    history.extend(outcome["output"].as_array().expect("output array").iter().cloned());
    (outcome["id"].as_str().expect("response id").to_owned(), history)
}

/// A model that calls `get_weather`, then answers with its result.
async fn weather_fixture() -> TestFixture {
    TestFixture::new_with_responses(vec![
        function_call_response("fc_weather", "call_weather", "get_weather", "{}"),
        text_response("sunny"),
    ])
    .await
}

/// `OpenAI`'s refusal of an input that holds the item `fc_weather` twice.
fn duplicate_weather_call() -> Value {
    json!({"status": 400, "body": {"error": {
        "message": "Duplicate item found with id fc_weather. Remove duplicate items from your input and try again.",
        "type": "invalid_request_error",
        "code": null,
        "param": "input"
    }}})
}

/// The function-calling guide's loop (`input_list += response.output`, then the tool output) used with `conversation`
/// resends the function call the conversation already holds. `OpenAI` prepends the conversation's items to the input,
/// so a stored turn holds the call twice and is refused before inference. The conversation stays usable.
#[tokio::test]
async fn stored_conversation_turn_resending_a_stored_item_is_refused_before_inference() {
    for stream in [false, true] {
        let fixture = weather_fixture().await;
        let conversation_id = create_conversation(&fixture.exec_ctx).await;
        let (_, mut input) = awaiting_weather(&fixture, Some(&conversation_id)).await;
        let store_view = ConversationStore::new(Arc::clone(&fixture.pool));
        let stored = store_view
            .rehydrate("default_tenant", &conversation_id)
            .await
            .expect("rehydrate")
            .items;
        input.push(weather_output());

        let request = make_request(input, true, stream, None, Some(conversation_id.clone()));
        let (outcome, inference_requests) = weather_turn(&fixture, request).await;
        assert_eq!(outcome, duplicate_weather_call(), "stream={stream}");
        assert_eq!(inference_requests, 0, "stream={stream}");
        assert_eq!(
            store_view
                .rehydrate("default_tenant", &conversation_id)
                .await
                .expect("rehydrate")
                .items,
            stored,
            "stream={stream}"
        );

        // Sending only the new item, as the conversation-state guide does, completes the turn.
        let request = make_request(vec![weather_output()], true, false, None, Some(conversation_id));
        let (outcome, _) = weather_turn(&fixture, request).await;
        assert_eq!(
            outcome["output"][0]["content"][0]["text"], "sunny",
            "stream={stream}: {outcome}"
        );
    }
}

/// `OpenAI` accepts the same resend with `store: false`: the turn runs, and the conversation is unchanged.
#[tokio::test]
async fn unstored_conversation_turn_resending_a_stored_item_is_accepted() {
    let fixture = weather_fixture().await;
    let conversation_id = create_conversation(&fixture.exec_ctx).await;
    let (_, mut input) = awaiting_weather(&fixture, Some(&conversation_id)).await;
    let store_view = ConversationStore::new(Arc::clone(&fixture.pool));
    let stored = store_view
        .rehydrate("default_tenant", &conversation_id)
        .await
        .expect("rehydrate")
        .items;
    input.push(weather_output());

    let request = make_request(input, false, false, None, Some(conversation_id.clone()));
    let (outcome, inference_requests) = weather_turn(&fixture, request).await;
    assert_eq!(outcome["output"][0]["content"][0]["text"], "sunny", "{outcome}");
    assert_eq!(inference_requests, 1);
    assert_eq!(
        store_view
            .rehydrate("default_tenant", &conversation_id)
            .await
            .expect("rehydrate")
            .items,
        stored
    );
}

/// The same loop with `previous_response_id`: the parent's history holds the call, so a stored turn is refused before
/// inference, as on `OpenAI`, instead of storing the call twice. The response stays continuable.
#[tokio::test]
async fn stored_response_turn_resending_a_stored_item_is_refused_before_inference() {
    let fixture = weather_fixture().await;
    let (response_id, mut input) = awaiting_weather(&fixture, None).await;
    input.push(weather_output());

    let request = make_request(input, true, false, Some(response_id.clone()), None);
    let (outcome, inference_requests) = weather_turn(&fixture, request).await;
    assert_eq!(outcome, duplicate_weather_call());
    assert_eq!(inference_requests, 0);

    let request = make_request(vec![weather_output()], true, false, Some(response_id), None);
    let (outcome, _) = weather_turn(&fixture, request).await;
    assert_eq!(outcome["output"][0]["content"][0]["text"], "sunny", "{outcome}");
}

/// Only the conversation's own items repeat in its input: items stored in another conversation are accepted.
#[tokio::test]
async fn conversation_turn_accepts_items_stored_in_another_conversation() {
    let fixture = weather_fixture().await;
    let first = create_conversation(&fixture.exec_ctx).await;
    let (_, mut input) = awaiting_weather(&fixture, Some(&first)).await;
    input.push(weather_output());
    let other = create_conversation(&fixture.exec_ctx).await;

    let (outcome, inference_requests) =
        weather_turn(&fixture, make_request(input, true, false, None, Some(other))).await;
    assert_eq!(outcome["output"][0]["content"][0]["text"], "sunny", "{outcome}");
    assert_eq!(inference_requests, 1);
}
