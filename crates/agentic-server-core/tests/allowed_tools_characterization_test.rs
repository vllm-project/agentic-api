//! Recorded Responses API `allowed_tools` entry shapes that the gateway's `tool_choice` parser mirrors.
//!
//! The turns are documented in `record_allowed_tools_cassettes.sh`: one entry shape per turn, every other request
//! field the same. The reference accepts a shape (200), rejects it while reading the entry (an error whose `param` is
//! inside `tool_choice.tools[0]`), or rejects it later because the named tool is not declared (`param` `tool_choice`).

use std::sync::Arc;

use agentic_core::executor::ExecuteRequest;
use agentic_core::types::io::ToolChoice;
use agentic_core::types::request_response::RequestPayload;
use serde_json::Value;

mod support;

/// Runs `request` through the executor, which must reject it before any inference, and returns its error.
async fn gateway_error(request: Value) -> String {
    let request: RequestPayload = serde_json::from_value(request).expect("recorded request parses");
    let fixture = support::TestFixture::new_with_responses(Vec::new()).await;
    let Err(error) = ExecuteRequest::new(request, Arc::clone(&fixture.exec_ctx)).run().await else {
        panic!("the gateway rejects what the reference rejects");
    };
    assert!(fixture.request_bodies().await.is_empty(), "no inference runs");
    error.to_string()
}

const OPENAI: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/cassettes/tool_choice/allowed-tools-selectors-openai-reference-gpt-5.6-nonstreaming.yaml"
);

const FUNCTION_SELECTORS_OPENAI: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/cassettes/tool_choice/function-selectors-openai-reference-gpt-5.6-nonstreaming.yaml"
);

const FUNCTION_SELECTORS_GATEWAY: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/cassettes/tool_choice/function-selectors-gateway-Qwen-Qwen3.6-35B-A3B-FP8-nonstreaming.yaml"
);

/// The entry types the gateway forwards as unknown, where the reference rejects them.
const FORWARDED_UNKNOWN_TYPES: [&str; 1] = ["made_up_tool"];

#[test]
fn the_parser_accepts_and_rejects_each_recorded_entry_shape_as_the_reference_does() {
    let cassette = support::load_cassette(OPENAI);
    assert_eq!(cassette.turns.len(), 18, "one turn per entry shape");
    for turn in &cassette.turns {
        let choice = turn
            .request
            .body
            .tool_choice
            .clone()
            .expect("every turn selects allowed_tools");
        let entry = choice["tools"][0].clone();
        let body = turn.response.body.clone().unwrap_or(Value::Null);
        let parsed = serde_json::from_value::<ToolChoice>(choice);
        let error = &body["error"];
        let param = error["param"].as_str().unwrap_or_default();
        if turn.response.status_code == Some(200) || param == "tool_choice" {
            parsed.unwrap_or_else(|parse_error| panic!("{entry}: the reference reads this entry: {parse_error}"));
        } else if FORWARDED_UNKNOWN_TYPES.contains(&entry["type"].as_str().unwrap_or_default()) {
            assert!(parsed.is_ok(), "{entry}: an unknown type is forwarded as sent");
        } else {
            assert!(param.starts_with("tool_choice.tools[0]"), "{entry}: {error}");
            let message = error["message"].as_str().expect("a recorded error message");
            let first_sentence = message.split_inclusive(". ").next().unwrap_or(message).trim_end();
            let parse_error = parsed
                .expect_err(&format!("{entry}: the reference rejects this entry"))
                .to_string();
            assert!(
                parse_error.contains(first_sentence),
                "{entry}: `{parse_error}` should carry the reference's `{first_sentence}`"
            );
        }
    }
}

#[tokio::test]
async fn undeclared_function_allowed_tool_is_rejected_with_the_reference_message() {
    let cassette = support::load_cassette(OPENAI);
    let turn = cassette
        .turns
        .iter()
        .find(|turn| {
            turn.request.body.tool_choice.as_ref().is_some_and(|choice| {
                choice["tools"][0]["type"] == "function" && choice["tools"][0]["name"] == "not_declared"
            })
        })
        .expect("recorded undeclared function turn");
    assert_eq!(turn.response.status_code, Some(400));
    let expected = turn.response.body.as_ref().expect("recorded error body")["error"]["message"]
        .as_str()
        .expect("recorded error message");

    let error = gateway_error(serde_json::json!({
        "model": turn.request.body.model,
        "store": false,
        "input": turn.request.body.input,
        "tools": turn.request.body.tools,
        "tool_choice": turn.request.body.tool_choice,
    }))
    .await;
    assert!(
        error.contains(expected),
        "`{error}` should carry the reference's `{expected}`"
    );
}

/// The recorded `function` selectors the reference resolves against `tools` (`record_allowed_tools_cassettes.sh`,
/// `function-selectors`): the gateway rejects each undeclared one with the reference's message, naming `'function'`
/// when no tools are declared. The reference has no `tool_choice.namespace`; the gateway reads it for Codex namespaces.
#[tokio::test]
async fn function_selectors_are_rejected_with_the_reference_message() {
    let cassette = support::load_cassette(FUNCTION_SELECTORS_OPENAI);
    assert_eq!(cassette.turns.len(), 7, "one turn per recorded selector");
    for turn in &cassette.turns {
        let choice = turn
            .request
            .body
            .tool_choice
            .clone()
            .expect("every turn sends a selector");
        assert_eq!(
            turn.response.status_code,
            Some(400),
            "{choice}: the reference rejects every recorded selector"
        );
        let error = &turn.response.body.as_ref().expect("recorded error body")["error"];
        if error["param"] == "tool_choice.namespace" {
            assert!(choice.get("namespace").is_some(), "{choice}: {error}");
            continue;
        }
        assert_eq!(error["param"], "tool_choice", "{choice}: {error}");
        let expected = error["message"].as_str().expect("recorded error message");
        let error = gateway_error(serde_json::json!({
            "model": turn.request.body.model,
            "store": false,
            "input": turn.request.body.input,
            "tools": turn.request.body.tools,
            "tool_choice": choice,
        }))
        .await;
        assert!(
            error.contains(expected),
            "{choice}: `{error}` should carry the reference's `{expected}`"
        );
    }
}

/// The gateway recording of the same turns: each selector the reference resolves against `tools` gets the reference's
/// status and message; a `tool_choice.namespace`, which the reference does not read, is resolved as a Codex namespace.
#[test]
fn gateway_function_selector_recording_matches_the_reference() {
    let reference = support::load_cassette(FUNCTION_SELECTORS_OPENAI);
    let gateway = support::load_cassette(FUNCTION_SELECTORS_GATEWAY);
    assert_eq!(gateway.turns.len(), reference.turns.len());
    for (gateway, reference) in gateway.turns.iter().zip(&reference.turns) {
        let choice = gateway
            .request
            .body
            .tool_choice
            .clone()
            .expect("every turn sends a selector");
        assert_eq!(
            Some(&choice),
            reference.request.body.tool_choice.as_ref(),
            "the same turns"
        );
        let expected = &reference.response.body.as_ref().expect("recorded error body")["error"];
        if expected["param"] == "tool_choice.namespace" {
            continue;
        }
        assert_eq!(gateway.response.status_code, reference.response.status_code, "{choice}");
        let message = gateway.response.body.as_ref().expect("recorded error body")["error"]["message"]
            .as_str()
            .unwrap_or_default();
        let expected = expected["message"].as_str().expect("recorded error message");
        assert!(
            message.contains(expected),
            "{choice}: `{message}` should carry `{expected}`"
        );
    }
}
