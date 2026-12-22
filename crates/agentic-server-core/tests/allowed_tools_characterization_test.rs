//! Recorded Responses API `allowed_tools` entry shapes that the gateway's `tool_choice` parser mirrors, and the
//! recorded `function` and `mcp` selectors the gateway resolves against the declared tools.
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

/// Runs `request` through the executor, which must reject it before any inference, and returns the status and the
/// `error` object of the envelope the client receives.
async fn gateway_error(request: Value) -> (u16, Value) {
    let request: RequestPayload = serde_json::from_value(request).expect("recorded request parses");
    let fixture = support::TestFixture::new_with_responses(Vec::new()).await;
    let Err(error) = ExecuteRequest::new(request, Arc::clone(&fixture.exec_ctx)).run().await else {
        panic!("the gateway rejects what the reference rejects");
    };
    assert!(fixture.request_bodies().await.is_empty(), "no inference runs");
    let status = error.http_status().as_u16();
    let mut envelope: Value = serde_json::from_slice(&error.into_response_body()).expect("JSON error envelope");
    (status, envelope["error"].take())
}

const OPENAI: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/cassettes/tool_choice/allowed-tools-selectors-openai-reference-gpt-5.6-nonstreaming.yaml"
);

const ALLOWED_TOOLS_GATEWAY: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/cassettes/tool_choice/allowed-tools-selectors-gateway-Qwen-Qwen3.6-35B-A3B-FP8-nonstreaming.yaml"
);

const FUNCTION_SELECTORS_OPENAI: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/cassettes/tool_choice/function-selectors-openai-reference-gpt-5.6-nonstreaming.yaml"
);

const FUNCTION_SELECTORS_GATEWAY: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/cassettes/tool_choice/function-selectors-gateway-Qwen-Qwen3.6-35B-A3B-FP8-nonstreaming.yaml"
);

const MCP_SELECTORS_OPENAI: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/cassettes/tool_choice/mcp-tool-choice-openai-reference-gpt-5.6-nonstreaming.yaml"
);

const MCP_SELECTORS_GATEWAY: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/cassettes/tool_choice/mcp-tool-choice-gateway-Qwen-Qwen3.6-35B-A3B-FP8-nonstreaming.yaml"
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

/// The recorded entries the reference rejects because the named tool is not declared (`param` `tool_choice`): an
/// undeclared function and an undeclared `file_search`.
fn undeclared_entry_turns(cassette: &support::Cassette) -> Vec<&support::Turn> {
    let turns: Vec<_> = cassette
        .turns
        .iter()
        .filter(|turn| {
            turn.response
                .body
                .as_ref()
                .is_some_and(|body| body["error"]["param"] == "tool_choice")
        })
        .collect();
    assert_eq!(turns.len(), 2, "an undeclared function and an undeclared file_search");
    turns
}

#[tokio::test]
async fn undeclared_allowed_tools_entries_are_rejected_with_the_reference_error() {
    let cassette = support::load_cassette(OPENAI);
    for turn in undeclared_entry_turns(&cassette) {
        let entry = &turn.request.body.tool_choice.as_ref().expect("recorded selector")["tools"][0];
        let expected = &turn.response.body.as_ref().expect("recorded error body")["error"];
        // The fixture allows no MCP host, and the `file_search` check runs after MCP discovery; no entry names the
        // MCP server, so it is left out here. The gateway recording keeps it.
        let tools: Vec<_> = turn
            .request
            .body
            .tools
            .iter()
            .filter(|tool| tool["type"] != "mcp")
            .collect();
        let (status, error) = gateway_error(serde_json::json!({
            "model": turn.request.body.model,
            "store": false,
            "input": turn.request.body.input,
            "tools": tools,
            "tool_choice": turn.request.body.tool_choice,
        }))
        .await;
        assert_eq!(Some(status), turn.response.status_code, "{entry}");
        assert_eq!(&error, expected, "{entry}: the reference's error object");
    }
}

/// The gateway recording of the same entries carries the reference's status and error object.
#[test]
fn gateway_allowed_tools_recording_matches_the_reference_for_undeclared_entries() {
    let reference = support::load_cassette(OPENAI);
    let gateway = support::load_cassette(ALLOWED_TOOLS_GATEWAY);
    for turn in undeclared_entry_turns(&reference) {
        let recorded = gateway
            .turns
            .iter()
            .find(|gateway| gateway.request.body.tool_choice == turn.request.body.tool_choice)
            .expect("the gateway recording has the same turn");
        let choice = turn.request.body.tool_choice.as_ref().expect("recorded selector");
        assert_eq!(recorded.response.status_code, turn.response.status_code, "{choice}");
        assert_eq!(
            recorded.response.body.as_ref().expect("recorded error body")["error"],
            turn.response.body.as_ref().expect("recorded error body")["error"],
            "{choice}: the reference's error object"
        );
    }
}

/// The recorded `function` selectors the reference resolves against `tools` (`record_allowed_tools_cassettes.sh`,
/// `function-selectors`): the gateway rejects each undeclared one with the reference's status and error object,
/// naming `'function'` when no tools are declared. The reference has no `tool_choice.namespace`; the gateway reads it
/// for Codex namespaces.
#[tokio::test]
async fn function_selectors_are_rejected_with_the_reference_error() {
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
        let expected = error;
        let (status, error) = gateway_error(serde_json::json!({
            "model": turn.request.body.model,
            "store": false,
            "input": turn.request.body.input,
            "tools": turn.request.body.tools,
            "tool_choice": choice,
        }))
        .await;
        assert_eq!(Some(status), turn.response.status_code, "{choice}");
        assert_eq!(&error, expected, "{choice}: the reference's error object");
    }
}

/// The gateway recording of the same turns: each selector the reference resolves against `tools` gets the reference's
/// status and error object; a `tool_choice.namespace`, which the reference does not read, is resolved as a Codex
/// namespace.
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
        assert_eq!(
            &gateway.response.body.as_ref().expect("recorded error body")["error"],
            expected,
            "{choice}: the reference's error object"
        );
    }
}

/// The selector a response echoes, without the `null` members the reference writes for omitted fields.
fn echoed_selector(body: &Value) -> Value {
    let mut choice = body["tool_choice"].clone();
    let strip = |selector: &mut Value| {
        if let Some(selector) = selector.as_object_mut() {
            selector.retain(|_, value| !value.is_null());
        }
    };
    strip(&mut choice);
    for entry in choice
        .get_mut("tools")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
    {
        strip(entry);
    }
    choice
}

/// The recorded `mcp` selectors (`record_allowed_tools_cassettes.sh`, `mcp-tool-choice`): the gateway recording has
/// the reference's status on every turn, its error object on every rejected one, and echoes the selector it was sent.
/// A named single selector runs the forced MCP call on both. vLLM does not force a call for an `allowed_tools`
/// selector in `required` mode, so the turns that lower to one (`t2`, `t6`) may complete without one upstream.
#[test]
fn gateway_mcp_selector_recording_matches_the_reference() {
    let reference = support::load_cassette(MCP_SELECTORS_OPENAI);
    let gateway = support::load_cassette(MCP_SELECTORS_GATEWAY);
    assert_eq!(reference.turns.len(), 8, "one turn per recorded selector");
    assert_eq!(gateway.turns.len(), reference.turns.len());
    for (index, (gateway, reference)) in gateway.turns.iter().zip(&reference.turns).enumerate() {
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
        assert_eq!(gateway.response.status_code, reference.response.status_code, "{choice}");
        let expected = reference.response.body.as_ref().expect("recorded body");
        let recorded = gateway.response.body.as_ref().expect("recorded body");
        if reference.response.status_code == Some(200) {
            assert_eq!(
                echoed_selector(recorded),
                echoed_selector(expected),
                "{choice}: the echoed selector"
            );
            assert_eq!(echoed_selector(recorded), choice, "{choice}: echoed as sent");
        } else {
            assert_eq!(
                recorded["error"], expected["error"],
                "{choice}: the reference's error object"
            );
        }
        if index == 0 {
            let calls = |body: &Value| -> Vec<Value> {
                body["output"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|item| item["type"] == "mcp_call")
                    .map(|item| item["name"].clone())
                    .collect()
            };
            assert_eq!(calls(recorded), calls(expected), "{choice}: the forced MCP call");
        }
    }
}

/// The recorded selectors naming a server the request does not declare: the gateway rejects them before MCP discovery
/// with the reference's status and error object.
#[tokio::test]
async fn mcp_selectors_naming_an_undeclared_server_are_rejected_with_the_reference_error() {
    let cassette = support::load_cassette(MCP_SELECTORS_OPENAI);
    let undeclared: Vec<_> = cassette
        .turns
        .iter()
        .filter(|turn| {
            turn.request
                .body
                .tool_choice
                .as_ref()
                .is_some_and(|choice| choice.to_string().contains("no_such_server"))
        })
        .collect();
    assert_eq!(undeclared.len(), 2, "a single selector and an allowed_tools entry");
    for turn in undeclared {
        let choice = turn.request.body.tool_choice.as_ref().expect("recorded selector");
        let (status, error) = gateway_error(serde_json::json!({
            "model": turn.request.body.model,
            "store": false,
            "input": turn.request.body.input,
            "tools": turn.request.body.tools,
            "tool_choice": choice,
        }))
        .await;
        assert_eq!(Some(status), turn.response.status_code, "{choice}");
        assert_eq!(
            &error,
            &turn.response.body.as_ref().expect("recorded error body")["error"],
            "{choice}: the reference's error object"
        );
    }
}
