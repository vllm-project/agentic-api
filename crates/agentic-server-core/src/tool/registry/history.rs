//! Replace only the functions generated for an authenticated history declaration.
//! An ordinary client function with the same spelling never grants history access.

use super::{GatewayBinding, ToolEntry, ToolError, ToolRegistry, ToolType};
use crate::tool::GatewayExecutor;
use crate::types::agent_sessions::history::tool::HistoryOperation;
use std::sync::Arc;

impl ToolRegistry {
    pub(crate) fn attach_history<E: GatewayExecutor<ExecutionParams = HistoryOperation>>(
        &mut self,
        executor: E,
    ) -> Result<(), ToolError> {
        let executor = Arc::new(executor);
        for operation in HistoryOperation::ALL {
            let entry = self
                .entries
                .get_mut(operation.name())
                .filter(|entry| entry.tool_type == ToolType::Function && !entry.ownership.is_gateway())
                .ok_or_else(|| ToolError::Config("Missing or conflicting history declaration".into()))?;
            *entry = ToolEntry::gateway(
                ToolType::History,
                None,
                Some(GatewayBinding::new(Arc::clone(&executor), operation)),
            );
        }
        Ok(())
    }
}
