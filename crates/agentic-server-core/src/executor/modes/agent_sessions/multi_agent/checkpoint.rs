//! Publish session transcripts and their matching recovery state through the shared store.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::mem;
use std::sync::Arc;

use either::Either;

use super::{SessionAgentRun, call_started};
use crate::executor::error::ExecutorResult;
use crate::executor::modes::agent_sessions::runtime::SessionChannel;
use crate::executor::modes::agent_sessions::{AgentSessionHandler, SessionResult};
use crate::executor::multi_agent::PendingClientCalls;
use crate::storage::ResponseMetadata;
use crate::types::agent::{AgentIdentity, AgentTurnKey};
use crate::types::agent_sessions::items::execution_id;
use crate::types::agent_sessions::{
    RequiredAction, SessionEventData, SessionItem, SessionStatus, SessionTurn, SubagentTurnOutput,
};
use crate::types::agent_tree::StoredTreeSnapshot;
use crate::types::io::{InOutItem, OutputItem};

impl SessionAgentRun {
    /// Commit completed public output and its recovery tree while the coordinator remains live.
    pub(crate) async fn publish_checkpoint(
        &mut self,
        items: &mut BTreeMap<usize, OutputItem>,
        mut output: Vec<InOutItem>,
        failures: &HashMap<String, String>,
        tree: StoredTreeSnapshot,
    ) -> SessionResult<(SessionTurn, Vec<RequiredAction>)> {
        let turn = self.handler.execution_turn(&self.identity).await?;
        let root = AgentIdentity::root();
        let indexes: Vec<_> = items
            .iter()
            // Unfinished calls still belong to the coordinator until it publishes their completion.
            .filter(|(_, item)| !call_started(item))
            .filter_map(|(index, item)| {
                item.agent()
                    .is_some_and(|agent| agent.agent_name == root.as_str())
                    .then_some(*index)
            })
            .collect();
        output.extend(
            indexes
                .into_iter()
                .filter_map(|index| items.remove(&index))
                .map(InOutItem::Output),
        );
        let mut output = AgentSessionHandler::session_items(output, &turn.id, failures)?;
        // The same tree checkpoint retains model context at early and terminal publication.
        output.retain(Either::is_left);
        let subagents = self.checkpoint(items, failures)?;
        let actions = output
            .iter()
            .filter_map(|item| item.as_ref().left().and_then(SessionItem::required_action))
            .collect();
        let metadata = ResponseMetadata {
            multi_agent_tree: Some(tree),
            ..ResponseMetadata::default()
        };
        self.handler
            .store
            .persist(&self.identity, &turn, &output, &metadata, &subagents)
            .await?;
        Ok((turn, actions))
    }

    /// Publish root calls as soon as it parks, while child tasks keep running in the shared coordinator.
    pub(crate) async fn require_action(
        &mut self,
        items: &mut BTreeMap<usize, OutputItem>,
        output: Vec<InOutItem>,
        failures: &HashMap<String, String>,
        pending: &PendingClientCalls,
        tree: StoredTreeSnapshot,
        channel: Arc<SessionChannel>,
    ) -> SessionResult<()> {
        let (turn, mut actions) = self.publish_checkpoint(items, output, failures, tree).await?;
        let calls: BTreeSet<_> = pending
            .awaiting_outputs()
            .map(|call| execution_id(call.call_id.as_str()))
            .collect();
        actions.retain(|action| match action {
            RequiredAction::FunctionCall { call_id, .. } => calls.contains(call_id),
        });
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

    pub(crate) fn has_finished(&self) -> bool {
        !self.finished.is_empty()
    }

    /// Drain child output for the next root checkpoint, retaining live turns for continued execution.
    pub(crate) fn checkpoint(
        &mut self,
        items: &mut BTreeMap<usize, OutputItem>,
        failures: &HashMap<String, String>,
    ) -> ExecutorResult<Vec<SubagentTurnOutput>> {
        // Persistence owns a snapshot; active turns can still receive usage and completion afterward.
        let active: Vec<_> = self
            .turns
            .iter()
            .map(|(key, turn)| (key.clone(), turn.clone()))
            .collect();
        for (key, turn) in active {
            let output = self.output(&key, turn, items, failures)?;
            self.finished.push(output);
        }
        Ok(mem::take(&mut self.finished))
    }

    pub(super) fn output(
        &mut self,
        key: &AgentTurnKey,
        turn: SessionTurn,
        items: &mut BTreeMap<usize, OutputItem>,
        failures: &HashMap<String, String>,
    ) -> ExecutorResult<SubagentTurnOutput> {
        let mut output = self.tool_outputs.remove(key).unwrap_or_default();
        for index in self.items.remove(key).unwrap_or_default() {
            if items.get(&index).is_some_and(call_started) {
                // An early checkpoint must leave unfinished calls available to finish_call.
                self.items.entry(key.clone()).or_default().insert(index);
            } else if let Some(item) = items.remove(&index) {
                output.push(InOutItem::Output(item));
            }
        }
        let items = AgentSessionHandler::session_items(output, &turn.id, failures)?
            .into_iter()
            // Child inference context lives in the tree checkpoint; only its public transcript needs rows.
            .filter_map(Either::left)
            .collect();
        Ok(SubagentTurnOutput { turn, items })
    }
}
