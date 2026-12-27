//! Responses report the sampling values the upstream used, on every client surface.

use std::time::Duration;

use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::task::JoinHandle;
use tokio_tungstenite::{connect_async, tungstenite::Message};

use super::*;

/// A model server whose responses report `reported`, whatever the request sets.
async fn spawn_upstream(reported: Value) -> (String, JoinHandle<()>) {
    let app = Router::new().route(
        "/v1/responses",
        post(move |axum::Json(request): axum::Json<Value>| async move {
            let response = |status: &str| {
                let mut response = json!({"id":"resp_upstream","object":"response","created_at":0,
                    "model":"test","status":status,"output":[]});
                response
                    .as_object_mut()
                    .unwrap()
                    .extend(reported.as_object().unwrap().clone());
                response
            };
            if request["stream"] == true {
                let events = [
                    json!({"type":"response.created","response":response("in_progress")}),
                    json!({"type":"response.in_progress","response":response("in_progress")}),
                    json!({"type":"response.completed","response":response("completed")}),
                ];
                ([(header::CONTENT_TYPE, "text/event-stream")], encode_sse_events(events)).into_response()
            } else {
                axum::Json(response("completed")).into_response()
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), upstream)
}

async fn sse_lifecycle(gateway_url: &str, request: &Value) -> Vec<Value> {
    let mut request = request.clone();
    request["stream"] = json!(true);
    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/responses"))
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    sse_events(&response.text().await.unwrap())
}

async fn websocket_lifecycle(gateway_url: &str, request: &Value) -> Vec<Value> {
    let url = format!("{}/v1/responses", gateway_url.replacen("http://", "ws://", 1));
    let (mut socket, _) = connect_async(url).await.unwrap();
    let mut request = request.clone();
    request["type"] = json!("response.create");
    socket.send(Message::Text(request.to_string().into())).await.unwrap();
    let mut events: Vec<Value> = Vec::new();
    while events.last().is_none_or(|event| event["type"] != "response.completed") {
        let message = tokio::time::timeout(Duration::from_secs(5), socket.next()).await;
        if let Message::Text(text) = message.expect("WebSocket event").unwrap().unwrap() {
            events.push(serde_json::from_str(&text).unwrap());
            assert_ne!(events.last().unwrap()["type"], "error", "{events:?}");
        }
    }
    events
}

async fn retrieve(gateway_url: &str, response: &Value) -> Value {
    let url = format!("{gateway_url}/v1/responses/{}", response["id"].as_str().unwrap());
    reqwest::get(url).await.unwrap().json().await.unwrap()
}

#[tokio::test]
async fn every_surface_reports_the_values_used() {
    let served = json!({"temperature":0.6,"top_p":0.95,"presence_penalty":0.0,"frequency_penalty":0.1,
        "top_logprobs":1,"service_tier":"auto"});
    let unreported = json!({"temperature":null,"top_p":null,"presence_penalty":null,"frequency_penalty":null,
        "top_logprobs":null,"service_tier":null});
    let explicit = json!({"temperature":0.3,"top_p":0.5,"presence_penalty":0.5,"frequency_penalty":-0.25,
        "top_logprobs":-1});
    for (case, reported, settings, expected) in [
        ("vLLM reports its defaults", served.clone(), json!({}), served.clone()),
        (
            "the upstream overrides the request",
            served.clone(),
            explicit.clone(),
            served,
        ),
        (
            "SGLang reports null and nothing is set",
            unreported.clone(),
            json!({}),
            json!({"temperature":1.0,"top_p":1.0,"presence_penalty":0.0,"frequency_penalty":0.0,
                "top_logprobs":0,"service_tier":"default"}),
        ),
        (
            "SGLang reports null and all are set",
            unreported,
            explicit.clone(),
            explicit,
        ),
        (
            "each value has its own source",
            json!({"temperature":0.6,"top_p":null,"presence_penalty":0.0}),
            json!({"temperature":0.3,"presence_penalty":0.5,"frequency_penalty":-0.25,"top_logprobs":2}),
            json!({"temperature":0.6,"top_p":1.0,"presence_penalty":0.0,"frequency_penalty":-0.25,
                "top_logprobs":2}),
        ),
        (
            "a compaction reports its summary, which ran without the request's values",
            json!({"temperature":0.6,"top_p":null,"output":[{"type":"message","id":"msg_summary","role":"assistant",
                "status":"completed","content":[{"type":"output_text","text":"summary","annotations":[]}]}]}),
            json!({"temperature":0.3,"top_p":0.5,
                "input":[{"role":"user","content":"hi"},{"type":"compaction_trigger"}]}),
            json!({"temperature":0.6,"top_p":1.0}),
        ),
    ] {
        let (llm_url, upstream) = spawn_upstream(reported).await;
        let fixture = storage_backed_state(&llm_url).await;
        let (gateway_url, gateway) = spawn_gateway(fixture.state.clone()).await;
        let mut request = json!({"model":"test","input":"hi"});
        request
            .as_object_mut()
            .unwrap()
            .extend(settings.as_object().unwrap().clone());

        let body = post_response(&gateway_url, &request).await;
        let mut reported = vec![
            ("retrieved JSON".to_owned(), retrieve(&gateway_url, &body).await),
            ("JSON".to_owned(), body),
        ];
        for (transport, events) in [
            ("SSE", sse_lifecycle(&gateway_url, &request).await),
            ("WebSocket", websocket_lifecycle(&gateway_url, &request).await),
        ] {
            let events: Vec<_> = events
                .into_iter()
                .filter(|event| event.get("response").is_some())
                .collect();
            let kinds: Vec<_> = events.iter().map(|event| event["type"].as_str().unwrap()).collect();
            assert_eq!(
                kinds,
                ["response.created", "response.in_progress", "response.completed"],
                "{transport}"
            );
            let completed = &events.last().unwrap()["response"];
            reported.push((
                format!("retrieved {transport}"),
                retrieve(&gateway_url, completed).await,
            ));
            for event in events {
                reported.push((format!("{transport} {}", event["type"]), event["response"].clone()));
            }
        }
        for (surface, response) in reported {
            for (field, value) in expected.as_object().unwrap() {
                assert_eq!(&response[field], value, "{case}: {field} in {surface}");
            }
        }
        gateway.abort();
        upstream.abort();
    }
}

#[tokio::test]
async fn a_tool_loop_reports_the_values_of_its_final_round() {
    let round = |temperature: f64, output: Value| {
        json!({"id":"resp_upstream","object":"response","created_at":0,"model":"test","status":"completed",
            "temperature":temperature,"output":output})
    };
    let search = json!([{"type":"function_call","id":"fc_search","call_id":"call_search","name":"tool_search",
        "arguments":"{\"query\":\"weather\"}","status":"completed"}]);
    let (llm_url, requests, upstream) =
        spawn_mock_vllm_json_capture_sequence(vec![round(0.1, search), round(0.6, json!([]))]).await;
    let fixture = storage_backed_state(&llm_url).await;
    let (gateway_url, gateway) = spawn_gateway(fixture.state.clone()).await;

    let response = post_response(
        &gateway_url,
        &json!({"model":"test","input":"find a weather tool","tools":[
            {"type":"tool_search"},
            {"type":"function","name":"get_weather","description":"Get weather",
                "parameters":{"type":"object"},"defer_loading":true}
        ]}),
    )
    .await;

    assert_eq!(requests.lock().await.len(), 2);
    assert_eq!(response["temperature"], 0.6);
    assert_eq!(retrieve(&gateway_url, &response).await["temperature"], 0.6);
    gateway.abort();
    upstream.abort();
}
