//! Background mode on `POST /v1/responses`: the request is validated and stored
//! as `queued`, a supervised job writes the terminal snapshot, and
//! `POST /v1/responses/{id}/cancel` stops it.
#[allow(dead_code)]
mod background_support;
#[allow(dead_code)]
mod common;

use std::time::Duration;

use agentic_core::executor::{BACKGROUND_FOLLOW_UP, BackgroundError};
use background_support::{Gateway, HeldSearch, Model, TestDb, Turn, bounded, id, mcp_server, texts};
use http::StatusCode;
use serde_json::{Value, json};

/// A `store: false` retention short enough to pass during a test.
const RETENTION: Duration = Duration::from_millis(300);

fn text(response: &Value) -> &str {
    response["output"][0]["content"][0]["text"]
        .as_str()
        .expect("first output text")
}

#[tokio::test]
async fn background_response_is_queued_then_completes_with_a_stable_snapshot() {
    let model = Model::start(vec![Turn::Answer("first answer")]).await;
    let db = TestDb::new().await;
    let gateway = Gateway::start(&Gateway::config(&model.url, &db)).await;

    let queued = gateway
        .create_background(json!({"instructions": "be brief", "metadata": {"k": "v"}}))
        .await;
    assert_eq!(queued["object"], "response");
    assert_eq!(queued["status"], "queued");
    assert_eq!(queued["background"], true);
    assert_eq!(queued["store"], true);
    assert_eq!(queued["output"], json!([]));
    assert_eq!(queued["usage"], Value::Null);
    assert_eq!(queued["error"], Value::Null);
    assert_eq!(queued["instructions"], "be brief");
    assert_eq!(queued["metadata"], json!({"k": "v"}));
    assert!(id(&queued).starts_with("resp_"), "{queued}");

    let completed = gateway.wait_for_status(id(&queued), "completed").await;
    assert_eq!(completed["id"], queued["id"]);
    assert_eq!(completed["background"], true);
    assert_eq!(
        completed["created_at"], queued["created_at"],
        "created_at is the admission time"
    );
    assert_eq!(text(&completed), "first answer");
    assert_eq!(completed["usage"]["total_tokens"], 4);
    assert_eq!(completed["metadata"], json!({"k": "v"}));
    let upstream = model.requests.lock().await.clone();
    assert_eq!(upstream.len(), 1);
    assert!(upstream[0].get("background").is_none(), "{}", upstream[0]);

    // A finished background response is an ordinary stored response.
    let (status, items) = gateway.input_items(id(&queued)).await;
    assert_eq!(status, StatusCode::OK, "{items}");
    assert_eq!(items["data"][0]["content"][0]["text"], "hi");
    let (status, next) = gateway
        .create(json!({"model": "test-model", "input": "again", "previous_response_id": queued["id"]}))
        .await;
    assert_eq!(status, StatusCode::OK, "{next}");
    let continued = model.requests.lock().await[1].clone();
    assert_eq!(
        continued["input"].as_array().map(Vec::len),
        Some(3),
        "the continuation sees the background turn: {continued}"
    );
}

#[tokio::test]
async fn background_rejects_streaming_and_multi_agent_requests() {
    let model = Model::start(Vec::new()).await;
    let db = TestDb::new().await;
    let gateway = Gateway::start(&Gateway::config(&model.url, &db)).await;

    // `OpenAI` streams background responses (the `background-stream` recording), so the error names the issue
    // that tracks it.
    assert!(
        BackgroundError::Streaming.to_string().contains(BACKGROUND_FOLLOW_UP),
        "{}",
        BackgroundError::Streaming
    );
    for (extra, param, error) in [
        (json!({"stream": true}), "stream", BackgroundError::Streaming),
        (
            json!({"store": false, "stream": true}),
            "stream",
            BackgroundError::Streaming,
        ),
        (
            json!({"multi_agent": {"enabled": true}}),
            "multi_agent",
            BackgroundError::MultiAgent,
        ),
    ] {
        let message = error.to_string();
        let mut request = json!({"model": "test-model", "input": "hi", "background": true});
        request
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let (status, body) = gateway.create(request.clone()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{request}: {body}");
        assert_eq!(
            body,
            json!({"error": {
                "message": message, "type": "invalid_request_error", "code": "unsupported_value", "param": param
            }}),
            "{request}"
        );
    }
    assert_eq!(model.request_count().await, 0, "rejected before inference");
}

/// Poll `GET /v1/responses/{id}` until the response is gone.
async fn wait_until_missing(gateway: &Gateway, id: &str) {
    bounded(&format!("{id} to pass its retention"), async {
        while gateway.get(id).await.0 != StatusCode::NOT_FOUND {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
}

/// Run the server's maintenance once and return how many responses it deleted.
async fn delete_past_retention(gateway: &Gateway) -> usize {
    gateway.exec.background_jobs().delete_past_retention().await.unwrap()
}

/// End every retention `earlier` than it would, as if that long had passed.
async fn end_retentions(gateway: &Gateway, earlier: Duration) {
    sqlx::query("UPDATE responses SET background_retained_until = background_retained_until - $1")
        .bind(i64::try_from(earlier.as_millis()).unwrap())
        .execute(gateway.exec.storage_pool().expect("storage pool"))
        .await
        .unwrap();
}

/// Let the holds of finished turns lapse, as if a lease had passed.
async fn end_holds(gateway: &Gateway) {
    sqlx::query("UPDATE responses SET background_held_until = 0 WHERE background_held_until IS NOT NULL")
        .execute(gateway.exec.storage_pool().expect("storage pool"))
        .await
        .unwrap();
}

/// The text of each message the model received.
fn input_texts(request: &Value) -> Vec<&str> {
    request["input"]
        .as_array()
        .expect("model input")
        .iter()
        .map(|item| {
            item["content"]
                .as_str()
                .or_else(|| item["content"][0]["text"].as_str())
                .expect("message text")
        })
        .collect()
}

#[tokio::test]
async fn a_store_false_background_response_is_kept_for_its_retention_then_deleted() {
    let mut model = Model::start(vec![
        Turn::Answer("unstored answer"),
        Turn::Answer("continued answer"),
        Turn::Answer("conversation answer"),
        Turn::Hold("held answer"),
        Turn::Answer("stored answer"),
    ])
    .await;
    let db = TestDb::new().await;
    let mut config = Gateway::config(&model.url, &db);
    config.responses.background.store_false_retention = RETENTION;
    let gateway = Gateway::start(&config).await;

    // As in the `background-store-false` recording, it runs and is retrieved, listed, and continued as a stored
    // response is, and reports `store: false`.
    let unstored = gateway.create_background(json!({"store": false})).await;
    assert_eq!(
        (&unstored["status"], &unstored["store"]),
        (&json!("queued"), &json!(false))
    );
    let completed = gateway.wait_for_status(id(&unstored), "completed").await;
    assert_eq!(completed["store"], false);
    assert_eq!(text(&completed), "unstored answer");
    let (status, items) = gateway.input_items(id(&unstored)).await;
    assert_eq!((status, texts(&items)), (StatusCode::OK, vec!["hi".to_owned()]));
    let (status, child) = gateway
        .create(json!({"model": "test-model", "input": "again", "previous_response_id": unstored["id"]}))
        .await;
    assert_eq!(status, StatusCode::OK, "{child}");
    let (_, child_items) = gateway.input_items(id(&child)).await;
    assert_eq!(texts(&child_items), ["again", "unstored answer", "hi"]);
    // Its turn joins its conversation.
    let conversation = gateway.create_conversation().await;
    let in_conversation = gateway
        .create_background(json!({"store": false, "conversation": conversation, "input": "talk"}))
        .await;
    gateway.wait_for_status(id(&in_conversation), "completed").await;
    assert_eq!(
        gateway.conversation_texts(&conversation).await,
        ["talk", "conversation answer"]
    );

    // A running one is kept however long it runs; its retention starts when it finishes.
    let held = gateway.create_background(json!({"store": false})).await;
    model.wait_started(3).await;
    tokio::time::sleep(RETENTION * 2).await;
    assert_eq!(gateway.get(id(&held)).await.1["status"], "in_progress");
    model.release();
    gateway.wait_for_status(id(&held), "completed").await;
    let stored = gateway.create_background(json!({})).await;
    gateway.wait_for_status(id(&stored), "completed").await;

    // Past its retention it is gone everywhere a stored response is read.
    wait_until_missing(&gateway, id(&unstored)).await;
    for (status, body) in [
        gateway.input_items(id(&unstored)).await,
        gateway.cancel(id(&unstored)).await,
        gateway.delete(id(&unstored)).await,
    ] {
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    }
    let (status, body) = gateway
        .create(json!({"model": "test-model", "input": "late", "previous_response_id": unstored["id"]}))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"]["code"], "previous_response_not_found");
    wait_until_missing(&gateway, id(&in_conversation)).await;
    wait_until_missing(&gateway, id(&held)).await;
    // What it added elsewhere stays: the conversation's items and the stored child.
    assert_eq!(gateway.conversation_texts(&conversation).await.len(), 2);
    assert_eq!(gateway.get(id(&child)).await.0, StatusCode::OK);
    assert_eq!(gateway.get(id(&stored)).await.1["status"], "completed");

    // Maintenance deletes the rows; a stored response is never deleted.
    let pool = gateway.exec.storage_pool().expect("storage pool");
    let rows = |response: &Value| {
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM responses WHERE id = $1")
            .bind(id(response).to_owned())
            .fetch_one(pool)
    };
    assert_eq!(rows(&unstored).await.unwrap(), 1, "hidden until maintenance deletes it");
    end_holds(&gateway).await;
    assert_eq!(delete_past_retention(&gateway).await, 3);
    for response in [&unstored, &in_conversation, &held] {
        assert_eq!(rows(response).await.unwrap(), 0, "{response}");
    }
    assert_eq!(rows(&stored).await.unwrap(), 1);

    // The stored child keeps the context it inherited, and continues with it.
    let (_, child_items) = gateway.input_items(id(&child)).await;
    assert_eq!(texts(&child_items), ["again", "unstored answer", "hi"]);
    let (status, grandchild) = gateway
        .create(json!({"model": "test-model", "input": "later", "previous_response_id": child["id"]}))
        .await;
    assert_eq!(status, StatusCode::OK, "{grandchild}");
    let sent = model.requests.lock().await.last().cloned().expect("a model request");
    assert_eq!(
        input_texts(&sent),
        ["hi", "unstored answer", "again", "continued answer", "later"]
    );
    assert_eq!(delete_past_retention(&gateway).await, 0);
}

#[tokio::test]
async fn maintenance_keeps_an_expired_parent_until_the_turns_that_continue_it_are_stored() {
    for (path, stream) in [
        ("/v1/responses", false),
        ("/v1/responses", true),
        ("/v1/responses/compact", false),
    ] {
        let mut model = Model::start(vec![Turn::Answer("unstored answer"), Turn::Hold("held answer")]).await;
        let db = TestDb::new().await;
        let config = Gateway::config(&model.url, &db);
        let gateway = Gateway::start(&config).await;
        let parent = gateway.create_background(json!({"store": false})).await;
        gateway.wait_for_status(id(&parent), "completed").await;

        let mut request = json!({"model": "test-model", "input": "again", "previous_response_id": parent["id"]});
        if stream {
            request["stream"] = json!(true);
        }
        let child = async {
            let response = gateway
                .client
                .post(format!("{}{path}", gateway.url))
                .bearer_auth("test-key")
                .json(&request)
                .send()
                .await
                .expect("gateway reachable");
            assert_eq!(response.status(), StatusCode::OK, "{path} {request}");
            response.text().await.expect("response body")
        };
        let (child, ()) = tokio::join!(child, async {
            model.wait_started(1).await;
            end_retentions(&gateway, config.responses.background.store_false_retention).await;
            assert_eq!(gateway.get(id(&parent)).await.0, StatusCode::NOT_FOUND);
            assert_eq!(delete_past_retention(&gateway).await, 0, "{path} {request} is running");
            model.release();
        });

        // The child is stored, and continues with the context it inherited once its parent is deleted.
        end_holds(&gateway).await;
        assert_eq!(delete_past_retention(&gateway).await, 1);
        let child_id = if stream {
            let created = child
                .lines()
                .find_map(|line| line.strip_prefix("data: "))
                .expect("an event");
            serde_json::from_str::<Value>(created).expect("JSON event")["response"]["id"].clone()
        } else {
            serde_json::from_str::<Value>(&child).expect("JSON body")["id"].clone()
        };
        let (status, next) = gateway
            .create(json!({"model": "test-model", "input": "later", "previous_response_id": child_id}))
            .await;
        assert_eq!(status, StatusCode::OK, "{path} {request}: {next}");
        let sent = model
            .requests
            .lock()
            .await
            .last()
            .cloned()
            .expect("a model request")
            .to_string();
        for text in ["hi", "again", "held answer", "later"] {
            assert!(sent.contains(text), "{path} {request}: {text} in {sent}");
        }
    }
}

#[tokio::test]
async fn maintenance_keeps_a_conversations_expired_latest_response_until_its_call_is_answered() {
    let mut model = Model::start(vec![Turn::Search, Turn::Hold("held answer")]).await;
    let db = TestDb::new().await;
    let config = Gateway::config(&model.url, &db);
    let gateway = Gateway::start(&config).await;
    let conversation = gateway.create_conversation().await;
    let tools = json!([{"type": "function", "name": "web_search", "parameters": {"type": "object"}}]);
    let calling = gateway
        .create_background(json!({"store": false, "conversation": conversation, "tools": tools}))
        .await;
    let calling = gateway.wait_for_status(id(&calling), "completed").await;
    assert_eq!(calling["output"][0]["type"], "function_call", "{calling}");

    // Only the conversation's next turn may answer the call.
    let request = json!({"model": "test-model", "conversation": conversation, "tools": tools, "input": [
        {"type": "function_call_output", "call_id": "call_search", "output": "found"}
    ]});
    let ((status, body), ()) = tokio::join!(gateway.create(request), async {
        model.wait_started(1).await;
        end_retentions(&gateway, config.responses.background.store_false_retention).await;
        assert_eq!(
            delete_past_retention(&gateway).await,
            0,
            "the answering turn is running"
        );
        model.release();
    });
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(text(&body), "held answer");
    end_holds(&gateway).await;
    assert_eq!(delete_past_retention(&gateway).await, 1);
    let items = gateway.conversation_items(&conversation).await;
    assert_eq!(items["data"].as_array().map(Vec::len), Some(4), "{items}");
}

#[tokio::test]
async fn a_queued_background_child_needs_nothing_from_its_expired_parent() {
    let mut model = Model::start(vec![Turn::Answer("unstored answer"), Turn::Hold("held answer")]).await;
    let db = TestDb::new().await;
    let config = Gateway::config(&model.url, &db);
    let gateway = Gateway::start(&config).await;
    let parent = gateway.create_background(json!({"store": false})).await;
    gateway.wait_for_status(id(&parent), "completed").await;
    let child = gateway
        .create_background(json!({"input": "again", "previous_response_id": parent["id"]}))
        .await;
    model.wait_started(1).await;
    end_retentions(&gateway, config.responses.background.store_false_retention).await;
    end_holds(&gateway).await;
    assert_eq!(delete_past_retention(&gateway).await, 1);
    model.release();
    let child = gateway.wait_for_status(id(&child), "completed").await;
    assert_eq!(text(&child), "held answer");
    let (_, items) = gateway.input_items(id(&child)).await;
    assert_eq!(texts(&items), ["again", "unstored answer", "hi"]);
}

#[tokio::test]
async fn background_requests_are_validated_before_they_are_queued() {
    let model = Model::start(Vec::new()).await;
    let db = TestDb::new().await;
    let gateway = Gateway::start(&Gateway::config(&model.url, &db)).await;

    let (status, body) = gateway
        .create(json!({"model": "test-model", "input": "hi", "background": true,
            "previous_response_id": "resp_missing"}))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"]["code"], "previous_response_not_found");

    let (status, body) = gateway
        .create(json!({"model": "test-model", "input": "hi", "background": "true"}))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"]["code"], "invalid_type");
    assert_eq!(model.request_count().await, 0);
}

#[tokio::test]
async fn retrieval_streams_no_response_and_ignores_starting_after() {
    let model = Model::start(vec![
        Turn::Answer("background answer"),
        Turn::Answer("foreground answer"),
    ])
    .await;
    let db = TestDb::new().await;
    let gateway = Gateway::start(&Gateway::config(&model.url, &db)).await;
    let background = gateway.create_background(json!({})).await;
    gateway.wait_for_status(id(&background), "completed").await;
    let (status, foreground) = gateway.create(json!({"model": "test-model", "input": "hi"})).await;
    assert_eq!(status, StatusCode::OK, "{foreground}");

    // As in the `background-stream` recording, a response created without `background: true` is never streamed.
    for query in ["stream=true", "stream=1", "stream=true&starting_after=0"] {
        let (status, body) = gateway.get_with_query(id(&foreground), query).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{query}: {body}");
        assert_eq!(
            body["error"],
            json!({
                "message": "This response cannot be streamed because it was not created with background=true.",
                "type": "invalid_request_error", "code": "invalid_request_error", "param": "stream"
            }),
            "{query}"
        );
    }
    // Streaming a background response is not served yet.
    for query in ["stream=true", "stream=true&starting_after=3"] {
        let (status, body) = gateway.get_with_query(id(&background), query).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{query}: {body}");
        assert_eq!(
            (&body["error"]["code"], &body["error"]["param"]),
            (&json!("unsupported_value"), &json!("stream")),
            "{query}"
        );
    }
    // Without `stream=true`, `starting_after` is ignored, as `OpenAI` ignores it.
    for (response, query) in [
        (&background, "starting_after=3"),
        (&background, "stream=false&starting_after=0"),
        (&foreground, "starting_after=0"),
        (&foreground, "stream=false"),
    ] {
        let (status, body) = gateway.get_with_query(id(response), query).await;
        assert_eq!(status, StatusCode::OK, "{query}: {body}");
        assert_eq!(body["status"], "completed", "{query}");
    }
}

#[tokio::test]
async fn cancel_during_inference_drops_the_model_request() {
    let mut model = Model::start(vec![Turn::Hold("never sent")]).await;
    let db = TestDb::new().await;
    let gateway = Gateway::start(&Gateway::config(&model.url, &db)).await;
    let queued = gateway.create_background(json!({})).await;
    model.wait_started(0).await;
    gateway.wait_for_status(id(&queued), "in_progress").await;

    let (status, cancelled) = gateway.cancel(id(&queued)).await;
    assert_eq!(status, StatusCode::OK, "{cancelled}");
    assert_eq!(cancelled["status"], "cancelled");
    assert_eq!(cancelled["background"], true);
    assert_eq!(cancelled["output"], json!([]));
    model.wait_dropped(1).await;

    let (status, retrieved) = gateway.get(id(&queued)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(retrieved, cancelled);
    assert_eq!(model.request_count().await, 1, "a cancelled job is not retried");
}

#[tokio::test]
async fn cancel_during_a_gateway_tool_call_drops_the_tool_call() {
    let mut model = Model::start(vec![Turn::Search, Turn::Answer("unreachable")]).await;
    let search = HeldSearch::new();
    let db = TestDb::new().await;
    let gateway = Gateway::start_with_search(&Gateway::config(&model.url, &db), &search).await;
    let queued = gateway
        .create_background(json!({"tools": [{"type": "web_search_preview"}]}))
        .await;
    model.wait_started(0).await;
    search.wait_started().await;

    let (status, cancelled) = gateway.cancel(id(&queued)).await;
    assert_eq!(status, StatusCode::OK, "{cancelled}");
    assert_eq!(cancelled["status"], "cancelled");
    search.wait_dropped().await;
    assert_eq!(
        gateway.get(id(&queued)).await.1["status"],
        "cancelled",
        "the dropped tool call does not overwrite the cancellation"
    );
    assert_eq!(
        model.request_count().await,
        1,
        "no inference round follows the cancelled tool call"
    );
}

#[tokio::test]
async fn cancel_is_idempotent_and_rejects_finished_foreground_and_unknown_responses() {
    let mut model = Model::start(vec![Turn::Hold("never sent"), Turn::Answer("done"), Turn::Answer("fg")]).await;
    let db = TestDb::new().await;
    let gateway = Gateway::start(&Gateway::config(&model.url, &db)).await;

    let held = gateway.create_background(json!({})).await;
    model.wait_started(0).await;
    let (first_status, first) = gateway.cancel(id(&held)).await;
    let (second_status, second) = gateway.cancel(id(&held)).await;
    assert_eq!((first_status, second_status), (StatusCode::OK, StatusCode::OK));
    assert_eq!(first, second, "cancelling twice returns the same cancelled response");
    model.wait_dropped(1).await;

    let finished = gateway.create_background(json!({})).await;
    gateway.wait_for_status(id(&finished), "completed").await;
    let (status, body) = gateway.cancel(id(&finished)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(
        body,
        json!({"error": {
            "message": "Cannot cancel a completed response.",
            "type": "invalid_request_error", "code": null, "param": null
        }})
    );

    let (status, foreground) = gateway.create(json!({"model": "test-model", "input": "fg"})).await;
    assert_eq!(status, StatusCode::OK, "{foreground}");
    let (status, body) = gateway.cancel(id(&foreground)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(
        body,
        json!({"error": {
            "message": "Cannot cancel a synchronous response.",
            "type": "invalid_request_error", "code": null, "param": null
        }})
    );

    let (status, body) = gateway.cancel("resp_missing").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["error"]["type"], "invalid_request_error");
    assert_eq!(body["error"]["message"], "Response with id 'resp_missing' not found.");
}

#[tokio::test]
async fn input_items_and_continuation_see_the_input_while_running_and_after_cancel() {
    let mut model = Model::start(vec![
        Turn::Hold("never sent"),
        Turn::Answer("while running"),
        Turn::Answer("after cancel"),
    ])
    .await;
    let db = TestDb::new().await;
    let gateway = Gateway::start(&Gateway::config(&model.url, &db)).await;
    let held = gateway.create_background(json!({})).await;
    model.wait_started(0).await;
    gateway.wait_for_status(id(&held), "in_progress").await;

    for (state, next, answer) in [
        ("in_progress", "next", "while running"),
        ("cancelled", "again", "after cancel"),
    ] {
        let (status, items) = gateway.input_items(id(&held)).await;
        assert_eq!(status, StatusCode::OK, "{items}");
        assert_eq!(texts(&items), ["hi"], "{state}: the queued input, and no output");
        let (status, continued) = gateway
            .create(json!({"model": "test-model", "input": next, "previous_response_id": held["id"]}))
            .await;
        assert_eq!(status, StatusCode::OK, "{continued}");
        assert_eq!(continued["output"][0]["content"][0]["text"], answer, "{continued}");
        let (status, items) = gateway.input_items(id(&continued)).await;
        assert_eq!(status, StatusCode::OK, "{items}");
        assert_eq!(
            texts(&items),
            [next, "hi"],
            "{state}: a continuation sees the input and no output (newest first)"
        );
        if state == "in_progress" {
            assert_eq!(gateway.cancel(id(&held)).await.0, StatusCode::OK);
            model.wait_dropped(1).await;
        }
    }
    assert_eq!(gateway.get(id(&held)).await.1["status"], "cancelled");
}

#[tokio::test]
async fn deleting_a_running_background_response_stops_it_for_good() {
    let mut model = Model::start(vec![Turn::Hold("never stored")]).await;
    let db = TestDb::new().await;
    let gateway = Gateway::start(&Gateway::config(&model.url, &db)).await;
    let held = gateway.create_background(json!({})).await;
    model.wait_started(0).await;

    let (status, deleted) = gateway.delete(id(&held)).await;
    assert_eq!(status, StatusCode::OK, "{deleted}");
    model.wait_dropped(1).await;
    model.release();
    let (status, body) = gateway.get(id(&held)).await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "the stopped job did not store its row again: {body}"
    );
}

#[tokio::test]
async fn startup_fails_only_rows_whose_owner_lease_expired() {
    let mut model = Model::start(vec![Turn::Hold("lost"), Turn::Hold("kept")]).await;
    let db = TestDb::new().await;
    let config = Gateway::config(&model.url, &db);
    let first = Gateway::start(&config).await;
    let lost = first.create_background(json!({})).await;
    model.wait_started(0).await;
    let kept = first.create_background(json!({})).await;
    model.wait_started(1).await;

    // The owner of `lost` stops renewing; `kept` still has a live lease.
    let pool = first.exec.storage_pool().expect("storage pool");
    let expired = sqlx::query("UPDATE responses SET background_lease_expires_at = 0 WHERE id = $1")
        .bind(id(&lost))
        .execute(pool)
        .await
        .expect("expire the lease");
    assert_eq!(expired.rows_affected(), 1);

    let restarted = Gateway::start(&config).await;
    let failed = restarted.get(id(&lost)).await.1;
    assert_eq!(failed["status"], "failed", "{failed}");
    assert_eq!(failed["error"]["code"], "server_error", "{failed}");
    assert_eq!(failed["background"], true);
    assert_eq!(
        restarted.get(id(&kept)).await.1["status"],
        "in_progress",
        "another live instance keeps its job"
    );

    model.release();
    model.release();
    restarted.wait_for_status(id(&kept), "completed").await;
}

#[tokio::test]
async fn a_background_turn_joins_its_conversation_when_it_finishes() {
    let mut model = Model::start(vec![
        Turn::Hold("background answer"),
        Turn::Hold("late answer"),
        Turn::Answer("foreground answer"),
        Turn::Hold("never sent"),
    ])
    .await;
    let db = TestDb::new().await;
    let gateway = Gateway::start(&Gateway::config(&model.url, &db)).await;
    let conversation = gateway.create_conversation().await;

    let first = gateway
        .create_background(json!({"conversation": conversation, "input": "first"}))
        .await;
    model.wait_started(0).await;
    assert!(
        gateway.conversation_texts(&conversation).await.is_empty(),
        "a running turn's input is not in the conversation yet"
    );
    let (status, items) = gateway.input_items(id(&first)).await;
    assert_eq!(status, StatusCode::OK, "{items}");
    assert_eq!(texts(&items), ["first"], "the response lists its input while it runs");
    model.release();
    let completed = gateway.wait_for_status(id(&first), "completed").await;
    assert_eq!(completed["conversation"]["id"], conversation.as_str());
    assert_eq!(
        gateway.conversation_texts(&conversation).await,
        ["first", "background answer"]
    );
    let (_, items) = gateway.input_items(id(&first)).await;
    assert_eq!(
        items["data"][0]["id"],
        gateway.conversation_items(&conversation).await["data"][0]["id"],
        "the conversation holds the item the response listed"
    );

    // A turn that finishes while a background turn runs comes first; the background turn's input and output follow.
    let late = gateway
        .create_background(json!({"conversation": conversation, "input": "second"}))
        .await;
    model.wait_started(1).await;
    let (status, foreground) = gateway
        .create(json!({"model": "test-model", "input": "third", "conversation": conversation}))
        .await;
    assert_eq!(status, StatusCode::OK, "{foreground}");
    model.release();
    gateway.wait_for_status(id(&late), "completed").await;
    assert_eq!(
        gateway.conversation_texts(&conversation).await,
        [
            "first",
            "background answer",
            "third",
            "foreground answer",
            "second",
            "late answer"
        ]
    );
    let (status, items) = gateway.input_items(id(&late)).await;
    assert_eq!(status, StatusCode::OK, "{items}");
    assert_eq!(
        texts(&items),
        ["second", "background answer", "first"],
        "the background turn's history is what it started from (newest first)"
    );

    let cancelled = gateway
        .create_background(json!({"conversation": conversation, "input": "fourth"}))
        .await;
    model.wait_started(3).await;
    assert_eq!(gateway.cancel(id(&cancelled)).await.0, StatusCode::OK);
    model.wait_dropped(1).await;
    assert_eq!(
        gateway.conversation_texts(&conversation).await.len(),
        6,
        "a cancelled turn leaves the conversation unchanged"
    );
}

#[tokio::test]
async fn background_rows_never_store_request_scoped_mcp_credentials() {
    let mut model = Model::start(vec![Turn::Hold("never sent")]).await;
    let mcp = mcp_server().await;
    let db = TestDb::new().await;
    let gateway = Gateway::start(&Gateway::config(&model.url, &db)).await;
    let declaration = json!({
        "type": "mcp", "server_label": "stub", "server_url": mcp,
        "headers": {"Authorization": "Bearer header-secret"}, "authorization": "field-secret",
        "require_approval": "never"
    });
    let queued = gateway.create_background(json!({"tools": [declaration]})).await;
    assert_eq!(
        queued["tools"],
        json!([{"type": "mcp", "server_label": "stub", "server_url": mcp, "require_approval": "never"}])
    );
    model.wait_started(0).await;
    let pool = gateway.exec.storage_pool().expect("storage pool");
    let stored = || async {
        sqlx::query_scalar::<_, String>("SELECT metadata FROM responses WHERE id = $1")
            .bind(id(&queued))
            .fetch_one(pool)
            .await
            .expect("the background row")
    };
    let mut rows = vec![stored().await];
    gateway.wait_for_status(id(&queued), "in_progress").await;
    rows.push(stored().await);
    assert_eq!(gateway.cancel(id(&queued)).await.0, StatusCode::OK);
    rows.push(stored().await);
    for row in rows {
        for secret in ["header-secret", "field-secret"] {
            assert!(!row.contains(secret), "{secret} reached storage: {row}");
        }
    }
}
