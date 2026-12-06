use http::StatusCode;
use serde::Serialize;
use serde_json::Value;
use thiserror::Error;

use agentic_core::error_envelope::OpenAiErrorBody;
use agentic_core::executor::ExecutorError;
use agentic_core::utils::common::serialize_to_value;

#[derive(Serialize)]
#[serde(tag = "type", rename = "error")]
struct WsErrorFrame<T: Serialize> {
    status: u16,
    error: T,
}

#[derive(Serialize)]
#[serde(tag = "type", rename = "error")]
struct WsIdentityErrorFrame<'a> {
    code: &'a str,
    message: &'a str,
    param: Option<&'a str>,
    sequence_number: u64,
}

pub(super) fn identity_expired_frame() -> Value {
    serialize_to_value(&WsIdentityErrorFrame {
        code: "invalid_token",
        message: "OIDC bearer token expired",
        param: None,
        sequence_number: 0,
    })
    .unwrap_or_default()
}

#[derive(Debug, Error)]
pub(super) enum WsError {
    #[error(transparent)]
    Executor(Box<ExecutorError>),

    #[error("invalid JSON: {0}")]
    InvalidJson(#[source] serde_json::Error),

    #[error("failed to serialize websocket event: {0}")]
    SerializeJson(#[source] serde_json::Error),

    #[error("websocket message type must be response.create")]
    UnexpectedType,

    #[error("websocket messages must be JSON text frames")]
    BinaryFrame,

    #[error("too many outstanding websocket response.create requests")]
    TooManyRequests,

    /// The caller's request rate limit; the connection stays open.
    #[error("{message}")]
    RateLimited { message: String },

    #[error("websocket send failed")]
    SendFailed,

    #[error("websocket task failed: {0}")]
    TaskFailed(#[from] tokio::task::JoinError),
}

impl From<ExecutorError> for WsError {
    fn from(error: ExecutorError) -> Self {
        Self::Executor(Box::new(error))
    }
}

impl WsError {
    pub(super) fn status(&self) -> StatusCode {
        match self {
            Self::Executor(err) => err.http_status(),
            Self::InvalidJson(_) | Self::UnexpectedType | Self::BinaryFrame => StatusCode::BAD_REQUEST,
            Self::TooManyRequests | Self::RateLimited { .. } => StatusCode::TOO_MANY_REQUESTS,
            Self::SerializeJson(_) | Self::SendFailed | Self::TaskFailed(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    pub(super) fn code(&self) -> &'static str {
        match self {
            Self::Executor(err) => err.error_code(),
            Self::InvalidJson(_) => "invalid_json",
            Self::UnexpectedType | Self::BinaryFrame => "invalid_request_error",
            Self::TooManyRequests | Self::RateLimited { .. } => "rate_limit_exceeded",
            Self::SerializeJson(_) | Self::SendFailed | Self::TaskFailed(_) => "server_error",
        }
    }

    fn error_type(&self) -> &'static str {
        match self {
            Self::Executor(err) => err.error_type(),
            Self::InvalidJson(_) => "invalid_json",
            Self::UnexpectedType | Self::BinaryFrame => "invalid_request_error",
            Self::TooManyRequests | Self::RateLimited { .. } => "rate_limit_error",
            Self::SerializeJson(_) | Self::SendFailed | Self::TaskFailed(_) => "server_error",
        }
    }

    pub(super) fn to_ws_frame(&self) -> Option<Value> {
        if matches!(self, Self::SerializeJson(_) | Self::SendFailed | Self::TaskFailed(_)) {
            return None;
        }

        let status = self.status().as_u16();
        let frame = if let Self::Executor(err) = self {
            serialize_to_value(&WsErrorFrame {
                status,
                error: err.failed_response_error(),
            })
        } else {
            let message = self.to_string();
            serialize_to_value(&WsErrorFrame {
                status,
                error: OpenAiErrorBody::new(&message, self.error_type(), None, Some(self.code())),
            })
        };
        frame.ok()
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use agentic_core::StorageError;

    #[test]
    fn executor_conflict_ws_frame_uses_client_conflict_contract() {
        let error = WsError::Executor(Box::new(ExecutorError::Persistence(Box::new(
            ExecutorError::ConversationLocked {
                source: StorageError::ConversationConflict {
                    conversation_id: "conv_test".to_owned(),
                },
            },
        ))));

        assert_eq!(
            error.to_ws_frame().expect("client-visible websocket error"),
            json!({
                "type": "error",
                "status": 400,
                "error": {
                    "message": "conversation changed while the response was being generated; retry the request",
                    "type": "invalid_request_error",
                    "code": "conversation_locked",
                    "param": "conversation"
                }
            })
        );
    }

    #[test]
    fn non_conflict_ws_frame_omits_param() {
        let frame = WsError::UnexpectedType
            .to_ws_frame()
            .expect("client-visible websocket error");

        assert!(!frame["error"].as_object().expect("error object").contains_key("param"));
    }
}
