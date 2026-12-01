//! Typed client-call ownership and input batches for gateway coordination.
//! These are internal contracts, not additional Responses wire envelopes.

use std::borrow::Borrow;

use serde::{Deserialize, Serialize};

use super::agent::AgentTurnKey;
use super::io::{
    CustomToolCallOutputMessage, FunctionToolResultMessage, InputItem, ShellCallOutputMessage, ToolSearchOutputMessage,
};

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ClientCallId(String);

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("client call_id must not be empty")]
pub struct EmptyClientCallId;

impl ClientCallId {
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The rule for every client `call_id`: it must not be empty. Repeated IDs are valid, as on `OpenAI`.
    ///
    /// # Errors
    /// [`EmptyClientCallId`] for an empty `call_id`.
    pub fn validate(call_id: &str) -> Result<(), EmptyClientCallId> {
        if call_id.is_empty() {
            Err(EmptyClientCallId)
        } else {
            Ok(())
        }
    }
}

impl TryFrom<String> for ClientCallId {
    type Error = EmptyClientCallId;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::validate(&value).map(|()| Self(value))
    }
}

impl From<ClientCallId> for String {
    fn from(value: ClientCallId) -> Self {
        value.0
    }
}

impl Borrow<str> for ClientCallId {
    fn borrow(&self) -> &str {
        self.as_str()
    }
}

/// Kinds qualified by the multi-agent HTTP reference recordings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClientCallKind {
    Function,
    Shell,
    Custom,
    ToolSearch,
}

impl ClientCallKind {
    /// The input item type of a call of this kind.
    #[must_use]
    pub const fn call_item_name(self) -> &'static str {
        match self {
            Self::Function => "function_call",
            Self::Custom => "custom_tool_call",
            Self::Shell => "shell_call",
            Self::ToolSearch => "tool_search_call",
        }
    }

    /// The input item type of an output that answers a call of this kind.
    #[must_use]
    pub const fn output_item_name(self) -> &'static str {
        match self {
            Self::Function => "function_call_output",
            Self::Custom => "custom_tool_call_output",
            Self::Shell => "shell_call_output",
            Self::ToolSearch => "tool_search_output",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientCallOwner {
    pub agent_turn: AgentTurnKey,
    pub kind: ClientCallKind,
    /// The call is async: its owner does not wait for the output, and repeated outputs are
    /// accepted. Absent in checkpoints written before async tools, which therefore read as false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub async_execution: bool,
}

/// Registered only after tool ownership classification: built-in calls and
/// collaboration calls must not enter the client continuation table.
#[derive(Debug, Clone)]
pub struct ClientCallRegistration {
    pub call_id: ClientCallId,
    pub owner: ClientCallOwner,
}

#[derive(Debug, Clone)]
pub enum ClientToolOutput {
    Function(FunctionToolResultMessage),
    Shell(ShellCallOutputMessage),
    Custom(CustomToolCallOutputMessage),
    ToolSearch(ToolSearchOutputMessage),
}

impl ClientToolOutput {
    #[must_use]
    pub fn call_id(&self) -> &str {
        match self {
            Self::Function(output) => &output.call_id,
            Self::Shell(output) => &output.call_id,
            Self::Custom(output) => &output.call_id,
            // Client tool-search outputs always carry a call id; a hosted one matches nothing.
            Self::ToolSearch(output) => output.call_id.as_deref().unwrap_or_default(),
        }
    }

    #[must_use]
    pub fn kind(&self) -> ClientCallKind {
        match self {
            Self::Function(_) => ClientCallKind::Function,
            Self::Shell(_) => ClientCallKind::Shell,
            Self::Custom(_) => ClientCallKind::Custom,
            Self::ToolSearch(_) => ClientCallKind::ToolSearch,
        }
    }
}

impl From<ClientToolOutput> for InputItem {
    fn from(output: ClientToolOutput) -> Self {
        match output {
            ClientToolOutput::Function(output) => Self::FunctionCallOutput(output),
            ClientToolOutput::Shell(output) => Self::ShellCallOutput(output),
            ClientToolOutput::Custom(output) => Self::CustomToolCallOutput(output),
            ClientToolOutput::ToolSearch(output) => Self::ToolSearchOutput(output),
        }
    }
}

#[derive(Debug)]
pub struct ClientToolOutputBatch {
    pub response_id: String,
    pub outputs: Vec<ClientToolOutput>,
}

/// Transfer to canonical context does not itself authorize resuming a turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientCallResolution {
    Pending,
    Accepted,
    Transferred,
}

#[derive(Debug)]
pub struct RoutedClientOutput {
    pub owner: ClientCallOwner,
    pub output: ClientToolOutput,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn client_call_id_rejects_empty_and_accepts_repeated_ids() {
        assert_eq!(ClientCallId::validate(""), Err(EmptyClientCallId));
        assert!(ClientCallId::validate("call_1").is_ok());
        assert_eq!(
            ClientCallId::try_from(String::new()).unwrap_err().to_string(),
            "client call_id must not be empty"
        );
        let id = ClientCallId::try_from("call_a".to_owned()).expect("nonempty id");
        assert_eq!(id.as_str(), "call_a");
        assert_eq!(String::from(id.clone()), "call_a");
        assert!(ClientCallId::try_from("call_a".to_owned()).is_ok());
    }

    #[test]
    fn client_call_id_serializes_as_a_plain_string() {
        let id = ClientCallId::try_from("call_1".to_owned()).expect("nonempty id");
        assert_eq!(serde_json::to_value(&id).expect("serialize"), json!("call_1"));
        let back: ClientCallId = serde_json::from_value(json!("call_1")).expect("deserialize");
        assert_eq!(back, id);
        assert!(serde_json::from_value::<ClientCallId>(json!("")).is_err());
    }

    #[test]
    fn client_call_kind_names_map_to_and_from_item_types() {
        for (kind, call, output) in [
            (ClientCallKind::Function, "function_call", "function_call_output"),
            (ClientCallKind::Shell, "shell_call", "shell_call_output"),
            (ClientCallKind::Custom, "custom_tool_call", "custom_tool_call_output"),
            (ClientCallKind::ToolSearch, "tool_search_call", "tool_search_output"),
        ] {
            assert_eq!(kind.call_item_name(), call);
            assert_eq!(kind.output_item_name(), output);
        }
    }
}
