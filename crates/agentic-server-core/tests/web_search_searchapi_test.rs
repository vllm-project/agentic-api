//! SearchApi provider behavior against a local Axum mock (#675).
//!
//! Every test binds its own `127.0.0.1:0` listener; nothing here reaches the
//! network. The filtered-search tests replay a live SearchApi response recorded
//! with `cassettes/record_searchapi_search_fixture.py`.

use std::collections::BTreeMap;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;

use agentic_core::config::{WebSearchProviderConfig, WebSearchProviderKind};
use agentic_core::tool::{GatewayExecutor, ToolOutput, WebSearchHandler};
use agentic_core::types::event::MessageStatus;
use agentic_core::types::io::output::{FunctionToolCall, GatewayCallStatus};
use agentic_core::types::tools::{DomainFilters, WebSearchToolParam};
use axum::Router;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::get;
use tokio::net::TcpListener;
use tokio::sync::mpsc;

const SEARCH_PATH: &str = "/api/v1/search";
const GATEWAY_LIMIT: NonZeroUsize = NonZeroUsize::new(5).expect("nonzero gateway limit");
const SECRET_KEY: &str = "searchapi-secret-key";
const NO_RESULTS: &str = "Google didn't return any results.";

/// A live `GET /api/v1/search` exchange for "release notes" limited to two
/// domains and the past week. Most of its links are `google.com/goto` redirects.
const FILTERED_SEARCH_FIXTURE: &str = include_str!("fixtures/searchapi_filtered_search.json");

#[derive(Debug)]
struct CapturedRequest {
    authorization: Option<String>,
    accept: Option<String>,
    query: BTreeMap<String, String>,
}

#[derive(Clone)]
struct MockSearchApi {
    tx: mpsc::Sender<CapturedRequest>,
    status: StatusCode,
    headers: Vec<(&'static str, &'static str)>,
    body: String,
}

async fn respond(
    State(mock): State<MockSearchApi>,
    Query(query): Query<BTreeMap<String, String>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let header = |name: &str| {
        headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned)
    };
    mock.tx
        .try_send(CapturedRequest {
            authorization: header("authorization"),
            accept: header("accept"),
            query,
        })
        .expect("test channel has capacity");
    let mut response = (mock.status, mock.body).into_response();
    for (name, value) in mock.headers {
        response.headers_mut().insert(name, value.parse().unwrap());
    }
    response
}

/// Starts a mock and returns a handler configured to search through it.
async fn mock_handler(
    status: StatusCode,
    headers: Vec<(&'static str, &'static str)>,
    body: impl ToString,
) -> (WebSearchHandler, mpsc::Receiver<CapturedRequest>) {
    let (tx, rx) = mpsc::channel(16);
    let app = Router::new()
        .route(SEARCH_PATH, get(respond))
        .with_state(MockSearchApi {
            tx,
            status,
            headers,
            body: body.to_string(),
        });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let config = WebSearchProviderConfig::new(Some(SECRET_KEY.to_owned()), Some(base_url))
        .with_provider(WebSearchProviderKind::SearchApi);
    let handler = WebSearchHandler::from_config(Arc::new(reqwest::Client::new()), &config, GATEWAY_LIMIT);
    (handler, rx)
}

async fn execute(handler: &WebSearchHandler, arguments: &str) -> Result<ToolOutput, String> {
    execute_with(handler, arguments, &WebSearchToolParam::default()).await
}

async fn execute_with(
    handler: &WebSearchHandler,
    arguments: &str,
    params: &WebSearchToolParam,
) -> Result<ToolOutput, String> {
    handler
        .execute("call_searchapi", "web_search", arguments, params)
        .await
        .map_err(|error| error.to_string())
}

fn output_json(output: &ToolOutput) -> serde_json::Value {
    serde_json::from_str(&output.output).unwrap()
}

#[tokio::test]
async fn searchapi_handler_sends_an_authenticated_get_and_maps_results() {
    let (handler, mut captured) = mock_handler(
        StatusCode::OK,
        Vec::new(),
        serde_json::json!({
            "search_metadata": {"id": "search_1", "status": "Success", "total_time_taken": 1.42},
            "organic_results": [
                {
                    "position": 1,
                    "title": "Rust async guide",
                    "link": "https://example.com/rust",
                    "domain": "example.com",
                    "snippet": "A useful guide",
                    "date": "3 days ago"
                },
                {"position": 2, "title": "Tokio", "link": "https://docs.example.org/tokio", "snippet": "Runtime"}
            ]
        }),
    )
    .await;
    let arguments = r#"{"query":"rust async","count":50,"freshness":"week","country":"GB","language":"en-GB","safesearch":"strict","livecrawl":"web","exclude_domains":["spam.example"]}"#;

    let output = execute(&handler, arguments).await.unwrap();

    let request = captured
        .recv()
        .await
        .expect("mock SearchApi should receive the request");
    assert_eq!(request.authorization.as_deref(), Some("Bearer searchapi-secret-key"));
    assert_eq!(request.accept.as_deref(), Some("application/json"));
    assert_eq!(
        serde_json::to_value(&request.query).unwrap(),
        serde_json::json!({
            "engine": "google",
            "q": "rust async -site:spam.example",
            "time_period": "last_week",
            "gl": "gb",
            "hl": "en",
            "lr": "lang_en",
            "safe": "active"
        }),
        "the key travels only in the Authorization header, and `num` and You.com-only arguments are not sent"
    );
    assert_eq!(
        output.output,
        concat!(
            r#"{"query":"rust async","queries":["rust async"],"#,
            r#""results":{"web":["#,
            r#"{"url":"https://example.com/rust","title":"Rust async guide","description":"A useful guide","#,
            r#""page_age":"3 days ago"},"#,
            r#"{"url":"https://docs.example.org/tokio","title":"Tokio","description":"Runtime"}],"#,
            r#""news":[]},"#,
            r#""metadata":[{"provider":"searchapi","query":"rust async","latency":1.42}]}"#
        )
    );

    let call = FunctionToolCall {
        async_execution: false,
        agent: None,
        id: "fc_searchapi".to_owned(),
        call_id: "call_searchapi".to_owned(),
        name: "web_search".to_owned(),
        namespace: None,
        arguments: arguments.to_owned(),
        status: MessageStatus::Completed,
    };
    let public = handler
        .public_output(
            &call,
            &output,
            GatewayCallStatus::Completed,
            &WebSearchToolParam::default(),
        )
        .expect("web_search_call public output");
    assert_eq!(
        serde_json::to_value(&public).unwrap()["action"]["sources"],
        serde_json::json!([
            {"url": "https://example.com/rust", "title": "Rust async guide"},
            {"url": "https://docs.example.org/tokio", "title": "Tokio"}
        ])
    );
}

/// The arguments that make the gateway send the recorded request.
const RECORDED_ARGUMENTS: &str = r#"{"query":"release notes","freshness":"week","country":"US","language":"en-US"}"#;

fn filters(allowed: &[&str], blocked: &[&str]) -> WebSearchToolParam {
    let list = |domains: &[&str]| (!domains.is_empty()).then(|| domains.iter().map(ToString::to_string).collect());
    WebSearchToolParam {
        filters: Some(DomainFilters {
            allowed_domains: list(allowed),
            blocked_domains: list(blocked),
        }),
        ..WebSearchToolParam::default()
    }
}

/// Recorded results whose real host passes `keep`, in the gateway's output shape.
fn recorded_results(fixture: &serde_json::Value, keep: impl Fn(&str) -> bool) -> Vec<serde_json::Value> {
    fixture["response"]["body"]["organic_results"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|result| keep(result["domain"].as_str().unwrap()))
        .map(|result| {
            let mut expected = serde_json::json!({
                "url": result["link"],
                "title": result["title"],
                "description": result["snippet"]
            });
            if let Some(date) = result.get("date") {
                expected["page_age"] = date.clone();
            }
            expected
        })
        .collect()
}

fn is_redirect(result: &serde_json::Value) -> bool {
    result["url"]
        .as_str()
        .unwrap()
        .starts_with("https://www.google.com/goto?")
}

#[tokio::test]
async fn searchapi_handler_replays_a_recorded_allowlisted_search() {
    let fixture: serde_json::Value = serde_json::from_str(FILTERED_SEARCH_FIXTURE).unwrap();
    let (handler, mut captured) = mock_handler(StatusCode::OK, Vec::new(), &fixture["response"]["body"]).await;

    let output = execute_with(
        &handler,
        RECORDED_ARGUMENTS,
        &filters(&["rust-lang.org", "github.com"], &[]),
    )
    .await
    .unwrap();

    assert_eq!(
        serde_json::to_value(captured.recv().await.unwrap().query).unwrap(),
        fixture["request"]["query"],
        "the gateway must send the request that was recorded"
    );
    let expected = recorded_results(&fixture, |_| true);
    assert!(
        expected.iter().any(is_redirect),
        "the recording must exercise google.com/goto links"
    );
    let output = output_json(&output);
    assert_eq!(
        output["results"]["web"],
        serde_json::Value::Array(expected),
        "a redirect to an allowed domain survives the allowlist"
    );
    assert_eq!(
        output["metadata"][0]["latency"],
        fixture["response"]["body"]["search_metadata"]["total_time_taken"]
    );
}

#[tokio::test]
async fn searchapi_handler_filters_recorded_results_by_their_real_domain() {
    let fixture: serde_json::Value = serde_json::from_str(FILTERED_SEARCH_FIXTURE).unwrap();
    let on_github = |domain: &str| domain == "github.com" || domain.ends_with(".github.com");

    // The provider ignoring `-site:` must not let a blocked host through, even
    // behind a redirect.
    let (handler, _captured) = mock_handler(StatusCode::OK, Vec::new(), &fixture["response"]["body"]).await;
    let output = execute_with(&handler, RECORDED_ARGUMENTS, &filters(&[], &["github.com"]))
        .await
        .unwrap();
    let expected = recorded_results(&fixture, |domain| !on_github(domain));
    assert!(expected.len() < recorded_results(&fixture, |_| true).len());
    assert_eq!(
        output_json(&output)["results"]["web"],
        serde_json::Value::Array(expected)
    );

    // Without `domain` a redirect's destination is unknown, so either filter rejects it.
    let mut body = fixture["response"]["body"].clone();
    for result in body["organic_results"].as_array_mut().unwrap() {
        result.as_object_mut().unwrap().remove("domain");
    }
    for params in [filters(&["github.com"], &[]), filters(&[], &["example.com"])] {
        let (handler, _captured) = mock_handler(StatusCode::OK, Vec::new(), &body).await;
        let output = execute_with(&handler, RECORDED_ARGUMENTS, &params).await.unwrap();
        let output = output_json(&output);
        let web = output["results"]["web"].as_array().unwrap();
        assert!(!web.is_empty(), "direct links are still checked by their own host");
        assert!(!web.iter().any(is_redirect), "{web:?}");
    }
}

#[tokio::test]
async fn searchapi_handler_returns_empty_sections_when_google_has_no_results() {
    let (handler, _captured) = mock_handler(
        StatusCode::OK,
        Vec::new(),
        serde_json::json!({"search_metadata": {"status": "Success", "total_time_taken": 0.3}, "error": NO_RESULTS}),
    )
    .await;

    let output = execute(&handler, r#"{"query":"nothing"}"#).await.unwrap();

    let output = output_json(&output);
    assert_eq!(output["results"], serde_json::json!({"web": [], "news": []}));
    assert_eq!(
        output["metadata"],
        serde_json::json!([{"provider": "searchapi", "query": "nothing", "latency": 0.3}])
    );
}

#[tokio::test]
async fn searchapi_handler_reports_rejected_credentials_without_leaking_them() {
    for status in [StatusCode::UNAUTHORIZED, StatusCode::FORBIDDEN] {
        let (handler, mut captured) = mock_handler(
            status,
            Vec::new(),
            serde_json::json!({"error": "searchapi-secret-key is invalid"}),
        )
        .await;

        let message = execute(&handler, r#"{"query":"rust"}"#).await.unwrap_err();

        assert_eq!(
            captured.recv().await.unwrap().authorization.as_deref(),
            Some("Bearer searchapi-secret-key")
        );
        assert_eq!(
            message,
            format!("execution failed: SearchApi rejected the API key ({status}); check SEARCHAPI_API_KEY")
        );
    }
}

#[tokio::test]
async fn searchapi_handler_surfaces_rate_limits_without_retrying() {
    let (handler, mut captured) = mock_handler(
        StatusCode::TOO_MANY_REQUESTS,
        vec![("retry-after", "7")],
        serde_json::json!({"error": "Rate limit exceeded"}),
    )
    .await;

    let message = execute(&handler, r#"{"query":"rust"}"#).await.unwrap_err();

    assert_eq!(
        message,
        "execution failed: SearchApi rate limited the request (429 Too Many Requests); \
         the gateway does not retry; retry after 7"
    );
    captured.recv().await.expect("one request");
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        captured.try_recv().is_err(),
        "a 429 must not trigger an automatic retry"
    );
}

#[tokio::test]
async fn searchapi_handler_reports_other_failures() {
    let unsupported = serde_json::json!({"error": "Unsupported value `zz` in gl parameter."});
    for (status, body, expected) in [
        (
            StatusCode::BAD_REQUEST,
            unsupported.to_string(),
            "execution failed: SearchApi returned 400 Bad Request: \
             {\"error\":\"Unsupported value `zz` in gl parameter.\"}",
        ),
        (
            StatusCode::OK,
            unsupported.to_string(),
            "execution failed: SearchApi reported an error: Unsupported value `zz` in gl parameter.",
        ),
        (
            StatusCode::OK,
            "not json".to_owned(),
            "execution failed: SearchApi search returned invalid JSON:",
        ),
    ] {
        let (handler, _captured) = mock_handler(status, Vec::new(), body).await;
        let message = execute(&handler, r#"{"query":"rust"}"#).await.unwrap_err();
        assert!(message.starts_with(expected), "{message}");
    }
}
