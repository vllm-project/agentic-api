//! Typed state and conversions for persisted Messages thread checkpoints.

use super::StorageError;
use crate::storage::models::message_thread::MessageThread;
use crate::types::messages::thread::MessageThreadCheckpoint;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageThreadState {
    Ready,
    InFlight,
    Consumed,
}

impl TryFrom<String> for MessageThreadState {
    type Error = StorageError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        match value.as_str() {
            "ready" => Ok(Self::Ready),
            "in_flight" => Ok(Self::InFlight),
            "consumed" => Ok(Self::Consumed),
            _ => Err(StorageError::Validation(
                "invalid stored Messages thread state".to_owned(),
            )),
        }
    }
}

/// Typed persisted Messages thread record returned by `storage::messages::MessageThreadStore`.
#[derive(Debug)]
pub(crate) struct StoredMessageThread {
    pub state: MessageThreadState,
    pub lease_until: i64,
    pub checkpoint: Option<MessageThreadCheckpoint>,
}

impl TryFrom<MessageThread> for StoredMessageThread {
    type Error = StorageError;

    fn try_from(row: MessageThread) -> Result<Self, Self::Error> {
        let checkpoint = row
            .checkpoint
            .as_deref()
            .map(serde_json::from_str)
            .transpose()
            .map_err(StorageError::Serialization)?;
        Ok(Self {
            state: row.state,
            lease_until: row.lease_until,
            checkpoint,
        })
    }
}

/// Validated serialized form of a [`MessageThreadCheckpoint`] owned by `storage/types`.
#[derive(Debug, Clone)]
pub(crate) struct EncodedMessageThreadCheckpoint(String);

impl EncodedMessageThreadCheckpoint {
    #[must_use]
    pub(crate) fn byte_len(&self) -> usize {
        self.0.len()
    }

    #[must_use]
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<&MessageThreadCheckpoint> for EncodedMessageThreadCheckpoint {
    type Error = StorageError;

    fn try_from(checkpoint: &MessageThreadCheckpoint) -> Result<Self, Self::Error> {
        serde_json::to_string(checkpoint)
            .map(Self)
            .map_err(StorageError::Serialization)
    }
}
