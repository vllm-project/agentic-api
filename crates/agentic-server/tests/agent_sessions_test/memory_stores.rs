//! Memory stores and their notes answer as recorded from `OpenAI`. No request reaches a model.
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
    assert_eq!(replay(recording).await, 90);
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
fn calls(items: &Value) -> Vec<(Value, Value, Value, Value)> {
    let items = items["data"].as_array().unwrap();
    let outputs = items.iter().filter(|item| item["type"] == "function_call_output");
    let calls = items.iter().filter(|item| item["type"] == "function_call");
    let calls = calls.zip(outputs).map(|(call, output)| {
        assert_eq!(call["call_id"], output["call_id"]);
        let output = (output["output"].clone(), output["status"].clone());
        (call["name"].clone(), call["arguments"].clone(), output.0, output.1)
    });
    calls.collect()
}

#[tokio::test]
async fn recorded_memory_calls_get_openais_answers() {
    let capture: Value = serde_yaml::from_str(include_str!(
        "../../../agentic-server-core/tests/cassettes/agent_sessions/sessions-memory-tool-openai.yaml"
    ))
    .unwrap();
    // The model repeats the recorded calls, one per round, and then answers.
    let sessions = ["read", "save", "revise"].map(|name| {
        let items = recorded(&capture, &format!("tool-notes/{name}/items"));
        (name, items["response"]["body"].clone())
    });
    let mut responses = Vec::new();
    for (name, items) in &sessions {
        for (index, (function, arguments, ..)) in calls(items).iter().enumerate() {
            let (id, call) = (format!("fc_{name}_{index}"), format!("call_{name}_{index}"));
            let function = function.as_str().unwrap();
            responses.push(named_function_response(&id, &call, function, &arguments.to_string()));
        }
        responses.push(answer("Done.", name));
    }
    let model = MockServer::start_deque(responses).await;
    let (state, _directory) = stored_state(model.url()).await;
    let exec = Arc::clone(&state.exec_ctx);
    let (url, server) = spawn_gateway(state).await;
    let client = client();
    let stores = format!("{url}/v1/agents/memory_stores");
    let store = recorded(&capture, "tool-notes/create-store");
    let theirs = store["response"]["body"]["id"].as_str().unwrap();
    let store = read_json(client.post(&stores).json(&store["request"]["body"])).await;
    let ours = store["id"].as_str().unwrap();
    let notes = format!("{stores}/{ours}/notes");
    let note = recorded(&capture, "tool-notes/create-note");
    read_json(client.post(&notes).json(&note["request"]["body"])).await;

    for (name, items) in &sessions {
        let create = recorded(&capture, &format!("tool-notes/{name}/create"));
        let mut body = create["request"]["body"].clone();
        body["stream"] = json!(false);
        body["stream_options"].take();
        body["agent"]["tools"][0]["store_id"] = json!(ours);
        let session = read_json(client.post(format!("{url}{PATH}")).json(&body)).await;
        let expected = recorded(&capture, &format!("tool-notes/{name}/session"));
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
    }
    let listed = recorded(&capture, "tool-notes/revised/notes")["response"]["body"].clone();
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
    assert_eq!(requests.len(), 9);
    assert_eq!(
        requests[0]["instructions"],
        "Answer briefly.\n\nRead the user's saved seat preference. Leave the notes unchanged."
    );
    assert_eq!(requests[2]["instructions"], "Answer briefly.");
    for request in &requests {
        let tools = request["tools"].as_array().unwrap().iter();
        let names: Vec<_> = tools.map(|tool| tool["name"].as_str().unwrap()).collect();
        assert_eq!(
            names,
            ["notes.search", "notes.list", "notes.read_file", "notes.write_file"]
        );
        assert!(!request.to_string().contains("memstore_"));
    }
    exec.agent_sessions.shutdown().await;
    server.abort();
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
