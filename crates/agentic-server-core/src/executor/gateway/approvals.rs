//! The approval requests that approved MCP calls name on their public items.

use super::GatewayScheduler;
use crate::types::io::output::McpCallStatus;
use crate::types::io::{McpApprovalRequest, OutputItem};

impl GatewayScheduler {
    /// Names the approval request that each planned call answers: `approved` has one for every output item. The call's
    /// public item carries it from its first event on. It starts as `calling`, since the model is done with it.
    pub(in crate::executor) fn with_approvals(mut self, approved: &[McpApprovalRequest]) -> Self {
        for call in &mut self.calls {
            call.approval_request_id = approved.get(call.item_index).map(|request| request.id.clone());
            for item in [&mut call.events.started_output, &mut call.events.completed_output] {
                name_approval(item.as_mut(), call.approval_request_id.as_deref());
            }
            if let Some(OutputItem::McpCall(started)) = &mut call.events.started_output {
                started.status = Some(McpCallStatus::Calling);
            }
        }
        self
    }
}

pub(super) fn name_approval(item: Option<&mut OutputItem>, approval_request_id: Option<&str>) {
    if let (Some(OutputItem::McpCall(call)), Some(id)) = (item, approval_request_id) {
        call.approval_request_id = Some(id.to_owned());
    }
}
