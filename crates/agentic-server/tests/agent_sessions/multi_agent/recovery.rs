//! Gateway-owned compaction and upstream transport failures through the public HTTP routes.

use super::*;
use axum::body::Body;
use axum::response::Response;
use bytes::Bytes;
use std::io;
use std::sync::atomic::AtomicBool;

async fn spawn_model(router: Router) -> (String, JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (url, task)
}

fn sse(reply: MockResponse) -> Response {
    let MockResponse::Sse(body) = reply else {
        panic!("scripted SSE response")
    };
    ([("content-type", "text/event-stream")], body).into_response()
}

fn root_reply(round: usize, task: &str) -> MockResponse {
    match round {
        0 => collaboration(
            "spawn_agent",
            &json!({"task_name":"worker", "message":task, "fork_turns":"none"}),
            "spawn",
        ),
        1 | 4 => collaboration("wait_agent", &json!({"timeout_ms":10_000}), &format!("wait_{round}")),
        3 => collaboration(
            "followup_task",
            &json!({"target":"worker", "message":"Continue"}),
            "reuse",
        ),
        _ => answer("Coordinator completed", &format!("root_{round}")),
    }
}

fn session_id(events: &[Value]) -> &str {
    events
        .iter()
        .find(|event| event["type"] == "agent.session.created")
        .unwrap()["session"]["id"]
        .as_str()
        .unwrap()
}

fn child_id(events: &[Value]) -> &str {
    events
        .iter()
        .find(|event| event["type"] == "agent.session.subagent.created")
        .unwrap()["subagent"]["id"]
        .as_str()
        .unwrap()
}

async fn create_stream(client: &reqwest::Client, url: &str, text: &str) -> Vec<Value> {
    let stream = client
        .post(format!("{url}{PATH}"))
        .json(&json!({"agent":{"model":"test-model","multi_agent":{"enabled":true}}, "input":text, "stream":true}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .text()
        .await
        .unwrap();
    support::named_sse_events(stream.lines())
}

#[tokio::test]
async fn root_and_child_compaction_remain_internal_and_continue_after_restart() {
    let summaries = Arc::new(AtomicUsize::new(0));
    let root_rounds = Arc::new(AtomicUsize::new(0));
    let child_rounds = Arc::new(AtomicUsize::new(0));
    let restarted = Arc::new(AtomicBool::new(false));
    let router = compaction_model(
        Arc::clone(&summaries),
        root_rounds,
        Arc::clone(&child_rounds),
        Arc::clone(&restarted),
    );
    let (model, model_server) = spawn_model(router).await;
    let (state, directory) = stored_state(&model).await;
    let exec = Arc::clone(&state.exec_ctx);
    let (url, server) = spawn_gateway(state).await;
    let client = client();
    let events = create_stream(&client, &url, &"x".repeat(500_000)).await;
    let session = session_id(&events);
    let child = child_id(&events);
    assert!(!events.iter().any(|event| event["type"] == "agent.session.turn.failed"));
    assert!(
        summaries.load(Ordering::SeqCst) >= 2,
        "both agents must run the shared compactor"
    );
    assert_eq!(child_rounds.load(Ordering::SeqCst), 1);
    assert!(events.iter().all(|event| event["item"]["type"] != "compaction"));
    let path = format!("{url}{PATH}/{session}");
    wait_idle(&client, &path).await;
    assert_completed_history(&client, &path, child, 1).await;
    exec.agent_sessions.shutdown().await;
    server.abort();

    let mut config = test_config(&model);
    config.db_url = Some(format!("sqlite://{}", directory.path().join("sessions.db").display()));
    let mut state = test_state(&config).await;
    state.exec_ctx = Arc::new(ExecutionContext::from_config(&config).await.unwrap());
    let exec = Arc::clone(&state.exec_ctx);
    let (url, server) = spawn_gateway(state).await;
    let path = format!("{url}{PATH}/{session}");
    restarted.store(true, Ordering::SeqCst);
    client
        .post(format!("{path}/events"))
        .json(&input("Reuse the worker"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    wait_idle(&client, &path).await;
    assert_completed_history(&client, &path, child, 2).await;
    assert_eq!(
        child_rounds.load(Ordering::SeqCst),
        2,
        "persisted child resumes after compaction"
    );
    exec.agent_sessions.shutdown().await;
    server.abort();
    model_server.abort();
}

fn compaction_model(
    summaries: Arc<AtomicUsize>,
    roots: Arc<AtomicUsize>,
    children: Arc<AtomicUsize>,
    restarted: Arc<AtomicBool>,
) -> Router {
    Router::new().route(
        "/v1/responses",
        post(move |Json(request): Json<Value>| {
            let summaries = Arc::clone(&summaries);
            let roots = Arc::clone(&roots);
            let children = Arc::clone(&children);
            let restarted = Arc::clone(&restarted);
            async move {
                let input = request["input"].to_string();
                if restarted.load(Ordering::SeqCst) {
                    assert!(
                        input.contains("COMPACTED_CONTEXT"),
                        "restored context must contain the saved summary before any new compaction"
                    );
                }
                if request["stream"] == false {
                    summaries.fetch_add(1, Ordering::SeqCst);
                    return Json(json!({
                        "id":"resp_summary", "object":"response", "created_at":0,
                        "model":"test-model", "status":"completed",
                        "output":[{"type":"message","id":"msg_summary","role":"assistant","status":"completed",
                            "content":[{"type":"output_text","text":"COMPACTED_CONTEXT","annotations":[]}]}],
                        "usage":{"input_tokens":100,"output_tokens":5,"total_tokens":105}
                    }))
                    .into_response();
                }
                assert!(
                    input.contains("COMPACTED_CONTEXT"),
                    "inference must read the summary, including after restart"
                );
                if input.contains("You are a subagent") {
                    let round = children.fetch_add(1, Ordering::SeqCst);
                    sse(answer("Child completed", &format!("child_{round}")))
                } else {
                    let round = roots.fetch_add(1, Ordering::SeqCst);
                    sse(root_reply(round, &"y".repeat(500_000)))
                }
            }
        }),
    )
}

async fn assert_completed_history(client: &reqwest::Client, path: &str, child: &str, count: usize) {
    let turns = read_json(client.get(format!("{path}/turns"))).await;
    assert_eq!(turns["data"].as_array().unwrap().len(), count);
    assert!(
        turns["data"]
            .as_array()
            .unwrap()
            .iter()
            .all(|turn| turn["status"] == "completed")
    );
    for suffix in ["items".to_owned(), format!("subagents/{child}/items")] {
        let items = read_json(client.get(format!("{path}/{suffix}?order=asc"))).await;
        let items = items["data"].as_array().unwrap();
        assert!(items.iter().all(|item| item["type"] != "compaction"));
        assert_eq!(items.iter().filter(|item| item["role"] == "assistant").count(), count);
    }
}

async fn disconnect_model() -> (String, JoinHandle<()>) {
    let roots = Arc::new(AtomicUsize::new(0));
    let children = Arc::new(AtomicUsize::new(0));
    spawn_model(Router::new().route("/v1/responses", post(move |Json(request): Json<Value>| {
        let roots = Arc::clone(&roots);
        let children = Arc::clone(&children);
        async move {
            if request["input"].to_string().contains("You are a subagent") {
                if children.fetch_add(1, Ordering::SeqCst) == 0 {
                    let added = json!({"type":"response.output_item.added","output_index":0,
                        "item":{"type":"message","id":"msg_partial","role":"assistant","status":"in_progress","content":[]}});
                    let delta = json!({"type":"response.output_text.delta","item_id":"msg_partial",
                        "output_index":0,"content_index":0,"delta":"Partial child answer"});
                    let body = Body::from_stream(async_stream::stream! {
                        yield Ok::<_, io::Error>(Bytes::from(format!("data: {added}\n\ndata: {delta}\n\n")));
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        yield Err(io::Error::other("injected model disconnect"));
                    });
                    return ([("content-type", "text/event-stream")], body).into_response();
                }
                sse(answer("Child recovered", "recovered"))
            } else {
                sse(root_reply(roots.fetch_add(1, Ordering::SeqCst), "Do work"))
            }
        }
    }))).await
}

#[tokio::test]
async fn hidden_child_disconnect_fails_only_child_and_allows_reuse() {
    let (model, model_server) = disconnect_model().await;
    let (state, directory) = stored_state(&model).await;
    let exec = Arc::clone(&state.exec_ctx);
    let (url, server) = spawn_gateway(state).await;
    let client = client();
    let events = create_stream(&client, &url, "Delegate work").await;
    let path = format!("{url}{PATH}/{}", session_id(&events));
    let child = child_id(&events);
    assert!(!events.iter().any(|event| event["type"] == "agent.session.turn.failed"));
    assert!(!serde_json::to_string(&events).unwrap().contains("Partial child answer"));
    wait_idle(&client, &path).await;
    let turns = read_json(client.get(format!("{path}/turns"))).await;
    assert_eq!(turns["data"][0]["status"], "completed");
    let pool = create_pool_with_schema(Some(&format!(
        "sqlite://{}",
        directory.path().join("sessions.db").display()
    )))
    .await
    .unwrap();
    let turn: String = sqlx::query_scalar("SELECT id FROM agent_session_turns WHERE subagent_id = $1")
        .bind(child)
        .fetch_one(&*pool)
        .await
        .unwrap();
    let failed = read_json(client.get(format!("{path}/turns/{turn}"))).await;
    assert_eq!(failed["status"], "failed");
    assert_eq!(failed["subagent_id"], child);
    let items = read_json(client.get(format!("{path}/subagents/{child}/items"))).await;
    assert!(items["data"].as_array().unwrap().is_empty());
    client
        .post(format!("{path}/events"))
        .json(&input("Reuse the worker"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    wait_idle(&client, &path).await;
    let items = read_json(client.get(format!("{path}/subagents/{child}/items"))).await;
    assert_eq!(items["data"].as_array().unwrap().len(), 1);
    assert_eq!(items["data"][0]["content"][0]["text"], "Child recovered");
    exec.agent_sessions.shutdown().await;
    server.abort();
    model_server.abort();
}

#[tokio::test]
async fn responses_child_disconnect_after_public_partial_item_still_fails_response() {
    let (model, model_server) = disconnect_model().await;
    let (url, server) = spawn_gateway(test_state(&test_config(&model)).await).await;
    let stream = client()
        .post(format!("{url}/v1/responses"))
        .json(&json!({"model":"test-model", "input":"Delegate work", "stream":true, "multi_agent":{"enabled":true}}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .text()
        .await
        .unwrap();
    let events = support::named_sse_events(stream.lines());
    assert!(stream.contains("Partial child answer"));
    assert!(
        events
            .iter()
            .any(|event| event["type"] == "error" && event["error"]["code"] == "server_error"),
        "{events:?}"
    );
    assert!(!events.iter().any(|event| event["type"] == "response.completed"));
    server.abort();
    model_server.abort();
}

#[tokio::test]
async fn a_cut_off_call_starts_no_subagent_and_requires_no_action() {
    let arguments = json!({"task_name":"worker", "message":"Work", "fork_turns":"none"});
    for (name, public_status) in [("spawn_agent", None), ("get_weather", Some("failed"))] {
        let MockResponse::Sse(call) = collaboration(name, &arguments, "cut_off") else {
            panic!("scripted SSE response")
        };
        let cut_off = MockResponse::Sse(call.replace("completed", "incomplete"));
        let model = MockServer::start_deque(vec![cut_off, answer("Recovered", "next")]).await;
        let (state, _directory) = stored_state(model.url()).await;
        let exec = Arc::clone(&state.exec_ctx);
        let (url, server) = spawn_gateway(state).await;
        let client = client();
        let events = create_stream(&client, &url, "Go").await;
        for unexpected in ["agent.session.subagent.created", "agent.session.requires_action"] {
            assert!(
                !events.iter().any(|event| event["type"] == unexpected),
                "{name}: {events:?}"
            );
        }
        let call = events
            .iter()
            .map(|event| &event["item"])
            .find(|item| item["type"] != "message" && !item.is_null());
        assert_eq!(call.and_then(|call| call["status"].as_str()), public_status, "{name}");

        let path = format!("{url}{PATH}/{}", session_id(&events));
        let next = client
            .post(format!("{path}/events"))
            .json(&input("Continue"))
            .send()
            .await
            .unwrap();
        next.error_for_status().unwrap();
        wait_idle(&client, &path).await;
        let items = read_json(client.get(format!("{path}/items"))).await;
        assert_eq!(items["data"][0]["content"][0]["text"], "Recovered", "{name}");
        assert!(
            model.request_bodies().await[1]["input"]
                .to_string()
                .contains("cut off before"),
            "{name}"
        );
        exec.agent_sessions.shutdown().await;
        server.abort();
    }
}
