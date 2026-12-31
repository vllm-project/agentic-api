//! Which planned calls may be announced before they run.

use super::GatewayScheduler;
use crate::tool::ToolRegistry;
use crate::types::io::OutputItem;

impl GatewayScheduler {
    /// Number of leading scheduled calls whose start lifecycle may be emitted
    /// before execution without overtaking an earlier client-owned call, an
    /// approval request or a follow-up item.
    pub(in crate::executor) fn initial_event_run_len(
        &self,
        output_items: &[OutputItem],
        registry: &ToolRegistry,
    ) -> usize {
        let Some(first) = self.calls.first().map(|call| call.item_index) else {
            return 0;
        };
        if output_items[..first].iter().any(|item| match item {
            OutputItem::FunctionCall(call) => registry.is_client_custom_name(&call.name),
            OutputItem::McpApprovalRequest(_) => true,
            _ => false,
        }) {
            return 0;
        }
        let contiguous = self
            .calls
            .iter()
            .enumerate()
            .take_while(|(offset, call)| call.item_index == first.saturating_add(*offset))
            .count();
        contiguous.min(self.start_run_end(0))
    }

    /// End (exclusive) of the calls from `from` that can be announced without a
    /// later call overtaking a follow-up item: the run ends with the first call
    /// that has one, because that item takes the next public index.
    pub(in crate::executor) fn start_run_end(&self, from: usize) -> usize {
        self.calls
            .get(from..)
            .and_then(|calls| calls.iter().position(|call| call.events.follow_up_output.is_some()))
            .map_or(self.calls.len(), |offset| from + offset + 1)
    }
}
