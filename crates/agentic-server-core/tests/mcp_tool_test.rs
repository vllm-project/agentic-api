use agentic_core::config::ToolRuntimeConfig;
use agentic_core::executor::accumulator::ResponseAccumulator;
use agentic_core::executor::{ExecuteRequest, compact_response};
use agentic_core::tool::ToolDeclaration;
use agentic_core::tool::mcp::McpServerEntry;
use agentic_core::tool::{GatewayExecutors, ToolOwnership, ToolRegistry, ToolType};
use agentic_core::types::io::output::McpListTools;
use agentic_core::types::io::{ItemPage, McpCall, OutputItem, ToolChoice};
use agentic_core::types::request_response::RequestPayload;
use agentic_core::types::tools::{McpApprovalMode, McpApprovalPolicy, ResponsesTool};
use axum::Router;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::post;
use either::Either;
use futures::StreamExt;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

mod support;

const MODEL: &str = "Qwen/Qwen3.5-35B-A3B-FP8";
const MCP_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/cassettes/mcp");
const GATEWAY_MODEL_SLUG: &str = "Qwen-Qwen3.5-35B-A3B-FP8";
const OPENAI_MODEL_SLUG: &str = "gpt-4o";

fn load_mcp_cassette(filename: &str) -> support::Cassette {
    support::load_cassette(&format!("{MCP_DIR}/{filename}"))
}

fn load_scenario_pair(scenario: &str, streaming: bool) -> (support::Cassette, support::Cassette) {
    let mode = if streaming { "streaming" } else { "nonstreaming" };
    let openai = load_mcp_cassette(&format!(
        "mcp-openai-reference-counter-{scenario}-{OPENAI_MODEL_SLUG}-{mode}.yaml"
    ));
    let gateway = load_mcp_cassette(&format!(
        "mcp-gateway-counter-{scenario}-{GATEWAY_MODEL_SLUG}-{mode}.yaml"
    ));
    (openai, gateway)
}

fn native_mcp_declaration() -> ResponsesTool {
    serde_json::from_value(serde_json::json!({
        "type": "mcp",
        "server_label": "counter",
        "server_url": "http://127.0.0.1:8000/mcp",
        "allowed_tools": ["increment"],
        "require_approval": "never"
    }))
    .expect("native MCP declaration")
}

/// Minimal stateless MCP server over streamable HTTP exposing one `forecast` tool.
async fn spawn_forecast_mcp() -> String {
    let app = Router::new().route(
        "/mcp",
        post(|axum::Json(request): axum::Json<Value>| async move {
            let id = request["id"].clone();
            if id.is_null() {
                // A notification such as `notifications/initialized`.
                return StatusCode::ACCEPTED.into_response();
            }
            let reply = match request["method"].as_str() {
                Some("initialize") => json!({"result": {
                    "protocolVersion": "2025-06-18", "capabilities": {"tools": {}},
                    "serverInfo": {"name": "stub", "version": "0"}
                }}),
                Some("tools/list") => json!({"result": {"tools": [{
                    "name": "forecast", "description": "Forecast a city.",
                    "inputSchema": {"type": "object", "properties": {"city": {"type": "string"}}}
                }]}}),
                Some("tools/call") => json!({"result": {
                    "content": [{"type": "text", "text": "forecast result"}],
                    "isError": request["params"]["arguments"]["city"] == "Unavailable"
                }}),
                _ => json!({"error": {"code": -32601, "message": "method not found"}}),
            };
            let mut body = json!({"jsonrpc": "2.0", "id": id});
            body.as_object_mut().unwrap().extend(reply.as_object().unwrap().clone());
            axum::Json(body).into_response()
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("mock MCP socket");
    let address = listener.local_addr().expect("mock MCP address");
    tokio::spawn(async move { axum::serve(listener, app).await.expect("mock MCP server") });
    format!("http://{address}/mcp")
}

/// A server that remains callable after its first successful listing, but refuses any repeated discovery.
async fn spawn_forecast_mcp_with_one_listing(
    refuse_reinitialization: bool,
) -> (String, Arc<AtomicUsize>, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    let listings = Arc::new(AtomicUsize::new(0));
    let initializations = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&listings);
    let handshakes = Arc::clone(&initializations);
    let app = Router::new().route(
        "/mcp",
        post(move |axum::Json(request): axum::Json<Value>| {
            let listings = Arc::clone(&counter);
            let initializations = Arc::clone(&handshakes);
            async move {
                let id = &request["id"];
                if id.is_null() {
                    return StatusCode::ACCEPTED.into_response();
                }
                let result = match request["method"].as_str().unwrap() {
                    "initialize" => {
                        if initializations.fetch_add(1, Ordering::SeqCst) > 0 && refuse_reinitialization {
                            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
                        }
                        json!({"protocolVersion":"2025-06-18", "capabilities":{"tools":{}},
                            "serverInfo":{"name":"one-listing", "version":"1"}})
                    }
                    "tools/list" if listings.fetch_add(1, Ordering::SeqCst) == 0 => json!({"tools":[{
                        "name":"forecast", "description":"Forecast a city.",
                        "inputSchema":{"type":"object", "properties":{"city":{"type":"string"}}}
                    }]}),
                    "tools/list" => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
                    "tools/call" => {
                        assert_eq!(request["params"]["name"], "forecast");
                        json!({"content":[{"type":"text", "text":"forecast result"}], "isError":false})
                    }
                    other => panic!("unexpected MCP operation {other}"),
                };
                axum::Json(json!({"jsonrpc":"2.0", "id":id, "result":result})).into_response()
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, listings, initializations, task)
}

#[tokio::test]
async fn continuations_reuse_mcp_discovery_and_keep_tools_callable() {
    for store in [false, true] {
        for stream in [false, true] {
            let (mcp_url, listings, initializations, server) = spawn_forecast_mcp_with_one_listing(false).await;
            let mut responses = mcp_inference_responses(stream, "mcp__stub__forecast", &json!({"city":"Tokyo"}));
            responses.insert(0, support::text_response("Ready to check the forecast."));
            responses.push(if stream {
                support::text_sse_response("The earlier forecast is retained.")
            } else {
                support::text_response("The earlier forecast is retained.")
            });
            let fixture = support::TestFixture::new_with_responses(responses).await;
            let mut seed = forecast_request(false, &mcp_url);
            seed.store = store;
            seed.tool_choice = Some(ToolChoice::Auto);
            let input = serde_json::to_value(&seed.input).unwrap();
            let first = complete_mcp_response(seed, &fixture).await;
            assert_eq!(listings.load(Ordering::SeqCst), 1);
            assert!(
                first["output"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|item| item["type"] == "mcp_list_tools")
            );
            let mut continuation = forecast_request(stream, &mcp_url);
            continuation.store = store;
            if store {
                continuation.previous_response_id = Some(first["id"].as_str().unwrap().to_owned());
            } else {
                let mut history = match input {
                    Value::Array(items) => items,
                    Value::String(text) => vec![json!({"role":"user", "content":text})],
                    _ => unreachable!(),
                };
                history.extend(first["output"].as_array().unwrap().iter().cloned());
                history.push(json!({"role":"user", "content":"Forecast Tokyo now."}));
                assert!(!history.iter().any(|item| item["type"] == "mcp_call"));
                continuation.input = serde_json::from_value(json!(history)).unwrap();
            }
            let mut third = continuation.clone();
            let response = complete_mcp_response(continuation, &fixture).await;
            let output = response["output"].as_array().unwrap();
            assert!(output.iter().all(|item| item["type"] != "mcp_list_tools"));
            let call = output.iter().find(|item| item["type"] == "mcp_call").unwrap();
            assert_eq!(call["status"], "completed");
            assert!(call["output"].as_str().unwrap().contains("forecast result"));
            if store {
                third.previous_response_id = Some(response["id"].as_str().unwrap().to_owned());
                third.input = serde_json::from_value(json!("What was the forecast?")).unwrap();
            } else {
                let mut history = serde_json::to_value(&third.input).unwrap().as_array().unwrap().clone();
                history.extend(output.iter().cloned());
                history.push(json!({"role":"user", "content":"What was the forecast?"}));
                third.input = serde_json::from_value(json!(history)).unwrap();
            }
            complete_mcp_response(third, &fixture).await;
            assert_eq!(
                listings.load(Ordering::SeqCst),
                1,
                "continuations must not fetch tools/list again"
            );
            assert_eq!(
                initializations.load(Ordering::SeqCst),
                2,
                "connect only for discovery and the actual tool call"
            );
            let bodies = fixture.request_bodies().await;
            assert_eq!(bodies.len(), 4);
            let input = bodies.last().unwrap()["input"].as_array().unwrap();
            assert!(input.iter().all(|item| item["type"] != "mcp_call"));
            let prior = input
                .iter()
                .find(|item| item["type"] == "function_call" && item["name"] == "mcp__stub__forecast")
                .unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(prior["arguments"].as_str().unwrap()).unwrap(),
                json!({"city":"Tokyo"})
            );
            let result = input
                .iter()
                .find(|item| item["type"] == "function_call_output" && item["call_id"] == prior["call_id"])
                .unwrap();
            assert_eq!(result["output"], call["output"]);
            for body in &bodies {
                assert_lowered_forecast_upstream(body, "retained discovery");
            }
            server.abort();
        }
    }
}

#[tokio::test]
async fn retained_mcp_tools_need_no_connection_for_a_passive_continuation() {
    for store in [false, true] {
        for stream in [false, true] {
            let (url, listings, initializations, server) = spawn_forecast_mcp_with_one_listing(true).await;
            let answer = if stream {
                support::text_sse_response("No external tool is needed.")
            } else {
                support::text_response("No external tool is needed.")
            };
            let fixture =
                support::TestFixture::new_with_responses(vec![support::text_response("Ready."), answer]).await;
            let mut request = forecast_request(false, &url);
            request.store = store;
            request.tool_choice = Some(ToolChoice::Auto);
            let input = serde_json::to_value(&request.input).unwrap();
            let first = complete_mcp_response(request, &fixture).await;
            let mut next = forecast_request(stream, &url);
            next.store = store;
            next.tool_choice = Some(ToolChoice::Auto);
            if store {
                next.previous_response_id = Some(first["id"].as_str().unwrap().to_owned());
            } else {
                let mut history = vec![json!({"role":"user", "content":input})];
                history.extend(first["output"].as_array().unwrap().iter().cloned());
                history.push(json!({"role":"user", "content":"Answer without calling tools."}));
                next.input = serde_json::from_value(json!(history)).unwrap();
            }
            let second = complete_mcp_response(next, &fixture).await;
            assert!(
                second["output"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|item| item["type"] != "mcp_list_tools")
            );
            assert_eq!(
                initializations.load(Ordering::SeqCst),
                1,
                "retained schemas must not reconnect until invoked"
            );
            assert_eq!(listings.load(Ordering::SeqCst), 1);
            let bodies = fixture.request_bodies().await;
            assert_eq!(bodies.len(), 2);
            assert_lowered_forecast_upstream(&bodies[1], "passive continuation");
            server.abort();
        }
    }
}

async fn complete_mcp_response(request: RequestPayload, fixture: &support::TestFixture) -> Value {
    let response = match ExecuteRequest::new(request, Arc::clone(&fixture.exec_ctx))
        .run()
        .await
        .unwrap()
    {
        Either::Left(response) => serde_json::to_value(response).unwrap(),
        Either::Right(stream) => {
            let chunks: Vec<_> = stream.collect().await;
            support::streamed_sse_events(&chunks)
                .into_iter()
                .find(|event| event["type"] == "response.completed")
                .unwrap()["response"]
                .clone()
        }
    };
    assert_eq!(response["status"], "completed");
    response
}

async fn spawn_colliding_mcp(allow_rediscovery: bool) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    let listings = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&listings);
    let app = Router::new().route("/mcp", post(move |axum::Json(request): axum::Json<Value>| {
        let count = Arc::clone(&count);
        async move {
            if request["id"].is_null() { return StatusCode::ACCEPTED.into_response(); }
            let result = match request["method"].as_str().unwrap() {
                "initialize" => json!({"protocolVersion":"2025-06-18", "capabilities":{"tools":{}}, "serverInfo":{"name":"collisions", "version":"1"}}),
                "tools/list" if count.fetch_add(1, Ordering::SeqCst) == 0 || allow_rediscovery => json!({"tools":[
                    {"name":"read.file", "inputSchema":{"type":"object", "properties":{"path":{"type":"string"}}}},
                    {"name":"read_file", "inputSchema":{"type":"object", "properties":{"path":{"type":"string"}}}}
                ]}),
                "tools/list" => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
                "tools/call" => {
                    assert_eq!(request["params"]["name"], "read_file");
                    assert_eq!(request["params"]["arguments"], json!({"path":"sample"}));
                    json!({"content":[{"type":"text", "text":"underscore result"}], "isError":false})
                }
                other => panic!("unexpected MCP operation {other}"),
            };
            axum::Json(json!({"jsonrpc":"2.0", "id":request["id"], "result":result})).into_response()
        }
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, listings, task)
}

#[tokio::test]
async fn narrowing_mcp_permissions_preserves_discovery_aliases_and_history() {
    // The second raw tool collides with read.file after sanitization, so discovery assigns this alias.
    const ALIAS: &str = "mcp__stub__read_file__597ac8fee0";
    for (store, stream, configured) in [false, true].into_iter().flat_map(|store| {
        [false, true]
            .into_iter()
            .flat_map(move |stream| [false, true].map(|configured| (store, stream, configured)))
    }) {
        let (url, listings, server) = spawn_colliding_mcp(false).await;
        let answer = if stream {
            support::text_sse_response("History retained.")
        } else {
            support::text_response("History retained.")
        };
        let mut fixture = support::TestFixture::new_with_responses(vec![
            support::function_call_response("fc_collision", "call_collision", ALIAS, r#"{"path":"sample"}"#),
            support::text_response("Read complete."),
            answer,
        ])
        .await;
        let mut body = json!({"model":"test-model", "store":store, "input":"Read sample.", "tools":[{
            "type":"mcp", "server_label":"stub", "server_url":url, "require_approval":"never"
        }]});
        if configured {
            configure_collision_mcp(&mut fixture, &url);
            body["tools"][0].as_object_mut().unwrap().remove("server_url");
            body["tools"][0]["allowed_tools"] = json!(["read_file"]);
        }
        let first = complete_mcp_response(serde_json::from_value(body.clone()).unwrap(), &fixture).await;
        let output = first["output"].as_array().unwrap();
        let call = output.iter().find(|item| item["type"] == "mcp_call").unwrap();
        assert_eq!(call["name"], "read_file");
        assert_eq!(call["status"], "completed");
        body["stream"] = json!(stream);
        body["tools"][0]["allowed_tools"] = json!(["read_file"]);
        if store {
            body["previous_response_id"] = first["id"].clone();
            body["input"] = json!("Use the earlier result.");
        } else {
            let mut history = vec![json!({"role":"user", "content":"Read sample."})];
            history.extend(output.iter().cloned());
            history.push(json!({"role":"user", "content":"Use the earlier result."}));
            body["input"] = json!(history);
        }
        let second = complete_mcp_response(serde_json::from_value(body).unwrap(), &fixture).await;
        assert!(
            second["output"]
                .as_array()
                .unwrap()
                .iter()
                .all(|item| item["type"] != "mcp_list_tools")
        );
        assert_eq!(listings.load(Ordering::SeqCst), 1);
        let bodies = fixture.request_bodies().await;
        let next = bodies.last().unwrap();
        let tools = next["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(
            tools[0]["name"], ALIAS,
            "filtering must not reassign a discovered tool's alias"
        );
        let input = next["input"].as_array().unwrap();
        let prior = input
            .iter()
            .find(|item| item["type"] == "function_call" && item["name"] == ALIAS)
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(prior["arguments"].as_str().unwrap()).unwrap(),
            json!({"path":"sample"})
        );
        let result = input
            .iter()
            .find(|item| item["type"] == "function_call_output" && item["call_id"] == prior["call_id"])
            .unwrap();
        assert_eq!(result["output"], call["output"]);
        assert!(input.iter().all(|item| item["type"] != "mcp_call"));
        server.abort();
    }
}

#[tokio::test]
async fn expanded_mcp_permissions_keep_the_snapshot_until_compaction() {
    const NEW_ALIAS: &str = "mcp__stub__read_file__597ac8fee0";
    for (store, stream, unrestricted) in [false, true].into_iter().flat_map(|store| {
        [false, true]
            .into_iter()
            .flat_map(move |stream| [false, true].map(|all| (store, stream, all)))
    }) {
        let (url, listings, server) = spawn_colliding_mcp(true).await;
        let mut responses = vec![
            support::text_response("Ready."),
            if stream {
                support::text_sse_response("The new tool is unavailable.")
            } else {
                support::text_response("The new tool is unavailable.")
            },
            support::text_response("Read sample next."),
        ];
        responses.extend(mcp_inference_responses(stream, NEW_ALIAS, &json!({"path":"sample"})));
        let fixture = support::TestFixture::new_with_responses(responses).await;
        let mut body = json!({"model":"test-model", "store":store, "input":"Read sample.", "tools":[{
            "type":"mcp", "server_label":"stub", "server_url":url,
            "allowed_tools":["read.file"], "require_approval":"never"
        }]});
        let first = complete_mcp_response(serde_json::from_value(body.clone()).unwrap(), &fixture).await;
        let listing = first["output"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["type"] == "mcp_list_tools")
            .unwrap();
        assert_eq!(listing["tools"].as_array().unwrap().len(), 1);
        body["stream"] = json!(stream);
        if unrestricted {
            body["tools"][0].as_object_mut().unwrap().remove("allowed_tools");
        } else {
            body["tools"][0]["allowed_tools"] = json!(["read.file", "read_file"]);
        }
        if store {
            body["previous_response_id"] = first["id"].clone();
            body["input"] = json!("Use read_file now.");
        } else {
            let mut history = vec![json!({"role":"user", "content":"Read sample."})];
            history.extend(first["output"].as_array().unwrap().iter().cloned());
            history.push(json!({"role":"user", "content":"Use read_file now."}));
            body["input"] = json!(history);
        }
        let second = complete_mcp_response(serde_json::from_value(body.clone()).unwrap(), &fixture).await;
        let bodies = fixture.request_bodies().await;
        assert_eq!(
            bodies[1]["tools"].as_array().unwrap().len(),
            1,
            "widening authorization does not replace an in-context discovery snapshot"
        );
        assert!(
            second["output"]
                .as_array()
                .unwrap()
                .iter()
                .all(|item| item["type"] != "mcp_list_tools")
        );
        assert_eq!(listings.load(Ordering::SeqCst), 1);
        let compact = if store {
            json!({"model": "test-model", "previous_response_id": second["id"]})
        } else {
            let mut history = body["input"].as_array().unwrap().clone();
            history.extend(second["output"].as_array().unwrap().iter().cloned());
            json!({"model": "test-model", "input": history})
        };
        let compacted = compact_response(
            serde_json::from_value(compact).unwrap(),
            &fixture.exec_ctx,
            None,
            "default_tenant",
        )
        .await
        .unwrap();
        body.as_object_mut().unwrap().remove("previous_response_id");
        let mut history = serde_json::to_value(compacted.output)
            .unwrap()
            .as_array()
            .unwrap()
            .clone();
        history.push(json!({"role":"user", "content":"Use read_file now."}));
        body["input"] = json!(history);
        let refreshed = complete_mcp_response(serde_json::from_value(body).unwrap(), &fixture).await;
        assert_eq!(fixture.request_bodies().await[3]["tools"].as_array().unwrap().len(), 2);
        assert!(
            refreshed["output"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["type"] == "mcp_call" && item["name"] == "read_file"),
            "store={store}, stream={stream}, unrestricted={unrestricted}: {refreshed}"
        );
        assert_eq!(listings.load(Ordering::SeqCst), 2);
        server.abort();
    }
}

fn configure_collision_mcp(fixture: &mut support::TestFixture, url: &str) {
    let config = ToolRuntimeConfig {
        mcp_servers: HashMap::from([(
            "stub".to_owned(),
            McpServerEntry::Http {
                url: url.to_owned(),
                headers: None,
                allowed_tools: None,
                require_approval: Some("never".to_owned()),
                description: None,
                defer_loading: None,
            },
        )]),
        ..Default::default()
    };
    Arc::get_mut(&mut fixture.exec_ctx).unwrap().gateway_executors =
        GatewayExecutors::from_config(Arc::new(reqwest::Client::new()), &config).unwrap();
}

/// The declaration a client submits, including the request-scoped credentials that the
/// gateway strips from every client-facing tools value.
fn forecast_declaration(server_url: &str) -> Value {
    json!([{
        "type": "mcp",
        "server_label": "stub",
        "server_url": server_url,
        "headers": {"Authorization": "Bearer header-secret"},
        "authorization": "field-secret",
        "allowed_tools": ["forecast"],
        "require_approval": "never"
    }])
}

fn forecast_request(stream: bool, server_url: &str) -> RequestPayload {
    serde_json::from_value(json!({
        "model": "test-model",
        "input": "forecast Tokyo",
        "stream": stream,
        "store": true,
        "tool_choice": "required",
        "tools": forecast_declaration(server_url)
    }))
    .expect("MCP request")
}

fn assert_public_forecast_metadata(value: &Value, server_url: &str, context: &str) {
    assert_eq!(
        value["tools"],
        json!([{
            "type": "mcp",
            "server_label": "stub",
            "server_url": server_url,
            "allowed_tools": ["forecast"],
            "require_approval": "never"
        }]),
        "{context} tools"
    );
    let client_tools = value["tools"].to_string();
    for internal in [
        "header-secret",
        "field-secret",
        "_agentic_discovered_tools",
        "mcp__stub__forecast",
    ] {
        assert!(
            !client_tools.contains(internal),
            "{internal} must never reach a client tools value: {context}"
        );
    }
}

/// Asserts the upstream receives exactly the lowered schema the discovered tool normalizes
/// to, without the credentials or the internal discovery result.
fn assert_lowered_forecast_upstream(body: &Value, context: &str) {
    let tools = body["tools"].as_array().expect("upstream tools");
    assert_eq!(tools.len(), 1, "{context} upstream tool count");
    assert_eq!(tools[0]["type"], "function", "{context} upstream tool kind");
    assert_eq!(tools[0]["name"], "mcp__stub__forecast", "{context} upstream tool name");
    assert_eq!(
        tools[0]["parameters"],
        json!({"type": "object", "properties": {"city": {"type": "string"}}}),
        "{context} upstream tool parameters"
    );
    let serialized = body.to_string();
    for internal in ["header-secret", "field-secret", "_agentic_discovered_tools"] {
        assert!(
            !serialized.contains(internal),
            "{internal} must stay out of the upstream request: {context}"
        );
    }
}

#[tokio::test]
async fn mcp_declarations_stay_public_on_streaming_lifecycle_snapshots() {
    let mcp_url = spawn_forecast_mcp().await;
    let fixture = support::TestFixture::new_with_responses(vec![support::sse_omitting_tool_declarations(
        support::text_sse_response("Tokyo is mild."),
    )])
    .await;

    let payload = forecast_request(true, &mcp_url);
    let result = ExecuteRequest::new(payload, Arc::clone(&fixture.exec_ctx))
        .run()
        .await
        .expect("MCP turn executes");
    let Either::Right(stream) = result else {
        panic!("expected a streaming response");
    };
    let chunks: Vec<String> = stream.collect().await;

    let mut snapshots = 0;
    for event in support::streamed_sse_events(&chunks) {
        let Some(response) = event.get("response") else {
            continue;
        };
        snapshots += 1;
        let context = event["type"].as_str().unwrap_or_default().to_owned();
        assert_public_forecast_metadata(response, &mcp_url, &context);
        assert_eq!(
            response["tool_choice"],
            json!("required"),
            "the submitted selector must be reported: {context}"
        );
    }
    assert!(snapshots >= 2, "expected creation and terminal snapshots");

    // Inference keeps the lowered schema the discovered tool normalizes to.
    let bodies = fixture.request_bodies().await;
    assert_eq!(bodies.len(), 1);
    assert_lowered_forecast_upstream(&bodies[0], "streaming turn");
}

fn forecast_request_with_approval(stream: bool, server_url: &str, policy: &Value) -> RequestPayload {
    serde_json::from_value(json!({
        "model": "test-model", "input": "forecast Tokyo", "stream": stream, "store": true,
        "tools": [{"type": "mcp", "server_label": "stub", "server_url": server_url, "require_approval": policy}]
    }))
    .expect("MCP request with an approval filter")
}

/// A `require_approval` filter that lets every exposed tool run without approval executes the call and echoes the
/// filter, in the response and the stored one, as `OpenAI` does; one that gates an exposed tool is a 400 before any
/// inference request (in a stream, its only event).
#[tokio::test]
async fn mcp_approval_filters_run_ungated_tools_and_reject_gated_ones() {
    let mcp_url = spawn_forecast_mcp().await;
    let ungated = json!({"never": {"tool_names": ["forecast"]}});
    let echoed = json!({"always": null, "never": {"read_only": null, "tool_names": ["forecast"]}});
    for stream in [false, true] {
        let fixture = support::TestFixture::new_with_responses(mcp_inference_responses(
            stream,
            "mcp__stub__forecast",
            &json!({"city": "Tokyo"}),
        ))
        .await;
        let response =
            complete_mcp_response(forecast_request_with_approval(stream, &mcp_url, &ungated), &fixture).await;
        let call = response["output"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["type"] == "mcp_call")
            .expect("the ungated MCP call runs");
        assert_eq!(call["name"], "forecast");
        assert_eq!(call["status"], "completed");
        assert_eq!(call["output"], "forecast result");
        assert_eq!(response["tools"][0]["require_approval"], echoed);
        let stored = fixture
            .exec_ctx
            .resp_handler
            .get_snapshot("default_tenant", response["id"].as_str().unwrap())
            .await
            .expect("stored response");
        assert_eq!(
            serde_json::to_value(&stored).unwrap()["tools"][0]["require_approval"],
            echoed
        );
    }

    for policy in [
        json!({"never": {"tool_names": ["other"]}}),
        json!({"always": {"tool_names": ["forecast"]}}),
        json!({}),
    ] {
        for stream in [false, true] {
            let fixture = support::TestFixture::new_with_responses(Vec::new()).await;
            let gated = "MCP server 'stub' requires approval for tool 'forecast'";
            match ExecuteRequest::new(
                forecast_request_with_approval(stream, &mcp_url, &policy),
                Arc::clone(&fixture.exec_ctx),
            )
            .run()
            .await
            {
                Err(error) => {
                    assert!(!stream, "{policy}: discovery runs inside the stream");
                    assert_eq!(error.http_status(), StatusCode::BAD_REQUEST, "{policy}");
                    assert!(error.to_string().contains(gated), "{error}");
                }
                Ok(Either::Right(events)) => {
                    let chunks: Vec<_> = events.collect().await;
                    let events = support::streamed_sse_events(&chunks);
                    assert_eq!(events.len(), 1, "{policy}: {events:?}");
                    assert_eq!(events[0]["type"], "error");
                    assert_eq!(events[0]["status"], 400);
                    assert!(
                        events[0]["error"]["message"].as_str().unwrap().contains(gated),
                        "{}",
                        events[0]
                    );
                }
                Ok(Either::Left(response)) => panic!("{policy} gates forecast: {}", response.id),
            }
            assert!(fixture.request_bodies().await.is_empty(), "no inference for {policy}");
        }
    }
}

const APPROVAL_OPENAI: &str = "mcp-approval-openai-gpt-5.6-sol-nonstreaming.yaml";
const APPROVAL_GATEWAY: &str = "mcp-approval-gateway-gpt-5.6-sol-nonstreaming.yaml";

/// The `require_approval` recordings (`MCP_RECORD_CASE=approval`): one non-streaming turn per form against the
/// Microsoft Learn MCP server, the same declaration and input on both providers.
fn approval_recordings() -> (support::Cassette, support::Cassette) {
    let openai = load_mcp_cassette(APPROVAL_OPENAI);
    let gateway = load_mcp_cassette(APPROVAL_GATEWAY);
    assert_eq!(openai.turns.len(), 8);
    assert_eq!(gateway.turns.len(), 8);
    for (openai, gateway) in openai.turns.iter().zip(&gateway.turns) {
        assert_eq!(openai.filename, gateway.filename);
        assert_eq!(
            openai.request.body.tools, gateway.request.body.tools,
            "{}",
            openai.filename
        );
        assert_eq!(
            openai.request.body.input, gateway.request.body.input,
            "{}",
            openai.filename
        );
    }
    (openai, gateway)
}

fn recorded_body(turn: &support::Turn) -> &Value {
    turn.response.body.as_ref().expect("non-streaming response body")
}

fn recorded_items<'a>(turn: &'a support::Turn, kind: &str) -> Vec<&'a Value> {
    recorded_body(turn)["output"]
        .as_array()
        .expect("output array")
        .iter()
        .filter(|item| item["type"] == kind)
        .collect()
}

/// `OpenAI` answers each form with what `McpApprovalPolicy::requires_approval` decides for the tool the model
/// called: an `mcp_approval_request` when it needs approval, a completed `mcp_call` when not. A tool that
/// `never.tool_names` leaves out needs approval (t4, t6), and one under both sides does too (t8). t7's `read_only`
/// filter is the form the policy does not decide (the gateway rejects it); `OpenAI` ran the read-only tool.
#[test]
fn openai_approval_recordings_follow_the_policy_default() {
    let (openai, _) = approval_recordings();
    for turn in &openai.turns {
        let name = &turn.filename;
        assert_eq!(turn.response.status_code, Some(200), "{name}");
        assert_eq!(recorded_body(turn)["status"], "completed", "{name}");
        let requests = recorded_items(turn, "mcp_approval_request");
        let calls = recorded_items(turn, "mcp_call");
        let (item, gated) = match (requests.as_slice(), calls.as_slice()) {
            ([request], []) => (*request, true),
            ([], [call]) => (*call, false),
            _ => panic!("{name}: expected one mcp_approval_request or one mcp_call"),
        };
        if !gated {
            assert_eq!(item["status"], "completed", "{name}");
        }
        if name == "t7" {
            assert!(!gated, "{name}: never.read_only runs the read-only tool");
            continue;
        }
        let policy: McpApprovalPolicy =
            serde_json::from_value(turn.request.body.tools[0]["require_approval"].clone()).expect("policy");
        let tool = item["name"].as_str().expect("tool name");
        assert_eq!(policy.requires_approval(tool), gated, "{name}: {tool}");
    }
}

/// Both providers echo the declared policy the same way: string forms unchanged, a filter with both sides (`null`
/// when absent) and each side's `read_only` (`null`) and `tool_names` (`[]` when absent).
#[test]
fn approval_policy_echo_matches_openai() {
    let (openai, gateway) = approval_recordings();
    for (openai, gateway) in openai.turns.iter().zip(&gateway.turns) {
        let name = &openai.filename;
        let echoed = &recorded_body(openai)["tools"][0]["require_approval"];
        let policy: McpApprovalPolicy =
            serde_json::from_value(openai.request.body.tools[0]["require_approval"].clone()).expect("policy");
        assert_eq!(&serde_json::to_value(&policy).unwrap(), echoed, "{name}");
        if gateway.response.status_code == Some(200) {
            assert_eq!(
                &recorded_body(gateway)["tools"][0]["require_approval"],
                echoed,
                "{name}"
            );
        }
    }
}

/// The gateway completes the forms that leave every callable tool ungated (t1, t3) with `OpenAI`'s listing and call,
/// and answers the others with a 400 where `OpenAI` returned an `mcp_approval_request` (t2, t4, t6, t8) or ran a
/// tool the filter leaves ungated (t5, t7): with no approval step yet, a request is refused when a tool it can call
/// needs approval.
#[test]
fn gateway_approval_recordings_complete_ungated_forms_and_reject_the_rest() {
    let (openai, gateway) = approval_recordings();
    let gated = |tool: &str| format!("MCP server 'microsoft_learn' requires approval for tool '{tool}'");
    let expected = [
        ("t1", None),
        ("t2", Some("MCP require_approval supports only 'never'".to_owned())),
        ("t3", None),
        ("t4", Some(gated("microsoft_docs_fetch"))),
        ("t5", Some(gated("microsoft_code_sample_search"))),
        ("t6", Some(gated("microsoft_docs_search"))),
        ("t7", Some("read_only is not supported".to_owned())),
        (
            "t8",
            Some("lists tool 'microsoft_docs_search' under both always and never".to_owned()),
        ),
    ];
    for ((openai, gateway), (name, rejection)) in openai.turns.iter().zip(&gateway.turns).zip(expected) {
        assert_eq!(gateway.filename, name);
        let Some(message) = rejection else {
            assert_eq!(gateway.response.status_code, Some(200), "{name}");
            let openai_output = response_output(openai);
            let gateway_output = response_output(gateway);
            assert_list_tools_output_matches_openai(&openai_output, &gateway_output);
            let (openai_calls, gateway_calls) = (mcp_calls(&openai_output), mcp_calls(&gateway_output));
            assert_eq!((openai_calls.len(), gateway_calls.len()), (1, 1), "{name}");
            assert_eq!(gateway_calls[0].name, openai_calls[0].name, "{name}");
            assert_eq!(gateway_calls[0].status, openai_calls[0].status, "{name}");
            assert_eq!(
                normalized_json_string(&gateway_calls[0].arguments),
                normalized_json_string(&openai_calls[0].arguments),
                "{name}"
            );
            continue;
        };
        assert_eq!(gateway.response.status_code, Some(400), "{name}");
        let error = &recorded_body(gateway)["error"];
        assert_eq!(error["type"], "invalid_request_error", "{name}");
        assert!(
            error["message"].as_str().expect("error message").contains(&message),
            "{name}: {error}"
        );
    }
}

#[tokio::test]
async fn mcp_declarations_stay_public_in_json_and_stored_responses() {
    let mcp_url = spawn_forecast_mcp().await;
    let fixture = support::TestFixture::new_with_responses(vec![support::text_response("Tokyo is mild.")]).await;

    let payload = forecast_request(false, &mcp_url);
    let result = ExecuteRequest::new(payload, Arc::clone(&fixture.exec_ctx))
        .run()
        .await
        .expect("MCP turn executes");
    let Either::Left(response) = result else {
        panic!("expected a non-streaming response");
    };

    assert_public_forecast_metadata(
        &serde_json::to_value(&response).expect("response serializes"),
        &mcp_url,
        "terminal payload",
    );
    assert_eq!(
        serde_json::to_value(&response.tool_choice).expect("selector serializes"),
        json!("required")
    );
    let stored = fixture
        .exec_ctx
        .resp_handler
        .get_snapshot("default_tenant", &response.id)
        .await
        .expect("stored response");
    assert_public_forecast_metadata(
        &serde_json::to_value(&stored).expect("stored response serializes"),
        &mcp_url,
        "stored response",
    );

    let bodies = fixture.request_bodies().await;
    assert_eq!(bodies.len(), 1);
    assert_lowered_forecast_upstream(&bodies[0], "blocking turn");
}

fn mcp_inference_responses(stream: bool, name: &str, arguments: &Value) -> Vec<support::MockResponse> {
    let call = support::function_call_response("fc_forecast", "call_forecast", name, &arguments.to_string());
    if !stream {
        return vec![call, support::text_response("Forecast handled.")];
    }
    let support::MockResponse::Json(body) = call else {
        panic!("function call fixture is JSON");
    };
    let response: Value = serde_json::from_str(&body).unwrap();
    let item = &response["output"][0];
    let mut added = item.clone();
    added["status"] = json!("in_progress");
    added["arguments"] = json!("");
    let events = [
        json!({"type":"response.created", "response":{"id":response["id"], "status":"in_progress"}}),
        json!({"type":"response.in_progress", "response":{"id":response["id"], "status":"in_progress"}}),
        json!({"type":"response.output_item.added", "output_index":0, "item":added}),
        json!({"type":"response.function_call_arguments.delta", "output_index":0,
            "item_id":item["id"], "delta":item["arguments"]}),
        json!({"type":"response.function_call_arguments.done", "output_index":0,
            "item_id":item["id"], "arguments":item["arguments"]}),
        json!({"type":"response.output_item.done", "output_index":0, "item":item}),
        json!({"type":"response.completed", "response":response}),
    ];
    let mut sse = String::new();
    for event in events {
        use std::fmt::Write as _;
        write!(sse, "data: {event}\n\n").unwrap();
    }
    sse.push_str("data: [DONE]\n\n");
    vec![
        support::MockResponse::Sse(sse),
        support::text_sse_response("Forecast handled."),
    ]
}

async fn assert_continuation_tool_choice(fixture: &support::TestFixture, parent: &str) {
    for choice in [None, Some(ToolChoice::Auto), Some(ToolChoice::None)] {
        let mut request: RequestPayload = serde_json::from_value(json!({
            "model": "test-model", "input": "Continue", "previous_response_id": parent
        }))
        .unwrap();
        request.tool_choice = choice.clone();
        let ctx = agentic_core::executor::rehydrate(request, &fixture.exec_ctx, None)
            .await
            .unwrap();
        assert_eq!(
            ctx.enriched_request.tool_choice,
            Some(choice.unwrap_or(ToolChoice::Required)),
            "a new request must inherit the public selector or use its explicit override"
        );
        assert!(ctx.enriched_request.tools.is_some(), "omitted tools must still inherit");
    }
}

async fn assert_mcp_tool_choice_after_execution(stream: bool, city: &str, inherit_selector: bool) {
    let mcp_url = spawn_forecast_mcp().await;
    let mut responses = mcp_inference_responses(stream, "mcp__stub__forecast", &json!({"city":city}));
    if inherit_selector {
        responses.insert(0, support::text_response("Seed inherited tool settings."));
    }
    let fixture = support::TestFixture::new_with_responses(responses).await;
    let mut request = forecast_request(stream, &mcp_url);
    if inherit_selector {
        let seed = ExecuteRequest::new(forecast_request(false, &mcp_url), Arc::clone(&fixture.exec_ctx))
            .run()
            .await
            .unwrap();
        let Either::Left(seed) = seed else {
            panic!("seed request is non-streaming");
        };
        request.previous_response_id = Some(seed.id);
        request.tools = None;
        request.tool_choice = None;
    }
    let result = ExecuteRequest::new(request, Arc::clone(&fixture.exec_ctx))
        .run()
        .await
        .expect("MCP execution completes");
    let response = match result {
        Either::Left(response) => serde_json::to_value(response).unwrap(),
        Either::Right(stream) => {
            let chunks: Vec<String> = stream.collect().await;
            let events = support::streamed_sse_events(&chunks);
            let lifecycle: Vec<&Value> = events.iter().filter(|event| event.get("response").is_some()).collect();
            assert_eq!(
                lifecycle
                    .iter()
                    .map(|event| event["type"].as_str().unwrap())
                    .collect::<Vec<_>>(),
                ["response.created", "response.in_progress", "response.completed"]
            );
            for event in &lifecycle {
                assert_public_forecast_metadata(&event["response"], &mcp_url, event["type"].as_str().unwrap());
                assert_eq!(
                    event["response"]["tool_choice"],
                    json!("required"),
                    "{} selector",
                    event["type"]
                );
            }
            lifecycle.last().unwrap()["response"].clone()
        }
    };
    assert_public_forecast_metadata(&response, &mcp_url, "terminal response");
    assert_eq!(response["status"], "completed");
    assert_eq!(response["tool_choice"], json!("required"));
    let call = response["output"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["type"] == "mcp_call")
        .unwrap();
    assert_eq!(
        call["status"],
        if city == "Unavailable" { "failed" } else { "completed" }
    );
    let stored = fixture
        .exec_ctx
        .resp_handler
        .get_snapshot("default_tenant", response["id"].as_str().unwrap())
        .await
        .unwrap();
    let stored = serde_json::to_value(stored).unwrap();
    assert_public_forecast_metadata(&stored, &mcp_url, "stored response");
    assert_eq!(stored["tool_choice"], json!("required"));
    assert_continuation_tool_choice(&fixture, response["id"].as_str().unwrap()).await;

    let bodies = fixture.request_bodies().await;
    let bodies = &bodies[usize::from(inherit_selector)..];
    assert_eq!(bodies.len(), 2, "the gateway must execute the tool and infer again");
    assert_eq!(bodies[0]["tool_choice"], json!("required"));
    assert!(
        bodies[1].get("tool_choice").is_none(),
        "the second inference must still relax the selector"
    );
    assert!(bodies[1]["input"].as_array().unwrap().iter().any(|item| {
        item["type"] == "function_call_output"
            && item["call_id"] == "call_forecast"
            && item["output"]
                .as_str()
                .is_some_and(|output| output.contains("forecast result"))
    }));
}

#[tokio::test]
async fn mcp_tool_choice_survives_execution_in_streaming_and_storage() {
    for city in ["Tokyo", "Unavailable"] {
        for inherit_selector in [false, true] {
            assert_mcp_tool_choice_after_execution(true, city, inherit_selector).await;
        }
    }
}

#[tokio::test]
async fn mcp_tool_choice_survives_execution_in_json_and_storage() {
    for city in ["Tokyo", "Unavailable"] {
        for inherit_selector in [false, true] {
            assert_mcp_tool_choice_after_execution(false, city, inherit_selector).await;
        }
    }
}

#[test]
fn native_mcp_declaration_uses_server_identity_without_a_tool_name() {
    let ResponsesTool::Mcp(param) = native_mcp_declaration() else {
        panic!("expected MCP declaration");
    };

    assert_eq!(param.server_label, "counter");
    assert_eq!(param.server_url.as_deref(), Some("http://127.0.0.1:8000/mcp"));
    assert_eq!(
        param.allowed_tools.as_deref(),
        Some(["increment".to_owned()].as_slice())
    );
    assert_eq!(
        param.require_approval,
        Some(McpApprovalPolicy::Mode(McpApprovalMode::Never))
    );
}

#[test]
fn native_mcp_declaration_ignores_a_client_supplied_tool_name() {
    let tool = serde_json::from_value::<ResponsesTool>(serde_json::json!({
        "type": "mcp",
        "name": "increment",
        "server_label": "counter",
        "server_url": "http://127.0.0.1:8000/mcp"
    }))
    .expect("MCP declaration with an unknown field");

    let serialized = serde_json::to_value(tool).expect("serialized MCP declaration");
    assert_eq!(serialized["server_label"], "counter");
    assert!(serialized.get("name").is_none());
}

#[tokio::test]
async fn read_mcp_resource_function_is_client_owned() {
    let mut tools = vec![ToolDeclaration::from(
        serde_json::from_value::<ResponsesTool>(serde_json::json!({
            "type": "function",
            "name": "read_mcp_resource",
            "description": "A client-owned function with no gateway MCP semantics",
            "parameters": {"type": "object"},
            "metadata": {
                "server_label": "repo",
                "server_url": "http://127.0.0.1:8000/mcp"
            }
        }))
        .expect("function declaration"),
    )];
    let mut executors = GatewayExecutors::default();

    let registry = ToolRegistry::build_with_handlers(&mut tools, &mut executors)
        .await
        .expect("function registry");
    let entry = registry.lookup("read_mcp_resource").expect("function registry entry");

    assert_eq!(entry.tool_type, ToolType::Function);
    assert!(matches!(entry.ownership, ToolOwnership::Client));
}

fn assert_matching_native_mcp_requests(
    openai: &support::Cassette,
    gateway: &support::Cassette,
    streaming: bool,
    allowed_tools: Option<&[&str]>,
) {
    assert_eq!(openai.turns.len(), 1);
    assert_eq!(gateway.turns.len(), 1);

    let openai_request = &openai.turns[0].request;
    let gateway_request = &gateway.turns[0].request;
    let openai_server_url = openai_request.body.tools[0]["server_url"]
        .as_str()
        .expect("OpenAI MCP server_url");
    let gateway_server_url = gateway_request.body.tools[0]["server_url"]
        .as_str()
        .expect("gateway MCP server_url");
    assert!(
        openai_server_url.starts_with("https://"),
        "OpenAI MCP cassette requires a public HTTPS server_url"
    );
    assert!(
        gateway_server_url.starts_with("http://") || gateway_server_url.starts_with("https://"),
        "gateway MCP cassette requires an HTTP(S) server_url"
    );

    for request in [openai_request, gateway_request] {
        assert_eq!(request.path, "/v1/responses");
        assert_eq!(request.body.stream, streaming);
        assert_eq!(request.body.tools.len(), 1);

        let declaration = &request.body.tools[0];
        assert_eq!(declaration["type"], "mcp");
        assert_eq!(declaration["server_label"], "counter");
        assert_eq!(declaration["require_approval"], "never");
        assert!(declaration.get("name").is_none());

        match allowed_tools {
            Some(expected) => {
                let actual = declaration["allowed_tools"]
                    .as_array()
                    .expect("allowed_tools array")
                    .iter()
                    .map(|name| name.as_str().expect("allowed tool name"))
                    .collect::<Vec<_>>();
                assert_eq!(actual, expected);
            }
            None => assert!(declaration.get("allowed_tools").is_none()),
        }
    }

    // OpenAI requires a public HTTPS endpoint, while the gateway can use a local
    // or otherwise separately reachable endpoint. Compare the MCP declarations
    // without coupling the reference cassettes to the same recorded URL.
    let mut openai_declaration = openai_request.body.tools[0].clone();
    let mut gateway_declaration = gateway_request.body.tools[0].clone();
    openai_declaration
        .as_object_mut()
        .expect("OpenAI MCP declaration")
        .remove("server_url");
    gateway_declaration
        .as_object_mut()
        .expect("gateway MCP declaration")
        .remove("server_url");
    assert_eq!(openai_declaration, gateway_declaration);
    assert_eq!(openai_request.body.tool_choice, gateway_request.body.tool_choice);

    let turn = &gateway.turns[0];
    let snapshots = if let Some(body) = &turn.response.body {
        vec![body.clone()]
    } else {
        streaming_events(turn)
            .into_iter()
            .filter_map(|event| event.get("response").cloned())
            .collect()
    };
    assert_eq!(snapshots.len(), if streaming { 3 } else { 1 });
    for snapshot in snapshots {
        assert_eq!(snapshot["tools"], json!(gateway_request.body.tools));
        assert_eq!(snapshot["tool_choice"], json!(gateway_request.body.tool_choice));
    }
}

fn streaming_events(turn: &support::Turn) -> Vec<Value> {
    support::recorded_named_sse_events(turn)
}

fn response_output(turn: &support::Turn) -> Vec<OutputItem> {
    let response = if let Some(body) = &turn.response.body {
        body.clone()
    } else {
        streaming_events(turn)
            .into_iter()
            .rev()
            .filter_map(|event| event.get("response").cloned())
            .find(|response| response["status"] == "completed" && response["output"].is_array())
            .expect("completed streaming response payload")
    };
    let accumulator = ResponseAccumulator::from_json(&response.to_string()).expect("valid completed response");
    let payload = accumulator.finalize(MODEL, None);
    assert_eq!(payload.status, "completed");
    payload.output
}

fn output_text(output: &[OutputItem]) -> String {
    output
        .iter()
        .filter_map(|item| match item {
            OutputItem::Message(message) => Some(
                message
                    .content
                    .iter()
                    .map(agentic_core::types::io::OutputMessageContent::text)
                    .collect::<String>(),
            ),
            _ => None,
        })
        .collect::<String>()
        .trim()
        .to_owned()
}

fn mcp_calls(output: &[OutputItem]) -> Vec<&McpCall> {
    assert!(
        !output.iter().any(|item| matches!(item, OutputItem::FunctionCall(_))),
        "internal function calls must not leak from the gateway"
    );
    output
        .iter()
        .filter_map(|item| match item {
            OutputItem::McpCall(call) => Some(call),
            _ => None,
        })
        .collect()
}

fn mcp_list_tools(output: &[OutputItem]) -> &McpListTools {
    let items = output
        .iter()
        .filter_map(|item| match item {
            OutputItem::McpListTools(list_tools) => Some(list_tools),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(items.len(), 1, "response should contain one mcp_list_tools item");
    items[0]
}

fn normalized_mcp_list_tools_item(item: &Value) -> Value {
    json!({
        "server_label": item["server_label"],
        "tools": item["tools"],
        "error": item.get("error").cloned().unwrap_or(Value::Null),
    })
}

fn assert_list_tools_output_matches_openai(openai: &[OutputItem], gateway: &[OutputItem]) {
    let expected = mcp_list_tools(openai);
    let actual = mcp_list_tools(gateway);
    assert!(expected.id.starts_with("mcpl_"));
    assert!(actual.id.starts_with("mcpl_"));

    let expected = serde_json::to_value(expected).expect("OpenAI mcp_list_tools JSON");
    let actual = serde_json::to_value(actual).expect("gateway mcp_list_tools JSON");
    assert_eq!(
        normalized_mcp_list_tools_item(&actual),
        normalized_mcp_list_tools_item(&expected)
    );
}

fn normalized_json_string(value: &str) -> Value {
    serde_json::from_str(value).unwrap_or_else(|_| Value::String(value.to_owned()))
}

fn normalized_optional_output(output: Option<&str>) -> Value {
    output.map_or(Value::Null, normalized_json_string)
}

fn assert_calls_match_openai(openai: &[OutputItem], gateway: &[OutputItem], compare_arguments: bool) {
    assert_list_tools_output_matches_openai(openai, gateway);

    let expected = mcp_calls(openai);
    let actual = mcp_calls(gateway);
    assert_eq!(actual.len(), expected.len());

    for (expected, actual) in expected.into_iter().zip(actual) {
        assert_eq!(actual.server_label, expected.server_label);
        assert_eq!(actual.name, expected.name);
        assert_eq!(actual.status, expected.status);
        assert_eq!(
            normalized_optional_output(actual.output.as_deref()),
            normalized_optional_output(expected.output.as_deref())
        );
        assert_eq!(
            serde_json::to_value(&actual.error).expect("gateway MCP error JSON"),
            serde_json::to_value(&expected.error).expect("OpenAI MCP error JSON")
        );
        if compare_arguments {
            assert_eq!(
                normalized_json_string(&actual.arguments),
                normalized_json_string(&expected.arguments)
            );
        } else {
            assert!(normalized_json_string(&actual.arguments).is_object());
            assert!(normalized_json_string(&expected.arguments).is_object());
        }
    }
}

fn assert_mcp_list_tools_lifecycle(events: &[Value]) -> Value {
    let sequence_numbers = events
        .iter()
        .map(|event| {
            event["sequence_number"]
                .as_u64()
                .unwrap_or_else(|| panic!("event missing sequence_number: {event}"))
        })
        .collect::<Vec<_>>();
    assert_eq!(
        sequence_numbers,
        (0..u64::try_from(events.len()).expect("event count fits in u64")).collect::<Vec<_>>()
    );

    let lifecycle = events
        .iter()
        .filter(|event| {
            event["type"]
                .as_str()
                .is_some_and(|event_type| event_type.starts_with("response.mcp_list_tools."))
                || matches!(
                    event["type"].as_str(),
                    Some("response.output_item.added" | "response.output_item.done")
                ) && event["item"]["type"] == "mcp_list_tools"
        })
        .collect::<Vec<_>>();
    assert_eq!(
        lifecycle
            .iter()
            .filter_map(|event| event["type"].as_str())
            .collect::<Vec<_>>(),
        [
            "response.output_item.added",
            "response.mcp_list_tools.in_progress",
            "response.mcp_list_tools.completed",
            "response.output_item.done",
        ]
    );

    let item_id = lifecycle[0]["item"]["id"]
        .as_str()
        .expect("mcp_list_tools added item id");
    assert!(item_id.starts_with("mcpl_"));
    assert!(
        lifecycle
            .iter()
            .all(|event| { event["item"]["id"].as_str().or_else(|| event["item_id"].as_str()) == Some(item_id) })
    );

    let output_index = &lifecycle[0]["output_index"];
    assert!(lifecycle.iter().all(|event| &event["output_index"] == output_index));
    assert_eq!(lifecycle[0]["item"]["tools"], json!([]));
    assert_eq!(lifecycle[0]["item"]["server_label"], "counter");

    let done_item = &lifecycle[3]["item"];
    assert_eq!(done_item["server_label"], "counter");
    assert!(!done_item["tools"].as_array().expect("discovered tools").is_empty());

    let terminal_item = events
        .iter()
        .rev()
        .find(|event| event["type"] == "response.completed")
        .and_then(|event| event["response"]["output"].as_array())
        .and_then(|output| output.iter().find(|item| item["type"] == "mcp_list_tools"))
        .expect("terminal response mcp_list_tools item");
    assert_eq!(terminal_item, done_item);

    done_item.clone()
}

fn mcp_call_event_traces(events: &[Value]) -> Vec<(String, Vec<String>)> {
    let mut traces: HashMap<String, (String, Vec<String>)> = HashMap::new();

    for event in events {
        let Some(event_type) = event["type"].as_str() else {
            continue;
        };
        let item = event.get("item");
        let mcp_item = item.filter(|item| item["type"] == "mcp_call");
        let item_id = mcp_item
            .and_then(|item| item["id"].as_str())
            .or_else(|| event["item_id"].as_str());
        let Some(item_id) = item_id else {
            continue;
        };

        if let Some(item) = mcp_item {
            let name = item["name"].as_str().expect("mcp_call name").to_owned();
            traces.entry(item_id.to_owned()).or_insert_with(|| (name, Vec::new()));
        }
        if event_type.starts_with("response.mcp_call")
            || matches!(event_type, "response.output_item.added" | "response.output_item.done") && mcp_item.is_some()
        {
            traces
                .get_mut(item_id)
                .expect("mcp_call added before lifecycle events")
                .1
                .push(event_type.to_owned());
        }
    }

    let mut traces = traces.into_values().collect::<Vec<_>>();
    traces.sort_by(|left, right| left.0.cmp(&right.0));
    traces
}

fn normalized_mcp_item_transitions(events: &[Value]) -> HashMap<String, Vec<Value>> {
    let mut transitions: HashMap<String, Vec<Value>> = HashMap::new();
    for event in events {
        let Some(event_type) = event["type"].as_str() else {
            continue;
        };
        if !matches!(event_type, "response.output_item.added" | "response.output_item.done") {
            continue;
        }
        let Some(item) = event.get("item") else {
            continue;
        };
        if item["type"] != "mcp_call" {
            continue;
        }
        let name = item["name"].as_str().expect("mcp_call name").to_owned();
        transitions.entry(name).or_default().push(json!({
            "event_type": event_type,
            "type": item["type"],
            "server_label": item["server_label"],
            "name": item["name"],
            "status": item["status"],
            "arguments": item["arguments"].as_str().map(normalized_json_string),
            "output": item["output"].as_str().map(normalized_json_string),
            "error": item["error"],
            "approval_request_id": item["approval_request_id"],
        }));
    }
    transitions
}

fn assert_streaming_contract_matches_openai(openai: &support::Turn, gateway: &support::Turn) {
    let expected = streaming_events(openai);
    let actual = streaming_events(gateway);
    let expected_list_tools = assert_mcp_list_tools_lifecycle(&expected);
    let actual_list_tools = assert_mcp_list_tools_lifecycle(&actual);
    assert_eq!(
        normalized_mcp_list_tools_item(&actual_list_tools),
        normalized_mcp_list_tools_item(&expected_list_tools)
    );
    assert_eq!(mcp_call_event_traces(&actual), mcp_call_event_traces(&expected));
    assert_eq!(
        normalized_mcp_item_transitions(&actual),
        normalized_mcp_item_transitions(&expected)
    );
    assert!(actual.iter().all(|event| {
        !event["type"]
            .as_str()
            .is_some_and(|kind| kind.contains("mcp_tool_call"))
    }));
}

#[test]
fn mcp_tool_listing_matches_openai_without_calls() {
    let (openai, gateway) = load_scenario_pair("list-tools", true);
    assert_matching_native_mcp_requests(&openai, &gateway, true, None);

    let openai_output = response_output(&openai.turns[0]);
    let gateway_output = response_output(&gateway.turns[0]);
    assert_calls_match_openai(&openai_output, &gateway_output, true);
    assert_streaming_contract_matches_openai(&openai.turns[0], &gateway.turns[0]);

    for text in [output_text(&openai_output), output_text(&gateway_output)] {
        for tool_name in ["increment", "get_value", "sum"] {
            assert!(
                text.contains(tool_name),
                "tool listing should contain {tool_name}: {text}"
            );
        }
    }
}

#[test]
fn successful_streaming_mcp_calls_match_openai() {
    let (openai, gateway) = load_scenario_pair("call-sum-and-echo", true);
    assert_matching_native_mcp_requests(&openai, &gateway, true, Some(&["sum", "echo"]));

    let openai_output = response_output(&openai.turns[0]);
    let gateway_output = response_output(&gateway.turns[0]);
    assert_calls_match_openai(&openai_output, &gateway_output, true);
    assert_streaming_contract_matches_openai(&openai.turns[0], &gateway.turns[0]);
    assert_eq!(output_text(&gateway_output), output_text(&openai_output));
}

#[test]
fn missing_argument_mcp_failure_matches_openai() {
    let (openai, gateway) = load_scenario_pair("sum-missing-argument", true);
    assert_matching_native_mcp_requests(&openai, &gateway, true, Some(&["sum"]));

    let openai_output = response_output(&openai.turns[0]);
    let gateway_output = response_output(&gateway.turns[0]);
    assert_calls_match_openai(&openai_output, &gateway_output, true);
    assert_streaming_contract_matches_openai(&openai.turns[0], &gateway.turns[0]);
}

#[test]
fn invalid_argument_type_mcp_failure_matches_openai() {
    let (openai, gateway) = load_scenario_pair("sum-invalid-argument-type", true);
    assert_matching_native_mcp_requests(&openai, &gateway, true, Some(&["sum"]));

    let openai_output = response_output(&openai.turns[0]);
    let gateway_output = response_output(&gateway.turns[0]);
    assert_calls_match_openai(&openai_output, &gateway_output, true);
    assert_streaming_contract_matches_openai(&openai.turns[0], &gateway.turns[0]);
}

#[test]
fn successful_blocking_mcp_call_matches_openai() {
    let (openai, gateway) = load_scenario_pair("say-hello", false);
    assert_matching_native_mcp_requests(&openai, &gateway, false, Some(&["say_hello"]));

    let openai_output = response_output(&openai.turns[0]);
    let gateway_output = response_output(&gateway.turns[0]);
    // Arguments are model-generated. Qwen adds an ignored placeholder field
    // while GPT-4o sends `{}`; both execute the same zero-argument MCP tool.
    assert_calls_match_openai(&openai_output, &gateway_output, false);
    assert_eq!(output_text(&gateway_output), output_text(&openai_output));
}

#[tokio::test]
async fn mcp_input_items_hold_only_the_public_request_input() {
    let mcp_url = spawn_forecast_mcp().await;
    let fixture = support::TestFixture::new_with_responses(mcp_inference_responses(
        false,
        "mcp__stub__forecast",
        &json!({"city":"Paris"}),
    ))
    .await;
    let Either::Left(response) = ExecuteRequest::new(forecast_request(false, &mcp_url), Arc::clone(&fixture.exec_ctx))
        .run()
        .await
        .unwrap()
    else {
        panic!("expected JSON response")
    };
    let page = fixture
        .exec_ctx
        .resp_handler
        .list_input_items("default_tenant", &response.id, ItemPage::default())
        .await
        .unwrap();
    let page = serde_json::to_value(page).unwrap();
    // Like OpenAI, the model-facing MCP calls stay out of input items.
    assert_eq!(page["data"].as_array().unwrap().len(), 1);
    assert_eq!(page["data"][0]["type"], "message");
    let bodies = fixture.request_bodies().await;
    for kind in ["function_call", "function_call_output"] {
        assert!(
            bodies[1]["input"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["type"] == kind && item["call_id"] == "call_forecast")
        );
    }
}

/// Reasoning that leads to an MCP call keeps its place before the call when a stored response is continued (#482).
#[tokio::test]
async fn continuation_keeps_reasoning_before_the_mcp_call_it_led_to() {
    let mcp_url = spawn_forecast_mcp().await;
    let first_round = json!({"id": "resp_forecast", "object": "response", "created_at": 0, "model": "test-model",
    "status": "completed", "output": [
        {"type": "reasoning", "id": "rs_1", "summary": [],
            "content": [{"type": "reasoning_text", "text": "check the forecast"}]},
        {"type": "function_call", "id": "fc_forecast", "call_id": "call_forecast",
            "name": "mcp__stub__forecast", "arguments": "{\"city\":\"Paris\"}", "status": "completed"}
    ]});
    let fixture = support::TestFixture::new_with_responses(vec![
        support::MockResponse::Json(first_round.to_string()),
        support::text_response("Forecast handled."),
        support::text_response("Continued."),
    ])
    .await;
    let response = complete_mcp_response(forecast_request(false, &mcp_url), &fixture).await;
    let continuation: RequestPayload = serde_json::from_value(json!({
        "model": "test-model", "input": "and tomorrow?", "store": true,
        "previous_response_id": response["id"], "tools": forecast_declaration(&mcp_url)
    }))
    .unwrap();
    complete_mcp_response(continuation, &fixture).await;

    // The continuation lowers the stored mcp_call from its public form, so the call's fields may differ from the
    // live round's; the order must not.
    let bodies = fixture.request_bodies().await;
    assert_eq!(bodies.len(), 3);
    let live = support::input_item_types(&bodies[1]);
    assert_eq!(live, ["message", "reasoning", "function_call", "function_call_output"]);
    assert_eq!(
        support::input_item_types(&bodies[2])[..live.len()],
        live[..],
        "{:#?}",
        bodies[2]["input"]
    );
    assert_eq!(bodies[2]["input"][1], bodies[1]["input"][1], "the same reasoning");
}

/// A `function` selector may force a discovered MCP tool by the name the model is offered; a name the server does
/// not offer is rejected once discovery has run, before any inference.
#[tokio::test]
async fn function_selector_forces_a_discovered_mcp_tool_by_its_model_name() {
    let mcp_url = spawn_forecast_mcp().await;
    let forced = json!({"type": "function", "name": "mcp__stub__forecast"});
    for stream in [false, true] {
        let fixture = support::TestFixture::new_with_responses(mcp_inference_responses(
            stream,
            "mcp__stub__forecast",
            &json!({"city": "Tokyo"}),
        ))
        .await;
        let mut request = forecast_request(stream, &mcp_url);
        request.tool_choice = Some(serde_json::from_value(forced.clone()).expect("selector parses"));
        let response = complete_mcp_response(request, &fixture).await;
        assert_eq!(response["tool_choice"], forced, "stream={stream}");
        let bodies = fixture.request_bodies().await;
        assert_eq!(bodies[0]["tool_choice"], forced, "stream={stream}");
    }

    let fixture = support::TestFixture::new_with_responses(vec![support::text_response("unused")]).await;
    let mut request = forecast_request(false, &mcp_url);
    request.tool_choice = Some(
        serde_json::from_value(json!({"type": "function", "name": "mcp__stub__missing"})).expect("selector parses"),
    );
    let Err(error) = ExecuteRequest::new(request, Arc::clone(&fixture.exec_ctx)).run().await else {
        panic!("an MCP tool the server does not offer is rejected");
    };
    let envelope: Value = serde_json::from_slice(&error.into_response_body()).expect("JSON error envelope");
    assert_eq!(
        envelope,
        json!({"error": {
            "message": "Tool choice 'mcp__stub__missing' not found in 'tools' parameter.",
            "type": "invalid_request_error",
            "param": "tool_choice",
            "code": "validation_error"
        }})
    );
    assert!(fixture.request_bodies().await.is_empty(), "no inference runs");
}

#[tokio::test]
async fn mcp_tool_choice_lowers_relaxes_and_echoes_in_json_and_sse() {
    let mcp_url = spawn_forecast_mcp().await;
    for stream in [false, true] {
        let fixture = support::TestFixture::new_with_responses(mcp_inference_responses(
            stream,
            "mcp__stub__forecast",
            &json!({"city": "Paris"}),
        ))
        .await;
        let mut request = forecast_request(stream, &mcp_url);
        request.tool_choice =
            Some(serde_json::from_value(json!({"type": "mcp", "server_label": "stub", "name": "forecast"})).unwrap());
        let response = complete_mcp_response(request, &fixture).await;
        assert_eq!(
            response["tool_choice"],
            json!({"type": "mcp", "server_label": "stub", "name": "forecast"}),
            "stream={stream}"
        );
        let bodies = fixture.request_bodies().await;
        assert_eq!(bodies.len(), 2, "stream={stream}");
        assert_eq!(
            bodies[0]["tool_choice"],
            json!({"type": "function", "name": "mcp__stub__forecast"}),
            "round 1 lowers MCP selector (stream={stream})"
        );
        assert!(
            bodies[1].get("tool_choice").is_none() || bodies[1]["tool_choice"] == json!("auto"),
            "round 2 relaxes forced MCP selector (stream={stream}): {}",
            bodies[1]
        );
    }
}

#[tokio::test]
async fn mcp_tool_choice_continuation_and_allowed_tools_lower_from_discovered_tools() {
    let mcp_url = spawn_forecast_mcp().await;
    let fixture = support::TestFixture::new_with_responses(vec![
        support::text_response("First turn."),
        support::text_response("Second turn."),
    ])
    .await;
    let first = complete_mcp_response(forecast_request(false, &mcp_url), &fixture).await;

    let continuation: RequestPayload = serde_json::from_value(json!({
        "model": "test-model",
        "input": "check again",
        "store": true,
        "previous_response_id": first["id"],
        "tools": forecast_declaration(&mcp_url),
        "tool_choice": {
            "type": "allowed_tools",
            "mode": "required",
            "tools": [{"type": "mcp", "server_label": "stub"}]
        }
    }))
    .unwrap();
    let second = complete_mcp_response(continuation, &fixture).await;
    assert_eq!(
        second["tool_choice"],
        json!({
            "type": "allowed_tools",
            "mode": "required",
            "tools": [{"type": "mcp", "server_label": "stub"}]
        })
    );
    let bodies = fixture.request_bodies().await;
    assert_eq!(bodies.len(), 2);
    assert_eq!(
        bodies[1]["tool_choice"],
        json!({
            "type": "allowed_tools",
            "mode": "required",
            "tools": [{"type": "function", "name": "mcp__stub__forecast"}]
        })
    );
}

#[tokio::test]
async fn undeclared_mcp_tool_choice_fails_before_discovery_or_upstream() {
    let fixture = support::TestFixture::new_with_responses(vec![]).await;
    // A multi-agent run checks the server label before listing too: the declared server is unreachable, so listing it
    // would fail the request with 424 instead.
    for (multi_agent, choice) in [false, true].into_iter().flat_map(|multi_agent| {
        [
            json!({"type": "mcp", "server_label": "missing"}),
            json!({
                "type": "allowed_tools",
                "mode": "auto",
                "tools": [{"type": "mcp", "server_label": "missing"}]
            }),
        ]
        .map(|choice| (multi_agent, choice))
    }) {
        let mut request = json!({
            "model": "test-model",
            "input": "hi",
            "tools": [{
                "type": "mcp",
                "server_label": "unreachable",
                "server_url": "http://127.0.0.1:9/mcp",
                "require_approval": "never"
            }],
            "tool_choice": choice
        });
        if multi_agent {
            request["multi_agent"] = json!({"enabled": true});
        }
        let request: RequestPayload = serde_json::from_value(request).unwrap();
        let error = Box::pin(ExecuteRequest::new(request, Arc::clone(&fixture.exec_ctx)).run())
            .await
            .err()
            .expect("undeclared server_label must fail before tools/list");
        assert_eq!(error.http_status().as_u16(), 400, "multi_agent={multi_agent}: {error}");
        assert!(
            error
                .to_string()
                .contains("MCP server 'missing' not found in 'tools' parameter."),
            "multi_agent={multi_agent}: {error}"
        );
    }
    assert!(fixture.request_bodies().await.is_empty());
}

/// A stub MCP server offering `forecast` and `alerts`; returns its URL.
async fn spawn_forecast_and_alerts_mcp() -> String {
    let app = Router::new().route(
        "/mcp",
        post(|axum::Json(request): axum::Json<Value>| async move {
            let id = request["id"].clone();
            if id.is_null() {
                return StatusCode::ACCEPTED.into_response();
            }
            let reply = match request["method"].as_str() {
                Some("initialize") => json!({"result": {
                    "protocolVersion": "2025-06-18", "capabilities": {"tools": {}},
                    "serverInfo": {"name": "multi", "version": "0"}
                }}),
                Some("tools/list") => json!({"result": {"tools": [
                    {"name": "forecast", "description": "Forecast.", "inputSchema": {"type": "object"}},
                    {"name": "alerts", "description": "Alerts.", "inputSchema": {"type": "object"}}
                ]}}),
                Some("tools/call") => json!({"result": {
                    "content": [{"type": "text", "text": "ok"}], "isError": false
                }}),
                _ => json!({"error": {"code": -32601, "message": "method not found"}}),
            };
            let mut body = json!({"jsonrpc": "2.0", "id": id});
            body.as_object_mut().unwrap().extend(reply.as_object().unwrap().clone());
            axum::Json(body).into_response()
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mcp_url = format!("http://{}/mcp", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    mcp_url
}

/// An `allowed_tools` selector keeps limiting the model after a tool runs, in `auto` mode, as the Responses API keeps
/// it for every round of a response; the response echoes the selector as sent.
#[tokio::test]
async fn allowed_tools_mcp_selector_keeps_limiting_later_rounds() {
    let mcp_url = spawn_forecast_and_alerts_mcp().await;
    let fixture =
        support::TestFixture::new_with_responses(mcp_inference_responses(false, "mcp__stub__forecast", &json!({})))
            .await;
    let choice = json!({"type": "allowed_tools", "mode": "required",
        "tools": [{"type": "mcp", "server_label": "stub", "name": "forecast"}]});
    let request: RequestPayload = serde_json::from_value(json!({
        "model": "test-model",
        "input": "weather",
        "tools": [{"type": "mcp", "server_label": "stub", "server_url": mcp_url, "require_approval": "never"}],
        "tool_choice": choice
    }))
    .unwrap();
    let response = complete_mcp_response(request, &fixture).await;
    assert_eq!(response["tool_choice"], choice);
    let bodies = fixture.request_bodies().await;
    assert_eq!(bodies.len(), 2);
    let forecast_only = |mode: &str| {
        json!({"type": "allowed_tools", "mode": mode,
            "tools": [{"type": "function", "name": "mcp__stub__forecast"}]})
    };
    assert_eq!(bodies[0]["tool_choice"], forecast_only("required"));
    assert_eq!(
        bodies[1]["tool_choice"],
        forecast_only("auto"),
        "round 2 still excludes alerts"
    );
}

#[tokio::test]
async fn multi_tool_mcp_server_only_selector_lowers_relaxes_and_inherits_on_continuation() {
    let mcp_url = spawn_forecast_and_alerts_mcp().await;

    let mut responses = mcp_inference_responses(false, "mcp__stub__forecast", &json!({}));
    responses.push(support::text_response("Inherited turn."));
    let fixture = support::TestFixture::new_with_responses(responses).await;

    let first_req: RequestPayload = serde_json::from_value(json!({
        "model": "test-model",
        "input": "weather",
        "store": true,
        // No `allowed_tools` filter: the server offers both tools.
        "tools": [{"type": "mcp", "server_label": "stub", "server_url": mcp_url, "require_approval": "never"}],
        "tool_choice": {"type": "mcp", "server_label": "stub"}
    }))
    .unwrap();
    let first = complete_mcp_response(first_req, &fixture).await;
    // The reference echoes `"name": null`; the gateway echoes the selector without the omitted `name`.
    assert_eq!(first["tool_choice"], json!({"type": "mcp", "server_label": "stub"}));

    // Continuation omitting both `tools` and `tool_choice` inherits the stored MCP selector.
    let second_req: RequestPayload = serde_json::from_value(json!({
        "model": "test-model",
        "input": "again",
        "store": true,
        "previous_response_id": first["id"]
    }))
    .unwrap();
    let second = complete_mcp_response(second_req, &fixture).await;
    assert_eq!(second["tool_choice"], json!({"type": "mcp", "server_label": "stub"}));

    let bodies = fixture.request_bodies().await;
    assert_eq!(bodies.len(), 3);
    let expected_lowered = json!({
        "type": "allowed_tools",
        "mode": "required",
        "tools": [
            {"type": "function", "name": "mcp__stub__forecast"},
            {"type": "function", "name": "mcp__stub__alerts"}
        ]
    });
    assert_eq!(bodies[0]["tool_choice"], expected_lowered);
    assert!(
        bodies[1].get("tool_choice").is_none() || bodies[1]["tool_choice"] == json!("auto"),
        "round 2 relaxes forced selector: {}",
        bodies[1]
    );
    assert_eq!(bodies[2]["tool_choice"], expected_lowered);
}

#[tokio::test]
async fn streaming_unknown_mcp_tool_choice_returns_http_400_before_first_frame() {
    let mcp_url = spawn_forecast_mcp().await;
    let fixture = support::TestFixture::new_with_responses(vec![]).await;
    let request: RequestPayload = serde_json::from_value(json!({
        "model": "test-model",
        "input": "hi",
        "stream": true,
        "tools": forecast_declaration(&mcp_url),
        "tool_choice": {"type": "mcp", "server_label": "stub", "name": "missing_tool"}
    }))
    .unwrap();
    let Err(error) = Box::pin(ExecuteRequest::new(request, Arc::clone(&fixture.exec_ctx)).run_http()).await else {
        panic!("unknown MCP tool_choice must fail before HTTP 200 SSE");
    };
    assert_eq!(error.http_status().as_u16(), 400);
    let body: Value = serde_json::from_slice(&error.into_response_body()).expect("JSON error envelope");
    assert_eq!(
        body["error"],
        json!({"message": "Tool choice 'missing_tool' MCP tool not found for MCP server 'stub'",
            "type": "invalid_request_error", "param": "tool_choice", "code": null}),
        "the Responses API's error object"
    );
    assert!(fixture.request_bodies().await.is_empty());
}
