//! Typed state of a persisted `Idempotency-Key` record.

use super::StorageError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdempotencyKeyState {
    InFlight,
    Completed,
}

impl TryFrom<String> for IdempotencyKeyState {
    type Error = StorageError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        match value.as_str() {
            "in_flight" => Ok(Self::InFlight),
            "completed" => Ok(Self::Completed),
            _ => Err(StorageError::Validation(
                "invalid stored idempotency key state".to_owned(),
            )),
        }
    }
}
