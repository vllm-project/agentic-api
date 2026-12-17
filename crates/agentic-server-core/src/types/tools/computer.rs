//! The computer tool's declaration: `OpenAI` defines no fields, and `execution` and `screenshot` are this gateway's.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Who runs a computer tool's actions.
///
/// A gateway extension: `OpenAI` defines no field, and its computer actions are always run by the client.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum ComputerExecution {
    /// The client runs the actions and returns a `computer_call_output`, as with `OpenAI`.
    #[default]
    Client,
    /// The gateway runs the actions in a browser its operator configured.
    Server,
}

/// What a gateway-executed computer call keeps of its screenshot for the client and for storage.
///
/// The model always sees the screenshot during the response; this decides only what its public output carries.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum ComputerScreenshotRetention {
    /// The public `computer_call_output` carries a screenshot with no image.
    #[default]
    None,
    /// The screenshot is stored through the Files API and the output names its `file_id`.
    File,
}

/// Parameters for the computer built-in tool. `OpenAI` defines no fields; `execution` and `screenshot` are this
/// gateway's extensions, and any other field sent is kept as sent.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ComputerToolParam {
    /// Who runs the actions; omitted means the client.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution: Option<ComputerExecution>,
    /// What a gateway-executed call keeps of its screenshot; omitted means `none`. Only with `"execution": "server"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screenshot: Option<ComputerScreenshotRetention>,
    /// `async` applies only to function and custom tools; captured so declaration validation can reject it.
    #[serde(default, rename = "async", skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "openapi", schema(ignore))]
    pub unsupported_async: Option<bool>,
    #[serde(default, flatten)]
    pub extra: HashMap<String, Value>,
}

impl ComputerToolParam {
    /// Whether the gateway runs this declaration's actions.
    #[must_use]
    pub fn is_server_executed(&self) -> bool {
        self.execution == Some(ComputerExecution::Server)
    }

    /// What a gateway-executed call keeps of its screenshot.
    #[must_use]
    pub fn screenshot_retention(&self) -> ComputerScreenshotRetention {
        self.screenshot.unwrap_or_default()
    }
}
