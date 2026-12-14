//! Enforces `parallel_tool_calls: false` across client-executed tool calls.
//!
//! When disabled, every client call is admitted and output indexes pass through untouched.
//! When enabled, at most one client-executed call is kept per inference round; excess calls
//! are suppressed on the stream and removed from normalized output, and later items shift
//! down so public `output_index` values remain contiguous.

use std::collections::BTreeSet;

use serde_json::Value;

use super::TranslationContext;
use crate::events::{EventFrame, SSEItemType};
use crate::types::io::OutputItem;
use crate::types::tools::ToolSearchExecution;

/// Per-round stream state for enforcing at most one client-executed tool call.
#[derive(Debug)]
pub(super) struct ClientCallLimit {
    enabled: bool,
    kept_client_call: Option<u32>,
    dropped_calls: BTreeSet<u32>,
}

impl ClientCallLimit {
    pub(super) const fn new(enabled: bool) -> Self {
        Self {
            enabled,
            kept_client_call: None,
            dropped_calls: BTreeSet::new(),
        }
    }

    pub(super) const fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Admits the first client call of the round (and re-admits events for that same index);
    /// rejects any subsequent client call when `single_client_call` is enabled.
    pub(super) fn admit(&mut self, output_index: u32) -> bool {
        if !self.enabled {
            return true;
        }
        match self.kept_client_call {
            None => {
                self.kept_client_call = Some(output_index);
                true
            }
            Some(kept) => kept == output_index,
        }
    }

    pub(super) fn mark_dropped(&mut self, output_index: u32) {
        self.dropped_calls.insert(output_index);
    }

    pub(super) fn shifted_index(&self, output_index: u32) -> u32 {
        let dropped_before = u32::try_from(self.dropped_calls.range(..output_index).count()).unwrap_or(u32::MAX);
        output_index.saturating_sub(dropped_before)
    }

    pub(super) fn shift_frames(&self, frames: &mut [EventFrame]) {
        if self.dropped_calls.is_empty() {
            return;
        }
        for frame in frames {
            if let Some(raw_index) = frame.output_index() {
                frame.set_output_index(self.shifted_index(raw_index));
            }
        }
    }
}

/// Whether a non-`function_call` upstream SSE item is a native client-executed tool call.
/// Exhaustive over [`SSEItemType`] so newly added client tool kinds must be classified here.
pub(super) fn is_native_client_call(item_type: SSEItemType, wire_item: Option<&Value>) -> bool {
    match item_type {
        SSEItemType::CustomToolCall | SSEItemType::ShellCall => true,
        SSEItemType::ToolSearchCall => {
            wire_item.and_then(|item| item.get("execution")).and_then(Value::as_str) != Some("server")
        }
        SSEItemType::FunctionCall
        | SSEItemType::Message
        | SSEItemType::Reasoning
        | SSEItemType::CodeInterpreterCall
        | SSEItemType::FileSearchCall
        | SSEItemType::WebSearchCall
        | SSEItemType::McpCall
        | SSEItemType::McpListTools
        | SSEItemType::ToolSearchOutput
        | SSEItemType::Compaction
        | SSEItemType::MultiAgentCall
        | SSEItemType::MultiAgentCallOutput
        | SSEItemType::AgentMessage => false,
    }
}

/// Whether `item` is a client-executed tool call counted toward `parallel_tool_calls: false`.
/// Must be evaluated before [`TranslationContext::normalize_output_item`] rewrites namespace member names.
pub(super) fn is_client_output_item(context: &TranslationContext, item: &OutputItem) -> bool {
    match item {
        OutputItem::FunctionCall(call) => context.is_client_call(&call.name),
        OutputItem::ToolSearchCall(call) => call.execution == ToolSearchExecution::Client,
        OutputItem::CustomToolCall(_) | OutputItem::ShellCall(_) => true,
        OutputItem::Message(_)
        | OutputItem::Reasoning(_)
        | OutputItem::CodeInterpreterCall(_)
        | OutputItem::FileSearchCall(_)
        | OutputItem::WebSearchCall(_)
        | OutputItem::McpCall(_)
        | OutputItem::McpListTools(_)
        | OutputItem::ToolSearchOutput(_)
        | OutputItem::Compaction(_)
        | OutputItem::MultiAgentCall(_)
        | OutputItem::MultiAgentCallOutput(_)
        | OutputItem::AgentMessage(_)
        | OutputItem::Unknown => false,
    }
}

fn is_client_wire_item(context: &TranslationContext, item: &Value) -> bool {
    match item.get("type").and_then(Value::as_str) {
        Some("function_call") => item
            .get("name")
            .and_then(Value::as_str)
            .is_some_and(|name| context.is_client_call(name)),
        Some("custom_tool_call" | "shell_call") => true,
        Some("tool_search_call") => item.get("execution").and_then(Value::as_str) != Some("server"),
        _ => false,
    }
}

pub(super) fn retain_single_client_call(context: &TranslationContext, output: &mut Vec<OutputItem>) {
    let mut kept_client_call = false;
    output.retain(|item| {
        if !is_client_output_item(context, item) {
            return true;
        }
        if kept_client_call {
            return false;
        }
        kept_client_call = true;
        true
    });
}

pub(super) fn retain_single_client_wire_call(context: &TranslationContext, output: &mut Vec<Value>) {
    let mut kept_client_call = false;
    output.retain(|item| {
        if !is_client_wire_item(context, item) {
            return true;
        }
        if kept_client_call {
            return false;
        }
        kept_client_call = true;
        true
    });
}
