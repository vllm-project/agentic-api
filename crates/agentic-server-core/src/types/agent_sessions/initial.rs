//! Initial context uses shared input items; only the trailing user input is session history.

use super::items::SessionItem;
use super::requests::{SessionInput, SessionRequestError};
use crate::types::event::MessageStatus;
use crate::types::io::input::InputMessageContent;
use crate::types::io::{InOutItem, InputItem, InputMessage};

impl SessionInput {
    /// Split historical context from the initial user message, merging consecutive user messages.
    ///
    /// # Errors
    /// Returns an error for empty input, unsupported history items, or unsupported message content.
    pub fn into_initial(self, turn_id: &str) -> Result<(Vec<InOutItem>, Vec<SessionItem>), SessionRequestError> {
        let inputs = match self {
            Self::Valid(input) => Vec::<InputItem>::from(input),
            Self::Invalid(_) => return Err(SessionRequestError::invalid("Invalid initial input.", Some("input"))),
        };
        if inputs.is_empty() {
            return Err(SessionRequestError::invalid(
                "agent.session.input.message must include at least one content item",
                Some("input"),
            ));
        }
        for (index, item) in inputs.iter().enumerate() {
            if matches!(item, InputItem::ItemReference { .. }) {
                let param = format!("input[{index}].role");
                return Err(SessionRequestError {
                    kind: "invalid_request_error".into(),
                    code: Some("missing_required_parameter".into()),
                    message: format!("Missing required parameter: '{param}'."),
                    param: Some(param),
                });
            }
            if matches!(item, InputItem::Message(message) if message.id.is_some()) {
                let param = format!("input[{index}].id");
                let mut error = SessionRequestError::invalid(format!("Unknown parameter: '{param}'."), Some(&param));
                error.code = Some("unknown_parameter".into());
                return Err(error);
            }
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
                if let InOutItem::Input(InputItem::Message(message)) = item.data
                    && let InputMessageContent::Parts(parts) = message.content
                {
                    content.extend(parts);
                }
            }
        }
        let items = if content.is_empty() {
            Vec::new()
        } else {
            vec![SessionItem::from_message(
                InputMessage {
                    role: "user".into(),
                    content: InputMessageContent::Parts(content),
                    status: Some(MessageStatus::Completed),
                    ..InputMessage::default()
                },
                turn_id,
            )?]
        };
        Ok((history, items))
    }
}
