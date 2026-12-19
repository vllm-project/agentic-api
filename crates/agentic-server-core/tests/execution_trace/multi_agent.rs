use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};

use agentic_core::executor::telemetry::{Api, ExecutionSpan, Route};
use agentic_core::executor::{BoxStream, ConversationHandler, ResponseHandler, RunningResponse};
use agentic_core::tool::WebSearchHandler;
use agentic_core::types::io::MultiAgentConfig;
use agentic_core::types::request_response::{ContextManagement, ResponsePayload};
use axum::response::IntoResponse;
use axum::{Json, Router, routing::post};
use http::{HeaderMap, HeaderValue};
use opentelemetry::trace::SpanKind;
use reqwest::Client;
use serde_json::Value as JsonValue;
use tokio::net::TcpListener;
use tokio::sync::{Mutex, Notify};
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tracing::info_span;

use super::*;

struct AbortOnDrop(JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct MultiAgentUpstream {
    url: String,
    headers: Arc<Mutex<Vec<HeaderMap>>>,
    _task: AbortOnDrop,
}

#[derive(Default)]
struct MockPhase {
    spawned_alpha: AtomicBool,
    root_waiting: AtomicBool,
    wait_started: Notify,
    alpha_searched: AtomicBool,
    compacted_final_answer: AtomicBool,
}

impl MultiAgentUpstream {
    async fn start() -> Self {
        let headers = Arc::new(Mutex::new(Vec::new()));
        let recorded_headers = Arc::clone(&headers);
        let phase = Arc::new(MockPhase::default());
        let app = Router::new().route(
            "/v1/responses",
            post(move |incoming: HeaderMap, Json(body): Json<JsonValue>| {
                let recorded_headers = Arc::clone(&recorded_headers);
                let phase = Arc::clone(&phase);
                async move {
                    recorded_headers.lock().await.push(incoming);
                    let payload = response_payload(&body, &phase).await;
                    if body["stream"] == true {
                        ([("content-type", "text/event-stream")], upstream_sse(&payload)).into_response()
                    } else {
                        Json(payload).into_response()
                    }
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });
        Self {
            url,
            headers,
            _task: AbortOnDrop(task),
        }
    }

    async fn request_headers(&self) -> Vec<HeaderMap> {
        self.headers.lock().await.clone()
    }
}

fn function_call(id: &str, call_id: &str, name: &str, arguments: &JsonValue) -> JsonValue {
    json!({
        "type": "function_call",
        "id": id,
        "call_id": call_id,
        "name": name,
        "arguments": arguments.to_string(),
        "status": "completed"
    })
}

fn assistant_message(id: &str, text: &str) -> JsonValue {
    json!({
        "type": "message",
        "id": id,
        "role": "assistant",
        "status": "completed",
        "content": [{"type": "output_text", "text": text, "annotations": []}]
    })
}

async fn response_payload(body: &JsonValue, phase: &MockPhase) -> JsonValue {
    let input = body["input"].as_array().unwrap();
    let last_text = input.last().and_then(|item| item["content"].as_str()).unwrap_or("");
    let is_compaction = last_text.starts_with("You are performing a CONTEXT CHECKPOINT COMPACTION");
    let is_alpha = last_text.contains("You are `/root/alpha`");
    let has_final_answer = input.iter().any(|item| {
        item["content"]
            .as_str()
            .is_some_and(|text| text.contains("Message Type: FINAL_ANSWER"))
    });
    let output = if is_compaction {
        if has_final_answer {
            phase.compacted_final_answer.store(true, Ordering::SeqCst);
        }
        vec![assistant_message("msg_compact", "private summary")]
    } else if is_alpha {
        if phase.alpha_searched.swap(true, Ordering::SeqCst) {
            let notified = phase.wait_started.notified();
            if !phase.root_waiting.load(Ordering::SeqCst) {
                notified.await;
            }
            vec![assistant_message("msg_alpha_done", "alpha assessment")]
        } else {
            vec![function_call(
                "fc_alpha_search",
                "search_alpha",
                "web_search",
                &json!({"query": "private search query"}),
            )]
        }
    } else if has_final_answer || phase.compacted_final_answer.load(Ordering::SeqCst) {
        vec![assistant_message("msg_root_done", "combined answer")]
    } else if phase.spawned_alpha.swap(true, Ordering::SeqCst) {
        phase.root_waiting.store(true, Ordering::SeqCst);
        phase.wait_started.notify_waiters();
        vec![function_call(
            "fc_wait_alpha",
            "wait_alpha",
            "wait_agent",
            &json!({"timeout_ms": 10_000}),
        )]
    } else {
        vec![function_call(
            "fc_spawn_alpha",
            "spawn_alpha",
            "spawn_agent",
            &json!({"task_name": "alpha", "message": "assess alpha", "fork_turns": "none"}),
        )]
    };
    json!({
        "id": "resp_upstream",
        "object": "response",
        "created_at": 0,
        "model": "test-model",
        "status": "completed",
        "output": output,
        "usage": {"input_tokens": 2, "output_tokens": 1, "total_tokens": 3},
        "incomplete_details": null,
        "error": null,
        "previous_response_id": null,
        "conversation_id": null,
        "instructions": null
    })
}

fn upstream_sse(payload: &JsonValue) -> String {
    let mut events = vec![json!({
        "type": "response.created",
        "response": {"id": "resp_upstream", "status": "in_progress", "output": []}
    })];
    for (index, item) in payload["output"].as_array().unwrap().iter().enumerate() {
        let mut added = item.clone();
        added["status"] = json!("in_progress");
        if item["type"] == "function_call" {
            added["arguments"] = json!("");
        } else {
            added["content"] = json!([]);
        }
        events.push(json!({"type": "response.output_item.added", "output_index": index, "item": added}));
        if item["type"] == "function_call" {
            events.push(json!({
                "type": "response.function_call_arguments.delta",
                "output_index": index,
                "item_id": item["id"],
                "delta": item["arguments"]
            }));
            events.push(json!({
                "type": "response.function_call_arguments.done",
                "output_index": index,
                "item_id": item["id"],
                "name": item["name"],
                "arguments": item["arguments"]
            }));
        } else {
            events.push(json!({
                "type": "response.output_text.delta",
                "output_index": index,
                "item_id": item["id"],
                "content_index": 0,
                "delta": item["content"][0]["text"]
            }));
        }
        events.push(json!({"type": "response.output_item.done", "output_index": index, "item": item}));
    }
    events.push(json!({"type": "response.completed", "response": payload}));
    let mut body = String::new();
    for (sequence, event) in events.iter_mut().enumerate() {
        event["sequence_number"] = json!(sequence);
        write!(body, "data: {event}\n\n").unwrap();
    }
    body.push_str("data: [DONE]\n\n");
    body
}

async fn multi_agent_exec_ctx(upstream_url: &str, search_url: &str) -> Arc<ExecutionContext> {
    let pool = support::setup_pool().await;
    let ctx = TestContext::new(upstream_url.to_owned())
        .handlers(
            ConversationHandler::new(ConversationStore::new(Arc::clone(&pool))),
            ResponseHandler::new(ResponseStore::new(pool)),
        )
        .gateway_executor(Arc::new(WebSearchHandler::with_api_key(
            Arc::new(Client::new()),
            "private-search-key".into(),
            search_url,
        )))
        .build()
        .await;
    Arc::new(ctx)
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

async fn run_multi_agent(
    traces: &Traces,
    exec_ctx: Arc<ExecutionContext>,
    payload: RequestPayload,
) -> Either<ResponsePayload, BoxStream> {
    Box::pin(
        traces.run(
            ExecuteRequest::new(payload, exec_ctx)
                .with_upstream_headers(forwarded_headers())
                .run(),
        ),
    )
    .await
    .unwrap()
}

fn multi_agent_request(stream: bool, compact: bool) -> RequestPayload {
    let mut payload = request(stream);
    payload.tools = Some(serde_json::from_value(json!([{"type": "web_search_preview"}])).unwrap());
    payload.multi_agent = Some(MultiAgentConfig {
        enabled: true,
        max_concurrent_subagents: Some(1),
    });
    if compact {
        payload.context_management = Some(vec![ContextManagement {
            type_: "compaction".into(),
            compact_threshold: Some(1),
        }]);
    }
    payload
}

fn assert_replaced_upstream_headers(traces: &Traces, clients: &[&SpanData], headers: &[HeaderMap]) {
    let expected_traceparents: HashSet<_> = clients
        .iter()
        .map(|client| format!("00-{}-{}-01", traces.trace_id, client.span_context.span_id()))
        .collect();
    assert_eq!(
        headers.len(),
        clients.len(),
        "every upstream request must have a client span in the trace"
    );
    for header_map in headers {
        assert_eq!(header_map["authorization"], "Bearer private-auth");
        assert!(
            header_map.get("tracestate").is_none_or(HeaderValue::is_empty),
            "stale outbound tracestate must be cleared"
        );
    }
    let observed_traceparents: HashSet<_> = headers
        .iter()
        .map(|header_map| header_map["traceparent"].to_str().unwrap().to_owned())
        .collect();
    assert_eq!(observed_traceparents, expected_traceparents);
}

fn assert_multi_agent_trace_tree(traces: &Traces, spans: &[SpanData], headers: &[HeaderMap], expect_compact: bool) {
    trace_attributes::assert_allowed(
        spans,
        &[
            "private search query",
            "private search result",
            "private summary",
            "private-auth",
            "private-search-key",
            "stale=caller",
        ],
    );
    let execute = spans.iter().find(|span| span.name == "agentic.execute").unwrap();
    assert_eq!(execute.parent_span_id, traces.root_span_id());
    assert_eq!(execute.status, Status::Unset);

    let rehydrate = spans.iter().find(|span| span.name == "agentic.rehydrate").unwrap();
    let persist = spans.iter().find(|span| span.name == "agentic.persist").unwrap();
    assert_eq!(
        attribute(rehydrate, "agentic.rehydrate.source"),
        Some(&Value::from("none"))
    );
    assert_eq!(
        attribute(persist, "agentic.persist.destination"),
        Some(&Value::from("response"))
    );

    let rounds: Vec<_> = spans
        .iter()
        .filter(|span| span.name == "agentic.inference_round")
        .collect();
    let tools: Vec<_> = spans
        .iter()
        .filter(|span| span.name == "agentic.tool.execute")
        .collect();
    let compactions: Vec<_> = spans.iter().filter(|span| span.name == "agentic.compaction").collect();
    let clients: Vec<_> = spans.iter().filter(|span| span.name == "http.client.request").collect();

    assert_eq!(rounds.len(), 5, "expected 3 root + 2 subagent rounds");
    let mut round_indices: Vec<_> = rounds
        .iter()
        .map(|round| match attribute(round, "agentic.inference.round") {
            Some(Value::I64(index)) => *index,
            other => panic!("expected integer agentic.inference.round, got {other:?}"),
        })
        .collect();
    round_indices.sort_unstable();
    assert_eq!(
        round_indices,
        [0, 0, 1, 1, 2],
        "expected root [0, 1, 2] and subagent [0, 1]"
    );
    assert_eq!(tools.len(), 1, "subagent web_search must run inside the trace");
    assert_eq!(
        attribute(tools[0], "agentic.tool.type"),
        Some(&Value::from("web_search"))
    );
    if expect_compact {
        assert_eq!(
            compactions.len(),
            5,
            "expected 3 root + 2 subagent automatic compactions"
        );
        for compaction in &compactions {
            assert_eq!(
                attribute(compaction, "agentic.compaction.operation"),
                Some(&Value::from("summarize"))
            );
            assert_eq!(
                attribute(compaction, "agentic.compaction.trigger"),
                Some(&Value::from("context_management"))
            );
        }
    } else {
        assert!(compactions.is_empty(), "unexpected compaction span");
    }

    for span in [rehydrate, persist]
        .into_iter()
        .chain(rounds.iter().copied())
        .chain(tools.iter().copied())
        .chain(compactions.iter().copied())
    {
        assert_eq!(
            span.parent_span_id,
            execute.span_context.span_id(),
            "{} must descend from agentic.execute",
            span.name
        );
    }

    let valid_client_parents: HashSet<_> = rounds
        .iter()
        .chain(compactions.iter())
        .map(|span| span.span_context.span_id())
        .collect();
    for client in &clients {
        assert_eq!(client.span_kind, SpanKind::Client);
        assert_eq!(attribute(client, "http.response.status_code"), Some(&Value::I64(200)));
        assert!(
            valid_client_parents.contains(&client.parent_span_id),
            "http.client.request must descend from an inference_round or compaction span"
        );
    }

    assert_replaced_upstream_headers(traces, &clients, headers);
}

const FULL_COMPACT_SPAN_NAMES: &[&str] = &[
    "agentic.execute",
    "agentic.rehydrate",
    "agentic.persist",
    "agentic.inference_round",
    "agentic.tool.execute",
    "agentic.compaction",
    "http.client.request",
];

#[tokio::test]
async fn multi_agent_blocking_propagates_execute_span_to_rounds_tools_compaction_and_upstream() {
    let traces = Traces::new();
    let upstream = MultiAgentUpstream::start().await;
    let (search_url, search_task) = support::search_server(support::Search::Answers).await;
    let _search_guard = AbortOnDrop(search_task);
    let exec_ctx = multi_agent_exec_ctx(&upstream.url, &search_url).await;

    let result = timeout(
        Duration::from_secs(10),
        run_multi_agent(&traces, exec_ctx, multi_agent_request(false, true)),
    )
    .await
    .unwrap();

    let Either::Left(payload) = result else {
        panic!("blocking multi-agent request returns a payload");
    };
    assert_eq!(payload.status, "completed");

    let spans = traces.finished_by_name(FULL_COMPACT_SPAN_NAMES).await;
    let execute = spans.iter().find(|span| span.name == "agentic.execute").unwrap();
    assert_execute_attributes(execute, false, "completed", "delivered");
    let headers = upstream.request_headers().await;
    assert_multi_agent_trace_tree(&traces, &spans, &headers, true);
}

#[tokio::test]
async fn multi_agent_stream_keeps_execute_parent_when_polled_under_unrelated_span() {
    let traces = Traces::new();
    let upstream = MultiAgentUpstream::start().await;
    let (search_url, search_task) = support::search_server(support::Search::Answers).await;
    let _search_guard = AbortOnDrop(search_task);
    let exec_ctx = multi_agent_exec_ctx(&upstream.url, &search_url).await;

    let Either::Right(stream) = run_multi_agent(&traces, exec_ctx, multi_agent_request(true, true)).await else {
        panic!("streaming multi-agent request returns a stream");
    };

    let frames = timeout(
        Duration::from_secs(10),
        tokio::spawn(
            stream
                .collect::<Vec<_>>()
                .instrument(info_span!(parent: None, "unrelated.consumer")),
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(frames.iter().any(|frame| frame.contains("response.completed")));
    assert_eq!(frames.last().map(String::as_str), Some("data: [DONE]\n\n"));

    let spans = traces.finished_by_name(FULL_COMPACT_SPAN_NAMES).await;
    let execute = spans.iter().find(|span| span.name == "agentic.execute").unwrap();
    assert_execute_attributes(execute, true, "completed", "delivered");
    let headers = upstream.request_headers().await;
    assert_multi_agent_trace_tree(&traces, &spans, &headers, true);
}

#[tokio::test]
async fn multi_agent_stream_drop_aborts_subagent_and_closes_execute_span_as_cancelled() {
    let traces = Traces::new();
    let upstream = MultiAgentUpstream::start().await;
    let search_started = Arc::new(Notify::new());
    let (search_url, search_task) = support::search_server(support::Search::Hangs(Arc::clone(&search_started))).await;
    let _search_guard = AbortOnDrop(search_task);
    let exec_ctx = multi_agent_exec_ctx(&upstream.url, &search_url).await;

    let Either::Right(mut stream) = run_multi_agent(&traces, exec_ctx, multi_agent_request(true, false)).await else {
        panic!("streaming multi-agent request returns a stream");
    };

    timeout(Duration::from_secs(10), async {
        loop {
            tokio::select! {
                () = search_started.notified() => break,
                frame = stream.next() => {
                    assert!(frame.is_some(), "stream ended before subagent entered web_search");
                }
            }
        }
    })
    .await
    .unwrap();
    drop(stream);

    let spans = traces
        .finished_by_name(&["agentic.execute", "agentic.rehydrate", "agentic.tool.execute"])
        .await;
    let span = spans.iter().find(|span| span.name == "agentic.execute").unwrap();
    assert_execute_attributes(span, true, "cancelled", "disconnected");
    assert_eq!(attribute(span, "error.type"), None);
    assert_eq!(span.status, Status::Unset);
    for child in spans
        .iter()
        .filter(|child| child.name != "agentic.execute" && child.name != "http.client.request")
    {
        assert_eq!(
            child.parent_span_id,
            span.span_context.span_id(),
            "{} must descend from agentic.execute",
            child.name
        );
    }
}

#[tokio::test]
async fn multi_agent_retained_propagates_rehydrate_and_stages_when_prepared_outside_parent_span() {
    let traces = Traces::new();
    let upstream = MultiAgentUpstream::start().await;
    let (search_url, search_task) = support::search_server(support::Search::Answers).await;
    let _search_guard = AbortOnDrop(search_task);
    let exec_ctx = multi_agent_exec_ctx(&upstream.url, &search_url).await;

    // Mirror WS /v1/responses: open ExecutionSpan on admission, then prepare and
    // run retained execution on a multiplexer worker task outside that parent span.
    let execution = traces
        .root
        .in_scope(|| ExecutionSpan::start(Api::Responses, Route::Executor, true, &exec_ctx.metrics));
    let RunningResponse {
        control,
        mut events,
        mut owner,
        sink,
        ..
    } = ExecuteRequest::new(multi_agent_request(true, true), exec_ctx)
        .with_execution_span(execution)
        .with_upstream_headers(forwarded_headers())
        .run_retained()
        .instrument(info_span!(parent: None, "unrelated.consumer"))
        .await
        .unwrap();
    drop(sink);

    let frames = timeout(
        Duration::from_secs(10),
        tokio::spawn(
            async move {
                let mut frames = Vec::new();
                while let Some(frame) = events.next().await {
                    let completed = frame.contains("response.completed");
                    frames.push(frame);
                    if completed {
                        break;
                    }
                }
                frames
            }
            .instrument(info_span!(parent: None, "unrelated.consumer")),
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(frames.iter().any(|frame| frame.contains("response.completed")));
    timeout(Duration::from_secs(10), owner.join()).await.unwrap().unwrap();
    drop(control);
    drop(owner);

    let spans = traces.finished_by_name(FULL_COMPACT_SPAN_NAMES).await;
    let execute = spans.iter().find(|span| span.name == "agentic.execute").unwrap();
    assert_execute_attributes(execute, true, "completed", "delivered");
    let headers = upstream.request_headers().await;
    assert_multi_agent_trace_tree(&traces, &spans, &headers, true);
}

#[tokio::test]
async fn multi_agent_retained_cancel_and_join_closes_execute_span_as_cancelled() {
    let traces = Traces::new();
    let upstream = MultiAgentUpstream::start().await;
    let search_started = Arc::new(Notify::new());
    let (search_url, search_task) = support::search_server(support::Search::Hangs(Arc::clone(&search_started))).await;
    let _search_guard = AbortOnDrop(search_task);
    let exec_ctx = multi_agent_exec_ctx(&upstream.url, &search_url).await;

    let RunningResponse {
        control,
        mut events,
        mut owner,
        sink,
        ..
    } = Box::pin(
        traces.run(
            ExecuteRequest::new(multi_agent_request(true, false), exec_ctx)
                .with_upstream_headers(forwarded_headers())
                .run_retained(),
        ),
    )
    .await
    .unwrap();
    drop(sink);

    timeout(Duration::from_secs(10), async {
        loop {
            tokio::select! {
                () = search_started.notified() => break,
                frame = events.next() => {
                    assert!(frame.is_some(), "retained events ended before subagent entered web_search");
                }
            }
        }
    })
    .await
    .unwrap();
    owner.cancel();
    assert!(timeout(Duration::from_secs(10), owner.join()).await.unwrap().is_err());
    drop(control);
    drop(events);
    drop(owner);

    let spans = traces
        .finished_by_name(&["agentic.execute", "agentic.rehydrate", "agentic.tool.execute"])
        .await;
    let span = spans.iter().find(|span| span.name == "agentic.execute").unwrap();
    assert_execute_attributes(span, true, "cancelled", "disconnected");
    assert_eq!(attribute(span, "error.type"), None);
    assert_eq!(span.status, Status::Unset);
    for child in spans
        .iter()
        .filter(|child| child.name != "agentic.execute" && child.name != "http.client.request")
    {
        assert_eq!(
            child.parent_span_id,
            span.span_context.span_id(),
            "{} must descend from agentic.execute",
            child.name
        );
    }
}

#[tokio::test]
async fn multi_agent_input_item_compaction_trigger_records_input_item_under_execute_span() {
    let seed_traces = Traces::new();
    let upstream = MultiAgentUpstream::start().await;
    let (search_url, search_task) = support::search_server(support::Search::Answers).await;
    let _search_guard = AbortOnDrop(search_task);
    let exec_ctx = multi_agent_exec_ctx(&upstream.url, &search_url).await;

    let Either::Left(prior) = timeout(
        Duration::from_secs(10),
        run_multi_agent(&seed_traces, Arc::clone(&exec_ctx), multi_agent_request(false, false)),
    )
    .await
    .unwrap() else {
        panic!("blocking multi-agent seed returns a payload");
    };
    assert_eq!(upstream.request_headers().await.len(), 5);

    let traces = Traces::new();
    let mut followup = multi_agent_request(false, false);
    followup.previous_response_id = Some(prior.id);
    followup.input = serde_json::from_value(json!([
        {"role": "user", "content": "private follow-up"},
        {"type": "compaction_trigger"}
    ]))
    .unwrap();

    let Either::Left(compacted) = timeout(Duration::from_secs(10), run_multi_agent(&traces, exec_ctx, followup))
        .await
        .unwrap()
    else {
        panic!("blocking compaction_trigger request returns a payload");
    };
    assert_eq!(compacted.status, "completed");

    let spans = traces
        .finished_by_name(&[
            "agentic.execute",
            "agentic.rehydrate",
            "agentic.compaction",
            "agentic.persist",
            "http.client.request",
        ])
        .await;
    trace_attributes::assert_allowed(
        &spans,
        &[
            "private follow-up",
            "private summary",
            "private-auth",
            "private-search-key",
            "stale=caller",
        ],
    );

    let execute = spans.iter().find(|span| span.name == "agentic.execute").unwrap();
    assert_eq!(execute.parent_span_id, traces.root_span_id());
    assert_execute_attributes(execute, false, "completed", "delivered");

    let rehydrate = spans.iter().find(|span| span.name == "agentic.rehydrate").unwrap();
    let compaction = spans.iter().find(|span| span.name == "agentic.compaction").unwrap();
    let persist = spans.iter().find(|span| span.name == "agentic.persist").unwrap();
    let clients: Vec<_> = spans.iter().filter(|span| span.name == "http.client.request").collect();

    assert_eq!(
        attribute(rehydrate, "agentic.rehydrate.source"),
        Some(&Value::from("previous_response"))
    );
    assert_eq!(
        attribute(compaction, "agentic.compaction.operation"),
        Some(&Value::from("summarize"))
    );
    assert_eq!(
        attribute(compaction, "agentic.compaction.trigger"),
        Some(&Value::from("input_item"))
    );
    assert_eq!(
        attribute(persist, "agentic.persist.destination"),
        Some(&Value::from("response"))
    );
    for stage in [rehydrate, compaction, persist] {
        assert_eq!(stage.parent_span_id, execute.span_context.span_id());
    }

    assert_eq!(clients.len(), 1);
    assert_eq!(clients[0].parent_span_id, compaction.span_context.span_id());
    let all_headers = upstream.request_headers().await;
    assert_eq!(all_headers.len(), 6);
    assert_replaced_upstream_headers(&traces, &clients, &all_headers[5..]);
}
