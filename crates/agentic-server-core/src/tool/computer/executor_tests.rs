//! The gateway-executed computer tool against an in-process CDP endpoint: what a batch sends, what the model and
//! the client receive, and how sessions follow a response lineage.

use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use serde_json::json;
use url::Url;

use super::executor::{ComputerExecutionParams, ComputerExecutor, MAX_ACTIONS_PER_CALL, MAX_TYPE_TEXT_BYTES};
use super::lease::ComputerScope;
use super::pool::SessionPool;
use super::*;
use crate::config::ComputerConfig;
use crate::storage::create_pool_with_schema;
use crate::test_support::fake_browser::{FAKE_SCREENSHOT_BYTES, FakeBrowser};
use crate::tool::file_search::FileSearchService;
use crate::tool::handler::{GatewayExecutor, ToolOutput, ToolOutputImage};
use crate::types::file_search::FileSearchConfig;
use crate::types::io::computer::SCREENSHOT_NOT_RETAINED;
use crate::types::io::input::{FunctionToolResultMessage, ToolCallOutput, ToolOutputContent};
use crate::types::io::output::GatewayCallStatus;
use crate::types::io::{ComputerCallOutputMessage, ComputerCallStatus, ComputerScreenshot};
use crate::types::tools::ComputerScreenshotRetention;

pub(super) fn config(endpoint: &str) -> ComputerConfig {
    ComputerConfig::default()
        .with_endpoint(Some(Url::parse(endpoint).unwrap()))
        .with_allowed_domains(vec!["example.com".to_owned()])
        .with_start_url(Some(Url::parse("https://example.com/").unwrap()))
}

pub(super) fn executor(config: &ComputerConfig) -> Arc<ComputerExecutor> {
    let settings = cdp_settings(config, Duration::from_secs(2)).unwrap().unwrap();
    let pool = SessionPool::new(settings, config, Arc::new(reqwest::Client::new()));
    Arc::new(ComputerExecutor::new(pool))
}

pub(super) fn params(
    executor: &ComputerExecutor,
    response_id: &str,
    predecessor: Option<&str>,
) -> ComputerExecutionParams {
    ComputerExecutionParams {
        lease: executor.pool().lease(ComputerScope {
            response_id: response_id.to_owned(),
            predecessor: predecessor.map(str::to_owned),
            keep: true,
        }),
        retention: ComputerScreenshotRetention::None,
        files: None,
    }
}

pub(super) fn arguments(actions: &serde_json::Value) -> String {
    json!({"actions": actions}).to_string()
}

fn model_call(arguments: &str) -> FunctionToolCall {
    serde_json::from_value(json!({
        "type": "function_call", "id": "fc_7", "call_id": "call_1", "name": COMPUTER_FUNCTION_NAME,
        "arguments": arguments, "status": "completed"
    }))
    .unwrap()
}

pub(super) async fn run(
    executor: &ComputerExecutor,
    params: &ComputerExecutionParams,
    actions: &serde_json::Value,
) -> ToolOutput {
    executor
        .execute("call_1", COMPUTER_FUNCTION_NAME, &arguments(actions), params)
        .await
        .expect("the call produces an output")
}

fn page_methods(browser: &FakeBrowser) -> Vec<String> {
    browser
        .commands()
        .into_iter()
        .filter(|command| command.session_id.is_some())
        .map(|command| command.method)
        .collect()
}

/// `ctrl+a` goes down in order and up in reverse, with no text, so it selects instead of typing.
fn assert_chord_selects_without_typing(browser: &FakeBrowser) {
    let keys: Vec<_> = browser
        .commands()
        .into_iter()
        .filter(|command| command.method == "Input.dispatchKeyEvent")
        .map(|command| {
            (
                command.params["type"].clone(),
                command.params["key"].clone(),
                command.params["text"].clone(),
            )
        })
        .collect();
    assert_eq!(
        keys,
        [
            (json!("rawKeyDown"), json!("Control"), json!(null)),
            (json!("rawKeyDown"), json!("a"), json!(null)),
            (json!("keyUp"), json!("a"), json!(null)),
            (json!("keyUp"), json!("Control"), json!(null)),
        ]
    );
}

#[tokio::test]
async fn a_batch_runs_in_order_then_reports_and_captures_the_screen() {
    let browser = FakeBrowser::start().await;
    let executor = executor(&config(browser.url()));
    let params = params(&executor, "resp_a", None);
    let actions = json!([
        {"type": "click", "button": "left", "x": 10, "y": 20, "keys": null},
        {"type": "type", "text": "penguin"},
        {"type": "keypress", "keys": ["ctrl", "a"]}
    ]);
    let output = run(&executor, &params, &actions).await;

    assert!(!output.is_failure(), "{}", output.output);
    assert_eq!(
        output.output,
        "Opened a new browser session. Ran 3 of 3 actions. The page is https://example.com/."
    );
    let image = output.image.as_ref().expect("a screenshot");
    let expected = base64::engine::general_purpose::STANDARD.encode(FAKE_SCREENSHOT_BYTES);
    assert_eq!(image.data_url, format!("data:image/jpeg;base64,{expected}"));
    assert_eq!(image.file_id, None);

    let commands = browser.commands();
    let (watcher, session): (Vec<_>, Vec<_>) = commands
        .iter()
        .partition(|command| command.connection == commands[0].connection);
    let watcher: Vec<_> = watcher.iter().map(|command| command.method.as_str()).collect();
    assert_eq!(
        watcher,
        ["Target.setAutoAttach"],
        "the watcher holds new pages and workers before the session opens"
    );
    assert_eq!(commands[0].params["filter"].as_array().map(Vec::len), Some(3));
    let setup: Vec<_> = session.iter().take(10).map(|command| command.method.as_str()).collect();
    assert_eq!(
        setup,
        [
            "Target.createBrowserContext",
            "Target.createTarget",
            "Target.attachToTarget",
            "Fetch.enable",
            "Page.enable",
            "Page.setPrerenderingAllowed",
            "Inspector.enable",
            "Target.setAutoAttach",
            "Emulation.setDeviceMetricsOverride",
            "Page.navigate"
        ]
    );
    let input: Vec<_> = page_methods(&browser)
        .into_iter()
        .filter(|method| method.starts_with("Input."))
        .collect();
    assert_eq!(
        input,
        [
            "Input.dispatchMouseEvent",
            "Input.dispatchMouseEvent",
            "Input.dispatchMouseEvent",
            "Input.insertText",
            "Input.dispatchKeyEvent",
            "Input.dispatchKeyEvent",
            "Input.dispatchKeyEvent",
            "Input.dispatchKeyEvent"
        ]
    );
    assert_chord_selects_without_typing(&browser);
    assert_eq!(
        page_methods(&browser).last().map(String::as_str),
        Some("Page.captureScreenshot")
    );
    assert!(
        browser
            .commands()
            .iter()
            .filter(|command| command.method.starts_with("Input."))
            .all(|command| command.session_id.as_deref() == Some("page-2"))
    );

    let call = model_call(&arguments(&actions));
    let Some(OutputItem::ComputerCall(public)) =
        executor.public_output(&call, &output, GatewayCallStatus::Completed, &params)
    else {
        panic!("a public computer_call");
    };
    assert_eq!(public.id.as_deref(), Some("cu_7"));
    assert_eq!(public.status, Some(ComputerCallStatus::Completed));
    assert_eq!(public.actions.as_ref().map(Vec::len), Some(3));
    let follow_up = executor.follow_up_output(&call, &output, GatewayCallStatus::Completed, &params);
    assert_eq!(
        serde_json::to_value(follow_up.unwrap()).unwrap(),
        json!({"type": "computer_call_output", "id": "cuo_7", "call_id": "call_1",
            "output": {"type": "computer_screenshot"}, "status": "completed"}),
        "the client receives no image by default"
    );
}

#[tokio::test]
async fn a_failed_action_stops_the_batch_and_the_screen_is_still_captured() {
    let browser = FakeBrowser::start().await;
    let executor = executor(&config(browser.url()));
    let params = params(&executor, "resp_a", None);
    let actions = json!([
        {"type": "click", "button": "left", "x": 5000, "y": 1, "keys": null},
        {"type": "type", "text": "never typed"}
    ]);
    let output = run(&executor, &params, &actions).await;

    assert!(output.is_failure());
    assert!(
        output
            .output
            .contains("Ran 0 of 2 actions. Action 1 failed: point (5000, 1) is outside the 1024x768 screen."),
        "{}",
        output.output
    );
    assert!(output.image.is_some(), "the model still sees the screen");
    assert!(!browser.methods().iter().any(|method| method == "Input.insertText"));
    let call = model_call(&arguments(&actions));
    let follow_up = executor.follow_up_output(&call, &output, GatewayCallStatus::Completed, &params);
    let Some(OutputItem::ComputerCallOutput(follow_up)) = follow_up else {
        panic!("a computer_call_output");
    };
    assert_eq!(follow_up.status, Some(ComputerCallStatus::Incomplete));
}

#[tokio::test]
async fn text_longer_than_one_type_action_carries_refuses_the_batch_before_any_browser_work() {
    let browser = FakeBrowser::start().await;
    let executor = executor(&config(browser.url()));
    let params = params(&executor, "resp_a", None);
    let actions = json!([
        {"type": "click", "button": "left", "x": 1, "y": 1},
        {"type": "type", "text": "x".repeat(MAX_TYPE_TEXT_BYTES + 1)},
    ]);
    let error = executor
        .execute("call_1", COMPUTER_FUNCTION_NAME, &arguments(&actions), &params)
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("at most 65536 bytes in one action"),
        "{error}"
    );
    assert_eq!(browser.sessions(), 0, "not even the click ran");
    let fits = json!([{"type": "type", "text": "x".repeat(MAX_TYPE_TEXT_BYTES)}]);
    assert!(run(&executor, &params, &fits).await.output.contains("Ran 1 of 1"));
}

#[tokio::test]
async fn an_oversized_or_invalid_batch_is_refused_before_any_browser_work() {
    let browser = FakeBrowser::start().await;
    let executor = executor(&config(browser.url()));
    let params = params(&executor, "resp_a", None);
    let waits = serde_json::Value::Array(vec![json!({"type": "wait"}); MAX_ACTIONS_PER_CALL + 1]);
    let error = executor
        .execute("call_1", COMPUTER_FUNCTION_NAME, &arguments(&waits), &params)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("at most 20 actions"), "{error}");
    let error = executor
        .execute(
            "call_1",
            COMPUTER_FUNCTION_NAME,
            r#"{"action": {"type": "wait"}}"#,
            &params,
        )
        .await
        .unwrap_err();
    assert!(error.to_string().contains("not a valid action batch"), "{error}");
    assert_eq!(browser.sessions(), 0);
}

#[tokio::test]
async fn a_request_outside_the_allow_list_is_refused_and_reported() {
    let browser = FakeBrowser::start().await;
    browser.request_on_click("https://evil.test/track?id=1");
    let executor = executor(&config(browser.url()));
    let params = params(&executor, "resp_a", None);
    let output = run(
        &executor,
        &params,
        &json!([{"type": "click", "button": "left", "x": 1, "y": 1, "keys": null}]),
    )
    .await;

    let refusal = browser
        .commands()
        .into_iter()
        .find(|command| command.method == "Fetch.failRequest")
        .expect("the request is refused");
    assert_eq!(refusal.params["errorReason"], "BlockedByClient");
    assert_eq!(refusal.session_id.as_deref(), Some("page-2"));
    assert!(
        output
            .output
            .contains("The gateway's domain policy blocked requests to: evil.test."),
        "{}",
        output.output
    );

    browser.request_on_click("https://www.example.com/next");
    run(
        &executor,
        &params,
        &json!([{"type": "click", "button": "left", "x": 1, "y": 1, "keys": null}]),
    )
    .await;
    assert!(browser.methods().iter().any(|method| method == "Fetch.continueRequest"));
}

#[tokio::test]
async fn a_long_page_address_cannot_outgrow_the_report() {
    let browser = FakeBrowser::start().await;
    let long = format!("https://example.com/?q={}", "a".repeat(100_000));
    let executor = executor(&config(browser.url()).with_start_url(Some(Url::parse(&long).unwrap())));
    let output = run(
        &executor,
        &params(&executor, "resp_a", None),
        &json!([{"type": "screenshot"}]),
    )
    .await;
    assert!(!output.is_failure(), "{}", output.output);
    assert!(output.output.len() < 3 * 1024, "{} bytes", output.output.len());
    assert!(
        output.output.contains("The page is https://example.com/?q=aaa"),
        "{}",
        output.output
    );
    assert!(
        output.output.ends_with("….") || output.output.contains("…"),
        "{}",
        output.output
    );
}

#[tokio::test]
async fn an_unreachable_browser_is_a_failed_call_without_a_screenshot() {
    let executor = executor(&config("ws://127.0.0.1:9/devtools/browser/none"));
    let params = params(&executor, "resp_a", None);
    let output = run(&executor, &params, &json!([{"type": "screenshot"}])).await;
    assert!(output.is_failure());
    assert!(
        output.output.starts_with("The browser is unavailable"),
        "{}",
        output.output
    );
    assert!(output.image.is_none());
    assert_eq!(executor.pool().counts(), (0, 0), "the failed open returns its slot");
}

#[test]
fn only_the_latest_screenshots_stay_images() {
    let mut items = Vec::new();
    for index in 0..5 {
        let call_id = format!("call_{index}");
        items.push(InputItem::FunctionCall(
            serde_json::from_value(
                json!({"type": "function_call", "call_id": call_id, "name": COMPUTER_FUNCTION_NAME,
                "arguments": "{\"actions\":[]}"}),
            )
            .unwrap(),
        ));
        let output = ToolOutput::success(call_id, "Ran 0 of 0 actions.").with_image(ToolOutputImage {
            data_url: format!("data:image/jpeg;base64,{index}"),
            file_id: None,
        });
        items.push(InputItem::FunctionCallOutput(output.into()));
    }
    let mut input = ResponsesInput::from(items);
    let dropped = retain_recent_screenshots(&mut input);
    assert_eq!(
        dropped,
        "data:image/jpeg;base64,0".len() * 2,
        "the two oldest images' bytes"
    );
    let images: Vec<bool> = input
        .input_items()
        .filter_map(|item| match item.as_ref() {
            InputItem::FunctionCallOutput(output) => Some(matches!(&output.output,
                ToolCallOutput::Content(parts) if parts.iter().any(|part| matches!(part, ToolOutputContent::InputImage(_))))),
            _ => None,
        })
        .collect();
    assert_eq!(images, [false, false, true, true, true]);
    let ResponsesInput::Items(items) = &input else {
        unreachable!()
    };
    let InOutItem::Input(InputItem::FunctionCallOutput(oldest)) = &items[1] else {
        panic!("an output");
    };
    let ToolCallOutput::Content(parts) = &oldest.output else {
        panic!("content parts");
    };
    assert!(matches!(&parts[1], ToolOutputContent::InputText(text) if text.text == SCREENSHOT_NOT_RETAINED));
}

#[test]
fn a_screenshot_without_an_image_reaches_the_model_as_a_note() {
    let output: ComputerCallOutputMessage = serde_json::from_value(json!({
        "type": "computer_call_output", "call_id": "call_1", "output": {"type": "computer_screenshot"}
    }))
    .unwrap();
    assert!(matches!(&output.output, ComputerScreenshot::ComputerScreenshot(_)));
    let lowered = FunctionToolResultMessage::from(output);
    assert!(matches!(lowered.output, ToolCallOutput::Text(text) if text == SCREENSHOT_NOT_RETAINED));
}

#[tokio::test]
async fn a_tls_endpoint_fails_its_handshake_instead_of_panicking() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("wss://{}/devtools/browser/x", listener.local_addr().unwrap());
    let executor = executor(&config(&url));
    let output = run(
        &executor,
        &params(&executor, "resp_a", None),
        &json!([{"type": "screenshot"}]),
    )
    .await;
    assert!(output.is_failure());
    assert!(
        output.output.starts_with("The browser is unavailable"),
        "{}",
        output.output
    );
}

#[tokio::test]
async fn a_screenshot_that_cannot_be_kept_as_a_file_leaves_the_call_incomplete() {
    let browser = FakeBrowser::start().await;
    let executor = executor(&config(browser.url()));
    let storage = tempfile::tempdir().unwrap();
    let directory = storage.path().join("files");
    let files = FileSearchService::new(
        create_pool_with_schema(Some("sqlite::memory:")).await.unwrap(),
        Arc::new(reqwest::Client::new()),
        FileSearchConfig {
            files_storage_dir: Some(directory.clone()),
            ..FileSearchConfig::default()
        },
    )
    .unwrap();
    // The storage directory becomes a plain file, so storing the screenshot fails.
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::write(&directory, b"").unwrap();
    let mut params = params(&executor, "resp_a", None);
    params.retention = ComputerScreenshotRetention::File;
    params.files = Some(files);

    let actions = json!([{"type": "screenshot"}]);
    let output = run(&executor, &params, &actions).await;
    assert!(output.is_failure(), "{}", output.output);
    assert!(
        output.output.contains("The screenshot was not kept as a file"),
        "{}",
        output.output
    );
    let image = output.image.as_ref().expect("the model still sees the screen");
    assert!(image.file_id.is_none());
    let follow_up = executor.follow_up_output(
        &model_call(&arguments(&actions)),
        &output,
        GatewayCallStatus::Completed,
        &params,
    );
    let Some(OutputItem::ComputerCallOutput(follow_up)) = follow_up else {
        panic!("a computer_call_output");
    };
    assert_eq!(follow_up.status, Some(ComputerCallStatus::Incomplete));
    assert!(follow_up.output.image().file_id.is_none());
}
