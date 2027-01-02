//! Wire types for the opt-in Swarm API alpha mailbox example.
use serde::{Deserialize, Serialize};

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SendMessage {
    pub recipient: String,
    pub content: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClaimQuery {
    /// Only lease the queue head if it belongs to this broadcast.
    pub expected_broadcast_id: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Complete {
    /// Opaque lease receipt, distinct from the stable message ID.
    pub receipt: String,
    /// When present, the broker settles the request and publishes this linked reply atomically.
    pub reply: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Message {
    pub id: String,
    pub author: String,
    pub recipient: String,
    pub content: String,
    pub reply_to_message_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub broadcast_id: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Delivery {
    pub message: Message,
    pub receipt: String,
    pub expires_at_unix_seconds: i64,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Completed {
    pub message_id: String,
    pub reply_message_id: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    MessageQueued,
    DeliveryClaimed,
    DeliveryCompleted,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Event {
    pub id: i64,
    pub kind: EventKind,
    pub message_id: String,
    pub agent_id: String,
    pub attempt_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub broadcast_id: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct EventQuery {
    #[serde(default)]
    pub after: i64,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct EventPage {
    pub data: Vec<Event>,
    pub next_cursor: i64,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Broadcast {
    pub content: String,
}

#[derive(Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct BroadcastRecipient {
    pub recipient: String,
    pub message_id: String,
}

/// Immutable membership snapshot for a committed broadcast. No message body.
#[derive(Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct BroadcastReceipt {
    pub id: String,
    pub author: String,
    pub recipients: Vec<BroadcastRecipient>,
}
