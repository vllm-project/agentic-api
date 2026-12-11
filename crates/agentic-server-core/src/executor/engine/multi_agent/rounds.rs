use super::super::{
    accumulate_usage,
    agent_turn::{AgentTurn, RoundDecision, RoundResult},
};
use crate::executor::{
    error::{ExecutorError, ExecutorResult},
    multi_agent::{
        AgentPhase, AgentState, AgentTaskCompletion, AgentTaskOutcome, CompactionCommit, CompactionPlan,
        CompactionResult, collaboration::attribution,
    },
    pipeline::AgentPipeline,
    relay::{AgentFrameSink, AgentRoundId, RelayLimits, StreamRelay},
    request::{ExecutionContext, RequestContext},
};
use crate::tool::ToolSearchHandler;
use crate::types::serving_policy::ServingLifecycleEvent;
use crate::types::{
    agent::{AgentCompletion, AgentTurnKey},
    client_calls::{ClientCallId, ClientCallKind, ClientCallOwner, ClientCallRegistration},
    io::output::MessagePhase,
    io::{MultiAgentAction, OutputItem, OutputMessageContent, ResponsesInput},
    request_response::IncompleteDetails,
    tools::ToolSearchStatus,
};
use std::borrow::Cow;

use super::{
    CompletedRound, CompletedWork, MAX_RUN_ROUNDS, MultiAgentRun, call_error, invalid, mail_input, now_ms,
    registry_error,
};

impl MultiAgentRun {
    pub(super) fn schedule(&mut self, exec: &ExecutionContext, pipeline: &AgentPipeline) -> ExecutorResult<()> {
        let runnable = self
            .registry
            .agents()
            .filter(|agent| agent.state == AgentState::Active(AgentPhase::Runnable))
            .map(|agent| AgentTurnKey {
                agent: agent.identity.clone(),
                turn: agent.turn,
            })
            .collect::<Vec<_>>();
        for turn in runnable {
            if self.contexts[&turn.agent].stored.wait.is_some() || self.contexts[&turn.agent].compacting {
                continue;
            }
            if self
                .pending
                .awaiting_outputs()
                .any(|call| call.owner.agent_turn.agent == turn.agent)
            {
                self.registry
                    .set_phase(&turn, AgentPhase::WaitingForClientOutputs)
                    .map_err(registry_error)?;
                continue;
            }
            if self.rounds >= MAX_RUN_ROUNDS {
                self.payload.status = "incomplete".into();
                self.payload.incomplete_details = Some(IncompleteDetails {
                    reason: Some("multi-agent inference-round budget exhausted".into()),
                });
                self.settle_turn(&turn, &AgentCompletion::Interrupted)
                    .map_err(registry_error)?;
                continue;
            }
            let mail = self.registry.take_mailbox(&turn).map_err(registry_error)?;
            let context = self
                .contexts
                .get_mut(&turn.agent)
                .expect("registry and contexts have identical membership");
            for message in mail {
                context.generation += 1;
                context.stored.history.push(mail_input(&turn.agent, &message));
            }
            if context.compacted_generation != Some(context.generation)
                && let Some(plan) = CompactionPlan::prepare(
                    &turn.agent,
                    context.generation,
                    &context.stored.history,
                    &context.request,
                )?
            {
                context.compacting = true;
                let exec = exec.clone();
                let auth = pipeline.upstream_headers().cloned();
                self.tasks
                    .spawn_turn(turn.clone(), async move {
                        plan.execute(&exec, auth).await.map(CompletedWork::Compaction)
                    })
                    .map_err(|error| invalid(&error.to_string()))?;
                self.registry
                    .set_phase(&turn, AgentPhase::Inferring)
                    .map_err(registry_error)?;
                continue;
            }
            self.spawn_round(&turn, exec, pipeline)?;
        }
        Ok(())
    }

    pub(super) fn spawn_round(
        &mut self,
        turn: &AgentTurnKey,
        exec: &ExecutionContext,
        pipeline: &AgentPipeline,
    ) -> ExecutorResult<()> {
        if let Some(context) = self.contexts.get_mut(&turn.agent) {
            // This round reads the whole history, so earlier accepted outputs need no reapplying.
            context.inputs_during_round.clear();
        }
        let context = &self.contexts[&turn.agent];
        let mut request = context.request.clone();
        request.input = ResponsesInput::from(context.stored.history.clone());
        let refresh_tools = context.discovery_dirty;
        let tool_search = if refresh_tools {
            // Live client discovery adds public outputs to only the owner's history.
            // Reuse HTTP restoration's preparation before exposing the next inference.
            if let Some(state) = &context.tool_search {
                request.tools = state.public_effective_tools().map(<[_]>::to_vec);
            }
            ToolSearchHandler::prepare_request(&mut request, &context.stored.loaded_tools, false)?
        } else {
            context.tool_search.clone()
        };
        let mut ctx = RequestContext::fresh(request.clone(), request, self.payload.id.clone());
        ctx.serving_lifecycle.clone_from(&context.stored.serving_lifecycle);
        if let Some(state) = &mut ctx.serving_lifecycle {
            state.parent_waiting = context
                .stored
                .parent
                .as_ref()
                .and_then(|parent| self.registry.get(parent))
                .is_some_and(|parent| parent.state == AgentState::Active(AgentPhase::WaitingForMailbox));
        }
        // Round tasks present through the response owner's relay, never the client queue.
        let streaming = pipeline.is_streaming();
        let relay = if streaming {
            let sink = AgentFrameSink {
                agent: turn.agent.clone(),
                round: self.rounds,
                sender: self.frame_sender.clone(),
            };
            StreamRelay::agent(
                sink,
                RelayLimits::with_event_bytes(exec.responses_config.max_stream_event_bytes),
            )
        } else {
            StreamRelay::detached()
        };
        let mut agent = AgentPipeline::new(ctx, tool_search, relay, pipeline.upstream_headers().cloned());
        if let Some(clock) = &self.clock {
            agent.set_execution_clock(clock.clone());
        }
        agent.set_agent_guidance(self.round_guidance(turn));
        agent.set_retention_owner(&turn.agent);
        let mut execution = context.execution.clone();
        let source = AgentRoundId {
            agent: turn.agent.clone(),
            round: self.rounds,
        };
        let exec = exec.clone();
        let budget = self.budget.clone();
        self.tasks
            .spawn_turn(turn.clone(), async move {
                if refresh_tools {
                    execution.refresh_tools(&mut agent, &exec, &budget).await?;
                }
                let mut turn = AgentTurn::resume(&mut agent, &exec, execution);
                let result = turn.run_round(0, &budget).await?;
                let execution = turn.execution_state();
                let tool_search = agent.tool_search_state().cloned();
                let (ctx, _) = agent.into_parts();
                Ok(CompletedWork::Round(Box::new(CompletedRound {
                    source,
                    result,
                    execution,
                    request: ctx.enriched_request,
                    tool_search,
                })))
            })
            .map_err(|error| invalid(&error.to_string()))?;
        self.registry
            .set_phase(turn, AgentPhase::Inferring)
            .map_err(registry_error)?;
        self.rounds += 1;
        self.round_counter.begin_round();
        Ok(())
    }

    pub(super) async fn complete(
        &mut self,
        completion: AgentTaskCompletion<CompletedWork>,
        pipeline: &mut AgentPipeline,
    ) -> ExecutorResult<()> {
        let turn = completion.owner;
        let completed = match completion.outcome {
            AgentTaskOutcome::Finished(Ok(round)) => round,
            AgentTaskOutcome::Interrupted => {
                self.registry
                    .settle_turn(&turn, &AgentCompletion::Interrupted)
                    .map_err(registry_error)?;
                self.observe_serving(&turn, ServingLifecycleEvent::TaskInterrupted);
                // The interrupted turn frees a subagent slot.
                self.resume_unread_agents();
                return Ok(());
            }
            AgentTaskOutcome::Finished(Err(error)) => {
                tracing::warn!(response_id = %self.payload.id, agent = %turn.agent,
                    turn = ?turn.turn, error_code = error.error_code(), "agent work failed");
                self.contexts
                    .get_mut(&turn.agent)
                    .expect("failed task has an owner")
                    .compacting = false;
                self.interrupted.remove(&turn);
                if turn.agent.is_root() || pipeline.relay().has_live_agent_items(&turn.agent) {
                    self.observe_serving(&turn, ServingLifecycleEvent::TaskFailed);
                    return Err(error);
                }
                self.settle_turn(&turn, &AgentCompletion::Failed(error.to_string()))
                    .map_err(registry_error)?;
                return Ok(());
            }
            AgentTaskOutcome::JoinFailed(error) => {
                self.observe_serving(&turn, ServingLifecycleEvent::TaskFailed);
                tracing::warn!(response_id = %self.payload.id, agent = %turn.agent,
                    turn = ?turn.turn, "agent task join failed");
                return Err(ExecutorError::StreamError(format!("agent round task failed: {error}")));
            }
        };
        let completed = match completed {
            CompletedWork::Round(round) => *round,
            CompletedWork::Compaction(result) => {
                let context = self.contexts.get_mut(&turn.agent).expect("compacting agent exists");
                context.compacting = false;
                let active = self
                    .registry
                    .get(&turn.agent)
                    .is_some_and(|agent| agent.turn == turn.turn && matches!(agent.state, AgentState::Active(_)));
                self.try_commit_compaction(result, pipeline).await?;
                if self.interrupted.remove(&turn) {
                    self.settle_turn(&turn, &AgentCompletion::Interrupted)
                        .map_err(registry_error)?;
                    return Ok(());
                }
                if active {
                    self.registry
                        .set_phase(&turn, AgentPhase::Runnable)
                        .map_err(registry_error)?;
                }
                return Ok(());
            }
        };
        self.complete_round(&turn, completed, pipeline).await
    }

    pub(super) async fn complete_round(
        &mut self,
        turn: &AgentTurnKey,
        completed: CompletedRound,
        pipeline: &mut AgentPipeline,
    ) -> ExecutorResult<()> {
        let CompletedRound {
            source,
            result: RoundResult { mut payload, decision },
            mut execution,
            request,
            tool_search,
        } = completed;
        accumulate_usage(&mut self.payload.usage, payload.usage.take());
        if turn.agent.is_root() {
            self.payload.service_tier = payload.service_tier.take();
        }
        self.registry
            .set_phase(turn, AgentPhase::Runnable)
            .map_err(registry_error)?;
        let context = self
            .contexts
            .get_mut(&turn.agent)
            .expect("completed work has a canonical context");
        context.stored.serving_lifecycle = execution.serving_lifecycle.take();
        context.execution = execution;
        context.stored.history = request.input.input_items().map(Cow::into_owned).collect();
        context.stored.history.append(&mut context.inputs_during_round);
        context.generation += 1;
        context.request = request;
        context.tool_search = tool_search;
        context.discovery_dirty = false;
        if let Some(state) = context.tool_search.clone() {
            context.stored.loaded_tools = state.into_public_metadata().loaded_tools;
        }
        context.stored.rounds += 1;
        let client_calls = self.register_client_calls(turn, &payload.output)?;
        let has_client_calls = client_calls.synchronous;
        let mut collaboration = false;
        let mut final_answer = String::new();
        let mut has_final_answer = false;
        for mut item in payload.output {
            if let OutputItem::FunctionCall(call) = &item
                && let Some(action) = MultiAgentAction::from_tool_name(&call.name)
            {
                collaboration = true;
                self.action(turn, action, call.clone(), pipeline).await?;
                continue;
            }
            if let OutputItem::Message(message) = &mut item {
                if matches!(decision, RoundDecision::Done) && !collaboration && !has_client_calls {
                    message.phase = Some(MessagePhase::FinalAnswer);
                }
                if message.phase == Some(MessagePhase::FinalAnswer) {
                    has_final_answer = true;
                    final_answer.extend(message.content.iter().map(OutputMessageContent::text));
                }
            }
            item.set_agent(attribution(&turn.agent));
            self.publish(item, pipeline).await?;
        }
        pipeline.relay_mut().finish_agent_source(&source);
        if self.interrupted.remove(turn) {
            self.settle_turn(turn, &AgentCompletion::Interrupted)
                .map_err(registry_error)?;
            return Ok(());
        }
        if has_client_calls {
            self.observe_serving(turn, ServingLifecycleEvent::ClientToolsDispatched);
            self.registry
                .set_phase(turn, AgentPhase::WaitingForClientOutputs)
                .map_err(registry_error)?;
        } else if matches!(decision, RoundDecision::UpstreamTerminal | RoundDecision::Incomplete(_)) {
            if turn.agent.is_root() {
                self.payload.status = payload.status;
                self.payload.error = payload.error;
                self.payload.incomplete_details = payload.incomplete_details;
                if let RoundDecision::Incomplete(reason) = decision {
                    self.payload.status = "incomplete".into();
                    self.payload.incomplete_details = Some(IncompleteDetails { reason: Some(reason) });
                }
            }
            self.settle_turn(
                turn,
                &AgentCompletion::Failed("agent inference did not complete".into()),
            )
            .map_err(registry_error)?;
        } else if !collaboration
            && matches!(decision, RoundDecision::Done)
            && (has_final_answer || client_calls.asynchronous)
        {
            // An async-only round is `Done` only at the async continuation cap or the last round. It
            // finishes the turn, with the calls pending, as it completes a single-agent response.
            self.contexts
                .get_mut(&turn.agent)
                .expect("agent exists")
                .stored
                .final_answer = Some(final_answer.clone());
            self.settle_turn(turn, &AgentCompletion::Finished(final_answer.clone()))
                .map_err(registry_error)?;
            if let Some(parent) = self.registry.get(&turn.agent).and_then(|agent| agent.parent.cloned()) {
                self.publish_mail(&turn.agent, &parent, &final_answer, pipeline).await?;
            }
        }
        Ok(())
    }

    /// Registers this round's client calls for output routing. A synchronous call makes the agent
    /// wait for client outputs; an async call does not.
    pub(super) fn register_client_calls(
        &mut self,
        turn: &AgentTurnKey,
        output: &[OutputItem],
    ) -> ExecutorResult<RegisteredClientCalls> {
        let context = &self.contexts[&turn.agent];
        let mut registrations = Vec::new();
        for item in output {
            if !context.execution.requires_client_action(item) {
                continue;
            }
            let (call_id, kind, async_execution) = match item {
                OutputItem::FunctionCall(call) if MultiAgentAction::from_tool_name(&call.name).is_none() => {
                    (call.call_id.as_str(), ClientCallKind::Function, call.async_execution)
                }
                OutputItem::ShellCall(call) => (call.call_id.as_str(), ClientCallKind::Shell, false),
                OutputItem::CustomToolCall(call) => {
                    (call.call_id.as_str(), ClientCallKind::Custom, call.async_execution)
                }
                OutputItem::ToolSearchCall(call) if call.status == ToolSearchStatus::Completed => {
                    let Some(call_id) = call.call_id.as_deref() else {
                        continue;
                    };
                    (call_id, ClientCallKind::ToolSearch, false)
                }
                _ => continue,
            };
            registrations.push(ClientCallRegistration {
                call_id: ClientCallId::try_from(call_id.to_owned()).map_err(|error| invalid(&error.to_string()))?,
                owner: ClientCallOwner {
                    agent_turn: turn.clone(),
                    kind,
                    async_execution,
                },
            });
        }
        self.pending
            .register_calls(&self.registry, &registrations)
            .map_err(call_error)?;
        Ok(RegisteredClientCalls {
            synchronous: registrations
                .iter()
                .any(|registration| !registration.owner.async_execution),
            asynchronous: registrations
                .iter()
                .any(|registration| registration.owner.async_execution),
        })
    }

    pub(super) async fn try_commit_compaction(
        &mut self,
        result: CompactionResult,
        pipeline: &mut AgentPipeline,
    ) -> ExecutorResult<CompactionCommit> {
        // Charge completed work exactly once, even when its snapshot is stale.
        accumulate_usage(&mut self.payload.usage, Some(result.usage()));
        let agent = result.agent().clone();
        let context = self
            .contexts
            .get_mut(&agent)
            .ok_or_else(|| invalid("compaction owner is missing"))?;
        let Some(item) = result.commit(context.generation, &mut context.stored.history) else {
            return Ok(CompactionCommit::Stale);
        };
        context.compacted_generation = Some(context.generation);
        if let Some(state) = &mut context.stored.serving_lifecycle {
            state.observe(ServingLifecycleEvent::ContextReplaced, now_ms());
        }
        let mut item = OutputItem::Compaction(item);
        item.set_agent(attribution(&agent));
        self.publish(item, pipeline).await?;
        Ok(CompactionCommit::Applied)
    }
}

/// The kinds of client calls one round registered.
#[derive(Debug, Clone, Copy)]
pub(super) struct RegisteredClientCalls {
    pub(super) synchronous: bool,
    pub(super) asynchronous: bool,
}
