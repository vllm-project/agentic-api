//! Local completion of a non-generating WebSocket request.

use agentic_core::executor::{NonGeneratingTurn, ResponseSession};
use agentic_core::types::request_response::RequestPayload;
use tokio::sync::mpsc;

use super::{StreamId, WsError, WsEventLimit, WsOutboundEvent};
use crate::app::AppState;

pub(super) async fn complete_without_inference(
    outbound_tx: &mpsc::Sender<WsOutboundEvent>,
    state: &AppState,
    payload: RequestPayload,
    stream_id: Option<&StreamId>,
    session: &ResponseSession,
    tenant_id: &str,
    event_limit: WsEventLimit,
) -> Result<(), WsError> {
    let turn = NonGeneratingTurn::prepare(payload, &state.exec_ctx, Some(session), tenant_id).await?;
    let (created_event, completed_event) = turn.lifecycle_events().map_err(WsError::SerializeJson)?;

    // Validate both lifecycle events, including routing metadata, before any
    // persistence or delivery. Completion metadata can exceed the limit even
    // when the created event fits.
    let created_event = WsOutboundEvent::new(created_event, stream_id, event_limit)?;
    let completed_event = WsOutboundEvent::new(completed_event, stream_id, event_limit)?;

    #[cfg(debug_assertions)]
    state.websocket_tracker.pause_local_completion_after_rehydration().await;
    turn.persist(&state.exec_ctx).await?;

    outbound_tx.send(created_event).await.map_err(|_| WsError::SendFailed)?;
    outbound_tx.send(completed_event).await.map_err(|_| WsError::SendFailed)
}
