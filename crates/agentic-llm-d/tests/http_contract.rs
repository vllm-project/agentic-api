use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use agentic_core::executor::{ConversationHandler, ResponseHandler};
use agentic_core::storage::{ConversationStore, DbPool, ResponseStore, create_pool_with_schema};
use agentic_core::test_support::TestContext;
use agentic_llm_d::{BackendSecrets, BackendState, build_router};
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use tower::ServiceExt;

const API_TOKEN: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const SIGNING_KEY: &[u8] = b"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

async fn state() -> BackendState {
    let pool = create_pool_with_schema(Some("sqlite://?mode=memory"))
        .await
        .expect("pool");
    state_over(pool).await
}

async fn state_over(pool: Arc<DbPool>) -> BackendState {
    BackendState {
        exec_ctx: Arc::new(
            TestContext::new("http://localhost:8000")
                .handlers(
                    ConversationHandler::new(ConversationStore::new(Arc::clone(&pool))),
                    ResponseHandler::new(ResponseStore::new(pool)),
                )
                .build()
                .await,
        ),
        secrets: BackendSecrets::new(SIGNING_KEY.to_vec(), API_TOKEN.to_owned()).expect("valid secrets"),
    }
}

async fn response_json(response: axum::response::Response) -> Value {
    let bytes = to_bytes(response.into_body(), usize::MAX).await.expect("body");
    serde_json::from_slice(&bytes).expect("JSON response")
}

async fn hydrate_context(router: &Router, input: &str) -> String {
    let response = router
        .clone()
        .oneshot(
            Request::post("/v1alpha/responses/hydrate")
                .header("content-type", "application/json")
                .header("x-agentic-workload-token", API_TOKEN)
                .body(Body::from(
                    json!({"model": "test-model", "input": input, "store": true}).to_string(),
                ))
                .expect("request"),
        )
        .await
        .expect("router response");
    assert_eq!(response.status(), StatusCode::OK);
    response_json(response).await["context"]
        .as_str()
        .expect("sealed context")
        .to_owned()
}

/// Post `body` to a split-execution endpoint and return its successful response.
async fn post_ok(router: &Router, step: &str, body: &Value) -> Value {
    let response = router
        .clone()
        .oneshot(
            Request::post(format!("/v1alpha/responses/{step}"))
                .header("content-type", "application/json")
                .header("x-agentic-workload-token", API_TOKEN)
                .body(Body::from(body.to_string()))
                .expect("request"),
        )
        .await
        .expect("router response");
    let status = response.status();
    let response = response_json(response).await;
    assert_eq!(status, StatusCode::OK, "{step}: {response}");
    response
}

async fn assert_body_too_large(response: axum::response::Response) {
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(
        response_json(response).await,
        json!({
            "error": {
                "message": "request body too large",
                "type": "invalid_request_error",
                "code": "body_too_large"
            }
        })
    );
}

#[tokio::test]
async fn hydrate_rejects_unsupported_parameters_with_a_standard_envelope() {
    let router = build_router(state().await);
    for (param, value, code) in [
        ("background", json!(true), "unsupported_value"),
        ("prompt", json!({"id": "pmpt_1"}), "unsupported_parameter"),
    ] {
        let mut body = json!({"model": "test-model", "input": "hi", "store": true});
        body[param] = value;
        let response = router
            .clone()
            .oneshot(
                Request::post("/v1alpha/responses/hydrate")
                    .header("content-type", "application/json")
                    .header("x-agentic-workload-token", API_TOKEN)
                    .body(Body::from(body.to_string()))
                    .expect("request"),
            )
            .await
            .expect("router response");

        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{body}");
        let error = response_json(response).await;
        assert_eq!(error["error"]["type"], "invalid_request_error", "{error}");
        assert_eq!(error["error"]["code"], code, "{error}");
        assert_eq!(error["error"]["param"], param, "{error}");
    }
}

#[tokio::test]
async fn missing_workload_token_has_a_standard_error_envelope() {
    let response = build_router(state().await)
        .oneshot(
            Request::post("/v1alpha/responses/hydrate")
                .header("content-type", "application/json")
                .body(Body::from("{}"))
                .expect("request"),
        )
        .await
        .expect("router response");

    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        response_json(response).await,
        json!({
            "error": {
                "message": "missing or invalid workload token",
                "type": "authentication_error",
                "code": "invalid_workload_token"
            }
        })
    );
}

#[tokio::test]
async fn hydrate_rejects_a_body_that_cannot_fit_the_round_trip_budget() {
    let body = json!({
        "model": "test-model",
        "input": "x".repeat(2 * 1024 * 1024),
        "store": true
    })
    .to_string();
    let response = build_router(state().await)
        .oneshot(
            Request::post("/v1alpha/responses/hydrate")
                .header("content-type", "application/json")
                .header("x-agentic-workload-token", API_TOKEN)
                .body(Body::from(body))
                .expect("request"),
        )
        .await
        .expect("router response");

    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(
        response_json(response).await,
        json!({
            "error": {
                "message": "request body too large",
                "type": "invalid_request_error",
                "code": "body_too_large"
            }
        })
    );
}

#[tokio::test]
async fn a_near_limit_hydrate_response_can_be_persisted() {
    let router = build_router(state().await);
    let body = json!({
        "model": "test-model",
        "input": "x".repeat(1_900_000),
        "store": true
    })
    .to_string();
    let hydrated = router
        .clone()
        .oneshot(
            Request::post("/v1alpha/responses/hydrate")
                .header("content-type", "application/json")
                .header("x-agentic-workload-token", API_TOKEN)
                .body(Body::from(body))
                .expect("request"),
        )
        .await
        .expect("router response");
    assert_eq!(hydrated.status(), StatusCode::OK);
    let context = response_json(hydrated).await["context"]
        .as_str()
        .expect("sealed context")
        .to_owned();

    let persisted = router
        .oneshot(
            Request::post("/v1alpha/responses/persist")
                .header("content-type", "application/json")
                .header("x-agentic-workload-token", API_TOKEN)
                .body(Body::from(
                    json!({
                        "context": context,
                        "response": {
                            "id": "resp_upstream",
                            "object": "response",
                            "created_at": 1_700_000_000,
                            "model": "test-model",
                            "status": "completed",
                            "output": []
                        }
                    })
                    .to_string(),
                ))
                .expect("request"),
        )
        .await
        .expect("router response");

    assert_eq!(persisted.status(), StatusCode::OK);
}

#[tokio::test]
async fn persist_rejects_each_size_budget_with_a_standard_envelope() {
    let router = build_router(state().await);
    let response = router
        .clone()
        .oneshot(
            Request::post("/v1alpha/responses/persist")
                .header("content-type", "application/json")
                .header("x-agentic-workload-token", API_TOKEN)
                .body(Body::from("x".repeat(16 * 1024 * 1024 + 1)))
                .expect("request"),
        )
        .await
        .expect("router response");
    assert_body_too_large(response).await;

    for body in [
        json!({
            "context": "x".repeat(6 * 1024 * 1024 + 1),
            "response": {"id": "resp_upstream", "status": "completed", "output": []}
        })
        .to_string(),
        json!({
            "context": "valid-size-but-not-sealed",
            "sse": "x".repeat(4 * 1024 * 1024 + 1)
        })
        .to_string(),
    ] {
        let response = router
            .clone()
            .oneshot(
                Request::post("/v1alpha/responses/persist")
                    .header("content-type", "application/json")
                    .header("x-agentic-workload-token", API_TOKEN)
                    .body(Body::from(body))
                    .expect("request"),
            )
            .await
            .expect("router response");
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(response_json(response).await["error"]["code"], "body_too_large");
    }
}

#[tokio::test]
async fn duplicate_persist_has_a_standard_conflict_envelope() {
    let router = build_router(state().await);
    let context = hydrate_context(&router, "What is 2+2?").await;
    let body = json!({
        "context": context,
        "response": {
            "id": "resp_upstream",
            "object": "response",
            "created_at": 1_700_000_000,
            "model": "test-model",
            "status": "completed",
            "output": []
        }
    })
    .to_string();

    let first = router
        .clone()
        .oneshot(
            Request::post("/v1alpha/responses/persist")
                .header("content-type", "application/json")
                .header("x-agentic-workload-token", API_TOKEN)
                .body(Body::from(body.clone()))
                .expect("request"),
        )
        .await
        .expect("router response");
    assert_eq!(first.status(), StatusCode::OK);
    let response_id = response_json(first).await["id"]
        .as_str()
        .expect("stored response id")
        .to_owned();

    let duplicate = router
        .oneshot(
            Request::post("/v1alpha/responses/persist")
                .header("content-type", "application/json")
                .header("x-agentic-workload-token", API_TOKEN)
                .body(Body::from(body))
                .expect("request"),
        )
        .await
        .expect("router response");
    assert_eq!(duplicate.status(), StatusCode::CONFLICT);
    assert_eq!(
        response_json(duplicate).await,
        json!({
            "error": {
                "message": format!("conflict: a turn is already stored under '{response_id}'"),
                "type": "conflict_error",
                "code": "response_already_stored"
            }
        })
    );
}

#[tokio::test]
async fn a_split_turn_is_stored_after_the_retention_of_the_response_it_continues_ends() {
    let pool = create_pool_with_schema(Some("sqlite://?mode=memory"))
        .await
        .expect("pool");
    let state = state_over(Arc::clone(&pool)).await;
    let jobs = state.exec_ctx.background_jobs().clone();
    let router = build_router(state);
    let hydrate = async |input: &str, previous: &Value| {
        let body = json!({"model": "test-model", "input": input, "store": true, "previous_response_id": previous});
        post_ok(&router, "hydrate", &body).await
    };
    let persist = async |hydration: &Value| {
        let response = json!({
            "id": "resp_upstream", "object": "response", "created_at": 1_700_000_000, "model": "test-model",
            "status": "completed", "output": []
        });
        post_ok(
            &router,
            "persist",
            &json!({"context": hydration["context"], "response": response}),
        )
        .await
    };
    let execute = async |sql: &str| {
        sqlx::query(sql)
            .execute(pool.as_ref())
            .await
            .expect("update the parent");
    };

    // The parent is kept as a finished `store: false` background response is.
    let parent = persist(&hydrate("parent", &Value::Null).await).await;
    execute("UPDATE responses SET background_retention_ms = 600000").await;
    let before = SystemTime::now().duration_since(UNIX_EPOCH).expect("clock").as_millis();
    let child = hydrate("child", &parent["id"]).await;
    let held_until: i64 = sqlx::query_scalar("SELECT background_held_until FROM responses")
        .fetch_one(pool.as_ref())
        .await
        .expect("the hold");
    let usable = Duration::from_mins(11).as_millis();
    assert!(
        u128::try_from(held_until).expect("a time") > before + usable,
        "the hold outlasts the context and its leeway"
    );

    // Its retention ends while the model runs, and a gateway that shares the database runs maintenance.
    execute("UPDATE responses SET background_retained_until = 1").await;
    assert_eq!(jobs.delete_past_retention().await.expect("maintenance"), 0);
    let child = persist(&child).await;
    execute("UPDATE responses SET background_held_until = 0 WHERE background_retention_ms IS NOT NULL").await;
    assert_eq!(jobs.delete_past_retention().await.expect("maintenance"), 1);

    let next = hydrate("next", &child["id"]).await;
    let input = next["request"]["input"].to_string();
    let order: Vec<_> = ["parent", "child", "next"].map(|text| input.find(text)).into();
    assert!(order.iter().all(Option::is_some) && order.is_sorted(), "{input}");
}
