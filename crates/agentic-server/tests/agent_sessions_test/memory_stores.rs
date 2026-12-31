//! Recorded memory API and tool contracts run through the gateway with scripted inference.
use reqwest::Client;

use super::support::replay::{IdPairs, compare_value, remap_ids};
use super::*;

/// `OpenAI`'s list had not caught up with two stores created a second earlier, so this page ended it. The gateway lists
/// a store at once, and so did `OpenAI` when the list was walked again.
const LAGGING_PAGE: &str = "store-pages/one-by-one-2";

fn step(turn: &Value) -> &str {
    turn["request"]["headers"]["x-run-id"].as_str().unwrap()
}

/// Sends the recorded requests to the gateway and compares each answer. A new store takes the ID that `OpenAI` gave
/// it, so the IDs of its notes, which derive from it, and the order of a list have to be `OpenAI`'s too.
async fn replay(recording: &str) -> usize {
    let (state, directory) = stored_state("http://127.0.0.1:9").await;
    let (url, server) = spawn_gateway(state).await;
    let db = format!("sqlite://{}", directory.path().join("sessions.db").display());
    let pool = create_pool_with_schema(Some(&db)).await.unwrap();
    let client = client();
    let capture: Value = serde_yaml::from_str(recording).unwrap();
    let mut ids = IdPairs::default();
    // The gateway asks for no beta header.
    let turns = capture["turns"].as_array().unwrap().iter();
    let mut turns: Vec<_> = turns.filter(|turn| !step(turn).ends_with("/no-beta-header")).collect();
    // Two writers raced here, and the one recorded second won. One after the other, the winner has to come first.
    if let Some(index) = turns.iter().position(|turn| step(turn) == "note-conflicts/update-one") {
        turns.swap(index, index + 1);
    }
    for turn in &turns {
        let (step, request) = (step(turn), &turn["request"]);
        let method = request["method"].as_str().unwrap().parse().unwrap();
        let path = request["path"].as_str().unwrap();
        let mut builder = client.request(method, format!("{url}{path}"));
        builder = builder.query(&remap_ids(&request["query_params"], &ids));
        if request["method"] == "POST" {
            builder = builder.json(&request["body"]);
        }
        if let Some(key) = request["headers"]["idempotency-key"].as_str() {
            builder = builder.header("idempotency-key", key);
        }
        let response = builder.send().await.unwrap();
        let status = response.status().as_u16();
        let text = response.text().await.unwrap();
        assert_eq!(turn["response"]["status_code"], status, "{step}: {text}");
        let mut body = serde_json::from_str(&text).unwrap_or(Value::String(text));
        let mut expected = turn["response"]["body"].clone();
        if status == 200 && request["method"] == "POST" && path.ends_with("_stores") {
            let id = expected["id"].as_str().unwrap();
            let renamed = sqlx::query("UPDATE agent_sessions SET id = $1 WHERE id = $2");
            let renamed = renamed.bind(id).bind(body["id"].as_str().unwrap());
            renamed.execute(pool.as_ref()).await.unwrap();
            body["id"] = json!(id);
        }
        if step == LAGGING_PAGE {
            assert_eq!(body["has_more"].take(), true, "{step}");
            assert!(body["next"].take().is_string(), "{step}");
            expected["has_more"].take();
        } else if let (Some(theirs), Some(ours)) = (expected["next"].as_str(), body["next"].as_str()) {
            ids.compare(theirs, ours, step);
            body["next"] = json!(theirs);
        }
        compare_value(&expected, &body, step, &mut ids, false);
    }
    for (theirs, ours) in ids.forward.iter().filter(|(theirs, _)| theirs.starts_with("note_")) {
        assert_eq!(theirs, ours);
    }
    server.abort();
    turns.len()
}

#[tokio::test]
async fn recorded_store_requests_get_openais_answers() {
    let recording =
        include_str!("../../../agentic-server-core/tests/cassettes/agent_sessions/sessions-memory-stores-openai.yaml");
    assert_eq!(replay(recording).await, 43);
}

#[tokio::test]
async fn recorded_note_requests_get_openais_answers() {
    let recording =
        include_str!("../../../agentic-server-core/tests/cassettes/agent_sessions/sessions-memory-notes-openai.yaml");
    assert_eq!(replay(recording).await, 109);
}

#[tokio::test]
async fn memory_declaration_errors_match_openai_before_inference() {
    let mut capture: Value = serde_yaml::from_str(include_str!(
        "../../../agentic-server-core/tests/cassettes/agent_sessions/sessions-memory-tool-openai.yaml"
    ))
    .unwrap();
    capture["turns"]
        .as_array_mut()
        .unwrap()
        .retain(|turn| turn["scenario"] == "tool-api-boundary");
    assert_eq!(replay(&capture.to_string()).await, 7);
}

/// The recorded turn of `step`, without the declaration the gateway does not support.
fn recorded(capture: &Value, name: &str) -> Value {
    let turns = capture["turns"].as_array().unwrap();
    let mut turn = turns.iter().find(|turn| step(turn) == name).unwrap().clone();
    if let Some(agent) = turn.pointer_mut("/request/body/agent") {
        drop_unsupported_tool(agent);
    }
    turn
}

/// The calls of a session with their answers, in order.
pub(super) fn calls(items: &Value) -> Vec<(Value, Value, Value, Value, Value)> {
    let items = items["data"].as_array().unwrap();
    let outputs: Vec<_> = items
        .iter()
        .filter(|item| item["type"] == "function_call_output")
        .collect();
    let calls: Vec<_> = items.iter().filter(|item| item["type"] == "function_call").collect();
    assert_eq!(calls.len(), outputs.len(), "Every hosted call must have an output");
    let calls = calls.into_iter().map(|call| {
        let output = outputs
            .iter()
            .find(|output| call["call_id"] == output["call_id"])
            .unwrap();
        assert_eq!(call["turn_id"], output["turn_id"]);
        assert_eq!(call["status"], output["status"]);
        (
            call["name"].clone(),
            call["arguments"].clone(),
            output["output"].clone(),
            output["status"].clone(),
            output["error"].clone(),
        )
    });
    calls.collect()
}

async fn replay_memory_calls(scenario: &str, names: &[&str]) -> Vec<Value> {
    let capture: Value = serde_yaml::from_str(include_str!(
        "../../../agentic-server-core/tests/cassettes/agent_sessions/sessions-memory-tool-openai.yaml"
    ))
    .unwrap();
    // The model repeats the recorded calls, one per round, and then answers.
    let sessions: Vec<_> = names
        .iter()
        .map(|name| {
            let prefix = format!("{scenario}/{name}").trim_end_matches('/').to_owned();
            let items = recorded(&capture, &format!("{prefix}/items"));
            (prefix, items["response"]["body"].clone())
        })
        .collect();
    let mut responses = Vec::new();
    for (session, (_, items)) in sessions.iter().enumerate() {
        for (index, (function, arguments, ..)) in calls(items).iter().enumerate() {
            let (id, call) = (format!("fc_{session}_{index}"), format!("call_{session}_{index}"));
            let function = function.as_str().unwrap();
            responses.push(named_function_response(&id, &call, function, &arguments.to_string()));
        }
        responses.push(answer("Done.", &session.to_string()));
    }
    let rounds = responses.len();
    let model = MockServer::start_deque(responses).await;
    let (state, directory) = stored_state(model.url()).await;
    let db = format!("sqlite://{}", directory.path().join("sessions.db").display());
    let pool = create_pool_with_schema(Some(&db)).await.unwrap();
    let exec = Arc::clone(&state.exec_ctx);
    let (url, server) = spawn_gateway(state).await;
    let client = client();
    let stores = format!("{url}/v1/agents/memory_stores");
    let store = recorded(&capture, &format!("{scenario}/create-store"));
    let theirs = store["response"]["body"]["id"].as_str().unwrap();
    let store = read_json(client.post(&stores).json(&store["request"]["body"])).await;
    let ours = store["id"].as_str().unwrap();
    let notes = format!("{stores}/{ours}/notes");
    seed_notes(&capture, scenario, &client, &notes, &pool).await;

    for (name, items) in &sessions {
        let create = recorded(&capture, &format!("{name}/create"));
        let mut body = create["request"]["body"].clone();
        body["agent"]["tools"][0]["store_id"] = json!(ours);
        let response = client.post(format!("{url}{PATH}")).json(&body).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
        assert!(
            response.headers()["content-type"]
                .to_str()
                .unwrap()
                .starts_with("text/event-stream")
        );
        let events = support::named_sse_events(response.text().await.unwrap().lines());
        let session = &events
            .iter()
            .find(|event| event["type"] == "agent.session.created")
            .unwrap()["session"];
        let expected = recorded(&capture, &format!("{name}/session"));
        let expected = &expected["response"]["body"]["agent"]["tools"][0];
        let expected = expected.to_string().replace(theirs, ours);
        assert_eq!(
            session["agent"]["tools"][0],
            serde_json::from_str::<Value>(&expected).unwrap()
        );
        let path = format!("{url}{PATH}/{}", session["id"].as_str().unwrap());
        wait_idle(&client, &path).await;
        let actual = read_json(client.get(format!("{path}/items?order=asc"))).await;
        assert_eq!(calls(&actual), calls(items), "{name}");
        let expected = support::named_sse_events(
            create["response"]["sse"]
                .as_array()
                .unwrap()
                .iter()
                .flat_map(|line| line.as_str().unwrap().lines()),
        );
        assert_memory_stream(&expected, &events, items, &actual);
    }
    let step = if scenario == "tool-notes" { "revised" } else { "after" };
    let listed = recorded(&capture, &format!("{scenario}/{step}/notes"))["response"]["body"].clone();
    let revisions = |list: &Value| {
        let notes = list["data"].as_array().unwrap().iter();
        let mut notes: Vec<_> = notes
            .map(|note| (note["path"].to_string(), note["revision"].clone()))
            .collect();
        notes.sort_by(|a, b| a.0.cmp(&b.0));
        notes
    };
    assert_eq!(revisions(&read_json(client.get(&notes)).await), revisions(&listed));

    let requests = model.request_bodies().await;
    assert_eq!(requests.len(), rounds);
    assert_memory_upstream(&requests);
    exec.agent_sessions.shutdown().await;
    server.abort();
    requests
}

pub(super) async fn seed_notes(capture: &Value, scenario: &str, client: &Client, notes: &str, pool: &DbPool) {
    for note in capture["turns"].as_array().unwrap().iter().filter(|turn| {
        turn["scenario"] == scenario
            && turn["request"]["method"] == "POST"
            && turn["request"]["path"].as_str().unwrap().ends_with("/notes")
    }) {
        let created = read_json(client.post(notes).json(&note["request"]["body"])).await;
        // Preserve the recorded age of seeded notes. Scripted rounds otherwise collapse distinct writes into
        // one clock second, changing recent-first search order even though the recorded writes were separate.
        sqlx::query("UPDATE items SET metadata = $1 WHERE id = $2")
            .bind(json!({"updated_at": note["response"]["body"]["updated_at"]}).to_string())
            .bind(created["id"].as_str().unwrap())
            .execute(pool)
            .await
            .unwrap();
    }
}

fn assert_memory_upstream(requests: &[Value]) {
    for request in requests {
        let tools = request["tools"].as_array().unwrap().iter();
        let names: Vec<_> = tools.map(|tool| tool["name"].as_str().unwrap()).collect();
        assert_eq!(
            names,
            [
                "notes.search",
                "notes.list",
                "notes.read_file",
                "notes.write_file",
                "notes.append_to_file"
            ]
        );
        assert!(!request.to_string().contains("memstore_"));
    }
}

fn assert_memory_stream(expected: &[Value], actual: &[Value], expected_items: &Value, actual_items: &Value) {
    assert_eq!(actual.last().unwrap()["type"], "agent.session.idle");
    assert_eq!(
        actual
            .iter()
            .filter(|event| event["type"] == "agent.session.turn.completed")
            .count(),
        1
    );
    assert!(
        !actual
            .iter()
            .any(|event| event["type"] == "agent.session.requires_action")
    );
    let profile = |events: &[Value], call: &Value| {
        let mut index = None;
        events
            .iter()
            .filter(|event| event["item"]["call_id"] == call["call_id"])
            .map(|event| {
                assert_eq!(event["turn_id"], event["item"]["turn_id"]);
                if let Some(previous) = index.replace(event["output_index"].clone()) {
                    assert_eq!(previous, event["output_index"], "An item's output index changed");
                }
                json!({"type":event["type"],"item_type":event["item"]["type"],"name":event["item"]["name"],
                "arguments":event["item"]["arguments"],"status":event["item"]["status"],
                "output":event["item"]["output"],"error":event["item"]["error"],
                "has_index":event["output_index"].is_number()})
            })
            .collect::<Vec<_>>()
    };
    let expected_calls = expected_items["data"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["type"] == "function_call");
    let actual_calls = actual_items["data"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["type"] == "function_call");
    for (expected_call, actual_call) in expected_calls.zip(actual_calls) {
        let expected = profile(expected, expected_call);
        assert!(
            !expected.is_empty(),
            "The reference must contain a streamed call lifecycle"
        );
        assert_eq!(expected, profile(actual, actual_call));
    }
}

#[tokio::test]
async fn recorded_memory_calls_get_openais_answers_and_stream_lifecycles() {
    let requests = replay_memory_calls("tool-notes", &["read", "save", "revise"]).await;
    assert_eq!(
        requests[0]["instructions"],
        "Answer briefly.\n\nRead the user's saved seat preference. Leave the notes unchanged."
    );
    assert!(requests.iter().any(|request| {
        request["instructions"]
            .as_str()
            .unwrap()
            .contains("Consult relevant saved notes")
    }));
}

#[tokio::test]
async fn recorded_memory_read_options_match_openai() {
    replay_memory_calls("tool-read-options", &[""]).await;
}

#[tokio::test]
async fn recorded_memory_failures_match_openai() {
    replay_memory_calls("tool-errors", &["missing", "invalid-path", "past-end"]).await;
}

#[tokio::test]
async fn recorded_memory_line_ranges_match_openai() {
    replay_memory_calls(
        "tool-line-ranges",
        &[
            "end-beyond",
            "reversed",
            "zero",
            "last-line",
            "before-start",
            "past-end-default",
            "empty",
            "empty-explicit",
            "empty-start",
            "empty-stop",
        ],
    )
    .await;
}

#[tokio::test]
async fn recorded_memory_append_matches_openai() {
    replay_memory_calls(
        "tool-append",
        &["existing", "no-newline", "new", "empty", "invalid-path"],
    )
    .await;
}

#[tokio::test]
async fn memory_attachment_matches_openai_and_keeps_its_store() {
    let model = MockServer::start_deque(vec![answer("OK", "first"), answer("OK", "second")]).await;
    let (state, _directory) = stored_state(model.url()).await;
    let exec = Arc::clone(&state.exec_ctx);
    let (url, server) = spawn_gateway(state).await;
    let client = client();
    let capture: Value = serde_yaml::from_str(include_str!(
        "../../../agentic-server-core/tests/cassettes/agent_sessions/sessions-memory-tool-openai.yaml"
    ))
    .unwrap();
    let history = read_json(client.post(format!("{url}/v1/agents/history_stores")).json(&json!({}))).await;
    for name in ["two-stores", "unknown-store", "history-store"] {
        let turn = recorded(&capture, &format!("tool-stores/{name}/create"));
        let mut body = turn["request"]["body"].clone();
        if name == "history-store" {
            body["agent"]["tools"][0]["store_id"] = history["id"].clone();
        }
        let refused = client.post(format!("{url}{PATH}")).json(&body).send().await.unwrap();
        assert_eq!(refused.status(), StatusCode::BAD_REQUEST, "{name}");
        assert_eq!(
            refused.json::<Value>().await.unwrap(),
            turn["response"]["body"],
            "{name}"
        );
    }
    let body = json!({"agent":{"model":"test-model","tools":[{"type":"memory"},
        {"type":"function","name":"notes.list","description":"Mine.","parameters":{"type":"object"}}]},"input":"Hello."});
    let refused = client.post(format!("{url}{PATH}")).json(&body).send().await.unwrap();
    assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
    let stores = format!("{url}/v1/agents/memory_stores");
    assert_eq!(read_json(client.get(&stores)).await["data"], json!([]));

    let body = json!({"agent":{"model":"test-model","tools":[{"type":"memory"}]},"input":"Hello."});
    let session = read_json(client.post(format!("{url}{PATH}")).json(&body)).await;
    let path = format!("{url}{PATH}/{}", session["id"].as_str().unwrap());
    let tool = &session["agent"]["tools"][0];
    let store = read_json(client.get(format!("{stores}/{}", tool["store_id"].as_str().unwrap()))).await;
    assert_eq!((&store["name"], &store["metadata"]), (&Value::Null, &Value::Null));
    wait_idle(&client, &path).await;
    // A declaration without a store keeps the one in use, and a returned declaration can be sent back.
    for sent in [json!({"type":"memory","instructions":"Read only."}), tool.clone()] {
        let update = json!({"agent":{"tools":[sent]}});
        let updated = read_json(client.post(&path).json(&update)).await;
        assert_eq!(updated["agent"]["tools"][0]["store_id"], tool["store_id"]);
    }
    assert_eq!(read_json(client.get(&stores)).await["data"], json!([store]));
    exec.agent_sessions.shutdown().await;
    server.abort();
}
