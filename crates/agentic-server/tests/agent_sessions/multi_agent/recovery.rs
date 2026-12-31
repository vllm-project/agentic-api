//! Gateway-owned compaction and upstream transport failures through the public HTTP routes.

use super::*;
use agentic_core::storage::ResponseStore;
use agentic_core::types::io::InputItem;
use axum::body::Body;
use axum::response::Response;
use bytes::Bytes;
use std::collections::BTreeMap;
use std::fmt::Write;
use std::future::pending;
use std::io;
use std::sync::atomic::AtomicBool;
use tokio::sync::Notify;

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

/// Answers a non-streaming request with the scripted stream folded into its terminal response.
fn reply(request: &Value, reply: MockResponse) -> Response {
    if request["stream"] != false {
        return sse(reply);
    }
    let MockResponse::Sse(body) = reply else {
        panic!("scripted SSE response")
    };
    let mut items = BTreeMap::<u64, Value>::new();
    let mut response = Value::Null;
    for event in body
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter(|line| *line != "[DONE]")
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
    {
        let index = event["output_index"].as_u64().unwrap_or_default();
        match event["type"].as_str() {
            Some("response.output_item.added" | "response.output_item.done") => {
                items.insert(index, event["item"].clone());
            }
            Some("response.output_text.delta") => {
                let item = items.get_mut(&index).unwrap();
                item["status"] = json!("completed");
                item["content"] = json!([{"type":"output_text", "text":event["delta"], "annotations":[]}]);
            }
            Some("response.completed" | "response.failed" | "response.incomplete") => {
                response = event["response"].clone();
            }
            _ => {}
        }
    }
    response["output"] = items.into_values().collect();
    Json(response).into_response()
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

fn early_checkpoint_model(child_rounds: Arc<AtomicUsize>) -> Router {
    let partial = Arc::new(Notify::new());
    Router::new().route(
        "/v1/responses",
        post(move |Json(request): Json<Value>| {
            let (child_rounds, partial) = (Arc::clone(&child_rounds), Arc::clone(&partial));
            async move {
                let input = request["input"].to_string();
                let response = if input.contains("You are a subagent") {
                    child_rounds.fetch_add(1, Ordering::SeqCst);
                    if input.contains("Hold worker") {
                        if input.contains("call_spawn_nested") {
                            partial.notify_one();
                            pending().await
                        } else {
                            collaboration(
                                "spawn_agent",
                                &json!({"task_name":"nested", "message":"Hold nested", "fork_turns":"none"}),
                                "spawn_nested",
                            )
                        }
                    } else if input.contains("Hold nested") {
                        pending().await
                    } else {
                        answer("Finished child answer", "finished")
                    }
                } else if !input.contains("call_spawn") {
                    collaboration(
                        "spawn_agent",
                        &json!({"task_name":"worker", "message":"Finish now", "fork_turns":"none"}),
                        "spawn",
                    )
                } else if !input.contains("Finished child answer") {
                    collaboration("wait_agent", &json!({"timeout_ms":10_000}), "wait")
                } else if !input.contains("call_spawn_slow") {
                    collaboration(
                        "spawn_agent",
                        &json!({"task_name":"slow", "message":"Hold worker", "fork_turns":"none"}),
                        "spawn_slow",
                    )
                } else if !input.contains("call_weather") {
                    partial.notified().await;
                    function_response()
                } else {
                    answer("Continued after recovery", "continued")
                };
                sse(response)
            }
        }),
    )
}

#[tokio::test]
async fn early_checkpoint_keeps_finished_and_partial_child_history() {
    let child_rounds = Arc::new(AtomicUsize::new(0));
    let (model, upstream) = spawn_model(early_checkpoint_model(Arc::clone(&child_rounds))).await;
    let (state, directory) = stored_state(&model).await;
    let exec = Arc::clone(&state.exec_ctx);
    let (url, server) = spawn_gateway(state).await;
    let client = client();
    let mut body = reference("multi-agent-client-wait")["turns"][0]["request"]["body"].clone();
    body["agent"]["model"] = json!("test-model");
    body["stream"] = json!(false);
    body.as_object_mut().unwrap().remove("stream_options");
    let session = read_json(client.post(format!("{url}{PATH}")).json(&body)).await;
    let id = session["id"].as_str().unwrap();
    let path = format!("{url}{PATH}/{id}");
    wait_action(&client, &path).await;
    let children = read_json(client.get(format!("{path}/subagents"))).await;
    let child = |name: &str| {
        children["data"]
            .as_array()
            .unwrap()
            .iter()
            .find(|child| child["name"] == name)
            .unwrap()["id"]
            .as_str()
            .unwrap()
    };
    let finished = read_json(client.get(format!("{path}/subagents/{}/items", child("worker")))).await;
    let contexts = context_rows(directory.path(), id).await;
    exec.agent_sessions.shutdown().await;
    server.abort();
    let count = child_rounds.load(Ordering::SeqCst);
    let mut config = test_config(&model);
    config.db_url = Some(format!("sqlite://{}", directory.path().join("sessions.db").display()));
    let mut state = test_state(&config).await;
    state.exec_ctx = Arc::new(ExecutionContext::from_config(&config).await.unwrap());
    let exec = Arc::clone(&state.exec_ctx);
    let (url, server) = spawn_gateway(state).await;
    let path = format!("{url}{PATH}/{id}");
    wait_idle(&client, &path).await;
    let partial = read_json(client.get(format!("{path}/subagents/{}/items", child("slow")))).await;
    client
        .post(format!("{path}/events"))
        .json(&input("Continue after recovery"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    wait_idle(&client, &path).await;
    let after = read_json(client.get(format!("{path}/subagents/{}/items", child("worker")))).await;
    let turns = read_json(client.get(format!("{path}/turns"))).await;
    exec.agent_sessions.shutdown().await;
    server.abort();
    upstream.abort();
    assert!(finished.to_string().contains("Finished child answer"), "{finished}");
    assert_eq!(
        after, finished,
        "The finished child history survives recovery without duplication"
    );
    assert_eq!(
        partial["data"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["type"] == "create_subagent_call")
            .count(),
        1,
        "The checkpoint must preserve public output from the active child's completed round: {partial}"
    );
    assert_eq!(turns["data"][0]["status"], "completed", "{turns}");
    assert_eq!(
        child_rounds.load(Ordering::SeqCst),
        count,
        "Recovery must not replay child work"
    );
    assert_eq!(contexts, 0, "The tree already retains model context");
}

fn waiting_child_root_failure_model(release: Arc<Notify>, roots: Arc<AtomicUsize>) -> Router {
    Router::new().route(
        "/v1/responses",
        post(move |Json(request): Json<Value>| {
            let release = Arc::clone(&release);
            let roots = Arc::clone(&roots);
            async move {
                let history = request["input"].to_string();
                let reply = if history.contains("You are a subagent") {
                    if history.contains("Stay parked") {
                        collaboration("wait_agent", &json!({"timeout_ms":60_000}), "parked")
                    } else {
                        answer("Finished independent child", "finished")
                    }
                } else {
                    match roots.fetch_add(1, Ordering::SeqCst) {
                        0 => collaboration(
                            "spawn_agent",
                            &json!({"task_name":"waiting", "message":"Stay parked", "fork_turns":"none"}),
                            "waiting",
                        ),
                        1 => collaboration(
                            "spawn_agent",
                            &json!({"task_name":"finished", "message":"Finish immediately", "fork_turns":"none"}),
                            "finished",
                        ),
                        2 => {
                            release.notified().await;
                            return StatusCode::BAD_GATEWAY.into_response();
                        }
                        round => answer("Recovered root", &format!("root_{round}")),
                    }
                };
                sse(reply)
            }
        }),
    )
}

#[tokio::test]
async fn failed_root_retires_a_checkpointed_child_wait_before_continuation() {
    let release = Arc::new(Notify::new());
    let roots = Arc::new(AtomicUsize::new(0));
    let (model, upstream) = spawn_model(waiting_child_root_failure_model(
        Arc::clone(&release),
        Arc::clone(&roots),
    ))
    .await;
    let (state, directory) = stored_state(&model).await;
    let exec = Arc::clone(&state.exec_ctx);
    let (url, server) = spawn_gateway(state).await;
    let client = client();
    let session = read_json(client.post(format!("{url}{PATH}")).json(&json!({
        "agent":{"model":"test-model", "multi_agent":{"enabled":true}}, "input":"Delegate two jobs", "stream":false
    })))
    .await;
    let id = session["id"].as_str().unwrap();
    let path = format!("{url}{PATH}/{id}");
    let pool = create_pool_with_schema(Some(&format!(
        "sqlite://{}",
        directory.path().join("sessions.db").display()
    )))
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let saved: Option<String> = sqlx::query_scalar("SELECT execution_metadata FROM agent_session_turns WHERE session_id = $1 AND execution_metadata IS NOT NULL")
                .bind(id).fetch_optional(&*pool).await.unwrap();
            if saved.is_some_and(|saved| {
                let metadata: ResponseMetadata = serde_json::from_str(&saved).unwrap();
                metadata.multi_agent_tree.is_some_and(|tree| tree.agents.iter().any(|agent| agent.wait.is_some()))
            }) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }).await.expect("a completed sibling publishes the pending child wait");
    release.notify_one();
    wait_idle(&client, &path).await;
    let turns = read_json(client.get(format!("{path}/turns"))).await;
    assert_eq!(turns["data"][0]["status"], "failed");
    for _ in 0..2 {
        client
            .post(format!("{path}/events"))
            .json(&input("Continue after failure"))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        wait_idle(&client, &path).await;
        let turns = read_json(client.get(format!("{path}/turns"))).await;
        assert_eq!(turns["data"][0]["status"], "completed", "{turns}");
    }
    assert_eq!(roots.load(Ordering::SeqCst), 5);
    exec.agent_sessions.shutdown().await;
    server.abort();
    upstream.abort();
}

/// A subagent that finishes after its root's model response failed keeps its history.
#[tokio::test]
async fn subagent_finishing_after_a_failed_root_keeps_its_result() {
    let root_failed = Arc::new(Notify::new());
    let roots = Arc::new(AtomicUsize::new(0));
    let router = {
        let root_failed = Arc::clone(&root_failed);
        Router::new().route(
            "/v1/responses",
            post(move |Json(request): Json<Value>| {
                let root_failed = Arc::clone(&root_failed);
                let roots = Arc::clone(&roots);
                async move {
                    if request["input"].to_string().contains("You are a subagent") {
                        root_failed.notified().await;
                        return sse(answer("Child finished after root", "late_child"));
                    }
                    if roots.fetch_add(1, Ordering::SeqCst) == 0 {
                        return sse(root_reply(0, "Finish later"));
                    }
                    root_failed.notify_one();
                    sse(failed_response(answer("Root partial", "root_failed")))
                }
            }),
        )
    };
    let (model, upstream) = spawn_model(router).await;
    let (state, _directory) = stored_state(&model).await;
    let exec = Arc::clone(&state.exec_ctx);
    let (url, server) = spawn_gateway(state).await;
    let client = client();
    let session = read_json(client.post(format!("{url}{PATH}")).json(&json!({
        "agent":{"model":"test-model", "multi_agent":{"enabled":true}}, "input":"Delegate work", "stream":false
    })))
    .await;
    let path = format!("{url}{PATH}/{}", session["id"].as_str().unwrap());
    wait_idle(&client, &path).await;
    let turns = read_json(client.get(format!("{path}/turns"))).await;
    assert_eq!(turns["data"][0]["status"], "failed", "{turns}");
    let children = read_json(client.get(format!("{path}/subagents"))).await;
    let child = children["data"][0]["id"].as_str().unwrap();
    let items = read_json(client.get(format!("{path}/subagents/{child}/items"))).await;
    assert!(items.to_string().contains("Child finished after root"), "{items}");
    exec.agent_sessions.shutdown().await;
    server.abort();
    upstream.abort();
}

/// As `OpenAI` records it, interrupting a running worker cancels its turn, and a task queued before the
/// interrupt runs as the worker's next turn.
#[tokio::test]
async fn interrupt_cancels_the_running_turn_and_runs_the_queued_task_next() {
    let started = Arc::new(Notify::new());
    let roots = Arc::new(AtomicUsize::new(0));
    let router = {
        let started = Arc::clone(&started);
        Router::new().route(
            "/v1/responses",
            post(move |Json(request): Json<Value>| {
                let started = Arc::clone(&started);
                let roots = Arc::clone(&roots);
                async move {
                    let input = request["input"].to_string();
                    if input.contains("You are a subagent") {
                        if input.contains("Reply QUEUED") {
                            return sse(answer("QUEUED", "queued"));
                        }
                        started.notify_one();
                        pending::<()>().await;
                    }
                    let reply = match roots.fetch_add(1, Ordering::SeqCst) {
                        0 => root_reply(0, "Spell the numbers"),
                        1 => {
                            started.notified().await;
                            collaboration(
                                "followup_task",
                                &json!({"target":"worker", "message":"Reply QUEUED"}),
                                "queue",
                            )
                        }
                        2 => collaboration("interrupt_agent", &json!({"target":"worker"}), "interrupt"),
                        3 => collaboration("wait_agent", &json!({"timeout_ms":10_000}), "wait"),
                        round => answer("Coordinator completed", &format!("root_{round}")),
                    };
                    sse(reply)
                }
            }),
        )
    };
    let (model, upstream) = spawn_model(router).await;
    let (state, directory) = stored_state(&model).await;
    let exec = Arc::clone(&state.exec_ctx);
    let (url, server) = spawn_gateway(state).await;
    let client = client();
    let session = read_json(client.post(format!("{url}{PATH}")).json(&json!({
        "agent":{"model":"test-model", "multi_agent":{"enabled":true}}, "input":"Delegate work", "stream":false
    })))
    .await;
    let path = format!("{url}{PATH}/{}", session["id"].as_str().unwrap());
    wait_idle(&client, &path).await;
    let turns = read_json(client.get(format!("{path}/turns"))).await;
    assert_eq!(turns["data"][0]["status"], "completed", "{turns}");
    let pool = create_pool_with_schema(Some(&format!(
        "sqlite://{}",
        directory.path().join("sessions.db").display()
    )))
    .await
    .unwrap();
    let child: Vec<(String, String)> = sqlx::query_as(
        "SELECT id, status FROM agent_session_turns WHERE subagent_id IS NOT NULL ORDER BY created_at, id",
    )
    .fetch_all(pool.as_ref())
    .await
    .unwrap();
    let statuses: Vec<_> = child.iter().map(|(_, status)| status.as_str()).collect();
    assert_eq!(statuses, ["cancelled", "completed"], "{child:?}");
    let subagent: String =
        sqlx::query_scalar("SELECT subagent_id FROM agent_session_turns WHERE subagent_id IS NOT NULL")
            .fetch_one(pool.as_ref())
            .await
            .unwrap();
    let queued = read_json(client.get(format!("{path}/subagents/{subagent}/turns/{}/items", child[1].0))).await;
    assert!(queued.to_string().contains("QUEUED"), "{queued}");
    exec.agent_sessions.shutdown().await;
    server.abort();
    upstream.abort();
}

fn failed_response(reply: MockResponse) -> MockResponse {
    terminal_response(reply, "failed")
}

/// Rewrites a scripted completion as a `failed` or `incomplete` upstream terminal.
fn terminal_response(reply: MockResponse, status: &str) -> MockResponse {
    let MockResponse::Sse(body) = reply else { unreachable!() };
    let body = body
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter(|line| *line != "[DONE]")
        .fold(String::new(), |mut body, line| {
            let mut event: Value = serde_json::from_str(line).unwrap();
            if event["type"] == "response.completed" {
                event["type"] = json!(format!("response.{status}"));
                event["response"]["status"] = json!(status);
                if status == "failed" {
                    event["response"]["error"] = json!({"code":"server_error", "message":"Injected inference failure"});
                } else {
                    event["response"]["incomplete_details"] = json!({"reason":"max_output_tokens"});
                }
                event["response"]["usage"] = json!({"input_tokens":11, "output_tokens":2, "total_tokens":13});
            }
            writeln!(body, "data: {event}\n").unwrap();
            body
        });
    MockResponse::Sse(body)
}

/// An incomplete round already ran its tools and recorded its calls, so the calls stay admitted.
#[tokio::test]
async fn incomplete_child_round_keeps_its_client_call_pending() {
    for stream in [true, false] {
        let roots = Arc::new(AtomicUsize::new(0));
        let router = Router::new().route(
            "/v1/responses",
            post(move |Json(request): Json<Value>| {
                let roots = Arc::clone(&roots);
                async move {
                    let scripted = if request["input"].to_string().contains("You are a subagent") {
                        terminal_response(function_response(), "incomplete")
                    } else {
                        root_reply(roots.fetch_add(1, Ordering::SeqCst), "Do work")
                    };
                    reply(&request, scripted)
                }
            }),
        );
        let (model, upstream) = spawn_model(router).await;
        let (state, directory) = stored_state(&model).await;
        let (url, server) = spawn_gateway(state).await;
        let pool = create_pool_with_schema(Some(&format!(
            "sqlite://{}",
            directory.path().join("sessions.db").display()
        )))
        .await
        .unwrap();
        let body = client()
            .post(format!("{url}/v1/responses"))
            .json(&json!({"model":"test-model", "input":"Delegate work", "stream":stream,
                "tools":[{"type":"function", "name":"get_weather", "parameters":{"type":"object"}}],
                "multi_agent":{"enabled":true}}))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .text()
            .await
            .unwrap();
        let completed = if stream {
            assert_complete_response_items(&support::named_sse_events(body.lines())).clone()
        } else {
            serde_json::from_str(&body).unwrap()
        };
        let call = completed["output"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["call_id"] == "call_weather")
            .unwrap();
        assert_eq!(call["agent"]["agent_name"], "/root/worker");
        let id = completed["id"].as_str().unwrap();
        let tree = ResponseStore::new(pool)
            .get(id)
            .await
            .unwrap()
            .metadata
            .multi_agent_tree
            .unwrap();
        assert!(
            tree.client_calls
                .iter()
                .any(|call| call.call_id.as_str() == "call_weather"),
            "{tree:?}"
        );
        server.abort();
        upstream.abort();
    }
}

#[tokio::test]
async fn failed_child_round_keeps_a_recoverable_checkpoint() {
    let roots = Arc::new(AtomicUsize::new(0));
    let children = Arc::new(AtomicUsize::new(0));
    let router = Router::new().route(
        "/v1/responses",
        post({
            let roots = Arc::clone(&roots);
            move |Json(request): Json<Value>| {
                let roots = Arc::clone(&roots);
                let children = Arc::clone(&children);
                async move {
                    if request["input"].to_string().contains("You are a subagent") {
                        sse(if children.fetch_add(1, Ordering::SeqCst) == 0 {
                            failed_response(collaboration("get_weather", &json!({}), "failed_call"))
                        } else {
                            answer("Child recovered", "recovered")
                        })
                    } else {
                        let round = roots.fetch_add(1, Ordering::SeqCst);
                        if round == 2 {
                            tokio::time::sleep(Duration::from_millis(100)).await;
                        }
                        sse(root_reply(round, "Do work"))
                    }
                }
            }
        }),
    );
    let (model, upstream) = spawn_model(router).await;
    let (state, _directory) = stored_state(&model).await;
    let exec = Arc::clone(&state.exec_ctx);
    let (url, server) = spawn_gateway(state).await;
    let client = client();
    let events = create_stream(&client, &url, "Delegate work").await;
    let path = format!("{url}{PATH}/{}", session_id(&events));
    wait_idle(&client, &path).await;
    let children = read_json(client.get(format!("{path}/subagents"))).await;
    assert_eq!(children["data"][0]["usage"]["input_tokens"], 11);
    for _ in 0..3 {
        let before = roots.load(Ordering::SeqCst);
        client
            .post(format!("{path}/events"))
            .json(&input("Continue after failure"))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        wait_idle(&client, &path).await;
        assert!(
            roots.load(Ordering::SeqCst) > before,
            "Continuation must reach inference"
        );
        let turns = read_json(client.get(format!("{path}/turns"))).await;
        assert_eq!(turns["data"][0]["status"], "completed", "{turns}");
    }
    exec.agent_sessions.shutdown().await;
    server.abort();
    upstream.abort();
}

fn assert_complete_response_items(events: &[Value]) -> &Value {
    assert!(
        !events
            .iter()
            .any(|event| matches!(event["type"].as_str(), Some("error" | "response.failed"))),
        "{events:?}"
    );
    let completed = &events
        .iter()
        .find(|event| event["type"] == "response.completed")
        .expect("the root completes after the child's terminal response")["response"];
    let mut added = BTreeMap::new();
    let mut done = BTreeMap::new();
    for event in events {
        let items = match event["type"].as_str() {
            Some("response.output_item.added") => &mut added,
            Some("response.output_item.done") => &mut done,
            _ => continue,
        };
        let index = event["output_index"].as_u64().unwrap();
        assert!(
            items.insert(index, &event["item"]).is_none(),
            "duplicate lifecycle: {event}"
        );
    }
    assert_eq!(added.len(), done.len(), "every public item must finish: {events:?}");
    for (index, ((added_index, initial), (done_index, finished))) in added.iter().zip(&done).enumerate() {
        assert_eq!(*added_index, u64::try_from(index).unwrap(), "public indexes stay dense");
        assert_eq!(done_index, added_index);
        assert_eq!(finished["id"], initial["id"]);
        assert_eq!(completed["output"][index], **finished);
    }
    assert_eq!(completed["output"].as_array().unwrap().len(), done.len());
    completed
}

#[tokio::test]
async fn responses_failed_child_terminal_finishes_public_items_and_allows_continuation() {
    for (function_call, stream) in [(false, true), (true, true), (true, false)] {
        let roots = Arc::new(AtomicUsize::new(0));
        let children = Arc::new(AtomicUsize::new(0));
        let router = Router::new().route(
            "/v1/responses",
            post(move |Json(request): Json<Value>| {
                let roots = Arc::clone(&roots);
                let children = Arc::clone(&children);
                async move {
                    let scripted = if request["input"].to_string().contains("You are a subagent") {
                        if children.fetch_add(1, Ordering::SeqCst) == 0 {
                            failed_response(if function_call {
                                function_response()
                            } else {
                                answer("Child text before failure", "failed_text")
                            })
                        } else {
                            assert!(!request["input"].to_string().contains("call_weather"));
                            answer("Child recovered", "recovered")
                        }
                    } else {
                        root_reply(roots.fetch_add(1, Ordering::SeqCst), "Do work")
                    };
                    reply(&request, scripted)
                }
            }),
        );
        let (model, upstream) = spawn_model(router).await;
        let (state, directory) = stored_state(&model).await;
        let (url, server) = spawn_gateway(state).await;
        let pool = create_pool_with_schema(Some(&format!(
            "sqlite://{}",
            directory.path().join("sessions.db").display()
        )))
        .await
        .unwrap();
        let store = ResponseStore::new(pool);
        let client = client();
        let mut request = json!({"model":"test-model", "input":"Delegate work", "stream":stream,
            "tools":[{"type":"function", "name":"get_weather", "parameters":{"type":"object"}}],
            "multi_agent":{"enabled":true}});
        for (turn, expected) in ["Child text before failure", "Child recovered"].into_iter().enumerate() {
            let body = client
                .post(format!("{url}/v1/responses"))
                .json(&request)
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .text()
                .await
                .unwrap();
            let events = if stream {
                support::named_sse_events(body.lines())
            } else {
                Vec::new()
            };
            let completed = if stream {
                assert_complete_response_items(&events).clone()
            } else {
                serde_json::from_str(&body).unwrap()
            };
            let output = completed["output"].as_array().unwrap();
            if turn == 0 {
                assert_eq!(completed["usage"]["input_tokens"], 11);
            }
            if function_call && turn == 0 {
                let call = output.iter().find(|item| item["call_id"] == "call_weather").unwrap();
                assert_eq!(call["arguments"], r#"{"city":"Paris"}"#);
                assert_eq!(call["agent"]["agent_name"], "/root/worker");
                assert!(
                    !stream
                        || events
                            .iter()
                            .any(|event| event["type"] == "response.function_call_arguments.delta"
                                && event["delta"] == r#"{"city":"Paris"}"#)
                );
            } else {
                assert!(output.iter().any(|item| item["content"][0]["text"] == expected));
            }
            let id = completed["id"].as_str().unwrap();
            let snapshot = store.get_snapshot(id).await.unwrap().unwrap();
            assert_eq!(serde_json::to_value(snapshot.output).unwrap(), completed["output"]);
            let tree = store.get(id).await.unwrap().metadata.multi_agent_tree.unwrap();
            assert!(
                tree.client_calls.is_empty(),
                "failed inference must not admit client calls"
            );
            assert!(tree.agents.iter().all(|agent| {
                agent
                    .history
                    .iter()
                    .all(|item| !matches!(item, InputItem::FunctionCall(call) if call.call_id == "call_weather"))
            }));
            request["previous_response_id"] = completed["id"].clone();
            request["input"] = json!("Reuse the worker");
        }
        server.abort();
        upstream.abort();
    }
}
