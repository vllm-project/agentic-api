//! Wire types for the client-executed `computer` tool: `computer_call`, its ordered actions, and
//! `computer_call_output` carrying a `computer_screenshot`.
//!
//! The shapes follow the `OpenAI` reference recordings in `tests/cassettes/computer`. Fields the
//! provider sends but this gateway does not interpret are kept in `extra`, so a stored item is
//! returned exactly as it was received.

use std::collections::HashMap;

use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

use super::input::InputImageContent;
use super::multi_agent::AgentAttribution;
use crate::types::event::MessageStatus;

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
            MessageStatus::Incomplete => Self::Incomplete,
        }
    }
}

impl From<ComputerCallStatus> for MessageStatus {
    fn from(status: ComputerCallStatus) -> Self {
        match status {
            ComputerCallStatus::InProgress => Self::InProgress,
            ComputerCallStatus::Completed => Self::Completed,
            ComputerCallStatus::Incomplete => Self::Incomplete,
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
    /// Whether the call asks for nothing, as when the model's turn was cut off before its actions. The status does not
    /// tell: a stream that ends without the call's `response.output_item.done` leaves it `in_progress`.
    pub(crate) fn lacks_actions(&self) -> bool {
        self.actions.is_none() && self.extra.get("action").is_none_or(Value::is_null)
    }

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
    /// A screenshot names exactly one source: `image_url` or `file_id`.
    ///
    /// # Errors
    /// [`ComputerItemError::ScreenshotSource`] when both or neither are set.
    pub fn validate_input(&self) -> Result<(), ComputerItemError> {
        let image = self.output.image();
        if image.image_url.is_some() == image.file_id.is_some() {
            return Err(ComputerItemError::ScreenshotSource);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
