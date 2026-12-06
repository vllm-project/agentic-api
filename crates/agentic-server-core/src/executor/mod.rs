//! Agentic executor.

pub mod accumulator;
pub mod background;
pub mod compaction;
pub mod engine;
pub mod error;
pub mod inference;
mod messages_connector;
pub mod messages_context;
pub mod messages_loop;
mod messages_request;
mod messages_round;
mod messages_server_tools;
pub mod messages_stream;
pub use modes::messages_threads;
mod messages_tools;
mod messages_usage;
pub mod modes;
pub mod multi_agent;
pub mod persist;
mod prepare;
pub mod rehydrate;
pub mod request;
pub mod session;
pub mod telemetry;
pub mod translate;

mod gateway;
pub mod gateway_accumulator;
mod item_lifecycle;
mod pending_calls;
mod pipeline;
mod relay;
mod response_budget;
mod upstream;

pub use background::{BACKGROUND_FOLLOW_UP, BackgroundError, BackgroundJobs};
pub use compaction::compact_response;
pub use engine::{BoxStream, ExecuteRequest, NonGeneratingTurn};
pub use error::{ExecutorError, ExecutorResult, ResourceLimit};
pub use messages_connector::prepare_messages_count_tokens;
pub use messages_context::{MessagesRequestContext, ParsedMessagesRequest};
pub use messages_loop::{MessagesResponse, MessagesUpstream, run_messages_loop};
pub use messages_request::{
    declares_gateway_native_web_fetch, normalize_native_server_tools_for_upstream,
    normalize_native_web_search_for_upstream,
};
pub use messages_server_tools::may_carry_gateway_server_tool_blocks;
pub use messages_server_tools::replay::replay_server_tool_blocks;
pub use messages_server_tools::sealing::{MESSAGES_RESULT_KEY_ENV, MessagesResultKey, MessagesResultKeyError};
pub use messages_stream::run_messages_stream;
pub use modes::{ConversationHandler, FileHandler, ResponseHandler};
pub use multi_agent::collaboration::{MULTI_AGENT_TRANSCRIPT_KEY_ENV, TranscriptSealer};
pub use persist::{commit, persist_turn};
pub use rehydrate::rehydrate;
pub use request::{DEFAULT_MAX_REQUEST_BODY_SIZE_BYTES, ExecutionContext, RequestContext};
pub use session::{ResponseSession, ResponseSessionGroup};
pub use upstream::{UpstreamBody, decode_upstream, upstream_request};

pub mod response_events;
pub use engine::retained::{ResponseRunOwner, RunningResponse};
