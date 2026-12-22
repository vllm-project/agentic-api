//! Initial context uses shared input items; only the trailing user input is session history.

use super::items::{SessionItem, SessionItemData};
use super::requests::{SessionInput, SessionRequestError};
use crate::types::event::MessageStatus;
use crate::types::io::input::InputMessageContent;
use crate::types::io::{InOutItem, InputItem, InputMessage};
use crate::utils::common::uuid7_str;

impl SessionInput {
    /// Split historical context from the initial user message, merging consecutive user messages.
    ///
    /// # Errors
    /// Returns an error for empty input, unsupported history items, or unsupported message content.
    pub fn into_initial(self, turn_id: &str) -> Result<(Vec<InOutItem>, Vec<SessionItem>), SessionRequestError> {
        let inputs = match self {
            Self::Text(text) => vec![InputItem::Message(InputMessage {
                role: "user".into(),
                content: InputMessageContent::Text(text),
                ..InputMessage::default()
            })],
            Self::Messages(items) => items,
            Self::Invalid(_) => return Err(SessionRequestError::invalid("Invalid initial input.", Some("input"))),
        };
        if inputs.is_empty() {
            return Err(SessionRequestError::invalid(
                "agent.session.input.message must include at least one content item",
                Some("input"),
            ));
        }
        for item in &inputs {
            if !matches!(
                item,
                InputItem::Message(_) | InputItem::FunctionCall(_) | InputItem::FunctionCallOutput(_)
            ) {
                return Err(SessionRequestError::invalid(
                    "This initial session history item is not supported.",
                    Some("input"),
                ));
            }
        }
        let split = inputs
            .iter()
            .rposition(|item| !matches!(item, InputItem::Message(message) if message.role == "user"))
            .map_or(0, |index| index + 1);
        let mut history: Vec<_> = inputs.into_iter().map(InOutItem::Input).collect();
        let mut content = Vec::new();
        for item in history.drain(split..) {
            if let InOutItem::Input(InputItem::Message(message)) = item {
                let item = SessionItem::from_message(message, turn_id)?;
                if let SessionItemData::Message { content: parts, .. } = item.data {
                    content.extend(parts);
                }
            }
        }
        let items = if content.is_empty() {
            Vec::new()
        } else {
            vec![SessionItem {
                id: uuid7_str("msg_"),
                turn_id: turn_id.into(),
                data: SessionItemData::Message {
                    role: "user".into(),
                    content,
                    status: MessageStatus::Completed,
                    phase: None,
                },
            }]
        };
        Ok((history, items))
    }
}
