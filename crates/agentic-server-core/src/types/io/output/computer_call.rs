//! Opening a native upstream `computer_call` from its `response.output_item.added` snapshot.

use super::{OutputItem, OutputItemPayloadError};
use crate::events::EventPayload;
use crate::types::io::ComputerCall;

impl TryFrom<&EventPayload> for ComputerCall {
    type Error = OutputItemPayloadError;

    fn try_from(payload: &EventPayload) -> Result<Self, Self::Error> {
        let EventPayload::OutputItemAdded {
            initial_item: Some(item),
            ..
        } = payload
        else {
            return Err(OutputItemPayloadError("expected OutputItemAdded payload".into()));
        };
        let OutputItem::ComputerCall(call) = item.as_ref() else {
            return Err(OutputItemPayloadError("expected initial computer item".into()));
        };
        Ok(call.clone())
    }
}
