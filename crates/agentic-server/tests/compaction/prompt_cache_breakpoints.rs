use super::*;
use agentic_core::executor::{ConversationHandler, ResponseHandler};
use agentic_core::storage::{ConversationStore, ResponseStore};
use agentic_core::test_support::TestContext;
use serde_json::{Value, json};

#[tokio::test]
async fn breakpoints_follow_retained_parts_through_all_compaction_paths() {
    for path in ["standalone", "automatic", "trigger"] {
        let mut responses = vec![("checkpoint", 10), ("answer", 5)];
        // Automatic compaction summarizes once more after the answer.
        if path == "automatic" {
            responses.push(("checkpoint after the answer", 10));
        }
        let (model_url, captured, model) = spawn_sequential_model(responses).await;
        let pool = agentic_core::storage::create_pool_with_schema(Some("sqlite::memory:"))
            .await
            .unwrap();
        let mut config = test_config(&model_url);
        config.responses.prompt_cache_options_supported = true;
        let mut state = test_state(&config).await;
        state.exec_ctx = Arc::new(
            TestContext::new(model_url)
                .handlers(
                    ConversationHandler::new(ConversationStore::new(pool.clone())),
                    ResponseHandler::new(ResponseStore::new(pool)),
                )
                .responses_config(config.responses)
                .build()
                .await,
        );
        let (url, gateway) = spawn_gateway(state).await;
        let client = reqwest::Client::new();
        let parts = json!([
            {"type":"input_text","text":"retained prefix","prompt_cache_breakpoint":{"mode":"explicit"}},
            {"type":"input_image","image_url":"data:image/png;base64,AQ==","detail":"auto",
                "prompt_cache_breakpoint":{"mode":"explicit"}},
            {"type":"input_text","text":"unmarked suffix"}
        ]);
        let developer_parts = json!([{ "type":"input_text","text":"summarized developer context",
            "prompt_cache_breakpoint":{"mode":"explicit"}}]);
        let input = json!([
            {"role":"developer","content":developer_parts},
            {"role":"user","content":parts}
        ]);
        let options = json!({"mode":"explicit","ttl":"30m"});
        let mut request = json!({"model":"test-model","input":input,"store":false,"prompt_cache_options":options});
        if path == "standalone" {
            let response = client
                .post(format!("{url}/v1/responses/compact"))
                .json(&request)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), reqwest::StatusCode::OK);
            let compacted: Value = response.json().await.unwrap();
            assert_eq!(compacted["output"][0]["content"], parts);
            assert_eq!(compacted["output"][1]["type"], "compaction");
            // Replaying a compacted window must preserve the same boundaries.
            request["input"] = compacted["output"].clone();
        } else if path == "automatic" {
            request["context_management"] = json!([{"type":"compaction","compact_threshold":1}]);
        } else {
            request["store"] = json!(true);
            request["input"]
                .as_array_mut()
                .unwrap()
                .push(json!({"type":"compaction_trigger"}));
        }
        let response = client
            .post(format!("{url}/v1/responses"))
            .json(&request)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK, "{path}");
        let body: Value = response.json().await.unwrap();
        if path == "trigger" {
            assert_eq!(body["output"][0]["type"], "compaction");
            let response = client
                .post(format!("{url}/v1/responses"))
                .json(&json!({"model":"test-model","input":[],"store":false,
                    "previous_response_id":body["id"],"prompt_cache_options":options}))
                .send()
                .await
                .unwrap();
            let status = response.status();
            let body = response.text().await.unwrap();
            assert_eq!(status, reqwest::StatusCode::OK, "{body}");
        }
        let requests = captured.lock().await;
        assert_eq!(requests.len(), if path == "automatic" { 3 } else { 2 }, "{path}");
        // Summary inference receives the original boundaries, before content is replaced.
        assert_eq!(requests[0]["input"][0]["content"], developer_parts, "{path}");
        assert_eq!(requests[0]["input"][1]["content"], parts, "{path}");
        // The compacted model window retains user parts, then an unmarked summary.
        assert_eq!(requests[1]["input"].as_array().unwrap().len(), 2, "{path}");
        assert_eq!(requests[1]["input"][0]["content"], parts, "{path}");
        assert_eq!(requests[1]["input"][1]["role"], "assistant");
        assert_eq!(requests[1]["input"][1]["content"][0]["text"], "checkpoint");
        if path == "automatic" {
            // The summary after the answer receives the retained boundaries too.
            assert_eq!(requests[2]["input"][0]["content"], parts, "{path}");
        }
        for request in requests.iter() {
            assert_eq!(request["prompt_cache_options"], options);
            // Boundaries are never copied onto the generated summary or summary instruction.
            let last = request["input"].as_array().unwrap().last().unwrap();
            assert!(!last.to_string().contains("prompt_cache_breakpoint"));
        }
        gateway.abort();
        model.abort();
    }
}
