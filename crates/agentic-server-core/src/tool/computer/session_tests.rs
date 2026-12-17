//! Browser sessions of the gateway-executed computer tool against an in-process CDP endpoint: how they follow a
//! response lineage, the pool's bound, and when a session is closed instead of reused.

use std::num::NonZeroUsize;
use std::time::{Duration, Instant};

use serde_json::json;

use super::executor_tests::{arguments, config, executor, params, run};
use crate::test_support::fake_browser::FakeBrowser;
use crate::tool::handler::GatewayExecutor;
use crate::types::tools::names::COMPUTER_FUNCTION_NAME;

#[tokio::test]
async fn sessions_follow_the_lineage_and_a_fork_gets_its_own() {
    let browser = FakeBrowser::start().await;
    let executor = executor(&config(browser.url()));
    let wait = json!([{"type": "screenshot"}]);

    let first = params(&executor, "resp_a", None);
    run(&executor, &first, &wait).await;
    drop(first);
    executor.pool().commit("resp_a", None);
    assert_eq!(executor.pool().counts(), (1, 1), "kept for a continuation");

    let continuation = params(&executor, "resp_b", Some("resp_a"));
    let output = run(&executor, &continuation, &wait).await;
    assert_eq!(browser.sessions(), 1, "the continuation takes the same browser");
    assert!(output.output.starts_with("Ran 1 of 1"), "{}", output.output);
    drop(continuation);
    executor.pool().commit("resp_b", Some("resp_a"));

    let fork = params(&executor, "resp_c", Some("resp_a"));
    let output = run(&executor, &fork, &wait).await;
    assert_eq!(
        browser.sessions(),
        2,
        "a second continuation of the same parent gets its own browser"
    );
    assert!(output.output.starts_with("No earlier browser session was found"));
    drop(fork);

    // A stored response that did not use the browser hands its predecessor's session on.
    executor.pool().commit("resp_d", Some("resp_b"));
    let later = params(&executor, "resp_e", Some("resp_d"));
    run(&executor, &later, &wait).await;
    assert_eq!(browser.sessions(), 2);
}

#[tokio::test]
async fn a_full_pool_refuses_a_new_session_until_one_is_idle() {
    let browser = FakeBrowser::start().await;
    let config = config(browser.url()).with_max_sessions(NonZeroUsize::new(1).unwrap());
    let executor = executor(&config);
    let wait = json!([{"type": "screenshot"}]);

    let holder = params(&executor, "resp_a", None);
    run(&executor, &holder, &wait).await;
    let other = params(&executor, "resp_b", None);
    let output = run(&executor, &other, &wait).await;
    assert!(output.is_failure());
    assert!(
        output.output.contains("all 1 browser sessions are in use"),
        "{}",
        output.output
    );

    drop(holder);
    let output = run(&executor, &other, &wait).await;
    assert!(
        !output.is_failure(),
        "the idle session is closed to make room: {}",
        output.output
    );
    assert_eq!(executor.pool().counts(), (0, 1));
}

#[tokio::test]
async fn a_batch_cut_short_never_hands_its_session_to_another_call() {
    let browser = FakeBrowser::start().await;
    browser.hang_on("Input.insertText");
    let executor = executor(&config(browser.url()));
    let params = params(&executor, "resp_a", None);
    let typing = executor.execute(
        "call_1",
        COMPUTER_FUNCTION_NAME,
        &arguments(&json!([{"type": "type", "text": "stuck"}])),
        &params,
    );
    assert!(tokio::time::timeout(Duration::from_millis(300), typing).await.is_err());

    let output = run(&executor, &params, &json!([{"type": "screenshot"}])).await;
    assert_eq!(browser.sessions(), 2, "a new browser replaces the interrupted one");
    assert!(output.output.starts_with("No earlier browser session was found"));
}

#[tokio::test]
async fn a_browser_that_stops_answering_is_reported_and_retired() {
    let browser = FakeBrowser::start().await;
    browser.hang_on("Input.insertText");
    let executor = executor(&config(browser.url()));
    let params = params(&executor, "resp_a", None);
    let started = Instant::now();
    let output = run(
        &executor,
        &params,
        &json!([{"type": "type", "text": "stuck"}, {"type": "wait"}]),
    )
    .await;
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "one command timeout, then the call reports"
    );
    assert!(output.is_failure());
    assert!(
        output
            .output
            .contains("Ran 0 of 2 actions. Action 1 failed: browser command Input.insertText timed out."),
        "{}",
        output.output
    );
    assert!(
        output.output.contains("No screenshot: the browser stopped responding"),
        "{}",
        output.output
    );
    assert!(
        !browser
            .methods()
            .iter()
            .any(|method| method == "Page.captureScreenshot"),
        "no further browser work after the timeout"
    );

    let output = run(&executor, &params, &json!([{"type": "screenshot"}])).await;
    assert_eq!(browser.sessions(), 2, "the unresponsive session is replaced");
    assert!(!output.is_failure(), "{}", output.output);
}

#[tokio::test]
async fn idle_and_expired_sessions_are_reaped() {
    let browser = FakeBrowser::start().await;
    let idle = executor(&config(browser.url()).with_idle_timeout(Duration::from_millis(1)));
    run(&idle, &params(&idle, "resp_a", None), &json!([{"type": "screenshot"}])).await;
    assert_eq!(idle.pool().counts(), (1, 1));
    tokio::time::sleep(Duration::from_millis(5)).await;
    idle.pool().reap();
    assert_eq!(idle.pool().counts(), (0, 0));

    let short_lived = executor(&config(browser.url()).with_max_session_lifetime(Duration::from_millis(1)));
    let continued = params(&short_lived, "resp_b", None);
    run(&short_lived, &continued, &json!([{"type": "screenshot"}])).await;
    drop(continued);
    assert_eq!(
        short_lived.pool().counts(),
        (0, 0),
        "a session past its lifetime is not kept"
    );
}

#[tokio::test]
async fn shutdown_closes_idle_sessions_and_refuses_new_ones() {
    let browser = FakeBrowser::start().await;
    let executor = executor(&config(browser.url()));
    let first = params(&executor, "resp_a", None);
    run(&executor, &first, &json!([{"type": "screenshot"}])).await;
    drop(first);
    executor.pool().shutdown().await;
    assert_eq!(executor.pool().counts(), (0, 0));
    let output = run(
        &executor,
        &params(&executor, "resp_b", None),
        &json!([{"type": "screenshot"}]),
    )
    .await;
    assert!(output.output.contains("shutting down"), "{}", output.output);
}

#[tokio::test]
async fn a_retry_reclaims_the_session_of_a_continuation_that_was_never_stored() {
    let browser = FakeBrowser::start().await;
    let executor = executor(&config(browser.url()));
    let wait = json!([{"type": "screenshot"}]);
    run(&executor, &params(&executor, "resp_a", None), &wait).await;
    executor.pool().commit("resp_a", None);

    // resp_b takes the browser, then fails: it is never committed.
    run(&executor, &params(&executor, "resp_b", Some("resp_a")), &wait).await;
    let retry = params(&executor, "resp_c", Some("resp_a"));
    let output = run(&executor, &retry, &wait).await;
    assert_eq!(browser.sessions(), 1, "the retry gets the browser back");
    assert!(output.output.starts_with("Ran 1 of 1"), "{}", output.output);
    drop(retry);
    executor.pool().commit("resp_c", Some("resp_a"));

    // Once a continuation is stored, a second continuation of the same parent is a fork.
    let fork = params(&executor, "resp_d", Some("resp_a"));
    run(&executor, &fork, &wait).await;
    assert_eq!(browser.sessions(), 2);
}

#[tokio::test]
async fn a_commit_while_the_lease_is_held_keeps_the_session_as_stored() {
    let browser = FakeBrowser::start().await;
    let executor = executor(&config(browser.url()));
    let wait = json!([{"type": "screenshot"}]);
    run(&executor, &params(&executor, "resp_a", None), &wait).await;
    executor.pool().commit("resp_a", None);
    let continuation = params(&executor, "resp_b", Some("resp_a"));
    run(&executor, &continuation, &wait).await;
    executor.pool().commit("resp_b", Some("resp_a"));
    drop(continuation);
    let fork = params(&executor, "resp_c", Some("resp_a"));
    run(&executor, &fork, &wait).await;
    assert_eq!(
        browser.sessions(),
        2,
        "a stored continuation's session is not reclaimed by a fork"
    );
}

#[tokio::test]
async fn a_fork_cannot_take_a_sibling_session_while_the_sibling_is_being_stored() {
    let browser = FakeBrowser::start().await;
    let executor = executor(&config(browser.url()));
    let wait = json!([{"type": "screenshot"}]);
    run(&executor, &params(&executor, "resp_a", None), &wait).await;
    executor.pool().commit("resp_a", None);

    // resp_b continues resp_a and has finished its calls; its request still holds the lease while it is stored.
    let sibling = params(&executor, "resp_b", Some("resp_a"));
    run(&executor, &sibling, &wait).await;
    let fork = params(&executor, "resp_c", Some("resp_a"));
    let output = run(&executor, &fork, &wait).await;
    assert_eq!(browser.sessions(), 2, "the fork opens its own browser");
    assert!(
        output.output.starts_with("No earlier browser session was found"),
        "{}",
        output.output
    );
    drop(fork);

    executor.pool().commit("resp_b", Some("resp_a"));
    drop(sibling);
    let continuation = params(&executor, "resp_d", Some("resp_b"));
    let output = run(&executor, &continuation, &wait).await;
    assert!(output.output.starts_with("Ran 1 of 1"), "{}", output.output);
    assert_eq!(
        browser.sessions(),
        2,
        "the stored sibling's continuation takes its browser"
    );
}

#[tokio::test]
async fn a_stored_response_that_never_used_the_browser_hands_it_on_when_its_request_ends() {
    let browser = FakeBrowser::start().await;
    let executor = executor(&config(browser.url()));
    let wait = json!([{"type": "screenshot"}]);
    run(&executor, &params(&executor, "resp_a", None), &wait).await;
    executor.pool().commit("resp_a", None);

    // resp_b declares the computer but answers without calling it; it is stored while its request holds the lease.
    let untouched = params(&executor, "resp_b", Some("resp_a"));
    executor.pool().commit("resp_b", Some("resp_a"));
    drop(untouched);
    let output = run(&executor, &params(&executor, "resp_c", Some("resp_b")), &wait).await;
    assert!(output.output.starts_with("Ran 1 of 1"), "{}", output.output);
    assert_eq!(browser.sessions(), 1);
}

#[tokio::test]
async fn a_browser_error_during_a_batch_retires_the_session() {
    let browser = FakeBrowser::start().await;
    let executor = executor(&config(browser.url()));
    let params = params(&executor, "resp_a", None);
    run(&executor, &params, &json!([{"type": "screenshot"}])).await;
    browser.fail_on("Input.dispatchMouseEvent");
    let click = json!([{"type": "click", "button": "left", "x": 1, "y": 1}]);
    let output = run(&executor, &params, &click).await;
    assert!(output.output.contains("refused by the test"), "{}", output.output);
    // A button may still be down, so the next call gets a new browser.
    run(&executor, &params, &json!([{"type": "screenshot"}])).await;
    assert_eq!(browser.sessions(), 2);
}

#[tokio::test]
async fn a_session_past_its_lifetime_is_replaced_within_a_response() {
    let browser = FakeBrowser::start().await;
    let config = config(browser.url()).with_max_session_lifetime(Duration::from_millis(200));
    let executor = executor(&config);
    let params = params(&executor, "resp_a", None);
    let wait = json!([{"type": "screenshot"}]);
    run(&executor, &params, &wait).await;
    tokio::time::sleep(Duration::from_millis(250)).await;
    let output = run(&executor, &params, &wait).await;
    assert_eq!(browser.sessions(), 2, "{}", output.output);
}

#[tokio::test]
async fn losing_the_watcher_closes_every_session_and_the_next_call_gets_a_new_browser() {
    let browser = FakeBrowser::start().await;
    let executor = executor(&config(browser.url()));
    let held = params(&executor, "resp_a", None);
    let screenshot = json!([{"type": "screenshot"}]);
    run(&executor, &held, &screenshot).await;
    assert_eq!(browser.open_connections(), 2, "the watcher and the session");

    // Nothing holds the browser's new pages and workers now, so the session's page must stop running.
    browser.disconnect(1);
    let deadline = Instant::now() + Duration::from_secs(5);
    while browser.open_connections() > 0 {
        assert!(Instant::now() < deadline, "the session's connection stays open");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let output = run(&executor, &held, &screenshot).await;
    assert!(!output.is_failure(), "{}", output.output);
    assert_eq!(browser.sessions(), 2, "a new browser replaces the retired one");
    assert_eq!(browser.open_connections(), 2, "a new watcher and the new session");
}

#[tokio::test]
async fn shutdown_closes_a_session_still_leased() {
    let browser = FakeBrowser::start().await;
    let executor = executor(&config(browser.url()));
    let held = params(&executor, "resp_a", None);
    run(&executor, &held, &json!([{"type": "screenshot"}])).await;
    executor.pool().shutdown().await;
    let deadline = Instant::now() + Duration::from_secs(5);
    while browser.open_connections() > 0 {
        assert!(Instant::now() < deadline, "a connection stays open after shutdown");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    drop(held);
    // An open that had reserved its slot before shutdown began reconnects no watcher shutdown would never close.
    assert!(executor.pool().watch().await.is_err());
    assert_eq!(browser.open_connections(), 0);
}
