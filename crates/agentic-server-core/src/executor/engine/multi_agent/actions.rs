use crate::executor::{
    error::{ExecutorError, ExecutorResult},
    multi_agent::{AgentPhase, AgentState, collaboration::attribution},
    pipeline::AgentPipeline,
};
use crate::types::agent_sessions::SessionEventData;
use crate::types::{
    ReasoningEffortLevel,
    agent::{AgentCompletion, AgentIdentity, AgentTurnKey},
    agent_commands::{AgentCommand, AgentListing, AgentTarget, CollaborationResult, SpawnAgent},
    agent_tree::{StoredAgent, StoredAgentWait},
    io::output::FunctionToolCall,
    io::{InputItem, MultiAgentAction, MultiAgentCall, OutputItem},
};
use crate::utils::common::{serialized_size_up_to, uuid7_str};

use super::{
    AgentContext, MultiAgentRun, SessionAgentRun, fork_history, invalid, listing_status, now_ms, registry_error,
};

impl MultiAgentRun {
    pub(super) async fn action(
        &mut self,
        turn: &AgentTurnKey,
        action: MultiAgentAction,
        call: FunctionToolCall,
        pipeline: &mut AgentPipeline,
    ) -> ExecutorResult<()> {
        let command = AgentCommand::parse(action, &call.arguments);
        if self.session.is_some() {
            // Like an invalid target, a create rejected by the concurrency limit has no public item.
            if let Ok(command) = &command
                && !(matches!(command, AgentCommand::Spawn(_)) && self.check_admission().is_err())
            {
                let target = match command {
                    AgentCommand::Send(task) | AgentCommand::Followup(task) => {
                        self.target(&turn.agent, &task.target).ok()
                    }
                    AgentCommand::Interrupt(task) => self.interrupt_target(&turn.agent, &task.target).ok(),
                    _ => None,
                };
                let request = &self.contexts[&turn.agent].request;
                let effort = request
                    .reasoning
                    .as_ref()
                    .and_then(|reasoning| reasoning.effort)
                    .map(ReasoningEffortLevel::as_str);
                let item = self.session.as_mut().expect("session exists").start_call(
                    &turn.agent,
                    command,
                    target.as_ref(),
                    &call.call_id,
                    &request.model,
                    effort,
                );
                if let Some(item) = item {
                    self.publish(item, pipeline).await?;
                }
            }
        } else {
            let arguments = command.as_ref().map_or_else(
                |_| self.sealer.seal(&call.arguments),
                |command| self.sealer.arguments(command),
            )?;
            self.publish(
                OutputItem::MultiAgentCall(MultiAgentCall {
                    id: uuid7_str("mac_"),
                    call_id: call.call_id.clone(),
                    action,
                    arguments,
                    agent: Some(attribution(&turn.agent)),
                }),
                pipeline,
            )
            .await?;
        }
        let result = match command {
            Err(error) => Some(CollaborationResult::Error {
                error: error.to_string(),
            }),
            Ok(_) if self.interrupted.contains(turn) => Some(CollaborationResult::Error {
                error: "Agent was interrupted before executing this collaboration action.".into(),
            }),
            Ok(command) => match self.dispatch(turn, command, &call.call_id, pipeline).await {
                Ok(None) => return Ok(()), // A mailbox wait completes later.
                Ok(result) => result,
                Err(ExecutorError::InvalidRequest(error)) => Some(CollaborationResult::Error { error }),
                Err(error) => return Err(error),
            },
        };
        self.finish_action(turn, action, call.call_id, result, pipeline).await
    }

    pub(super) async fn dispatch(
        &mut self,
        turn: &AgentTurnKey,
        command: AgentCommand,
        call_id: &str,
        pipeline: &mut AgentPipeline,
    ) -> ExecutorResult<Option<CollaborationResult>> {
        match command {
            AgentCommand::Spawn(task) => self.spawn_agent(turn, task, pipeline).await,
            AgentCommand::Send(task) => {
                let target = self.target(&turn.agent, &task.target)?;
                self.registry
                    .send_message(turn, &target, &task.message)
                    .map_err(registry_error)?;
                self.contexts.get_mut(&target).expect("target exists").generation += 1;
                self.publish_mail(&turn.agent, &target, &task.message, pipeline).await?;
                Ok(Some(CollaborationResult::Wait {
                    message: String::new(),
                    timed_out: false,
                }))
            }
            AgentCommand::Followup(task) => {
                let target = self.target(&turn.agent, &task.target)?;
                let active = self
                    .registry
                    .get(&target)
                    .is_some_and(|agent| matches!(agent.state, AgentState::Active(_)));
                if !active {
                    self.check_admission()?;
                }
                self.registry
                    .followup_task(turn, &target, &task.message)
                    .map_err(registry_error)?;
                let context = self.contexts.get_mut(&target).expect("target was resolved");
                context.generation += 1;
                context.stored.last_task.clone_from(&task.message);
                if !active {
                    context.execution.restart();
                    context.stored.final_answer = None;
                }
                self.publish_mail(&turn.agent, &target, &task.message, pipeline).await?;
                Ok(Some(CollaborationResult::Wait {
                    message: String::new(),
                    timed_out: false,
                }))
            }
            AgentCommand::List(_) => Ok(Some(CollaborationResult::Listing {
                agents: self
                    .registry
                    .agents()
                    .map(|agent| AgentListing {
                        agent_name: agent.identity.to_string(),
                        agent_status: listing_status(
                            agent.state,
                            self.contexts[agent.identity].stored.final_answer.as_deref(),
                        ),
                    })
                    .collect(),
            })),
            AgentCommand::Interrupt(task) => self.interrupt_agent(turn, task, pipeline).await,
            AgentCommand::Wait(wait) => {
                if !(10_000..=3_600_000).contains(&wait.timeout_ms) {
                    return Err(invalid("timeout_ms must be between 10000 and 3600000"));
                }
                if self.contexts[&turn.agent].stored.wait.is_some() {
                    return Err(invalid("the calling agent already has an outstanding wait"));
                }
                self.contexts
                    .get_mut(&turn.agent)
                    .expect("calling agent exists")
                    .stored
                    .wait = Some(StoredAgentWait {
                    call_id: call_id.to_owned(),
                    deadline_ms: now_ms().saturating_add(i64::try_from(wait.timeout_ms).unwrap_or(i64::MAX)),
                });
                self.registry
                    .set_phase(turn, AgentPhase::WaitingForMailbox)
                    .map_err(registry_error)?;
                Ok(None)
            }
        }
    }

    pub(super) async fn spawn_agent(
        &mut self,
        turn: &AgentTurnKey,
        task: SpawnAgent,
        pipeline: &mut AgentPipeline,
    ) -> ExecutorResult<Option<CollaborationResult>> {
        self.check_admission()?;
        if !task
            .task_name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
        {
            return Err(invalid(
                "task_name must contain lowercase letters, digits or underscores",
            ));
        }
        let source = &self.contexts[&turn.agent];
        let mut history = fork_history(&source.stored.history, &task.fork_turns)?;
        let mut loaded_tools = source.stored.loaded_tools.clone();
        // Never fork unresolved calls: an output owned by the parent
        // must not become a second unresolved call in the child.
        let mut execution = source.execution.clone();
        execution.restart();
        let mut request = source.request.clone();
        if self.session.is_some() {
            SessionAgentRun::inherit_tools(&mut request, &mut loaded_tools, &mut history);
            // Discovery is shared tool state even when the child does not inherit conversation turns.
            // The registry's normal cache path prevents rediscovery and duplicate listing events.
            history.extend(
                source
                    .request
                    .input
                    .mcp_list_tools()
                    .cloned()
                    .map(InputItem::McpListTools),
            );
        }
        let bytes = serialized_size_up_to(&history, self.max_retained_bytes)
            .map_err(ExecutorError::JsonError)?
            .ok_or_else(|| invalid("forked context exceeds the retained-byte limit"))?;
        self.budget.consume(bytes)?;
        let tool_search = self.session.is_none().then(|| source.tool_search.clone()).flatten();
        let child = self
            .registry
            .register_child(turn, &task.task_name, &task.message)
            .map_err(registry_error)?;
        let session_subagent_id = if let Some(session) = &mut self.session {
            let subagent = session.created(&turn.agent, &child, task.task_name.clone()).await?;
            let id = subagent.id.clone();
            pipeline
                .relay()
                .session_event(SessionEventData::SubagentCreated { subagent })?;
            Some(id)
        } else {
            None
        };
        self.contexts.insert(
            child.agent.clone(),
            AgentContext {
                discovery: Vec::new(),
                // Rebuild the child's registry from its inherited declarations through the shared preparation path.
                discovery_dirty: self.session.is_some(),
                generation: 0,
                compacted_generation: None,
                compacting: false,
                inputs_during_round: Vec::new(),
                stored: StoredAgent {
                    session_subagent_id,
                    identity: child.agent.clone(),
                    parent: Some(turn.agent.clone()),
                    turn: child.turn,
                    state: AgentState::Active(AgentPhase::Runnable),
                    mailbox: Vec::new(),
                    history,
                    loaded_tools,
                    last_task: task.message.clone(),
                    final_answer: None,
                    rounds: 0,
                    wait: None,
                },
                execution,
                request,
                tool_search,
            },
        );
        self.publish_mail(&turn.agent, &child.agent, &task.message, pipeline)
            .await?;
        Ok(Some(CollaborationResult::Spawned {
            task_name: child.agent.to_string(),
        }))
    }

    pub(super) async fn interrupt_agent(
        &mut self,
        turn: &AgentTurnKey,
        task: AgentTarget,
        pipeline: &mut AgentPipeline,
    ) -> ExecutorResult<Option<CollaborationResult>> {
        let target = self.interrupt_target(&turn.agent, &task.target)?;
        let agent = self.registry.get(&target).expect("target was resolved");
        let previous_status = listing_status(agent.state, self.contexts[&target].stored.final_answer.as_deref());
        let key = AgentTurnKey {
            agent: target.clone(),
            turn: agent.turn,
        };
        if self.tasks.has_turn(&key) {
            // Sessions interrupts child work immediately; its child transcript has no live client stream.
            // Responses finishes the owned boundary to preserve emitted items.
            if self.session.is_some() {
                self.tasks.interrupt(&key);
            }
            self.interrupted.insert(key);
            self.contexts.get_mut(&target).expect("target exists").generation += 1;
            return Ok(Some(CollaborationResult::Interrupted { previous_status }));
        }
        if matches!(agent.state, AgentState::Active(_)) {
            let wait = self
                .contexts
                .get_mut(&target)
                .expect("target exists")
                .stored
                .wait
                .take();
            if let Some(wait) = wait {
                self.finish_action(
                    &key,
                    MultiAgentAction::WaitAgent,
                    wait.call_id,
                    Some(CollaborationResult::Error {
                        error: "Agent was interrupted.".into(),
                    }),
                    pipeline,
                )
                .await?;
            }
            self.settle_turn(&key, &AgentCompletion::Interrupted)
                .map_err(registry_error)?;
        }
        Ok(Some(CollaborationResult::Interrupted { previous_status }))
    }

    /// Sessions accepts only spawned subagents as interrupt targets, matching the recorded provider contract.
    fn interrupt_target(&self, caller: &AgentIdentity, target: &str) -> ExecutorResult<AgentIdentity> {
        let target = self.target(caller, target)?;
        if target == *caller {
            return Err(invalid("an agent cannot interrupt itself"));
        }
        if self.session.is_some() && target.is_root() {
            return Err(invalid("root is not a spawned agent"));
        }
        Ok(target)
    }

    pub(super) fn check_admission(&self) -> ExecutorResult<()> {
        if self.registry.active_subagents() >= self.limit {
            return Err(invalid("maximum concurrent subagent turns reached"));
        }
        Ok(())
    }

    pub(super) fn target(&self, caller: &AgentIdentity, target: &str) -> ExecutorResult<AgentIdentity> {
        let identity = if target.starts_with('/') {
            AgentIdentity::try_from(target.to_owned())
        } else {
            caller.child(target)
        }
        .map_err(|error| invalid(&error.to_string()))?;
        self.registry
            .get(&identity)
            .ok_or_else(|| invalid("target agent does not exist"))?;
        Ok(identity)
    }
}
