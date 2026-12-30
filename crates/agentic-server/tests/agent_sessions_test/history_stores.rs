//! History must survive both a new model round and a new gateway process.
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};

use super::*;

const STORES: &str = "/v1/agents/history_stores";

#[tokio::test]
async fn history_declaration_api_boundaries_match_openai_before_inference() {
    let model = MockServer::start_deque(Vec::new()).await;
    let (state, _directory) = stored_state(model.url()).await;
    let exec = Arc::clone(&state.exec_ctx);
    let (url, server) = spawn_gateway(state).await;
    let client = client();
    let capture: Value = serde_yaml::from_str(include_str!(
        "../../../agentic-server-core/tests/cassettes/agent_sessions/sessions-history-stores-openai.yaml"
    ))
    .unwrap();
    let mut count = 0;
    for turn in capture["turns"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|turn| turn["scenario"] == "history-api-boundary")
    {
        let path = turn["request"]["path"].as_str().unwrap();
        let response = client
            .post(format!("{url}{path}"))
            .json(&turn["request"]["body"])
            .send()
            .await
            .unwrap();
        assert_eq!(
            u64::from(response.status().as_u16()),
            turn["response"]["status_code"].as_u64().unwrap(),
            "{path}"
        );
        assert_eq!(
            response.json::<Value>().await.unwrap(),
            turn["response"]["body"],
            "{path}"
        );
        count += 1;
    }
    assert_eq!(count, 7);
    assert!(model.request_bodies().await.is_empty());
    exec.agent_sessions.shutdown().await;
    server.abort();
}

#[tokio::test]
async fn failed_sessions_reject_events_after_settings_changes_without_queuing_input() {
    let model = MockServer::start_deque(Vec::new()).await;
    let (state, directory) = stored_state(model.url()).await;
    let exec = Arc::clone(&state.exec_ctx);
    let (url, server) = spawn_gateway(state).await;
    let client = client();
    let session = read_json(client.post(format!("{url}{PATH}")).json(&json!({
        "agent":{"model":"test-model","tools":[{"type":"history"},{"type":"mcp",
            "server_label":"missing","required":true,
            "transport":{"type":"http","server_url":format!("{}/missing-mcp", model.url())}}]},
        "input":"Check history."
    })))
    .await;
    let id = session["id"].as_str().unwrap();
    let path = format!("{url}{PATH}/{id}");
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if read_json(client.get(&path)).await["status"] == "failed" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let capture: Value = serde_yaml::from_str(include_str!(
        "../../../agentic-server-core/tests/cassettes/agent_sessions/sessions-history-stores-openai.yaml"
    ))
    .unwrap();
    for step in [
        "history-mcp-error-failed-followup",
        "history-mcp-error-failed-followup-after-update",
    ] {
        let expected = capture["turns"]
            .as_array()
            .unwrap()
            .iter()
            .find(|turn| turn["request"]["headers"]["x-run-id"] == step)
            .unwrap();
        let rejected = client
            .post(format!("{path}/events"))
            .json(&expected["request"]["body"])
            .send()
            .await
            .unwrap();
        assert_eq!(rejected.status(), StatusCode::CONFLICT);
        assert_eq!(rejected.json::<Value>().await.unwrap(), expected["response"]["body"]);
        let updated = read_json(client.post(&path).json(&json!({"agent":{"tools":[]}}))).await;
        assert_eq!(updated["status"], "failed");
    }
    assert!(
        read_json(client.get(format!("{path}/items"))).await["data"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        read_json(client.get(format!("{path}/turns"))).await["data"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let db = format!("sqlite://{}", directory.path().join("sessions.db").display());
    let pool = create_pool_with_schema(Some(&db)).await.unwrap();
    let queued: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM items WHERE session_id = $1 AND session_input_state IS NOT NULL")
            .bind(id)
            .fetch_one(pool.as_ref())
            .await
            .unwrap();
    assert_eq!(queued, 0);
    assert!(model.request_bodies().await.is_empty());
    exec.agent_sessions.shutdown().await;
    server.abort();
}

#[tokio::test]
async fn history_store_http_contract() {
    let (model, upstream) = common::spawn_mock_llm().await;
    let (state, _directory) = stored_state(&model).await;
    let (url, server) = spawn_gateway(state).await;
    let client = client();
    let stores = format!("{url}{STORES}");
    let store = read_json(
        client
            .post(&stores)
            .json(&json!({"name":"Trips","metadata":{"old":"value"}})),
    )
    .await;
    let id = store["id"].as_str().unwrap();
    assert!(id.starts_with("histstore_"));
    let path = format!("{stores}/{id}");
    let capture: Value = serde_yaml::from_str(include_str!(
        "../../../agentic-server-core/tests/cassettes/agent_sessions/sessions-history-stores-openai.yaml"
    ))
    .unwrap();
    for turn in capture["turns"].as_array().unwrap().iter().filter(|turn| {
        let step = turn["request"]["headers"]["x-run-id"].as_str().unwrap_or_default();
        turn["scenario"] == "history-validation"
            && turn["response"]["status_code"] == 400
            && (step.starts_with("validation-create-") || step.starts_with("validation-update-"))
    }) {
        let step = turn["request"]["headers"]["x-run-id"].as_str().unwrap();
        let target = if step.starts_with("validation-create-") {
            &stores
        } else {
            &path
        };
        let response = client.post(target).json(&turn["request"]["body"]).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{step}");
        assert_eq!(
            response.json::<Value>().await.unwrap(),
            turn["response"]["body"],
            "{step}"
        );
    }
    let updated = read_json(client.post(&path).json(&json!({"metadata":{"region":"EU"}}))).await;
    assert_eq!(updated["name"], "Trips");
    assert_eq!(updated["metadata"], json!({"region":"EU"}));
    let renamed = read_json(client.post(&path).json(&json!({"name":"Flights"}))).await;
    assert_eq!(renamed["metadata"], updated["metadata"]);
    assert_eq!(renamed["name"], "Flights");
    assert_eq!(read_json(client.get(&path)).await, renamed);
    let empty = read_json(client.post(&stores).json(&json!({}))).await;
    let first = read_json(client.get(format!("{stores}?limit=1"))).await;
    assert_eq!(first["object"], "page");
    assert_eq!(first["has_more"], true);
    assert_eq!(first["data"].as_array().unwrap().len(), 1);
    let cursor = first["next"].as_str().unwrap();
    let next = read_json(client.get(format!("{stores}?limit=1&page={cursor}"))).await;
    assert_ne!(first["data"][0]["id"], next["data"][0]["id"]);
    assert_eq!(next["has_more"], false);
    assert!(next["next"].is_null());
    for request in [
        client.get(format!("{stores}?limit=0")),
        client.get(format!("{stores}?limit=101")),
        client.get(format!("{path}/sessions?page={cursor}")),
        client.post(&path).json(&json!({"metadata":{"x":1}})),
        client.post(&path).json(&json!({"unknown":true})),
        // A misspelled store_id must not silently create a new store.
        client.post(format!("{url}{PATH}")).json(&json!({
            "agent":{"model":"test-model","tools":[{"type":"history","store_ids":[id]}]},
            "input":"Find my booking."
        })),
    ] {
        assert_eq!(request.send().await.unwrap().status(), StatusCode::BAD_REQUEST);
    }
    assert_eq!(
        client
            .get(format!("{stores}?after=wrong"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    assert_eq!(read_json(client.delete(&path)).await, json!({"id":id,"deleted":true}));
    assert_eq!(client.get(&path).send().await.unwrap().status(), StatusCode::NOT_FOUND);
    assert_eq!(read_json(client.get(&stores)).await["data"], json!([empty]));
    server.abort();
    upstream.abort();
}

#[test]
fn history_requires_admission_before_becoming_a_model_tool() {
    let mut body = json!({"agent":{"model":"test-model","tools":[
        {"type":"history","store_id":"histstore_private"},
        {"type":"function","name":"get_weather","description":"Get weather.","parameters":{"type":"object"}},
        {"type":"web_search"},
        {"type":"mcp","server_label":"docs","transport":{"type":"http","server_url":"https://example.org/mcp"}}
    ]},"input":"Find my booking."});
    let session: AgentsRequestPayload = serde_json::from_value(body.clone()).unwrap();
    let request = RequestPayload::try_from(session).unwrap();
    let tools = serde_json::to_value(&request.tools).unwrap();
    let tools = tools.as_array().unwrap();
    assert_eq!(tools.len(), 3);
    assert_eq!(tools[0]["name"], "get_weather");
    assert!(request.history_access.is_none());
    for kind in ["web_search_preview", "mcp"] {
        assert!(tools.iter().any(|tool| tool["type"] == kind));
    }
    assert!(!serde_json::to_string(&request).unwrap().contains("histstore_private"));
    body["agent"]["tools"][1]["name"] = json!("history.read");
    let duplicate: AgentsRequestPayload = serde_json::from_value(body).unwrap();
    assert!(duplicate.validate().is_err());
}

#[tokio::test]
async fn history_web_and_mcp_finish_in_the_turn_while_only_the_client_function_waits() {
    let mcp = common::spawn_forecast_mcp().await;
    let (search, search_task) = support::search_server(support::Search::Answers).await;
    let model = MockServer::start_deque(vec![
        named_function_response("fc_list", "call_list", "history.search", r#"{"query":"history"}"#),
        named_function_response("fc_search", "call_search", "web_search", r#"{"query":"Paris"}"#),
        named_function_response("fc_mcp", "call_mcp", "mcp__stub__forecast", r#"{"city":"Paris"}"#),
        function_response(),
        answer("Sunny", "weather"),
    ])
    .await;
    let directory = tempfile::tempdir().unwrap();
    let mut config = test_config(model.url());
    config.db_url = Some(format!("sqlite://{}", directory.path().join("sessions.db").display()));
    config.tools.web_search = agentic_core::config::WebSearchProviderConfig::new(Some("test".into()), Some(search));
    let mut state = test_state(&config).await;
    state.exec_ctx = Arc::new(ExecutionContext::from_config(&config).await.unwrap());
    let exec = Arc::clone(&state.exec_ctx);
    let (url, server) = spawn_gateway(state).await;
    let client = client();
    let session = read_json(client.post(format!("{url}{PATH}")).json(&json!({
        "agent": {"model": "test-model", "tools": [
            {"type": "history"},
            {"type": "web_search"},
            {"type": "mcp", "server_label":"stub", "transport":{"type":"http","server_url":mcp}},
            {"type": "function", "name": "get_weather", "description": "Get the weather.",
             "parameters": {"type": "object", "properties": {"city": {"type": "string"}}}}
        ]},
        "input": "Check my history and the weather in Paris."
    })))
    .await;
    let id = session["id"].as_str().unwrap();
    let path = format!("{url}{PATH}/{id}");
    let waiting = wait_action(&client, &path).await;
    let actions = waiting["required_actions"].as_array().unwrap();
    assert_eq!(actions.len(), 1, "{waiting}");
    let action = &actions[0];
    assert_eq!(action["name"], "get_weather");
    let response = client
        .post(format!("{path}/events"))
        .json(&json!({"events": [{
            "type": "agent.session.input.tool_result", "turn_id": action["turn_id"],
            "call_id": action["call_id"], "success": true, "output": "Sunny"
        }]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    wait_idle(&client, &path).await;
    let items = read_json(client.get(format!("{path}/items?order=asc"))).await;
    let data = items["data"].as_array().unwrap();
    assert_eq!(data.len(), 8, "{items}");
    assert_eq!(data[3]["type"], "web_search_call");
    assert_eq!(data[3]["status"], "completed");
    assert_eq!(data[4]["type"], "mcp_call");
    assert_eq!(data[4]["status"], "completed");
    assert!(data[4]["output"].to_string().contains("forecast result"));
    for (i, name) in [(1, "history.search"), (5, "get_weather")] {
        assert_eq!(data[i]["name"], name);
        assert_eq!(data[i + 1]["type"], "function_call_output");
        assert_eq!(data[i + 1]["call_id"], data[i]["call_id"]);
    }
    assert!(data.iter().all(|item| item["turn_id"] == action["turn_id"]));
    assert_stored_session_items(directory.path(), id, data).await;
    let requests = model.request_bodies().await;
    assert_eq!(requests.len(), 5);
    for request in &requests {
        let tools = request["tools"].as_array().unwrap();
        for name in [
            "history.search",
            "history.list",
            "history.read",
            "web_search",
            "mcp__stub__forecast",
            "get_weather",
        ] {
            assert_eq!(
                tools
                    .iter()
                    .filter(|tool| tool["type"] == "function" && tool["name"] == name)
                    .count(),
                1
            );
        }
        assert!(request.get("history_access").is_none());
        assert!(!request["tools"].to_string().contains("histstore_"));
        assert!(tools.iter().all(|tool| tool["type"] == "function"));
    }
    assert!(requests[2]["input"].to_string().contains("private search result"));
    exec.agent_sessions.shutdown().await;
    server.abort();
    search_task.abort();
}

#[tokio::test]
async fn hosted_history_stream_and_continuation_keep_original_public_ids() {
    for multi_agent in [false, true] {
        hosted_history_stream_contract(multi_agent).await;
    }
}

async fn hosted_history_stream_contract(multi_agent: bool) {
    let model = MockServer::start_deque(vec![answer("OK", "recorded")]).await;
    let (state, directory) = stored_state(model.url()).await;
    let exec = Arc::clone(&state.exec_ctx);
    let (url, server) = spawn_gateway(state).await;
    let client = client();
    let source = read_json(client.post(format!("{url}{PATH}")).json(&json!({
        "agent":{"model":"test-model","tools":[{"type":"history"}]},
        "input":"My reservation is ZX721."
    })))
    .await;
    let store = source["agent"]["tools"][0]["store_id"].as_str().unwrap();
    assert!(store.starts_with("histstore_"));
    let source_id = source["id"].as_str().unwrap();
    let path = format!("{url}{PATH}/{source_id}");
    wait_idle(&client, &path).await;
    let before = read_json(client.get(format!("{path}/items?order=asc"))).await;
    let reference =
        json!({"session_id":source_id,"turn_id":before["data"][0]["turn_id"],"item_id":before["data"][0]["id"]});
    exec.agent_sessions.shutdown().await;
    server.abort();

    let reader_model = MockServer::start_deque(vec![
        named_function_response(
            "fc_find",
            "call_find",
            "history.search",
            &json!({"query":"ZX721","session_id":source_id}).to_string(),
        ),
        named_function_response(
            "fc_read",
            "call_read",
            "history.read",
            &json!({"ref":reference}).to_string(),
        ),
        answer("ZX721", "found"),
        answer("ZX721", "confirmed"),
    ])
    .await;
    let mut config = test_config(reader_model.url());
    config.db_url = Some(format!("sqlite://{}", directory.path().join("sessions.db").display()));
    let mut state = test_state(&config).await;
    state.exec_ctx = Arc::new(ExecutionContext::from_config(&config).await.unwrap());
    let exec = Arc::clone(&state.exec_ctx);
    let (url, server) = spawn_gateway(state).await;
    let stream = client
        .post(format!("{url}{PATH}"))
        .json(&json!({
            "agent":{"model":"test-model","tools":[{"type":"history","store_id":store}],
                "multi_agent":{"enabled":multi_agent}},
            "input":"Find my reservation.","stream":true
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .text()
        .await
        .unwrap();
    let events = support::named_sse_events(stream.lines());
    let reader = events
        .iter()
        .find(|event| event["type"] == "agent.session.created")
        .unwrap()["session"]["id"]
        .as_str()
        .unwrap();
    let path = format!("{url}{PATH}/{reader}");
    wait_idle(&client, &path).await;
    let items = read_json(client.get(format!("{path}/items?order=asc"))).await;
    assert_streamed_history(&items, &events, &reference, &before["data"][0]);
    client
        .post(format!("{path}/events"))
        .json(&input("Repeat it."))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    wait_idle(&client, &path).await;
    let requests = reader_model.request_bodies().await;
    assert_eq!(requests.len(), 4);
    assert_eq!(
        requests[3]["input"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|i| i["type"] == "function_call_output")
            .count(),
        2
    );
    assert!(
        requests[3]["input"]
            .to_string()
            .contains(reference["item_id"].as_str().unwrap())
    );
    assert_session_storage(directory.path(), reader, 8).await;
    assert_history_retention(&client, &url, store, source_id, reader, &before).await;
    exec.agent_sessions.shutdown().await;
    server.abort();
}

fn assert_streamed_history(items: &Value, events: &[Value], reference: &Value, original: &Value) {
    assert!(
        !events
            .iter()
            .any(|event| event["type"] == "agent.session.requires_action")
    );
    let data = items["data"].as_array().unwrap();
    assert_eq!(data.len(), 6, "{items}");
    for (index, name) in [(1, "history.search"), (3, "history.read")] {
        let call = &data[index];
        let output = &data[index + 1];
        assert_eq!(call["name"], name);
        assert_eq!(call["type"], "function_call");
        assert_eq!(output["type"], "function_call_output");
        assert_eq!(call["call_id"], output["call_id"]);
        assert!(events.iter().any(|event| event["item"] == *call));
        assert!(
            !events.iter().any(|event| event["item"] == *output),
            "hosted history results are retrieved, not emitted as SSE items"
        );
        let result: Value = serde_json::from_str(output["output"][0]["text"].as_str().unwrap()).unwrap();
        if index == 1 {
            assert_eq!(result["hits"][0]["ref"], *reference);
        } else {
            assert_eq!(result["ref"], *reference);
            assert_eq!(result["text"], original["content"][0]["text"]);
            assert!(result["created_at"].is_string());
            assert!(result["next_offset"].is_null());
        }
    }
}

async fn assert_history_retention(
    client: &reqwest::Client,
    url: &str,
    store: &str,
    source: &str,
    reader: &str,
    before: &Value,
) {
    let path = format!("{url}{STORES}/{store}");
    let page = format!("{path}/sessions?limit=1");
    let first = read_json(client.get(&page)).await;
    assert_eq!(
        first["data"][0],
        read_json(client.get(format!("{url}{PATH}/{reader}"))).await
    );
    assert_eq!(
        read_json(client.delete(format!("{url}{PATH}/{reader}"))).await["deleted"],
        true
    );
    let empty = read_json(client.get(&page)).await;
    assert_eq!(empty["data"], json!([]));
    assert_eq!(empty["has_more"], true);
    let next = read_json(client.get(format!("{page}&page={}", empty["next"].as_str().unwrap()))).await;
    let source_path = format!("{url}{PATH}/{source}");
    assert_eq!(next["data"][0], read_json(client.get(&source_path)).await);
    assert_eq!(read_json(client.delete(&path)).await["deleted"], true);
    assert_eq!(read_json(client.get(&source_path)).await["id"], source);
    assert_eq!(
        read_json(client.get(format!("{source_path}/items?order=asc"))).await,
        *before
    );
    assert_eq!(
        read_json(client.get(format!("{source_path}/turns"))).await["data"][0]["status"],
        "completed"
    );
}

#[tokio::test]
async fn history_store_cursors_keep_the_pre_memory_namespace() {
    let (state, _directory) = stored_state("http://127.0.0.1:9").await;
    let (url, server) = spawn_gateway(state).await;
    let client = client();
    let history = format!("{url}/v1/agents/history_stores");
    let first = read_json(client.post(&history).json(&json!({}))).await;
    let second = read_json(client.post(&history).json(&json!({}))).await;
    let cursor = URL_SAFE_NO_PAD.encode(format!("stores:{}", second["id"].as_str().unwrap()));
    let page = read_json(client.get(&history).query(&[("limit", "1")])).await;
    assert_eq!(page["next"], cursor);
    let next = read_json(client.get(&history).query(&[("page", cursor.as_str())])).await;
    assert_eq!(next["data"], json!([first]));
    let refused = client
        .get(format!("{url}/v1/agents/memory_stores"))
        .query(&[("page", cursor)])
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
    server.abort();
}
