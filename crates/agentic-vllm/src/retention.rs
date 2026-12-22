//! Revise the lifecycle hold for a completed native generation using its function names.
use std::env;
use std::ffi::OsString;
use std::os::unix::net::UnixDatagram;

use agentic_core::types::request_response::UpstreamRequest;
use agentic_core::types::serving_policy::{ServingDecision, ToolRetention};
use serde::Serialize;
use vllm_engine_core_client::protocol::kv_hints::KvHintsEnvelope;

use crate::Result;
use crate::runtime::backend_error;

#[derive(Serialize)]
struct Update<'a> {
    ticket: &'a str,
    priority: i32,
    ttl_ms: u64,
}

pub(super) struct RetentionUpdate {
    plan: ToolRetention,
    socket: UnixDatagram,
    decision: Option<ServingDecision>,
    calls: usize,
}

impl RetentionUpdate {
    pub(super) fn prepare(
        request: &mut UpstreamRequest<'_>,
        hints: Option<&mut KvHintsEnvelope>,
        request_id: &str,
    ) -> Result<Option<Self>> {
        let Some(plan) = request.kv_hints.as_mut().and_then(|h| h.tool_retention.take()) else {
            return Ok(None);
        };
        let Some(hints) = hints else {
            return Ok(None);
        };
        let Some(socket) = update_socket(env::var_os("AGENTIC_RETENTION_SOCKET"))? else {
            return Ok(None);
        };
        // Unlike the public response ID, this ticket is unique even across rounds and retries.
        hints.message_id = format!("tool/{request_id}");
        Ok(Some(Self::new(plan, socket)))
    }

    pub(super) fn new(plan: ToolRetention, socket: UnixDatagram) -> Self {
        Self {
            plan,
            socket,
            decision: None,
            calls: 0,
        }
    }

    pub(super) fn observe_call(&mut self, request_id: &str, name: &str) {
        self.calls += 1;
        let timing = self.plan.timing(name);
        tracing::info!(target: "agentic_api::serving_hints", request_id,
            history_samples = timing.samples, median_ms = timing.median_ms,
            p90_ms = timing.p90_ms, "per-tool lifecycle decision");
        let mut decision = self.plan.decision(timing);
        // Parallel calls share one prefix. Merge priority and lifetime independently.
        if let Some(previous) = self.decision {
            decision.priority = decision.priority.max(previous.priority);
            decision.retention_duration_ms = decision.retention_duration_ms.max(previous.retention_duration_ms);
        }
        self.decision = Some(decision);
    }

    pub(super) fn finish(self, request_id: &str, response_id: &str) {
        let decision = self.decision;
        let mut sent = false;
        if let Some(d) = decision {
            let update = Update {
                ticket: request_id,
                priority: d.priority,
                ttl_ms: d.retention_duration_ms,
            };
            match serde_json::to_vec(&update)
                .map_err(std::io::Error::other)
                .and_then(|data| self.socket.send(&data))
            {
                Ok(_) => sent = true,
                Err(error) => tracing::warn!(target: "agentic_api::serving_hints", request_id, %error,
                    "retention update unavailable, keeping lifecycle"),
            }
        }
        tracing::info!(target: "agentic_api::serving_hints", request_id, response_id,
            calls = self.calls, priority = decision.map(|d| d.priority),
            ttl_ms = decision.map(|d| d.retention_duration_ms), sent, "tool retention");
    }
}

// Without the scheduler extension the original lifecycle envelope stays intact.
fn update_socket(path: Option<OsString>) -> Result<Option<UnixDatagram>> {
    let Some(path) = path else {
        return Ok(None);
    };
    let socket = UnixDatagram::unbound().map_err(backend_error)?;
    socket.set_nonblocking(true).map_err(backend_error)?;
    socket.connect(path).map_err(backend_error)?;
    Ok(Some(socket))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scheduler_is_optional_but_a_misconfigured_socket_fails() {
        assert!(update_socket(None).unwrap().is_none());
        assert!(update_socket(Some(OsString::from("/dev/null"))).is_err());
    }

    #[test]
    fn parallel_calls_share_one_hold_and_no_call_sends_nothing() {
        let (tx, rx) = UnixDatagram::pair().unwrap();
        rx.set_nonblocking(true).unwrap();
        let mut update = RetentionUpdate::new(ToolRetention::default(), tx.try_clone().unwrap());
        update.observe_call("a", "read");
        update.observe_call("a", "write");
        update.finish("a", "resp");
        let mut data = [0; 512];
        let n = rx.recv(&mut data).unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&data[..n]).unwrap(),
            serde_json::json!({"ticket":"a","priority":60,"ttl_ms":20000})
        );
        RetentionUpdate::new(ToolRetention::default(), tx).finish("b", "resp");
        assert_eq!(rx.recv(&mut data).unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
    }
}
