//! Serving metadata remains separate from conversation state and cache isolation.

use serde::{Deserialize, Serialize};

use super::UpstreamRequest;
use crate::types::io::{InputItem, ToolChoice};
use crate::types::model_capabilities::ModelOverride;
use crate::types::serving_policy::{ServingDecision, ToolRetention};

/// The wire format used for gateway-generated serving hints. No backend is inferred from a URL.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServingHintsBackend {
    Vllm,
    /// vLLM's versioned KV-hints protocol, requiring a compatible Responses endpoint.
    VllmKvHints,
}

/// Gateway-generated vLLM retention envelope. Caller envelopes retain opaque forwarding.
#[derive(Debug, Serialize)]
pub struct VllmKvHints<'a> {
    protocol_version: &'static str,
    message_id: &'a str,
    /// Never expose the gateway's observations or policy on the inference wire.
    #[serde(skip)]
    pub tool_retention: Option<ToolRetention>,
    actions: [VllmPriorityAction; 1],
}

#[derive(Debug, Serialize)]
struct VllmPriorityAction {
    action_id: &'static str,
    action_type: &'static str,
    action_version: &'static str,
    payload: VllmPriorityPayload,
}

#[derive(Debug, Serialize)]
struct VllmPriorityPayload {
    apply_at: &'static str,
    blocks: VllmTokenRange,
    location: &'static str,
    priority: i32,
    ttl_unit: &'static str,
    ttl_value: u64,
}

#[derive(Debug, Serialize)]
struct VllmTokenRange {
    #[serde(rename = "type")]
    kind: &'static str,
    start: u64,
    end: Option<u64>,
}

impl<'a> UpstreamRequest<'a> {
    /// Protect the completed prefix, including generated tool calls, during the expected wait.
    pub(crate) fn apply_vllm_retention_hints(
        &mut self,
        decision: ServingDecision,
        response_id: &'a str,
        retention_owner: &'a str,
        tool_retention: Option<ToolRetention>,
    ) {
        if decision.priority == 0 || self.extra.contains_key("kv_hints") {
            return;
        }
        self.session_id.get_or_insert(retention_owner);
        self.kv_hints = Some(VllmKvHints {
            protocol_version: "0.1",
            message_id: response_id,
            tool_retention,
            actions: [VllmPriorityAction {
                action_id: "retain-prefix",
                action_type: "vllm.set_priority",
                action_version: "1.0",
                payload: VllmPriorityPayload {
                    apply_at: "completion",
                    blocks: VllmTokenRange {
                        kind: "token_range",
                        start: 0,
                        end: None,
                    },
                    location: "GPU",
                    priority: decision.priority,
                    ttl_unit: "ms",
                    ttl_value: decision.retention_duration_ms,
                },
            }],
        });
    }
}

impl UpstreamRequest<'_> {
    /// Apply defaults only to the model projection. Caller values, including zero, win.
    pub(crate) fn apply_serving_hints(&mut self, model: Option<&ModelOverride>) {
        let default_priority = model.and_then(|model| {
            if self.tool_choice.as_ref() == Some(&ToolChoice::None)
                || self.tools.as_ref().is_none_or(Vec::is_empty)
            {
                return model.default_request_priority;
            }
            // System/developer guidance is appended to agent histories independently of tool progress.
            // Older tool results must not boost a later user turn or assistant continuation.
            let latest = self.input.input_items().filter(|item| {
                !matches!(item.as_ref(), InputItem::Message(message) if matches!(message.role.as_str(), "system" | "developer"))
            }).last();
            let resumed = latest.is_some_and(|item| matches!(item.as_ref(), InputItem::FunctionCallOutput(_)));
            resumed
                .then_some(model.tool_result_priority)
                .flatten()
                .or(model.tool_request_priority)
                .or(model.default_request_priority)
        });
        if self.priority.is_none() {
            self.priority = default_priority;
        }
    }
}
