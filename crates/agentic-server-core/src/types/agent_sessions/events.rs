//! Typed output and input events for the managed Sessions protocol.

use serde::{Deserialize, Serialize};

use super::message::SessionMessage;
use super::{SessionContent, SessionItem, SessionResource, SessionTurn};
use crate::types::io::ResponseUsage;
use crate::types::io::input::ToolCallOutput;
use crate::types::io::reasoning::ReasoningSummaryContent;
use crate::utils::common::uuid7_str;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct SessionEvent {
    pub event_id: String,
    #[serde(flatten)]
    pub data: SessionEventData,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(tag = "type")]
pub enum SessionEventData {
    #[serde(rename = "agent.session.created")]
    Created { session: SessionResource },
    #[serde(rename = "agent.session.in_progress")]
    InProgress { session: SessionResource },
    #[serde(rename = "agent.session.idle")]
    Idle { session: SessionResource },
    #[serde(rename = "agent.session.requires_action")]
    RequiresAction { session: SessionResource },
    #[serde(rename = "agent.session.turn.created")]
    TurnCreated {
        session_id: String,
        turn_id: String,
        turn: SessionTurn,
    },
    #[serde(rename = "agent.session.turn.in_progress")]
    TurnInProgress {
        session_id: String,
        turn_id: String,
        turn: SessionTurn,
    },
    #[serde(rename = "agent.session.turn.completed")]
    TurnCompleted {
        session_id: String,
        turn_id: String,
        turn: SessionTurn,
        usage: Option<ResponseUsage>,
    },
    #[serde(rename = "agent.session.turn.failed")]
    TurnFailed {
        session_id: String,
        turn_id: String,
        turn: SessionTurn,
    },
    #[serde(rename = "agent.session.turn.cancelled")]
    TurnCancelled {
        session_id: String,
        turn_id: String,
        turn: SessionTurn,
    },
    #[serde(rename = "agent.session.turn.item.added")]
    ItemAdded {
        session_id: String,
        turn_id: String,
        output_index: Option<u32>,
        item: SessionItem,
    },
    #[serde(rename = "agent.session.turn.item.done")]
    ItemDone {
        session_id: String,
        turn_id: String,
        output_index: Option<u32>,
        item: SessionItem,
    },
    #[serde(rename = "agent.session.turn.content_part.added")]
    ContentAdded {
        session_id: String,
        turn_id: String,
        item_id: String,
        output_index: u32,
        content_index: u32,
        part: SessionContent,
    },
    #[serde(rename = "agent.session.turn.content_part.done")]
    ContentDone {
        session_id: String,
        turn_id: String,
        item_id: String,
        output_index: u32,
        content_index: u32,
        part: SessionContent,
    },
    #[serde(rename = "agent.session.turn.reasoning_summary_text.delta")]
    SummaryDelta {
        session_id: String,
        turn_id: String,
        item_id: String,
        output_index: u32,
        summary_index: u32,
        delta: String,
    },
    #[serde(rename = "agent.session.turn.reasoning_summary_text.done")]
    SummaryDone {
        session_id: String,
        turn_id: String,
        item_id: String,
        output_index: u32,
        summary_index: u32,
        text: String,
    },
    #[serde(rename = "agent.session.turn.reasoning_summary_part.added")]
    SummaryPartAdded {
        session_id: String,
        turn_id: String,
        item_id: String,
        output_index: u32,
        summary_index: u32,
        part: ReasoningSummaryContent,
    },
    #[serde(rename = "agent.session.turn.reasoning_summary_part.done")]
    SummaryPartDone {
        session_id: String,
        turn_id: String,
        item_id: String,
        output_index: u32,
        summary_index: u32,
        part: ReasoningSummaryContent,
    },
    #[serde(rename = "agent.session.turn.output_text.delta")]
    TextDelta {
        session_id: String,
        turn_id: String,
        item_id: String,
        output_index: u32,
        content_index: u32,
        delta: String,
    },
    #[serde(rename = "agent.session.turn.output_text.done")]
    TextDone {
        session_id: String,
        turn_id: String,
        item_id: String,
        output_index: u32,
        content_index: u32,
        text: String,
    },
}

impl SessionEvent {
    #[must_use]
    pub fn new(data: SessionEventData) -> Self {
        Self {
            event_id: uuid7_str("evt_"),
            data,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct CreateSessionEvents {
    pub events: Vec<SessionInputEvent>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(tag = "type")]
pub enum SessionInputEvent {
    #[serde(rename = "agent.session.input.message")]
    Message { input: Vec<SessionMessage> },
    #[serde(rename = "agent.session.input.cancel")]
    Cancel,
    #[serde(rename = "agent.session.input.tool_result")]
    ToolResult {
        call_id: String,
        turn_id: String,
        success: bool,
        output: Option<ToolCallOutput>,
        error: Option<String>,
    },
}

impl SessionEventData {
    #[must_use]
    pub fn event_type(&self) -> &'static str {
        match self {
            Self::SummaryDelta { .. } => "agent.session.turn.reasoning_summary_text.delta",
            Self::SummaryDone { .. } => "agent.session.turn.reasoning_summary_text.done",
            Self::SummaryPartAdded { .. } => "agent.session.turn.reasoning_summary_part.added",
            Self::SummaryPartDone { .. } => "agent.session.turn.reasoning_summary_part.done",
            Self::Created { .. } => "agent.session.created",
            Self::InProgress { .. } => "agent.session.in_progress",
            Self::Idle { .. } => "agent.session.idle",
            Self::RequiresAction { .. } => "agent.session.requires_action",
            Self::TurnCreated { .. } => "agent.session.turn.created",
            Self::TurnInProgress { .. } => "agent.session.turn.in_progress",
            Self::TurnCompleted { .. } => "agent.session.turn.completed",
            Self::TurnFailed { .. } => "agent.session.turn.failed",
            Self::TurnCancelled { .. } => "agent.session.turn.cancelled",
            Self::ItemAdded { .. } => "agent.session.turn.item.added",
            Self::ItemDone { .. } => "agent.session.turn.item.done",
            Self::ContentAdded { .. } => "agent.session.turn.content_part.added",
            Self::ContentDone { .. } => "agent.session.turn.content_part.done",
            Self::TextDelta { .. } => "agent.session.turn.output_text.delta",
            Self::TextDone { .. } => "agent.session.turn.output_text.done",
        }
    }
}
