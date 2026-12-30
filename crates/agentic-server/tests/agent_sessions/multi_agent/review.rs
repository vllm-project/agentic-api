//! Regressions for concurrent root client calls, parked children, and non-streaming discovery.

use super::*;
use reqwest::Client;
use std::fmt::Write;
use std::str::from_utf8;
use tokio::sync::Notify;

fn planning_function_response(wait: bool) -> MockResponse {
    let MockResponse::Sse(body) = function_response() else {
        unreachable!()
    };
    let message = json!({"id":"msg_planning", "type":"message", "role":"assistant", "content":[{"type":"output_text", "text":"Checking the weather", "annotations":[]}], "status":"completed"});
    let wait_call = json!({"type":"function_call", "id":"fc_wait", "call_id":"call_wait", "name":"wait_agent", "arguments":"{\"timeout_ms\":60000}", "status":"completed"});
    let mut events = Vec::new();
    for mut event in body
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
    {
        if event["type"] == "response.completed" {
            event["response"]["output"]
                .as_array_mut()
                .unwrap()
                .push(message.clone());
            if wait {
                event["response"]["output"]
                    .as_array_mut()
                    .unwrap()
                    .push(wait_call.clone());
                for kind in ["response.output_item.added", "response.output_item.done"] {
                    events.push(json!({"type":kind, "output_index":2, "item":wait_call}));
                }
            }
        }
        let added = event["type"] == "response.output_item.added";
        events.push(event);
        if added {
            events.push(json!({"type":"response.output_item.added", "output_index":1, "item":message}));
            events.push(json!({"type":"response.output_item.done", "output_index":1, "item":message}));
        }
    }
    let mut body = String::new();
    for event in events {
        writeln!(body, "data: {event}\n").unwrap();
    }
    MockResponse::Sse(body)
}

fn spawn_and_function_response() -> MockResponse {
    let output = vec![
        json!({"type":"message", "id":"msg_planning", "role":"assistant", "status":"completed", "content":[{"type":"output_text", "text":"Delegating and checking weather", "annotations":[]}]}),
        json!({"type":"function_call", "id":"fc_spawn", "call_id":"call_spawn", "name":"spawn_agent", "arguments":json!({"task_name":"worker", "message":"Work independently", "fork_turns":"none"}).to_string(), "status":"completed"}),
        json!({"type":"function_call", "id":"fc_weather", "call_id":"call_weather", "name":"get_weather", "arguments":"{}", "status":"completed"}),
    ];
    let mut body = String::new();
    writeln!(
        body,
        "data: {}\n",
        json!({"type":"response.created", "response":{"id":"resp_combined", "status":"in_progress"}})
    )
    .unwrap();
    for (index, item) in output.iter().enumerate() {
        for event in ["response.output_item.added", "response.output_item.done"] {
            writeln!(
                body,
                "data: {}\n",
                json!({"type":event, "output_index":index, "item":item})
            )
            .unwrap();
        }
    }
    writeln!(
        body,
        "data: {}\n",
        json!({"type":"response.completed", "response":{"id":"resp_combined", "status":"completed", "output":output}})
    )
    .unwrap();
    MockResponse::Sse(body)
}

fn concurrent_model(release_child: Arc<Notify>, resumed: Arc<Notify>, combined: bool, wait: bool) -> Router {
    let rounds = Arc::new(AtomicUsize::new(0));
    Router::new().route(
        "/v1/responses",
        post({
            move |Json(request): Json<Value>| {
                let rounds = Arc::clone(&rounds);
                let release_child = Arc::clone(&release_child);
                let resumed = Arc::clone(&resumed);
                async move {
                    let reply = if request["input"].to_string().contains("You are a subagent") {
                        release_child.notified().await;
                        answer("Child finished", "child")
                    } else {
                        match rounds.fetch_add(1, Ordering::SeqCst) {
                            0 if combined => spawn_and_function_response(),
                            0 => collaboration(
                                "spawn_agent",
                                &json!({"task_name":"worker", "message":"Work independently", "fork_turns":"none"}),
                                "spawn",
                            ),
                            1 if !combined => planning_function_response(wait),
                            _ => {
                                assert!(request["input"].to_string().contains("Paris is sunny"));
                                resumed.notify_one();
                                answer("Root finished", "root")
                            }
                        }
                    };
                    let MockResponse::Sse(body) = reply else {
                        panic!("scripted SSE")
                    };
                    ([("content-type", "text/event-stream")], body).into_response()
                }
            }
        }),
    )
}

#[tokio::test]
async fn root_client_output_resumes_while_a_child_is_still_running() {
    assert_concurrent_client_output(false, false).await;
}

#[tokio::test]
async fn root_client_output_resumes_when_the_same_round_spawns_its_child() {
    assert_concurrent_client_output(true, false).await;
}

#[tokio::test]
async fn root_client_output_preserves_a_pending_coordination_wait() {
    assert_concurrent_client_output(false, true).await;
}

async fn assert_concurrent_client_output(combined: bool, wait: bool) {
    let release_child = Arc::new(Notify::new());
    let resumed = Arc::new(Notify::new());
    let model = concurrent_model(Arc::clone(&release_child), Arc::clone(&resumed), combined, wait);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let model_url = format!("http://{}", listener.local_addr().unwrap());
    let upstream = tokio::spawn(async move { axum::serve(listener, model).await.unwrap() });
    let (state, directory) = stored_state(&model_url).await;
    let exec = Arc::clone(&state.exec_ctx);
    let (url, server) = spawn_gateway(state).await;
    let client = client();
    let mut body = reference("multi-agent-client-wait")["turns"][0]["request"]["body"].clone();
    body["agent"]["model"] = json!("test-model");
    let mut stream = client
        .post(format!("{url}{PATH}"))
        .json(&body)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let mut received = String::new();
    let session = loop {
        received.push_str(from_utf8(&stream.chunk().await.unwrap().unwrap()).unwrap());
        let complete = received.rfind("\n\n").map_or("", |end| &received[..end]);
        if let Some(event) = support::named_sse_events(complete.lines())
            .into_iter()
            .find(|event| event["type"] == "agent.session.created")
        {
            break event["session"].clone();
        }
    };
    let path = format!("{url}{PATH}/{}", session["id"].as_str().unwrap());
    let required = wait_action(&client, &path).await;
    assert_subagent_queries(&client, &path, &session).await;
    let action = &required["required_actions"][0];
    let response = client.post(format!("{path}/events")).json(&json!({"events":[{
        "type":"agent.session.input.tool_result", "turn_id":action["turn_id"], "call_id":action["call_id"], "success":true, "output":"Paris is sunny"
    }]})).send().await.unwrap();
    let status = response.status();
    assert_eq!(
        status,
        StatusCode::ACCEPTED,
        "actions={required}, body={}",
        response.text().await.unwrap()
    );
    if !wait {
        tokio::time::timeout(Duration::from_secs(5), resumed.notified())
            .await
            .unwrap();
    }
    release_child.notify_one();
    wait_idle(&client, &path).await;
    received.push_str(&stream.text().await.unwrap());
    let events = support::named_sse_events(received.lines());
    let items = read_json(client.get(format!("{path}/items"))).await;
    if wait {
        assert_completed_wait(&items, &events, true);
    }
    assert_eq!(
        items["data"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["type"] == "function_call")
            .count(),
        1
    );
    let planning = items["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["id"] == "msg_planning")
        .unwrap();
    assert_eq!(planning["phase"], "commentary");
    let agents = read_json(client.get(format!("{path}/subagents"))).await;
    exec.agent_sessions.shutdown().await;
    server.abort();
    let mut config = test_config(&model_url);
    config.db_url = Some(format!("sqlite://{}", directory.path().join("sessions.db").display()));
    let mut state = test_state(&config).await;
    state.exec_ctx = Arc::new(ExecutionContext::from_config(&config).await.unwrap());
    let restarted = Arc::clone(&state.exec_ctx);
    let (url, server) = spawn_gateway(state).await;
    assert_eq!(
        read_json(client.get(format!("{url}{PATH}/{}/subagents", session["id"].as_str().unwrap()))).await,
        agents
    );
    restarted.agent_sessions.shutdown().await;
    server.abort();
    upstream.abort();
}

async fn assert_subagent_queries(client: &Client, path: &str, session: &Value) {
    let agents = read_json(client.get(format!("{path}/subagents"))).await;
    assert_eq!(agents["data"].as_array().unwrap().len(), 1);
    assert_eq!(agents["data"][0]["parent_agent_id"], session["agent"]["id"]);
    assert_eq!(agents["data"][0]["name"], "worker");
    for turn in reference("multi-agent-subagents")["turns"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|turn| {
            turn["response"]["status_code"] == 400
                && turn["request"]["headers"]["x-run-id"]
                    .as_str()
                    .is_some_and(|step| step.starts_with("multi-list-"))
        })
    {
        let query: BTreeMap<String, Value> = serde_json::from_value(turn["request"]["query_params"].clone()).unwrap();
        let query: Vec<_> = query
            .iter()
            .map(|(key, value)| (key, value.as_str().map_or_else(|| value.to_string(), str::to_owned)))
            .collect();
        let response = client
            .get(format!("{path}/subagents"))
            .query(&query)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(response.json::<Value>().await.unwrap(), turn["response"]["body"]);
    }
}

fn assert_completed_wait(items: &Value, events: &[Value], overlaps_action: bool) {
    let added = events
        .iter()
        .find(|event| {
            event["type"] == "agent.session.turn.item.added" && event["item"]["type"] == "wait_for_subagents_call"
        })
        .unwrap();
    let waits: Vec<_> = items["data"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["id"] == added["item"]["id"])
        .collect();
    assert_eq!(waits.len(), 1);
    assert_eq!(waits[0]["status"], "completed");
    let lifecycle: Vec<_> = events
        .iter()
        .filter(|event| event["item"]["id"] == waits[0]["id"])
        .collect();
    assert_eq!(lifecycle.len(), 2, "{lifecycle:?}");
    assert_eq!(lifecycle[0]["type"], "agent.session.turn.item.added");
    assert_eq!(lifecycle[0]["item"]["status"], "in_progress");
    assert_eq!(lifecycle[1]["type"], "agent.session.turn.item.done");
    assert_eq!(lifecycle[1]["item"]["status"], "completed");
    assert_eq!(lifecycle[0]["output_index"], lifecycle[1]["output_index"]);
    assert_eq!(lifecycle[0]["turn_id"], lifecycle[1]["turn_id"]);
    if overlaps_action {
        let required = events
            .iter()
            .position(|event| event["type"] == "agent.session.requires_action")
            .unwrap();
        let done = events
            .iter()
            .position(|event| {
                event["type"] == "agent.session.turn.item.done" && event["item"]["type"] == "wait_for_subagents_call"
            })
            .unwrap();
        assert!(
            required < done,
            "The wait must complete after early client-action publication"
        );
    }
}

#[test]
fn recorded_concurrent_client_calls_complete_the_wait_once() {
    for (fixture, overlaps_action) in [(OPENAI, false), (GATEWAY, true)] {
        let capture: Value = serde_yaml::from_str(fixture).unwrap();
        let turns: Vec<_> = capture["turns"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|turn| turn["scenario"] == "multi-agent-client-wait")
            .collect();
        let created = turns
            .iter()
            .find(|turn| turn["request"]["headers"]["x-run-id"] == "multi-create")
            .unwrap();
        let events = support::named_sse_events(
            created["response"]["sse"]
                .as_array()
                .unwrap()
                .iter()
                .flat_map(|line| line.as_str().unwrap().lines()),
        );
        let items = turns
            .iter()
            .find(|turn| turn["request"]["headers"]["x-run-id"] == "multi-items")
            .unwrap();
        assert_completed_wait(&items["response"]["body"], &events, overlaps_action);
    }
}

#[tokio::test]
async fn reasoning_summary_completes_in_a_multi_agent_session() {
    let model = MockServer::start_deque(vec![answer("OK", "summary")]).await;
    let (state, _directory) = stored_state(model.url()).await;
    let exec = Arc::clone(&state.exec_ctx);
    let (url, server) = spawn_gateway(state).await;
    let client = client();
    let mut body = reference("multi-agent-summary")["turns"][0]["request"]["body"].clone();
    body["agent"]["model"] = json!("test-model");
    let stream = client
        .post(format!("{url}{PATH}"))
        .json(&body)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .text()
        .await
        .unwrap();
    let events = support::named_sse_events(stream.lines());
    assert!(
        events
            .iter()
            .any(|event| event["type"] == "agent.session.turn.completed"),
        "{events:?}"
    );
    assert!(
        !events.iter().any(|event| event["type"] == "agent.session.turn.failed"),
        "{events:?}"
    );
    assert_eq!(model.request_bodies().await[0]["reasoning"]["summary"], "auto");
    exec.agent_sessions.shutdown().await;
    server.abort();
}

#[tokio::test]
async fn a_parked_child_resumes_after_the_root_client_result() {
    let rounds = Arc::new(AtomicUsize::new(0));
    let children = Arc::new(AtomicUsize::new(0));
    let model = Router::new().route(
        "/v1/responses",
        post({
            let children = Arc::clone(&children);
            move |Json(request): Json<Value>| {
                let rounds = Arc::clone(&rounds);
                let children = Arc::clone(&children);
                async move {
                    let reply = if request["input"].to_string().contains("You are a subagent") {
                        if children.fetch_add(1, Ordering::SeqCst) == 0 {
                            collaboration("wait_agent", &json!({"timeout_ms":60_000}), "child_wait")
                        } else {
                            answer("Child finished", "child")
                        }
                    } else {
                        match rounds.fetch_add(1, Ordering::SeqCst) {
                            0 => collaboration(
                                "spawn_agent",
                                &json!({"task_name":"worker", "message":"Wait for mail", "fork_turns":"none"}),
                                "spawn",
                            ),
                            1 => function_response(),
                            _ => answer("Root finished", "root"),
                        }
                    };
                    let MockResponse::Sse(body) = reply else {
                        panic!("scripted SSE")
                    };
                    ([("content-type", "text/event-stream")], body).into_response()
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let model_url = format!("http://{}", listener.local_addr().unwrap());
    let upstream = tokio::spawn(async move { axum::serve(listener, model).await.unwrap() });
    let (state, directory) = stored_state(&model_url).await;
    let exec = Arc::clone(&state.exec_ctx);
    let (url, server) = spawn_gateway(state).await;
    let client = client();
    let session = read_json(client.post(format!("{url}{PATH}")).json(&json!({
        "agent":{"model":"test-model", "multi_agent":{"enabled":true}, "tools":[{"type":"function", "name":"get_weather", "description":"Get weather", "parameters":{"type":"object", "properties":{}}}]},
        "input":"Delegate and call get_weather"
    }))).await;
    let id = session["id"].as_str().unwrap();
    let path = format!("{url}{PATH}/{id}");
    let required = wait_action(&client, &path).await;
    let action = &required["required_actions"][0];
    let response = client.post(format!("{path}/events")).json(&json!({"events":[{
        "type":"agent.session.input.tool_result", "turn_id":action["turn_id"], "call_id":action["call_id"], "success":true, "output":"Paris is sunny"
    }]})).send().await.unwrap();
    let status = response.status();
    assert_eq!(
        status,
        StatusCode::ACCEPTED,
        "actions={required}, body={}",
        response.text().await.unwrap()
    );
    wait_idle(&client, &path).await;
    let pool = create_pool_with_schema(Some(&format!(
        "sqlite://{}",
        directory.path().join("sessions.db").display()
    )))
    .await
    .unwrap();
    let statuses: Vec<String> =
        sqlx::query_scalar("SELECT status FROM agent_session_turns WHERE session_id = $1 AND subagent_id IS NOT NULL")
            .bind(id)
            .fetch_all(pool.as_ref())
            .await
            .unwrap();
    assert_eq!(statuses, ["completed"]);
    assert_eq!(children.load(Ordering::SeqCst), 2);
    exec.agent_sessions.shutdown().await;
    server.abort();
    upstream.abort();
}
