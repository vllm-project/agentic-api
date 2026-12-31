//! Response-owned tree driver. Only this task mutates canonical agent state.
//! Round tasks work from owned snapshots and return through the scoped task owner.

mod actions;
mod compaction;
mod context;
mod control;
mod delivery;
mod guidance;
mod history;
mod rounds;
use crate::executor::modes::agent_sessions::multi_agent::SessionAgentRun;
pub(super) use context::prepare_without_inference;
use context::{RestoredAgents, fork_history, mail_input, prepare_agent, restore_agents};

use indexmap::IndexMap;
use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap, HashSet},
    num::NonZeroUsize,
    time::Duration,
};
use tokio::sync::mpsc;
use tokio::time::{MissedTickBehavior, interval};

use super::agent_turn::{AgentExecutionState, RoundResult};
use crate::executor::{
    error::{ExecutorError, ExecutorResult},
    gateway::emit_response_start_events,
    multi_agent::{
        AgentPhase, AgentRegistry, AgentState, CheckpointLimits, ClientCallError, CompactionResult, PendingClientCalls,
        RegistryError, RunControlReceiver, RunOwner, ValidatedTreeCheckpoint,
        collaboration::{TranscriptSealer, attribution},
    },
    pipeline::AgentPipeline,
    relay::{AgentFrame, AgentRoundId},
    request::ExecutionContext,
    response_budget::ExecutorResponseBudget,
    telemetry::{
        Api,
        metrics::{ExecutionClock, RoundCounter},
    },
};
use crate::tool::ToolSearchState;
use crate::types::{
    agent::{AgentIdentity, AgentTurnKey},
    agent_commands::AgentListingStatus,
    agent_tree::{StoredAgent, StoredTreeSnapshot},
    io::{InOutItem, InputItem, MultiAgentConfig, OutputItem},
    request_response::{RequestPayload, ResponsePayload},
};
use crate::utils::common::utcnow_str;

// Deployment retention/work ceilings, independent of the public active-turn limit.
const MAX_AGENTS: NonZeroUsize = NonZeroUsize::new(1024).unwrap();
const MAX_MAIL: NonZeroUsize = NonZeroUsize::new(1024).unwrap();
const MAX_CALLS: NonZeroUsize = NonZeroUsize::new(4096).unwrap();
const MAX_ROUNDS: NonZeroUsize = NonZeroUsize::new(128).unwrap();
const MAX_RUN_ROUNDS: usize = 1024;
const DEFAULT_COMPACT_THRESHOLD: u64 = 100_000;

struct AgentContext {
    discovery: Vec<OutputItem>,
    discovery_dirty: bool,
    generation: u64,
    compacted_generation: Option<u64>,
    compacting: bool,
    /// Outputs accepted while this agent's inference round runs. Completing the round replaces the
    /// history with the round's own input, so these are applied again after it.
    inputs_during_round: Vec<InputItem>,
    stored: StoredAgent,
    execution: AgentExecutionState,
    request: RequestPayload,
    tool_search: Option<ToolSearchState>,
}

impl AgentContext {
    /// Adopts a completed round's context: its own input becomes the history, followed by outputs
    /// accepted while it ran.
    fn finish_round(
        &mut self,
        execution: AgentExecutionState,
        request: RequestPayload,
        tool_search: Option<ToolSearchState>,
    ) {
        self.execution = execution;
        self.stored.history = request.input.input_items().map(Cow::into_owned).collect();
        self.stored.history.append(&mut self.inputs_during_round);
        self.generation += 1;
        self.request = request;
        self.tool_search = tool_search;
        self.discovery_dirty = false;
        if let Some(state) = self.tool_search.clone() {
            self.stored.loaded_tools = state.into_public_metadata().loaded_tools;
        }
        self.stored.rounds += 1;
    }
}

struct CompletedRound {
    source: AgentRoundId,
    new_input_items: Vec<InOutItem>,
    tool_failures: HashMap<String, String>,
    result: RoundResult,
    execution: AgentExecutionState,
    request: RequestPayload,
    tool_search: Option<ToolSearchState>,
}

enum CompletedWork {
    Round(Box<CompletedRound>),
    Compaction(CompactionResult),
}

pub(super) struct MultiAgentRun {
    session: Option<SessionAgentRun>,
    control: Option<RunControlReceiver>,
    config: MultiAgentConfig,
    limit: usize,
    registry: AgentRegistry,
    contexts: IndexMap<AgentIdentity, AgentContext>,
    pending: PendingClientCalls,
    tasks: RunOwner<CompletedWork>,
    interrupted: HashSet<AgentTurnKey>,
    budget: ExecutorResponseBudget,
    sealer: TranscriptSealer,
    payload: ResponsePayload,
    rounds: usize,
    /// Every agent's upstream rounds, recorded once for the execution.
    round_counter: RoundCounter,
    /// The execution's timing state, shared with each round's pipeline.
    clock: Option<ExecutionClock>,
    max_retained_bytes: usize,
    frame_sender: mpsc::Sender<AgentFrame>,
    frames: mpsc::Receiver<AgentFrame>,
    completed_items: BTreeMap<usize, OutputItem>,
}

impl MultiAgentRun {
    pub(super) async fn new(pipeline: &mut AgentPipeline, exec: &ExecutionContext) -> ExecutorResult<Self> {
        let request = &pipeline.request;
        let config = request
            .enriched_request
            .multi_agent
            .clone()
            .ok_or_else(|| invalid("missing multi-agent configuration"))?;
        let limit = usize::try_from(config.max_concurrent_subagents.unwrap_or(3))
            .map_err(|_| invalid("invalid max_concurrent_subagents"))?;
        let budget = ExecutorResponseBudget::with_limit(exec.responses_config.max_retained_bytes);
        let mut restored = restore_agents(&mut pipeline.request, exec, &budget)?;
        if restored.continuing_tree {
            restored.continue_input(&pipeline.request.response_id, &pipeline.request.new_input_items)?;
        }
        if pipeline.request.original_request.session_id.is_some() {
            // Admission already stored this continuation input. Only new hosted answers are persisted below.
            pipeline.request.new_input_items.clear();
        }
        let RestoredAgents {
            registry,
            pending,
            agents,
            ..
        } = restored;
        if registry.active_subagents() > limit {
            return Err(invalid(
                "max_concurrent_subagents is below the stored active-agent count",
            ));
        }
        let mut contexts = IndexMap::new();
        for stored in agents {
            let context = prepare_agent(stored, &mut pipeline.request, exec, &budget).await?;
            contexts.insert(context.stored.identity.clone(), context);
        }
        let session = if let Some(identity) = pipeline.relay().session_identity().cloned() {
            Some(
                SessionAgentRun::new(
                    identity,
                    exec.agent_sessions.clone(),
                    contexts.values().map(|context| {
                        (
                            AgentTurnKey {
                                agent: context.stored.identity.clone(),
                                turn: context.stored.turn,
                            },
                            context.stored.session_subagent_id.clone(),
                        )
                    }),
                )
                .await?,
            )
        } else {
            None
        };
        let request = &pipeline.request;
        let mut payload = request.response_shell(request.enriched_request.model.clone(), "completed");
        payload.instructions.clone_from(&request.original_request.instructions);
        payload.tools.clone_from(&request.enriched_request.tools);
        payload.tool_choice.clone_from(&request.enriched_request.tool_choice);
        // One bounded event in flight, plus one size-limited awaited frame per
        // active worker. Client backpressure reaches upstream readers.
        let (frame_sender, frames) = mpsc::channel(1);
        let mut run = Self {
            session,
            control: pipeline.control.take(),
            frame_sender,
            frames,
            completed_items: BTreeMap::new(),
            config,
            limit,
            registry,
            contexts,
            pending,
            tasks: RunOwner::new(limit),
            interrupted: HashSet::new(),
            budget,
            sealer: TranscriptSealer::new()?,
            payload,
            rounds: 0,
            round_counter: exec.metrics.rounds(Api::Responses),
            clock: pipeline.execution_clock().cloned(),
            max_retained_bytes: exec.responses_config.max_retained_bytes,
        };
        // Late async outputs from this request, or parked by an earlier one at the subagent limit.
        run.resume_unread_agents();
        Ok(run)
    }

    pub(super) async fn run(
        mut self,
        pipeline: &mut AgentPipeline,
        exec: &ExecutionContext,
    ) -> ExecutorResult<ResponsePayload> {
        // A retained (WebSocket) owner cancels through the pipeline token, and the
        // tasks are still cancelled and joined below. A dropped HTTP stream drops
        // this future instead, and `RunOwner`'s drop aborts the tasks unjoined.
        // A session keeps the work it completed, so `drive` observes its cancellation between steps.
        let cancellation = pipeline.cancellation_token();
        let session = self.session.is_some();
        let result = tokio::select! {
            result = tokio::time::timeout(Duration::from_secs(3600), self.drive(pipeline, exec)) => {
                result.unwrap_or_else(|_| Err(ExecutorError::StreamError("multi-agent response exceeded its one-hour runtime limit".into())))
            }
            () = cancellation.cancelled(), if !session => {
                Err(ExecutorError::StreamError("multi-agent response cancelled".into()))
            },
        };
        // Explicitly join on both successful and failed execution; no late task
        // can modify state or emit after the terminal decision.
        let tasks = std::mem::replace(&mut self.tasks, RunOwner::new(0));
        let completions = tasks.cancel_and_join().await;
        if self.payload.status == "cancelled" {
            self.cancel_session(pipeline).await?;
        } else if result.is_ok() && !completions.is_empty() {
            return Err(invalid("multi-agent driver finished with live round work"));
        }
        if let Err(error) = &result {
            tracing::warn!(response_id = %self.payload.id,
                error_code = error.error_code(), "multi-agent response execution failed");
        }
        result?;
        let mut agents = Vec::with_capacity(self.contexts.len());
        for (_, mut context) in std::mem::take(&mut self.contexts) {
            self.registry
                .checkpoint_agent(&mut context.stored)
                .map_err(registry_error)?;
            agents.push(context.stored);
        }
        let tree = ValidatedTreeCheckpoint::from_stored(
            StoredTreeSnapshot {
                version: 1,
                config: self.config.clone(),
                agents,
                client_calls: self.pending.checkpoint(),
            },
            &CheckpointLimits::for_response(self.max_retained_bytes),
        )?;
        pipeline.request.multi_agent_tree = Some(tree);
        if let Some(mut session) = self.session.take() {
            pipeline.subagent_turns = session.checkpoint(&mut self.completed_items, &pipeline.tool_failures)?;
        }
        self.payload.output = self.completed_items.into_values().collect();
        self.payload.standard_fields.completed_at = (self.payload.status == "completed").then(utcnow_str);
        Ok(self.payload)
    }

    async fn drive(&mut self, pipeline: &mut AgentPipeline, exec: &ExecutionContext) -> ExecutorResult<()> {
        let cancellation = pipeline.cancellation_token();
        let mut input_poll = interval(Duration::from_millis(200));
        input_poll.set_missed_tick_behavior(MissedTickBehavior::Skip);
        emit_response_start_events(&self.payload, pipeline.relay_mut()).await?;
        let discovery = self
            .contexts
            .iter_mut()
            .flat_map(|(identity, context)| {
                std::mem::take(&mut context.discovery)
                    .into_iter()
                    .map(|mut item| {
                        item.set_agent(attribution(identity));
                        item
                    })
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>();
        for item in discovery {
            self.publish(item, pipeline).await?;
        }
        loop {
            while let Some(completion) = self.tasks.try_join_next() {
                self.complete(completion, pipeline).await?;
            }
            self.wake_waiters(pipeline).await?;
            if let Some(session) = &mut self.session {
                session
                    .synchronize(&self.registry, &mut self.completed_items, &pipeline.tool_failures)
                    .await?;
                if cancellation.is_cancelled() {
                    self.payload.status = "cancelled".into();
                    return Ok(());
                }
            }
            self.schedule(exec, pipeline)?;
            if self.tasks.is_empty() {
                let waiting = self
                    .contexts
                    .values()
                    .filter_map(|context| context.stored.wait.as_ref())
                    .map(|wait| wait.deadline_ms)
                    .min();
                // A live socket does not keep an otherwise quiescent response open.
                // Pending synchronous client outputs are persisted for explicit continuation.
                if self.pending.awaiting_outputs().next().is_some() || waiting.is_none() {
                    let waiters = self
                        .contexts
                        .iter()
                        .filter_map(|(identity, context)| {
                            context.stored.wait.as_ref().map(|_| AgentTurnKey {
                                agent: identity.clone(),
                                turn: self.registry.get(identity).expect("stored agent is registered").turn,
                            })
                        })
                        .collect::<Vec<_>>();
                    for turn in waiters {
                        self.finish_wait(&turn, "Agents are waiting for client tool outputs.", false, pipeline)
                            .await?;
                        // Responses parents still await child mail. Sessions children must resume after
                        // the root's tool result even when the root ends without sending more mail.
                        if self.session.is_some() && !turn.agent.is_root() {
                            self.registry
                                .set_phase(&turn, AgentPhase::Runnable)
                                .map_err(registry_error)?;
                        }
                    }
                    if let Some(control) = &mut self.control {
                        control.finish();
                    }
                    break;
                }
            }
            // Quiescent executions use final persistence; ongoing work publishes finished children now.
            self.publish_finished_session_turns(pipeline).await?;
            let deadline = self
                .contexts
                .values()
                .filter_map(|context| context.stored.wait.as_ref())
                .map(|wait| wait.deadline_ms)
                .min();
            tokio::select! {
                Some(frame) = self.frames.recv() => self.deliver_frame(frame, pipeline).await?,
                command = control::receive(&mut self.control), if self.control.is_some() => {
                    let command = command.ok_or_else(|| invalid("multi-agent run control disconnected"))?;
                    command.apply(|input| self.accept_live_outputs(input));
                }
                completion = self.tasks.join_next(), if !self.tasks.is_empty() => {
                    if let Some(completion) = completion { self.complete(completion, pipeline).await?; }
                }
                () = wait_until(deadline), if deadline.is_some() => {}
                _ = input_poll.tick(),
                    if self.session.is_some() && self.pending.awaiting_outputs().next().is_some() => {
                    self.accept_session_input(pipeline).await?;
                }
                () = cancellation.cancelled(), if self.session.is_some() => {}
            }
        }
        Ok(())
    }
}

fn listing_status(state: AgentState, final_answer: Option<&str>) -> AgentListingStatus {
    match state {
        AgentState::Active(_) => AgentListingStatus::Running,
        AgentState::Idle => AgentListingStatus::Completed(final_answer.map(str::to_owned)),
        AgentState::Interrupted => AgentListingStatus::Interrupted,
        AgentState::Failed => AgentListingStatus::Failed,
    }
}
fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}
async fn wait_until(deadline: Option<i64>) {
    match deadline {
        Some(deadline) => {
            tokio::time::sleep(Duration::from_millis(
                u64::try_from(deadline.saturating_sub(now_ms())).unwrap_or(0),
            ))
            .await;
        }
        None => std::future::pending::<()>().await,
    }
}
fn invalid(message: &str) -> ExecutorError {
    ExecutorError::InvalidRequest(message.into())
}
fn registry_error(error: RegistryError) -> ExecutorError {
    match error {
        RegistryError::Budget(error) => *error,
        other => invalid(&other.to_string()),
    }
}
fn call_error(error: ClientCallError) -> ExecutorError {
    match error {
        ClientCallError::Budget(error) => *error,
        other => invalid(&other.to_string()),
    }
}

#[cfg(test)]
#[path = "multi_agent_tests.rs"]
pub(super) mod tests;
