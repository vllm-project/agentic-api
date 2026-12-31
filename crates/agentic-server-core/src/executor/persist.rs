//! Step 3 of the conversation pipeline — response persistence.
//!
//! Writes the completed response and output items to storage, routing to the
//! appropriate handler based on whether the turn belongs to a conversation.

use crate::executor::background::BackgroundRun;
use crate::executor::error::{ExecutorError, ExecutorResult};
use crate::executor::multi_agent::ValidatedTreeCheckpoint;
use crate::executor::prepare::prepare_request_tools;
use crate::executor::request::{ExecutionContext, RequestContext};
use crate::executor::session::ResponseContinuation;
use crate::executor::telemetry::metrics::Stage;
use crate::storage::models::background::Claim;
use crate::storage::{BackgroundStatus, FinishedTurn, QueuedTurn, ResponseMetadata, StorageError};
use crate::tool::{ToolSearchMetadata, ToolSearchState};
use crate::types::agent_sessions::{SessionTurnIdentity, SubagentTurnOutput};
use crate::types::event::ResponseStatus;
use crate::types::io::InOutItem;
use crate::types::io::OutputItem;
use crate::types::request_response::ResponsePayload;
use std::collections::HashMap;
use tracing::error;

/// What a finished turn stores beside its input items.
pub(crate) enum TurnOutput<'a> {
    /// A generated response: its public output, and its snapshot when the request is stored.
    Response(&'a ResponsePayload),
    /// A session turn uses its agent identity and item history, without creating a Response resource.
    AgentSession(
        &'a ResponsePayload,
        &'a SessionTurnIdentity,
        &'a HashMap<String, String>,
        &'a [SubagentTurnOutput],
    ),
    /// A turn that generated no output, such as an empty session turn.
    Empty,
    /// A standalone compaction's window: stored whatever `store` says, so `previous_response_id` can continue it.
    Compaction,
    /// A background turn's response, finishing the row [`enqueue_background`] stored for its job.
    Background(&'a ResponsePayload, &'a BackgroundRun),
}

/// Decides whether a completed turn reaches the storage handlers.
///
/// A `store: false` request leaves no durable row, including when it reads a
/// stored parent or explicit conversation. Response-scoped session continuations
/// still reach their handler to publish a connection-local checkpoint. Explicit
/// conversations do not publish those checkpoints or append unstored turns.
fn should_persist(ctx: &RequestContext) -> bool {
    ctx.original_request.store || (ctx.continuation.is_some() && ctx.original_request.conversation.is_none())
}

/// Persists one finished turn: the only path from a turn to the storage handlers. A turn that is not stored, or a
/// response that did not complete, is returned unstored; only a write that reached storage is timed as the
/// `persist` stage.
///
/// # Errors
/// For a generated response, [`ExecutorError::Conflict`] and [`ExecutorError::PayloadTooLarge`] as they are and any
/// other failure logged and returned as [`ExecutorError::Persistence`]; for any other turn, the failure as it is.
pub(crate) async fn persist(
    ctx: RequestContext,
    output: TurnOutput<'_>,
    tool_search_metadata: Option<ToolSearchMetadata>,
    exec_ctx: &ExecutionContext,
) -> ExecutorResult<()> {
    if !matches!(output, TurnOutput::Compaction | TurnOutput::AgentSession(..)) && !should_persist(&ctx) {
        return Ok(());
    }
    if let TurnOutput::Response(payload) | TurnOutput::Background(payload, _) | TurnOutput::AgentSession(payload, ..) =
        output
    {
        let status = payload.status.parse::<ResponseStatus>().unwrap_or_default();
        // A cancelled managed session retains completed history and the settled tree for its next turn. A failed one
        // discards its own output but keeps the work it delegated: finished subagent turns and the settled tree.
        let session = matches!(output, TurnOutput::AgentSession(..))
            && (payload.status != "failed" || ctx.multi_agent_tree.is_some());
        if payload.id.is_empty()
            || !(session || matches!(status, ResponseStatus::Completed | ResponseStatus::Incomplete))
        {
            return Ok(());
        }
    }
    let compaction = matches!(output, TurnOutput::Compaction);
    let generated = matches!(
        output,
        TurnOutput::Response(_) | TurnOutput::Background(..) | TurnOutput::AgentSession(..)
    );
    let timer = exec_ctx.metrics.stage(Stage::Persist);
    let persisted = Box::pin(write_turn(ctx, output, tool_search_metadata, exec_ctx)).await;
    match &persisted {
        // Without storage nothing was written, so there is no stage to time.
        Err(ExecutorError::Storage(StorageError::NotConfigured)) => timer.discard(),
        result => timer.finish_result(result),
    }
    match persisted {
        // A compaction still returns its window without storage; only continuing it later needs a store.
        Err(ExecutorError::Storage(StorageError::NotConfigured)) if compaction => Ok(()),
        // A turn that generated nothing reports the failure to its caller as it is, such as a parent that is gone.
        Err(error) if !generated => Err(error),
        // A lost background claim means another writer finished the row: expected, not a storage failure.
        Err(
            error @ (ExecutorError::Conflict(_)
            | ExecutorError::PayloadTooLarge(_)
            | ExecutorError::Storage(StorageError::BackgroundClaimLost { .. })),
        ) => Err(error),
        Err(source) => {
            error!(error = ?source, "failed to persist response");
            Err(ExecutorError::Persistence(Box::new(source)))
        }
        Ok(()) => Ok(()),
    }
}

/// Persists a turn that generated no output, such as an empty session turn, after preparing its tools.
///
/// # Errors
/// As [`persist`], or an error preparing the request's tools.
pub async fn persist_turn(ctx: RequestContext, exec_ctx: &ExecutionContext) -> ExecutorResult<()> {
    if !should_persist(&ctx) {
        return Ok(());
    }
    let (ctx, tool_search_state) = prepare_request_tools(ctx)?;
    let tool_search_metadata = tool_search_state.map(ToolSearchState::into_public_metadata);
    persist(ctx, TurnOutput::Empty, tool_search_metadata, exec_ctx).await
}

#[tracing::instrument(name = "agentic.persist", skip_all, fields(
    agentic.persist.destination = if ctx.original_request.conversation.is_some() { "conversation" } else { "response" }
))]
async fn write_turn(
    mut ctx: RequestContext,
    output: TurnOutput<'_>,
    tool_search_metadata: Option<ToolSearchMetadata>,
    exec_ctx: &ExecutionContext,
) -> ExecutorResult<()> {
    let metadata = prepare_metadata(&mut ctx, tool_search_metadata);
    if let TurnOutput::AgentSession(payload, identity, failures, subagents) = output {
        if ctx.original_request.session_id.as_deref() != Some(identity.session_id.as_str()) {
            return Err(ExecutorError::InvalidRequest(
                "session persistence identity does not match the request".into(),
            ));
        }
        let items = if payload.status == "failed" {
            Vec::new()
        } else {
            turn_items(&mut ctx, &payload.output, None)
        };
        return exec_ctx
            .agent_sessions
            .persist(identity, items, &metadata, failures, subagents)
            .await;
    }
    if let TurnOutput::Background(payload, run) = output {
        return finish_background(ctx, payload, run, &metadata, exec_ctx).await;
    }
    let (output_items, snapshot) = match output {
        TurnOutput::Response(payload) => (payload.output.as_slice(), ctx.original_request.store.then_some(payload)),
        TurnOutput::Empty | TurnOutput::Compaction | TurnOutput::Background(..) | TurnOutput::AgentSession(..) => {
            (&[][..], None)
        }
    };
    // A standalone compaction stores the window it built.
    if !matches!(output, TurnOutput::Compaction) {
        ctx.new_input_items = InOutItem::filter_for_compaction(std::mem::take(&mut ctx.new_input_items));
    }
    if ctx.original_request.conversation.is_some() {
        let items = turn_items(&mut ctx, output_items, None);
        return exec_ctx.conv_handler.persist(&ctx, items, snapshot, &metadata).await;
    }

    // A session turn publishes a connection-local checkpoint; it is durable only when the request is stored.
    let continuation = ctx.continuation.take();
    let durable = continuation.is_none() || ctx.original_request.store;
    let mut items = turn_items(&mut ctx, output_items, continuation.as_ref());
    let checkpoint = continuation
        .as_ref()
        .map(|lease| lease.checkpoint(ctx.response_id.clone(), &metadata, &items, durable))
        .transpose()?;
    let transient_parent = continuation
        .as_ref()
        .filter(|lease| lease.parent.as_ref().is_some_and(|parent| !parent.durable));
    // A stored child of a transient parent stores the parent's full history: there is no stored parent to extend.
    if let Some(lease) = transient_parent
        && durable
    {
        items.splice(0..0, lease.parent_items().cloned().map(InOutItem::Input));
    }
    let history_item_ids = if durable {
        exec_ctx.resp_handler.persist(&ctx, items, snapshot, &metadata).await?
    } else {
        Vec::new()
    };
    if let Some((lease, checkpoint)) = continuation.zip(checkpoint) {
        lease.publish(checkpoint.with_history_item_ids(history_item_ids))?;
    }
    Ok(())
}

/// The turn's own history: its input items, then its public output, less any output an in-turn session
/// compaction already absorbed ([`ResponseContinuation::retains_output`]).
fn turn_items(
    ctx: &mut RequestContext,
    output_items: &[OutputItem],
    continuation: Option<&ResponseContinuation>,
) -> Vec<InOutItem> {
    let mut items = std::mem::take(&mut ctx.new_input_items);
    items.extend(
        output_items
            .iter()
            .enumerate()
            .filter(|(index, item)| continuation.is_none_or(|lease| lease.retains_output(*index, item)))
            .map(|(_, item)| InOutItem::Output(item.clone())),
    );
    items
}

/// Stores a background turn as `queued` before its job runs it: the request's items, as a finished turn would store
/// them, with the history it continues, so `input_items` and continuation see them while it runs. `queued` is the
/// retrievable snapshot until the job finishes the row.
///
/// # Errors
/// As [`persist`] for a generated response, with nothing stored.
pub(crate) async fn enqueue_background(
    ctx: &mut RequestContext,
    queued: &ResponsePayload,
    claim: Claim<'_>,
    exec_ctx: &ExecutionContext,
) -> ExecutorResult<()> {
    // The model request is already built. A conversation turn adds these items to its conversation when it
    // finishes, under the IDs stored now.
    for item in ctx.new_input_items.iter_mut().filter(|item| item.id().is_none()) {
        item.set_id(item.minted_id());
    }
    let ctx = &*ctx;
    let metadata = queued_metadata(ctx);
    let turn = QueuedTurn {
        response_id: &ctx.response_id,
        items: InOutItem::filter_for_compaction(ctx.new_input_items.clone()),
        snapshot: queued,
        metadata: &metadata,
        claim,
    };
    if ctx.original_request.conversation.is_some() {
        exec_ctx.conv_handler.enqueue_background(ctx, turn).await
    } else {
        exec_ctx.resp_handler.enqueue_background(ctx, turn).await
    }
}

/// Finishes the row a background turn was queued in: the items the turn added to its input (such as file-search
/// context), then its public output, appended to the history the row holds. A conversation turn also adds its queued
/// input to the conversation.
async fn finish_background(
    mut ctx: RequestContext,
    payload: &ResponsePayload,
    run: &BackgroundRun,
    metadata: &ResponseMetadata,
    exec_ctx: &ExecutionContext,
) -> ExecutorResult<()> {
    let status = if payload.status == BackgroundStatus::Incomplete.as_str() {
        BackgroundStatus::Incomplete
    } else {
        BackgroundStatus::Completed
    };
    // The queued row already holds the request's own items.
    let queued = run.queued_items().min(ctx.new_input_items.len());
    let queued = InOutItem::filter_for_compaction(ctx.new_input_items.drain(..queued).collect());
    let turn = FinishedTurn {
        status,
        queued,
        items: turn_items(&mut ctx, &payload.output, None),
        snapshot: payload,
        metadata,
    };
    exec_ctx.resp_handler.finish_background(&ctx, run.owner(), turn).await?;
    Ok(())
}

/// What a continuation of a queued background turn needs until the turn finishes: its effective settings. The turn
/// has run no tool search yet, and background mode runs no multi-agent tree.
fn queued_metadata(ctx: &RequestContext) -> ResponseMetadata {
    ResponseMetadata {
        multi_agent_tree: None,
        model: ctx.enriched_request.model.clone(),
        previous_response_id: ctx.original_request.previous_response_id.clone(),
        effective_tools: ctx.enriched_request.tools.clone(),
        tool_search_loaded_tools: None,
        effective_tool_choice: ctx.public_tool_choice().cloned().unwrap_or_default(),
        effective_instructions: ctx.enriched_request.instructions.clone(),
    }
}

/// The metadata this turn stores for its continuation: the effective settings, the tool-search state, and the
/// multi-agent tree, moved out of the request context.
fn prepare_metadata(ctx: &mut RequestContext, tool_search_metadata: Option<ToolSearchMetadata>) -> ResponseMetadata {
    let (effective_tools, tool_search_loaded_tools) = match tool_search_metadata {
        Some(tool_search) => (tool_search.effective_tools, Some(tool_search.loaded_tools)),
        None => (ctx.enriched_request.tools.take(), None),
    };
    ResponseMetadata {
        multi_agent_tree: ctx.multi_agent_tree.take().map(ValidatedTreeCheckpoint::into_snapshot),
        model: std::mem::take(&mut ctx.enriched_request.model),
        previous_response_id: ctx.original_request.previous_response_id.clone(),
        effective_tools,
        tool_search_loaded_tools,
        effective_tool_choice: ctx.take_public_tool_choice().unwrap_or_default(),
        effective_instructions: ctx.enriched_request.instructions.take(),
    }
}

/// Stores a decoded turn for a caller that ran inference itself. A failed turn is
/// returned unstored, as the in-process flow does.
///
/// # Errors
/// [`ExecutorError::InvalidRequest`] for unusable IDs or an unfinished response,
/// [`ExecutorError::Conflict`] for an id already stored, or a storage error.
pub async fn commit(
    mut ctx: RequestContext,
    payload: ResponsePayload,
    exec_ctx: &ExecutionContext,
) -> ExecutorResult<ResponsePayload> {
    if ctx.response_id.is_empty() {
        return Err(ExecutorError::InvalidRequest(
            "context has no reserved response id".to_owned(),
        ));
    }

    let status = payload.status.parse::<ResponseStatus>().unwrap_or_default();
    // Storing an unfinished turn would return an id that can never be continued.
    if status == ResponseStatus::InProgress {
        return Err(ExecutorError::InvalidRequest(format!(
            "upstream response status '{}' is not terminal",
            payload.status
        )));
    }
    if matches!(status, ResponseStatus::Completed | ResponseStatus::Incomplete)
        && ctx.checkpoint.is_none()
        && ctx.continuation.is_none()
        && ctx.original_request.previous_response_id.is_some()
    {
        // A split context omits the checkpoint. Load the parent with its history, so the turn's history starts where
        // rehydration starts it: at the latest compaction a turn produced. Only storage keeps the history items.
        if let Some(mut checkpoint) = exec_ctx.resp_handler.rehydrate(&mut ctx, None).await? {
            checkpoint.history = Vec::new();
            ctx.checkpoint = Some(checkpoint);
        }
    }

    Box::pin(persist(ctx, TurnOutput::Response(&payload), None, exec_ctx)).await?;
    Ok(payload)
}
