//! Project-owned history stores and their candidate-based pagination. Memory stores have the same fields and pages.

pub(crate) mod tool;
pub use tool::HistoryAccess;

use super::tools::AgentTool;
use std::borrow::Cow;
use std::collections::BTreeSet;

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};

use super::requests::SessionRequestError;
use super::validation::UnknownFields;
use crate::types::RequestField;
use crate::types::conversations::ConversationMetadata;
use crate::types::io::ItemLimit;
use crate::utils::common::{utcnow_str, uuid7_str};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct HistoryStore {
    pub id: String,
    pub created_at: i64,
    pub name: Option<String>,
    pub metadata: Option<ConversationMetadata>,
}

#[derive(Debug, Default, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct HistoryStoreParams {
    #[serde(default)]
    #[cfg_attr(feature = "openapi", schema(value_type = Option<String>, max_length = 1_048_576))]
    pub name: RequestField<String>,
    #[serde(default)]
    #[cfg_attr(feature = "openapi", schema(value_type = Option<ConversationMetadata>))]
    pub metadata: RequestField<ConversationMetadata>,
    #[serde(flatten)]
    #[cfg_attr(feature = "openapi", schema(ignore))]
    pub extra: UnknownFields,
}

impl HistoryStoreParams {
    pub(crate) fn validate(&self) -> Result<(), SessionRequestError> {
        SessionRequestError::reject_unknown(&self.extra, "")?;
        if self.name.is_null() {
            return Err(SessionRequestError {
                kind: "invalid_request_error".into(),
                code: Some("invalid_type".into()),
                message: "Invalid type for 'name': expected a string, but got null instead.".into(),
                param: Some("name".into()),
            });
        }
        if self.name.as_ref().is_some_and(|s| s.chars().count() > 1_048_576) {
            return Err(SessionRequestError::invalid(
                "Expected a string of at most 1048576 characters.",
                Some("name"),
            ));
        }
        if self.metadata.is_null() {
            return Err(SessionRequestError { kind: "invalid_request_error".into(), code: Some("invalid_type".into()),
                message: "Invalid type for 'metadata': expected an object with string keys and string values, but got null instead.".into(), param: Some("metadata".into()) });
        }
        if let Some(metadata) = self.metadata.as_ref() {
            metadata.ensure_within_limits()?;
        }
        Ok(())
    }

    pub(crate) fn into_store(self, id_prefix: &str) -> HistoryStore {
        HistoryStore {
            id: uuid7_str(id_prefix),
            created_at: utcnow_str(),
            name: self.name.into_option(),
            metadata: self.metadata.into_option(),
        }
    }
}

#[derive(Debug, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct HistoryStoreDeleted {
    pub id: String,
    pub deleted: bool,
}

#[derive(Debug, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct HistoryPage<T> {
    pub object: &'static str,
    pub data: Vec<T>,
    pub next: Option<String>,
    pub has_more: bool,
}

/// An exclusive keyset boundary scoped to a single collection. IDs are time-ordered UUIDs.
#[derive(Debug)]
pub struct HistoryPageRequest {
    pub(crate) limit: ItemLimit,
    /// The last candidate of the page before, in the order of the collection.
    pub(crate) before: Option<String>,
}

impl HistoryPageRequest {
    /// # Errors
    /// Rejects non-positive limits and malformed or unrelated cursors. Unknown query keys are ignored.
    pub fn parse<'a>(
        query: impl Iterator<Item = (Cow<'a, str>, Cow<'a, str>)>,
        collection: &str,
    ) -> Result<Self, SessionRequestError> {
        let mut request = Self {
            limit: ItemLimit::default(),
            before: None,
        };
        for (key, value) in query {
            match key.as_ref() {
                "limit" => {
                    let limit = value.parse::<i64>().map_err(|_| {
                        SessionRequestError::invalid(
                            "Invalid type for 'limit': expected an integer, but got a string value that could not be converted into an integer.",
                            Some("limit"),
                        )
                    })?;
                    let bound = if limit < 1 {
                        Some(("below minimum", ">= 1"))
                    } else if limit > 100 {
                        Some(("above maximum", "<= 100"))
                    } else {
                        None
                    };
                    if let Some((kind, expected)) = bound {
                        return Err(SessionRequestError::invalid(
                            format!(
                                "Invalid 'limit': integer {kind} value. Expected a value {expected}, but got {limit} instead."
                            ),
                            Some("limit"),
                        ));
                    }
                    request.limit = ItemLimit::try_from(limit)
                        .map_err(|error| SessionRequestError::invalid(error.to_string(), Some("limit")))?;
                }
                "page" => {
                    let invalid = || SessionRequestError::invalid("Invalid page cursor.", Some("page"));
                    let decoded = URL_SAFE_NO_PAD.decode(value.as_bytes()).map_err(|_| invalid())?;
                    let cursor = std::str::from_utf8(&decoded).map_err(|_| invalid())?;
                    let (scope, id) = cursor.split_once(':').ok_or_else(invalid)?;
                    if scope != collection || id.is_empty() || id.contains([':', '\0']) {
                        return Err(invalid());
                    }
                    request.before = Some(id.to_owned());
                }
                _ => {}
            }
        }
        Ok(request)
    }

    pub(crate) fn finish<T>(&self, collection: &str, mut rows: Vec<T>, key: impl Fn(&T) -> &str) -> HistoryPage<T> {
        let has_more = rows.len() > self.limit.get();
        rows.truncate(self.limit.get());
        let next = rows
            .last()
            .filter(|_| has_more)
            .map(|row| URL_SAFE_NO_PAD.encode(format!("{collection}:{}", key(row))));
        HistoryPage {
            object: "page",
            data: rows,
            next,
            has_more,
        }
    }
}

/// The resolved set is also the authority for which stores to create in the admission transaction.
#[derive(Default)]
pub(crate) struct Enrollment {
    pub ids: BTreeSet<String>,
    pub created: Vec<HistoryStore>,
    /// The store of the memory tool: the existing one to check, or the new one to create.
    pub memory: Option<String>,
    pub created_memory: Option<HistoryStore>,
}

impl Enrollment {
    pub(crate) fn resolve(tools: &mut [AgentTool]) -> Self {
        let mut enrollment = Self::default();
        for tool in tools {
            if let AgentTool::History(history) = tool {
                let id = history.store_id.get_or_insert_with(|| {
                    let store = HistoryStoreParams::default().into_store("histstore_");
                    let id = store.id.clone();
                    enrollment.created.push(store);
                    id
                });
                enrollment.ids.insert(id.clone());
            } else if let AgentTool::Memory(memory) = tool {
                enrollment.memory = memory.store_id.take().or(memory.memory_store_id.take());
                if enrollment.memory.is_none() {
                    enrollment.created_memory = Some(HistoryStoreParams::default().into_store("memstore_"));
                }
                let created = enrollment.created_memory.as_ref().map(|store| store.id.clone());
                memory.store_id = enrollment.memory.clone().or(created);
                memory.memory_store_id.clone_from(&memory.store_id);
            }
        }
        enrollment
    }
}

#[cfg(test)]
mod tests {
    use super::tool::HistoryOperation;
    use super::*;
    use serde_json::json;

    #[test]
    fn history_cursor_advances_by_candidate_and_is_scoped_to_the_collection() {
        let page = HistoryPageRequest::parse([("limit".into(), "1".into())].into_iter(), "histstore_a").unwrap();
        let mut result = page.finish(
            "histstore_a",
            vec!["sess_b".to_owned(), "sess_a".to_owned()],
            String::as_str,
        );
        result.data.retain(|id| id != "sess_b");
        assert!(result.data.is_empty() && result.has_more);
        let cursor = result.next.unwrap();
        let params = || [("page".into(), Cow::Borrowed(cursor.as_str()))].into_iter();
        let next = HistoryPageRequest::parse(params(), "histstore_a").unwrap();
        assert_eq!(next.before.as_deref(), Some("sess_b"));
        assert!(HistoryPageRequest::parse(params(), "histstore_b").is_err());
        for (key, value) in [("limit", "0"), ("limit", "101"), ("page", "broken!")] {
            assert!(HistoryPageRequest::parse([(key.into(), value.into())].into_iter(), "stores").is_err());
        }
        assert!(HistoryPageRequest::parse([("after".into(), "sess_a".into())].into_iter(), "stores").is_ok());
    }

    #[test]
    fn history_params_preserve_missing_fields_and_validate_strings() {
        let update: HistoryStoreParams = serde_json::from_value(json!({"metadata":{}})).unwrap();
        assert!(update.name.is_missing());
        assert!(update.metadata.as_ref().unwrap().is_empty());
        for wire in [
            json!({"metadata":null}),
            json!({"metadata":{"a":1}}),
            json!({"metadata":{"a":"v".repeat(513)}}),
            json!({"name":null}),
            json!({"unknown":"x"}),
        ] {
            assert!(
                serde_json::from_value::<HistoryStoreParams>(wire)
                    .unwrap()
                    .validate()
                    .is_err()
            );
        }
    }

    #[test]
    fn history_enrollment_materializes_missing_ids_once_and_reuses_existing_stores() {
        let mut tools: Vec<AgentTool> = serde_json::from_value(json!([
            {"type":"history"},
            {"type":"history","store_id":"histstore_existing"},
            {"type":"history","store_id":"histstore_existing"}
        ]))
        .unwrap();
        let first = Enrollment::resolve(&mut tools);
        assert_eq!(first.created.len(), 1);
        assert!(first.created[0].id.starts_with("histstore_"));
        assert_eq!(first.ids.len(), 2);
        let resumed = Enrollment::resolve(&mut tools);
        assert!(resumed.created.is_empty());
        assert_eq!(first.ids, resumed.ids);
    }

    #[test]
    fn history_arguments_cannot_select_a_project_or_store() {
        assert!(HistoryOperation::List.parse(r#"{"session_id":"sess_a"}"#).is_ok());
        assert!(
            HistoryOperation::Search
                .parse(r#"{"query":"x","session_id":"sess_a"}"#)
                .is_ok()
        );
        assert!(
            HistoryOperation::Read
                .parse(r#"{"ref":{"session_id":"sess_a","turn_id":"turn_a","item_id":"msg_a"}}"#)
                .is_ok()
        );
        assert!(HistoryOperation::Search.parse(r#"{"query":"x","limit":0}"#).is_err());
        assert!(HistoryOperation::Read.parse(r#"{"item_id":"msg_a"}"#).is_err());
    }
}
