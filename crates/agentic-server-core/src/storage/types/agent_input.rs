//! Accepted event messages and tool results become their existing client-facing item types once, at admission.

use std::collections::BTreeSet;

use crate::storage::{StorageError, StoreResult};
use crate::types::agent_sessions::{
    SessionItem,
    events::{CreateSessionEvents, SessionInputEvent},
};
use crate::utils::common::{deserialize_from_str, serialize_to_string};

pub(crate) fn keys(encoded: &str) -> StoreResult<BTreeSet<String>> {
    Ok(deserialize_from_str(encoded)?)
}
pub(crate) fn encode_keys(keys: &BTreeSet<String>) -> StoreResult<String> {
    Ok(serialize_to_string(keys)?)
}

pub(crate) fn accepted_items(events: &CreateSessionEvents, turn: &str) -> StoreResult<Vec<SessionItem>> {
    let mut items = Vec::new();
    for (event_index, event) in events.events.iter().cloned().enumerate() {
        match event {
            SessionInputEvent::Message { input } => {
                for (index, message) in input.into_iter().enumerate() {
                    let message = message
                        .into_input(event_index, index)
                        .map_err(|error| StorageError::Validation(error.to_string()))?;
                    items.push(
                        SessionItem::from_message(message, turn)
                            .map_err(|error| StorageError::Validation(error.to_string()))?,
                    );
                }
            }
            SessionInputEvent::ToolResult {
                call_id,
                turn_id,
                output,
                success,
                error,
            } => {
                items.push(
                    SessionItem::from_tool_result(call_id, turn_id, output, success, error)
                        .map_err(|error| StorageError::Validation(error.to_string()))?,
                );
            }
            SessionInputEvent::Cancel => {}
        }
    }
    Ok(items)
}
