//! Domain types for storage operations.

pub(crate) mod agent_input;
pub mod agent_session;
pub mod background;
pub mod conversation;
pub mod errors;
pub(crate) mod history_store;
pub mod item;
pub(crate) mod memory_note;
pub mod message_thread;
pub mod response;

pub use background::{BackgroundStatus, FinishedTurn, QueuedTurn, UnknownBackgroundStatus};
pub use conversation::{ConversationData, ConversationSnapshot};
pub use errors::{StorageError, StoreResult};
pub use item::{ItemKind, ItemMetadata};
pub use response::{ResponseCheckpoint, ResponseData, ResponseMetadata};
