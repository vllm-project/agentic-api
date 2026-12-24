//! Only an admitted Sessions request can bind these functions to a project.

use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeSet, HashMap};

use super::AgentTool;
use crate::types::agent_sessions::requests::SessionRequestError;
use crate::types::agent_sessions::{SessionItem, SessionTurnIdentity};
use crate::types::io::{InOutItem, InputContent, InputItem, InputMessageContent, ItemLimit, OutputItem};
use crate::types::tools::{FunctionToolParam, NonEmptyToolName};
use crate::utils::common::deserialize_from_str;

#[derive(Clone, Debug)]
pub struct HistoryAccess {
    pub(crate) tenant: String,
    pub(crate) session: String,
    pub(crate) stores: BTreeSet<String>,
}

impl HistoryAccess {
    pub(crate) fn for_turn(identity: &SessionTurnIdentity, tools: &[AgentTool]) -> Option<Self> {
        let stores: BTreeSet<_> = tools
            .iter()
            .filter_map(|tool| match tool {
                AgentTool::History(history) => history.store_id.clone(),
                _ => None,
            })
            .collect();
        (!stores.is_empty()).then(|| Self {
            tenant: identity.tenant_id.clone(),
            session: identity.session_id.clone(),
            stores,
        })
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum HistoryOperation {
    Search,
    List,
    Read,
}

impl HistoryOperation {
    pub(crate) const ALL: [Self; 3] = [Self::Search, Self::List, Self::Read];

    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Search => "history.search",
            Self::List => "history.list",
            Self::Read => "history.read",
        }
    }

    pub(crate) fn declaration(self) -> Result<FunctionToolParam, SessionRequestError> {
        let name = NonEmptyToolName::try_from(self.name())
            .map_err(|_| SessionRequestError::invalid("Invalid history operation.", Some("agent.tools")))?;
        let (description, properties, required) = match self {
            Self::Search => (
                "Search messages in attached sessions. Optionally restrict to a session ID.",
                json!({"query":{"type":"string","minLength":1},"session_id":{"type":"string"},"limit":{"type":"integer","minimum":1,"maximum":100}}),
                vec!["query"],
            ),
            Self::List => (
                "List recent message references and snippets, optionally in one session.",
                json!({"session_id":{"type":"string"},"limit":{"type":"integer","minimum":1,"maximum":100}}),
                vec![],
            ),
            Self::Read => (
                "Read the original message using the exact reference from history.search or history.list.",
                json!({"session_id":{"type":"string"},"item_id":{"type":"string"}}),
                vec!["session_id", "item_id"],
            ),
        };
        Ok(FunctionToolParam {
            name,
            description: Some(description.into()),
            parameters: Some(
                json!({"type":"object","properties":properties,"required":required,"additionalProperties":false}),
            ),
            strict: None,
            defer_loading: Some(false),
            async_execution: Some(false),
            extra: HashMap::new(),
        })
    }

    pub(crate) fn parse(self, arguments: &str) -> Result<HistoryQuery, &'static str> {
        const INVALID: &str = "Invalid history arguments.";
        let mut args: Arguments = deserialize_from_str(arguments).map_err(|_| INVALID)?;
        let limit = args.limit.unwrap_or_default();
        if limit.get() == 0 || args.session_id.as_deref().is_some_and(str::is_empty) {
            return Err(INVALID);
        }
        let search = match self {
            Self::Read
                if args.session_id.is_some()
                    && args.item_id.as_deref().is_some_and(|id| !id.is_empty())
                    && args.query.is_none()
                    && args.limit.is_none() =>
            {
                None
            }
            Self::List if args.query.is_none() && args.item_id.is_none() => None,
            Self::Search if args.item_id.is_none() => {
                let query = args.query.take().ok_or(INVALID)?;
                if query.trim().is_empty() {
                    return Err(INVALID);
                }
                Some(query.trim().to_lowercase())
            }
            _ => return Err(INVALID),
        };
        Ok(HistoryQuery {
            session_id: args.session_id,
            item_id: args.item_id,
            search,
            limit,
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Arguments {
    session_id: Option<String>,
    item_id: Option<String>,
    query: Option<String>,
    limit: Option<ItemLimit>,
}

pub(crate) struct HistoryQuery {
    pub session_id: Option<String>,
    pub item_id: Option<String>,
    pub search: Option<String>,
    pub limit: ItemLimit,
}

#[derive(Debug, Serialize, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct HistoryRef {
    pub session_id: String,
    pub item_id: String,
}

#[derive(Debug, Serialize)]
pub(crate) struct HistoryHit {
    pub r#ref: HistoryRef,
    pub snippet: String,
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
pub(crate) enum HistoryAnswer {
    Hits { hits: Vec<HistoryHit> },
    Message { r#ref: HistoryRef, item: Box<SessionItem> },
}

impl SessionItem {
    /// Search only public message text. Never search serialized JSON, credentials or hidden reasoning.
    pub(crate) fn history_text(&self) -> Option<String> {
        let mut text = String::new();
        match &self.data {
            InOutItem::Input(InputItem::Message(message)) if matches!(message.role.as_str(), "user" | "assistant") => {
                match &message.content {
                    InputMessageContent::Text(value) => text.push_str(value),
                    InputMessageContent::Parts(parts) => {
                        for part in parts {
                            if let InputContent::InputText(part) | InputContent::OutputText(part) = part {
                                text.push_str(&part.text);
                            }
                        }
                    }
                }
            }
            InOutItem::Output(OutputItem::Message(message)) if message.role == "assistant" => {
                for part in &message.content {
                    text.push_str(part.text());
                }
            }
            _ => return None,
        }
        (!text.is_empty()).then_some(text)
    }
}
