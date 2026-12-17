//! The `file_id` references in a request's input, which the executor resolves before inference.

use super::validation::{content_location, output_location};
use super::window::expand_carried_windows;
use super::{
    InputContent, InputItem, InputMessage, InputMessageContent, ResponsesInput, ToolCallOutput, ToolOutputContent,
};
use crate::types::io::computer::ScreenshotWindow;

/// One `file_id` reference in the request input and where it appears.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FileReference {
    /// The client's `file_id`.
    pub(crate) file_id: String,
    /// The wire part type that carries the reference: `input_file` or `input_image`.
    pub(crate) part: &'static str,
    /// The request position: `input[i].content[p]` or `input[i].output[p]`.
    pub(crate) location: String,
}

/// Every `file_id` reference in `input`, in request order, with its position.
///
/// Carried compaction windows are expanded so a restored window's retained messages are
/// included. The executor resolves each reference before building the model-facing request;
/// split execution rejects input that has any.
pub(crate) fn file_references(input: &ResponsesInput) -> Vec<FileReference> {
    collect_file_references(input, None)
}

/// [`file_references`] without the screenshots the model is no longer sent (see [`ScreenshotWindow`]), for a request
/// that declares a computer the gateway runs when `server_computer` is set.
pub(crate) fn model_file_references(input: &ResponsesInput, server_computer: bool) -> Vec<FileReference> {
    collect_file_references(input, Some(server_computer))
}

/// `window` is `Some(server_computer)` to leave out outdated screenshots, `None` to collect every reference.
fn collect_file_references(input: &ResponsesInput, window: Option<bool>) -> Vec<FileReference> {
    let items = expand_carried_windows(input.input_items());
    let mut window = window.map_or_else(ScreenshotWindow::default, |server_computer| {
        ScreenshotWindow::over(items.iter().map(AsRef::as_ref), server_computer)
    });
    let mut references = Vec::new();
    for (item_index, item) in items.iter().enumerate() {
        // An outdated screenshot is not read; lowering replaces only the images of an outdated output, so its other
        // attachments are still read.
        let outdated = window.outdated(item);
        match item.as_ref() {
            InputItem::Message(message) => collect_message_references(message, item_index, &mut references),
            InputItem::FunctionCallOutput(output) => {
                collect_tool_output_references(&output.output, item_index, outdated, &mut references);
            }
            InputItem::CustomToolCallOutput(output) => {
                collect_tool_output_references(&output.output, item_index, false, &mut references);
            }
            InputItem::ComputerCallOutput(_) if outdated => {}
            InputItem::ComputerCallOutput(output) => {
                if let Some(file_id) = output.output.image().file_id.as_deref() {
                    references.push(FileReference {
                        file_id: file_id.to_owned(),
                        part: "computer_screenshot",
                        location: format!("input[{item_index}].output"),
                    });
                }
            }
            _ => {}
        }
    }
    references
}

fn collect_message_references(message: &InputMessage, item_index: usize, references: &mut Vec<FileReference>) {
    let InputMessageContent::Parts(parts) = &message.content else {
        return;
    };
    for (part_index, part) in parts.iter().enumerate() {
        let reference = match part {
            InputContent::InputFile(file) => file.file_id.as_deref().map(|file_id| (file_id, "input_file")),
            InputContent::InputImage(image) => image.file_id.as_deref().map(|file_id| (file_id, "input_image")),
            _ => None,
        };
        if let Some((file_id, part)) = reference {
            references.push(FileReference {
                file_id: file_id.to_owned(),
                part,
                location: content_location(item_index, part_index),
            });
        }
    }
}

/// The file references of a tool output's parts; `skip_images` leaves out its images, which the model is not sent.
fn collect_tool_output_references(
    output: &ToolCallOutput,
    item_index: usize,
    skip_images: bool,
    references: &mut Vec<FileReference>,
) {
    let ToolCallOutput::Content(parts) = output else {
        return;
    };
    for (part_index, part) in parts.iter().enumerate() {
        let reference = match part {
            ToolOutputContent::InputFile(file) => file.file_id.as_deref().map(|file_id| (file_id, "input_file")),
            ToolOutputContent::InputImage(_) if skip_images => None,
            ToolOutputContent::InputImage(image) => image.file_id.as_deref().map(|file_id| (file_id, "input_image")),
            ToolOutputContent::InputText(_) => None,
        };
        if let Some((file_id, part)) = reference {
            references.push(FileReference {
                file_id: file_id.to_owned(),
                part,
                location: output_location(item_index, part_index),
            });
        }
    }
}
