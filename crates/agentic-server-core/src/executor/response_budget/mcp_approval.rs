//! Retained size of MCP approval requests.

use super::{RETAINED_CONTAINER_OVERHEAD_BYTES, RetainedSize};
use crate::types::io::McpApprovalRequest;

impl RetainedSize for McpApprovalRequest {
    fn retained_bytes(&self) -> usize {
        RETAINED_CONTAINER_OVERHEAD_BYTES
            + self.agent.retained_bytes()
            + self.id.len()
            + self.server_label.len()
            + self.name.len()
            + self.arguments.len()
    }
}
