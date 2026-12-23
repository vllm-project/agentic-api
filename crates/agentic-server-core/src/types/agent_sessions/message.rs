//! Session event messages retain missing fields until indexed protocol validation.

use super::requests::SessionRequestError;
use crate::types::RequestField;
use crate::types::io::InputMessage;
use crate::types::io::input::{InputMessageContent, InputMessageType};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct SessionMessage {
    #[serde(default, rename = "type")]
    #[cfg_attr(feature = "openapi", schema(value_type = String))]
    pub kind: InputMessageType,
    #[serde(default)]
    #[cfg_attr(feature = "openapi", schema(value_type = String, required = true))]
    pub role: RequestField<String>,
    pub content: InputMessageContent,
}

impl SessionMessage {
    /// # Errors
    /// Returns the indexed provider error for a missing role or unsupported content shape.
    pub fn into_input(self, event_index: usize, message_index: usize) -> Result<InputMessage, SessionRequestError> {
        let role_param = format!("events[{event_index}].input[{message_index}].role");
        let role = match self.role {
            RequestField::Missing => {
                return Err(SessionRequestError {
                    kind: "invalid_request_error".into(),
                    code: Some("missing_required_parameter".into()),
                    message: format!("Missing required parameter: '{role_param}'."),
                    param: Some(role_param),
                });
            }
            RequestField::Value(role) if role == "user" => role,
            RequestField::Null | RequestField::Value(_) => {
                return Err(SessionRequestError::invalid(
                    "Session messages require role='user'.",
                    Some(&role_param),
                ));
            }
        };
        if matches!(self.content, InputMessageContent::Text(_)) {
            let param = format!("events[{event_index}].input[{message_index}].content");
            return Err(SessionRequestError {
                kind: "invalid_request_error".into(),
                code: Some("invalid_type".into()),
                message: format!("Invalid type for '{param}': expected an array of objects, but got a string instead."),
                param: Some(param),
            });
        }
        Ok(InputMessage {
            kind: self.kind,
            role,
            content: self.content,
            ..InputMessage::default()
        })
    }
}
