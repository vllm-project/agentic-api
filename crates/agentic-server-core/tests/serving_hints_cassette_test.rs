//! Replay real provider responses while checking the gateway's serving metadata projection.
use std::collections::BTreeMap;
use std::sync::Arc;

use agentic_core::executor::ExecuteRequest;
use agentic_core::test_support::TestContext;
use agentic_core::types::model_capabilities::{ModelCapabilities, ModelOverride};
use agentic_core::types::request_response::{RequestPayload, ServingHintsBackend};
use serde_json::Value;

mod support;

#[tokio::test]
async fn dynamo_serving_hints_recordings() {
    replay_provider("dynamo", ServingHintsBackend::Dynamo, "mixed-tools").await;
}

#[tokio::test]
async fn vllm_serving_hints_recordings() {
    replay_provider("vllm", ServingHintsBackend::VllmKvHints, "mixed-tools").await;
}

async fn replay_provider(provider: &str, backend: ServingHintsBackend, scenario: &str) {
    for stream in [false, true] {
        replay_case(provider, backend, scenario, stream).await;
    }
}

async fn replay_case(provider: &str, backend: ServingHintsBackend, scenario: &str, stream: bool) {
    let mode = if stream { "streaming" } else { "nonstreaming" };
    let root = std::env::var("SERVING_HINTS_CASSETTE_DIR")
        .unwrap_or_else(|_| format!("{}/tests/cassettes/serving_hints", env!("CARGO_MANIFEST_DIR")));
    let path = format!("{root}/{provider}-{scenario}-{mode}-upstream.yaml");
    let cassette = support::load_cassette(&path);
    let raw: Value = serde_yaml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert!(
        cassette.turns.len() > 5,
        "each workflow must contain more than five inference turns"
    );
    let gateway: Value = serde_yaml::from_str(
        &std::fs::read_to_string(format!("{root}/{provider}-{scenario}-{mode}-gateway.yaml")).unwrap(),
    )
    .unwrap();
    assert!(
        gateway["turns"].as_array().unwrap().len() >= 8,
        "each client workflow needs six tool continuations and final synthesis"
    );
    let server =
        support::MockServer::start_deque(cassette.turns.iter().map(support::MockResponse::from_turn).collect()).await;
    let model = raw["turns"][0]["request"]["body"]["model"].as_str().unwrap();
    let capabilities = ModelCapabilities::new(BTreeMap::from([(
        model.into(),
        ModelOverride {
            serving_hints_backend: Some(backend),
            tool_request_priority: Some(80),
            tool_result_priority: Some(90),
            default_request_priority: Some(20),
            ..Default::default()
        },
    )]));
    let exec = Arc::new(
        TestContext::new(server.url())
            .model_capabilities(capabilities)
            .build()
            .await,
    );
    for (index, turn) in raw["turns"].as_array().unwrap().iter().enumerate() {
        assert_eq!(turn["response"]["status_code"], 200);
        let mut request: RequestPayload = serde_json::from_value(turn["request"]["body"].clone()).unwrap();
        request.store = false;
        // Reconstruct the common client metadata, so replay also tests the adapter/default.
        let captured_priority = if backend == ServingHintsBackend::Dynamo {
            turn["request"]["body"]["nvext"]["agent_hints"]["priority"]
                .as_i64()
                .unwrap()
        } else {
            turn["request"]["body"]["priority"].as_i64().unwrap()
        };
        // Live mixed-tool captures validate the actual lifecycle and timings in Python.
        // Replay validates each real model round and its metadata/history projection;
        // replaying wall-clock waits cannot reproduce the original generated score.
        request.priority = if scenario == "mixed-tools" {
            Some(i32::try_from(captured_priority).unwrap())
        } else {
            (captured_priority == 65).then_some(65)
        };
        request.cache_salt = Some("recording-user".into());
        request.session_id = Some("recording-team".into());
        if let Some(nvext) = request.nvext.as_mut() {
            nvext.cache_salt = None;
            if let Some(hints) = nvext.agent_hints.as_mut() {
                hints.priority = None;
            }
        }
        let request_stream = request.stream;
        let result = ExecuteRequest::new(request, Arc::clone(&exec)).run().await.unwrap();
        let result = if request_stream {
            support::collect_stream(result).await
        } else {
            support::unwrap_blocking(result)
        };
        assert_eq!(result.status, "completed");
        let requests = server.request_bodies().await;
        let sent = &requests[index];
        let captured = &turn["request"]["body"];
        for field in ["priority", "cache_salt", "session_id", "nvext", "kv_hints"] {
            assert_eq!(sent.get(field), captured.get(field), "{path} turn {index}: {field}");
        }
        if backend == ServingHintsBackend::Dynamo {
            let headers = server.request_headers().await;
            assert_eq!(headers[index]["x-dynamo-session-id"], "recording-team");
            assert_eq!(turn["request"]["headers"]["x-dynamo-session-id"], "recording-team");
        }
        assert_eq!(
            sent["input"], captured["input"],
            "recorded tool history must survive projection"
        );
    }
}
