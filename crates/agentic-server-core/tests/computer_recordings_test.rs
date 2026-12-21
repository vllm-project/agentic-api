//! The computer-use recordings of `OpenAI` and the gateway answer the same scripted questions the same way.
//!
//! `record_computer_cassettes.sh` drives both providers through `computer/scenarios.py`. Model text and the number of
//! rounds differ; the wire shapes, listings and rejections must not.
use std::collections::BTreeSet;
use std::path::PathBuf;

use agentic_core::types::io::OutputItem;
use serde_json::Value;

mod support;

const OPENAI: &str = "openai-reference";
const OPENAI_MODEL: &str = "gpt-6.2-sol";
const GATEWAY: &str = "gateway";
const GATEWAY_MODEL: &str = "Qwen-Qwen3.6-35B-A3B-FP8";

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/cassettes/computer")
}

/// A recording whose turns may carry no JSON request body (a listing or a multipart upload).
type Recording = support::Cassette<Option<Value>>;
type RecordedTurn = support::Turn<Option<Value>>;

fn load(path: &std::path::Path) -> Recording {
    let text = std::fs::read_to_string(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    serde_yaml::from_str(&text).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

fn cassette(provider: &str, leg: &str, mode: &str) -> Recording {
    let model = if provider == OPENAI {
        OPENAI_MODEL
    } else {
        GATEWAY_MODEL
    };
    load(&root().join(format!("computer-{provider}-{leg}-{model}-{mode}.yaml")))
}

/// Every event recorded for a turn, as JSON.
fn events(turn: &RecordedTurn) -> Vec<Value> {
    turn.response
        .sse
        .iter()
        .flatten()
        .filter_map(|frame| frame.lines().find_map(|line| line.strip_prefix("data: ")))
        .filter_map(|data| serde_json::from_str(data).ok())
        .collect()
}

/// Every item a turn returned: response output, listing data, and streamed item events.
fn items(turn: &RecordedTurn) -> Vec<Value> {
    let mut items = Vec::new();
    if let Some(body) = &turn.response.body {
        for field in ["output", "data"] {
            items.extend(body[field].as_array().into_iter().flatten().cloned());
        }
    }
    for event in events(turn) {
        items.extend(event.get("item").cloned());
        items.extend(event["response"]["output"].as_array().into_iter().flatten().cloned());
    }
    items
}

fn keys(value: &Value) -> BTreeSet<String> {
    value
        .as_object()
        .map(|object| object.keys().cloned().collect())
        .unwrap_or_default()
}

fn all_cassettes() -> Vec<(String, Recording)> {
    let mut paths: Vec<_> = std::fs::read_dir(root())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "yaml"))
        .collect();
    paths.sort();
    paths
        .into_iter()
        .map(|path| {
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            (name, load(&path))
        })
        .collect()
}

#[test]
fn every_recorded_computer_call_has_the_reference_shape() {
    let call_fields: BTreeSet<String> = ["id", "type", "status", "call_id", "actions"].map(String::from).into();
    let mut calls = 0;
    for (name, cassette) in all_cassettes() {
        let gateway = name.contains("-gateway-");
        for turn in &cassette.turns {
            for item in items(turn) {
                // The model-facing function never reaches a gateway client.
                assert!(
                    !(gateway && item["type"] == "function_call" && item["name"] == "computer"),
                    "{name} {}: {item}",
                    turn.filename
                );
                if item["type"] != "computer_call" {
                    continue;
                }
                calls += 1;
                assert!(keys(&item).is_subset(&call_fields), "{name} {}: {item}", turn.filename);
                let typed: OutputItem = serde_json::from_value(item.clone()).unwrap();
                assert!(matches!(typed, OutputItem::ComputerCall(_)), "{name}");
            }
            // A streamed call opens without actions and completes with them.
            for event in events(turn) {
                if event["type"] == "response.output_item.added" && event["item"]["type"] == "computer_call" {
                    assert_eq!(
                        keys(&event["item"]),
                        ["call_id", "id", "status", "type"].map(String::from).into(),
                        "{name} {}",
                        turn.filename
                    );
                    assert_eq!(event["item"]["status"], "in_progress", "{name}");
                }
            }
        }
    }
    assert!(calls > 40, "the recordings hold the scripted calls ({calls})");
}

/// Each listed `computer_call_output` screenshot, by whether the listing asked for `image_url`.
fn listed_screenshots(cassette: &Recording) -> Vec<(bool, Value)> {
    cassette
        .turns
        .iter()
        .filter(|turn| turn.request.path.ends_with("/input_items"))
        .flat_map(|turn| {
            let included = turn
                .request
                .query_params
                .to_string()
                .contains("computer_call_output.output.image_url");
            items(turn)
                .into_iter()
                .filter(|item| item["type"] == "computer_call_output")
                .map(move |item| (included, item["output"].clone()))
        })
        .collect()
}

#[test]
fn listings_show_screenshots_as_the_reference_does() {
    for (leg, mode) in [
        ("loop", "nonstreaming"),
        ("loop", "streaming"),
        ("file-id", "nonstreaming"),
    ] {
        let openai = listed_screenshots(&cassette(OPENAI, leg, mode));
        let gateway = listed_screenshots(&cassette(GATEWAY, leg, mode));
        assert!(!openai.is_empty() && !gateway.is_empty(), "{leg} {mode}");
        for (provider, listed) in [(OPENAI, &openai), (GATEWAY, &gateway)] {
            for (included, output) in listed {
                // Without the include, both sources are listed and the image is null; with it, the data URL returns.
                assert!(
                    output.get("file_id").is_some() || *included,
                    "{provider} {leg} {mode}: {output}"
                );
                if leg == "file-id" {
                    assert!(output["file_id"].is_string(), "{provider}: {output}");
                } else {
                    assert_eq!(
                        output["image_url"].is_string(),
                        *included,
                        "{provider} {leg} {mode}: {output}"
                    );
                }
            }
        }
    }
}

#[test]
fn gateway_rejections_match_the_reference() {
    let openai = cassette(OPENAI, "errors", "nonstreaming");
    let gateway = cassette(GATEWAY, "errors", "nonstreaming");
    // Turn 2 (an output for an unknown call_id) differs only in wording; turn 10 (`computer_use_preview`) is a
    // documented gap: the gateway ignores unknown tool types. Turns 3 and 8 continue with a model call.
    for (filename, same_error) in [
        ("t2", false),
        ("t4", true),
        ("t5", true),
        ("t6", false),
        ("t7", true),
        ("t9", true),
    ] {
        let turn = |cassette: &Recording| -> (Option<u16>, Value) {
            let turn = cassette.turns.iter().find(|turn| turn.filename == filename).unwrap();
            (
                turn.response.status_code,
                turn.response.body.clone().unwrap_or_default()["error"].clone(),
            )
        };
        let ((openai_status, openai_error), (gateway_status, gateway_error)) = (turn(&openai), turn(&gateway));
        assert_eq!(openai_status, Some(400), "{filename}");
        assert_eq!(gateway_status, Some(400), "{filename}: {gateway_error}");
        if same_error {
            for field in ["message", "type", "param", "code"] {
                assert_eq!(gateway_error[field], openai_error[field], "{filename} {field}");
            }
        }
    }
}

#[test]
fn every_recorded_loop_operates_the_screen() {
    for (name, cassette) in all_cassettes().into_iter().filter(|(name, _)| name.contains("-loop-")) {
        let calls = cassette
            .turns
            .iter()
            .flat_map(items)
            .filter(|item| item["type"] == "computer_call")
            .count();
        let screenshots = cassette
            .turns
            .iter()
            .filter(|turn| {
                serde_json::to_string(&turn.request.body).is_ok_and(|body| body.contains("computer_call_output"))
                    || turn
                        .response
                        .sse
                        .iter()
                        .flatten()
                        .any(|frame| frame.contains("computer_call_output"))
            })
            .count();
        assert!(
            calls > 0 && screenshots > 0,
            "{name}: {calls} calls, {screenshots} screenshot turns"
        );
    }
}
