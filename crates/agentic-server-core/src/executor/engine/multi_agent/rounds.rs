use super::super::{
    accumulate_usage,
    agent_turn::{AgentTurn, RoundDecision, RoundResult},
};
use crate::executor::modes::agent_sessions::multi_agent::SessionAgentRun;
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
use crate::types::{
    agent::{AgentCompletion, AgentTurnKey},
    client_calls::{ClientCallId, ClientCallKind, ClientCallOwner, ClientCallRegistration},
    io::{InOutItem, InputItem, MultiAgentAction, OutputItem, ResponsesInput, input::FunctionToolResultMessage},
    request_response::IncompleteDetails,
    tools::ToolSearchStatus,
};
use futures::future::OptionFuture;
use std::collections::HashMap;
use std::mem;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// The error `OpenAI` records when a subagent's client tool call cannot be answered.
const DYNAMIC_TOOL_FAILURE: &str = "Dynamic tool call failed";
const FAILED_ROUND_CALL: &str = "Model response failed before the call ran";

use super::{
    CompletedRound, CompletedWork, MAX_RUN_ROUNDS, MultiAgentRun, call_error, invalid, mail_input, registry_error,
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
                // Automatic summaries perform inference and share the same child-only limit as normal rounds.
                let slot = self.subagent_slot(&turn);
                let exec = exec.clone();
                let auth = pipeline.upstream_headers().cloned();
                self.tasks
                    .spawn_turn(turn.clone(), async move {
                        let _slot = slot.await?;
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
        let ctx = RequestContext::fresh(request.clone(), request, self.payload.id.clone());
        // Round tasks present through the response owner's relay, never the client queue.
        let relay = if self.session.is_some() && !turn.agent.is_root() {
            // Keep token frames local; the parent relay presents completed hosted-function results.
            StreamRelay::hidden()
        } else if pipeline.is_streaming() {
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
        let mut execution = context.execution.clone();
        let source = AgentRoundId {
            agent: turn.agent.clone(),
            round: self.rounds,
        };
        let exec = exec.clone();
        let budget = self.budget.clone();
        let slot = self.subagent_slot(turn);
        self.tasks
            .spawn_turn(turn.clone(), async move {
                let _slot = slot.await?;
                if refresh_tools {
                    execution.refresh_tools(&mut agent, &exec, &budget).await?;
                }
                let mut turn = AgentTurn::resume(&mut agent, &exec, execution);
                let result = turn.run_round(0, &budget).await?;
                let execution = turn.execution_state();
                let tool_search = agent.tool_search_state().cloned();
                let tool_failures = mem::take(&mut agent.tool_failures);
                let (ctx, _) = agent.into_parts();
                Ok(CompletedWork::Round(Box::new(CompletedRound {
                    source,
                    new_input_items: ctx.new_input_items,
                    tool_failures,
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

    /// A session's own permit covers its root; its hidden subagents wait for shared inference slots.
    fn subagent_slot(
        &self,
        turn: &AgentTurnKey,
    ) -> impl Future<Output = ExecutorResult<Option<OwnedSemaphorePermit>>> + use<> {
        let slots = self
            .session
            .as_ref()
            .filter(|_| !turn.agent.is_root())
            .map(SessionAgentRun::subagent_rounds);
        let acquire = OptionFuture::from(slots.map(Semaphore::acquire_owned));
        async move { acquire.await.transpose().map_err(|_| invalid("session shutdown")) }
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
                self.contexts
                    .get_mut(&turn.agent)
                    .expect("interrupted task has an owner")
                    .compacting = false;
                self.interrupted.remove(&turn);
                self.settle_turn(&turn, &AgentCompletion::Interrupted)
                    .map_err(registry_error)?;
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
                    return Err(error);
                }
                self.settle_turn(&turn, &AgentCompletion::Failed(error.to_string()))
                    .map_err(registry_error)?;
                return Ok(());
            }
            AgentTaskOutcome::JoinFailed(error) => {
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
            new_input_items,
            tool_failures,
            result: RoundResult { mut payload, decision },
            execution,
            request,
            tool_search,
        } = completed;
        let admitted = !matches!(decision, RoundDecision::UpstreamFailed);
        if !admitted {
            reject_failed_round_calls(&mut payload.output, &mut pipeline.tool_failures);
        }
        if let Some(session) = &mut self.session {
            session.usage(turn, payload.usage);
            if turn.agent.is_root() {
                pipeline.request.new_input_items.extend(new_input_items);
            } else {
                session.record_tool_outputs(turn.clone(), new_input_items);
            }
            pipeline.tool_failures.extend(tool_failures);
        }
        accumulate_usage(&mut self.payload.usage, payload.usage.take());
        if turn.agent.is_root() {
            self.payload.service_tier = payload.service_tier.take();
            self.payload.standard_fields.sampling = payload.standard_fields.sampling;
        }
        self.registry
            .set_phase(turn, AgentPhase::Runnable)
            .map_err(registry_error)?;
        self.contexts
            .get_mut(&turn.agent)
            .expect("completed work has a canonical context")
            .finish_round(execution, request, tool_search);
        let client_calls = if admitted {
            self.register_client_calls(turn, &payload.output, &mut pipeline.tool_failures)?
        } else {
            RegisteredClientCalls::default()
        };
        let has_client_calls = client_calls.synchronous;
        let (collaboration, final_answer) = self
            .publish_round_output(
                turn,
                payload.output,
                matches!(decision, RoundDecision::Done) && !has_client_calls,
                pipeline,
            )
            .await?;
        pipeline.relay_mut().finish_agent_source(&source);
        if self.interrupted.remove(turn) {
            self.settle_turn(turn, &AgentCompletion::Interrupted)
                .map_err(registry_error)?;
            return Ok(());
        }
        if has_client_calls {
            self.park_client_calls(turn, pipeline).await?;
        } else if matches!(
            decision,
            RoundDecision::UpstreamFailed | RoundDecision::UpstreamIncomplete | RoundDecision::Incomplete(_)
        ) {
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
            && (final_answer.is_some() || client_calls.asynchronous)
        {
            // An async-only round is `Done` only at the async continuation cap or the last round. It
            // finishes the turn, with the calls pending, as it completes a single-agent response.
            let final_answer = final_answer.unwrap_or_default();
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
    /// wait for client outputs; an async call does not. A hidden session subagent has no client to
    /// answer a function call, so the call fails at once, as `OpenAI` records a failed dynamic tool call.
    pub(super) fn register_client_calls(
        &mut self,
        turn: &AgentTurnKey,
        output: &[OutputItem],
        tool_failures: &mut HashMap<String, String>,
    ) -> ExecutorResult<RegisteredClientCalls> {
        let hidden = self.session.is_some() && !turn.agent.is_root();
        let context = &self.contexts[&turn.agent];
        let mut registrations = Vec::new();
        let mut failed = Vec::new();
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
            if hidden && kind == ClientCallKind::Function {
                tool_failures.insert(call_id.to_owned(), DYNAMIC_TOOL_FAILURE.into());
                failed.push(InputItem::FunctionCallOutput(FunctionToolResultMessage {
                    id: None,
                    status: None,
                    call_id: call_id.to_owned(),
                    output: String::from(DYNAMIC_TOOL_FAILURE).into(),
                }));
                continue;
            }
            registrations.push(ClientCallRegistration {
                call_id: ClientCallId::try_from(call_id.to_owned()).map_err(|error| invalid(&error.to_string()))?,
                owner: ClientCallOwner {
                    agent_turn: turn.clone(),
                    kind,
                    async_execution,
                },
            });
        }
        if let Some(session) = &mut self.session
            && !failed.is_empty()
        {
            session.record_tool_outputs(turn.clone(), failed.iter().cloned().map(InOutItem::Input).collect());
            let context = self
                .contexts
                .get_mut(&turn.agent)
                .expect("completed work has a canonical context");
            context.stored.history.extend(failed);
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
        let mut item = OutputItem::Compaction(item);
        item.set_agent(attribution(&agent));
        self.publish(item, pipeline).await?;
        Ok(CompactionCommit::Applied)
    }
}

/// A failed round ran no tools and admits no calls: collaboration actions, which are never presented,
/// are dropped, and every other call, raw or native, stays in public output as `incomplete`, so no client runs it.
fn reject_failed_round_calls(output: &mut Vec<OutputItem>, tool_failures: &mut HashMap<String, String>) {
    output.retain(|item| {
        !matches!(item, OutputItem::FunctionCall(call) if MultiAgentAction::from_tool_name(&call.name).is_some())
    });
    for item in output.iter_mut() {
        if let Some(call_id) = item.mark_call_incomplete() {
            tool_failures.insert(call_id.to_owned(), FAILED_ROUND_CALL.into());
        }
    }
}

/// The kinds of client calls one round registered.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct RegisteredClientCalls {
    pub(super) synchronous: bool,
    pub(super) asynchronous: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_round_marks_every_client_call_incomplete_and_drops_collaboration() {
        let mut output: Vec<OutputItem> = serde_json::from_value(serde_json::json!([
            {"type":"function_call", "id":"fc_spawn", "call_id":"call_spawn", "name":"spawn_agent",
                "arguments":"{}", "status":"completed"},
            {"type":"function_call", "id":"fc_1", "call_id":"call_function", "name":"get_weather",
                "arguments":"{}", "status":"completed"},
            {"type":"custom_tool_call", "id":"ctc_1", "call_id":"call_custom", "name":"patch",
                "input":"x", "status":"completed"},
            {"type":"shell_call", "id":"sh_1", "call_id":"call_shell", "action":{"commands":["ls"]},
                "status":"completed"},
            {"type":"computer_call", "id":"cu_1", "call_id":"call_computer", "actions":[],
                "pending_safety_checks":[], "status":"completed"},
            {"type":"tool_search_call", "id":"ts_1", "call_id":"call_search", "execution":"client",
                "arguments":{}, "status":"completed"}
        ]))
        .unwrap();
        let mut failures = HashMap::new();
        reject_failed_round_calls(&mut output, &mut failures);
        let output = serde_json::to_value(&output).unwrap();
        let output = output.as_array().unwrap();
        assert_eq!(output.len(), 5, "the collaboration action is dropped: {output:?}");
        assert!(output.iter().all(|item| item["status"] == "incomplete"), "{output:?}");
        let mut failed: Vec<_> = failures.keys().map(String::as_str).collect();
        failed.sort_unstable();
        assert_eq!(
            failed,
            [
                "call_computer",
                "call_custom",
                "call_function",
                "call_search",
                "call_shell"
            ]
        );
    }
}
