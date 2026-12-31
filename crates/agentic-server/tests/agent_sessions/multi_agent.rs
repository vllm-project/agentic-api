//! Provider-backed request validation and live gateway coordination/persistence coverage.

#[path = "multi_agent/recovery.rs"]
mod recovery;
#[path = "multi_agent/review.rs"]
mod review;

use super::*;
use agentic_core::storage::ResponseMetadata;
use agentic_core::types::agent_sessions::{SessionItem, SessionResource, SessionSubagent, SessionTurn};
use axum::{Json, Router, response::IntoResponse, routing::post};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::task::JoinHandle;

const OPENAI: [&str; 4] = [
    include_str!(
        "../../../agentic-server-core/tests/cassettes/agent_sessions/sessions-multi-agent-lifecycle-openai.yaml"
    ),
    include_str!(
        "../../../agentic-server-core/tests/cassettes/agent_sessions/sessions-multi-agent-client-actions-openai.yaml"
    ),
    include_str!("../../../agentic-server-core/tests/cassettes/agent_sessions/sessions-multi-agent-tools-openai.yaml"),
    include_str!(
        "../../../agentic-server-core/tests/cassettes/agent_sessions/sessions-multi-agent-coordination-openai.yaml"
    ),
];
const GATEWAY: [&str; 4] = [
    include_str!(
        "../../../agentic-server-core/tests/cassettes/agent_sessions/sessions-multi-agent-lifecycle-gateway.yaml"
    ),
    include_str!(
        "../../../agentic-server-core/tests/cassettes/agent_sessions/sessions-multi-agent-client-actions-gateway.yaml"
    ),
    include_str!("../../../agentic-server-core/tests/cassettes/agent_sessions/sessions-multi-agent-tools-gateway.yaml"),
    include_str!(
        "../../../agentic-server-core/tests/cassettes/agent_sessions/sessions-multi-agent-coordination-gateway.yaml"
    ),
];
const COORDINATION: [&str; 4] = [
    "create_subagent_call",
    "send_subagent_input_call",
    "wait_for_subagents_call",
    "interrupt_subagent_call",
];

fn recorded(fixtures: [&str; 4]) -> Value {
    let turns: Vec<Value> = fixtures
        .into_iter()
        .flat_map(|fixture| {
            serde_yaml::from_str::<Value>(fixture).unwrap()["turns"]
                .as_array()
                .unwrap()
                .clone()
        })
        .collect();
    json!({"turns": turns})
}

pub(super) fn recorded_reference(scenario: &str) -> Value {
    let mut capture = recorded(OPENAI);
    let turns = capture["turns"].as_array_mut().unwrap();
    turns.retain(|turn| turn["scenario"] == scenario);
    assert!(!turns.is_empty(), "missing reference scenario: {scenario}");
    capture
}

#[test]
fn recorded_multi_agent_resources_use_the_shared_session_types() {
    for fixture in [OPENAI, GATEWAY] {
        let capture: Value = recorded(fixture);
        let mut items = 0;
        for turn in capture["turns"].as_array().unwrap() {
            let body = &turn["response"]["body"];
            let resources = body["data"]
                .as_array()
                .map_or_else(|| std::slice::from_ref(body), Vec::as_slice);
            for resource in resources {
                match resource["object"].as_str() {
                    Some("agent.session") => {
                        serde_json::from_value::<SessionResource>(resource.clone()).unwrap();
                    }
                    Some("agent.session.subagent") => {
                        serde_json::from_value::<SessionSubagent>(resource.clone()).unwrap();
                    }
                    Some("agent.session.turn") => {
                        serde_json::from_value::<SessionTurn>(resource.clone()).unwrap();
                    }
                    _ if resource["turn_id"].is_string() && resource["type"].is_string() => {
                        let item = serde_json::from_value::<SessionItem>(resource.clone()).unwrap();
                        let encoded = serde_json::to_value(item).unwrap();
                        assert_eq!(encoded, *resource, "{}", turn["request"]["headers"]["x-run-id"]);
                        items += 1;
                    }
                    _ => {}
                }
            }
        }
        assert!(items > 100, "exercise root and child history for each provider");
    }
}

#[tokio::test]
async fn recorded_multi_agent_configuration_errors_match_openai() {
    let model = MockServer::start_deque(vec![]).await;
    let (url, server) = spawn_gateway(test_state(&test_config(model.url())).await).await;
    let client = client();
    let capture = reference("multi-agent-validation");
    for turn in capture["turns"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|turn| turn["response"]["status_code"] == 400)
    {
        let response = client
            .post(format!("{url}{}", turn["request"]["path"].as_str().unwrap()))
            .json(&turn["request"]["body"])
            .send()
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::BAD_REQUEST,
            "{}",
            turn["request"]["headers"]["x-run-id"]
        );
        let body: Value = response.json().await.unwrap();
        assert_eq!(
            body, turn["response"]["body"],
            "{}",
            turn["request"]["headers"]["x-run-id"]
        );
    }
    assert!(model.request_bodies().await.is_empty());
    server.abort();
}

#[test]
fn recorded_multi_agent_defaults_reach_the_shared_coordinator() {
    let capture = reference("multi-agent-validation");
    for turn in capture["turns"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|turn| turn["response"]["status_code"] == 201)
    {
        let request: AgentsRequestPayload = serde_json::from_value(turn["request"]["body"].clone()).unwrap();
        let canonical = RequestPayload::try_from(request).unwrap();
        let expected = &turn["response"]["body"]["agent"]["multi_agent"];
        assert_eq!(
            canonical.multi_agent.as_ref().is_some_and(|config| config.enabled),
            expected["enabled"].as_bool().unwrap()
        );
        assert_eq!(
            canonical.multi_agent.and_then(|config| config.max_concurrent_subagents),
            expected["max_concurrent_subagents"].as_u64()
        );
    }
}

/// The model-independent parts of one recorded scenario.
#[derive(Default)]
struct RecordedContract {
    events: BTreeSet<String>,
    statuses: BTreeMap<String, BTreeSet<u64>>,
    coordination: BTreeSet<(String, String)>,
    finished: BTreeSet<(String, String)>,
    unfinished: BTreeSet<String>,
    root_turns: BTreeSet<String>,
    child_turns: BTreeSet<String>,
    search_turns: BTreeSet<String>,
    root_calls: BTreeSet<String>,
}

fn recorded_contract(capture: &Value, scenario: &str) -> RecordedContract {
    let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
    let mut contract = RecordedContract::default();
    for turn in capture["turns"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|turn| turn["scenario"] == scenario)
    {
        let label = text(&turn["request"]["headers"]["x-run-id"]);
        let status = turn["response"]["status_code"].as_u64().unwrap();
        let mut added = BTreeMap::new();
        for line in turn["response"]["sse"].as_array().into_iter().flatten() {
            let Some(event) = text(line)
                .strip_prefix("data: ")
                .map(|data| serde_json::from_str::<Value>(data).unwrap())
            else {
                continue;
            };
            contract.events.insert(text(&event["type"]));
            let item = &event["item"];
            let kind = text(&item["type"]);
            if !COORDINATION.contains(&kind.as_str()) && kind != "function_call" {
                continue;
            }
            match event["type"].as_str() {
                Some("agent.session.turn.item.added") => {
                    added.insert(text(&item["id"]), (kind, event["output_index"].clone()));
                }
                Some("agent.session.turn.item.done") => {
                    if let Some((_, index)) = added.remove(&text(&item["id"])) {
                        assert_eq!(index, event["output_index"], "{scenario}: {label}: {}", item["id"]);
                    }
                    contract.finished.insert((kind, text(&item["status"])));
                }
                _ => {}
            }
        }
        contract.statuses.entry(label).or_default().insert(status);
        contract.unfinished.extend(added.into_values().map(|(kind, _)| kind));
        let path = text(&turn["request"]["path"]);
        let Some(items) = turn["response"]["body"]["data"]
            .as_array()
            .filter(|_| path.ends_with("/items"))
        else {
            continue;
        };
        let child = path.contains("/subagents/");
        for item in items {
            if child {
                contract.child_turns.insert(text(&item["turn_id"]));
                continue;
            }
            contract.root_turns.insert(text(&item["turn_id"]));
            let kind = text(&item["type"]);
            if COORDINATION.contains(&kind.as_str()) {
                contract.coordination.insert((kind, text(&item["status"])));
            } else if kind == "function_call" {
                contract.root_calls.insert(text(&item["name"]));
            } else if let Some(output) = item["output"][0]["text"].as_str()
                && let Ok(answer) = serde_json::from_str::<Value>(output)
            {
                let hits = answer["hits"].as_array().into_iter().flatten();
                contract
                    .search_turns
                    .extend(hits.map(|hit| text(&hit["ref"]["turn_id"])));
            }
        }
    }
    contract
}

#[test]
fn recorded_gateway_multi_agent_sessions_keep_the_openai_contract() {
    let [openai, gateway] = [OPENAI, GATEWAY].map(recorded);
    let scenarios = |capture: &Value| {
        let mut names = Vec::new();
        for turn in capture["turns"].as_array().unwrap() {
            assert!(turn.get("scenario_failure").is_none(), "{}", turn["scenario"]);
            let name = turn["scenario"].as_str().unwrap().to_owned();
            if !names.contains(&name) {
                names.push(name);
            }
        }
        names
    };
    let names = scenarios(&openai);
    assert_eq!(names, scenarios(&gateway));
    for scenario in &names {
        let [expected, actual] = [&openai, &gateway].map(|capture| recorded_contract(capture, scenario));
        assert_eq!(actual.events, expected.events, "{scenario}");
        assert_eq!(actual.coordination, expected.coordination, "{scenario}");
        // Child-turn lookups depend on whether a child produced items, so only shared steps are compared.
        for (label, statuses) in &actual.statuses {
            if let Some(recorded) = expected.statuses.get(label) {
                assert_eq!(statuses, recorded, "{scenario}: {label}");
            }
        }
        for contract in [&expected, &actual] {
            // Root history and history search never expose a child transcript.
            assert!(contract.root_turns.is_disjoint(&contract.child_turns), "{scenario}");
            assert!(contract.search_turns.is_disjoint(&contract.child_turns), "{scenario}");
            match scenario.as_str() {
                "multi-agent-cancel-tool" => {
                    assert!(contract.finished.contains(&("function_call".into(), "failed".into())));
                }
                "multi-agent-cancel-wait" => {
                    assert_eq!(
                        contract.unfinished,
                        BTreeSet::from(["wait_for_subagents_call".to_owned()])
                    );
                }
                "multi-agent-deferred-tools" => assert!(contract.root_calls.contains("delayed_weather")),
                "multi-agent-history-store" => assert!(contract.root_calls.contains("history.search")),
                _ => {}
            }
        }
    }
}

pub(super) fn collaboration(name: &str, arguments: &Value, suffix: &str) -> MockResponse {
    let item = json!({"type":"function_call", "id":format!("fc_{suffix}"), "call_id":format!("call_{suffix}"), "name":name, "arguments":arguments.to_string(), "status":"completed"});
    let events = [
        json!({"type":"response.created", "response":{"id":format!("resp_{suffix}"), "status":"in_progress"}}),
        json!({"type":"response.output_item.added", "output_index":0, "item":item}),
        json!({"type":"response.output_item.done", "output_index":0, "item":item}),
        json!({"type":"response.completed", "response":{"id":format!("resp_{suffix}"), "status":"completed", "output":[item]}}),
    ];
    MockResponse::Sse(events.iter().fold(String::new(), |mut body, event| {
        writeln!(body, "data: {event}\n").unwrap();
        body
    }))
}

/// A multi-agent session's tree checkpoint holds inference context, so it stores no internal item rows.
async fn context_rows(directory: &Path, session: &str) -> i64 {
    let db_url = format!("sqlite://{}", directory.join("sessions.db").display());
    let pool = create_pool_with_schema(Some(&db_url)).await.unwrap();
    sqlx::query_scalar("SELECT COUNT(*) FROM items WHERE session_id = $1 AND session_visibility = 'context'")
        .bind(session)
        .fetch_one(pool.as_ref())
        .await
        .unwrap()
}

#[tokio::test]
async fn session_delegation_and_followup_share_the_coordinator_and_isolate_child_history() {
    let model = MockServer::start_deque(vec![
        collaboration(
            "spawn_agent",
            &json!({"task_name":"worker", "message":"Compute 17 * 19", "fork_turns":"none"}),
            "spawn",
        ),
        answer("323", "first_a"),
        answer("323", "first_b"),
        collaboration(
            "followup_task",
            &json!({"target":"worker", "message":"Compute 23 * 29"}),
            "followup",
        ),
        answer("667", "second_a"),
        answer("667", "second_b"),
    ])
    .await;
    let (state, directory) = stored_state(model.url()).await;
    let exec = Arc::clone(&state.exec_ctx);
    let (url, server) = spawn_gateway(state).await;
    let client = client();
    let mut request = reference("multi-agent-stream")["turns"][0]["request"]["body"].clone();
    request["agent"]["model"] = json!("test-model");
    let mcp = common::spawn_forecast_mcp().await;
    request["agent"]["tools"] = json!([
        {"type":"function", "name":"get_weather", "description":"Get weather", "parameters":{"type":"object", "properties":{}}},
        {"type":"function", "name":"delayed_weather", "description":"Get deferred weather", "defer_loading":true, "parameters":{"type":"object", "properties":{}}},
        {"type":"tool_search"},
        {"type":"mcp", "server_label":"weather", "transport":{"type":"http", "server_url":mcp}, "required":true}
    ]);
    let response = client.post(format!("{url}{PATH}")).json(&request).send().await.unwrap();
    let status = response.status();
    let stream = response.text().await.unwrap();
    assert_eq!(status, StatusCode::CREATED, "{stream}");
    let events = support::named_sse_events(stream.lines());
    assert!(
        !events.iter().any(|event| event["type"] == "agent.session.turn.failed"),
        "{events:?}"
    );
    let session = events
        .iter()
        .find(|event| event["type"] == "agent.session.created")
        .unwrap()["session"]["id"]
        .as_str()
        .unwrap();
    let child = events
        .iter()
        .find(|event| event["type"] == "agent.session.subagent.created")
        .unwrap()["subagent"]["id"]
        .as_str()
        .unwrap();
    let path = format!("{url}{PATH}/{session}");
    wait_idle(&client, &path).await;
    let child_path = format!("{path}/subagents/{child}/items?order=asc");
    check_child_history(&client, &path, child).await;
    let followup = json!({"events":[{"type":"agent.session.input.message", "input":[{"role":"user", "content":[{"type":"input_text", "text":"Ask the same worker for 23 * 29"}]}]}]});
    assert_eq!(
        client
            .post(format!("{path}/events"))
            .json(&followup)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::ACCEPTED
    );
    wait_idle(&client, &path).await;
    let next_child = read_json(client.get(&child_path)).await;
    assert_eq!(next_child["data"].as_array().unwrap().len(), 2, "{next_child}");
    assert_ne!(next_child["data"][0]["turn_id"], next_child["data"][1]["turn_id"]);
    let turns = read_json(client.get(format!("{path}/turns"))).await;
    assert_eq!(turns["data"].as_array().unwrap().len(), 2);
    assert!(
        turns["data"]
            .as_array()
            .unwrap()
            .iter()
            .all(|turn| turn["subagent_id"].is_null())
    );
    assert_eq!(context_rows(directory.path(), session).await, 0);
    let requests = model.request_bodies().await;
    assert_eq!(requests.len(), 6);
    let children = requests
        .iter()
        .filter(|request| request["input"].to_string().contains("You are a subagent"));
    assert_eq!(children.clone().count(), 2);
    for child in children {
        assert!(!child["tools"].to_string().contains("delayed_weather"), "{child}");
        assert!(child["tools"].to_string().contains("mcp__weather__forecast"), "{child}");
        assert!(
            child["tools"]
                .as_array()
                .unwrap()
                .iter()
                .all(|tool| tool["name"] != "get_weather")
        );
    }
    exec.agent_sessions.shutdown().await;
    server.abort();
}

#[tokio::test]
async fn cancelling_delegation_preserves_the_child_identity_for_followup() {
    let model = MockServer::start_deque(vec![
        collaboration(
            "spawn_agent",
            &json!({"task_name":"worker", "message":"Wait for more instructions", "fork_turns":"none"}),
            "spawn",
        ),
        collaboration("wait_agent", &json!({"timeout_ms":60_000}), "wait_a"),
        collaboration("wait_agent", &json!({"timeout_ms":60_000}), "wait_b"),
        collaboration(
            "followup_task",
            &json!({"target":"worker", "message":"Reply STOPPED"}),
            "reuse",
        ),
        answer("STOPPED", "reused_a"),
        answer("STOPPED", "reused_b"),
    ])
    .await;
    let (state, _directory) = stored_state(model.url()).await;
    let exec = Arc::clone(&state.exec_ctx);
    let (url, server) = spawn_gateway(state).await;
    let client = client();
    let mut body = reference("multi-agent-cancel")["turns"][0]["request"]["body"].clone();
    body["agent"]["model"] = json!("test-model");
    body["stream"] = json!(false);
    body.as_object_mut().unwrap().remove("stream_options");
    let session = read_json(client.post(format!("{url}{PATH}")).json(&body)).await;
    let path = format!("{url}{PATH}/{}", session["id"].as_str().unwrap());
    tokio::time::timeout(Duration::from_secs(5), async {
        while model.request_bodies().await.len() < 3 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("root and child reach their waits");
    client
        .post(format!("{path}/events"))
        .json(&json!({"events":[{"type":"agent.session.input.cancel"}]}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    wait_idle(&client, &path).await;
    let turns = read_json(client.get(format!("{path}/turns"))).await;
    assert_eq!(turns["data"][0]["status"], "cancelled", "{turns}");
    let history = read_json(client.get(format!("{path}/items?order=asc"))).await;
    assert!(
        history["data"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["type"] == "create_subagent_call"),
        "{history}"
    );
    assert_cancelled_wait_is_not_saved(&history);
    let response = client
        .post(format!("{path}/events"))
        .json(&input("Ask the existing worker to reply STOPPED."))
        .send()
        .await
        .unwrap();
    response.error_for_status().unwrap();
    wait_idle(&client, &path).await;
    let turns = read_json(client.get(format!("{path}/turns?order=asc"))).await;
    assert_eq!(turns["data"][1]["status"], "completed", "{turns}");
    let history = read_json(client.get(format!("{path}/items?order=asc"))).await;
    let items = history["data"].as_array().unwrap();
    assert_eq!(
        items
            .iter()
            .filter(|item| item["type"] == "create_subagent_call")
            .count(),
        1
    );
    let followup = items
        .iter()
        .find(|item| item["type"] == "send_subagent_input_call")
        .unwrap();
    assert_eq!(followup["status"], "completed", "{history}");
    let child = followup["recipient_agent_id"].as_str().unwrap();
    let child_items = read_json(client.get(format!("{path}/subagents/{child}/items?order=asc"))).await;
    assert!(
        child_items["data"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["type"] == "message"),
        "{child_items}"
    );
    assert_eq!(model.request_bodies().await.len(), 6);
    exec.agent_sessions.shutdown().await;
    server.abort();
}

fn assert_cancelled_wait_is_not_saved(history: &Value) {
    let recorded = reference("multi-agent-cancel-wait");
    let expected = recorded["turns"]
        .as_array()
        .unwrap()
        .iter()
        .find(|turn| turn["request"]["headers"]["x-run-id"] == "multi-cancel-items")
        .unwrap();
    for items in [&history["data"], &expected["response"]["body"]["data"]] {
        assert!(
            items
                .as_array()
                .unwrap()
                .iter()
                .all(|item| item["type"] != "wait_for_subagents_call")
        );
    }
}

#[tokio::test]
async fn cancelling_a_client_tool_wait_does_not_restart_parked_children() {
    let rounds = Arc::new(AtomicUsize::new(0));
    let model = Router::new().route(
        "/v1/responses",
        post(move |Json(request): Json<Value>| {
            let rounds = Arc::clone(&rounds);
            async move {
                let reply = if request["input"].to_string().contains("You are a subagent") {
                    collaboration("wait_agent", &json!({"timeout_ms":60_000}), "child_wait")
                } else {
                    match rounds.fetch_add(1, Ordering::SeqCst) {
                        0 => collaboration(
                            "spawn_agent",
                            &json!({"task_name":"worker", "message":"Wait for instructions", "fork_turns":"none"}),
                            "spawn",
                        ),
                        1 => function_response(),
                        _ => answer("Done", "followup"),
                    }
                };
                let MockResponse::Sse(body) = reply else {
                    panic!("scripted SSE response")
                };
                ([("content-type", "text/event-stream")], body).into_response()
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let model_url = format!("http://{}", listener.local_addr().unwrap());
    let model_server = tokio::spawn(async move {
        axum::serve(listener, model).await.unwrap();
    });
    let (state, directory) = stored_state(&model_url).await;
    let exec = Arc::clone(&state.exec_ctx);
    let (url, server) = spawn_gateway(state).await;
    let client = client();
    let capture = reference("multi-agent-cancel-tool");
    let mut body = capture["turns"][0]["request"]["body"].clone();
    body["agent"]["model"] = json!("test-model");
    body["stream"] = json!(false);
    body.as_object_mut().unwrap().remove("stream_options");
    let session = read_json(client.post(format!("{url}{PATH}")).json(&body)).await;
    let id = session["id"].as_str().unwrap();
    let path = format!("{url}{PATH}/{id}");
    wait_action(&client, &path).await;
    client
        .post(format!("{path}/events"))
        .json(&json!({"events":[{"type":"agent.session.input.cancel"}]}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    wait_idle(&client, &path).await;
    client
        .post(format!("{path}/events"))
        .json(&input("Reply Done without using any tools."))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    wait_idle(&client, &path).await;
    let db_url = format!("sqlite://{}", directory.path().join("sessions.db").display());
    let pool = create_pool_with_schema(Some(&db_url)).await.unwrap();
    let statuses: Vec<String> = sqlx::query_scalar("SELECT status FROM agent_session_turns WHERE session_id = $1 AND subagent_id IS NOT NULL ORDER BY created_at, id")
        .bind(id).fetch_all(pool.as_ref()).await.unwrap();
    assert_eq!(statuses, ["cancelled"]);
    let child: String = sqlx::query_scalar(
        "SELECT subagent_id FROM agent_session_turns WHERE session_id = $1 AND subagent_id IS NOT NULL",
    )
    .bind(id)
    .fetch_one(pool.as_ref())
    .await
    .unwrap();
    let history = read_json(client.get(format!("{path}/subagents/{child}/items"))).await;
    assert!(
        !history["data"].as_array().unwrap().is_empty(),
        "completed child items survive cancellation"
    );
    exec.agent_sessions.shutdown().await;
    server.abort();
    model_server.abort();
}

#[tokio::test]
async fn multi_agent_client_tool_success_and_failure_match_openai() {
    let items = |capture: &Value, step: &str| {
        capture["turns"]
            .as_array()
            .unwrap()
            .iter()
            .find(|turn| turn["request"]["headers"]["x-run-id"] == step)
            .unwrap()["response"]["body"]["data"]
            .clone()
    };
    for (scenario, recorded) in [("tools", "multi-agent-tools"), ("tool-error", "multi-agent-tool-error")] {
        let mut capture = reference(scenario);
        // OpenAI records the same client-tool items with multi-agent execution enabled.
        let (single, multi) = (
            items(&capture, "completed-items"),
            items(&reference(recorded), "multi-items"),
        );
        for kind in ["function_call", "function_call_output"] {
            let [single, multi] = [&single, &multi].map(|data| {
                data.as_array()
                    .unwrap()
                    .iter()
                    .find(|item| item["type"] == kind)
                    .unwrap()
            });
            for field in ["status", "output", "error", "name", "arguments"] {
                assert_eq!(single[field], multi[field], "{recorded}: {kind}.{field}");
            }
        }
        capture["turns"][0]["request"]["body"]["agent"]["multi_agent"] = json!({"enabled":true});
        client_tool_case(capture).await;
    }
}

#[tokio::test]
async fn multi_agent_waiting_tool_survives_restart_and_cancelled_calls_do_not_block_later_turns() {
    for outcome in ["success", "error", "cancel", "abandon"] {
        let model = MockServer::start_deque(vec![
            function_response(),
            answer("resumed", "resumed"),
            answer("next", "next"),
        ])
        .await;
        let (state, directory) = stored_state(model.url()).await;
        let old_exec = Arc::clone(&state.exec_ctx);
        let (url, old_server) = spawn_gateway(state).await;
        let client = client();
        let mut body = reference("tools-reconnect")["turns"][0]["request"]["body"].clone();
        body["agent"]["model"] = json!("test-model");
        body["agent"]["multi_agent"] = json!({"enabled":true});
        let session = read_json(client.post(format!("{url}{PATH}")).json(&body)).await;
        let id = session["id"].as_str().unwrap();
        let waiting = wait_action(&client, &format!("{url}{PATH}/{id}")).await;
        let action = &waiting["required_actions"][0];
        let db_url = format!("sqlite://{}", directory.path().join("sessions.db").display());
        let pool = create_pool_with_schema(Some(&db_url)).await.unwrap();
        expire_session_owner(&pool, id, outcome == "abandon").await;
        old_server.abort();
        let mut config = test_config(model.url());
        config.db_url = Some(db_url);
        let mut state = test_state(&config).await;
        state.exec_ctx = Arc::new(ExecutionContext::from_config(&config).await.unwrap());
        let exec = Arc::clone(&state.exec_ctx);
        let (url, server) = spawn_gateway(state).await;
        let path = format!("{url}{PATH}/{id}");
        let event = match outcome {
            "cancel" => json!({"events":[{"type":"agent.session.input.cancel"}]}),
            "abandon" => input("Continue without calling tools."),
            _ => {
                let mut result = json!({"type":"agent.session.input.tool_result", "turn_id":action["turn_id"], "call_id":action["call_id"], "success":outcome == "success"});
                if outcome == "success" {
                    result["output"] = json!("Sunny");
                } else {
                    result["error"] = json!("unavailable");
                }
                json!({"events":[result]})
            }
        };
        client
            .post(format!("{path}/events"))
            .json(&event)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        wait_idle(&client, &path).await;
        if outcome == "cancel" {
            client
                .post(format!("{path}/events"))
                .json(&input("Continue without calling tools."))
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap();
            wait_idle(&client, &path).await;
        }
        client
            .post(format!("{path}/events"))
            .json(&input("Reply next without tools."))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        wait_idle(&client, &path).await;
        let turns = read_json(client.get(format!("{path}/turns?order=asc"))).await;
        assert_eq!(
            turns["data"].as_array().unwrap().last().unwrap()["status"],
            "completed",
            "{outcome}: {turns}"
        );
        let requests = model.request_bodies().await;
        assert_eq!(requests.len(), 3, "{outcome}: {turns}");
        for request in &requests[1..] {
            assert_eq!(
                request["input"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|item| item["type"] == "function_call_output")
                    .count(),
                1,
                "{outcome}: {request}"
            );
        }
        old_exec.agent_sessions.shutdown().await;
        client.delete(&path).send().await.unwrap().error_for_status().unwrap();
        exec.agent_sessions.shutdown().await;
        server.abort();
    }
}

#[tokio::test]
async fn recorded_session_coordination_outputs_are_rejected_as_client_input() {
    let model = MockServer::start_deque(vec![]).await;
    let (state, _directory) = stored_state(model.url()).await;
    let exec = Arc::clone(&state.exec_ctx);
    let (url, server) = spawn_gateway(state).await;
    let client = client();
    for turn in reference("multi-agent-inputs")["turns"].as_array().unwrap() {
        let mut request = turn["request"]["body"].clone();
        if request.get("model").is_some() {
            request["model"] = json!("test-model");
        }
        if request.get("agent").is_some() {
            request["agent"]["model"] = json!("test-model");
        }
        let response = client
            .post(format!("{url}{}", turn["request"]["path"].as_str().unwrap()))
            .json(&request)
            .send()
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::BAD_REQUEST,
            "{}",
            turn["request"]["headers"]["x-run-id"]
        );
        let actual: Value = response.json().await.unwrap();
        assert_eq!(
            actual, turn["response"]["body"],
            "{}",
            turn["request"]["headers"]["x-run-id"]
        );
    }
    assert!(model.request_bodies().await.is_empty());
    exec.agent_sessions.shutdown().await;
    server.abort();
}

async fn check_child_history_errors(client: &reqwest::Client, path: &str, child: &str, root_turn: &str) {
    let capture = reference("multi-agent-history");
    for turn in capture["turns"].as_array().unwrap() {
        let label = turn["request"]["headers"]["x-run-id"].as_str().unwrap();
        if !label.starts_with("multi-child-") || turn["response"]["status_code"].as_u64().unwrap() < 400 {
            continue;
        }
        let suffix = match label {
            "multi-child-root-turn" => format!("/turns/{root_turn}/items"),
            "multi-child-missing-turn" => "/turns/turn_missing/items".into(),
            _ => "/items".into(),
        };
        let response = client
            .get(format!("{path}/subagents/{child}{suffix}"))
            .query(&turn["request"]["query_params"])
            .send()
            .await
            .unwrap();
        assert_eq!(
            u64::from(response.status().as_u16()),
            turn["response"]["status_code"].as_u64().unwrap(),
            "{label}"
        );
        assert_eq!(
            response.json::<Value>().await.unwrap(),
            turn["response"]["body"],
            "{label}"
        );
    }
    let page = read_json(client.get(format!("{path}/subagents/{child}/items?order=asc&limit=1&extra=yes"))).await;
    assert_eq!(page["data"].as_array().unwrap().len(), 1);
    let after = page["last_id"].as_str().unwrap();
    let next = read_json(client.get(format!("{path}/subagents/{child}/items?order=asc&after={after}"))).await;
    assert!(next["data"].as_array().unwrap().iter().all(|item| item["id"] != after));
}

async fn check_child_history(client: &reqwest::Client, path: &str, child: &str) {
    let child_path = format!("{path}/subagents/{child}/items?order=asc");
    let first_child = read_json(client.get(&child_path)).await;
    assert_eq!(first_child["data"].as_array().unwrap().len(), 1, "{first_child}");
    let child_turn = first_child["data"][0]["turn_id"].as_str().unwrap();
    let turn = read_json(client.get(format!("{path}/turns/{child_turn}"))).await;
    assert_eq!(turn["subagent_id"], child);
    assert_eq!(turn["status"], "completed");
    let root_turns = read_json(client.get(format!("{path}/turns"))).await;
    check_child_history_errors(client, path, child, root_turns["data"][0]["id"].as_str().unwrap()).await;
    assert_eq!(
        client
            .get(format!("{path}/turns/{child_turn}/items"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    let root = read_json(client.get(format!("{path}/items?order=asc"))).await;
    assert!(
        root["data"]
            .as_array()
            .unwrap()
            .iter()
            .all(|item| item["turn_id"] != child_turn)
    );
    assert!(
        root["data"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["type"] == "create_subagent_call")
    );
}

async fn spawn_history_agents_model() -> (String, JoinHandle<()>) {
    let root_rounds = Arc::new(AtomicUsize::new(0));
    let child_rounds = Arc::new(AtomicUsize::new(0));
    let model = Router::new().route(
        "/v1/responses",
        post(move |Json(request): Json<Value>| {
            let root_rounds = Arc::clone(&root_rounds);
            let child_rounds = Arc::clone(&child_rounds);
            async move {
                assert!(
                    request["tools"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|tool| tool["name"] == "history.search")
                );
                let reply = if request["input"].to_string().contains("You are a subagent") {
                    match child_rounds.fetch_add(1, Ordering::SeqCst) {
                        0 => collaboration("history.search", &json!({"query":"record"}), "child_search"),
                        _ => answer("Found the record", "child_answer"),
                    }
                } else {
                    match root_rounds.fetch_add(1, Ordering::SeqCst) {
                        0 => collaboration(
                            "spawn_agent",
                            &json!({"task_name":"worker", "message":"Search history", "fork_turns":"none"}),
                            "spawn",
                        ),
                        1 => collaboration("history.search", &json!({}), "root_search"),
                        _ => answer("Done", "root_answer"),
                    }
                };
                let MockResponse::Sse(body) = reply else {
                    panic!("scripted SSE response")
                };
                ([("content-type", "text/event-stream")], body).into_response()
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let model_url = format!("http://{}", listener.local_addr().unwrap());
    let model_server = tokio::spawn(async move {
        axum::serve(listener, model).await.unwrap();
    });
    (model_url, model_server)
}

#[tokio::test]
async fn hosted_history_results_keep_root_and_child_ownership() {
    let (model_url, model_server) = spawn_history_agents_model().await;
    let (state, _directory) = stored_state(&model_url).await;
    let exec = Arc::clone(&state.exec_ctx);
    let (url, server) = spawn_gateway(state).await;
    let client = client();
    let stream = client
        .post(format!("{url}{PATH}"))
        .json(&json!({
            "agent":{"model":"test-model","multi_agent":{"enabled":true},"tools":[{"type":"history"}]},
            "input":"Find the record.","stream":true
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
    assert!(
        !events.iter().any(|event| matches!(
            event["type"].as_str(),
            Some("agent.session.requires_action" | "agent.session.failed")
        )),
        "{events:?}"
    );
    let session = events
        .iter()
        .find(|event| event["type"] == "agent.session.created")
        .unwrap()["session"]["id"]
        .as_str()
        .unwrap();
    let child = events
        .iter()
        .find(|event| event["type"] == "agent.session.subagent.created")
        .unwrap()["subagent"]["id"]
        .as_str()
        .unwrap();
    let path = format!("{url}{PATH}/{session}");
    wait_idle(&client, &path).await;
    for (suffix, call, status) in [
        ("items?order=asc".to_owned(), "root_search", "failed"),
        (
            format!("subagents/{child}/items?order=asc"),
            "child_search",
            "completed",
        ),
    ] {
        let items = read_json(client.get(format!("{path}/{suffix}"))).await;
        let data = items["data"].as_array().unwrap();
        let index = data.iter().position(|item| item["name"] == "history.search").unwrap();
        assert_eq!(data[index]["status"], status, "{items}");
        assert_eq!(data[index]["call_id"], format!("exec_call_{call}"));
        assert_eq!(data[index + 1]["type"], "function_call_output");
        assert_eq!(data[index + 1]["call_id"], data[index]["call_id"]);
        assert_eq!(data[index + 1]["turn_id"], data[index]["turn_id"]);
        assert_eq!(
            data.iter()
                .filter(|item| item["type"] == "function_call_output")
                .count(),
            1
        );
        if call == "root_search" {
            assert!(
                events
                    .iter()
                    .any(|event| event["type"] == "agent.session.turn.item.done" && event["item"] == data[index]),
                "{events:?}"
            );
        } else {
            assert!(
                data[index + 1]["output"].to_string().contains("Find the record"),
                "{items}"
            );
        }
    }
    exec.agent_sessions.shutdown().await;
    server.abort();
    model_server.abort();
}

#[tokio::test]
async fn an_undeclared_child_call_does_not_fail_the_root_resume() {
    let rounds = Arc::new(AtomicUsize::new(0));
    let model = Router::new().route(
        "/v1/responses",
        post(move |Json(request): Json<Value>| {
            let rounds = Arc::clone(&rounds);
            async move {
                let input = request["input"].to_string();
                let reply = if input.contains("You are a subagent") {
                    if input.contains("call_child") {
                        answer("Rome is unavailable", "child")
                    } else {
                        // Children are not offered client functions, but a model can still name one.
                        named_function_response("fc_child", "call_child", "get_weather", r#"{"city":"Rome"}"#)
                    }
                } else if rounds.fetch_add(1, Ordering::SeqCst) == 0 {
                    let weather = json!({"type":"function_call", "id":"fc_weather", "call_id":"call_weather", "name":"get_weather", "arguments":r#"{"city":"Paris"}"#, "status":"completed"});
                    let spawn = json!({"type":"function_call", "id":"fc_spawn", "call_id":"call_spawn", "name":"spawn_agent", "arguments":json!({"task_name":"worker", "message":"Get the weather for Rome", "fork_turns":"none"}).to_string(), "status":"completed"});
                    let events = [
                        json!({"type":"response.created", "response":{"id":"resp_mixed", "status":"in_progress"}}),
                        json!({"type":"response.output_item.added", "output_index":0, "item":weather}),
                        json!({"type":"response.output_item.done", "output_index":0, "item":weather}),
                        json!({"type":"response.output_item.added", "output_index":1, "item":spawn}),
                        json!({"type":"response.output_item.done", "output_index":1, "item":spawn}),
                        json!({"type":"response.completed", "response":{"id":"resp_mixed", "status":"completed", "output":[weather, spawn]}}),
                    ];
                    MockResponse::Sse(events.iter().fold(String::new(), |mut body, event| {
                        writeln!(body, "data: {event}\n").unwrap();
                        body
                    }))
                } else {
                    answer("Done", "root")
                };
                let MockResponse::Sse(body) = reply else {
                    panic!("scripted SSE response")
                };
                ([("content-type", "text/event-stream")], body).into_response()
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let model_url = format!("http://{}", listener.local_addr().unwrap());
    let model_server = tokio::spawn(async move {
        axum::serve(listener, model).await.unwrap();
    });
    let (state, directory) = stored_state(&model_url).await;
    let exec = Arc::clone(&state.exec_ctx);
    let (url, server) = spawn_gateway(state).await;
    let client = client();
    let body = json!({
        "agent":{"model":"test-model", "multi_agent":{"enabled":true}, "tools":[
            {"type":"function", "name":"get_weather", "description":"Get weather", "parameters":{"type":"object", "properties":{"city":{"type":"string"}}}}
        ]},
        "input":"Get the weather for Paris and ask a subagent for Rome."
    });
    let session = read_json(client.post(format!("{url}{PATH}")).json(&body)).await;
    let path = format!("{url}{PATH}/{}", session["id"].as_str().unwrap());
    let waiting = wait_action(&client, &path).await;
    let action = &waiting["required_actions"][0];
    assert_eq!(waiting["required_actions"].as_array().unwrap().len(), 1, "{waiting}");
    let result = json!({"events":[{"type":"agent.session.input.tool_result", "turn_id":action["turn_id"], "call_id":action["call_id"], "success":true, "output":"Sunny"}]});
    client
        .post(format!("{path}/events"))
        .json(&result)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    wait_idle(&client, &path).await;
    let turns = read_json(client.get(format!("{path}/turns"))).await;
    assert_eq!(turns["data"][0]["status"], "completed", "{turns}");
    let db_url = format!("sqlite://{}", directory.path().join("sessions.db").display());
    let pool = create_pool_with_schema(Some(&db_url)).await.unwrap();
    let child: String = sqlx::query_scalar("SELECT subagent_id FROM agent_session_turns WHERE subagent_id IS NOT NULL")
        .fetch_one(pool.as_ref())
        .await
        .unwrap();
    // As OpenAI records it, the call fails as a dynamic tool call and the subagent continues.
    let history = read_json(client.get(format!("{path}/subagents/{child}/items?order=asc"))).await;
    let items = history["data"].as_array().unwrap();
    for kind in ["function_call", "function_call_output"] {
        let item = items.iter().find(|item| item["type"] == kind).unwrap();
        assert_eq!(item["status"], "failed", "{history}");
    }
    let output = items
        .iter()
        .find(|item| item["type"] == "function_call_output")
        .unwrap();
    assert_eq!(output["error"], "Dynamic tool call failed", "{history}");
    assert!(history.to_string().contains("Rome is unavailable"), "{history}");
    exec.agent_sessions.shutdown().await;
    server.abort();
    model_server.abort();
}

#[tokio::test]
async fn a_subagent_cannot_interrupt_the_root() {
    let model = Router::new().route(
        "/v1/responses",
        post(|Json(request): Json<Value>| async move {
            let input = request["input"].to_string();
            let reply = if !input.contains("You are a subagent") {
                if input.contains("call_spawn") {
                    answer("Done", "root")
                } else {
                    collaboration(
                        "spawn_agent",
                        &json!({"task_name":"worker", "message":"Interrupt /root", "fork_turns":"none"}),
                        "spawn",
                    )
                }
            } else if input.contains("root is not a spawned agent") {
                answer("rejected", "child")
            } else if input.contains("call_interrupt") {
                answer("accepted", "child")
            } else {
                collaboration("interrupt_agent", &json!({"target":"/root"}), "interrupt")
            };
            let MockResponse::Sse(body) = reply else {
                panic!("scripted SSE response")
            };
            ([("content-type", "text/event-stream")], body).into_response()
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let model_url = format!("http://{}", listener.local_addr().unwrap());
    let model_server = tokio::spawn(async move {
        axum::serve(listener, model).await.unwrap();
    });
    let (state, directory) = stored_state(&model_url).await;
    let exec = Arc::clone(&state.exec_ctx);
    let (url, server) = spawn_gateway(state).await;
    let client = client();
    let body = json!({"agent":{"model":"test-model", "multi_agent":{"enabled":true}}, "input":"Delegate."});
    let session = read_json(client.post(format!("{url}{PATH}")).json(&body)).await;
    let path = format!("{url}{PATH}/{}", session["id"].as_str().unwrap());
    wait_idle(&client, &path).await;
    let turns = read_json(client.get(format!("{path}/turns"))).await;
    assert_eq!(turns["data"][0]["status"], "completed", "{turns}");
    let db_url = format!("sqlite://{}", directory.path().join("sessions.db").display());
    let pool = create_pool_with_schema(Some(&db_url)).await.unwrap();
    let child: String = sqlx::query_scalar("SELECT subagent_id FROM agent_session_turns WHERE subagent_id IS NOT NULL")
        .fetch_one(pool.as_ref())
        .await
        .unwrap();
    // As OpenAI records it, the rejected interrupt reaches the subagent's model and has no public item.
    let history = read_json(client.get(format!("{path}/subagents/{child}/items?order=asc"))).await;
    assert!(history.to_string().contains("rejected"), "{history}");
    let root = read_json(client.get(format!("{path}/items?order=asc"))).await;
    for items in [&history, &root] {
        assert!(!items.to_string().contains("interrupt_subagent_call"), "{items}");
    }
    exec.agent_sessions.shutdown().await;
    server.abort();
    model_server.abort();
}

#[tokio::test]
async fn a_finished_subagent_is_published_with_a_checkpoint_while_the_root_runs() {
    let release = Arc::new(tokio::sync::Notify::new());
    let root_release = Arc::clone(&release);
    let model = Router::new().route(
        "/v1/responses",
        post(move |Json(request): Json<Value>| {
            let release = Arc::clone(&root_release);
            async move {
                let input = request["input"].to_string();
                let reply = if input.contains("You are a subagent") {
                    answer("323", "child")
                } else if input.contains("call_spawn") {
                    // The root's next round is still running when its subagent finishes.
                    release.notified().await;
                    answer("Done", "root")
                } else {
                    collaboration(
                        "spawn_agent",
                        &json!({"task_name":"worker", "message":"Compute 17 * 19", "fork_turns":"none"}),
                        "spawn",
                    )
                };
                let MockResponse::Sse(body) = reply else {
                    panic!("scripted SSE response")
                };
                ([("content-type", "text/event-stream")], body).into_response()
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let model_url = format!("http://{}", listener.local_addr().unwrap());
    let model_server = tokio::spawn(async move {
        axum::serve(listener, model).await.unwrap();
    });
    let (state, directory) = stored_state(&model_url).await;
    let exec = Arc::clone(&state.exec_ctx);
    let (url, server) = spawn_gateway(state).await;
    let client = client();
    let body = json!({"agent":{"model":"test-model", "multi_agent":{"enabled":true}}, "input":"Delegate."});
    let session = read_json(client.post(format!("{url}{PATH}")).json(&body)).await;
    let path = format!("{url}{PATH}/{}", session["id"].as_str().unwrap());
    let db_url = format!("sqlite://{}", directory.path().join("sessions.db").display());
    let pool = create_pool_with_schema(Some(&db_url)).await.unwrap();
    let child_turn = || {
        sqlx::query_as::<_, (String, String)>(
            "SELECT subagent_id, status FROM agent_session_turns WHERE subagent_id IS NOT NULL",
        )
        .fetch_one(pool.as_ref())
    };
    let child = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok((child, status)) = child_turn().await
                && status == "completed"
            {
                break child;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("OpenAI publishes a finished child's history while the root is still generating");
    let current = read_json(client.get(&path)).await;
    assert_eq!(current["status"], "in_progress");
    let items = read_json(client.get(format!("{path}/subagents/{child}/items"))).await;
    assert!(items.to_string().contains("323"), "{items}");
    let raw: String =
        sqlx::query_scalar("SELECT execution_metadata FROM agent_session_turns WHERE subagent_id IS NULL")
            .fetch_one(pool.as_ref())
            .await
            .unwrap();
    let metadata = ResponseMetadata::try_from(raw.as_str()).unwrap();
    assert!(
        metadata
            .multi_agent_tree
            .unwrap()
            .agents
            .iter()
            .any(|agent| agent.final_answer.as_deref() == Some("323")),
        "The child history must commit with a tree that retains its completed result"
    );
    release.notify_one();
    wait_idle(&client, &path).await;
    assert_eq!(child_turn().await.unwrap().1, "completed");
    let after = read_json(client.get(format!("{path}/subagents/{child}/items"))).await;
    assert_eq!(
        after, items,
        "The final root checkpoint must not duplicate child history"
    );
    exec.agent_sessions.shutdown().await;
    server.abort();
    model_server.abort();
}
