//! Management fields and pages of Agents API stores. Memory stores use them; history stores document the same contract.

use std::collections::BTreeMap;

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};

use super::requests::SessionRequestError;
use super::validation::{InvalidInputKind, UnknownFields};
use crate::types::RequestField;
use crate::types::conversations::ConversationMetadata;

/// A store of a project. `name` and `metadata` are `null` until a request sets them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct StoreResource {
    pub id: String,
    pub created_at: i64,
    pub name: Option<String>,
    pub metadata: Option<ConversationMetadata>,
}

/// What a request that creates or updates a store sends. An omitted field keeps its value; `metadata` replaces the map.
#[derive(Clone, Debug, Default, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct StoreParams {
    #[serde(default)]
    #[cfg_attr(feature = "openapi", schema(value_type = Option<String>))]
    name: RequestField<Sent<String>>,
    #[serde(default)]
    #[cfg_attr(feature = "openapi", schema(value_type = Option<ConversationMetadata>))]
    metadata: RequestField<Sent<BTreeMap<String, RequestField<Sent<String>>>>>,
    #[serde(flatten)]
    #[cfg_attr(feature = "openapi", schema(ignore))]
    extra: UnknownFields,
}

/// The fields a request sets, checked.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct StoreChanges {
    pub name: Option<String>,
    pub metadata: Option<ConversationMetadata>,
}

/// A value of the documented type, or the kind of the value sent instead.
#[derive(Clone, Debug, Deserialize)]
#[serde(untagged)]
enum Sent<T> {
    Valid(T),
    Invalid(InvalidInputKind),
}

impl<T> RequestField<Sent<T>> {
    /// The value of the parameter `param`, `None` when it was omitted.
    fn checked(self, param: &str, expected: &str) -> Result<Option<T>, SessionRequestError> {
        match self {
            Self::Missing => Ok(None),
            Self::Value(Sent::Valid(value)) => Ok(Some(value)),
            Self::Value(Sent::Invalid(InvalidInputKind(kind))) => {
                Err(SessionRequestError::invalid_type(param, expected, kind))
            }
            Self::Null => Err(SessionRequestError::invalid_type(param, expected, "null")),
        }
    }
}

impl StoreParams {
    /// # Errors
    /// Returns the provider's error for an unknown parameter or a value of another type.
    pub(crate) fn into_changes(self) -> Result<StoreChanges, SessionRequestError> {
        SessionRequestError::reject_unknown(&self.extra, "")?;
        let name = self.name.checked("name", "a string")?;
        let metadata = self
            .metadata
            .checked("metadata", "an object with string keys and string values")?
            .map(|entries| {
                let entries = entries.into_iter().map(|(key, value)| {
                    let value = value.checked(&format!("metadata.{key}"), "a string")?;
                    Ok((key, value.unwrap_or_default()))
                });
                entries.collect::<Result<_, SessionRequestError>>()
            })
            .transpose()?;
        Ok(StoreChanges { name, metadata })
    }
}

/// One page of a store list, oldest store first. Send `next` as `page` to continue.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct StorePage {
    pub object: String,
    pub data: Vec<StoreResource>,
    pub next: Option<String>,
    pub has_more: bool,
}

impl StorePage {
    /// Makes a page of up to `limit` stores. One store more in `stores` says that the list goes on.
    pub(crate) fn new(mut stores: Vec<StoreResource>, limit: usize) -> Self {
        let has_more = stores.len() > limit;
        stores.truncate(limit);
        let last = stores.last().filter(|_| has_more);
        Self {
            object: "page".into(),
            next: last.map(|store| URL_SAFE_NO_PAD.encode(&store.id)),
            data: stores,
            has_more,
        }
    }

    /// The ID a `page` cursor continues after: one this list made, for stores whose ID starts with `prefix`.
    ///
    /// # Errors
    /// Returns the provider's error for any other text.
    pub(crate) fn cursor(page: &str, prefix: &str) -> Result<String, SessionRequestError> {
        URL_SAFE_NO_PAD
            .decode(page)
            .ok()
            .and_then(|id| String::from_utf8(id).ok())
            .filter(|id| id.starts_with(prefix))
            .ok_or_else(|| SessionRequestError::invalid("Invalid page cursor.", Some("page")))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    fn changes(body: Value) -> Result<StoreChanges, SessionRequestError> {
        serde_json::from_value::<StoreParams>(body).unwrap().into_changes()
    }

    #[test]
    fn omitted_and_sent_fields_stay_apart() {
        assert_eq!(changes(json!({})).unwrap(), StoreChanges::default());
        let sent = changes(json!({"name": "", "metadata": {"team": "support"}})).unwrap();
        assert_eq!(sent.name.as_deref(), Some(""));
        assert_eq!(sent.metadata.unwrap()["team"], "support");
        assert_eq!(
            changes(json!({"metadata": {}})).unwrap().metadata,
            Some(ConversationMetadata::new())
        );
        let error = changes(json!({"metadata": {"team": null}})).unwrap_err();
        assert_eq!(error.param.as_deref(), Some("metadata.team"));
    }

    #[test]
    fn a_cursor_names_a_store_of_the_list() {
        let store = |number: u8| StoreResource {
            id: format!("memstore_{number}"),
            created_at: 1,
            name: None,
            metadata: None,
        };
        let page = StorePage::new(vec![store(1), store(2), store(3)], 2);
        assert_eq!((page.data.len(), page.has_more), (2, true));
        let next = page.next.unwrap();
        assert_eq!(StorePage::cursor(&next, "memstore_").unwrap(), "memstore_2");
        assert!(StorePage::cursor(&next, "histstore_").is_err());
        let last = StorePage::new(vec![store(3)], 2);
        assert_eq!((last.next, last.has_more), (None, false));
    }
}
