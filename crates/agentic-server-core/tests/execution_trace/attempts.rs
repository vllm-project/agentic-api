//! Capture local dispatch events separately from the bounded OpenTelemetry export.

use std::collections::HashSet;
use std::fmt::Debug;
use std::sync::{Arc, Mutex};

use opentelemetry::trace::{SpanId, TraceContextExt as _, TraceId};
use opentelemetry_sdk::trace::SpanData;
use tracing::field::{Field, Visit};
use tracing::{Event, Span, Subscriber};
use tracing_opentelemetry::OpenTelemetrySpanExt as _;
use tracing_subscriber::{Layer, layer::Context};
use uuid::Uuid;

use super::{Either, TestFixture, Traces, request, run, text_response};

pub(super) struct Capture;

#[derive(Clone, Copy, Default)]
struct Ids {
    operation: Option<Uuid>,
    attempt: Option<Uuid>,
}

static DISPATCHES: Mutex<Vec<(TraceId, SpanId, Ids)>> = Mutex::new(Vec::new());

impl Visit for Ids {
    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        let id = match field.name() {
            "operation_id" => &mut self.operation,
            "attempt_id" => &mut self.attempt,
            _ => return,
        };
        *id = Some(format!("{value:?}").parse().unwrap());
    }
}

impl<S: Subscriber> Layer<S> for Capture {
    fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
        if event.metadata().name() == "agentic.inference.dispatch" {
            let mut ids = Ids::default();
            event.record(&mut ids);
            let context = Span::current().context();
            let span = context.span();
            let parent = span.span_context();
            DISPATCHES
                .lock()
                .unwrap()
                .push((parent.trace_id(), parent.span_id(), ids));
        }
    }
}

/// Each model call in these fixtures runs once, even when many SSE frames are read.
pub(super) fn assert_dispatches(spans: &[SpanData], expected: usize) {
    let mut operations = HashSet::new();
    let mut attempts = HashSet::new();
    let traces: HashSet<_> = spans.iter().map(|span| span.span_context.trace_id()).collect();
    let dispatches: Vec<_> = DISPATCHES
        .lock()
        .unwrap()
        .iter()
        .filter(|(trace, _, _)| traces.contains(trace))
        .copied()
        .collect();
    assert_eq!(dispatches.len(), expected);
    for stage in spans
        .iter()
        .filter(|span| matches!(span.name.as_ref(), "agentic.inference_round" | "agentic.compaction"))
    {
        let mut calls = dispatches
            .iter()
            .filter(|(_, parent, _)| *parent == stage.span_context.span_id());
        let (_, _, ids) = calls.next().expect("missing inference dispatch");
        assert!(calls.next().is_none(), "duplicate dispatch in {}", stage.name);
        let operation = ids.operation.expect("missing operation_id");
        let attempt = ids.attempt.expect("missing attempt_id");
        assert_eq!(operation.get_version_num(), 7);
        assert_eq!(attempt.get_version_num(), 7);
        assert!(operations.insert(operation));
        assert!(attempts.insert(attempt));
    }
    assert_eq!(operations.len(), expected);
    assert_eq!(attempts.len(), expected);
    assert!(operations.is_disjoint(&attempts));
}

#[tokio::test]
async fn concurrent_first_rounds_have_distinct_identities() {
    let fixture = TestFixture::new_with_responses(vec![text_response("one"), text_response("two")]).await;
    let (first, second) = (Traces::new(), Traces::new());
    let (a, b) = tokio::join!(
        run(&first, Arc::clone(&fixture.exec_ctx), request(false)),
        run(&second, fixture.exec_ctx, request(false)),
    );
    assert!(matches!(a.unwrap(), Either::Left(_)));
    assert!(matches!(b.unwrap(), Either::Left(_)));
    let mut spans = first.finished_by_name(&["agentic.execute"]).await;
    spans.extend(second.finished_by_name(&["agentic.execute"]).await);
    assert_dispatches(&spans, 2);
}

#[tokio::test]
async fn dropping_an_unpolled_stream_does_not_dispatch() {
    let traces = Traces::new();
    let fixture = TestFixture::new_with_responses(Vec::new()).await;
    let Either::Right(stream) = run(&traces, fixture.exec_ctx, request(true)).await.unwrap() else {
        panic!("expected stream");
    };
    drop(stream);
    let spans = traces.finished_by_name(&["agentic.execute"]).await;
    assert_dispatches(&spans, 0);
    assert!(fixture.server.request_bodies().await.is_empty());
}
