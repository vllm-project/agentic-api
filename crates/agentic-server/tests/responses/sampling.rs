//! Responses report the sampling values the upstream used, in JSON, SSE, and stored responses.

use serde_json::{Value, json};

use super::*;

fn upstream_response(status: &str, reported: &Value) -> Value {
    let mut response =
        json!({"id":"resp_upstream","object":"response","created_at":0,"model":"test","status":status,"output":[]});
    response
        .as_object_mut()
        .unwrap()
        .extend(reported.as_object().unwrap().clone());
    response
}

async fn retrieve(gateway_url: &str, response: &Value) -> Value {
    let url = format!("{gateway_url}/v1/responses/{}", response["id"].as_str().unwrap());
    reqwest::get(url).await.unwrap().json().await.unwrap()
}

/// The JSON response to `request` and its stored copy.
async fn json_responses(request: &Value, reported: &Value) -> Vec<Value> {
    let (llm_url, requests, _llm) = spawn_mock_vllm_json_capture_body(upstream_response("completed", reported)).await;
    let fixture = storage_backed_state(&llm_url).await;
    let (gateway_url, _gateway) = spawn_gateway(fixture.state.clone()).await;
    let response = post_response(&gateway_url, request).await;
    for field in [
        "temperature",
        "top_p",
        "presence_penalty",
        "frequency_penalty",
        "top_logprobs",
    ] {
        assert_eq!(requests.lock().await[0].get(field), request.get(field), "{field}");
    }
    let stored = retrieve(&gateway_url, &response).await;
    vec![response, stored]
}

/// The response each SSE lifecycle event of `request` carries, and the stored copy.
async fn sse_responses(request: &Value, reported: &Value) -> Vec<Value> {
    let events = [
        ("response.created", "in_progress"),
        ("response.in_progress", "in_progress"),
        ("response.completed", "completed"),
    ]
    .map(|(kind, status)| json!({"type":kind,"response":upstream_response(status, reported)}));
    let (llm_url, _requests, _llm) = spawn_tool_search_sse_sequence(vec![encode_sse_events(events)]).await;
    let fixture = storage_backed_state(&llm_url).await;
    let (gateway_url, _gateway) = spawn_gateway(fixture.state.clone()).await;
    let mut request = request.clone();
    request["stream"] = json!(true);
    let reply = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/responses"))
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(reply.status(), StatusCode::OK);
    let mut responses: Vec<Value> = sse_events(&reply.text().await.unwrap())
        .into_iter()
        .map(|mut event| event["response"].take())
        .collect();
    assert_eq!(responses.len(), 3);
    let stored = retrieve(&gateway_url, &responses[0]).await;
    responses.push(stored);
    responses
}

#[tokio::test]
async fn upstream_values_come_before_the_requested_ones_and_the_api_defaults() {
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
    ] {
        let mut request = json!({"model":"test","input":"hi"});
        request
            .as_object_mut()
            .unwrap()
            .extend(settings.as_object().unwrap().clone());
        for (transport, responses) in [
            ("JSON", json_responses(&request, &reported).await),
            ("SSE", sse_responses(&request, &reported).await),
        ] {
            for response in responses {
                for (field, value) in expected.as_object().unwrap() {
                    assert_eq!(
                        &response[field], value,
                        "{case}: {field} over {transport} in {response}"
                    );
                }
            }
        }
    }
}

#[tokio::test]
async fn a_tool_loop_reports_the_values_of_its_final_round() {
    let search = json!([{"type":"function_call","id":"fc_search","call_id":"call_search","name":"tool_search",
        "arguments":"{\"query\":\"weather\"}","status":"completed"}]);
    let (llm_url, requests, _llm) = spawn_mock_vllm_json_capture_sequence(vec![
        upstream_response("completed", &json!({"temperature":0.1,"output":search})),
        upstream_response("completed", &json!({"temperature":0.6})),
    ])
    .await;
    let fixture = storage_backed_state(&llm_url).await;
    let (gateway_url, _gateway) = spawn_gateway(fixture.state.clone()).await;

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
}
