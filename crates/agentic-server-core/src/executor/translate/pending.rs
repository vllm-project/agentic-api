//! Bounded buffers for unnamed function calls and frames waiting behind them.
//!
//! Both buffers share the round's `MAX_PENDING_FUNCTION_BYTES` budget under one owner.

use std::collections::{HashMap, VecDeque};

use crate::events::{EventFrame, SSEItemType};
use crate::executor::accumulator::AccumulatedFunctionCall;
use crate::executor::error::{ExecutorError, ExecutorResult};
use crate::types::io::FunctionToolCall;
use crate::utils::common::serialize_to_string;

use super::MAX_PENDING_FUNCTION_BYTES;

#[derive(Debug, Default)]
struct PendingFunctionCall {
    internal_item_id: Option<String>,
    frames: Vec<EventFrame>,
    bytes: usize,
}

/// Owned snapshot of an accumulated function call while a frame waits behind an earlier unnamed call.
#[derive(Debug)]
pub(super) struct OwnedFunctionCall {
    item: FunctionToolCall,
    output_index: u32,
    arguments: String,
}

impl OwnedFunctionCall {
    pub(super) fn as_borrowed(&self) -> AccumulatedFunctionCall<'_> {
        AccumulatedFunctionCall::new(&self.item, self.output_index, &self.arguments)
    }
}

/// A later-indexed frame waiting for earlier unseen or unnamed indexes to be classified,
/// so client-call admission and dropped-index shifting stay in canonical `output_index` order.
#[derive(Debug)]
pub(super) struct DeferredFrame {
    pub(super) output_index: u32,
    pub(super) frame: EventFrame,
    pub(super) call: Option<OwnedFunctionCall>,
    pub(super) item_type: Option<SSEItemType>,
    bytes: usize,
}

/// Owns buffered events for unnamed function calls and later-indexed frames waiting behind
/// earlier unseen or unnamed indexes.
#[derive(Debug, Default)]
pub(super) struct UnnamedCallBuffer {
    unnamed: HashMap<u32, PendingFunctionCall>,
    deferred: VecDeque<DeferredFrame>,
    bytes: usize,
}

impl UnnamedCallBuffer {
    pub(super) fn min_unnamed_index(&self) -> Option<u32> {
        self.unnamed.keys().copied().min()
    }

    pub(super) fn has_deferred(&self) -> bool {
        !self.deferred.is_empty()
    }

    pub(super) fn unfinished_item_ids(&self) -> impl Iterator<Item = String> + '_ {
        self.unnamed
            .values()
            .filter_map(|pending| pending.internal_item_id.clone())
    }

    pub(super) fn buffer_unnamed(
        &mut self,
        item_id: &str,
        output_index: u32,
        frame: EventFrame,
        call: Option<AccumulatedFunctionCall<'_>>,
    ) -> ExecutorResult<()> {
        let bytes = serialize_to_string(&frame.wire)
            .map_err(ExecutorError::JsonError)?
            .len();
        self.charge(bytes)?;
        let pending = self.unnamed.entry(output_index).or_default();
        if let Some(internal_item_id) = call
            .map(|call| call.item.id.as_str())
            .filter(|item_id| !item_id.is_empty())
        {
            pending.internal_item_id = Some(internal_item_id.to_owned());
        } else if pending.internal_item_id.is_none() && !item_id.is_empty() {
            pending.internal_item_id = Some(item_id.to_owned());
        }
        pending.frames.push(frame);
        pending.bytes = pending.bytes.saturating_add(bytes);
        Ok(())
    }

    pub(super) fn take_unnamed(&mut self, output_index: u32) -> Vec<EventFrame> {
        let Some(pending) = self.unnamed.remove(&output_index) else {
            return Vec::new();
        };
        self.bytes = self.bytes.saturating_sub(pending.bytes);
        pending.frames
    }

    pub(super) fn defer_out_of_order(
        &mut self,
        output_index: u32,
        frame: EventFrame,
        call: Option<AccumulatedFunctionCall<'_>>,
        item_type: Option<SSEItemType>,
    ) -> ExecutorResult<()> {
        let mut bytes = serialize_to_string(&frame.wire)
            .map_err(ExecutorError::JsonError)?
            .len();
        let call = call.map(|call| OwnedFunctionCall {
            item: call.item.clone(),
            output_index: call.output_index,
            arguments: call.arguments().to_owned(),
        });
        if let Some(owned) = &call {
            bytes = bytes.saturating_add(owned.arguments.len());
        }
        self.charge(bytes)?;
        let at = self
            .deferred
            .partition_point(|queued| queued.output_index <= output_index);
        self.deferred.insert(
            at,
            DeferredFrame {
                output_index,
                frame,
                call,
                item_type,
                bytes,
            },
        );
        Ok(())
    }

    pub(super) fn pop_ready(&mut self, ready_through: u32) -> Option<DeferredFrame> {
        let next_index = self.deferred.front()?.output_index;
        if next_index > ready_through {
            return None;
        }
        self.pop_all()
    }

    pub(super) fn pop_all(&mut self) -> Option<DeferredFrame> {
        let deferred = self.deferred.pop_front()?;
        self.bytes = self.bytes.saturating_sub(deferred.bytes);
        Some(deferred)
    }

    fn charge(&mut self, bytes: usize) -> ExecutorResult<()> {
        let total = self.bytes.saturating_add(bytes);
        if total > MAX_PENDING_FUNCTION_BYTES {
            return Err(ExecutorError::StreamError(format!(
                "unnamed function-call SSE exceeded {MAX_PENDING_FUNCTION_BYTES} buffered bytes"
            )));
        }
        self.bytes = total;
        Ok(())
    }
}
