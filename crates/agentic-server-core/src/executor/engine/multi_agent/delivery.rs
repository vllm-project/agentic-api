use crate::events::SSEEventType;
use crate::executor::modes::agent_sessions::multi_agent::call_started;

use crate::executor::{
    error::{ExecutorError, ExecutorResult},
    multi_agent::{AgentPhase, AgentState, RegistryError, collaboration::attribution},
    pipeline::AgentPipeline,
    relay::{AgentFrame, AgentRoundId},
    response_budget::RetainedSize,
};
use crate::types::{
    agent::{AgentCompletion, AgentIdentity, AgentTurnKey},
    agent_commands::CollaborationResult,
    event::MessageStatus,
    io::output::{MessagePhase, OutputTextContent},
    io::{
        AgentMessage, AgentMessageContent, FunctionToolResultMessage, InputItem, MultiAgentAction,
        MultiAgentCallOutput, MultiAgentCallOutputContent, OutputItem, OutputMessageContent, ToolCallOutput,
    },
};
use crate::utils::common::{serialize_to_string, uuid7_str};

use super::{MultiAgentRun, invalid, now_ms, registry_error};

impl MultiAgentRun {
    /// Present a completed round through the shared relay, including hosted function completion.
    pub(super) async fn publish_round_output(
        &mut self,
        turn: &AgentTurnKey,
        output: Vec<OutputItem>,
        final_round: bool,
        pipeline: &mut AgentPipeline,
    ) -> ExecutorResult<(bool, Option<String>)> {
        let last_call = output
            .iter()
            .rposition(|item| matches!(item, OutputItem::FunctionCall(_)));
        let mut collaboration = false;
        let mut final_answer = String::new();
        let mut has_final_answer = false;
        for (position, mut item) in output.into_iter().enumerate() {
            if let OutputItem::FunctionCall(call) = &item
                && let Some(action) = MultiAgentAction::from_tool_name(&call.name)
            {
                collaboration = true;
                self.action(turn, action, call.clone(), pipeline).await?;
                continue;
            }
            if let OutputItem::Message(message) = &mut item {
                message.phase = Some(
                    if final_round && !collaboration && last_call.is_none_or(|index| position > index) {
                        MessagePhase::FinalAnswer
                    } else {
                        MessagePhase::Commentary
                    },
                );
                if message.phase == Some(MessagePhase::FinalAnswer) {
                    has_final_answer = true;
                    final_answer.extend(message.content.iter().map(OutputMessageContent::text));
                }
            }
            let hosted = turn.agent.is_root() && !self.contexts[&turn.agent].execution.requires_client_action(&item);
            item.set_agent(attribution(&turn.agent));
            let index = self.publish(item, pipeline).await?;
            if hosted && let Some(OutputItem::FunctionCall(call)) = self.completed_items.get(&index) {
                pipeline.relay().complete_function(
                    u32::try_from(index).map_err(|_| invalid("session output index overflow"))?,
                    call,
                    pipeline.tool_failures.get(&call.call_id).map(String::as_str),
                )?;
            }
        }
        Ok((collaboration, has_final_answer.then_some(final_answer)))
    }

    pub(super) async fn finish_action(
        &mut self,
        turn: &AgentTurnKey,
        action: MultiAgentAction,
        call_id: String,
        result: Option<CollaborationResult>,
        pipeline: &mut AgentPipeline,
    ) -> ExecutorResult<()> {
        let failed = matches!(&result, Some(CollaborationResult::Error { .. }));
        let text = match result {
            Some(CollaborationResult::Wait {
                message,
                timed_out: false,
            }) if message.is_empty() => String::new(),
            Some(result) => serialize_to_string(&result).map_err(ExecutorError::JsonError)?,
            None => String::new(),
        };
        self.contexts
            .get_mut(&turn.agent)
            .expect("caller exists")
            .stored
            .history
            .push(InputItem::FunctionCallOutput(FunctionToolResultMessage {
                id: Some(uuid7_str("fc_")),
                status: Some(MessageStatus::Completed),
                call_id: call_id.clone(),
                output: ToolCallOutput::Text(text.clone()),
            }));
        if let Some(session) = &mut self.session {
            if let Some(item) = session.finish_call(&call_id, failed, &mut self.completed_items) {
                self.publish(item, pipeline).await?;
            }
            return Ok(());
        }
        self.publish(
            OutputItem::MultiAgentCallOutput(MultiAgentCallOutput {
                id: uuid7_str("maco_"),
                call_id,
                action,
                output: vec![MultiAgentCallOutputContent::OutputText(OutputTextContent::new(text))],
                agent: Some(attribution(&turn.agent)),
            }),
            pipeline,
        )
        .await?;
        Ok(())
    }

    pub(super) async fn wake_waiters(&mut self, pipeline: &mut AgentPipeline) -> ExecutorResult<()> {
        let ready = self
            .registry
            .agents()
            .filter_map(|agent| {
                if !matches!(
                    agent.state,
                    AgentState::Active(AgentPhase::Runnable | AgentPhase::WaitingForMailbox)
                ) {
                    return None;
                }
                let wait = self.contexts[agent.identity].stored.wait.as_ref()?;
                (agent.queued_messages > 0 || wait.deadline_ms <= now_ms()).then(|| {
                    (
                        AgentTurnKey {
                            agent: agent.identity.clone(),
                            turn: agent.turn,
                        },
                        agent.queued_messages == 0,
                    )
                })
            })
            .collect::<Vec<_>>();
        for (turn, timed_out) in ready {
            self.finish_wait(
                &turn,
                if timed_out {
                    "Wait timed out."
                } else {
                    "Agent mailbox updated."
                },
                timed_out,
                pipeline,
            )
            .await?;
            self.registry
                .set_phase(&turn, AgentPhase::Runnable)
                .map_err(registry_error)?;
        }
        Ok(())
    }

    /// Complete the wait's call; the scheduler decides whether to resume now or await another agent's mail.
    pub(super) async fn finish_wait(
        &mut self,
        turn: &AgentTurnKey,
        message: &str,
        timed_out: bool,
        pipeline: &mut AgentPipeline,
    ) -> ExecutorResult<()> {
        let wait = self
            .contexts
            .get_mut(&turn.agent)
            .expect("waiter exists")
            .stored
            .wait
            .take()
            .expect("wait exists");
        self.finish_action(
            turn,
            MultiAgentAction::WaitAgent,
            wait.call_id,
            Some(CollaborationResult::Wait {
                message: message.into(),
                timed_out,
            }),
            pipeline,
        )
        .await
    }

    pub(super) fn settle_turn(
        &mut self,
        turn: &AgentTurnKey,
        completion: &AgentCompletion,
    ) -> Result<(), RegistryError> {
        let parent = self.registry.get(&turn.agent).and_then(|agent| agent.parent.cloned());
        self.registry.settle_turn(turn, completion)?;
        if let Some(session) = &mut self.session {
            session.settled(turn, completion);
        }
        if let Some(parent) = parent {
            self.contexts.get_mut(&parent).expect("parent exists").generation += 1;
        }
        if self.registry.resume_queued_task(&turn.agent) {
            let context = self.contexts.get_mut(&turn.agent).expect("agent exists");
            context.execution.restart();
            context.generation += 1;
            context.stored.final_answer = None;
        }
        // A settled agent may not have read an output that arrived during its last round, and a
        // settled subagent frees a slot for one with an unread late output.
        self.resume_unread_agents();
        Ok(())
    }

    /// Starts a turn for each idle agent with client outputs it has not read: late async outputs,
    /// including one that arrived while its last round ran on older input. A subagent starts only
    /// while `max_concurrent_subagents` allows; the root is not counted. The rule reads the stored
    /// history, so an output waits only for a free slot, whichever request or live input delivered
    /// it. Interrupted and failed agents are not restarted.
    pub(super) fn resume_unread_agents(&mut self) {
        let unread = self
            .registry
            .agents()
            .filter(|agent| agent.state == AgentState::Idle)
            .filter(|agent| has_unread_output(&self.contexts[agent.identity].stored.history))
            .map(|agent| agent.identity.clone())
            .collect::<Vec<_>>();
        for identity in unread {
            if !identity.is_root() && self.registry.active_subagents() >= self.limit {
                continue;
            }
            if self.registry.resume_idle(&identity).is_some() {
                let context = self.contexts.get_mut(&identity).expect("registered agent has context");
                context.execution.restart();
                context.generation += 1;
                context.stored.final_answer = None;
            }
        }
    }

    pub(super) async fn publish_mail(
        &mut self,
        sender: &AgentIdentity,
        recipient: &AgentIdentity,
        text: &str,
        pipeline: &mut AgentPipeline,
    ) -> ExecutorResult<()> {
        if self.session.is_some() {
            return Ok(());
        }
        self.publish(
            OutputItem::AgentMessage(AgentMessage {
                id: uuid7_str("amsg_"),
                author: sender.to_string(),
                recipient: recipient.to_string(),
                content: vec![AgentMessageContent::EncryptedContent {
                    encrypted_content: self.sealer.seal(text)?,
                }],
                agent: Some(attribution(recipient)),
            }),
            pipeline,
        )
        .await?;
        Ok(())
    }

    pub(super) async fn publish(&mut self, item: OutputItem, pipeline: &mut AgentPipeline) -> ExecutorResult<usize> {
        self.budget.consume(item.retained_bytes())?;
        let index = if call_started(&item) {
            pipeline.relay_mut().start_agent_item(&item).await?
        } else {
            pipeline.relay_mut().emit_agent_item(&item).await?
        };
        if let Some(session) = &mut self.session
            && let Some(agent) = item.agent()
            && let Ok(identity) = AgentIdentity::try_from(agent.agent_name.clone())
            && let Some(owner) = self.registry.get(&identity)
        {
            let turn = AgentTurnKey {
                agent: identity,
                turn: owner.turn,
            };
            if !turn.agent.is_root() && !call_started(&item) {
                let (result, error) = match &item {
                    OutputItem::FunctionCall(call) => (
                        session.tool_output(&turn, &call.call_id),
                        pipeline.tool_failures.get(&call.call_id).cloned(),
                    ),
                    _ => (None, None),
                };
                pipeline
                    .relay_mut()
                    .subagent_item(session.turn(&turn)?, &item, result, error.as_deref())?;
            }
            session.item(&item, index, turn);
        }
        self.completed_items.insert(index, item);
        Ok(index)
    }

    pub(super) async fn deliver_frame(
        &mut self,
        event: AgentFrame,
        pipeline: &mut AgentPipeline,
    ) -> ExecutorResult<()> {
        let AgentFrame {
            agent,
            round,
            frame,
            delivered,
        } = event;
        // Response lifecycle is emitted once by this engine. Item completion
        // follows registration and final public projection in complete().
        if !matches!(
            frame.event_type,
            SSEEventType::OutputItemDone
                | SSEEventType::ResponseCreated
                | SSEEventType::ResponseInProgress
                | SSEEventType::ResponseCompleted
                | SSEEventType::ResponseFailed
                | SSEEventType::ResponseIncomplete
        ) {
            pipeline
                .relay_mut()
                .accept_agent_frame(&AgentRoundId { agent, round }, frame)
                .await?;
        }
        let _ = delivered.send(());
        Ok(())
    }
}

/// Whether a client tool output follows the last item the agent produced (a message, call,
/// reasoning or compaction), so the agent has not read it yet.
fn has_unread_output(history: &[InputItem]) -> bool {
    history
        .iter()
        .rev()
        .take_while(|item| {
            !(item.call_id().is_some()
                || matches!(item, InputItem::Message(message) if message.role == "assistant")
                || matches!(item, InputItem::Reasoning(_) | InputItem::Compaction(_)))
        })
        .any(|item| item.output_call_id().is_some())
}
