//! Bounded typed delivery for managed sessions, shared by the stream relay and lifecycle owner.
use crate::executor::{ExecutorError, ExecutorResult, ResourceLimit};
use crate::types::agent_sessions::requests::SessionRequestError;
use crate::types::agent_sessions::{SessionEvent, SessionEventData};
use crate::utils::common::serialized_size_up_to;
use std::sync::Arc;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

pub(crate) const EVENT_CAPACITY: usize = 128;

#[derive(Debug)]
pub(crate) struct SessionChannel {
    session_id: String,
    sender: broadcast::Sender<Arc<SessionEvent>>,
    max_bytes: usize,
    stop: CancellationToken,
}

pub struct SessionSubscription {
    receiver: broadcast::Receiver<Arc<SessionEvent>>,
    // A live subscriber keeps this session's shared channel discoverable between turns.
    channel: Arc<SessionChannel>,
    end_at_idle: bool,
    finished: bool,
}

impl SessionSubscription {
    /// Slow consumers terminate explicitly; callers recover through stored items and turns.
    pub async fn next(&mut self) -> Option<Arc<SessionEvent>> {
        if self.finished {
            return None;
        }
        let received = tokio::select! {
            () = self.channel.stop.cancelled() => return None,
            received = self.receiver.recv() => received,
        };
        match received {
            Ok(event) => {
                if self.end_at_idle && matches!(event.data, SessionEventData::Idle { .. }) {
                    self.finished = true;
                }
                Some(event)
            }
            Err(broadcast::error::RecvError::Closed) => None,
            Err(error) => {
                self.finished = true;
                tracing::warn!(%error, session_id = %self.channel.session_id, "session event subscriber fell behind");
                Some(Arc::new(SessionEvent::new(SessionEventData::Error {
                    session_id: self.channel.session_id.clone(),
                    error: SessionRequestError {
                        kind: "server_error".into(),
                        code: None,
                        message: "Session event delivery fell behind. Retrieve the session's items and turns before reconnecting.".into(),
                        param: None,
                    },
                })))
            }
        }
    }
}

impl SessionChannel {
    pub(crate) fn new(session_id: String, max_bytes: usize, stop: CancellationToken) -> Self {
        let (sender, _) = broadcast::channel(EVENT_CAPACITY);
        Self {
            session_id,
            sender,
            max_bytes,
            stop,
        }
    }

    pub(crate) fn subscribe(self: &Arc<Self>, end_at_idle: bool) -> SessionSubscription {
        SessionSubscription {
            receiver: self.sender.subscribe(),
            channel: Arc::clone(self),
            end_at_idle,
            finished: false,
        }
    }

    pub(crate) fn emit(&self, data: SessionEventData) -> ExecutorResult<()> {
        let event = SessionEvent::new(data);
        if serialized_size_up_to(&event, self.max_bytes)?.is_none() {
            return Err(ExecutorError::ResourceLimitExceeded {
                limit: ResourceLimit::StreamEvent,
                max_bytes: self.max_bytes,
            });
        }
        // No subscriber is a normal state. History persistence does not depend on a connection.
        let _ = self.sender.send(Arc::new(event));
        Ok(())
    }
}
