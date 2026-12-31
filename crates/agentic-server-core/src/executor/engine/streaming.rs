//! Stream-owned execution lifecycle, terminal validation, and failure delivery.

mod producer;

use super::run_until_gateway_tools_complete;
use crate::events::SSEEventType;
use crate::executor::error::{ExecutorError, ExecutorResult};
use crate::executor::gateway_accumulator::{
    GatewayStreamAccumulator, STREAM_EVENT_BUFFER, StreamEvent, executor_error_frame, synthetic_event,
    synthetic_event_at, terminal_response_frame,
};
use crate::executor::inference::UpstreamHeaders;
use crate::executor::inference::{BoxStream, DONE_MARKER};
use crate::executor::item_lifecycle::item_status_frame;
use crate::executor::multi_agent::RunControlReceiver;
use crate::executor::persist::{TurnOutput, persist};
use crate::executor::pipeline::AgentPipeline;
use crate::executor::relay::{RelayLimits, StreamRelay};
use crate::executor::request::{ExecutionContext, RequestContext};
use crate::executor::telemetry::metrics::ExecutionClock;
use crate::executor::telemetry::{ExecutionSpan, InstrumentedStream};
use crate::tool::{ToolError, ToolSearchMetadata, ToolSearchState};
use crate::types::io::OutputItem;
use crate::types::io::output::McpListTools;
use crate::types::request_response::ResponsePayload;
use crate::types::tools::ResponsesTool;
use crate::utils::common::serialize_to_value;
use crate::utils::common::utcnow_str;
use async_stream::stream;
use futures::StreamExt;
use producer::ProducerEvent;
use std::sync::Arc;
use tokio::sync::mpsc;
use tracing::Instrument as _;

/// Client event bounds and whether HTTP status must wait for stream startup.
pub(super) struct StreamOptions {
    pub max_event_bytes: usize,
    pub defer_http_status: bool,
}

/// `options.max_event_bytes` is the effective limit for one serialized client
/// event on the transport that will deliver this stream. The terminal
/// `response.completed` frame is validated against it before the response is
/// persisted or a session checkpoint is published, so a frame the transport
/// cannot deliver never leaves a stored response behind.
///
/// `execution` is the request's `agentic.execute` span guard. It is moved
/// into the stream so the span stays open, and is entered on every poll,
/// until the terminal frame has been yielded or the stream is dropped. The
/// stream owns and polls orchestration, so its stages run inside that span.
///
/// The loop below is the client relay: every semantic event is handed to the
/// transport here, so this is where the first-event and first-text timings
/// are taken. The pipeline takes the first-upstream-data timing.
/// Dropping the stream drops orchestration. For a multi-agent response that
/// includes its `RunOwner`, which aborts round tasks without joining them.
pub(super) async fn run_stream(
    ctx: RequestContext,
    tool_search_state: Option<ToolSearchState>,
    exec_ctx: Arc<ExecutionContext>,
    auth: Option<UpstreamHeaders>,
    options: StreamOptions,
    mut execution: ExecutionSpan,
    control: Option<RunControlReceiver>,
) -> ExecutorResult<BoxStream> {
    let span = execution.span().clone();
    let clock = execution.clock().clone();
    let relay_clock = clock.clone();
    let mut frames = Box::pin(stream! {
        let failure_context = ResponseShell::from(&ctx);
        let (event_tx, event_rx) = mpsc::channel(STREAM_EVENT_BUFFER);
        let exec_ctx_for_run = Arc::clone(&exec_ctx);
        let relay = StreamRelay::client(event_tx, RelayLimits::with_event_bytes(options.max_event_bytes));
        let mut agent = AgentPipeline::new(ctx, tool_search_state, relay, auth.map(Arc::new));
        agent.control = control;
        agent.set_execution_clock(clock.clone());
        let run = async move {
            let result = Box::pin(run_until_gateway_tools_complete(&mut agent, exec_ctx_for_run.as_ref())).await;
            let (ctx, stream_accumulator) = agent.into_parts();
            (result.map(|(payload, metadata)| (payload, ctx, metadata)), stream_accumulator)
        };
        let events = producer::drive(run, event_rx);
        futures::pin_mut!(events);

        let mut next_sequence_number = 0;
        while let Some(event) = events.next().await {
            match event {
                ProducerEvent::Event(event) => {
                    if let Some(content) = consume_stream_event(event, &mut next_sequence_number, &clock) {
                        yield Ok(content);
                    }
                }
                ProducerEvent::Finished(result) => {
                    match result {
                        Err(e) => {
                            // A caught producer panic; no payload is forwarded.
                            execution.failed(&e);
                            yield Ok(GatewayStreamAccumulator::executor_error_chunk_at(&e, next_sequence_number));
                            execution.delivered();
                            yield Ok(DONE_MARKER.to_string());
                        }
                        Ok((Err(e), mut stream_accumulator)) => {
                            execution.failed(&e);
                            if options.defer_http_status
                                && next_sequence_number == 0
                                && matches!(
                                    e,
                                    ExecutorError::LLMRequest { .. }
                                        | ExecutorError::LLMTransport { .. }
                                        | ExecutorError::DirectInference { .. }
                                        | ExecutorError::Tool(
                                            ToolError::ToolChoiceNotFound { .. } | ToolError::McpApproval(_)
                                        )
                                )
                            {
                                execution.not_delivered();
                                yield Err(e);
                                return;
                            }
                            yield Ok(failed_stream_chunk(&e, &failure_context, &mut stream_accumulator, next_sequence_number));
                            execution.delivered();
                            yield Ok(DONE_MARKER.to_string());
                        }
                        Ok((Ok((payload, ctx, tool_search_metadata)), stream_accumulator)) => {
                            let terminal = Box::pin(completed_stream_chunk(
                                payload,
                                ctx,
                                tool_search_metadata,
                                &stream_accumulator,
                                &exec_ctx,
                                next_sequence_number,
                                &mut execution,
                            ))
                            .await;
                            execution.delivered();
                            yield Ok(terminal);
                            yield Ok(DONE_MARKER.to_string());
                        }
                    }
                    break;
                }
            }
        }
    });
    // Poll through transport startup before the HTTP handler commits status 200.
    // The same producer and bounded relay continue after this one buffered frame.
    let first = if options.defer_http_status {
        frames.next().instrument(span.clone()).await.transpose()?
    } else {
        None
    };
    let frames = futures::stream::iter(first).chain(
        frames.map(|frame| frame.unwrap_or_else(|error| GatewayStreamAccumulator::executor_error_chunk_at(&error, 0))),
    );
    Ok(Box::pin(InstrumentedStream::delivering(
        Box::pin(frames),
        span,
        relay_clock,
    )))
}

fn failed_stream_chunk(
    error: &ExecutorError,
    context: &ResponseShell,
    accumulator: &mut GatewayStreamAccumulator,
    next_sequence_number: u64,
) -> String {
    if let ExecutorError::McpListToolsFailed(listing) = error {
        return mcp_list_tools_failed_chunk(listing, error, context, accumulator)
            .unwrap_or_else(|error| GatewayStreamAccumulator::executor_error_chunk_at(&error, next_sequence_number));
    }
    if error.is_invalid_upstream_tool_search() {
        accumulator
            .terminal_response_chunk(&context.failed_payload(error))
            .unwrap_or_else(|error| GatewayStreamAccumulator::executor_error_chunk_at(&error, next_sequence_number))
    } else {
        GatewayStreamAccumulator::executor_error_chunk_at(error, next_sequence_number)
    }
}

/// The Responses API streams a failed MCP tool listing as the response start,
/// the listing's added, in-progress and failed events, an `error` event, and
/// `response.failed` whose output holds the empty listing.
fn mcp_list_tools_failed_chunk(
    listing: &McpListTools,
    error: &ExecutorError,
    context: &ResponseShell,
    accumulator: &mut GatewayStreamAccumulator,
) -> Result<String, ExecutorError> {
    let item = OutputItem::McpListTools(listing.clone());
    let mut started = context.failed_payload(error);
    "in_progress".clone_into(&mut started.status);
    started.error = None;
    let started = serialize_to_value(&started).map_err(ExecutorError::JsonError)?;
    let mut failed = context.failed_payload(error);
    failed.output = vec![item.clone()];
    let frames = vec![
        synthetic_event(
            SSEEventType::ResponseCreated,
            [("response".to_owned(), started.clone())],
        )?,
        synthetic_event(SSEEventType::ResponseInProgress, [("response".to_owned(), started)])?,
        synthetic_event_at(
            SSEEventType::OutputItemAdded,
            0,
            [(
                "item".to_owned(),
                serialize_to_value(&item).map_err(ExecutorError::JsonError)?,
            )],
        )?,
        item_status_frame(SSEEventType::McpListToolsInProgress, 0, &listing.id)?,
        item_status_frame(SSEEventType::McpListToolsFailed, 0, &listing.id)?,
        executor_error_frame(error),
        terminal_response_frame(&failed)?,
    ];
    accumulator.frames_chunk(frames)
}

/// The terminal frame for an execution that produced a response: the
/// `response.completed` event, or an error frame when it cannot be
/// serialized or persisted.
///
/// Codex may close its WebSocket as soon as it receives `response.completed`,
/// so the response is persisted before that event is exposed and a custom
/// call/output continuation cannot be cancelled by the client disconnect.
async fn completed_stream_chunk(
    payload: ResponsePayload,
    ctx: RequestContext,
    tool_search_metadata: Option<ToolSearchMetadata>,
    stream_accumulator: &GatewayStreamAccumulator,
    exec_ctx: &ExecutionContext,
    next_sequence_number: u64,
    execution: &mut ExecutionSpan,
) -> String {
    let mut terminal_accumulator = stream_accumulator.clone();
    let chunk = match terminal_accumulator.terminal_response_chunk(&payload) {
        Ok(chunk) => chunk,
        Err(e) => {
            execution.failed(&e);
            return GatewayStreamAccumulator::executor_error_chunk_at(&e, next_sequence_number);
        }
    };
    let status = payload.status.clone();
    match Box::pin(persist(
        ctx,
        TurnOutput::Response(&payload),
        tool_search_metadata,
        exec_ctx,
    ))
    .await
    {
        Ok(()) => {
            execution.completed_with_status(&status);
            chunk
        }
        Err(e) => {
            execution.failed(&e);
            GatewayStreamAccumulator::executor_error_chunk_at(&e, next_sequence_number)
        }
    }
}

/// A response with this request's identity, echoed settings, and public tool declarations and no output, built
/// before the request context moves into the run: a stream failure, or a background response before its terminal
/// result.
pub(super) struct ResponseShell(ResponsePayload);

impl From<&RequestContext> for ResponseShell {
    fn from(ctx: &RequestContext) -> Self {
        let mut payload = ctx.response_shell(ctx.enriched_request.model.clone(), "failed");
        payload.instructions.clone_from(&ctx.original_request.instructions);
        payload.tools = public_declarations(ctx.original_request.tools.clone());
        Self(payload)
    }
}

/// The declarations stripped of credentials and discovery details, as every lifecycle frame echoes them.
fn public_declarations(tools: Option<Vec<ResponsesTool>>) -> Option<Vec<ResponsesTool>> {
    tools.map(|mut tools| {
        for tool in &mut tools {
            tool.sanitize_for_persistence();
        }
        tools
    })
}

impl ResponseShell {
    /// The response as it starts before its first inference round. It echoes what the start events of the round would:
    /// the resolved tools and the public selector, also when the request inherits them.
    pub(super) fn started(agent: &AgentPipeline) -> ResponsePayload {
        let mut payload = Self::from(&agent.request).payload("in_progress");
        payload.tools = public_declarations(agent.response_tools());
        payload.tool_choice = agent.request.public_tool_choice().cloned();
        payload
    }

    pub(super) fn failed_payload(&self, error: &ExecutorError) -> ResponsePayload {
        let mut payload = self.payload("failed");
        payload.error = Some(error.failed_response_error());
        payload
    }

    /// The response with `status`, no output, and no error, created now.
    pub(super) fn payload(&self, status: &str) -> ResponsePayload {
        let mut payload = self.0.clone();
        status.clone_into(&mut payload.status);
        payload.created_at = utcnow_str();
        payload
    }
}

/// Hand one relayed event to the transport.
pub(super) fn consume_stream_event(
    event: StreamEvent,
    next_sequence_number: &mut u64,
    clock: &ExecutionClock,
) -> Option<String> {
    match event {
        StreamEvent::Frame(frame) => {
            clock.client_event(frame.text);
            *next_sequence_number = frame.sequence_number.saturating_add(1);
            Some(frame.content)
        }
        StreamEvent::Flush(reply) => {
            // Flush markers do not advance the public sequence or emit a frame.
            let _ = reply.send(());
            None
        }
    }
}
