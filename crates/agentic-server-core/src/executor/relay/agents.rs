//! Multi-agent presentation: the response owner's relay projects each agent
//! round's local output indexes onto public ones before presenting its frames.
use super::{AgentRoundId, RelaySink, StreamRelay};
use crate::events::{EventFrame, SSEEventType};
use crate::executor::error::{ExecutorError, ExecutorResult};
use crate::executor::item_lifecycle::{item_done_frame, materialized_item_frames};
use crate::executor::multi_agent::collaboration::attribution;
use crate::types::agent::AgentIdentity;
use crate::types::agent_sessions::{SessionEventData, SessionTurnIdentity};
use crate::types::io::OutputItem;
use crate::utils::common::serialize_to_value;
use serde_json::Value;

impl StreamRelay {
    // Sessions forwards only root frames. Completed child hosted functions use subagent_item;
    // child coordination items retain storage order without partial client items.
    fn presents_agent(&self, agent: &str) -> bool {
        !matches!(self.sink, RelaySink::Session(_)) || agent == "/root"
    }

    pub(in crate::executor) fn session_identity(&self) -> Option<&SessionTurnIdentity> {
        match &self.sink {
            RelaySink::Session(presentation) => Some(&presentation.identity),
            _ => None,
        }
    }

    pub(in crate::executor) fn session_event(&self, event: SessionEventData) -> ExecutorResult<()> {
        if let RelaySink::Session(presentation) = &self.sink {
            presentation.event(event)?;
        }
        Ok(())
    }

    /// Begin a hosted item whose completion will arrive through `emit_agent_item`.
    pub(in crate::executor) async fn start_agent_item(&mut self, item: &OutputItem) -> ExecutorResult<usize> {
        let agent = item
            .agent()
            .ok_or_else(|| ExecutorError::StreamError("missing coordination attribution".into()))?;
        let id = item
            .id()
            .ok_or_else(|| ExecutorError::StreamError("missing coordination item ID".into()))?;
        let index = self.projection.start_item(&agent.agent_name, id)?;
        if self.is_live() && self.presents_agent(&agent.agent_name) {
            let mut frame = materialized_item_frames(item, index as u64)
                .next()
                .expect("an item has an added frame")?;
            frame.wire.agent = item.agent().cloned();
            self.emit_local(&mut frame).await?;
        }
        Ok(index)
    }

    pub(in crate::executor) fn has_live_agent_items(&self, agent: &AgentIdentity) -> bool {
        self.presents_agent(agent.as_str()) && self.projection.has_live_items(agent)
    }

    /// Whether this item has already started its public lifecycle and still needs completion.
    pub(in crate::executor) fn has_live_agent_item(&self, agent: &AgentIdentity, item: &OutputItem) -> bool {
        self.presents_agent(agent.as_str())
            && item
                .id()
                .is_some_and(|id| self.projection.contains_item(agent.as_str(), id))
    }

    pub(in crate::executor) async fn accept_agent_frame(
        &mut self,
        source: &AgentRoundId,
        mut frame: EventFrame,
    ) -> ExecutorResult<()> {
        if !self.presents_agent(source.agent.as_str()) {
            return Ok(());
        }
        if let Some(local) = frame.wire.output_index {
            let index = if frame.event_type == SSEEventType::OutputItemAdded {
                let item = frame
                    .wire
                    .rest
                    .get_mut("item")
                    .and_then(Value::as_object_mut)
                    .ok_or_else(|| ExecutorError::StreamError("missing translated output item".into()))?;
                let id = item
                    .get("id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| ExecutorError::StreamError("missing translated item ID".into()))?;
                let index = self.projection.added(source, local, id)?;
                item.insert(
                    "agent".into(),
                    serialize_to_value(&attribution(&source.agent)).map_err(ExecutorError::JsonError)?,
                );
                index
            } else {
                self.projection.index(source, local)?
            };
            frame.wire.output_index = Some(index as u64);
        }
        frame.wire.agent = Some(attribution(&source.agent));
        self.emit_local(&mut frame).await?;
        Ok(())
    }

    /// Complete an item through the relay. An item that agent frames already
    /// presented needs only `output_item.done`; one the coordinator created gets
    /// its full public lifecycle at a newly reserved index.
    pub(in crate::executor) async fn emit_agent_item(&mut self, item: &OutputItem) -> ExecutorResult<usize> {
        let presented = item
            .agent()
            .zip(item.id())
            .and_then(|(agent, id)| self.projection.take_item(&agent.agent_name, id));
        let index = presented.map_or_else(|| self.projection.reserve(), Ok)?;
        if !self.is_live()
            || item
                .agent()
                .is_some_and(|agent| !self.presents_agent(&agent.agent_name))
        {
            return Ok(index);
        }
        if presented.is_some() {
            let mut frame = item_done_frame(item, index as u64)?;
            frame.wire.agent = item.agent().cloned();
            self.emit_local(&mut frame).await?;
        } else {
            for frame in materialized_item_frames(item, index as u64) {
                let mut frame = frame?;
                frame.wire.agent = item.agent().cloned();
                self.emit_local(&mut frame).await?;
            }
        }
        Ok(index)
    }

    pub(in crate::executor) fn finish_agent_source(&mut self, source: &AgentRoundId) {
        self.projection.finish_source(source);
    }
}
