//! Registry entries for admitted Agents history, using the shared gateway binding and scheduler.

use std::collections::HashMap;
use std::sync::Arc;

use super::{GatewayBinding, ToolEntry, ToolError, ToolOwnership, ToolRegistry, ToolType};
use crate::tool::history::HistoryHandler;
use crate::types::agent_sessions::history::tool::{HistoryAccess, HistoryOperation};

pub(super) fn insert_history_entries(entries: &mut HashMap<String, ToolEntry>) {
    for operation in HistoryOperation::ALL {
        entries.insert(
            operation.name().into(),
            ToolEntry::gateway(ToolType::History, None, None),
        );
    }
}

impl ToolRegistry {
    pub(crate) fn attach_history(
        &mut self,
        executor: HistoryHandler,
        access: &Arc<HistoryAccess>,
    ) -> Result<(), ToolError> {
        let executor = Arc::new(executor);
        for operation in HistoryOperation::ALL {
            let entry = self
                .entries
                .get_mut(operation.name())
                .filter(|entry| {
                    entry.tool_type == ToolType::History && matches!(entry.ownership, ToolOwnership::Gateway(None))
                })
                .ok_or_else(|| ToolError::Config("Missing or conflicting history declaration".into()))?;
            entry.ownership = ToolOwnership::Gateway(Some(GatewayBinding::new(
                Arc::clone(&executor),
                (Arc::clone(access), operation),
            )));
        }
        Ok(())
    }
}
