//! Native frontend regressions through the same gateway used by the recorded replays.
use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use agentic_core::config::WebSearchProviderConfig;
use agentic_core::tool::{ToolHandler, WebSearchHandler};
use agentic_core::types::ServiceTier;
use agentic_core::types::model_capabilities::{InputModalities, ModelCapabilities, ModelOverride};
use agentic_core::types::request_response::ServingHintsBackend;
use agentic_core::types::serving_policy::ServingHintPolicy;
use agentic_core::types::tools::WebSearchToolParam;
use axum::{Json, Router, routing::get};
use futures::StreamExt;
use serde_json::{Value, json};

use super::gateway::{self, Ending, Generation, Observations};
use super::{array, client, events, text, value_str};

async fn idle(observations: &Observations) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while observations.active.load(Ordering::SeqCst) != 0 {
            observations.changed.notified().await;
        }
    })
    .await
    .expect("the native generation must release its engine stream");
}

#[tokio::test]
async fn native_capabilities_restrict_configuration_before_history_or_inference() {
    let (url, _, observed, server) = gateway::start(VecDeque::new(), "test", |config| {
        config.responses.prompt_cache_options_supported = true;
        config.model_capabilities = ModelCapabilities::new(BTreeMap::from([(
            "test".into(),
            ModelOverride {
                input_modalities: Some(InputModalities::TextAndImage),
                sampling_supported: Some(false),
                logprobs_supported: Some(true),
                service_tiers: Some(vec![ServiceTier::Default, ServiceTier::Priority]),
                prompt_cache_options_supported: Some(true),
                prompt_cache_retention_supported: Some(true),
                ..ModelOverride::default()
            },
        )]));
    })
    .await;
    let client = client();
    let models: Value = client
        .get(format!("{url}/v1/models?client_version=test"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(models["models"][0]["input_modalities"], json!(["text"]));
    for (field, value) in [
        ("temperature", json!(0.5)),
        ("top_logprobs", json!(1)),
        ("service_tier", json!("priority")),
        ("prompt_cache_options", json!({})),
        ("prompt_cache_retention", json!("24h")),
        (
            "input",
            json!([{"role":"user", "content":[{"type":"input_image", "image_url":"https://example.com/image.png"}]}]),
        ),
    ] {
        let mut request = json!({"model":"test", "input":"hello", "previous_response_id":"resp_missing"});
        request[field] = value;
        let reply = client
            .post(format!("{url}/v1/responses"))
            .json(&request)
            .send()
            .await
            .unwrap();
        assert_eq!(reply.status(), 400);
        let error: Value = reply.json().await.unwrap();
        assert_eq!(error["error"]["param"], field, "{error}");
        if field == "input" {
            assert_eq!(error["error"]["code"], "unsupported_value");
        }
    }
    // Submitted text still reaches the native converter's media check after loading history.
    let stored = client
        .post(format!("{url}/v1/conversations"))
        .json(&json!({"items":[{"role":"user", "content":[{"type":"input_image", "image_url":"https://example.com/image.png"}]}]}))
        .send().await.unwrap();
    assert!(stored.status().is_success());
    let conversation: Value = stored.json().await.unwrap();
    let reply = client
        .post(format!("{url}/v1/responses"))
        .json(&json!({"model":"test", "input":"describe the image", "conversation":conversation["id"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(reply.status(), 400);
    let error: Value = reply.json().await.unwrap();
    assert_eq!(error["error"]["code"], "invalid_request_error", "{error}");
    assert!(
        value_str(&error["error"]["message"]).contains("non-text input"),
        "{error}"
    );
    assert_eq!(observed.admitted.load(Ordering::SeqCst), 0);
    server.abort();
    let _ = server.await;
}

#[tokio::test]
async fn native_disconnect_drops_engine_work_without_persisting_the_partial_response() {
    let mut step = Generation::text("a partially delivered native answer");
    step.ending = Ending::Pending;
    let (url, _, observed, server) = gateway::start(VecDeque::from([step]), "test", |_| {}).await;
    let client = client();
    let reply = client
        .post(format!("{url}/v1/responses"))
        .json(&json!({"model":"test", "input":"hello", "stream":true, "store":true}))
        .send()
        .await
        .unwrap();
    assert_eq!(reply.status(), 200);
    let mut stream = reply.bytes_stream();
    let mut received = String::new();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !received.contains("response.output_text.delta") {
            received.push_str(std::str::from_utf8(&stream.next().await.unwrap().unwrap()).unwrap());
        }
    })
    .await
    .unwrap();
    // The last network chunk may end in the middle of another SSE line.
    let complete = &received[..=received.rfind('\n').unwrap()];
    let frames = events(complete.lines());
    let id = value_str(&frames[0]["response"]["id"]).to_owned();
    assert_eq!(observed.active.load(Ordering::SeqCst), 1);
    drop(stream);
    idle(&observed).await;
    assert_eq!(observed.cancelled.load(Ordering::SeqCst), 1);
    assert_eq!(observed.admitted.load(Ordering::SeqCst), 1);
    assert_eq!(
        client
            .get(format!("{url}/v1/responses/{id}"))
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
    server.abort();
    let _ = server.await;
}

#[tokio::test]
async fn native_failure_after_output_is_not_retried_or_persisted_as_success() {
    let mut step = Generation::text("a partial answer before engine failure");
    step.ending = Ending::Failure;
    let (url, queue, observed, server) = gateway::start(
        VecDeque::from([step, Generation::text("must not be retried")]),
        "test",
        |_| {},
    )
    .await;
    let client = client();
    let reply = client
        .post(format!("{url}/v1/responses"))
        .json(&json!({"model":"test", "input":"hello", "stream":true, "store":true}))
        .send()
        .await
        .unwrap();
    assert_eq!(reply.status(), 200);
    assert!(
        reply.headers()["content-type"]
            .to_str()
            .unwrap()
            .starts_with("text/event-stream")
    );
    let raw = reply.text().await.unwrap();
    let frames = events(raw.lines());
    assert!(frames.iter().any(|event| event["type"] == "response.output_text.delta"));
    assert_eq!(frames.last().unwrap()["type"], "error");
    assert!(!raw.contains("response.completed"));
    assert!(!raw.contains("scripted engine failure"));
    idle(&observed).await;
    assert_eq!(observed.admitted.load(Ordering::SeqCst), 1);
    assert_eq!(queue.lock().unwrap().len(), 1);
    let id = value_str(&frames[0]["response"]["id"]);
    assert_eq!(
        client
            .get(format!("{url}/v1/responses/{id}"))
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
    server.abort();
    let _ = server.await;
}

#[tokio::test]
async fn native_gateway_tool_round_reuses_preparation_delivery_and_usage_accounting() {
    for stream in [false, true] {
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&calls);
        let app = Router::new().route(
            "/v1/search",
            get(move || {
                counted.fetch_add(1, Ordering::SeqCst);
                async { Json(json!({"results":{"web":[],"news":[]},"metadata":{"query":"native gateway"}})) }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let search_url = format!("http://{}", listener.local_addr().unwrap());
        let search_server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let handler = WebSearchHandler::with_api_key(Arc::new(client()), "test-key".into(), &search_url);
        let tool = serde_json::to_value(&handler.normalize(&WebSearchToolParam::default())[0]).unwrap();
        let mut call = Generation::text("");
        call.tool = Some(tool.clone());
        call.item = json!({"type":"function_call", "name":"web_search", "arguments":"{\"query\":\"native gateway\"}"});
        let mut answer = Generation::text("Search completed through the native tool loop.");
        answer.tool = Some(tool);
        let (url, queue, observed, server) = gateway::start(VecDeque::from([call, answer]), "test", |config| {
            config.tools.web_search = WebSearchProviderConfig::new(Some("test-key".into()), Some(search_url));
            config.model_capabilities = ModelCapabilities::new(BTreeMap::from([(
                "test".into(),
                ModelOverride {
                    serving_hint_policy: Some(ServingHintPolicy::Lifecycle),
                    serving_hints_backend: Some(ServingHintsBackend::VllmKvHints),
                    ..ModelOverride::default()
                },
            )]));
        })
        .await;
        let client = client();
        let reply = client.post(format!("{url}/v1/responses"))
            .json(&json!({"model":"test", "input":"search", "stream":stream, "store":true, "tools":[{"type":"web_search"}]}))
            .send().await.unwrap();
        let status = reply.status();
        let raw = reply.text().await.unwrap();
        assert_eq!(status, 200, "{raw}");
        let response: Value = if stream {
            let frames = events(raw.lines());
            for (sequence, event) in frames.iter().enumerate() {
                assert_eq!(event["sequence_number"], sequence);
            }
            assert_eq!(frames.last().unwrap()["type"], "response.completed", "{raw}");
            frames.last().unwrap()["response"].clone()
        } else {
            serde_json::from_str(&raw).unwrap()
        };
        assert_eq!(response["status"], "completed", "{response}");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(observed.admitted.load(Ordering::SeqCst), 2);
        observed.assert_retention_after_tool_wait(&response["id"]);
        assert!(queue.lock().unwrap().is_empty());
        {
            let prompts = observed.prompts.lock().unwrap();
            let messages = array(&prompts[1]);
            let call = messages.iter().find_map(|m| m["tool_calls"].as_array()).unwrap();
            assert_eq!(call[0]["function"]["name"], "web_search");
            let result = messages.iter().find(|m| m["role"] == "tool").unwrap();
            assert_eq!(result["tool_call_id"], call[0]["id"]);
            let output: Value = serde_json::from_str(value_str(&result["content"])).unwrap();
            assert_eq!(output["query"], "native gateway");
            let (input, output) = *observed.usage.lock().unwrap();
            assert_eq!(response["usage"]["input_tokens"], input);
            assert_eq!(response["usage"]["output_tokens"], output);
            assert_eq!(response["usage"]["total_tokens"], input + output);
        }
        let output = array(&response["output"]);
        assert_eq!(output.len(), 2);
        assert_eq!(output[0]["type"], "web_search_call");
        assert_eq!(output[0]["status"], "completed");
        assert_eq!(
            text(output.last().unwrap()),
            "Search completed through the native tool loop."
        );
        let id = value_str(&response["id"]);
        let stored: Value = client
            .get(format!("{url}/v1/responses/{id}"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(stored["output"], response["output"]);
        server.abort();
        let _ = server.await;
        search_server.abort();
        let _ = search_server.await;
    }
}
