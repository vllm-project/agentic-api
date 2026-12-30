//! Apply live input synchronously in the same owner that finalizes the tree.

use std::mem;

use super::{MultiAgentRun, SessionAgentRun, call_error, invalid, registry_error};
use crate::executor::multi_agent::{
    AgentPhase, AgentState, RunControlReceiver,
    control::{OutputCommand, OutputDecision},
};
use crate::executor::pipeline::AgentPipeline;
use crate::executor::{ExecutorError, ExecutorResult};
use crate::types::{
    agent::{AgentCompletion, AgentIdentity, AgentTurnKey},
    agent_commands::CollaborationResult,
    agent_tree::StoredTreeSnapshot,
    client_calls::{ClientToolOutput, ClientToolOutputBatch},
    io::{InOutItem, InputItem, MultiAgentAction},
};
use crate::utils::common::serialized_size_up_to;

pub(super) async fn receive(control: &mut Option<RunControlReceiver>) -> Option<OutputCommand> {
    match control {
        Some(control) => control.recv().await,
        None => std::future::pending().await,
    }
}

impl MultiAgentRun {
    /// Settle the owned tree after all round tasks have been cancelled and joined.
    pub(super) async fn cancel_session(&mut self, pipeline: &mut AgentPipeline) -> ExecutorResult<()> {
        let session = self.session.as_ref().expect("session cancellation has a session owner");
        let mut calls = Vec::new();
        let mut turns = Vec::new();
        for (identity, context) in &mut self.contexts {
            let agent = self.registry.get(identity).expect("context has an owner");
            let key = AgentTurnKey {
                agent: identity.clone(),
                turn: agent.turn,
            };
            if matches!(agent.state, AgentState::Active(_)) {
                turns.push(key.clone());
            }
            context.stored.wait = None;
            for item in &context.stored.history {
                if let InputItem::FunctionCall(call) = item
                    && session.call_pending(&call.call_id)
                    && let Some(action) = MultiAgentAction::from_tool_name(&call.name)
                {
                    calls.push((key.clone(), action, call.call_id.clone()));
                }
            }
        }
        for (turn, action, id) in calls {
            self.session
                .as_mut()
                .expect("session owner remains until persistence")
                .cancel_call(&id, &mut self.completed_items);
            self.finish_action(
                &turn,
                action,
                id,
                Some(CollaborationResult::Error {
                    error: "Session turn cancelled.".into(),
                }),
                pipeline,
            )
            .await?;
        }
        let session = self.session.as_mut().expect("session owner remains until persistence");
        for turn in turns {
            self.registry
                .settle_turn(&turn, &AgentCompletion::Interrupted)
                .map_err(registry_error)?;
            session.settled(&turn, &AgentCompletion::Interrupted);
        }
        session
            .synchronize(&self.registry, &mut self.completed_items, &pipeline.tool_failures)
            .await
    }

    /// Park the owner through shared scheduling, publishing any Sessions action before other agents finish.
    pub(super) async fn park_client_calls(
        &mut self,
        turn: &AgentTurnKey,
        pipeline: &mut AgentPipeline,
    ) -> ExecutorResult<()> {
        self.registry
            .set_phase(turn, AgentPhase::WaitingForClientOutputs)
            .map_err(registry_error)?;
        // A child spawned in this round has not started its task yet. Publish for queued or running
        // child work; otherwise the outer lifecycle releases its inference slot before publishing.
        if turn.agent.is_root()
            && (!self.tasks.is_empty()
                || self.registry.agents().any(|agent| {
                    !agent.identity.is_root() && matches!(agent.state, AgentState::Active(AgentPhase::Runnable))
                }))
            && self.session.is_some()
        {
            // This recovery checkpoint retains the last completed histories and actual live phases.
            // The root stays InProgress; a new owner must fail that interrupted turn before rehydration.
            let tree = self.recovery_checkpoint()?;
            if let Some(session) = &mut self.session {
                session
                    .require_action(
                        &mut self.completed_items,
                        mem::take(&mut pipeline.request.new_input_items),
                        &pipeline.tool_failures,
                        &self.pending,
                        tree,
                        pipeline.relay().session_channel().expect("session relay"),
                    )
                    .await
                    .map_err(|error| ExecutorError::Session(Box::new(error)))?;
            }
        }
        Ok(())
    }

    /// Finished child history is visible before the root finishes, with matching recovery state.
    pub(super) async fn publish_finished_session_turns(&mut self, pipeline: &mut AgentPipeline) -> ExecutorResult<()> {
        if !self.session.as_ref().is_some_and(SessionAgentRun::has_finished) {
            return Ok(());
        }
        let tree = self.recovery_checkpoint()?;
        self.session
            .as_mut()
            .expect("finished session turns have a session owner")
            .publish_checkpoint(
                &mut self.completed_items,
                mem::take(&mut pipeline.request.new_input_items),
                &pipeline.tool_failures,
                tree,
            )
            .await
            .map_err(|error| ExecutorError::Session(Box::new(error)))?;
        Ok(())
    }

    fn recovery_checkpoint(&self) -> ExecutorResult<StoredTreeSnapshot> {
        let mut agents = Vec::with_capacity(self.contexts.len());
        for context in self.contexts.values() {
            // Live tasks keep their canonical contexts; persistence needs its own bounded copy.
            let mut agent = context.stored.clone();
            self.registry.checkpoint_agent(&mut agent).map_err(registry_error)?;
            agents.push(agent);
        }
        let tree = StoredTreeSnapshot {
            version: 1,
            config: self.config.clone(),
            agents,
            client_calls: self.pending.checkpoint(),
        };
        if serialized_size_up_to(&tree, self.max_retained_bytes)
            .map_err(ExecutorError::JsonError)?
            .is_none()
        {
            return Err(invalid("checkpoint exceeds retention limits"));
        }
        Ok(tree)
    }

    pub(super) async fn accept_session_input(&mut self, pipeline: &mut AgentPipeline) -> ExecutorResult<()> {
        let Some(session) = &self.session else {
            return Ok(());
        };
        let items = session
            .client_input(
                pipeline.relay().session_channel().expect("session relay"),
                &self.pending,
            )
            .await
            .map_err(|error| ExecutorError::Session(Box::new(error)))?;
        let mut outputs = Vec::new();
        let mut messages = Vec::new();
        for item in items {
            match item {
                InOutItem::Input(InputItem::FunctionCallOutput(output)) => {
                    outputs.push(ClientToolOutput::Function(output));
                }
                InOutItem::Input(item) => messages.push(item),
                InOutItem::Output(_) => unreachable!("session admission produces input items"),
            }
        }
        if !outputs.is_empty() {
            let decision = self.accept_live_outputs(ClientToolOutputBatch {
                response_id: self.payload.id.clone(),
                outputs,
            });
            if let OutputDecision::Rejected(rejected) = decision {
                return Err(call_error(rejected.reason));
            }
        }
        if !messages.is_empty() {
            let context = self.contexts.get_mut(&AgentIdentity::root()).expect("root exists");
            context.stored.history.extend(messages);
            context.generation += 1;
        }
        Ok(())
    }

    pub(super) fn accept_live_outputs(&mut self, input: ClientToolOutputBatch) -> OutputDecision {
        let ids = input
            .outputs
            .iter()
            .map(|output| output.call_id().to_owned())
            .collect::<Vec<_>>();
        if let Err(rejected) = self.pending.accept_outputs(input) {
            return OutputDecision::Rejected(rejected);
        }
        for id in ids {
            let routed = self
                .pending
                .take_accepted(&id)
                .expect("validated output remains until transfer");
            let identity = routed.owner.agent_turn.agent;
            let agent = self.registry.get(&identity).expect("registered call owner exists");
            let (state, turn) = (agent.state, agent.turn);
            let context = self
                .contexts
                .get_mut(&identity)
                .expect("registered call owner has context");
            context.discovery_dirty |= matches!(routed.output, ClientToolOutput::ToolSearch(_));
            let item = InputItem::from(routed.output);
            // A running round's completion replaces history with its own input; keep this output
            // for after that. A compaction is discarded instead (see `generation`).
            if state == AgentState::Active(AgentPhase::Inferring) && !context.compacting {
                context.inputs_during_round.push(item.clone());
            }
            context.stored.history.push(item);
            // Invalidate an in-flight summary snapshot; never overwrite new input.
            context.generation += 1;
            // Pending async calls never hold their owner; it resumes once its synchronous calls resolve.
            if state == AgentState::Active(AgentPhase::WaitingForClientOutputs)
                && !self
                    .pending
                    .awaiting_outputs()
                    .any(|call| call.owner.agent_turn.agent == identity)
            {
                let turn = AgentTurnKey { agent: identity, turn };
                // Membership, current turn, and active phase were checked above.
                self.registry
                    .set_phase(&turn, AgentPhase::Runnable)
                    .expect("validated active owner");
            }
        }
        // As in a continuation request, a late async output is new information for its idle owner,
        // which reads it in a new turn (a subagent within the concurrency limit). A busy or waiting
        // owner reads it at its next turn.
        self.resume_unread_agents();
        OutputDecision::Accepted
    }
}
