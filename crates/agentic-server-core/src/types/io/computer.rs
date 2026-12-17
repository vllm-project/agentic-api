//! Wire types for the client-executed `computer` tool: `computer_call`, its ordered actions, and
//! `computer_call_output` carrying a `computer_screenshot`.
//!
//! The shapes follow the `OpenAI` reference recordings in `tests/cassettes/computer`. Fields the
//! provider sends but this gateway does not interpret are kept in `extra`, so a stored item is
//! returned exactly as it was received.

use std::collections::{HashMap, HashSet};

use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

use super::input::{InputImageContent, InputItem, InputTextContent, ToolCallOutput, ToolOutputContent};
use super::multi_agent::AgentAttribution;
use crate::types::event::MessageStatus;
use crate::types::tools::names::COMPUTER_FUNCTION_NAME;

/// Screenshots the gateway supplies that the model is sent: the most recent ones. Older ones become
/// [`SCREENSHOT_NOT_RETAINED`], so a long loop or lineage does not resend every screen.
pub(crate) const MAX_RETAINED_SCREENSHOTS: usize = 3;

/// Which screenshots of a sequence of items the model is no longer sent: of the screenshots the gateway itself
/// supplies, all but the last [`MAX_RETAINED_SCREENSHOTS`]. Those are this response's own computer outputs, lowered
/// with their image, and every screenshot kept as a file, which the gateway fetches whoever ran its call. A
/// screenshot a client sent inline is sent as given, as `OpenAI` does, and is not counted.
///
/// Each screenshot is judged by its position, so repeated outputs for one call are judged one by one: build the
/// window over the sequence a caller walks, then ask [`Self::outdated`] about each of its items, in order.
#[derive(Debug, Default)]
pub(crate) struct ScreenshotWindow {
    computer_calls: HashSet<String>,
    /// Outdated screenshots not yet reached.
    remaining: usize,
}

impl ScreenshotWindow {
    /// The window over `items`. `server_computer` says whether the request declares a computer tool the gateway runs:
    /// only then is a function call named `computer` taken as one of this response's own computer calls, since that
    /// declaration refuses another tool of the name. Without it, such a call is the client's own function, sent as
    /// given. A lineage that called its own `computer` function and later declares the gateway's computer has those
    /// earlier calls counted too.
    pub(crate) fn over<'a, I>(items: I, server_computer: bool) -> Self
    where
        I: IntoIterator<Item = &'a InputItem>,
        I::IntoIter: Clone,
    {
        let items = items.into_iter();
        let computer_calls = items
            .clone()
            .filter(|_| server_computer)
            .filter_map(|item| match item {
                InputItem::FunctionCall(call) if call.name == COMPUTER_FUNCTION_NAME => Some(call.call_id.clone()),
                _ => None,
            })
            .collect();
        let mut window = Self {
            computer_calls,
            remaining: 0,
        };
        let supplied = items.filter(|item| window.counts(item)).count();
        window.remaining = supplied.saturating_sub(MAX_RETAINED_SCREENSHOTS);
        window
    }

    /// Whether `item`, the next item of the sequence, is a screenshot the model is no longer sent.
    pub(crate) fn outdated(&mut self, item: &InputItem) -> bool {
        if self.remaining == 0 || !self.counts(item) {
            return false;
        }
        self.remaining -= 1;
        true
    }

    fn counts(&self, item: &InputItem) -> bool {
        match item {
            InputItem::ComputerCallOutput(output) => output.output.image().file_id.is_some(),
            InputItem::FunctionCallOutput(output) => {
                self.computer_calls.contains(output.call_id.as_str())
                    && matches!(&output.output, ToolCallOutput::Content(parts)
                        if parts.iter().any(|part| matches!(part, ToolOutputContent::InputImage(_))))
            }
            _ => false,
        }
    }
}

/// Replaces the images of a lowered computer output with the [`SCREENSHOT_NOT_RETAINED`] note. Returns the bytes of
/// the images dropped.
pub(crate) fn forget_screenshot(output: &mut ToolCallOutput) -> usize {
    let ToolCallOutput::Content(parts) = output else {
        return 0;
    };
    let mut dropped = 0;
    for part in parts.iter_mut() {
        if let ToolOutputContent::InputImage(image) = part {
            dropped += image.image_url.as_ref().map_or(0, String::len);
            *part = ToolOutputContent::InputText(InputTextContent::new(SCREENSHOT_NOT_RETAINED));
        }
    }
    dropped
}

/// Forgets each screenshot of `items` that the model is no longer sent (see [`ScreenshotWindow`]), as lowering does,
/// for a request built from these items that declares no tools: a compaction summary is sent the screenshots its
/// source request is sent.
pub(crate) fn forget_outdated_screenshots(items: &mut [InputItem], server_computer: bool) {
    let mut window = ScreenshotWindow::over(items.iter(), server_computer);
    for item in items.iter_mut() {
        if !window.outdated(item) {
            continue;
        }
        if let InputItem::FunctionCallOutput(output) = item {
            forget_screenshot(&mut output.output);
        } else if let InputItem::ComputerCallOutput(output) = item {
            output.drop_screenshot();
        }
    }
}

/// What the model reads in place of a screenshot that was not kept: a gateway-executed call's output after its
/// response, unless the declaration kept the screenshot as a file.
pub(crate) const SCREENSHOT_NOT_RETAINED: &str =
    "Screenshot not retained. The screen may have changed since; take a screenshot to see it.";

/// Lifecycle status of a computer call or computer call output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum ComputerCallStatus {
    InProgress,
    Completed,
    Incomplete,
}

impl From<MessageStatus> for ComputerCallStatus {
    fn from(status: MessageStatus) -> Self {
        match status {
            MessageStatus::InProgress => Self::InProgress,
            MessageStatus::Completed => Self::Completed,
        }
    }
}

/// Mouse button named by a click action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum ComputerMouseButton {
    Left,
    Right,
    Wheel,
    Back,
    Forward,
}

/// One point of a drag path, in screenshot pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ComputerPoint {
    pub x: i64,
    pub y: i64,
}

/// Modifier keys held during a pointer action.
///
/// The outer `Option` is whether the field was sent; the inner one keeps an explicit `null`,
/// which the provider emits on clicks (`"keys": null`).
pub type ComputerModifierKeys = Option<Option<Vec<String>>>;

/// One action of a computer call, executed in order by the client.
///
/// The set is closed on purpose: the provider rejects any other `type` on input with
/// `invalid_request_error` (recorded in `computer-openai-reference-errors-*`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ComputerAction {
    Click {
        button: ComputerMouseButton,
        x: i64,
        y: i64,
        #[serde(default, deserialize_with = "present", skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "openapi", schema(value_type = Option<Vec<String>>))]
        keys: ComputerModifierKeys,
    },
    DoubleClick {
        x: i64,
        y: i64,
        #[serde(default, deserialize_with = "present", skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "openapi", schema(value_type = Option<Vec<String>>))]
        keys: ComputerModifierKeys,
    },
    Drag {
        path: Vec<ComputerPoint>,
        #[serde(default, deserialize_with = "present", skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "openapi", schema(value_type = Option<Vec<String>>))]
        keys: ComputerModifierKeys,
    },
    Keypress {
        keys: Vec<String>,
    },
    Move {
        x: i64,
        y: i64,
        #[serde(default, deserialize_with = "present", skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "openapi", schema(value_type = Option<Vec<String>>))]
        keys: ComputerModifierKeys,
    },
    Screenshot,
    Scroll {
        x: i64,
        y: i64,
        scroll_x: i64,
        scroll_y: i64,
        #[serde(default, deserialize_with = "present", skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "openapi", schema(value_type = Option<Vec<String>>))]
        keys: ComputerModifierKeys,
    },
    Type {
        text: String,
    },
    Wait,
}

/// Marks a field as sent, keeping an explicit `null` as `Some(None)`.
fn present<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

/// A safety check the provider reported on a computer call, or the client acknowledged on its output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ComputerSafetyCheck {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// A model-generated request to perform UI actions and return a screenshot.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ComputerCall {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<AgentAttribution>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub call_id: String,
    /// Absent on a call cut off before its actions were generated (`status: incomplete`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actions: Option<Vec<ComputerAction>>,
    /// Reported only by a provider that raises safety checks; never synthesized here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_safety_checks: Option<Vec<ComputerSafetyCheck>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<ComputerCallStatus>,
    #[serde(default, flatten)]
    pub extra: HashMap<String, Value>,
}

/// The screen image returned for a computer call.
///
/// The provider also accepts an `input_image` part here (recorded); the tag is kept as sent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ComputerScreenshot {
    ComputerScreenshot(InputImageContent),
    InputImage(InputImageContent),
}

impl ComputerScreenshot {
    #[must_use]
    pub fn image(&self) -> &InputImageContent {
        match self {
            Self::ComputerScreenshot(image) | Self::InputImage(image) => image,
        }
    }

    pub fn image_mut(&mut self) -> &mut InputImageContent {
        match self {
            Self::ComputerScreenshot(image) | Self::InputImage(image) => image,
        }
    }
}

/// The client's result for a computer call: the screen after its actions ran.
#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ComputerCallOutputMessage {
    #[serde(default)]
    pub id: Option<String>,
    pub call_id: String,
    pub output: ComputerScreenshot,
    #[serde(default)]
    pub acknowledged_safety_checks: Option<Vec<ComputerSafetyCheck>>,
    #[serde(default)]
    pub status: Option<ComputerCallStatus>,
    #[serde(default, flatten)]
    pub extra: HashMap<String, Value>,
    /// Presentation only: a listing shows the screenshot's `image_url` only when it includes
    /// `computer_call_output.output.image_url`, as `OpenAI` does. Stored history keeps the image.
    #[serde(skip)]
    #[cfg_attr(feature = "openapi", schema(ignore))]
    pub(crate) omit_image_url: bool,
}

impl Serialize for ComputerCallOutputMessage {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut item = serializer.serialize_map(None)?;
        if let Some(id) = &self.id {
            item.serialize_entry("id", id)?;
        }
        item.serialize_entry("call_id", &self.call_id)?;
        item.serialize_entry(
            "output",
            &ScreenshotView {
                screenshot: &self.output,
                omit_image_url: self.omit_image_url,
            },
        )?;
        if let Some(checks) = &self.acknowledged_safety_checks {
            item.serialize_entry("acknowledged_safety_checks", checks)?;
        }
        if let Some(status) = &self.status {
            item.serialize_entry("status", status)?;
        }
        for (key, value) in &self.extra {
            item.serialize_entry(key, value)?;
        }
        item.end()
    }
}

/// A screenshot as stored, or as listed without its `image_url` when the listing omits it.
struct ScreenshotView<'a> {
    screenshot: &'a ComputerScreenshot,
    omit_image_url: bool,
}

impl Serialize for ScreenshotView<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let (kind, image) = match self.screenshot {
            ComputerScreenshot::ComputerScreenshot(image) => ("computer_screenshot", image),
            ComputerScreenshot::InputImage(image) => ("input_image", image),
        };
        let mut output = serializer.serialize_map(None)?;
        output.serialize_entry("type", kind)?;
        // A listing that omits the image shows both sources, as the provider lists them: `image_url: null`.
        if self.omit_image_url {
            output.serialize_entry("file_id", &image.file_id)?;
            output.serialize_entry("image_url", &None::<String>)?;
        } else {
            if let Some(file_id) = &image.file_id {
                output.serialize_entry("file_id", file_id)?;
            }
            if let Some(image_url) = &image.image_url {
                output.serialize_entry("image_url", image_url)?;
            }
        }
        if let Some(detail) = &image.detail {
            output.serialize_entry("detail", detail)?;
        }
        for (key, value) in &image.extra {
            output.serialize_entry(key, value)?;
        }
        output.end()
    }
}

/// Why a computer call or output cannot be accepted as input; request validation reports the recorded wording.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ComputerItemError {
    #[error("a computer screenshot must name exactly one of `file_id` or `image_url`")]
    ScreenshotSource,
    #[error("a replayed computer call must carry `actions` and no legacy `action`")]
    ActionsRequired,
}

impl ComputerCall {
    /// A replayed call carries its batched `actions` and no legacy single `action`; the provider
    /// refuses either missing actions or the legacy field with the same message (recorded).
    ///
    /// # Errors
    /// [`ComputerItemError::ActionsRequired`] otherwise.
    pub fn validate_input(&self) -> Result<(), ComputerItemError> {
        if self.actions.is_none() || self.extra.contains_key("action") {
            return Err(ComputerItemError::ActionsRequired);
        }
        Ok(())
    }
}

impl ComputerCallOutputMessage {
    /// A screenshot a client supplies names exactly one source: `image_url` or `file_id`.
    ///
    /// # Errors
    /// [`ComputerItemError::ScreenshotSource`] when both or neither are set.
    pub fn validate_input(&self) -> Result<(), ComputerItemError> {
        if !self.has_screenshot_source() {
            return Err(ComputerItemError::ScreenshotSource);
        }
        self.validate_history()
    }

    /// A screenshot in history names at most one source. A gateway-executed call's output has none unless its
    /// declaration kept the screenshot as a file.
    ///
    /// # Errors
    /// [`ComputerItemError::ScreenshotSource`] when both are set.
    pub fn validate_history(&self) -> Result<(), ComputerItemError> {
        let image = self.output.image();
        if image.image_url.is_some() && image.file_id.is_some() {
            return Err(ComputerItemError::ScreenshotSource);
        }
        Ok(())
    }

    /// Removes the screenshot's image, which the model then reads as the "not retained" note.
    pub(crate) fn drop_screenshot(&mut self) {
        let image = self.output.image_mut();
        image.image_url = None;
        image.file_id = None;
    }

    /// Whether the screenshot carries an image: an `image_url` or a `file_id`.
    #[must_use]
    pub fn has_screenshot_source(&self) -> bool {
        let image = self.output.image();
        image.image_url.is_some() || image.file_id.is_some()
    }
}

#[cfg(test)]
mod tests;
