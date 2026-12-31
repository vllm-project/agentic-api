//! Registry entries for the admitted Agents tools, history and memory, using the shared gateway binding and scheduler.

use std::collections::HashMap;
use std::sync::Arc;

use super::{GatewayBinding, ToolEntry, ToolError, ToolOwnership, ToolRegistry, ToolType};
use crate::tool::GatewayExecutor;
use crate::tool::history::HistoryHandler;
use crate::tool::memory::MemoryHandler;
use crate::types::agent_sessions::history::tool::{HistoryAccess, HistoryOperation};
use crate::types::agent_sessions::memory::tool::{MemoryAccess, MemoryOperation};

pub(super) fn insert_history_entries(entries: &mut HashMap<String, ToolEntry>) {
    for operation in HistoryOperation::ALL {
        entries.insert(
            operation.name().into(),
            ToolEntry::gateway(ToolType::History, None, None),
        );
    }
}

pub(super) fn insert_memory_entries(entries: &mut HashMap<String, ToolEntry>) {
    for operation in MemoryOperation::ALL {
        entries.insert(
            operation.name().into(),
            ToolEntry::gateway(ToolType::Memory, None, None),
        );
    }
}

impl ToolRegistry {
    pub(crate) fn attach_history(
        &mut self,
        executor: HistoryHandler,
        access: &Arc<HistoryAccess>,
    ) -> Result<(), ToolError> {
        let functions = HistoryOperation::ALL.map(|operation| (operation.name(), (Arc::clone(access), operation)));
        self.attach_functions(ToolType::History, executor, functions)
    }

    pub(crate) fn attach_memory(
        &mut self,
        executor: MemoryHandler,
        access: &Arc<MemoryAccess>,
    ) -> Result<(), ToolError> {
        let functions = MemoryOperation::ALL.map(|operation| (operation.name(), (Arc::clone(access), operation)));
        self.attach_functions(ToolType::Memory, executor, functions)
    }

    fn attach_functions<E: GatewayExecutor>(
        &mut self,
        tool_type: ToolType,
        executor: E,
        functions: impl IntoIterator<Item = (&'static str, E::ExecutionParams)>,
    ) -> Result<(), ToolError> {
        let executor = Arc::new(executor);
        for (name, params) in functions {
            let entry = self
                .entries
                .get_mut(name)
                .filter(|entry| entry.tool_type == tool_type && matches!(entry.ownership, ToolOwnership::Gateway(None)))
                .ok_or_else(|| ToolError::Config(format!("Missing or conflicting {name} declaration")))?;
            entry.ownership = ToolOwnership::Gateway(Some(GatewayBinding::new(Arc::clone(&executor), params)));
        }
        Ok(())
    }
}
