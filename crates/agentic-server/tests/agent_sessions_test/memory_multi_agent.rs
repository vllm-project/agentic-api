//! Memory delegation recordings replayed through the Rust gateway, with only inference scripted.
use super::memory_stores::{calls, seed_notes};
use super::multi_agent::collaboration;
use super::*;
use axum::{Json, Router, response::IntoResponse, routing::post};
use reqwest::Client;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::task::JoinHandle;

const OPENAI: &str =
    include_str!("../../../agentic-server-core/tests/cassettes/agent_sessions/sessions-memory-tool-openai.yaml");
const REPEAT: &str =
    include_str!("../../../agentic-server-core/tests/cassettes/agent_sessions/sessions-memory-tool-openai-repeat.yaml");
const GATEWAY: &str =
    include_str!("../../../agentic-server-core/tests/cassettes/agent_sessions/sessions-memory-tool-gateway.yaml");
const SCENARIOS: [&str; 2] = ["tool-multi-agent", "tool-multi-agent-errors"];

fn capture(text: &str, scenario: &str) -> Vec<Value> {
    let mut value: Value = serde_yaml::from_str(text).unwrap();
    value["turns"]
        .as_array_mut()
        .unwrap()
        .drain(..)
        .filter(|turn| turn["scenario"] == scenario)
        .collect()
}

fn step<'a>(turns: &'a [Value], suffix: &str) -> &'a Value {
    let scenario = turns[0]["scenario"].as_str().unwrap();
    turns
        .iter()
        .find(|turn| turn["request"]["headers"]["x-run-id"] == format!("{scenario}/{suffix}"))
        .unwrap()
}

fn events(turn: &Value) -> Vec<Value> {
    turn["response"]["sse"].as_array().map_or_else(Vec::new, |lines| {
        support::named_sse_events(lines.iter().flat_map(|line| line.as_str().unwrap().lines()))
    })
}

/// Compare public lifecycle with saved history. `OpenAI` sometimes omits one child's events;
/// the gateway must publish every completed hosted call, with the same shape and identities.
fn child_stream(events: &[Value], items: &[Value], require_all: bool) -> usize {
    let mut count = 0;
    for call in items.iter().filter(|item| item["type"] == "function_call") {
        let lifecycle: Vec<_> = events
            .iter()
            .filter(|event| event["item"]["call_id"] == call["call_id"])
            .collect();
        if lifecycle.is_empty() && !require_all {
            continue;
        }
        assert_eq!(lifecycle.len(), 3, "{}: {lifecycle:?}", call["name"]);
        assert_eq!(lifecycle[0]["type"], "agent.session.turn.item.added");
        assert!(lifecycle[0]["output_index"].is_null());
        assert_eq!(lifecycle[0]["item"]["status"], "in_progress");
        assert_eq!(lifecycle[0]["item"]["arguments"], call["arguments"]);
        assert_eq!(lifecycle[0]["item"]["id"], call["id"]);
        assert_eq!(lifecycle[1]["type"], "agent.session.turn.item.done");
        assert!(lifecycle[1]["output_index"].is_u64());
        assert_eq!(&lifecycle[1]["item"], call);
        assert_eq!(lifecycle[2]["type"], "agent.session.turn.item.added");
        assert!(lifecycle[2]["output_index"].is_null());
        let result = items
            .iter()
            .find(|item| item["type"] == "function_call_output" && item["call_id"] == call["call_id"])
            .unwrap();
        assert_eq!(&lifecycle[2]["item"], result);
        assert_eq!(call["status"], result["status"]);
        for event in lifecycle {
            assert_eq!(event["turn_id"], call["turn_id"]);
        }
        count += 1;
    }
    count
}

fn recorded_contract(turns: &[Value], require_all: bool) -> usize {
    assert!(!turns.is_empty());
    assert!(turns.iter().all(|turn| turn.get("scenario_failure").is_none()));
    let stream = events(step(turns, "create"));
    assert_eq!(stream.last().unwrap()["type"], "agent.session.idle");
    let children: BTreeSet<_> = stream
        .iter()
        .filter(|event| event["type"] == "agent.session.subagent.created")
        .map(|event| event["subagent"]["id"].as_str().unwrap())
        .collect();
    assert_eq!(children.len(), 2);
    let root = step(turns, "continued-items")["response"]["body"]["data"]
        .as_array()
        .unwrap();
    let mut count = 0;
    let mut child_ids = BTreeSet::new();
    for index in 0..2 {
        let initial = step(turns, &format!("initial-child-{index}-items"))["response"]["body"]["data"]
            .as_array()
            .unwrap();
        let later = step(turns, &format!("continued-child-{index}-items"))["response"]["body"]["data"]
            .as_array()
            .unwrap();
        assert!(!initial.is_empty() && later.len() > initial.len());
        for item in initial {
            assert!(later.contains(item), "child history changed");
        }
        for item in later {
            assert!(child_ids.insert(item["id"].as_str().unwrap()), "children share an item");
            assert!(
                root.iter().all(|root| root["id"] != item["id"]),
                "child leaked into root history"
            );
        }
        let initial_turns: BTreeSet<_> = initial.iter().map(|item| item["turn_id"].as_str().unwrap()).collect();
        assert!(
            later
                .iter()
                .any(|item| !initial_turns.contains(item["turn_id"].as_str().unwrap())),
            "child was not continued"
        );
        count += child_stream(&stream, initial, require_all);
    }
    for turn in turns {
        let label = turn["request"]["headers"]["x-run-id"].as_str().unwrap();
        if label.contains("-child-") && label.contains("-turn-") {
            assert_eq!(turn["response"]["body"]["status"], "completed");
        }
    }
    assert!(root.iter().any(|item| item["name"] == "get_weather"));
    assert!(
        !root
            .iter()
            .any(|item| item["name"].as_str().is_some_and(|name| name.starts_with("notes.")))
    );
    count
}

#[test]
fn recorded_memory_children_match_stream_history_and_continuation() {
    for scenario in SCENARIOS {
        assert_eq!(recorded_contract(&capture(OPENAI, scenario), false), 4);
        assert_eq!(recorded_contract(&capture(REPEAT, scenario), false), 2);
        assert_eq!(recorded_contract(&capture(GATEWAY, scenario), true), 4);
    }
}

async fn scripted_children(turns: &[Value]) -> (String, JoinHandle<()>, [usize; 2]) {
    // Run the writer first so search sees the same committed note as in the reference.
    let writer = (0..2)
        .find(|index| {
            step(turns, &format!("initial-child-{index}-items"))["response"]["body"]
                .to_string()
                .contains("notes.write_file")
        })
        .unwrap();
    let order = [writer, 1 - writer];
    let mut scripts = [Vec::new(), Vec::new(), Vec::new()];
    for phase in 0..2 {
        for actor in 0..2 {
            let suffix = format!("root_{phase}_{actor}");
            scripts[0].push(if phase == 0 {
                collaboration("spawn_agent", &json!({"task_name":format!("worker_{actor}"),"message":format!("replay_child_{actor}"),"fork_turns":"none"}), &suffix)
            } else {
                collaboration("followup_task", &json!({"target":format!("worker_{actor}"),"message":format!("replay_child_{actor}")}), &suffix)
            });
            scripts[0].push(collaboration(
                "wait_agent",
                &json!({"timeout_ms":60_000}),
                &format!("wait_{suffix}"),
            ));
        }
        scripts[0].push(answer("Done", &format!("root_{phase}")));
    }
    for (actor, index) in order.iter().enumerate() {
        let initial = &step(turns, &format!("initial-child-{index}-items"))["response"]["body"];
        let later = &step(turns, &format!("continued-child-{index}-items"))["response"]["body"];
        let earlier = calls(initial).len();
        let all = calls(later);
        for (phase, range) in [(0, 0..earlier), (1, earlier..all.len())] {
            for index in range {
                let (name, arguments, ..) = &all[index];
                scripts[actor + 1].push(collaboration(
                    name.as_str().unwrap(),
                    arguments,
                    &format!("child_{actor}_{index}"),
                ));
            }
            scripts[actor + 1].push(answer("Done", &format!("child_{actor}_{phase}")));
        }
    }
    let scripts = Arc::new(scripts.map(|script| {
        script
            .into_iter()
            .map(|response| match response {
                MockResponse::Sse(body) => body,
                _ => panic!("SSE fixture"),
            })
            .collect::<Vec<_>>()
    }));
    let rounds = Arc::new([AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0)]);
    let router = Router::new().route(
        "/v1/responses",
        post(move |Json(request): Json<Value>| {
            let scripts = Arc::clone(&scripts);
            let rounds = Arc::clone(&rounds);
            async move {
                let input = request["input"].to_string();
                let actor = if input.contains("You are a subagent") {
                    if input.contains("replay_child_0") { 1 } else { 2 }
                } else {
                    0
                };
                let round = rounds[actor].fetch_add(1, Ordering::SeqCst);
                ([("content-type", "text/event-stream")], scripts[actor][round].clone()).into_response()
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    (url, task, order)
}

async fn continue_events(client: &Client, path: &str) -> Vec<Value> {
    // Subscribe before admission: POST /events acknowledges input with an empty 202 response.
    let mut response = client
        .get(format!("{path}/events?include_obfuscation=false"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    client
        .post(format!("{path}/events"))
        .json(&input("Continue both workers"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let mut bytes = Vec::new();
    loop {
        bytes.extend(
            response
                .chunk()
                .await
                .unwrap()
                .expect("subscription stays open until idle"),
        );
        let text = String::from_utf8_lossy(&bytes);
        if text.contains("\"type\":\"agent.session.idle\"") && text.ends_with("\n\n") {
            break;
        }
    }
    support::named_sse_events(String::from_utf8(bytes).unwrap().lines())
}

async fn replay(scenario: &str) {
    let turns = capture(OPENAI, scenario);
    let (model, model_server, order) = scripted_children(&turns).await;
    let (state, directory) = stored_state(&model).await;
    let exec = Arc::clone(&state.exec_ctx);
    let pool = create_pool_with_schema(Some(&format!(
        "sqlite://{}",
        directory.path().join("sessions.db").display()
    )))
    .await
    .unwrap();
    let (url, server) = spawn_gateway(state).await;
    let client = client();
    let store = read_json(client.post(format!("{url}/v1/agents/memory_stores")).json(&json!({}))).await;
    let notes = format!("{url}/v1/agents/memory_stores/{}/notes", store["id"].as_str().unwrap());
    seed_notes(&json!({"turns":turns}), scenario, &client, &notes, &pool).await;
    let mut request = step(&turns, "create")["request"]["body"].clone();
    request["agent"]["model"] = json!("test-model");
    request["agent"]["tools"] = json!([{"type":"memory","store_id":store["id"]}]);
    let mut session_path = String::new();
    let mut children = Vec::new();
    let mut old = BTreeMap::new();
    for phase in 0..2 {
        let events = if phase == 0 {
            let response = client
                .post(format!("{url}{PATH}"))
                .json(&request)
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap();
            support::named_sse_events(response.text().await.unwrap().lines())
        } else {
            continue_events(&client, &session_path).await
        };
        assert_eq!(events.last().unwrap()["type"], "agent.session.idle", "{events:?}");
        if phase == 0 {
            let session = &events
                .iter()
                .find(|event| event["type"] == "agent.session.created")
                .unwrap()["session"]["id"];
            session_path = format!("{url}{PATH}/{}", session.as_str().unwrap());
            children = events
                .iter()
                .filter(|event| event["type"] == "agent.session.subagent.created")
                .map(|event| event["subagent"]["id"].as_str().unwrap().to_owned())
                .collect();
            assert_eq!(children.len(), 2);
        }
        for (actor, child) in children.iter().enumerate() {
            let items = read_json(client.get(format!("{session_path}/subagents/{child}/items?order=asc"))).await;
            let saved = items["data"].as_array().unwrap();
            let previous: Vec<Value> = old.remove(child).unwrap_or_default();
            for item in &previous {
                assert!(saved.contains(item));
            }
            let fresh: Vec<_> = saved.iter().filter(|item| !previous.contains(item)).cloned().collect();
            let expected = &step(
                &turns,
                &format!(
                    "{}-child-{}-items",
                    if phase == 0 { "initial" } else { "continued" },
                    order[actor]
                ),
            )["response"]["body"];
            let actual_calls = calls(&items);
            let expected_calls = calls(expected);
            assert_eq!(actual_calls.len(), expected_calls.len());
            for (actual, expected) in actual_calls.iter().zip(&expected_calls) {
                assert_eq!(
                    (&actual.0, &actual.1, &actual.3, &actual.4),
                    (&expected.0, &expected.1, &expected.3, &expected.4)
                );
                if actual.0 != "notes.list" && actual.0 != "notes.search" {
                    assert_eq!(actual.2, expected.2);
                }
            }
            assert!(child_stream(&events, &fresh, true) > 0);
            old.insert(child.clone(), saved.clone());
        }
    }
    exec.agent_sessions.shutdown().await;
    server.abort();
    model_server.abort();
}

#[tokio::test]
async fn replay_recorded_memory_children_and_continuation_through_gateway() {
    replay(SCENARIOS[0]).await;
}
#[tokio::test]
async fn replay_recorded_memory_child_errors_and_recovery_through_gateway() {
    replay(SCENARIOS[1]).await;
}
