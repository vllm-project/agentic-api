//! Project grounded file citations from validated message completions.

use std::collections::{BTreeMap, HashMap};

use serde_json::Value;

use crate::events::{EventFrame, EventPayload, SSEEventType, SSEItemType, WireEvent};
use crate::executor::error::ExecutorResult;
use crate::types::io::FileCitation;

const ANNOTATION_ADDED: &str = "response.output_text.annotation.added";

#[derive(Debug, Default)]
pub(super) struct FileCitationEvents {
    message_parts: HashMap<u64, BTreeMap<usize, PartProgress>>,
}

#[derive(Debug, Default)]
struct PartProgress {
    projected: bool,
    last_suppressed_index: Option<u64>,
    suppressed_annotations: u64,
}

impl FileCitationEvents {
    pub(super) fn project(&mut self, frames: &mut Vec<EventFrame>) -> ExecutorResult<()> {
        let mut index = 0;
        while index < frames.len() {
            let frame = &mut frames[index];
            if frame.wire.event_type.as_deref() == Some(ANNOTATION_ADDED) && !self.project_upstream_annotation(frame) {
                frames.remove(index);
                continue;
            }
            let events = self.before_done(&frames[index])?;
            let event_count = events.len();
            if event_count > 0 {
                frames.splice(index..index, events);
            }
            index += event_count + 1;
        }
        Ok(())
    }

    fn project_upstream_annotation(&mut self, frame: &mut EventFrame) -> bool {
        let file_citation = frame.wire.rest.get("annotation").is_some_and(is_file_citation);
        let progress = frame
            .wire
            .output_index
            .and_then(|index| self.message_parts.get_mut(&index))
            .and_then(|parts| {
                let index = frame.wire.rest.get("content_index")?.as_u64()?;
                parts.get_mut(&usize::try_from(index).ok()?)
            });
        if let (Some(part), Some(index)) = (
            progress,
            frame.wire.rest.get("annotation_index").and_then(Value::as_u64),
        ) && part.last_suppressed_index.is_none_or(|previous| previous < index)
        {
            if file_citation {
                part.last_suppressed_index = Some(index);
                part.suppressed_annotations += 1;
            } else if part.suppressed_annotations > 0 {
                // Grounding appends file citations after the other annotations.
                // Close known earlier file slots while preserving upstream delivery order.
                frame.wire.rest.insert(
                    "annotation_index".into(),
                    index.saturating_sub(part.suppressed_annotations).into(),
                );
            }
        }
        !file_citation
    }

    fn before_done(&mut self, frame: &EventFrame) -> ExecutorResult<Vec<EventFrame>> {
        let Some(output_index) = frame.wire.output_index else {
            return Ok(Vec::new());
        };
        let mut events = Vec::new();
        match &frame.payload {
            EventPayload::TextDelta { content_index, .. } | EventPayload::TextDone { content_index, .. } => {
                self.message_parts
                    .entry(output_index)
                    .or_default()
                    .entry(*content_index as usize)
                    .or_default();
            }
            EventPayload::ContentPartDone { content_index, .. } => {
                let content_index = *content_index as usize;
                self.message_parts
                    .entry(output_index)
                    .or_default()
                    .entry(content_index)
                    .or_default()
                    .projected = true;
                if let (Some(item_id), Some(part)) = (
                    frame.wire.rest.get("item_id").and_then(Value::as_str),
                    frame.wire.rest.get("part"),
                ) {
                    Self::append_part(frame, &mut events, item_id, output_index, content_index, part)?;
                }
            }
            EventPayload::OutputItemDone {
                item_type: SSEItemType::Message,
                ..
            } => {
                let observed = self.message_parts.remove(&output_index).unwrap_or_default();
                if let Some(item) = frame.wire.rest.get("item")
                    && let (Some(item_id), Some(parts)) = (
                        item.get("id").and_then(Value::as_str),
                        item.get("content").and_then(Value::as_array),
                    )
                {
                    // The accumulator compares the item snapshot to observed
                    // parts in stream-index order. Some providers start at 1.
                    let mut next_index = observed
                        .last_key_value()
                        .map_or(0, |(index, _)| index.saturating_add(1));
                    let mut observed = observed.into_iter();
                    for part in parts {
                        let (content_index, progress) = observed.next().unwrap_or_else(|| {
                            let index = next_index;
                            next_index = next_index.saturating_add(1);
                            (index, PartProgress::default())
                        });
                        if !progress.projected {
                            Self::append_part(frame, &mut events, item_id, output_index, content_index, part)?;
                        }
                    }
                }
            }
            EventPayload::OutputItemDone { .. } => {
                self.message_parts.remove(&output_index);
            }
            _ => {}
        }
        Ok(events)
    }

    fn append_part(
        frame: &EventFrame,
        events: &mut Vec<EventFrame>,
        item_id: &str,
        output_index: u64,
        content_index: usize,
        part: &Value,
    ) -> ExecutorResult<()> {
        if part.get("type").and_then(Value::as_str) != Some("output_text") {
            return Ok(());
        }
        let Some(annotations) = part.get("annotations").and_then(Value::as_array) else {
            return Ok(());
        };
        for (annotation_index, value) in annotations
            .iter()
            .enumerate()
            .filter(|(_, value)| is_file_citation(value))
        {
            let annotation: FileCitation = serde_json::from_value(value.clone())?;
            let mut wire = WireEvent::new(ANNOTATION_ADDED);
            wire.output_index = Some(output_index);
            wire.agent.clone_from(&frame.wire.agent);
            wire.rest.insert("item_id".into(), item_id.into());
            wire.rest.insert("content_index".into(), content_index.into());
            wire.rest.insert("annotation_index".into(), annotation_index.into());
            wire.rest.insert("annotation".into(), serde_json::to_value(annotation)?);
            events.push(EventFrame {
                event_type: SSEEventType::Other,
                payload: EventPayload::None,
                wire,
            });
        }
        Ok(())
    }
}

fn is_file_citation(annotation: &Value) -> bool {
    annotation.get("type").and_then(Value::as_str) == Some("file_citation")
}
