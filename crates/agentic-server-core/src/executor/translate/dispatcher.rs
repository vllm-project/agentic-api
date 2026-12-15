use super::client_limit::{ClientCallLimit, is_native_client_call};
use super::pending::{OwnedFunctionCall, UnnamedCallBuffer};
use super::tool_search::ToolSearchStreamState;
use super::{
    CallExecution, HasTranslator, ToolEvent, ToolTranslator, Translation, TranslationContext, TranslationOutcome,
    resolved_output_index,
};
use crate::events::{EventFrame, EventPayload, SSEEventType, SSEItemType};
use crate::executor::accumulator::AccumulatedFunctionCall;
use crate::executor::error::{ExecutorError, ExecutorResult};
use crate::tool::{
    CodexNamespaceHandler, CustomHandler, FunctionHandler, ShellHandler, ToolSearchHandler, ToolType, tool_search,
};
use crate::types::io::{OutputMessage, ReasoningOutput};
use serde_json::Value;
use std::collections::HashMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamTerminalState {
    Open,
    Completed,
    Aborted,
}

#[derive(Debug)]
enum ActiveCall {
    // A client-owned call's translator; an async call's translator marks its items.
    Client(Box<dyn ToolTranslator>),
    // Excess client call suppressed under `parallel_tool_calls: false`.
    DroppedClient,
    // Gateway execution produces this call's public lifecycle.
    Gateway,
}

/// Routes inline to the translator for each call and bounds events awaiting a name.
#[derive(Debug)]
pub(in crate::executor) struct TranslationDispatcher {
    context: TranslationContext,
    active: HashMap<u32, ActiveCall>,
    pending: UnnamedCallBuffer,
    client_limit: ClientCallLimit,
    first_gateway_output_index: Option<u32>,
    tool_search: ToolSearchStreamState,
    terminal: StreamTerminalState,
}

impl TranslationDispatcher {
    pub(in crate::executor) fn new(context: TranslationContext) -> Self {
        let client_limit = ClientCallLimit::new(context.single_client_call());
        Self {
            context,
            active: HashMap::new(),
            pending: UnnamedCallBuffer::default(),
            client_limit,
            first_gateway_output_index: None,
            tool_search: ToolSearchStreamState::default(),
            terminal: StreamTerminalState::Open,
        }
    }

    pub(in crate::executor) fn translate(
        &mut self,
        frame: EventFrame,
        call: Option<AccumulatedFunctionCall<'_>>,
        item_type: Option<SSEItemType>,
    ) -> ExecutorResult<Translation> {
        ToolSearchStreamState::validate_frame(&self.context, &frame)?;
        self.tool_search.track_native_tool_search(&frame)?;
        self.terminal = match frame.event_type {
            SSEEventType::ResponseCompleted => StreamTerminalState::Completed,
            SSEEventType::ResponseFailed | SSEEventType::ResponseIncomplete => StreamTerminalState::Aborted,
            _ => self.terminal,
        };

        if let Some(index) = frame.output_index()
            && self.client_limit.should_defer(index)
        {
            self.pending.defer_out_of_order(index, frame, call, item_type)?;
            return Ok(Translation {
                frames: Vec::new(),
                defer_from_output_index: self.defer_from_output_index(),
            });
        }

        let is_terminal = matches!(
            frame.event_type,
            SSEEventType::ResponseCompleted | SSEEventType::ResponseFailed | SSEEventType::ResponseIncomplete
        );
        let mut frames = Vec::new();
        if is_terminal {
            self.drain_all_deferred(&mut frames)?;
        }
        frames.extend(self.translate_single(frame, call, item_type)?);
        while let Some(deferred) = self.pending.pop_ready(self.client_limit.next_unclassified()) {
            let borrowed = deferred.call.as_ref().map(OwnedFunctionCall::as_borrowed);
            frames.extend(self.translate_single(deferred.frame, borrowed, deferred.item_type)?);
        }

        Ok(Translation {
            frames,
            defer_from_output_index: self.defer_from_output_index(),
        })
    }

    /// Drains any out-of-order frames still buffered when a lenient stream ends or cuts before
    /// an earlier `output_index` ever arrived.
    pub(in crate::executor) fn flush_pending(&mut self) -> ExecutorResult<Option<Translation>> {
        if !self.pending.has_deferred() {
            return Ok(None);
        }
        let mut frames = Vec::new();
        self.drain_all_deferred(&mut frames)?;
        Ok(Some(Translation {
            frames,
            defer_from_output_index: self.defer_from_output_index(),
        }))
    }

    fn drain_all_deferred(&mut self, frames: &mut Vec<EventFrame>) -> ExecutorResult<()> {
        while let Some(deferred) = self.pending.pop_all() {
            let borrowed = deferred.call.as_ref().map(OwnedFunctionCall::as_borrowed);
            frames.extend(self.translate_single(deferred.frame, borrowed, deferred.item_type)?);
        }
        Ok(())
    }

    fn translate_single(
        &mut self,
        frame: EventFrame,
        call: Option<AccumulatedFunctionCall<'_>>,
        item_type: Option<SSEItemType>,
    ) -> ExecutorResult<Vec<EventFrame>> {
        let mut frames = match &frame.payload {
            EventPayload::OutputItemAdded {
                item_id,
                item_type: SSEItemType::FunctionCall,
                output_index,
                name: Some(name),
                ..
            } => self.start_call(
                item_id,
                name,
                resolved_output_index(*output_index)?,
                Some(frame.clone()),
                call,
            )?,
            EventPayload::OutputItemAdded {
                item_id,
                item_type: SSEItemType::FunctionCall,
                output_index,
                name: None,
                ..
            } => {
                let item_id = item_id.clone();
                self.pending
                    .buffer_unnamed(&item_id, resolved_output_index(*output_index)?, frame, call)?;
                Vec::new()
            }
            EventPayload::OutputItemAdded {
                item_type: added_type,
                output_index,
                ..
            } if is_native_client_call(*added_type, frame.wire.rest.get("item")) => {
                self.admit_native_client_call(resolved_output_index(*output_index)?, frame)
            }
            EventPayload::FunctionCallArgsDelta {
                item_id, output_index, ..
            } => self.translate_delta(item_id, resolved_output_index(*output_index)?, frame.clone(), call)?,
            EventPayload::FunctionCallArgsDone {
                item_id,
                name,
                output_index,
                ..
            } => self.finish_arguments(
                item_id,
                name,
                resolved_output_index(*output_index)?,
                frame.clone(),
                call,
            )?,
            EventPayload::OutputItemDone {
                item_id,
                item_type: SSEItemType::FunctionCall,
                output_index,
                item,
            } => {
                let name = item.get("name").and_then(Value::as_str).unwrap_or_default();
                self.finish_call(
                    item_id,
                    name,
                    resolved_output_index(*output_index)?,
                    frame.clone(),
                    call,
                )?
            }
            EventPayload::OutputItemDone {
                item_type: done_type,
                output_index,
                item,
                ..
            } if is_native_client_call(*done_type, Some(item)) => {
                self.finish_native_client_call(resolved_output_index(*output_index)?, frame)
            }
            _ if frame
                .output_index()
                .is_some_and(|index| matches!(self.active.get(&index), Some(ActiveCall::DroppedClient))) =>
            {
                Vec::new()
            }
            _ => {
                if matches!(
                    frame.payload,
                    EventPayload::OutputItemAdded { .. } | EventPayload::OutputItemDone { .. }
                ) && let Some(index) = frame.output_index()
                {
                    self.client_limit.mark_classified(index);
                }
                vec![frame]
            }
        };
        self.client_limit.shift_frames(&mut frames);
        for frame in &mut frames {
            if let Some(Value::String(id)) = frame.wire.rest.get_mut("item_id") {
                match item_type {
                    Some(SSEItemType::Message) => OutputMessage::normalize_public_id(id),
                    Some(SSEItemType::Reasoning) => ReasoningOutput::normalize_public_id(id),
                    _ => {}
                }
            }
            self.context.restore_stream_event_wire(&mut frame.wire)?;
        }
        Ok(frames)
    }

    fn admit_native_client_call(&mut self, output_index: u32, frame: EventFrame) -> Vec<EventFrame> {
        self.client_limit.mark_classified(output_index);
        if self.client_limit.admit(output_index) {
            vec![frame]
        } else {
            self.active.insert(output_index, ActiveCall::DroppedClient);
            self.client_limit.mark_dropped(output_index);
            Vec::new()
        }
    }

    fn finish_native_client_call(&mut self, output_index: u32, frame: EventFrame) -> Vec<EventFrame> {
        self.client_limit.mark_classified(output_index);
        if matches!(self.active.remove(&output_index), Some(ActiveCall::DroppedClient))
            || !self.client_limit.admit(output_index)
        {
            self.client_limit.mark_dropped(output_index);
            Vec::new()
        } else {
            vec![frame]
        }
    }

    /// Tool-search and withheld-function rules for a complete JSON body, before it is folded.
    pub(in crate::executor) fn validate_json_body(&self, body: &str) -> ExecutorResult<()> {
        tool_search::validate_blocking_response(
            body,
            |name| self.context.is_client_tool_search(name),
            |name| self.context.is_hosted_tool_search(name),
            self.context.withheld_function_names(),
        )?;
        Ok(())
    }

    pub(in crate::executor) fn finish(self) -> ExecutorResult<TranslationOutcome> {
        let unfinished_tool_search_item_ids = self.unfinished_tool_search_item_ids();
        if self.terminal != StreamTerminalState::Aborted
            && (!unfinished_tool_search_item_ids.is_empty() || self.tool_search.has_unfinished_native())
        {
            return Err(tool_search::invalid_upstream_search_call().into());
        }
        Ok(TranslationOutcome {
            context: self.context,
            unfinished_tool_search_item_ids,
        })
    }

    fn translate_tool_event(
        translator: &mut dyn ToolTranslator,
        event: ToolEvent<'_>,
        call: Option<AccumulatedFunctionCall<'_>>,
    ) -> ExecutorResult<Vec<EventFrame>> {
        // Each generated frame inherits its source event's attribution. In
        // particular, replayed unnamed-call frames retain their own metadata;
        // neither the resolving event nor the embedded item supplies a default.
        let agent = match &event {
            ToolEvent::Added { original, .. } => original.as_ref().and_then(|frame| frame.wire.agent.clone()),
            ToolEvent::Delta(frame) | ToolEvent::ArgumentsDone(frame) | ToolEvent::Done(frame) => {
                frame.wire.agent.clone()
            }
        };
        let mut frames = translator.translate(event, call)?;
        for frame in &mut frames {
            frame.wire.agent.clone_from(&agent);
        }
        Ok(frames)
    }

    fn start_call(
        &mut self,
        item_id: &str,
        name: &str,
        output_index: u32,
        original: Option<EventFrame>,
        call: Option<AccumulatedFunctionCall<'_>>,
    ) -> ExecutorResult<Vec<EventFrame>> {
        self.client_limit.mark_classified(output_index);
        if !self.context.is_client_call(name) {
            return Ok(self.start_gateway_call(name, output_index));
        }
        if !self.client_limit.admit(output_index) {
            self.active.insert(output_index, ActiveCall::DroppedClient);
            self.client_limit.mark_dropped(output_index);
            return Ok(Vec::new());
        }
        let execution = if self.context.is_async_tool(name) {
            CallExecution::Async
        } else {
            CallExecution::Sync
        };
        let tool_type = self.context.tool_type(name);
        // Exhaustive routing is the extension point for supported tool types; a gateway tool type is
        // never a client call.
        let mut translator: Box<dyn ToolTranslator> = match tool_type {
            ToolType::Function => Box::new(FunctionHandler::new_translator(execution)),
            ToolType::CodexNamespace => Box::new(CodexNamespaceHandler::new_translator(execution)),
            ToolType::Custom => Box::new(CustomHandler::new_translator(execution)),
            ToolType::Shell => Box::new(ShellHandler::new_translator(execution)),
            ToolType::ToolSearch => Box::new(ToolSearchHandler::new_translator(execution)),
            ToolType::Mcp
            | ToolType::WebSearch
            | ToolType::WebFetch
            | ToolType::FileSearch
            | ToolType::CodeInterpreter => return Ok(self.start_gateway_call(name, output_index)),
        };
        let frames = Self::translate_tool_event(
            translator.as_mut(),
            ToolEvent::Added {
                item_id,
                name,
                output_index,
                original,
            },
            call,
        )?;
        if tool_type == ToolType::ToolSearch {
            let call = call.ok_or_else(|| ExecutorError::Tool(tool_search::invalid_upstream_search_call()))?;
            self.tool_search.start_synthetic(output_index, &call.item.call_id)?;
        }
        self.active.insert(output_index, ActiveCall::Client(translator));
        Ok(frames)
    }

    /// A call the gateway executes: it enters no client delivery. The coordinator produces encrypted public
    /// collaboration items, so a plaintext collaboration call does not hold back the client output after it.
    fn start_gateway_call(&mut self, name: &str, output_index: u32) -> Vec<EventFrame> {
        self.active.insert(output_index, ActiveCall::Gateway);
        if !self.context.is_collaboration(name)
            && self.first_gateway_output_index.is_none_or(|first| output_index < first)
        {
            self.first_gateway_output_index = Some(output_index);
        }
        Vec::new()
    }

    fn translate_delta(
        &mut self,
        item_id: &str,
        output_index: u32,
        original: EventFrame,
        call: Option<AccumulatedFunctionCall<'_>>,
    ) -> ExecutorResult<Vec<EventFrame>> {
        match self.active.get_mut(&output_index) {
            Some(ActiveCall::Client(client)) => {
                Self::translate_tool_event(client.as_mut(), ToolEvent::Delta(original), call)
            }
            Some(ActiveCall::Gateway | ActiveCall::DroppedClient) => Ok(Vec::new()),
            None => {
                self.pending.buffer_unnamed(item_id, output_index, original, call)?;
                Ok(Vec::new())
            }
        }
    }

    fn finish_arguments(
        &mut self,
        item_id: &str,
        name: &str,
        output_index: u32,
        original: EventFrame,
        call: Option<AccumulatedFunctionCall<'_>>,
    ) -> ExecutorResult<Vec<EventFrame>> {
        let mut frames = self.resolve_pending(item_id, name, output_index, call)?;
        match self.active.get_mut(&output_index) {
            Some(ActiveCall::Client(client)) => frames.extend(Self::translate_tool_event(
                client.as_mut(),
                ToolEvent::ArgumentsDone(original),
                call,
            )?),
            Some(ActiveCall::Gateway | ActiveCall::DroppedClient) => {}
            None => frames.push(original),
        }
        Ok(frames)
    }

    fn finish_call(
        &mut self,
        item_id: &str,
        name: &str,
        output_index: u32,
        original: EventFrame,
        call: Option<AccumulatedFunctionCall<'_>>,
    ) -> ExecutorResult<Vec<EventFrame>> {
        let mut frames = self.resolve_pending(item_id, name, output_index, call)?;
        match self.active.remove(&output_index) {
            Some(ActiveCall::Client(mut client)) => {
                frames.extend(Self::translate_tool_event(
                    client.as_mut(),
                    ToolEvent::Done(original),
                    call,
                )?);
                if client.unfinished_tool_search_item_id().is_some() {
                    self.active.insert(output_index, ActiveCall::Client(client));
                }
            }
            Some(ActiveCall::Gateway | ActiveCall::DroppedClient) => {}
            None => frames.push(original),
        }
        Ok(frames)
    }

    fn resolve_pending(
        &mut self,
        item_id: &str,
        name: &str,
        output_index: u32,
        call: Option<AccumulatedFunctionCall<'_>>,
    ) -> ExecutorResult<Vec<EventFrame>> {
        if self.active.contains_key(&output_index) {
            return Ok(Vec::new());
        }

        let pending = self.pending.take_unnamed(output_index);
        let original_added = pending.iter().find(|frame| {
            matches!(
                frame.payload,
                EventPayload::OutputItemAdded {
                    item_type: SSEItemType::FunctionCall,
                    ..
                }
            )
        });
        let mut frames = self.start_call(item_id, name, output_index, original_added.cloned(), call)?;

        for frame in pending {
            if let EventPayload::FunctionCallArgsDelta { output_index, .. } = &frame.payload {
                frames.extend(self.translate_delta(
                    item_id,
                    resolved_output_index(*output_index)?,
                    frame.clone(),
                    call,
                )?);
            }
        }
        Ok(frames)
    }

    fn unfinished_tool_search_item_ids(&self) -> std::collections::HashSet<String> {
        let active = self.active.values().filter_map(|active| match active {
            ActiveCall::Client(client) => client.unfinished_tool_search_item_id().map(str::to_owned),
            ActiveCall::Gateway | ActiveCall::DroppedClient => None,
        });
        let pending = self
            .context
            .tool_search_is_active()
            .then(|| self.pending.unfinished_item_ids())
            .into_iter()
            .flatten();
        active.chain(pending).collect()
    }

    pub(in crate::executor) fn defer_from_output_index(&self) -> Option<u32> {
        let out_of_order_boundary = (self.client_limit.is_enabled() && self.pending.has_deferred())
            .then_some(self.client_limit.next_unclassified());
        self.first_gateway_output_index
            .into_iter()
            .chain(self.pending.min_unnamed_index())
            .chain(out_of_order_boundary)
            .min()
            .map(|index| self.client_limit.shifted_index(index))
    }
}
