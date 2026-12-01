//! Typed errors for background requests and background response operations.

use http::StatusCode;

use crate::executor::telemetry::FailureCategory;
use crate::storage::BackgroundStatus;
use crate::types::request_response::ResponsePayload;

/// The issue that tracks the background features `OpenAI` records and this version rejects: `store: false` and
/// streaming a background response.
pub const BACKGROUND_FOLLOW_UP: &str = "https://github.com/vllm-project/agentic-api/issues/608";

/// A background request or operation the gateway rejects, or the reason a job failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BackgroundError {
    #[error(
        "background mode requires store: true; store: false background responses are not supported yet ({})",
        BACKGROUND_FOLLOW_UP
    )]
    RequiresStore,
    #[error(
        "background mode does not support stream: true yet ({}); poll GET /v1/responses/{{response_id}} instead",
        BACKGROUND_FOLLOW_UP
    )]
    Streaming,
    #[error("background mode does not support multi_agent yet")]
    MultiAgent,
    #[error("background mode does not support transient session continuation")]
    SessionContinuation,
    #[error(
        "streaming a background response is not supported yet ({}); retrieve it without stream=true",
        BACKGROUND_FOLLOW_UP
    )]
    StreamingRetrieval,
    #[error("This response cannot be streamed because it was not created with background=true.")]
    NotStreamable,
    #[error("background capacity is full; retry the request later")]
    CapacityExceeded,
    #[error("the gateway is shutting down; retry the request on another instance")]
    ShuttingDown,
    #[error("Cannot cancel a synchronous response.")]
    NotBackground,
    #[error("Cannot cancel a {0} response.")]
    NotCancellable(BackgroundStatus),
    #[error("the background response exceeded its {0}-second timeout")]
    TimedOut(u64),
    #[error("the gateway instance running this background response stopped before it finished")]
    Interrupted,
    #[error("the background job stopped on an internal error")]
    Panicked,
}

impl BackgroundError {
    /// Why a stored response is not returned as an event stream when retrieved with `stream=true`. `OpenAI` streams
    /// only a background response, and refuses any other with [`Self::NotStreamable`].
    #[must_use]
    pub fn streamed_retrieval(snapshot: &ResponsePayload) -> Self {
        if snapshot.standard_fields.background {
            Self::StreamingRetrieval
        } else {
            Self::NotStreamable
        }
    }

    /// The bounded `error.type` an execution failing with this error records.
    pub(crate) fn failure_category(&self) -> FailureCategory {
        match self {
            Self::CapacityExceeded | Self::ShuttingDown | Self::TimedOut(_) => FailureCategory::ResourceLimit,
            // A shutdown records `cancelled`; an interruption reaches `failed` only through a panic.
            Self::Interrupted | Self::Panicked => FailureCategory::Panic,
            Self::RequiresStore
            | Self::Streaming
            | Self::MultiAgent
            | Self::SessionContinuation
            | Self::StreamingRetrieval
            | Self::NotStreamable
            | Self::NotBackground
            | Self::NotCancellable(_) => FailureCategory::InvalidRequest,
        }
    }

    #[must_use]
    pub fn http_status(&self) -> StatusCode {
        match self {
            Self::RequiresStore
            | Self::Streaming
            | Self::MultiAgent
            | Self::SessionContinuation
            | Self::StreamingRetrieval
            | Self::NotStreamable
            | Self::NotBackground
            | Self::NotCancellable(_) => StatusCode::BAD_REQUEST,
            Self::CapacityExceeded | Self::ShuttingDown => StatusCode::SERVICE_UNAVAILABLE,
            Self::TimedOut(_) | Self::Interrupted | Self::Panicked => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    #[must_use]
    pub fn error_type(&self) -> &'static str {
        match self.http_status() {
            StatusCode::BAD_REQUEST => "invalid_request_error",
            _ => "server_error",
        }
    }

    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::RequiresStore
            | Self::Streaming
            | Self::MultiAgent
            | Self::SessionContinuation
            | Self::StreamingRetrieval => "unsupported_value",
            // `OpenAI`'s code in the `background-stream` recording.
            Self::NotStreamable => "invalid_request_error",
            Self::CapacityExceeded => "background_capacity_exceeded",
            Self::ShuttingDown => "server_shutting_down",
            // Logged only: `OpenAI` sends these with a null code and param.
            Self::NotBackground | Self::NotCancellable(_) => "response_not_cancellable",
            Self::TimedOut(_) | Self::Interrupted | Self::Panicked => "server_error",
        }
    }

    #[must_use]
    pub fn param(&self) -> Option<&'static str> {
        match self {
            Self::RequiresStore => Some("store"),
            Self::Streaming | Self::StreamingRetrieval | Self::NotStreamable => Some("stream"),
            Self::MultiAgent => Some("multi_agent"),
            Self::SessionContinuation => Some("previous_response_id"),
            Self::NotBackground
            | Self::NotCancellable(_)
            | Self::CapacityExceeded
            | Self::ShuttingDown
            | Self::TimedOut(_)
            | Self::Interrupted
            | Self::Panicked => None,
        }
    }
}
