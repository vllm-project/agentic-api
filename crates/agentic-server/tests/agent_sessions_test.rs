//! Managed Sessions use the same execution and canonical history as Responses.
mod common;
#[path = "agent_sessions_test/history_stores.rs"]
mod history_stores;
#[path = "agent_sessions_test/memory_stores.rs"]
mod memory_stores;
#[path = "agent_sessions/multi_agent.rs"]
mod multi_agent;
#[path = "../../agentic-server-core/tests/support/mod.rs"]
mod support;

use std::fmt::Write as _;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use agentic_core::executor::ExecutionContext;
use agentic_core::executor::modes::agent_sessions::SessionError;
use agentic_core::storage::{DbPool, create_pool_with_schema};
use agentic_core::types::agent_sessions::{AgentsRequestPayload, SessionSubagent};
use agentic_core::types::io::input::ResolvedFiles;
use agentic_core::types::request_response::{RequestPayload, UnsupportedParameterError};
use agentic_server::app::AppState;
use common::{spawn_gateway, test_config, test_state};
use http::StatusCode;
use serde_json::{Value, json};
use support::{MockResponse, MockServer, text_sse_response};

const PATH: &str = "/v1/agents/sessions";

fn reference(scenario: &str) -> Value {
    let fixture = match scenario {
        "lifecycle" | "history" | "initial-input" | "cross-api-history" | "compaction" => {
            include_str!("../../agentic-server-core/tests/cassettes/agent_sessions/sessions-lifecycle-openai.yaml")
        }
        "tools" | "tool-error" | "tools-cancel" | "tools-validation" | "tools-reconnect" | "responses-tools" => {
            include_str!("../../agentic-server-core/tests/cassettes/agent_sessions/sessions-tools-openai.yaml")
        }
        "validation" => {
            include_str!("../../agentic-server-core/tests/cassettes/agent_sessions/sessions-validation-openai.yaml")
        }
        name if name.starts_with("multi-agent") => return multi_agent::recorded_reference(scenario),
        _ => panic!("unknown reference scenario: {scenario}"),
    };
    let mut capture: Value = serde_yaml::from_str(fixture).unwrap();
    let turns = capture["turns"].as_array_mut().unwrap();
    turns.retain(|turn| turn["scenario"] == scenario);
    assert!(!turns.is_empty(), "missing reference scenario: {scenario}");
    capture
}

#[test]
fn agent_requests_use_the_responses_upstream_conversion() {
    let mut checked = 0;
    for scenario in ["lifecycle", "tools", "responses-tools"] {
        let capture = reference(scenario);
        for turn in capture["turns"].as_array().unwrap().iter().filter(|turn| {
            turn["request"]["path"] == PATH
                && turn["request"]["method"] == "POST"
                && turn["response"]["status_code"] == 201
        }) {
            let body = &turn["request"]["body"];
            let agents: AgentsRequestPayload = serde_json::from_value(body.clone()).unwrap();
            let request = RequestPayload::try_from(agents).unwrap();
            assert_eq!(serde_json::to_value(&request.input).unwrap(), body["input"]);
            assert!(request.previous_response_id.is_none());
            assert!(request.conversation.is_none());
            assert!(!request.store);
            let upstream = request.to_upstream_request(true, &ResolvedFiles::default()).unwrap();
            let upstream = serde_json::to_value(upstream).unwrap();
            assert_eq!(upstream["model"], body["agent"]["model"]);
            assert_eq!(upstream["instructions"], body["agent"]["instructions"]);
            assert_eq!(upstream["stream"], true);
            assert!(
                upstream["tools"]
                    .as_array()
                    .is_none_or(|tools| tools.iter().all(|tool| tool["type"] == "function"))
            );
            checked += 1;
        }
    }
    assert!(checked >= 4);
}

#[test]
fn session_history_routing_is_internal_to_the_gateway() {
    let external = json!({"model":"test-model", "input":"hello", "session_id":"sess_foreign"});
    let response: RequestPayload = serde_json::from_value(external).unwrap();
    assert!(response.session_id.is_none());
    assert_eq!(
        response.ensure_supported_parameters(None, false),
        Err(UnsupportedParameterError::UnknownParameter("session_id"))
    );
    assert!(response.to_upstream_request(true, &ResolvedFiles::default()).is_err());
    let external = json!({"agent":{"model":"test-model"}, "input":"hello", "session_id":"sess_foreign"});
    let agent: AgentsRequestPayload = serde_json::from_value(external).unwrap();
    assert!(agent.session_id.is_none());
    assert!(agent.validate().is_err());
    let mut admitted: AgentsRequestPayload = serde_json::from_value(json!({
        "agent":{"model":"test-model"}, "input":"hello"
    }))
    .unwrap();
    admitted.session_id = Some("sess_authorized".into());
    let request = RequestPayload::try_from(admitted).unwrap();
    assert_eq!(request.session_id.as_deref(), Some("sess_authorized"));
    assert!(serde_json::to_value(&request).unwrap().get("session_id").is_none());
    let upstream = request.to_upstream_request(true, &ResolvedFiles::default()).unwrap();
    assert!(serde_json::to_value(upstream).unwrap().get("session_id").is_none());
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

async fn read_json(request: reqwest::RequestBuilder) -> Value {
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
    // Public IDs deliberately sort in the opposite order to committed history.
    let model = MockServer::start_deque(vec![answer("OK", "z_first"), answer("violet", "a_second")]).await;
    let (state, directory) = stored_state(model.url()).await;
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
    assert_item_pagination(&client, &path, data).await;
    assert_session_storage(directory.path(), id, 4).await;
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

async fn assert_session_storage(directory: &Path, session: &str, item_count: i64) {
    let pool = create_pool_with_schema(Some(&format!("sqlite://{}", directory.join("sessions.db").display())))
        .await
        .unwrap();
    let sequences: Vec<i64> = sqlx::query_scalar("SELECT seq FROM items WHERE session_id = $1 ORDER BY seq")
        .bind(session)
        .fetch_all(pool.as_ref())
        .await
        .unwrap();
    assert_eq!(sequences, (0..item_count).collect::<Vec<_>>());
    let metadata: Vec<Option<String>> = sqlx::query_scalar(
        "SELECT execution_metadata FROM agent_session_turns WHERE session_id = $1 ORDER BY created_at, id",
    )
    .bind(session)
    .fetch_all(pool.as_ref())
    .await
    .unwrap();
    // Continuation reads only the latest checkpoint, so earlier turns do not retain one.
    let [None, Some(turn)] = metadata.as_slice() else {
        panic!("only the latest turn keeps its checkpoint: {metadata:?}");
    };
    let turn: Value = serde_json::from_str(turn).unwrap();
    assert_eq!(turn["model"], "test-model");
    assert!(turn["previous_response_id"].is_null());
    for table in ["responses", "conversations"] {
        let count: i64 = sqlx::query_scalar(&format!("SELECT COUNT(*) FROM {table}"))
            .fetch_one(pool.as_ref())
            .await
            .unwrap();
        assert_eq!(count, 0, "sessions do not create {table} resources");
    }
}

async fn assert_item_pagination(client: &reqwest::Client, path: &str, data: &[Value]) {
    for order in ["asc", "desc"] {
        let mut expected = data.iter().map(|item| item["id"].clone()).collect::<Vec<_>>();
        if order == "desc" {
            expected.reverse();
        }
        let first: Value = client
            .get(format!("{path}/items?order={order}&limit=2"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(first["has_more"], true);
        let after = first["last_id"].as_str().unwrap();
        let next: Value = client
            .get(format!("{path}/items?order={order}&limit=2&after={after}"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let actual = first["data"]
            .as_array()
            .unwrap()
            .iter()
            .chain(next["data"].as_array().unwrap())
            .map(|item| item["id"].clone())
            .collect::<Vec<_>>();
        assert_eq!(actual, expected, "{order} uses canonical sequence order");
        assert_eq!(next["has_more"], false);
    }
}

#[tokio::test]
async fn recorded_openai_validation_errors_match_gateway() {
    let model = MockServer::start_deque(vec![]).await;
    let (url, server) = spawn_gateway(test_state(&test_config(model.url())).await).await;
    let capture = reference("validation");
    let tool_capture = reference("responses-tools");
    let client = client();
    for turn in capture["turns"].as_array().unwrap().iter().chain(
        tool_capture["turns"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|turn| turn["response"]["status_code"] == 400),
    ) {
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
        "/v1/agents/history_stores".to_owned(),
        "/v1/agents/history_stores/histstore_missing".to_owned(),
        "/v1/agents/history_stores/histstore_missing/sessions".to_owned(),
        "/v1/agents/memory_stores".to_owned(),
        "/v1/agents/memory_stores/memstore_missing".to_owned(),
        "/v1/agents/memory_stores/memstore_missing/notes".to_owned(),
        "/v1/agents/memory_stores/memstore_missing/notes/note_missing".to_owned(),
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
    named_function_response("fc_weather", "call_weather", "get_weather", r#"{"city":"Paris"}"#)
}

fn named_function_response(id: &str, call_id: &str, name: &str, arguments: &str) -> MockResponse {
    let call = json!({"id":id, "type":"function_call", "call_id":call_id, "name":name, "arguments":arguments, "status":"completed"});
    let events = [
        json!({"type":"response.created", "response":{"id":"resp_tool", "status":"in_progress"}}),
        json!({"type":"response.output_item.added", "output_index":0, "item":{ "id":id, "type":"function_call", "call_id":call_id, "name":name, "arguments":"", "status":"in_progress"}}),
        json!({"type":"response.function_call_arguments.delta", "output_index":0, "item_id":id, "delta":arguments}),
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

#[tokio::test]
async fn waiting_client_tools_release_inference_capacity() {
    let mut replies: Vec<_> = (0..129).map(|_| function_response()).collect();
    replies.push(answer("OK", "capacity"));
    let model = MockServer::start_deque(replies).await;
    let (state, _directory) = stored_state(model.url()).await;
    let exec = Arc::clone(&state.exec_ctx);
    let (url, server) = spawn_gateway(state).await;
    let client = client();
    let mut request = reference("tools")["turns"][0]["request"]["body"].clone();
    request["agent"]["model"] = json!("test-model");
    for _ in 0..129 {
        let session: Value = client
            .post(format!("{url}{PATH}"))
            .json(&request)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        wait_action(&client, &format!("{url}{PATH}/{}", session["id"].as_str().unwrap())).await;
    }
    let session: Value = client
        .post(format!("{url}{PATH}"))
        .json(&json!({"agent":{"model":"test-model"},"input":"Reply OK."}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    wait_idle(&client, &format!("{url}{PATH}/{}", session["id"].as_str().unwrap())).await;
    assert_eq!(model.request_bodies().await.len(), 130);
    exec.agent_sessions.shutdown().await;
    server.abort();
}

#[tokio::test]
async fn compaction_compatibility_settings_match_openai() {
    let model = MockServer::start_deque(
        (0..8)
            .map(|index| answer("violet", &format!("compact_{index}")))
            .collect(),
    )
    .await;
    let (state, _directory) = stored_state(model.url()).await;
    let exec = Arc::clone(&state.exec_ctx);
    let (url, server) = spawn_gateway(state).await;
    let client = client();
    let capture = reference("compaction");
    for recorded in capture["turns"].as_array().unwrap().iter().filter(|turn| {
        turn["request"]["headers"]["x-run-id"]
            .as_str()
            .unwrap()
            .ends_with("-create")
    }) {
        let mut body = recorded["request"]["body"].clone();
        body["agent"]["model"] = json!("test-model");
        let response = client.post(format!("{url}{PATH}")).json(&body).send().await.unwrap();
        assert_eq!(
            u64::from(response.status().as_u16()),
            recorded["response"]["status_code"].as_u64().unwrap()
        );
        let session: Value = response.json().await.unwrap();
        if recorded["response"]["status_code"] == 400 {
            assert_eq!(session, recorded["response"]["body"]);
            continue;
        }
        assert_eq!(
            session["agent"]["compaction"],
            recorded["response"]["body"]["agent"]["compaction"]
        );
        let path = format!("{url}{PATH}/{}", session["id"].as_str().unwrap());
        wait_idle(&client, &path).await;
        client
            .post(format!("{path}/events"))
            .json(&input("What word?"))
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
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(items["data"].as_array().unwrap().len(), 4);
        assert_eq!(items["data"][3]["content"][0]["text"], "violet");
    }
    exec.agent_sessions.shutdown().await;
    server.abort();
}

async fn client_tool_case(capture: Value) {
    let model = MockServer::start_deque(vec![function_response(), answer("result received", "tool_final")]).await;
    let (state, directory) = stored_state(model.url()).await;
    let exec = Arc::clone(&state.exec_ctx);
    let (url, server) = spawn_gateway(state).await;
    let client = client();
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
        .find(|turn| turn["request"]["body"]["events"][0]["type"] == "agent.session.input.tool_result")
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
    assert_stored_session_items(directory.path(), session["id"].as_str().unwrap(), data).await;
    client.delete(&path).send().await.unwrap();
    exec.agent_sessions.shutdown().await;
    server.abort();
}

#[tokio::test]
async fn client_tool_continuation_matches_openai_and_retries_once() {
    client_tool_case(reference("tools")).await;
}

#[tokio::test]
async fn client_tool_failure_matches_openai_history() {
    client_tool_case(reference("tool-error")).await;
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
async fn metadata_over_a_limit_is_refused_on_create_and_update() {
    let model = MockServer::start_deque(vec![answer("OK", "limits")]).await;
    let (state, _directory) = stored_state(model.url()).await;
    let exec = Arc::clone(&state.exec_ctx);
    let create = |metadata: Value| {
        let request = json!({"agent":{"model":"test-model"},"input":"hello","metadata":metadata});
        let request = serde_json::from_value(request).unwrap();
        exec.agent_sessions
            .create("owner".into(), request, Arc::clone(&exec), http::HeaderMap::new())
    };
    let refused = create(json!({"k": 1})).await.err();
    let (session, _) = create(json!({"k": "v"})).await.unwrap();
    let update = serde_json::from_value(json!({"metadata": {"k": "v".repeat(513)}})).unwrap();
    let update = exec.agent_sessions.update("owner", &session.id, update).await.err();
    for (error, code) in [(refused, "invalid_type"), (update, "string_above_max_length")] {
        let Some(SessionError::Request(error)) = error else {
            panic!("expected a request error: {error:?}")
        };
        assert_eq!(error.code.as_deref(), Some(code));
        assert_eq!(error.param.as_deref(), Some("metadata.k"));
    }
    exec.agent_sessions.shutdown().await;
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

/// The memory recordings switch off a tool kind that the gateway does not have.
fn drop_unsupported_tool(agent: &mut Value) {
    if let Some(tools) = agent["tools"].as_array_mut() {
        tools.retain(|tool| tool["type"] != "programmatic_tool_calling");
    }
}

#[test]
fn provider_recordings_decode_into_the_typed_sessions_contract() {
    use agentic_core::types::agent_sessions::{SessionEvent, SessionItem, SessionResource, SessionTurn};
    let directory =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../agentic-server-core/tests/cassettes/agent_sessions");
    let mut resources = 0;
    let mut events = 0;
    for entry in std::fs::read_dir(directory).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|extension| extension != "yaml") {
            continue;
        }
        let capture: Value = serde_yaml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        for turn in capture["turns"].as_array().unwrap() {
            if !turn["request"]["path"].as_str().unwrap().starts_with(PATH) {
                continue;
            }
            let response = &turn["response"];
            let body = &response["body"];
            if body["object"] == "agent.session" {
                let mut session = body.clone();
                drop_unsupported_tool(&mut session["agent"]);
                serde_json::from_value::<SessionResource>(session).unwrap();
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
                        Some("agent.session.subagent") => {
                            serde_json::from_value::<SessionSubagent>(item.clone()).unwrap();
                        }
                        _ => {
                            let decoded = serde_json::from_value::<SessionItem>(item.clone()).unwrap();
                            assert_eq!(serde_json::to_value(decoded).unwrap(), *item, "{}", path.display());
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
                        let mut event: Value = serde_json::from_str(&json).unwrap();
                        if let Some(agent) = event.pointer_mut("/session/agent") {
                            drop_unsupported_tool(agent);
                        }
                        serde_json::from_value::<SessionEvent>(event)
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
async fn session_messages_copy_into_conversations_without_sharing_identity() {
    let model = MockServer::start_deque(vec![answer("OK", "cross_api"), answer("Remembered", "reference")]).await;
    let (state, _directory) = stored_state(model.url()).await;
    let exec = Arc::clone(&state.exec_ctx);
    let (url, server) = spawn_gateway(state).await;
    let client = client();
    let session = read_json(
        client
            .post(format!("{url}{PATH}"))
            .json(&json!({"agent":{"model":"test-model"},"input":"Remember session-cobalt."})),
    )
    .await;
    let path = format!("{url}{PATH}/{}", session["id"].as_str().unwrap());
    wait_idle(&client, &path).await;
    let items = read_json(client.get(format!("{path}/items?order=asc"))).await;
    let item = &items["data"][0];
    let message = json!({"id":item["id"],"type":"message","role":item["role"],"content":item["content"]});
    let conversation = read_json(
        client
            .post(format!("{url}/v1/conversations"))
            .json(&json!({"items":[message.clone()]})),
    )
    .await;
    let copied = read_json(client.get(format!(
        "{url}/v1/conversations/{}/items",
        conversation["id"].as_str().unwrap()
    )))
    .await;
    let copied = &copied["data"][0];
    assert_ne!(copied["id"], item["id"]);
    assert_eq!(copied["content"], item["content"]);
    assert_reference_errors(&client, &url, item, &conversation, copied).await;
    let recording = reference("cross-api-history");
    assert_eq!(model.request_bodies().await.len(), 1);
    let expected = recording["turns"]
        .as_array()
        .unwrap()
        .iter()
        .find(|turn| turn["request"]["headers"]["x-run-id"] == "conversation-message-id-in-session")
        .unwrap();
    let response = client
        .post(format!("{url}{PATH}"))
        .json(&json!({"agent":{"model":"test-model"},"input":[message]}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        u64::from(response.status().as_u16()),
        expected["response"]["status_code"].as_u64().unwrap()
    );
    assert_eq!(response.json::<Value>().await.unwrap(), expected["response"]["body"]);
    let referenced = client
        .post(format!("{url}/v1/responses"))
        .json(&json!({"model":"test-model","stream":true,"input":[{"type":"item_reference","id":copied["id"]}]}))
        .send()
        .await
        .unwrap();
    let status = referenced.status();
    let response_body = referenced.text().await.unwrap();
    assert_eq!(status, StatusCode::OK, "{response_body}");
    assert!(response_body.contains("response.completed"), "{response_body}");
    let requests = model.request_bodies().await;
    assert_eq!(requests.len(), 2);
    let lowered = requests[1].to_string();
    assert!(lowered.contains("Remember session-cobalt."));
    assert!(!lowered.contains("item_reference"));
    client
        .delete(format!(
            "{url}/v1/conversations/{}",
            conversation["id"].as_str().unwrap()
        ))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let remaining = read_json(client.get(format!("{path}/items?order=asc"))).await;
    assert_eq!(remaining, items);
    exec.agent_sessions.shutdown().await;
    server.abort();
}

async fn assert_reference_errors(
    client: &reqwest::Client,
    url: &str,
    item: &Value,
    conversation: &Value,
    copied: &Value,
) {
    let recording = reference("cross-api-history");
    for (name, target, body) in [
        (
            "session-reference-in-conversation",
            format!("{url}/v1/conversations/{}/items", conversation["id"].as_str().unwrap()),
            json!({"items":[{"type":"item_reference","id":item["id"]}]}),
        ),
        (
            "session-reference-in-responses",
            format!("{url}/v1/responses"),
            json!({"model":"test-model","input":[{"type":"item_reference","id":item["id"]}]}),
        ),
        (
            "conversation-reference-in-session",
            format!("{url}{PATH}"),
            json!({"agent":{"model":"test-model"},"input":[{"type":"item_reference","id":copied["id"]}]}),
        ),
    ] {
        let expected = recording["turns"]
            .as_array()
            .unwrap()
            .iter()
            .find(|turn| turn["request"]["headers"]["x-run-id"] == name)
            .unwrap();
        let mut expected_body = expected["response"]["body"].clone();
        if expected["response"]["status_code"] == 404 {
            let captured_id = expected["request"]["body"]
                .get("items")
                .or_else(|| expected["request"]["body"].get("input"))
                .unwrap()[0]["id"]
                .as_str()
                .unwrap();
            expected_body["error"]["message"] = json!(
                expected_body["error"]["message"]
                    .as_str()
                    .unwrap()
                    .replace(captured_id, item["id"].as_str().unwrap())
            );
        }
        let rejected = client.post(target).json(&body).send().await.unwrap();
        assert_eq!(
            u64::from(rejected.status().as_u16()),
            expected["response"]["status_code"].as_u64().unwrap(),
            "{name}"
        );
        assert_eq!(rejected.json::<Value>().await.unwrap(), expected_body, "{name}");
    }
}

#[tokio::test]
async fn cancelled_function_call_matches_openai_and_allows_a_new_turn() {
    let model = MockServer::start_deque(vec![function_response(), answer("OK", "after_cancel")]).await;
    let (state, directory) = stored_state(model.url()).await;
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
    assert_no_stored_tool_outputs(directory.path(), session["id"].as_str().unwrap()).await;
    let requests = model.request_bodies().await;
    assert_eq!(requests.len(), 2);
    assert!(
        requests[1]["input"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["type"] == "function_call_output" && item["call_id"] == actual["call_id"])
    );
    client.delete(&path).send().await.unwrap();
    exec.agent_sessions.shutdown().await;
    server.abort();
}

#[tokio::test]
async fn optional_tool_result_fields_match_recorded_openai_acceptance_and_history() {
    let capture = reference("tools-validation");
    let mut case = Vec::new();
    let mut cases = 0;
    for turn in capture["turns"].as_array().unwrap() {
        case.push(turn.clone());
        if turn["request"]["method"] == "DELETE" {
            client_tool_case(json!({"turns": std::mem::take(&mut case)})).await;
            cases += 1;
        }
    }
    assert_eq!(cases, 8);
    assert!(case.is_empty());
}

#[tokio::test]
async fn rejected_creation_does_not_leave_a_session_turn_or_history() {
    let model = MockServer::start_deque(vec![]).await;
    let (mut state, directory) = stored_state(model.url()).await;
    Arc::get_mut(&mut state.exec_ctx)
        .unwrap()
        .responses_config
        .max_stream_event_bytes = 1024;
    let exec = Arc::clone(&state.exec_ctx);
    let (url, server) = spawn_gateway(state).await;
    let response = client()
        .post(format!("{url}{PATH}"))
        .json(&json!({"agent":{"model":"test-model","instructions":"x".repeat(2048)},"environment":{"type":"none"},"input":"hello","stream":true}))
        .send().await.unwrap();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let pool = agentic_core::storage::create_pool_with_schema(Some(&format!(
        "sqlite://{}",
        directory.path().join("sessions.db").display()
    )))
    .await
    .unwrap();
    for table in [
        "agent_sessions",
        "agent_session_turns",
        "items",
        "conversations",
        "responses",
    ] {
        let count: i64 = sqlx::query_scalar(&format!("SELECT COUNT(*) FROM {table}"))
            .fetch_one(pool.as_ref())
            .await
            .unwrap();
        assert_eq!(count, 0, "failed creation left data in {table}");
    }
    assert!(model.request_bodies().await.is_empty());
    exec.agent_sessions.shutdown().await;
    server.abort();
}

async fn assert_no_stored_tool_outputs(directory: &Path, session: &str) {
    let pool = create_pool_with_schema(Some(&format!("sqlite://{}", directory.join("sessions.db").display())))
        .await
        .unwrap();
    let stored: Vec<String> = sqlx::query_scalar("SELECT data FROM items WHERE session_id = $1")
        .bind(session)
        .fetch_all(pool.as_ref())
        .await
        .unwrap();
    assert!(
        stored
            .iter()
            .all(|item| { serde_json::from_str::<Value>(item).unwrap()["type"] != "function_call_output" }),
        "cancellation must not persist an invented client tool result"
    );
}

async fn assert_stored_session_items(directory: &Path, session: &str, expected: &[Value]) {
    let pool = create_pool_with_schema(Some(&format!("sqlite://{}", directory.join("sessions.db").display())))
        .await
        .unwrap();
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT metadata, data FROM items WHERE session_id = $1 AND session_visibility = 'published' ORDER BY seq",
    )
    .bind(session)
    .fetch_all(pool.as_ref())
    .await
    .unwrap();
    assert_eq!(rows.len(), expected.len());
    for ((metadata, data), expected) in rows.into_iter().zip(expected) {
        // A session row stores the canonical item; only a failed call or result adds its failure to the metadata.
        let metadata: Value = serde_json::from_str(&metadata).unwrap();
        assert!(matches!(metadata["kind"].as_str(), Some("input" | "output")));
        assert_eq!(metadata.get("failed").is_some(), expected["status"] == "failed");
        let data: Value = serde_json::from_str(&data).unwrap();
        assert_eq!((&data["type"], &data["id"]), (&expected["type"], &expected["id"]));
    }
}

#[tokio::test]
async fn restarted_gateway_recovers_interrupted_work_and_preserves_waiting_tools() {
    for interrupted in [false, true] {
        let model = MockServer::start_deque(vec![function_response(), answer("Recovered", "recovered")]).await;
        let (state, directory) = stored_state(model.url()).await;
        let old_exec = Arc::clone(&state.exec_ctx);
        let (url, old_server) = spawn_gateway(state).await;
        let client = client();
        let capture = reference("tools-reconnect");
        let mut body = capture["turns"][0]["request"]["body"].clone();
        body["agent"]["model"] = json!("test-model");
        let session = read_json(client.post(format!("{url}{PATH}")).json(&body)).await;
        let id = session["id"].as_str().unwrap();
        let old_path = format!("{url}{PATH}/{id}");
        let waiting = wait_action(&client, &old_path).await;
        let action = &waiting["required_actions"][0];
        let db_url = format!("sqlite://{}", directory.path().join("sessions.db").display());
        let pool = create_pool_with_schema(Some(&db_url)).await.unwrap();
        let mut config = test_config(model.url());
        config.db_url = Some(db_url.clone());
        let observer = ExecutionContext::from_config(&config).await.unwrap();
        let still_waiting = wait_action(&client, &old_path).await;
        assert_eq!(still_waiting["required_actions"], waiting["required_actions"]);
        assert_eq!(model.request_bodies().await.len(), 1);
        observer.agent_sessions.shutdown().await;
        expire_session_owner(&pool, id, interrupted).await;
        old_server.abort();
        let mut fresh = test_state(&config).await;
        fresh.exec_ctx = Arc::new(ExecutionContext::from_config(&config).await.unwrap());
        let new_exec = Arc::clone(&fresh.exec_ctx);
        let (url, server) = spawn_gateway(fresh).await;
        let path = format!("{url}{PATH}/{id}");
        let recovered = read_json(client.get(&path)).await;
        if interrupted {
            assert_eq!(recovered["status"], "idle");
            let turns = read_json(client.get(format!("{path}/turns"))).await;
            assert_eq!(turns["data"][0]["status"], "failed");
            assert_eq!(turns["data"][0]["error"]["code"], "internal_error");
            client
                .post(format!("{path}/events"))
                .json(&input("Continue without calling tools."))
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap();
        } else {
            assert_eq!(recovered["status"], "requires_action");
            assert_eq!(recovered["required_actions"], waiting["required_actions"]);
            let event = json!({"events":[{"type":"agent.session.input.tool_result","call_id":action["call_id"],"turn_id":action["turn_id"],"success":true,"output":"Sunny, 20 C"}]});
            for _ in 0..2 {
                assert_eq!(
                    client
                        .post(format!("{path}/events"))
                        .header("Idempotency-Key", "recovered-result")
                        .json(&event)
                        .send()
                        .await
                        .unwrap()
                        .status(),
                    StatusCode::ACCEPTED
                );
            }
        }
        wait_idle(&client, &path).await;
        let turns = read_json(client.get(format!("{path}/turns?order=asc"))).await;
        assert_eq!(turns["data"].as_array().unwrap().len(), if interrupted { 2 } else { 1 });
        assert_eq!(turns["data"].as_array().unwrap().last().unwrap()["status"], "completed");
        if !interrupted {
            assert_eq!(turns["data"][0]["id"], action["turn_id"]);
        }
        let requests = model.request_bodies().await;
        assert_eq!(requests.len(), 2, "recovery must not repeat the function call");
        if interrupted {
            assert!(
                requests[1]
                    .to_string()
                    .contains("Function call ended without a result.")
            );
        }
        old_exec.agent_sessions.shutdown().await;
        let stable = read_json(client.get(format!("{path}/turns?order=asc"))).await;
        assert_eq!(stable, turns, "the stopped owner must not overwrite recovered turns");
        client.delete(&path).send().await.unwrap().error_for_status().unwrap();
        new_exec.agent_sessions.shutdown().await;
        server.abort();
    }
}

async fn expire_session_owner(pool: &DbPool, id: &str, interrupted: bool) {
    if interrupted {
        sqlx::query("UPDATE agent_sessions SET status = 'in_progress' WHERE id = $1")
            .bind(id)
            .execute(pool)
            .await
            .unwrap();
        sqlx::query(
            "UPDATE agent_session_turns SET status = 'in_progress' WHERE session_id = $1 AND completed_at IS NULL",
        )
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    }
    sqlx::query("UPDATE agent_sessions SET lease_expires_at = 0 WHERE id = $1")
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
}
