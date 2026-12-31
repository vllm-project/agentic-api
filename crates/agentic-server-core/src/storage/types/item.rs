//! Conversion between stored item rows and history items.
//!
//! This is the only place item JSON is read or written. `items.data` holds the item exactly as serde writes it, and
//! `items.metadata` holds its [`ItemMetadata`].

use std::convert::TryFrom;
use std::ops::Not;

use serde::{Deserialize, Serialize};

use crate::storage::models::Item as StorageDbItem;
use crate::storage::{StorageError, StoreResult};
use crate::types::agent_sessions::SessionItem;
use crate::types::io::{ApplyInclude, InOutItem, InputItem, ItemInclude, OutputItem};
use crate::utils::common::{utcnow_str, uuid7_str};

/// Item kind (input vs output). Both shapes share item types, so the kind is recorded beside the item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemKind {
    Input,
    Output,
}

/// Storage metadata kept in `items.metadata`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemMetadata {
    pub kind: ItemKind,
}

impl TryFrom<&str> for ItemMetadata {
    type Error = StorageError;
    fn try_from(value: &str) -> StoreResult<Self> {
        serde_json::from_str(value).map_err(|_| StorageError::Validation("invalid item metadata".into()))
    }
}

/// `items.metadata` of an Agents session row. A function call or result that failed also records the failure and
/// its error, if any; every other row stores only its kind, as the shared codec does.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionItemMetadata {
    pub kind: ItemKind,
    #[serde(default, skip_serializing_if = "Not::not")]
    pub failed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_error: Option<String>,
}

impl TryFrom<&str> for SessionItemMetadata {
    type Error = StorageError;
    fn try_from(value: &str) -> StoreResult<Self> {
        serde_json::from_str(value).map_err(|_| StorageError::Validation("invalid session item metadata".into()))
    }
}

impl TryFrom<&SessionItemMetadata> for String {
    type Error = StorageError;
    fn try_from(metadata: &SessionItemMetadata) -> StoreResult<Self> {
        Ok(serde_json::to_string(metadata)?)
    }
}

/// Decode a stored row. A row whose metadata or data does not decode is invalid history; errors never include
/// stored content.
impl TryFrom<&StorageDbItem> for InOutItem {
    type Error = StorageError;

    fn try_from(row: &StorageDbItem) -> Result<Self, Self::Error> {
        let invalid = |_| StorageError::InvalidHistoryItem {
            item_id: row.id.clone(),
        };
        let metadata: ItemMetadata = serde_json::from_str(&row.metadata).map_err(invalid)?;
        match metadata.kind {
            ItemKind::Input => serde_json::from_str(&row.data).map(Self::Input),
            ItemKind::Output => serde_json::from_str(&row.data).map(Self::Output),
        }
        .map_err(invalid)
    }
}

/// Decode a row as the public item returned by the Conversations and input-items APIs.
///
/// # Errors
/// Returns [`StorageError::InvalidHistoryItem`] when the row cannot be decoded.
pub(in crate::storage) fn decode_public(row: &StorageDbItem) -> StoreResult<InOutItem> {
    Ok(InOutItem::try_from(row)?.into_public(row.public_id.clone()))
}

/// Encode an item as a new row: a fresh row ID, its public ID (generated with the item's prefix when it has none),
/// its data and its metadata. `create_in_tx` assigns conversation membership, sequence and tenant.
///
/// # Errors
/// Returns [`StorageError::Validation`] for an empty ID, or a serialization error.
pub(in crate::storage) fn encode(item: &InOutItem) -> StoreResult<StorageDbItem> {
    // Persist the complete public item, independently of the request's presentation selection.
    let mut expanded;
    let item = if matches!(
        item,
        InOutItem::Input(InputItem::FileSearchCall(_)) | InOutItem::Output(OutputItem::FileSearchCall(_))
    ) || matches!(item, InOutItem::Input(InputItem::ComputerCallOutput(output)) if output.omit_image_url)
    {
        expanded = item.clone();
        expanded.apply_include(&[
            ItemInclude::FileSearchCallResults,
            ItemInclude::ComputerCallOutputImageUrl,
        ]);
        &expanded
    } else {
        item
    };
    let public_id = match item.id() {
        Some("") => return Err(StorageError::Validation("item id cannot be an empty string".to_owned())),
        Some(id) => id.to_owned(),
        None => item.minted_id(),
    };
    let (data, kind) = match item {
        InOutItem::Input(input) => (serde_json::to_string(input)?, ItemKind::Input),
        InOutItem::Output(output) => (serde_json::to_string(output)?, ItemKind::Output),
    };
    Ok(StorageDbItem {
        id: uuid7_str("item_"),
        public_id,
        metadata: serde_json::to_string(&ItemMetadata { kind })?,
        data,
        created_at: utcnow_str(),
        conversation_id: None,
        seq: None,
        session_id: None,
        turn_id: None,
        agent_id: None,
        session_visibility: None,
        session_input_state: None,
        session_input_id: None,
        note_path: None,
        note_revision: None,
        tenant_id: None,
    })
}

/// A session row stores its item like any other row, with [`SessionItemMetadata`] as its metadata.
pub(in crate::storage) fn encode_session(item: &SessionItem) -> StoreResult<StorageDbItem> {
    let mut row = encode(&item.data)?;
    row.public_id.clone_from(&item.id);
    let output = matches!(item.data, InOutItem::Output(_));
    row.metadata = String::try_from(&SessionItemMetadata {
        kind: if output { ItemKind::Output } else { ItemKind::Input },
        failed: item.failed,
        tool_error: item.tool_error.clone(),
    })?;
    row.session_visibility = Some(if output { "pending" } else { "published" }.into());
    Ok(row)
}

impl TryFrom<&StorageDbItem> for SessionItem {
    type Error = StorageError;
    fn try_from(row: &StorageDbItem) -> StoreResult<Self> {
        let metadata = SessionItemMetadata::try_from(row.metadata.as_str())?;
        Ok(Self {
            id: row.public_id.clone(),
            turn_id: row.turn_id.clone().ok_or_else(|| StorageError::InvalidHistoryItem {
                item_id: row.id.clone(),
            })?,
            data: decode_public(row)?,
            failed: metadata.failed,
            tool_error: metadata.tool_error,
        })
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::types::event::MessageStatus;
    use crate::types::io::{
        FunctionToolCall, InputItem, InputMessage, InputMessageContent, OutputItem, ReasoningOutput,
        ReasoningTextContent,
    };

    /// The row `create_in_tx` stores for an item.
    fn stored_row(item: &InOutItem) -> StorageDbItem {
        StorageDbItem {
            id: "item_row".to_owned(),
            ..encode(item).expect("encode item")
        }
    }

    fn stored(value: Value) -> InOutItem {
        serde_json::from_value(value).unwrap()
    }

    fn round_trip(item: &InOutItem) -> InOutItem {
        InOutItem::try_from(&stored_row(item)).expect("decode stored item")
    }

    #[test]
    fn encoding_records_the_kind_and_plain_item_data() {
        let item = InOutItem::Input(InputItem::Message(InputMessage {
            role: "user".to_owned(),
            content: InputMessageContent::Text("test".to_owned()),
            ..Default::default()
        }));
        let row = encode(&item).expect("encode item");
        assert!(row.id.starts_with("item_"));
        assert!(row.public_id.starts_with("msg_"));
        assert_eq!(
            serde_json::from_str::<Value>(&row.metadata).unwrap(),
            json!({"kind": "input"})
        );
        let data: Value = serde_json::from_str(&row.data).unwrap();
        assert_eq!(data, json!({"type": "message", "role": "user", "content": "test"}));
    }

    #[test]
    fn encoding_keeps_supplied_ids_and_rejects_empty_ids() {
        let row = encode(&stored(
            json!({"type":"message", "id":"msg_keep", "role":"user", "content":"x"}),
        ))
        .unwrap();
        assert_eq!(row.public_id, "msg_keep");
        let error = encode(&stored(
            json!({"type":"message", "id":"", "role":"user", "content":"x"}),
        ))
        .unwrap_err();
        assert!(error.is_validation());
    }

    #[test]
    fn computer_screenshot_is_stored_whole_and_listed_by_include() {
        let screenshot =
            json!({"type": "computer_screenshot", "image_url": "data:image/png;base64,AA==", "detail": "original"});
        let mut item =
            stored(json!({"type": "computer_call_output", "id": "cuo_1", "call_id": "call_1", "output": screenshot}));
        // A listing without the include omits the image, as the provider lists it.
        item.apply_include(&[]);
        let listed = serde_json::to_value(&item).unwrap();
        assert_eq!(
            listed["output"],
            json!({"type": "computer_screenshot", "file_id": null, "image_url": null, "detail": "original"})
        );
        // Presentation never reaches storage: the stored row keeps the screenshot.
        let row: Value = serde_json::from_str(&stored_row(&item).data).unwrap();
        assert_eq!(row["output"], screenshot);
        item.apply_include(&[ItemInclude::ComputerCallOutputImageUrl]);
        assert_eq!(serde_json::to_value(&item).unwrap()["output"], screenshot);
    }

    #[test]
    fn reasoning_round_trips() {
        let mut reasoning = ReasoningOutput::new("rs_1");
        reasoning.content.extend([
            ReasoningTextContent::new("first thought"),
            ReasoningTextContent::new("second thought"),
        ]);
        reasoning
            .summary
            .push(crate::types::ReasoningSummaryContent::new("concise summary"));
        reasoning.encrypted_content = Some(crate::types::OpaqueReasoning::try_from("opaque".to_owned()).unwrap());
        reasoning.status = Some(crate::types::ReasoningStatus::Completed);
        let item = InOutItem::Output(OutputItem::Reasoning(reasoning));
        assert_eq!(round_trip(&item), item);
    }

    #[test]
    fn output_items_keep_their_kind() {
        let call = InOutItem::Output(OutputItem::FunctionCall(FunctionToolCall {
            async_execution: false,
            agent: None,
            id: "fc_1".to_owned(),
            call_id: "call_1".to_owned(),
            name: "run".to_owned(),
            namespace: Some("mcp__shell".to_owned()),
            arguments: "{\"cmd\":\"pwd\"}".to_owned(),
            status: MessageStatus::Completed,
        }));
        let shell = InOutItem::Output(
            serde_json::from_value(json!({
                "type": "shell_call",
                "id": "sh_1",
                "call_id": "call_shell",
                "action": {"commands": ["pwd"], "timeout_ms": 1_000, "max_output_length": 4_096},
                "status": "completed"
            }))
            .expect("shell output item"),
        );
        for item in [call, shell, InOutItem::Output(OutputItem::Unknown)] {
            assert_eq!(round_trip(&item), item);
        }
    }

    #[test]
    fn submitted_gateway_calls_remain_inputs() {
        for wire in [
            json!({"type":"web_search_call", "id":"ws_1", "status":"completed", "action":{"type":"search", "query":"weather"}}),
            json!({"type":"mcp_call", "id":"mcp_1", "server_label":"weather", "name":"forecast", "arguments":"{}", "output":"sunny"}),
        ] {
            let input = stored(wire);
            assert!(matches!(input, InOutItem::Input(_)));
            assert_eq!(round_trip(&input), input);
        }
    }

    #[test]
    fn rows_with_malformed_metadata_or_data_are_invalid() {
        let mut row = stored_row(&stored(json!({"type":"message", "role":"user", "content":"x"})));
        row.metadata = r#"{"kind":"unknown"}"#.to_owned();
        assert!(matches!(
            InOutItem::try_from(&row),
            Err(StorageError::InvalidHistoryItem { .. })
        ));
        row.metadata = r#"{"kind":"input"}"#.to_owned();
        row.data = "not json".to_owned();
        assert!(matches!(
            InOutItem::try_from(&row),
            Err(StorageError::InvalidHistoryItem { item_id }) if item_id == "item_row"
        ));
    }

    #[test]
    fn public_decoding_uses_the_row_public_identity() {
        let mut row = stored_row(&stored(json!({"type":"message", "role":"user", "content":"hello"})));
        row.public_id = "msg_public".to_owned();
        assert_eq!(decode_public(&row).unwrap().id(), Some("msg_public"));
    }
}
