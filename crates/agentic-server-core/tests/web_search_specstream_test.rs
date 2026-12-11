//! SpecStream provider behavior against a local Axum mock.
//!
//! Every test binds its own `127.0.0.1:0` listener; nothing here reaches the
//! network. Mock handlers use `try_send` so a slow test never blocks inside
//! the server task.

use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;

use agentic_core::config::{WebSearchProviderConfig, WebSearchProviderKind};
use agentic_core::tool::{GatewayExecutor, WebSearchHandler};
use agentic_core::types::event::MessageStatus;
use agentic_core::types::io::output::{FunctionToolCall, GatewayCallStatus};
use agentic_core::types::tools::{DomainFilters, WebSearchToolParam};
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::IntoResponse;
use axum::routing::get;
use axum::{Json, Router};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

mod support;

const SPECSTREAM_SEARCH_PATH: &str = "/v1/web-search";
const GATEWAY_LIMIT: NonZeroUsize = NonZeroUsize::new(5).expect("nonzero gateway limit");
const SECRET_KEY: &str = "ss_test_secret_key";

#[derive(Debug)]
struct CapturedSpecstreamRequest {
    authorization: Option<String>,
    accept: Option<String>,
    accept_encoding: Option<String>,
    params: serde_json::Value,
}

#[derive(Clone)]
struct MockSpecstream {
    tx: mpsc::Sender<CapturedSpecstreamRequest>,
    status: StatusCode,
    headers: Vec<(&'static str, &'static str)>,
    body: serde_json::Value,
}

fn capture(headers: &HeaderMap, uri: &Uri) -> CapturedSpecstreamRequest {
    let header = |name: &str| {
        headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned)
    };
    CapturedSpecstreamRequest {
        authorization: header("authorization"),
        accept: header("accept"),
        accept_encoding: header("accept-encoding"),
        params: support::query_params_as_json(uri),
    }
}

async fn spawn_mock_specstream(
    status: StatusCode,
    headers: Vec<(&'static str, &'static str)>,
    body: serde_json::Value,
) -> (
    String,
    mpsc::Receiver<CapturedSpecstreamRequest>,
    tokio::task::JoinHandle<()>,
) {
    let (tx, rx) = mpsc::channel(16);
    let app = Router::new()
        .route(
            SPECSTREAM_SEARCH_PATH,
            get(
                |State(mock): State<MockSpecstream>, headers: HeaderMap, uri: Uri| async move {
                    mock.tx
                        .try_send(capture(&headers, &uri))
                        .expect("test channel has capacity");
                    let mut response = (mock.status, Json(mock.body.clone())).into_response();
                    for (name, value) in mock.headers {
                        response.headers_mut().insert(name, value.parse().unwrap());
                    }
                    response
                },
            ),
        )
        .with_state(MockSpecstream {
            tx,
            status,
            headers,
            body,
        });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), rx, handle)
}

fn specstream_handler(base_url: &str) -> WebSearchHandler {
    let config = WebSearchProviderConfig::new(Some(SECRET_KEY.to_owned()), Some(base_url.to_owned()))
        .with_provider(WebSearchProviderKind::Specstream);
    WebSearchHandler::from_config(Arc::new(reqwest::Client::new()), &config, GATEWAY_LIMIT)
}

fn search_response() -> serde_json::Value {
    serde_json::json!({
        "ok": true,
        "data": {
            "id": "s_1",
            "request_id": "req_spec_1",
            "query": "rust async",
            "answer": null,
            "sources": [
                {
                    "url": "https://example.com/rust",
                    "title": "Rust async guide",
                    "site": "example.com",
                    "snippet": "A useful guide",
                    "published": "2026-01-02"
                },
                {
                    "url": "https://blocked.example.org/tokio",
                    "title": "Tokio",
                    "site": "blocked.example.org",
                    "snippet": "Runtime",
                    "published": null
                }
            ],
            "took_ms": 1500
        }
    })
}

fn call(arguments: &str) -> FunctionToolCall {
    FunctionToolCall {
        async_execution: false,
        agent: None,
        id: "fc_specstream".to_owned(),
        call_id: "call_specstream".to_owned(),
        name: "web_search".to_owned(),
        namespace: None,
        arguments: arguments.to_owned(),
        status: MessageStatus::Completed,
    }
}

fn output_urls(output: &str) -> Vec<String> {
    let json: serde_json::Value = serde_json::from_str(output).unwrap();
    json["results"]["web"]
        .as_array()
        .unwrap()
        .iter()
        .map(|result| result["url"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn specstream_handler_maps_results_and_public_sources() {
    let (base_url, mut captured, _handle) = spawn_mock_specstream(StatusCode::OK, Vec::new(), search_response()).await;
    let handler = specstream_handler(&base_url);
    let params = WebSearchToolParam::default();
    let arguments = r#"{"query":"rust async","count":7,"freshness":"week","country":"gb","language":"en-GB","safesearch":"Strict","livecrawl":"web"}"#;

    let output = handler
        .execute("call_specstream", "web_search", arguments, &params)
        .await
        .unwrap();

    let request = captured
        .recv()
        .await
        .expect("mock SpecStream should receive the request");
    assert_eq!(request.authorization.as_deref(), Some("Bearer ss_test_secret_key"));
    assert_eq!(request.accept.as_deref(), Some("application/json"));
    assert_eq!(
        request.accept_encoding, None,
        "core reqwest has no gzip support, so Accept-Encoding must never be sent"
    );
    assert_eq!(
        request.params,
        serde_json::json!({
            "q": "rust async",
            "num": 7,
            "speed": "fast",
            "country": "GB",
            "language": "en",
            "safe": "strict"
        })
    );

    assert_eq!(
        output.output,
        concat!(
            r#"{"query":"rust async","queries":["rust async"],"#,
            r#""results":{"web":["#,
            r#"{"url":"https://example.com/rust","title":"Rust async guide","description":"A useful guide","#,
            r#""page_age":"2026-01-02"},"#,
            r#"{"url":"https://blocked.example.org/tokio","title":"Tokio","description":"Runtime"}],"#,
            r#""news":[]},"#,
            r#""metadata":[{"provider":"specstream","query":"rust async","search_uuid":"req_spec_1","latency":1.5}]}"#
        )
    );

    let public = handler
        .public_output(&call(arguments), &output, GatewayCallStatus::Completed, &params)
        .expect("web_search_call public output");
    assert_eq!(
        serde_json::to_value(&public).unwrap()["action"]["sources"],
        serde_json::json!([
            {"url": "https://example.com/rust", "title": "Rust async guide"},
            {"url": "https://blocked.example.org/tokio", "title": "Tokio"}
        ])
    );
}

#[tokio::test]
async fn specstream_handler_applies_domain_filter_and_skips_oversized_allowlists() {
    let (base_url, mut captured, _handle) = spawn_mock_specstream(StatusCode::OK, Vec::new(), search_response()).await;
    let handler = specstream_handler(&base_url);

    // Small allowlist: forwarded server-side AND re-checked client-side to drop blocked results.
    let params = WebSearchToolParam {
        filters: Some(DomainFilters {
            allowed_domains: Some(vec!["example.com".to_owned()]),
            blocked_domains: None,
        }),
        ..WebSearchToolParam::default()
    };
    let output = handler
        .execute("call_specstream", "web_search", r#"{"query":"rust async"}"#, &params)
        .await
        .unwrap();
    let request = captured.recv().await.unwrap();
    assert_eq!(request.params["include_domains"], "example.com");
    assert_eq!(output_urls(&output.output), ["https://example.com/rust"]);

    // Oversized allowlist (>20 domains): omit include_domains server-side so the 22nd domain
    // can still be returned and retained by client-side DomainFilter.
    let body_with_22nd = serde_json::json!({
        "ok": true,
        "data": {
            "request_id": "req_spec_2",
            "sources": [
                {"url": "https://d21.com/guide", "title": "Twenty-second domain", "snippet": "Kept"},
                {"url": "https://not-allowed.com/x", "title": "Blocked", "snippet": "Dropped"}
            ],
            "took_ms": 400
        }
    });
    let (base_url2, mut captured2, _handle2) = spawn_mock_specstream(StatusCode::OK, Vec::new(), body_with_22nd).await;
    let handler2 = specstream_handler(&base_url2);
    let many_domains: Vec<String> = (0..22).map(|i| format!("d{i}.com")).collect();
    let large_params = WebSearchToolParam {
        filters: Some(DomainFilters {
            allowed_domains: Some(many_domains),
            blocked_domains: None,
        }),
        ..WebSearchToolParam::default()
    };
    let output2 = handler2
        .execute(
            "call_specstream",
            "web_search",
            r#"{"query":"rust async"}"#,
            &large_params,
        )
        .await
        .unwrap();
    let request2 = captured2.recv().await.unwrap();
    assert!(
        request2.params.get("include_domains").is_none(),
        "allowlist with >20 domains must not be sent truncated server-side"
    );
    assert_eq!(output_urls(&output2.output), ["https://d21.com/guide"]);
}

#[tokio::test]
async fn specstream_handler_reports_rejected_credentials_without_leaking_them() {
    for status in [StatusCode::UNAUTHORIZED, StatusCode::FORBIDDEN] {
        let (base_url, _captured, _handle) = spawn_mock_specstream(
            status,
            Vec::new(),
            serde_json::json!({"error": {"message": format!("{SECRET_KEY} is invalid")}}),
        )
        .await;

        let error = specstream_handler(&base_url)
            .execute(
                "call_specstream",
                "web_search",
                r#"{"query":"rust async"}"#,
                &WebSearchToolParam::default(),
            )
            .await
            .unwrap_err();

        let message = error.to_string();
        assert_eq!(
            message,
            format!("execution failed: SpecStream rejected the API key ({status}); check SPECSTREAM_API_KEY")
        );
        assert!(!message.contains(SECRET_KEY));
    }
}

#[tokio::test]
async fn specstream_handler_reports_billing_402_without_retrying() {
    let (base_url, mut captured, _handle) = spawn_mock_specstream(
        StatusCode::PAYMENT_REQUIRED,
        Vec::new(),
        serde_json::json!({"error": {"code": "insufficient_balance"}}),
    )
    .await;

    let error = specstream_handler(&base_url)
        .execute(
            "call_specstream",
            "web_search",
            r#"{"query":"rust async"}"#,
            &WebSearchToolParam::default(),
        )
        .await
        .unwrap_err();

    assert_eq!(
        error.to_string(),
        "execution failed: SpecStream reported the balance is empty or the monthly spending limit is reached (402); the gateway does not retry"
    );
    captured.recv().await.expect("one request");
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(captured.try_recv().is_err());
}

#[tokio::test]
async fn specstream_handler_surfaces_429_and_503_retry_after_without_retrying() {
    for status in [StatusCode::TOO_MANY_REQUESTS, StatusCode::SERVICE_UNAVAILABLE] {
        let (base_url, mut captured, _handle) = spawn_mock_specstream(
            status,
            vec![("retry-after", "7")],
            serde_json::json!({"error": {"message": "busy"}}),
        )
        .await;

        let error = specstream_handler(&base_url)
            .execute(
                "call_specstream",
                "web_search",
                r#"{"query":"rust async"}"#,
                &WebSearchToolParam::default(),
            )
            .await
            .unwrap_err();

        assert_eq!(
            error.to_string(),
            format!(
                "execution failed: SpecStream rate limited the request ({status}); \
                 the gateway does not retry; retry after 7"
            )
        );
        captured.recv().await.expect("one request");
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            captured.try_recv().is_err(),
            "{status} must not trigger an automatic retry"
        );
    }
}

#[tokio::test]
async fn specstream_handler_reports_other_upstream_failures_with_status() {
    let (base_url, _captured, _handle) = spawn_mock_specstream(
        StatusCode::INTERNAL_SERVER_ERROR,
        Vec::new(),
        serde_json::json!({"error": "upstream error"}),
    )
    .await;

    let error = specstream_handler(&base_url)
        .execute(
            "call_specstream",
            "web_search",
            r#"{"query":"q"}"#,
            &WebSearchToolParam::default(),
        )
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        r#"execution failed: SpecStream returned 500 Internal Server Error: {"error":"upstream error"}"#
    );
}
