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

/// How many client-executed tool calls a round may retain.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(in crate::executor) enum ClientCallPolicy {
    /// Admit every client-executed tool call emitted by the model.
    #[default]
    AllowParallel,
    /// Enforce `parallel_tool_calls: false` by retaining at most one client-executed call per round.
    Single,
}

impl ClientCallPolicy {
    /// Resolves the round's client call limit from `parallel_tool_calls` (defaults to `false`).
    pub(in crate::executor) const fn from_parallel_tool_calls(parallel_tool_calls: Option<bool>) -> Self {
        if matches!(parallel_tool_calls, Some(true)) {
            Self::AllowParallel
        } else {
            Self::Single
        }
    }

    pub(super) const fn is_single(self) -> bool {
        matches!(self, Self::Single)
    }
}

/// Per-round stream state for enforcing at most one client-executed tool call.
#[derive(Debug)]
pub(super) struct ClientCallLimit {
    policy: ClientCallPolicy,
    kept_client_call: Option<u32>,
    dropped_calls: BTreeSet<u32>,
    classified_indexes: BTreeSet<u32>,
    next_unclassified: u32,
}

impl ClientCallLimit {
    pub(super) const fn new(policy: ClientCallPolicy) -> Self {
        Self {
            policy,
            kept_client_call: None,
            dropped_calls: BTreeSet::new(),
            classified_indexes: BTreeSet::new(),
            next_unclassified: 0,
        }
    }

    pub(super) const fn is_enabled(&self) -> bool {
        self.policy.is_single()
    }

    /// Whether `output_index` must wait behind an earlier unseen or unnamed index so
    /// streaming admission and dropped-index shifting stay in canonical `output_index` order.
    pub(super) const fn should_defer(&self, output_index: u32) -> bool {
        self.policy.is_single() && output_index > self.next_unclassified
    }

    pub(super) const fn next_unclassified(&self) -> u32 {
        self.next_unclassified
    }

    /// Records that `output_index` has been classified (kept client, dropped client, gateway,
    /// or non-client) and advances the contiguous classified frontier.
    pub(super) fn mark_classified(&mut self, output_index: u32) {
        if !self.policy.is_single() || output_index < self.next_unclassified {
            return;
        }
        self.classified_indexes.insert(output_index);
        while self.classified_indexes.remove(&self.next_unclassified) {
            let Some(next) = self.next_unclassified.checked_add(1) else {
                break;
            };
            self.next_unclassified = next;
        }
    }

    /// Admits the first client call in canonical `output_index` order (and re-admits events
    /// for that same index); rejects any subsequent client call when [`ClientCallPolicy::Single`] is active.
    pub(super) fn admit(&mut self, output_index: u32) -> bool {
        if !self.policy.is_single() {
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
