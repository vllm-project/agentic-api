//! Sessions ownership and wire presentation around the shared multi-agent coordinator.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::mem;

use super::AgentSessionHandler;
use super::SessionResult;
use super::runtime::SessionChannel;
use crate::executor::multi_agent::PendingClientCalls;
use crate::executor::multi_agent::collaboration::attribution;
use crate::executor::multi_agent::{AgentRegistry, AgentState};
use crate::executor::{ExecutorError, ExecutorResult};
use crate::storage::ResponseMetadata;
use crate::types::agent::{AgentCompletion, AgentIdentity, AgentTurnKey};
use crate::types::agent_commands::AgentCommand;
use crate::types::agent_sessions::items::execution_id;
use crate::types::agent_sessions::{
    RequiredAction, SessionEventData, SessionItem, SessionStatus, SessionSubagent, SessionTurn, SessionTurnIdentity,
    SubagentStatus, TurnError, TurnStatus,
};
use crate::types::agent_tree::StoredTreeSnapshot;
use crate::types::io::input::SearchHistory;
use crate::types::io::{
    AgentSessionCall, CreateSubagent, GatewayCallStatus, InOutItem, InputItem, InterruptSubagent, OutputItem,
    ResponseUsage, SendSubagentInput, WaitForSubagents,
};
use crate::types::request_response::RequestPayload;
use crate::types::tools::ResponsesTool;
use crate::utils::common::{utcnow_str, uuid7_str};
use std::sync::Arc;

pub(crate) struct SessionAgentRun {
    identity: SessionTurnIdentity,
    handler: AgentSessionHandler,
    agents: HashMap<AgentIdentity, String>,
    turns: HashMap<AgentTurnKey, SessionTurn>,
    items: HashMap<AgentTurnKey, BTreeSet<usize>>,
    calls: HashMap<String, usize>,
    tool_outputs: HashMap<AgentTurnKey, Vec<InOutItem>>,
}

impl SessionAgentRun {
    /// Client functions and the search catalog that discovers them belong to the root.
    /// Retain past search results as model context without restoring their executable definitions.
    pub(crate) fn inherit_tools(
        request: &mut RequestPayload,
        loaded: &mut Vec<ResponsesTool>,
        history: &mut Vec<InputItem>,
    ) {
        if let Some(tools) = &mut request.tools {
            tools.retain(|tool| !matches!(tool, ResponsesTool::Function(_) | ResponsesTool::ToolSearch(_)));
        }
        loaded.retain(|tool| !matches!(tool, ResponsesTool::Function(_)));
        *history = SearchHistory::lower(mem::take(history));
    }

    /// Cancellation or recovery can close a parked turn after its execution checkpoint was saved.
    /// Rehydration takes that terminal decision from the owning session turn, so a child cannot resume
    /// merely because the earlier checkpoint still describes it as waiting.
    pub(super) fn restore_terminal_turn(tree: &mut StoredTreeSnapshot, status: Option<TurnStatus>) {
        let state = match status {
            Some(TurnStatus::Cancelled) => AgentState::Interrupted,
            Some(TurnStatus::Failed) => AgentState::Failed,
            _ => return,
        };
        for agent in &mut tree.agents {
            if matches!(agent.state, AgentState::Active(_)) {
                agent.state = state;
            }
        }
    }

    pub(crate) async fn new(
        identity: SessionTurnIdentity,
        handler: AgentSessionHandler,
        agents: impl Iterator<Item = (AgentTurnKey, Option<String>)>,
    ) -> ExecutorResult<Self> {
        let mut ids = HashMap::new();
        ids.insert(AgentIdentity::root(), identity.agent_id.clone());
        let mut active: HashMap<String, SessionTurn> = handler
            .store
            .active_subagents(&identity.session_id)
            .await?
            .into_iter()
            .filter_map(|turn| turn.subagent_id.clone().map(|id| (id, turn)))
            .collect();
        let mut turns = HashMap::new();
        for (key, public_id) in agents.filter(|(key, _)| !key.agent.is_root()) {
            let id = public_id.ok_or_else(|| {
                ExecutorError::InvalidRequest("stored session subagent has no public identity".into())
            })?;
            if let Some(turn) = active.remove(&id) {
                turns.insert(key.clone(), turn);
            }
            ids.insert(key.agent, id);
        }
        Ok(Self {
            identity,
            handler,
            agents: ids,
            turns,
            items: HashMap::new(),
            calls: HashMap::new(),
            tool_outputs: HashMap::new(),
        })
    }

    pub(crate) async fn created(
        &mut self,
        parent: &AgentIdentity,
        child: &AgentTurnKey,
        name: String,
    ) -> ExecutorResult<SessionSubagent> {
        let id = uuid7_str("subagent_");
        self.agents.insert(child.agent.clone(), id.clone());
        let subagent = SessionSubagent {
            id,
            object: "agent.session.subagent".into(),
            session_id: self.identity.session_id.clone(),
            name: Some(name),
            instructions: None,
            parent_agent_id: self.agents[parent].clone(),
            status: SubagentStatus::Active,
            opened_at: utcnow_str(),
            closed_at: None,
            usage: None,
        };
        self.start_turn(child.clone(), Some(&subagent)).await?;
        Ok(subagent)
    }

    pub(crate) fn start_call(
        &mut self,
        caller: &AgentIdentity,
        command: &AgentCommand,
        target: Option<&AgentIdentity>,
        id: &str,
        model: &str,
        effort: Option<&str>,
    ) -> Option<OutputItem> {
        let sender = self.agents[caller].clone();
        let recipient = target.and_then(|target| self.agents.get(target)).cloned();
        let agent = Some(attribution(caller));
        let status = GatewayCallStatus::InProgress;
        let item = match command {
            AgentCommand::Spawn(_) => OutputItem::CreateSubagentCall(AgentSessionCall {
                id: id.into(),
                status,
                agent,
                parameters: CreateSubagent {
                    agent_id: sender,
                    model: Some(model.into()),
                    reasoning_effort: effort.map(str::to_owned),
                    content: Vec::new(),
                },
            }),
            AgentCommand::Send(_) | AgentCommand::Followup(_) => OutputItem::SendSubagentInputCall(AgentSessionCall {
                id: id.into(),
                status,
                agent,
                parameters: SendSubagentInput {
                    sender_agent_id: sender,
                    recipient_agent_id: recipient?,
                    content: Vec::new(),
                },
            }),
            AgentCommand::Wait(_) => OutputItem::WaitForSubagentsCall(AgentSessionCall {
                id: id.into(),
                status,
                agent,
                parameters: WaitForSubagents {
                    sender_agent_id: sender,
                    recipient_agent_ids: Vec::new(),
                },
            }),
            AgentCommand::Interrupt(_) => OutputItem::InterruptSubagentCall(AgentSessionCall {
                id: id.into(),
                status,
                agent,
                parameters: InterruptSubagent {
                    sender_agent_id: sender,
                    recipient_agent_id: recipient?,
                },
            }),
            AgentCommand::List(_) => return None,
        };
        Some(item)
    }

    pub(crate) fn finish_call(
        &mut self,
        id: &str,
        failed: bool,
        items: &mut BTreeMap<usize, OutputItem>,
    ) -> Option<OutputItem> {
        let index = self.calls.remove(id)?;
        let mut item = items.remove(&index)?;
        let status = if failed {
            GatewayCallStatus::Failed
        } else {
            GatewayCallStatus::Completed
        };
        match &mut item {
            OutputItem::CreateSubagentCall(call) => call.status = status,
            OutputItem::SendSubagentInputCall(call) => call.status = status,
            OutputItem::WaitForSubagentsCall(call) => call.status = status,
            OutputItem::InterruptSubagentCall(call) => call.status = status,
            _ => unreachable!("only session coordination calls are retained"),
        }
        Some(item)
    }

    pub(crate) fn call_pending(&self, id: &str) -> bool {
        self.calls.contains_key(id)
    }

    /// Cancellation leaves unfinished coordination items out of public history.
    pub(crate) fn cancel_call(&mut self, id: &str, items: &mut BTreeMap<usize, OutputItem>) {
        if let Some(index) = self.calls.remove(id) {
            items.remove(&index);
        }
    }

    pub(crate) fn item(&mut self, item: &OutputItem, index: usize, turn: AgentTurnKey) {
        if call_started(item)
            && let Some(id) = item.id()
        {
            self.calls.insert(id.into(), index);
        }
        if !turn.agent.is_root() {
            self.items.entry(turn).or_default().insert(index);
        }
    }

    async fn start_turn(&mut self, key: AgentTurnKey, subagent: Option<&SessionSubagent>) -> ExecutorResult<()> {
        let now = utcnow_str();
        let turn = SessionTurn {
            id: uuid7_str("turn_"),
            object: "agent.session.turn".into(),
            session_id: self.identity.session_id.clone(),
            agent_id: self.identity.agent_id.clone(),
            subagent_id: Some(self.agents[&key.agent].clone()),
            status: TurnStatus::InProgress,
            created_at: now,
            started_at: Some(now),
            completed_at: None,
            error: None,
            usage: None,
            prompt_cache_options: None,
        };
        self.handler
            .store
            .start_subagent(&self.identity.tenant_id, &self.identity.turn_id, &turn, subagent)
            .await?;
        self.turns.insert(key, turn);
        Ok(())
    }

    pub(crate) fn usage(&mut self, key: &AgentTurnKey, usage: Option<ResponseUsage>) {
        if let Some(turn) = self.turns.get_mut(key)
            && let Some(usage) = usage
        {
            turn.usage = Some(turn.usage.unwrap_or_default().saturating_add(usage));
        }
    }

    pub(crate) fn settled(&mut self, key: &AgentTurnKey, completion: &AgentCompletion) {
        if let Some(turn) = self.turns.get_mut(key) {
            turn.completed_at = Some(utcnow_str());
            turn.status = match completion {
                AgentCompletion::Finished(_) => TurnStatus::Completed,
                AgentCompletion::Interrupted => TurnStatus::Cancelled,
                AgentCompletion::Failed(_) => {
                    turn.error = Some(TurnError {
                        code: "server_error".into(),
                        message: "Session execution failed.".into(),
                    });
                    TurnStatus::Failed
                }
            };
        }
    }

    pub(crate) fn record_tool_outputs(&mut self, turn: AgentTurnKey, items: Vec<InOutItem>) {
        if !items.is_empty() {
            self.tool_outputs.entry(turn).or_default().extend(items);
        }
    }

    /// Publish completed child turns independently; root persistence still owns the coordinator checkpoint.
    pub(crate) async fn synchronize(
        &mut self,
        registry: &AgentRegistry,
        items: &mut BTreeMap<usize, OutputItem>,
        failures: &HashMap<String, String>,
    ) -> ExecutorResult<()> {
        for agent in registry.agents().filter(|agent| !agent.identity.is_root()) {
            let key = AgentTurnKey {
                agent: agent.identity.clone(),
                turn: agent.turn,
            };
            if !self.turns.contains_key(&key) && matches!(agent.state, AgentState::Active(_)) {
                self.start_turn(key, None).await?;
            }
        }
        let finished = self
            .turns
            .iter()
            .filter_map(|(key, turn)| {
                if turn.completed_at.is_some() {
                    return Some((key.clone(), turn.status));
                }
                let current = registry.get(&key.agent)?;
                if current.turn == key.turn && matches!(current.state, AgentState::Active(_)) {
                    return None;
                }
                let status = match current.state {
                    AgentState::Failed => TurnStatus::Failed,
                    AgentState::Interrupted => TurnStatus::Cancelled,
                    _ => TurnStatus::Completed,
                };
                Some((key.clone(), status))
            })
            .collect::<Vec<_>>();
        for (key, status) in finished {
            let mut turn = self.turns.remove(&key).expect("finished turn exists");
            turn.status = status;
            turn.completed_at.get_or_insert_with(utcnow_str);
            self.persist(&key, &turn, items, failures).await?;
        }
        Ok(())
    }

    /// Publish root calls as soon as it parks, while child tasks keep running in the shared coordinator.
    pub(crate) async fn require_action(
        &mut self,
        items: &mut BTreeMap<usize, OutputItem>,
        mut output: Vec<InOutItem>,
        failures: &HashMap<String, String>,
        pending: &PendingClientCalls,
        tree: StoredTreeSnapshot,
        channel: Arc<SessionChannel>,
    ) -> SessionResult<()> {
        let turn = self.handler.execution_turn(&self.identity).await?;
        let indexes: Vec<_> = items
            .iter()
            // Unfinished calls still belong to the coordinator until it publishes their completion.
            .filter(|(_, item)| !call_started(item))
            .filter_map(|(index, item)| {
                item.agent()
                    .is_some_and(|agent| agent.agent_name == "/root")
                    .then_some(*index)
            })
            .collect();
        output.extend(
            indexes
                .into_iter()
                .filter_map(|index| items.remove(&index))
                .map(InOutItem::Output),
        );
        let output = AgentSessionHandler::session_items(output, &turn.id, failures)?;
        let calls: BTreeSet<_> = pending
            .awaiting_outputs()
            .map(|call| execution_id(call.call_id.as_str()))
            .collect();
        let actions = output
            .iter()
            .filter_map(|item| item.as_ref().left().and_then(SessionItem::required_action))
            .filter(|action| match action {
                RequiredAction::FunctionCall { call_id, .. } => calls.contains(call_id),
            })
            .collect();
        let metadata = ResponseMetadata {
            multi_agent_tree: Some(tree),
            ..ResponseMetadata::default()
        };
        self.handler
            .store
            .persist(&self.identity, &turn, &output, Some(&metadata))
            .await?;
        let session = self
            .handler
            .set_status(
                &self.identity.tenant_id,
                &turn,
                SessionStatus::RequiresAction,
                actions,
                None,
            )
            .await?;
        channel.emit(SessionEventData::RequiresAction { session })?;
        Ok(())
    }

    /// Apply admitted input through the same durable path as single-agent Sessions.
    pub(crate) async fn client_input(
        &self,
        channel: Arc<SessionChannel>,
        calls: &PendingClientCalls,
    ) -> SessionResult<Vec<InOutItem>> {
        let mut session = self
            .handler
            .current(&self.identity.tenant_id, &self.identity.session_id)
            .await?
            .0;
        let turn = self.handler.execution_turn(&self.identity).await?;
        let pending = self
            .handler
            .apply_pending(&self.identity.tenant_id, &mut session, &turn, &channel)
            .await?;
        if !pending.items.is_empty() && session.required_actions.is_empty() {
            let session = self
                .handler
                .set_status(
                    &self.identity.tenant_id,
                    &turn,
                    SessionStatus::InProgress,
                    Vec::new(),
                    None,
                )
                .await?;
            channel.emit(SessionEventData::InProgress { session })?;
        }
        let mut items: Vec<_> = pending.items.into_iter().map(|item| item.data).collect();
        if !items.is_empty() {
            let calls: HashMap<_, _> = calls
                .awaiting_outputs()
                .map(|call| (execution_id(call.call_id.as_str()), call.call_id.as_str()))
                .collect();
            SessionItem::rebind_call_outputs(&mut items, &calls);
        }
        Ok(items)
    }

    /// Park unfinished child output with its own turn before the root checkpoint is committed.
    pub(crate) async fn checkpoint(
        mut self,
        items: &mut BTreeMap<usize, OutputItem>,
        failures: &HashMap<String, String>,
    ) -> ExecutorResult<()> {
        for (key, turn) in mem::take(&mut self.turns) {
            self.persist(&key, &turn, items, failures).await?;
        }
        Ok(())
    }

    async fn persist(
        &mut self,
        key: &AgentTurnKey,
        turn: &SessionTurn,
        items: &mut BTreeMap<usize, OutputItem>,
        failures: &HashMap<String, String>,
    ) -> ExecutorResult<()> {
        let mut output = self.tool_outputs.remove(key).unwrap_or_default();
        output.extend(
            self.items
                .remove(key)
                .unwrap_or_default()
                .into_iter()
                .filter_map(|index| items.remove(&index).map(InOutItem::Output)),
        );
        let output = AgentSessionHandler::session_items(output, &turn.id, failures)?;
        self.handler.store.persist(&self.identity, turn, &output, None).await?;
        Ok(())
    }
}

pub(crate) fn call_started(item: &OutputItem) -> bool {
    match item {
        OutputItem::CreateSubagentCall(call) => call.status == GatewayCallStatus::InProgress,
        OutputItem::SendSubagentInputCall(call) => call.status == GatewayCallStatus::InProgress,
        OutputItem::WaitForSubagentsCall(call) => call.status == GatewayCallStatus::InProgress,
        OutputItem::InterruptSubagentCall(call) => call.status == GatewayCallStatus::InProgress,
        _ => false,
    }
}
