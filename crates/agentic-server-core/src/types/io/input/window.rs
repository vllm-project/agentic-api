//! The compaction window: which items a compaction checkpoint keeps in the model context.
//!
//! The latest checkpoint supersedes the items before it, except completed user messages since
//! the previous checkpoint and async calls still open at the checkpoint, whose outputs may still
//! arrive and must find their calls.

use std::borrow::{Borrow, Cow};
use std::collections::HashSet;
use std::hash::Hash;

use serde::{Deserialize, Serialize};

use super::{CompactionItem, InputItem, ResponsesInput};
use crate::types::event::MessageStatus;
use crate::types::io::output::McpListTools;
use crate::types::io::{InOutItem, OutputItem};

impl InputItem {
    #[must_use]
    pub(crate) fn is_compaction_trigger(&self) -> bool {
        matches!(self, Self::CompactionTrigger)
    }

    #[must_use]
    pub(crate) fn is_model_visible(&self) -> bool {
        // Public collaboration data is opaque. The coordinator owns the separate
        // canonical plaintext context; never forward these items as model commands.
        !matches!(
            self,
            Self::McpListTools(_)
                | Self::CompactionTrigger
                | Self::CreateSubagentCall(_)
                | Self::SendSubagentInputCall(_)
                | Self::WaitForSubagentsCall(_)
                | Self::InterruptSubagentCall(_)
                | Self::MultiAgentCall(_)
                | Self::MultiAgentCallOutput(_)
                | Self::AgentMessage(_)
        )
    }
}

impl ResponsesInput {
    /// Discovery records in the current window, in history order. Compaction invalidates earlier listings;
    /// unlike async calls, they must not be restored from a summarized prefix.
    pub(crate) fn mcp_list_tools(&self) -> impl DoubleEndedIterator<Item = &McpListTools> {
        let items = match self {
            Self::Items(items) => items.as_slice(),
            Self::Text(_) => &[],
        };
        let start = items
            .iter()
            .rposition(|item| {
                matches!(
                    item,
                    InOutItem::Input(InputItem::Compaction(_)) | InOutItem::Output(OutputItem::Compaction(_))
                )
            })
            .map_or(0, |index| index + 1);
        items[start..].iter().filter_map(|item| match item {
            InOutItem::Input(InputItem::McpListTools(listing))
            | InOutItem::Output(OutputItem::McpListTools(listing)) => Some(listing),
            _ => None,
        })
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct CompactionWindow {
    latest_index: usize,
    retained_start: usize,
}

impl CompactionWindow {
    #[must_use]
    pub(crate) const fn latest_index(self) -> usize {
        self.latest_index
    }

    #[must_use]
    pub(crate) fn retains_user_item(self, index: usize, item: &InputItem) -> bool {
        index >= self.retained_start
            && index < self.latest_index
            && matches!(item, InputItem::Message(message)
                if message.role == "user"
                    && message.id.is_some()
                    && message.status == Some(MessageStatus::Completed))
    }

    /// Whether an item before the checkpoint stays in the window: a retained user message or
    /// a call whose ID is in `open`, those still open at the checkpoint or answered after it.
    #[must_use]
    pub(crate) fn retains_item<S: Borrow<str> + Eq + Hash>(
        self,
        index: usize,
        item: &InputItem,
        open: &HashSet<S>,
    ) -> bool {
        self.retains_user_item(index, item) || (index < self.latest_index && retained_optional_output_call(item, open))
    }
}

#[must_use]
pub(crate) fn latest_compaction_window<T: Borrow<InputItem>>(items: &[T]) -> Option<CompactionWindow> {
    let latest_index = items
        .iter()
        .rposition(|item| matches!(item.borrow(), InputItem::Compaction(_)))?;
    let retained_start = items[..latest_index]
        .iter()
        .rposition(|item| matches!(item.borrow(), InputItem::Compaction(_)))
        .map_or(0, |index| index + 1);
    Some(CompactionWindow {
        latest_index,
        retained_start,
    })
}

/// The window an in-turn compaction carries in its item, as `OpenAI`'s opaque item carries its compacted state: the
/// summary and the user messages kept with it.
#[derive(Serialize, Deserialize)]
struct CarriedWindow {
    summary: String,
    retained: Vec<InputItem>,
}

impl CompactionItem {
    /// A compaction item that carries its window, so a later turn that continues it still sees the kept user messages.
    ///
    /// # Errors
    /// Fails if the kept messages cannot be serialized.
    pub(crate) fn carrying(id: Option<String>, summary: String, retained: Vec<InputItem>) -> serde_json::Result<Self> {
        Ok(Self {
            agent: None,
            id,
            encrypted_content: serde_json::to_string(&CarriedWindow { summary, retained })?,
        })
    }

    /// The kept user messages followed by a compaction holding only the summary, when the item carries its window;
    /// `None` for any other compaction item.
    pub(crate) fn carried_window(&self) -> Option<Vec<InputItem>> {
        let CarriedWindow { summary, mut retained } = serde_json::from_str(&self.encrypted_content).ok()?;
        retained.push(InputItem::Compaction(Self {
            agent: self.agent.clone(),
            id: self.id.clone(),
            encrypted_content: summary,
        }));
        Some(retained)
    }
}

/// `items` with every compaction that carries its window spread back into the user messages it kept and a compaction
/// holding only the summary: the form the window rules and the model read.
pub(crate) fn expand_carried_windows<'a>(
    items: impl IntoIterator<Item = Cow<'a, InputItem>>,
) -> Vec<Cow<'a, InputItem>> {
    let mut expanded = Vec::new();
    for item in items {
        match &*item {
            InputItem::Compaction(compaction) => match compaction.carried_window() {
                Some(window) => expanded.extend(window.into_iter().map(Cow::Owned)),
                None => expanded.push(item),
            },
            _ => expanded.push(item),
        }
    }
    expanded
}

/// Call IDs of the async calls in `items` that were not cut off and have no output in `items`.
#[must_use]
pub(crate) fn open_async_call_ids<T: Borrow<InputItem>>(items: &[T]) -> HashSet<&str> {
    let mut open = HashSet::new();
    for item in items {
        let item = item.borrow();
        if item.is_async_call() && !item.is_cut_off_call() {
            open.extend(item.call_id());
        } else if let Some(call_id) = item.output_call_id() {
            open.remove(call_id);
        }
    }
    open
}

/// Whether `item` is a call whose output is optional and whose call ID is in `ids`.
///
/// A summary cannot stand in for a call whose output may still arrive: the output must find
/// its call. Such calls stay in the model context even though a checkpoint supersedes the
/// items around them.
pub(crate) fn retained_optional_output_call<S: Borrow<str> + Eq + Hash>(item: &InputItem, ids: &HashSet<S>) -> bool {
    item.output_is_optional() && item.call_id().is_some_and(|call_id| ids.contains(call_id))
}

/// Marks, by position, the call records a retained history keeps through a compaction:
/// every call whose output is optional, and the last output that answers each one.
///
/// These calls accept outputs at any time, so a later output must still find and validate against
/// its call, and an answered call must still read as answered. One output per call is enough for
/// both, so repeated outputs do not accumulate across compactions. The model view hides these
/// records unless the call is async and still open, or answered again after the checkpoint ([`model_items`]).
#[must_use]
pub(crate) fn optional_output_records(items: &[InputItem]) -> Vec<bool> {
    let calls: HashSet<&str> = items
        .iter()
        .filter(|item| item.output_is_optional())
        .filter_map(InputItem::call_id)
        .collect();
    let mut answered = HashSet::new();
    let mut records = vec![false; items.len()];
    for (record, item) in records.iter_mut().zip(items).rev() {
        *record = item.output_is_optional()
            || item
                .output_call_id()
                .is_some_and(|call_id| calls.contains(call_id) && answered.insert(call_id));
    }
    records
}

/// The model-visible items of the latest compaction window.
///
/// A call from before the checkpoint stays visible while it is async and open there, or when an output
/// for it arrives after the checkpoint, so the model never receives an output without its call.
pub(crate) fn model_items<T: Borrow<InputItem>>(items: Vec<T>) -> impl Iterator<Item = T> {
    let window = latest_compaction_window(&items);
    let open: HashSet<String> = window.map_or_else(HashSet::new, |window| {
        let (before, after) = items.split_at(window.latest_index());
        let mut kept = open_async_call_ids(before);
        kept.extend(after.iter().filter_map(|item| item.borrow().output_call_id()));
        // Own the IDs so selection can move output projections without cloning payloads.
        kept.into_iter().map(str::to_owned).collect()
    });
    items.into_iter().enumerate().filter_map(move |(index, item)| {
        let input = item.borrow();
        let visible = input.is_model_visible()
            && window.is_none_or(|window| index >= window.latest_index() || window.retains_item(index, input, &open));
        visible.then_some(item)
    })
}

/// The items of the latest compaction window, plus the call records from before it
/// ([`optional_output_records`]). MCP discovery is summarized with the old window and must be performed again afterward.
#[must_use]
pub(crate) fn retain_window(history: Vec<InputItem>) -> Vec<InputItem> {
    let Some(window) = latest_compaction_window(&history) else {
        return history;
    };
    let retained: Vec<bool> = {
        let records = optional_output_records(&history[..window.latest_index()]);
        history
            .iter()
            .enumerate()
            .map(|(index, item)| {
                index >= window.latest_index() || window.retains_user_item(index, item) || records[index]
            })
            .collect()
    };
    history
        .into_iter()
        .zip(retained)
        .filter_map(|(item, retained)| retained.then_some(item))
        .collect()
}
