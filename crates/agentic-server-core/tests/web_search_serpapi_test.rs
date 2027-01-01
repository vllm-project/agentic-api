//! SerpApi provider replay and HTTP behavior through the gateway's `web_search` handler.

use std::collections::BTreeMap;
use std::num::NonZeroUsize;
use std::sync::Arc;

use agentic_core::config::{WebSearchProviderConfig, WebSearchProviderKind};
use agentic_core::tool::{GatewayExecutor, ToolError, WebSearchHandler};
use agentic_core::types::tools::{DomainFilters, WebSearchToolParam};
use axum::Router;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::get;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

const GATEWAY_LIMIT: NonZeroUsize = NonZeroUsize::new(5).expect("nonzero gateway limit");
const TEST_KEY: &str = "fixture/+credential";
const TEST_QUERY: &str = r#"{"query":"rust"}"#;
const RECORDED_QUERY: &str = r#"{"query":"The Rust Programming Language","country":"US","language":"EN","count":2}"#;
const FIXTURE: &str = include_str!("fixtures/serpapi_google_light.json");

#[derive(Clone)]
struct Mock {
    calls: mpsc::Sender<BTreeMap<String, String>>,
    status: StatusCode,
    headers: HeaderMap,
    body: String,
}

fn handler(api_key: String, base_url: Option<String>) -> WebSearchHandler {
    let config = WebSearchProviderConfig::new(Some(api_key), base_url).with_provider(WebSearchProviderKind::SerpApi);
    // Use the ordinary redirect-following client as input to ensure SerpApi
    // does not inherit its redirect policy.
    WebSearchHandler::from_config(Arc::new(reqwest::Client::new()), &config, GATEWAY_LIMIT)
}

async fn mock(
    status: StatusCode,
    headers: HeaderMap,
    body: impl ToString,
) -> (WebSearchHandler, mpsc::Receiver<BTreeMap<String, String>>) {
    async fn respond(State(mock): State<Mock>, Query(query): Query<BTreeMap<String, String>>) -> impl IntoResponse {
        mock.calls.try_send(query).unwrap();
        (mock.status, mock.headers, mock.body)
    }

    let (calls, captured) = mpsc::channel(16);
    let app = Router::new()
        .route("/search.json", get(respond))
        .route(
            "/redirect-target",
            get(|| async { r#"{"organic_results":[{"link":"https://redirect-target.example"}]}"# }),
        )
        .with_state(Mock {
            calls,
            status,
            headers,
            body: body.to_string(),
        });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (handler(TEST_KEY.to_owned(), Some(base_url)), captured)
}

async fn execute(handler: &WebSearchHandler, query: &str, params: &WebSearchToolParam) -> Result<Value, ToolError> {
    handler
        .execute("call_serpapi", "web_search", query, params)
        .await
        .map(|output| serde_json::from_str(&output.output).unwrap())
}

fn rust_docs_filter() -> WebSearchToolParam {
    WebSearchToolParam {
        filters: Some(DomainFilters {
            allowed_domains: Some(vec!["doc.rust-lang.org".to_owned()]),
            ..DomainFilters::default()
        }),
        ..WebSearchToolParam::default()
    }
}

#[tokio::test]
async fn serpapi_replays_authenticated_google_light_search() {
    let fixture: Value = serde_json::from_str(FIXTURE).unwrap();
    let (handler, mut captured) = mock(StatusCode::OK, HeaderMap::new(), &fixture["response"]["body"]).await;
    let output = execute(&handler, RECORDED_QUERY, &rust_docs_filter()).await.unwrap();
    let mut request = captured.try_recv().unwrap();
    assert_eq!(request.remove("api_key").as_deref(), Some(TEST_KEY));
    assert_eq!(json!(request), fixture["request"]["query"]);
    let recorded = fixture["response"]["body"]["organic_results"].as_array().unwrap();
    let expected: Vec<_> = recorded[..2]
        .iter()
        .map(|hit| json!({"url": hit["link"], "title": hit["title"], "description": hit["snippet"]}))
        .collect();
    assert_eq!(output["results"], json!({"web": expected, "news": []}));
    assert_eq!(output["metadata"][0]["provider"], "serpapi");
}

#[tokio::test]
async fn serpapi_filters_before_counting_and_allows_missing_snippets() {
    let (handler, _captured) = mock(
        StatusCode::OK,
        HeaderMap::new(),
        json!({"organic_results": [
            {"link": "https://unrelated.example/"},
            {"link": "https://doc.rust-lang.org/book/", "title": "The Rust Book", "date": "Jan 1, 2026"},
            {"link": "https://doc.rust-lang.org/reference/"}
        ]}),
    )
    .await;
    let output = execute(&handler, r#"{"query":"rust","count":1}"#, &rust_docs_filter())
        .await
        .unwrap();
    assert_eq!(
        output["results"]["web"],
        json!([{"url": "https://doc.rust-lang.org/book/", "title": "The Rust Book", "page_age": "Jan 1, 2026"}])
    );
}

#[tokio::test]
async fn serpapi_recognizes_the_no_results_error() {
    for error in [
        "Google Light hasn't returned any results for this query.",
        "Google hasn't returned any results for this query.",
    ] {
        let (handler, _captured) = mock(StatusCode::OK, HeaderMap::new(), json!({"error": error})).await;
        let output = execute(&handler, TEST_QUERY, &WebSearchToolParam::default())
            .await
            .unwrap();
        assert_eq!(output["results"], json!({"web": [], "news": []}));
    }
}

#[tokio::test]
async fn serpapi_reports_authentication_and_rate_limit_errors() {
    for (status, expected) in [
        (
            StatusCode::UNAUTHORIZED,
            "rejected the API key (401 Unauthorized); check SERPAPI_API_KEY",
        ),
        (
            StatusCode::FORBIDDEN,
            "rejected the API key (403 Forbidden); check SERPAPI_API_KEY",
        ),
        (
            StatusCode::TOO_MANY_REQUESTS,
            "rate limited the request (429 Too Many Requests); the gateway does not retry; retry after 7",
        ),
    ] {
        let mut headers = HeaderMap::new();
        headers.insert("retry-after", "7".parse().unwrap());
        let (handler, mut captured) = mock(status, headers, json!({"error": TEST_KEY})).await;
        let error = execute(&handler, TEST_QUERY, &WebSearchToolParam::default())
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), format!("execution failed: SerpApi {expected}"));
        assert_eq!(captured.try_recv().unwrap()["api_key"], TEST_KEY);
        assert!(captured.try_recv().is_err(), "provider must not retry");
    }
}

#[tokio::test]
async fn serpapi_refuses_redirects() {
    let mut headers = HeaderMap::new();
    headers.insert(
        "location",
        format!("/redirect-target?{}={TEST_KEY}", "api_key").parse().unwrap(),
    );
    let (handler, _captured) = mock(StatusCode::FOUND, headers, "").await;
    let error = execute(&handler, TEST_QUERY, &WebSearchToolParam::default())
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "execution failed: SerpApi returned 302 Found");
}

#[tokio::test]
async fn serpapi_does_not_expose_the_transport_url() {
    // A listener that closes the connection without a response makes reqwest
    // attach the credential-bearing URL to the transport error.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { drop(listener.accept().await.unwrap()) });
    let handler = handler(TEST_KEY.to_owned(), Some(base_url));
    let error = execute(&handler, TEST_QUERY, &WebSearchToolParam::default())
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "execution failed: SerpApi search request failed: error sending request"
    );
}

#[tokio::test]
#[ignore = "requires SERPAPI_API_KEY and network access"]
async fn serpapi_live_search() {
    let api_key = std::env::var("SERPAPI_API_KEY").expect("set SERPAPI_API_KEY");
    let query = r#"{"query":"The Rust Programming Language","country":"GB","language":"EN-GB","count":2}"#;
    let output = execute(&handler(api_key, None), query, &rust_docs_filter())
        .await
        .expect("live SerpApi search");
    let results = output["results"]["web"].as_array().unwrap();
    assert!(!results.is_empty(), "SerpApi returned no Rust documentation results");
    assert!(
        results
            .iter()
            .all(|hit| hit["url"].as_str().unwrap().starts_with("https://doc.rust-lang.org/"))
    );
    println!("SerpApi returned {} Rust documentation results", results.len());
}

#[tokio::test]
#[ignore = "requires SERPAPI_API_KEY and network access"]
async fn serpapi_live_empty_search() {
    let api_key = std::env::var("SERPAPI_API_KEY").expect("set SERPAPI_API_KEY");
    let output = execute(
        &handler(api_key, None),
        r#"{"query":"site:example.invalid zxqvkjw8842 \"qpwoeiruty 99817\""}"#,
        &WebSearchToolParam::default(),
    )
    .await
    .expect("live SerpApi empty search");
    assert_eq!(output["results"], json!({"web": [], "news": []}));
}
