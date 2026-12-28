//! MCP approval items: the request for a call that needs approval, and the client's answer to it.

use serde::{Deserialize, Serialize};

use super::InOutItem;
use super::input::{InputItem, ResponsesInput, deserialize_non_blank_string};
use super::multi_agent::AgentAttribution;
use super::output::{McpCall, McpCallStatus, OutputItem};

/// A call the model made to an MCP tool that needs approval (`mcp_approval_request`). The gateway has not run it; the
/// client answers with an [`McpApprovalResponse`] in a later request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct McpApprovalRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<AgentAttribution>,
    #[serde(deserialize_with = "deserialize_non_blank_string")]
    pub id: String,
    pub server_label: String,
    pub name: String,
    pub arguments: String,
}

impl McpApprovalRequest {
    /// The refused call as the model reads it: a call whose output says it was not approved, with the client's reason.
    pub(crate) fn denied_call(self, reason: Option<&str>) -> McpCall {
        let output = match reason.map(str::trim).filter(|reason| !reason.is_empty()) {
            Some(reason) => format!("The user did not approve this tool call. Reason: {reason}"),
            None => "The user did not approve this tool call.".to_owned(),
        };
        McpCall {
            agent: self.agent,
            ..McpCall::new(
                self.id,
                self.server_label,
                self.name,
                self.arguments,
                McpCallStatus::Completed,
                Some(output),
                None,
            )
        }
    }
}

/// The client's answer to an [`McpApprovalRequest`] (`mcp_approval_response`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct McpApprovalResponse {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(deserialize_with = "deserialize_non_blank_string")]
    pub approval_request_id: String,
    pub approve: bool,
    #[serde(default)]
    pub reason: Option<String>,
}

impl ResponsesInput {
    /// Whether the input carries an MCP approval request or its answer.
    #[must_use]
    pub fn has_mcp_approval_items(&self) -> bool {
        let requested = |item: &InOutItem| {
            matches!(
                item,
                InOutItem::Input(InputItem::McpApprovalRequest(_))
                    | InOutItem::Output(OutputItem::McpApprovalRequest(_))
            )
        };
        self.has_mcp_approval_response() || matches!(self, Self::Items(items) if items.iter().any(requested))
    }

    /// The input's answers to MCP approval requests.
    pub fn mcp_approval_responses(&self) -> impl Iterator<Item = &McpApprovalResponse> {
        let items = match self {
            Self::Items(items) => items.as_slice(),
            Self::Text(_) => &[],
        };
        items.iter().filter_map(|item| match item {
            InOutItem::Input(InputItem::McpApprovalResponse(answer)) => Some(answer),
            _ => None,
        })
    }

    /// Whether the input answers an MCP approval request.
    #[must_use]
    pub fn has_mcp_approval_response(&self) -> bool {
        self.mcp_approval_responses().next().is_some()
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_denied_call_carries_the_reason_when_there_is_one() {
        let request: McpApprovalRequest = serde_json::from_value(json!({
            "id": "mcpr_1", "server_label": "records", "name": "read", "arguments": "{}"
        }))
        .unwrap();
        let output = |reason| request.clone().denied_call(reason).output.unwrap();
        assert_eq!(output(None), "The user did not approve this tool call.");
        assert_eq!(output(Some("  ")), "The user did not approve this tool call.");
        assert_eq!(
            output(Some("Not needed.")),
            "The user did not approve this tool call. Reason: Not needed."
        );
    }

    #[test]
    fn answers_need_a_request_id_and_a_decision() {
        let parse = |value| serde_json::from_value::<McpApprovalResponse>(value);
        for (sent, kept) in [(json!({}), json!(null)), (json!({"reason": "No."}), json!("No."))] {
            let mut answer = json!({"approval_request_id": "mcpr_1", "approve": false});
            answer
                .as_object_mut()
                .unwrap()
                .extend(sent.as_object().unwrap().clone());
            let listed = serde_json::to_value(parse(answer.clone()).unwrap()).unwrap();
            answer["reason"] = kept;
            assert_eq!(
                listed, answer,
                "listed with `reason: null` when there is none, as on `OpenAI`"
            );
        }
        for invalid in [
            json!({"approve": true}),
            json!({"approval_request_id": "mcpr_1"}),
            json!({"approval_request_id": " ", "approve": true}),
        ] {
            assert!(parse(invalid.clone()).is_err(), "{invalid}");
        }
    }
}
