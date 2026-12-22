//! Managed Sessions use the same execution and canonical history as Responses.
mod common;
#[path = "../../agentic-server-core/tests/support/mod.rs"]
mod support;

use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Duration;

use agentic_core::executor::ExecutionContext;
use agentic_server::app::AppState;
use common::{spawn_gateway, test_config, test_state};
use http::StatusCode;
use serde_json::{Value, json};
use support::{MockResponse, MockServer, text_sse_response};

const PATH: &str = "/v1/agents/sessions";

fn reference(scenario: &str) -> Value {
    let fixture = match scenario {
        "lifecycle" | "history" | "initial-input" => {
            include_str!("../../agentic-server-core/tests/cassettes/agent_sessions/sessions-lifecycle-openai.yaml")
        }
        "tools" | "tool-error" | "tools-cancel" => {
            include_str!("../../agentic-server-core/tests/cassettes/agent_sessions/sessions-tools-openai.yaml")
        }
        "validation" => {
            include_str!("../../agentic-server-core/tests/cassettes/agent_sessions/sessions-validation-openai.yaml")
        }
        _ => panic!("unknown reference scenario: {scenario}"),
    };
    let mut capture: Value = serde_yaml::from_str(fixture).unwrap();
    let turns = capture["turns"].as_array_mut().unwrap();
    turns.retain(|turn| turn["scenario"] == scenario);
    assert!(!turns.is_empty(), "missing reference scenario: {scenario}");
    capture
}

async fn stored_state(model: &str) -> (AppState, tempfile::TempDir) {
    let directory = tempfile::tempdir().unwrap();
    let mut config = test_config(model);
    config.db_url = Some(format!("sqlite://{}", directory.path().join("sessions.db").display()));
    let mut state = test_state(&config).await;
    state.exec_ctx = Arc::new(ExecutionContext::from_config(&config).await.unwrap());
    (state, directory)
}

fn client() -> reqwest::Client {
    let _ = tracing_subscriber::fmt()
        .with_env_filter("warn")
        .with_test_writer()
        .try_init();
    let mut headers = http::HeaderMap::new();
    headers.insert("authorization", http::HeaderValue::from_static("Bearer test-key"));
    reqwest::Client::builder()
        .default_headers(headers)
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap()
}

fn input(text: &str) -> Value {
    json!({"events":[{"type":"agent.session.input.message","input":[{"role":"user","content":[{"type":"input_text","text":text}]}]}]})
}

async fn wait_idle(client: &reqwest::Client, path: &str) -> Value {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let session: Value = client
                .get(path)
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .json()
                .await
                .unwrap();
            if session["status"] == "idle" {
                return session;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("session becomes idle")
}

fn answer(text: &str, suffix: &str) -> MockResponse {
    let MockResponse::Sse(body) = text_sse_response(text) else {
        unreachable!()
    };
    MockResponse::Sse(body.replace("msg_upstream_final", &format!("msg_{suffix}")))
}

#[tokio::test]
async fn lifecycle_continuation_and_history_share_responses_storage() {
    let model = MockServer::start_deque(vec![answer("OK", "first"), answer("violet", "second")]).await;
    let (state, _directory) = stored_state(model.url()).await;
    let exec = Arc::clone(&state.exec_ctx);
    let (url, server) = spawn_gateway(state).await;
    let client = client();
    let response = client
        .post(format!("{url}{PATH}"))
        .json(&json!({"agent":{"model":"test-model"},"environment":{"type":"none"},"input":"Remember violet."}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let session: Value = response.json().await.unwrap();
    let id = session["id"].as_str().unwrap();
    let path = format!("{url}{PATH}/{id}");
    wait_idle(&client, &path).await;
    let response = client
        .post(format!("{path}/events"))
        .json(&input("What word?"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    assert!(response.bytes().await.unwrap().is_empty());
    wait_idle(&client, &path).await;
    let items: Value = client
        .get(format!("{path}/items?order=asc"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let data = items["data"].as_array().unwrap();
    assert_eq!(data.len(), 4, "{items}");
    assert_eq!(data[1]["content"][0]["text"], "OK");
    assert_eq!(data[3]["content"][0]["text"], "violet");
    assert_ne!(data[0]["turn_id"], data[2]["turn_id"]);
    let requests = model.request_bodies().await;
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1]["input"].as_array().unwrap().len(), 3, "{}", requests[1]);
    let turns: Value = client
        .get(format!("{path}/turns"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        turns["data"]
            .as_array()
            .unwrap()
            .iter()
            .all(|turn| turn["status"] == "completed")
    );
    let reference = reference("lifecycle");
    for recorded in reference["turns"].as_array().unwrap().iter().filter(|recorded| {
        recorded["request"]["headers"]["x-run-id"]
            .as_str()
            .is_some_and(|step| step.starts_with("update-tools"))
    }) {
        let response = client
            .post(&path)
            .json(&recorded["request"]["body"])
            .send()
            .await
            .unwrap();
        assert_eq!(
            u64::from(response.status().as_u16()),
            recorded["response"]["status_code"]
        );
        let actual: Value = response.json().await.unwrap();
        if actual.get("error").is_some_and(|error| !error.is_null()) {
            assert_eq!(actual, recorded["response"]["body"]);
        } else {
            assert_eq!(actual["agent"]["tools"], recorded["response"]["body"]["agent"]["tools"]);
        }
    }
    for _ in 0..2 {
        assert_eq!(client.delete(&path).send().await.unwrap().status(), StatusCode::OK);
    }
    assert_eq!(client.get(&path).send().await.unwrap().status(), StatusCode::NOT_FOUND);
    exec.agent_sessions.shutdown().await;
    server.abort();
}

#[tokio::test]
async fn recorded_openai_validation_errors_match_gateway() {
    let model = MockServer::start_deque(vec![]).await;
    let (url, server) = spawn_gateway(test_state(&test_config(model.url())).await).await;
    let capture = reference("validation");
    let client = client();
    for turn in capture["turns"].as_array().unwrap() {
        let request = &turn["request"];
        let path = format!("{url}{}", request["path"].as_str().unwrap());
        let builder = client.request(request["method"].as_str().unwrap().parse().unwrap(), &path);
        let builder = if request["method"] == "POST" {
            builder.json(&request["body"])
        } else {
            builder.query(&request["query_params"])
        };
        let response = builder.send().await.unwrap();
        assert_eq!(
            u64::from(response.status().as_u16()),
            turn["response"]["status_code"].as_u64().unwrap()
        );
        let body: Value = response.json().await.unwrap();
        assert_eq!(body, turn["response"]["body"], "{}", request["headers"]["x-run-id"]);
    }
    assert!(model.request_bodies().await.is_empty());
    server.abort();
}

#[tokio::test]
async fn streaming_delivery_uses_session_events_and_persists_after_disconnect() {
    let model = MockServer::start_deque(vec![answer("completed after disconnect", "disconnect")]).await;
    let (state, _directory) = stored_state(model.url()).await;
    let exec = Arc::clone(&state.exec_ctx);
    let (url, server) = spawn_gateway(state).await;
    let client = client();
    let mut response = client.post(format!("{url}{PATH}")).json(&json!({"agent":{"model":"test-model"},"environment":{"type":"none"},"input":"Hello","stream":true,"stream_options":{"include_obfuscation":false}})).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    assert!(
        response.headers()["content-type"]
            .to_str()
            .unwrap()
            .starts_with("text/event-stream")
    );
    let mut received = String::new();
    let id = loop {
        received.push_str(std::str::from_utf8(&response.chunk().await.unwrap().unwrap()).unwrap());
        if let Some(event) = support::named_sse_events(received.lines())
            .into_iter()
            .find(|event| event["type"] == "agent.session.created")
        {
            break event["session"]["id"].as_str().unwrap().to_owned();
        }
    };
    drop(response);
    let path = format!("{url}{PATH}/{id}");
    wait_idle(&client, &path).await;
    let items: Value = client
        .get(format!("{path}/items?order=asc"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(items["data"][1]["content"][0]["text"], "completed after disconnect");
    client.delete(&path).send().await.unwrap();
    exec.agent_sessions.shutdown().await;
    server.abort();
}

#[tokio::test]
async fn sessions_routes_require_configured_authentication() {
    let (model, upstream) = common::spawn_mock_llm().await;
    let (state, _directory) = stored_state(&model).await;
    let (url, server) = spawn_gateway(state).await;
    let anonymous = reqwest::Client::new();
    for path in [
        PATH.to_owned(),
        format!("{PATH}/sess_missing"),
        format!("{PATH}/sess_missing/events"),
        format!("{PATH}/sess_missing/turns"),
        format!("{PATH}/sess_missing/items"),
    ] {
        assert_eq!(
            anonymous.get(format!("{url}{path}")).send().await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
    }
    server.abort();
    upstream.abort();
}

fn function_response() -> MockResponse {
    let call = json!({"id":"fc_weather", "type":"function_call", "call_id":"call_weather", "name":"get_weather", "arguments":"{\"city\":\"Paris\"}", "status":"completed"});
    let events = [
        json!({"type":"response.created", "response":{"id":"resp_tool", "status":"in_progress"}}),
        json!({"type":"response.output_item.added", "output_index":0, "item":{ "id":"fc_weather", "type":"function_call", "call_id":"call_weather", "name":"get_weather", "arguments":"", "status":"in_progress"}}),
        json!({"type":"response.function_call_arguments.delta", "output_index":0, "item_id":"fc_weather", "delta":"{\"city\":\"Paris\"}"}),
        json!({"type":"response.output_item.done", "output_index":0, "item":call}),
        json!({"type":"response.completed", "response":{"id":"resp_tool", "status":"completed", "output":[call]}}),
    ];
    MockResponse::Sse(events.iter().fold(String::new(), |mut body, event| {
        write!(body, "data: {event}\n\n").unwrap();
        body
    }))
}

async fn wait_action(client: &reqwest::Client, path: &str) -> Value {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let session: Value = client.get(path).send().await.unwrap().json().await.unwrap();
            if session["status"] == "requires_action" {
                return session;
            }
            assert_ne!(session["status"], "idle", "tool turn failed: {session}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap()
}

async fn client_tool_case(failed: bool) {
    let model = MockServer::start_deque(vec![function_response(), answer("result received", "tool_final")]).await;
    let (state, _directory) = stored_state(model.url()).await;
    let exec = Arc::clone(&state.exec_ctx);
    let (url, server) = spawn_gateway(state).await;
    let client = client();
    let capture = reference(if failed { "tool-error" } else { "tools" });
    let mut request = capture["turns"][0]["request"]["body"].clone();
    request["agent"]["model"] = json!("test-model");
    let response = client.post(format!("{url}{PATH}")).json(&request).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let session: Value = response.json().await.unwrap();
    let path = format!("{url}{PATH}/{}", session["id"].as_str().unwrap());
    let waiting = wait_action(&client, &path).await;
    let action = &waiting["required_actions"][0];
    assert_eq!(action["name"], "get_weather");
    assert_eq!(action["arguments"], json!({"city":"Paris"}));
    let pending: Value = client
        .get(format!("{path}/items"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(pending["data"].as_array().unwrap().len(), 1);
    let mut event = capture["turns"]
        .as_array()
        .unwrap()
        .iter()
        .find(|turn| turn["request"]["headers"]["x-run-id"] == "tool-result")
        .unwrap()["request"]["body"]
        .clone();
    event["events"][0]["call_id"] = action["call_id"].clone();
    event["events"][0]["turn_id"] = action["turn_id"].clone();
    let submit = || {
        client
            .post(format!("{path}/events"))
            .header("Idempotency-Key", "tool-retry")
            .json(&event)
    };
    assert_eq!(submit().send().await.unwrap().status(), StatusCode::ACCEPTED);
    wait_idle(&client, &path).await;
    assert_eq!(
        submit().send().await.unwrap().status(),
        StatusCode::ACCEPTED,
        "retry after completion is still acknowledged"
    );
    let items: Value = client
        .get(format!("{path}/items?order=asc"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let data = items["data"].as_array().unwrap();
    let expected = &capture["turns"]
        .as_array()
        .unwrap()
        .iter()
        .find(|turn| turn["request"]["headers"]["x-run-id"] == "completed-items")
        .unwrap()["response"]["body"]["data"];
    for kind in ["function_call", "function_call_output"] {
        let actual = data.iter().find(|item| item["type"] == kind).unwrap();
        let reference = expected
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["type"] == kind)
            .unwrap();
        for field in ["status", "output", "error", "name", "arguments"] {
            assert_eq!(actual[field], reference[field], "{kind}.{field}");
        }
        assert_eq!(actual["turn_id"], action["turn_id"]);
    }
    assert_eq!(data.len(), 4);
    assert_eq!(data[3]["turn_id"], action["turn_id"]);
    let requests = model.request_bodies().await;
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1]["input"][2]["type"], "function_call_output");
    client.delete(&path).send().await.unwrap();
    exec.agent_sessions.shutdown().await;
    server.abort();
}

#[tokio::test]
async fn client_tool_continuation_matches_openai_and_retries_once() {
    client_tool_case(false).await;
}

#[tokio::test]
async fn client_tool_failure_matches_openai_history() {
    client_tool_case(true).await;
}

#[tokio::test]
async fn owner_checks_cover_mutation_history_and_live_events() {
    let model = MockServer::start_deque(vec![answer("OK", "owned")]).await;
    let (state, _directory) = stored_state(model.url()).await;
    let exec = state.exec_ctx;
    let request = serde_json::from_value(json!({"agent":{"model":"test-model"},"input":"hello"})).unwrap();
    let (session, _) = exec
        .agent_sessions
        .create("owner".into(), request, Arc::clone(&exec), http::HeaderMap::new())
        .await
        .unwrap();
    let id = &session.id;
    assert!(exec.agent_sessions.retrieve("other", id).await.is_err());
    assert!(exec.agent_sessions.items("other", id).await.is_err());
    assert!(exec.agent_sessions.turns("other", id).await.is_err());
    assert!(exec.agent_sessions.subscribe("other", id, 4096).await.is_err());
    assert!(
        exec.agent_sessions
            .update("other", id, serde_json::from_value(json!({"metadata":{}})).unwrap())
            .await
            .is_err()
    );
    assert!(exec.agent_sessions.delete("other", id).await.is_err());
    assert!(exec.agent_sessions.list("other").await.unwrap().is_empty());
    assert_eq!(exec.agent_sessions.list("owner").await.unwrap().len(), 1);
    let mut events = exec.agent_sessions.subscribe("owner", id, 4096).await.unwrap();
    exec.agent_sessions.shutdown().await;
    assert!(
        tokio::time::timeout(Duration::from_secs(1), async { while events.next().await.is_some() {} })
            .await
            .is_ok()
    );
    exec.agent_sessions.delete("owner", id).await.unwrap();
}

#[tokio::test]
async fn initial_context_is_used_but_only_new_messages_are_public() {
    let model = MockServer::start_deque(vec![answer("Sunny, 20 C", "history"), answer("20 C", "history_next")]).await;
    let (state, _directory) = stored_state(model.url()).await;
    let exec = Arc::clone(&state.exec_ctx);
    let (url, server) = spawn_gateway(state).await;
    let client = client();
    let capture = reference("history");
    let mut body = capture["turns"][0]["request"]["body"].clone();
    body["agent"]["model"] = json!("test-model");
    let session: Value = client
        .post(format!("{url}{PATH}"))
        .json(&body)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let path = format!("{url}{PATH}/{}", session["id"].as_str().unwrap());
    wait_idle(&client, &path).await;
    for captured in capture["turns"].as_array().unwrap().iter().filter(|turn| {
        matches!(
            turn["request"]["headers"]["x-run-id"].as_str(),
            Some("missing-role" | "string-content")
        )
    }) {
        let response = client
            .post(format!("{path}/events"))
            .json(&captured["request"]["body"])
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(response.json::<Value>().await.unwrap(), captured["response"]["body"]);
    }
    let items: Value = client
        .get(format!("{path}/items?order=asc"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(items["data"].as_array().unwrap().len(), 2);
    assert_eq!(
        items["data"][0]["content"],
        capture["turns"][1]["response"]["body"]["data"][0]["content"]
    );
    let requests = model.request_bodies().await;
    assert_eq!(requests[0]["input"].as_array().unwrap().len(), 6);
    assert_eq!(requests[0]["input"][3]["type"], "function_call");
    assert_eq!(requests[0]["input"][4]["type"], "function_call_output");
    client
        .post(format!("{path}/events"))
        .json(&input("Repeat temperature"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    wait_idle(&client, &path).await;
    let requests = model.request_bodies().await;
    assert_eq!(requests[1]["input"].as_array().unwrap().len(), 8);
    client.delete(&path).send().await.unwrap();
    exec.agent_sessions.shutdown().await;
    server.abort();
}

#[tokio::test]
async fn consecutive_initial_users_merge_like_openai() {
    let model = MockServer::start_deque(vec![answer("OK", "merged")]).await;
    let (state, _directory) = stored_state(model.url()).await;
    let exec = Arc::clone(&state.exec_ctx);
    let (url, server) = spawn_gateway(state).await;
    let client = client();
    let capture = reference("initial-input");
    let turns = capture["turns"].as_array().unwrap();
    for label in ["empty", "two-users"] {
        let turn = turns
            .iter()
            .find(|turn| turn["request"]["headers"]["x-run-id"] == label)
            .unwrap();
        let mut request = turn["request"]["body"].clone();
        request["agent"]["model"] = json!("test-model");
        let response = client.post(format!("{url}{PATH}")).json(&request).send().await.unwrap();
        assert_eq!(
            u64::from(response.status().as_u16()),
            turn["response"]["status_code"].as_u64().unwrap()
        );
        let body: Value = response.json().await.unwrap();
        if label == "empty" {
            assert_eq!(body, turn["response"]["body"]);
            continue;
        }
        let path = format!("{url}{PATH}/{}", body["id"].as_str().unwrap());
        wait_idle(&client, &path).await;
        let items: Value = client
            .get(format!("{path}/items?order=asc"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let expected = turns
            .iter()
            .find(|turn| turn["request"]["headers"]["x-run-id"] == "two-users-items")
            .unwrap();
        assert_eq!(
            items["data"][0]["content"],
            expected["response"]["body"]["data"][0]["content"]
        );
        assert_eq!(items["data"].as_array().unwrap().len(), 2);
        client.delete(&path).send().await.unwrap();
    }
    exec.agent_sessions.shutdown().await;
    server.abort();
}

#[test]
fn openai_recordings_decode_into_the_typed_sessions_contract() {
    use agentic_core::types::agent_sessions::{SessionEvent, SessionItem, SessionResource, SessionTurn};
    let directory =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../agentic-server-core/tests/cassettes/agent_sessions");
    let mut resources = 0;
    let mut events = 0;
    for entry in std::fs::read_dir(directory).unwrap() {
        let path = entry.unwrap().path();
        if !path.to_string_lossy().ends_with("-openai.yaml") {
            continue;
        }
        let capture: Value = serde_yaml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        for turn in capture["turns"].as_array().unwrap() {
            let response = &turn["response"];
            let body = &response["body"];
            if body["object"] == "agent.session" {
                serde_json::from_value::<SessionResource>(body.clone()).unwrap();
                resources += 1;
            }
            if body["object"] == "agent.session.turn" {
                serde_json::from_value::<SessionTurn>(body.clone()).unwrap();
            }
            if let Some(data) = body["data"].as_array() {
                for item in data {
                    match item["object"].as_str() {
                        Some("agent.session") => {
                            serde_json::from_value::<SessionResource>(item.clone()).unwrap();
                        }
                        Some("agent.session.turn") => {
                            serde_json::from_value::<SessionTurn>(item.clone()).unwrap();
                        }
                        _ => {
                            serde_json::from_value::<SessionItem>(item.clone()).unwrap();
                        }
                    }
                }
            }
            if let Some(lines) = response["sse"].as_array() {
                for line in lines {
                    if let Some(json) = line
                        .as_str()
                        .and_then(|line| line.strip_prefix("data: {"))
                        .map(|line| format!("{{{line}"))
                    {
                        serde_json::from_str::<SessionEvent>(&json)
                            .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
                        events += 1;
                    }
                }
            }
        }
    }
    assert!(resources > 10);
    assert!(events > 50);
}

#[tokio::test]
async fn cancelled_function_call_matches_openai_and_allows_a_new_turn() {
    let model = MockServer::start_deque(vec![function_response(), answer("OK", "after_cancel")]).await;
    let (state, _directory) = stored_state(model.url()).await;
    let exec = Arc::clone(&state.exec_ctx);
    let (url, server) = spawn_gateway(state).await;
    let client = client();
    let capture = reference("tools-cancel");
    let step = |name: &str| {
        capture["turns"]
            .as_array()
            .unwrap()
            .iter()
            .find(|turn| turn["request"]["headers"]["x-run-id"] == name)
            .unwrap()
    };
    let mut create = step("create")["request"]["body"].clone();
    create["agent"]["model"] = json!("test-model");
    let session: Value = client
        .post(format!("{url}{PATH}"))
        .json(&create)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let path = format!("{url}{PATH}/{}", session["id"].as_str().unwrap());
    wait_action(&client, &path).await;
    client
        .post(format!("{path}/events"))
        .json(&step("cancel")["request"]["body"])
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    wait_idle(&client, &path).await;
    let items: Value = client
        .get(format!("{path}/items?order=asc"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let actual = items["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["type"] == "function_call")
        .unwrap();
    let expected = step("cancelled-items")["response"]["body"]["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["type"] == "function_call")
        .unwrap();
    assert_eq!(actual["status"], expected["status"]);
    assert!(
        !items["data"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["type"] == "function_call_output")
    );
    client
        .post(format!("{path}/events"))
        .json(&step("followup")["request"]["body"])
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    wait_idle(&client, &path).await;
    let turns: Value = client
        .get(format!("{path}/turns"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(turns["data"][0]["status"], "completed", "{turns}");
    assert_eq!(turns["data"][1]["status"], "cancelled");
    let requests = model.request_bodies().await;
    assert_eq!(requests.len(), 2);
    assert!(
        requests[1]["input"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["type"] == "function_call_output" && item["call_id"] == "call_weather")
    );
    client.delete(&path).send().await.unwrap();
    exec.agent_sessions.shutdown().await;
    server.abort();
}
