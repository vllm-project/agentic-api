use agentic_core::executor::telemetry::{Api, ExecutionSpan, Route};
use agentic_core::executor::{BackgroundError, ConversationHandler, ExecutorError, ResponseHandler};
use agentic_core::tool::WebSearchHandler;
use agentic_core::types::io::MultiAgentConfig;
use http::{HeaderMap, HeaderValue};
use opentelemetry::trace::SpanKind;
use reqwest::Client;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};
use tracing::info_span;

use super::*;
use support::{Search, function_call_response, search_server, setup_pool};
use trace_attributes::assert_allowed;

struct AbortOnDrop(JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn forwarded_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert("authorization", "Bearer private-auth".parse().unwrap());
    headers.insert(
        "traceparent",
        "00-11111111111111111111111111111111-2222222222222222-01"
            .parse()
            .unwrap(),
    );
    headers.insert("tracestate", "stale=caller".parse().unwrap());
    headers
}

fn background_request(previous_response_id: Option<&str>, with_web_search: bool) -> RequestPayload {
    let mut payload: RequestPayload = serde_json::from_value(json!({
        "model": "test-model",
        "input": PROMPT,
        "store": true,
        "background": true,
        "max_output_tokens": 64
    }))
    .unwrap();
    payload.previous_response_id = previous_response_id.map(str::to_owned);
    if with_web_search {
        payload.tools = Some(serde_json::from_value(json!([{"type": "web_search_preview"}])).unwrap());
    }
    payload
}

async fn background_fixture(
    responses: Vec<MockResponse>,
    search: Search,
) -> (Arc<ExecutionContext>, MockServer, AbortOnDrop) {
    let server = MockServer::start_deque(responses).await;
    let (search_url, search_task) = search_server(search).await;
    let pool = setup_pool().await;
    let exec_ctx = Arc::new(
        TestContext::new(server.url().to_owned())
            .handlers(
                ConversationHandler::new(ConversationStore::new(Arc::clone(&pool))),
                ResponseHandler::new(ResponseStore::new(pool)),
            )
            .gateway_executor(Arc::new(WebSearchHandler::with_api_key(
                Arc::new(Client::new()),
                "private-search-key".into(),
                &search_url,
            )))
            .build()
            .await,
    );
    (exec_ctx, server, AbortOnDrop(search_task))
}

async fn wait_until_background_idle(exec_ctx: &ExecutionContext) {
    timeout(Duration::from_secs(10), async {
        while exec_ctx.background_jobs().active() != 0 {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("background jobs must drain within 10s");
}

fn assert_upstream_round_headers(headers: &[HeaderMap], rounds: &[&SpanData], spans: &[SpanData], trace_id: TraceId) {
    assert_eq!(headers.len(), rounds.len());
    for (index, header_map) in headers.iter().enumerate() {
        let round = rounds
            .iter()
            .find(|span| attribute(span, "agentic.inference.round") == Some(&Value::I64(i64::try_from(index).unwrap())))
            .unwrap();
        let client = spans
            .iter()
            .find(|span| span.name == "http.client.request" && span.parent_span_id == round.span_context.span_id())
            .unwrap();
        assert_eq!(client.span_kind, SpanKind::Client);
        assert_eq!(header_map["authorization"], "Bearer private-auth");
        assert!(header_map.get("tracestate").is_none_or(HeaderValue::is_empty));
        assert_eq!(
            header_map["traceparent"],
            format!("00-{trace_id}-{}-01", client.span_context.span_id())
        );
    }
}

#[tokio::test]
async fn background_http_run_parents_rehydrate_rounds_tools_and_persist_under_execute() {
    let (exec_ctx, server, _search_guard) = background_fixture(
        vec![
            function_call_response(
                "fc_bg_search",
                "call_bg_search",
                "web_search",
                r#"{"query":"private search query"}"#,
            ),
            text_response("first background answer"),
        ],
        Search::Answers,
    )
    .await;

    let traces = Traces::new();
    let Either::Left(queued) = timeout(
        Duration::from_secs(10),
        Box::pin(
            traces.run(
                ExecuteRequest::new(background_request(None, true), Arc::clone(&exec_ctx))
                    .with_upstream_headers(forwarded_headers())
                    .run_http(),
            ),
        ),
    )
    .await
    .unwrap()
    .unwrap() else {
        panic!("background run_http returns a queued payload");
    };
    assert_eq!(queued.status, "queued");
    wait_until_background_idle(&exec_ctx).await;

    let spans = traces
        .finished_by_name(&[
            "agentic.execute",
            "agentic.rehydrate",
            "agentic.inference_round",
            "agentic.tool.execute",
            "agentic.persist",
            "http.client.request",
        ])
        .await;
    assert_allowed(
        &spans,
        &[
            "private search query",
            "private search result",
            "private-auth",
            "private-search-key",
            "stale=caller",
        ],
    );

    let execute = spans.iter().find(|span| span.name == "agentic.execute").unwrap();
    assert_eq!(execute.parent_span_id, traces.root_span_id());
    assert_execute_attributes(execute, false, "completed", "delivered");
    assert_eq!(execute.status, Status::Unset);

    let rehydrate = spans.iter().find(|span| span.name == "agentic.rehydrate").unwrap();
    let tool = spans.iter().find(|span| span.name == "agentic.tool.execute").unwrap();
    let persist = spans.iter().find(|span| span.name == "agentic.persist").unwrap();
    let rounds: Vec<_> = spans
        .iter()
        .filter(|span| span.name == "agentic.inference_round")
        .collect();
    assert_eq!(rounds.len(), 2);
    assert_eq!(
        attribute(rehydrate, "agentic.rehydrate.source"),
        Some(&Value::from("none"))
    );
    assert_eq!(attribute(tool, "agentic.tool.type"), Some(&Value::from("web_search")));
    assert_eq!(
        attribute(persist, "agentic.persist.destination"),
        Some(&Value::from("response"))
    );
    for stage in [rehydrate, tool, persist].into_iter().chain(rounds.iter().copied()) {
        assert_eq!(
            stage.parent_span_id,
            execute.span_context.span_id(),
            "{} must descend from agentic.execute",
            stage.name
        );
    }

    let headers = server.request_headers().await;
    assert_upstream_round_headers(&headers, &rounds, &spans, traces.trace_id);
}

#[tokio::test]
async fn background_direct_run_with_supplied_span_parents_rehydrate_under_execute() {
    let fixture = TestFixture::new_with_responses(vec![
        text_response("seed answer"),
        text_response("continued background answer"),
    ])
    .await;
    let Either::Left(seed) = ExecuteRequest::new(request(false), Arc::clone(&fixture.exec_ctx))
        .run()
        .await
        .unwrap()
    else {
        panic!("blocking seed returns a payload");
    };

    let traces = Traces::new();
    let execution = traces
        .root
        .in_scope(|| ExecutionSpan::start(Api::Responses, Route::Executor, false, &fixture.exec_ctx.metrics));
    let queued = timeout(
        Duration::from_secs(10),
        ExecuteRequest::new(background_request(Some(&seed.id), false), Arc::clone(&fixture.exec_ctx))
            .with_execution_span(execution)
            .with_upstream_headers(forwarded_headers())
            .run_background()
            .instrument(info_span!(parent: None, "unrelated.consumer")),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(queued.status, "queued");
    wait_until_background_idle(&fixture.exec_ctx).await;

    let spans = traces
        .finished_by_name(&[
            "agentic.execute",
            "agentic.rehydrate",
            "agentic.inference_round",
            "agentic.persist",
            "http.client.request",
        ])
        .await;
    assert_allowed(&spans, &["private-auth", "stale=caller"]);
    let execute = spans.iter().find(|span| span.name == "agentic.execute").unwrap();
    assert_eq!(execute.parent_span_id, traces.root_span_id());
    assert_execute_attributes(execute, false, "completed", "delivered");

    let rehydrate = spans.iter().find(|span| span.name == "agentic.rehydrate").unwrap();
    let round = spans
        .iter()
        .find(|span| span.name == "agentic.inference_round")
        .unwrap();
    assert_eq!(
        attribute(rehydrate, "agentic.rehydrate.source"),
        Some(&Value::from("previous_response"))
    );
    for stage_name in ["agentic.rehydrate", "agentic.inference_round", "agentic.persist"] {
        let stage = spans.iter().find(|span| span.name == stage_name).unwrap();
        assert_eq!(stage.parent_span_id, execute.span_context.span_id());
    }
    let headers = fixture.server.request_headers().await;
    assert_upstream_round_headers(&headers[1..], &[round], &spans, traces.trace_id);
}

#[tokio::test]
async fn background_cancel_mid_tool_closes_execute_as_cancelled_with_rehydrate_and_tool_children() {
    let search_started = Arc::new(Notify::new());
    let (exec_ctx, _server, _search_guard) = background_fixture(
        vec![function_call_response(
            "fc_bg_hang",
            "call_bg_hang",
            "web_search",
            r#"{"query":"private search query"}"#,
        )],
        Search::Hangs(Arc::clone(&search_started)),
    )
    .await;

    let traces = Traces::new();
    let queued = timeout(
        Duration::from_secs(10),
        Box::pin(
            traces.run(
                ExecuteRequest::new(background_request(None, true), Arc::clone(&exec_ctx))
                    .with_upstream_headers(forwarded_headers())
                    .run_background(),
            ),
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(queued.status, "queued");

    timeout(Duration::from_secs(10), search_started.notified())
        .await
        .unwrap();
    let cancelled = timeout(
        Duration::from_secs(10),
        exec_ctx
            .background_jobs()
            .cancel(agentic_core::types::DEFAULT_TENANT_ID, &queued.id),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(cancelled.status, "cancelled");
    wait_until_background_idle(&exec_ctx).await;

    let spans = traces
        .finished_by_name(&["agentic.execute", "agentic.rehydrate", "agentic.tool.execute"])
        .await;
    assert_allowed(
        &spans,
        &[
            "private search query",
            "private-auth",
            "private-search-key",
            "stale=caller",
        ],
    );
    let execute = spans.iter().find(|span| span.name == "agentic.execute").unwrap();
    assert_eq!(execute.parent_span_id, traces.root_span_id());
    assert_execute_attributes(execute, false, "cancelled", "not_started");
    assert_eq!(attribute(execute, "error.type"), None);
    assert_eq!(execute.status, Status::Unset);
    for stage_name in ["agentic.rehydrate", "agentic.tool.execute"] {
        let stage = spans.iter().find(|span| span.name == stage_name).unwrap();
        assert_eq!(stage.parent_span_id, execute.span_context.span_id());
    }
}

#[tokio::test]
async fn background_rejection_after_rehydrate_parents_rehydrate_under_failed_execute_span() {
    let fixture = TestFixture::new_with_responses(vec![text_response("prior multi-agent answer")]).await;
    let mut seed = request(false);
    seed.multi_agent = Some(MultiAgentConfig {
        enabled: true,
        max_concurrent_subagents: Some(1),
    });
    let Either::Left(prior) = ExecuteRequest::new(seed, Arc::clone(&fixture.exec_ctx))
        .run()
        .await
        .unwrap()
    else {
        panic!("blocking seed returns a payload");
    };

    let traces = Traces::new();
    let err = Box::pin(
        traces.run(ExecuteRequest::new(background_request(Some(&prior.id), false), fixture.exec_ctx).run_http()),
    )
    .await
    .err()
    .expect("inherited multi-agent continuation must fail background validation");
    assert!(matches!(err, ExecutorError::Background(BackgroundError::MultiAgent)));

    let spans = traces.finished_by_name(&["agentic.execute", "agentic.rehydrate"]).await;
    assert_allowed(&spans, &[]);
    let execute = spans.iter().find(|span| span.name == "agentic.execute").unwrap();
    assert_eq!(execute.parent_span_id, traces.root_span_id());
    assert_execute_attributes(execute, false, "failed", "not_started");
    assert_eq!(attribute(execute, "error.type"), Some(&Value::from("invalid_request")));
    assert!(matches!(execute.status, Status::Error { .. }));

    let rehydrate = spans.iter().find(|span| span.name == "agentic.rehydrate").unwrap();
    assert_eq!(
        attribute(rehydrate, "agentic.rehydrate.source"),
        Some(&Value::from("previous_response"))
    );
    assert_eq!(rehydrate.parent_span_id, execute.span_context.span_id());
}
