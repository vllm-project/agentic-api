//! Recorded Responses API `allowed_tools` entry shapes that the gateway's `tool_choice` parser mirrors.
//!
//! The turns are documented in `record_allowed_tools_cassettes.sh`: one entry shape per turn, every other request
//! field the same. The reference accepts a shape (200), rejects it while reading the entry (an error whose `param` is
//! inside `tool_choice.tools[0]`), or rejects it later because the named tool is not declared (`param` `tool_choice`).

use agentic_core::types::io::ToolChoice;
use serde_json::Value;

mod support;

const OPENAI: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/cassettes/tool_choice/allowed-tools-selectors-openai-reference-gpt-5.6-nonstreaming.yaml"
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
