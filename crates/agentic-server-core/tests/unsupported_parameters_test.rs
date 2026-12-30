//! Request members the gateway recognizes but cannot honour are rejected at
//! admission, before any upstream call or storage work, on every core entry
//! point: the executor in both stream modes and `rehydrate`,
//! which split execution and embedders call directly.

use std::sync::Arc;

use agentic_core::executor::{ExecuteRequest, ExecutorError, rehydrate};
use agentic_core::types::request_response::{JsonKind, RequestPayload, UnsupportedParameterError};
use serde_json::{Value, json};

mod support;
use support::{TestFixture, text_response};

fn request(extra: &Value) -> RequestPayload {
    let mut body = json!({"model": "test-model", "input": "hi"});
    body.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    serde_json::from_value(body).unwrap()
}

/// Streams and agent trees have no MCP approval step yet: they refuse a server whose calls all need approval, and an
/// answer to an approval request.
fn approval_cases() -> Vec<(Value, UnsupportedParameterError)> {
    let gated = json!([{"type": "mcp", "server_label": "records", "server_url": "http://127.0.0.1:1/mcp",
        "require_approval": "always"}]);
    let answered = json!([
        {"type": "mcp_approval_request", "id": "mcpr_1", "server_label": "records", "name": "update_record",
         "arguments": "{}"},
        {"type": "mcp_approval_response", "approval_request_id": "mcpr_1", "approve": true}
    ]);
    [json!({"stream": true}), json!({"multi_agent": {"enabled": true}})]
        .into_iter()
        .flat_map(|mode| {
            let with = |member: &str, value: &Value| {
                let mut request = mode.clone();
                request[member] = value.clone();
                request
            };
            [
                (with("tools", &gated), UnsupportedParameterError::McpApprovalRequired),
                (with("input", &answered), UnsupportedParameterError::McpApprovalResponse),
            ]
        })
        .collect()
}

fn cases() -> Vec<(Value, UnsupportedParameterError)> {
    let mut cases = vec![
        (json!({"background": true}), UnsupportedParameterError::BackgroundMode),
        (
            json!({"background": "false"}),
            UnsupportedParameterError::BackgroundType(JsonKind::String),
        ),
        (
            json!({"background": 0, "stream": true}),
            UnsupportedParameterError::BackgroundType(JsonKind::Integer),
        ),
        (
            json!({"background": true, "stream": true}),
            UnsupportedParameterError::BackgroundMode,
        ),
        (
            json!({"prompt": {"id": "pmpt_1", "version": "2"}}),
            UnsupportedParameterError::PromptTemplate,
        ),
        (
            json!({"prompt": {"id": "pmpt_1"}, "stream": true}),
            UnsupportedParameterError::PromptTemplate,
        ),
        (
            json!({"previous_input_messages": [{"role": "user", "content": "My name is Zedoriah."}]}),
            UnsupportedParameterError::PreviousInputMessages,
        ),
        (
            json!({"previous_input_messages": [{"role": "user", "content": "My name is Zedoriah."}], "stream": true}),
            UnsupportedParameterError::PreviousInputMessages,
        ),
        (
            json!({"enable_response_messages": true}),
            UnsupportedParameterError::EnableResponseMessages,
        ),
    ];
    cases.extend(approval_cases());
    cases
}

#[tokio::test]
async fn execution_rejects_unsupported_members_before_any_upstream_call() {
    for (extra, expected) in cases() {
        let fixture = TestFixture::new_with_responses(vec![text_response("unused")]).await;

        let result = Box::pin(ExecuteRequest::new(request(&extra), Arc::clone(&fixture.exec_ctx)).run()).await;

        let Err(error) = result else {
            panic!("{extra} was executed");
        };
        assert!(
            matches!(error, ExecutorError::UnsupportedParameter(found) if found == expected),
            "{extra}: {error:?}"
        );
        assert!(
            fixture.request_bodies().await.is_empty(),
            "{extra} reached the upstream"
        );
    }
}

#[tokio::test]
async fn rehydration_rejects_unsupported_members() {
    for (extra, expected) in cases() {
        let fixture = TestFixture::new_with_responses(Vec::new()).await;

        let result = rehydrate(request(&extra), &fixture.exec_ctx, None).await;

        let Err(error) = result else {
            panic!("{extra} was admitted");
        };
        assert!(
            matches!(error, ExecutorError::UnsupportedParameter(found) if found == expected),
            "{extra}: {error:?}"
        );
    }
}

#[tokio::test]
async fn explicit_defaults_execute_and_are_not_forwarded() {
    let fixture = TestFixture::new_with_responses(vec![text_response("ok")]).await;

    let result = Box::pin(
        ExecuteRequest::new(
            request(&json!({"background": false, "prompt": null})),
            Arc::clone(&fixture.exec_ctx),
        )
        .run(),
    )
    .await;

    assert!(result.is_ok(), "explicit defaults are accepted");
    let upstream = fixture.request_bodies().await;
    assert_eq!(upstream.len(), 1);
    assert!(upstream[0].get("background").is_none(), "{}", upstream[0]);
    assert!(upstream[0].get("prompt").is_none(), "{}", upstream[0]);
}
