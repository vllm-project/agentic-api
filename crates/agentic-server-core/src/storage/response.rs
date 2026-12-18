//! Response storage operations and queries.

use std::collections::{HashMap, HashSet};
use std::convert::TryFrom;
use std::sync::Arc;
use std::time::Duration;

use super::hold::{ResponseHold, hold_for};
use super::models::background::{Claim, claim_in_tx};
use super::models::{item, response};
use super::pool::DbPool;
use super::types::item::{decode_public, encode};
use super::types::response::{encode_history, snapshot_output_count};
use super::types::{LeaseTiming, ResponseCheckpoint, ResponseData, ResponseMetadata, StorageError, StoreResult};
use crate::types::io::InOutItem;
use crate::types::request_response::ResponsePayload;

mod background;

/// Response storage operations.
#[derive(Clone, Debug)]
pub struct ResponseStore {
    pool: Option<Arc<DbPool>>,
    hold_timing: LeaseTiming,
    /// Whether reads find a response whose retention has ended, until it is deleted.
    past_retention: bool,
}

impl ResponseStore {
    /// Creates a disabled response store (no persistence).
    ///
    /// Useful for testing or when response storage is not configured.
    #[must_use]
    pub fn disabled() -> Self {
        Self {
            pool: None,
            hold_timing: LeaseTiming::default(),
            past_retention: false,
        }
    }

    /// Creates a new response store with database pool.
    ///
    /// # Arguments
    ///
    /// * `pool` - Connection pool for database access
    #[must_use]
    pub fn new(pool: Arc<DbPool>) -> Self {
        Self {
            pool: Some(pool),
            hold_timing: LeaseTiming::default(),
            past_retention: false,
        }
    }

    /// Returns a reference to the database pool.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::NotConfigured`] if store is disabled (no pool configured).
    fn pool(&self) -> StoreResult<&DbPool> {
        self.pool.as_deref().ok_or(StorageError::NotConfigured)
    }

    /// Loads a stored response row or maps absence to [`StorageError::ResponseNotFound`].
    async fn fetch_row(&self, response_id: &str) -> StoreResult<response::Response> {
        let pool = self.pool()?;
        let row = if self.past_retention {
            response::get_including_past_retention(pool, response_id).await?
        } else {
            response::get(pool, response_id).await?
        };
        row.ok_or_else(|| StorageError::ResponseNotFound {
            id: response_id.to_owned(),
        })
    }

    /// Retrieves typed continuation metadata and history references without decoding the response snapshot.
    ///
    /// # Errors
    ///
    /// Returns an error if the response is missing or invalid, the database query fails, or the store is disabled.
    pub async fn get(&self, response_id: &str) -> StoreResult<ResponseData> {
        self.fetch_row(response_id).await.and_then(ResponseData::try_from)
    }

    /// Retrieves the response snapshot with optional result expansions, or `None` when it was stored
    /// without one (a `store: false` session checkpoint).
    ///
    /// # Errors
    ///
    /// Returns an error if the response is missing, the snapshot is invalid, the database query fails, or the
    /// store is disabled.
    pub async fn get_snapshot(&self, response_id: &str) -> StoreResult<Option<ResponsePayload>> {
        self.fetch_row(response_id)
            .await?
            .snapshot
            .as_deref()
            .map(ResponsePayload::try_from)
            .transpose()
    }

    /// Deletes a response without deleting shared history items.
    ///
    /// # Errors
    /// Returns an error if the response is missing, storage is disabled, or deletion fails.
    pub async fn delete(&self, response_id: &str) -> StoreResult<()> {
        let mut tx = self.pool()?.begin().await?;
        if !response::delete_in_tx(&mut tx, response_id).await? {
            return Err(StorageError::ResponseNotFound {
                id: response_id.to_owned(),
            });
        }
        tx.commit().await?;
        Ok(())
    }

    /// Resolve supplied public item IDs to their stored public items, in one query, when storage is configured.
    ///
    /// # Errors
    /// Returns an error if the database query fails or a stored item is invalid.
    pub async fn get_input_items_by_id(&self, ids: &[String]) -> StoreResult<HashMap<String, InOutItem>> {
        let Some(pool) = self.pool.as_deref().filter(|_| !ids.is_empty()) else {
            return Ok(HashMap::new());
        };
        let mut items = HashMap::new();
        for row in item::get_items_by_public_id(pool, ids).await? {
            items.insert(row.public_id.clone(), decode_public(&row)?);
        }
        Ok(items)
    }

    /// Loads the public items a response was generated from: its history without its own output, in history
    /// order. Returns `None` for a response stored without a snapshot, whose output is unknown.
    ///
    /// # Errors
    /// Returns an error for a missing response, missing or invalid history, unavailable storage, or query failure.
    pub async fn get_input_items(&self, response_id: &str) -> StoreResult<Option<Vec<InOutItem>>> {
        let row = self.fetch_row(response_id).await?;
        let Some(output_count) = row.snapshot.as_deref().map(snapshot_output_count).transpose()? else {
            return Ok(None);
        };
        let response = ResponseData::try_from(row)?;
        let mut items = self
            .history(&response)
            .await?
            .iter()
            .map(decode_public)
            .collect::<StoreResult<Vec<_>>>()?;
        // Both persistence paths append public outputs after the turn's inputs. Bound the suffix by the snapshot's
        // output count so an inherited output remains input even when a turn supplies no new items.
        for _ in 0..output_count {
            if !items.last().is_some_and(|item| matches!(item, InOutItem::Output(_))) {
                break;
            }
            items.pop();
        }
        Ok(Some(items))
    }

    /// Loads a response's checkpoint together with its full history, for a turn that continues it. The checkpoint
    /// holds a `store: false` background response, so the turn can still be stored if the response's retention ends
    /// first.
    ///
    /// # Errors
    ///
    /// Returns an error if the response or a history item is missing or invalid, the database query
    /// fails, or the store is disabled.
    pub async fn rehydrate(&self, response_id: &str) -> StoreResult<(ResponseCheckpoint, Vec<InOutItem>)> {
        let row = self.fetch_row(response_id).await?;
        let hold = match &self.pool {
            Some(pool) if row.background_retention_ms.is_some() => {
                let hold = ResponseHold::acquire(pool, &row.id, self.hold_timing).await?;
                Some(hold.ok_or_else(|| StorageError::ResponseNotFound { id: row.id.clone() })?)
            }
            _ => None,
        };
        let response = ResponseData::try_from(row)?;
        let items = self
            .history(&response)
            .await?
            .iter()
            .map(InOutItem::try_from)
            .collect::<StoreResult<_>>()?;
        let checkpoint = ResponseCheckpoint {
            hold: hold.map(Arc::new),
            ..response.into()
        };
        Ok((checkpoint, items))
    }

    /// This store for a turn admitted earlier: it still finds a response the turn continues if its retention has ended
    /// since.
    pub(crate) fn for_admitted_turn(&self) -> Self {
        Self {
            past_retention: true,
            ..self.clone()
        }
    }

    /// Keeps the `store: false` background response `response_id` stored for `period` from now at least, for a turn
    /// this process does not run.
    ///
    /// # Errors
    /// Returns [`StorageError::ResponseNotFound`] when the response is gone; otherwise a database error.
    pub(crate) async fn hold_for(&self, response_id: &str, period: Duration) -> StoreResult<()> {
        if hold_for(self.pool()?, response_id, period).await? {
            return Ok(());
        }
        Err(StorageError::ResponseNotFound {
            id: response_id.to_owned(),
        })
    }

    /// This store, with holds short enough for tests to observe their renewal.
    #[cfg(test)]
    pub(crate) fn with_hold_timing(mut self, timing: LeaseTiming) -> Self {
        self.hold_timing = timing;
        self
    }

    /// The history rows of a response, in history order; a missing row is invalid history.
    async fn history(&self, response: &ResponseData) -> StoreResult<Vec<item::Item>> {
        let ids = &response.history_item_ids;
        let mut rows: HashMap<_, _> = item::get_items(self.pool()?, ids)
            .await?
            .into_iter()
            .map(|row| (row.id.clone(), row))
            .collect();
        ids.iter()
            .map(|id| {
                rows.remove(id)
                    .ok_or_else(|| StorageError::InvalidHistoryItem { item_id: id.clone() })
            })
            .collect()
    }

    /// Persists a response with its new items, snapshot and metadata, extending the history of its `parent`, the
    /// checkpoint rehydration captured. Returns the response's history rows, which a child extends.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError`] if database operation fails or store is disabled.
    pub async fn persist(
        &self,
        response_id: &str,
        parent: Option<&ResponseCheckpoint>,
        new_items: Vec<InOutItem>,
        snapshot: Option<&ResponsePayload>,
        metadata: &ResponseMetadata,
    ) -> StoreResult<Vec<String>> {
        self.insert(response_id, parent, new_items, snapshot, metadata, None)
            .await
    }

    /// [`Self::persist`], also marking the row as a `queued` background response for `claim`'s owner.
    async fn insert(
        &self,
        response_id: &str,
        parent: Option<&ResponseCheckpoint>,
        new_items: Vec<InOutItem>,
        snapshot: Option<&ResponsePayload>,
        metadata: &ResponseMetadata,
        claim: Option<Claim<'_>>,
    ) -> StoreResult<Vec<String>> {
        let pool = self.pool()?;

        let previous_response_id = parent.and_then(|parent| parent.response_id.as_deref());
        let mut item_ids = parent.map(|parent| parent.history_item_ids.clone()).unwrap_or_default();
        if let Some(parent_id) = previous_response_id {
            // Deleting an ancestor since rehydration removed its rows from the parent's history; do not restore them.
            let current = ResponseData::try_from(self.for_admitted_turn().fetch_row(parent_id).await?)?;
            let current: HashSet<_> = current.history_item_ids.into_iter().collect();
            item_ids.retain(|id| current.contains(id));
        }
        let new_items = new_items.iter().map(encode).collect::<StoreResult<Vec<_>>>()?;
        let snapshot_json = snapshot.map(String::try_from).transpose()?;
        let metadata_json = String::try_from(metadata)?;

        let mut tx = pool.begin().await?;

        // History rows get their own row IDs, so repeated public IDs keep every position.
        let created = item::create_in_tx(&mut tx, new_items, None).await?;
        item_ids.extend(created.into_iter().map(|item| item.id));
        let history_item_ids_json = encode_history(&item_ids)?;

        response::create_in_tx(
            &mut tx,
            response_id,
            None,
            previous_response_id,
            Some(&history_item_ids_json),
            snapshot_json.as_deref(),
            Some(&metadata_json),
        )
        .await?;
        if let Some(claim) = claim {
            claim_in_tx(&mut tx, response_id, claim).await?;
        }
        tx.commit().await?;

        Ok(item_ids)
    }
}

#[cfg(test)]
mod tests {
    use super::super::types::ResponseMetadata;
    use super::*;
    use crate::storage::create_pool_with_schema;
    use crate::types::event::MessageStatus;
    use crate::types::io::{
        CodeInterpreterCall, CodeInterpreterCallStatus, InputItem, OutputItem, OutputMessage, ResponsesInput,
    };
    use serde_json::Value;

    /// A retrievable response without output, so its input items are its whole history.
    fn snapshot() -> ResponsePayload {
        serde_json::from_value(serde_json::json!({
            "id": "resp_items", "object": "response", "created_at": 0, "model": "test", "status": "completed",
            "output": []
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn new_items_reuse_public_ids_and_generate_storage_ids() {
        let pool = create_pool_with_schema(Some("sqlite://?mode=memory")).await.unwrap();
        let store = ResponseStore::new(pool);
        let input: InputItem = serde_json::from_value(serde_json::json!({
            "type": "message", "id": "msg_supplied", "role": "user", "content": "hello"
        }))
        .unwrap();
        let output = OutputItem::Message(OutputMessage::new("msg_generated", MessageStatus::Completed));
        let without_id: InputItem = serde_json::from_value(serde_json::json!({
            "type": "message", "role": "user", "content": "next"
        }))
        .unwrap();
        let function_call: InputItem = serde_json::from_value(serde_json::json!({
            "type": "function_call", "id": "fc_supplied", "call_id": "call_1",
            "name": "lookup", "arguments": "{}"
        }))
        .unwrap();
        store
            .persist(
                "resp_items",
                None,
                vec![
                    InOutItem::Input(input),
                    InOutItem::Output(output),
                    InOutItem::Input(without_id),
                    InOutItem::Input(function_call),
                ],
                Some(&snapshot()),
                &ResponseMetadata::default(),
            )
            .await
            .unwrap();
        let items = store
            .get_input_items("resp_items")
            .await
            .unwrap()
            .expect("stored snapshot");
        assert_eq!(items[0].id(), Some("msg_supplied"));
        assert_eq!(items[1].id(), Some("msg_generated"));
        assert!(items[2].id().is_some_and(|id| id.starts_with("msg_")));
        assert_eq!(items[3].id(), Some("fc_supplied"));
    }

    #[tokio::test]
    async fn deleting_an_ancestor_during_a_turn_does_not_restore_its_history() {
        let pool = create_pool_with_schema(Some("sqlite://?mode=memory")).await.unwrap();
        let store = ResponseStore::new(pool);
        let metadata = ResponseMetadata::default();
        let message = |id: &str| {
            InOutItem::Input(
                serde_json::from_value(serde_json::json!({"type": "message", "id": id, "role": "user", "content": id}))
                    .unwrap(),
            )
        };
        store
            .persist("resp_a", None, vec![message("msg_a")], None, &metadata)
            .await
            .unwrap();
        let (a, _) = store.rehydrate("resp_a").await.unwrap();
        store
            .persist("resp_b", Some(&a), vec![message("msg_b")], None, &metadata)
            .await
            .unwrap();
        // C rehydrates B, then A is deleted before C persists.
        let (b, _) = store.rehydrate("resp_b").await.unwrap();
        store.delete("resp_a").await.unwrap();
        store
            .persist("resp_c", Some(&b), vec![message("msg_c")], None, &metadata)
            .await
            .unwrap();
        let (_, history) = store.rehydrate("resp_c").await.unwrap();
        let ids: Vec<_> = history.iter().map(InOutItem::id).collect();
        assert_eq!(ids, [Some("msg_b"), Some("msg_c")]);
    }

    #[tokio::test]
    async fn response_history_preserves_code_interpreter_public_id() {
        let pool = create_pool_with_schema(Some("sqlite://?mode=memory")).await.unwrap();
        let store = ResponseStore::new(pool);
        let output = OutputItem::CodeInterpreterCall(CodeInterpreterCall {
            agent: None,
            id: "ci_public".to_owned(),
            container_id: "cntr_public".to_owned(),
            code: "print(42)".to_owned(),
            status: CodeInterpreterCallStatus::Completed,
            outputs: Some(vec![]),
        });
        store
            .persist(
                "resp_items",
                None,
                vec![InOutItem::Output(output)],
                None,
                &ResponseMetadata::default(),
            )
            .await
            .expect("serialize code interpreter response history");

        let response = store.get("resp_items").await.unwrap();
        let rows = store.history(&response).await.unwrap();
        assert_eq!(rows[0].public_id, "ci_public");
        let data: Value = serde_json::from_str(&rows[0].data).expect("stored output JSON");
        assert_eq!(data["id"], "ci_public");
        assert_eq!(data["type"], "code_interpreter_call");
    }

    #[tokio::test]
    async fn code_interpreter_history_keeps_the_public_item_and_lowers_it_upstream() {
        let pool = create_pool_with_schema(Some("sqlite://?mode=memory")).await.unwrap();
        let store = ResponseStore::new(pool);
        let projection: OutputItem = serde_json::from_value(serde_json::json!({
            "type": "code_interpreter_call",
            "id": "ci_gateway",
            "container_id": "cntr_gateway",
            "code": "print(42)",
            "status": "completed",
            "outputs": [{"type": "logs", "logs": "42\n"}]
        }))
        .expect("public projection");
        store
            .persist(
                "resp_items",
                None,
                vec![InOutItem::Output(projection.clone())],
                None,
                &ResponseMetadata::default(),
            )
            .await
            .expect("serialize response history");

        let (_, history) = store.rehydrate("resp_items").await.unwrap();
        assert_eq!(history, vec![InOutItem::Output(projection)]);
        let inputs = ResponsesInput::from(InOutItem::into_input_items(history));
        let model = Vec::<InputItem>::from(inputs.normalized_model_input(&[], &HashMap::default()).unwrap());
        assert!(
            matches!(&model[..], [InputItem::FunctionCall(call), InputItem::FunctionCallOutput(output)]
            if call.name == "code_interpreter" && call.call_id == "ci_gateway" && output.call_id == "ci_gateway")
        );
    }

    #[tokio::test]
    async fn create_items_rejects_empty_id() {
        let pool = create_pool_with_schema(Some("sqlite://?mode=memory")).await.unwrap();
        let store = ResponseStore::new(pool);
        let input: InputItem = serde_json::from_value(serde_json::json!({
            "type": "message", "id": "", "role": "user", "content": "test"
        }))
        .unwrap();
        let result = store
            .persist(
                "resp_items",
                None,
                vec![InOutItem::Input(input)],
                None,
                &ResponseMetadata::default(),
            )
            .await;
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(err.is_validation());
        assert!(matches!(err, StorageError::Validation(_)));
    }

    #[tokio::test]
    async fn create_items_accepts_missing_id() {
        let pool = create_pool_with_schema(Some("sqlite://?mode=memory")).await.unwrap();
        let store = ResponseStore::new(pool);
        let input: InputItem = serde_json::from_value(serde_json::json!({
            "type": "message", "role": "user", "content": "test"
        }))
        .unwrap();
        let result = store
            .persist(
                "resp_items",
                None,
                vec![InOutItem::Input(input)],
                Some(&snapshot()),
                &ResponseMetadata::default(),
            )
            .await;
        assert!(result.is_ok());
        result.unwrap();
        let items = store
            .get_input_items("resp_items")
            .await
            .unwrap()
            .expect("stored snapshot");
        assert_eq!(items.len(), 1);
        assert!(items[0].id().is_some_and(|id| id.starts_with("msg_")));
    }

    #[test]
    fn test_response_store_disabled() {
        let store = ResponseStore::disabled();
        assert!(store.pool().is_err());
    }

    #[tokio::test]
    async fn missing_response_returns_response_not_found_across_read_methods() {
        let pool = create_pool_with_schema(Some("sqlite://?mode=memory")).await.unwrap();
        let store = ResponseStore::new(pool);

        assert!(matches!(
            store.get("resp_missing").await,
            Err(StorageError::ResponseNotFound { ref id }) if id == "resp_missing"
        ));
        assert!(matches!(
            store.get_snapshot("resp_missing").await,
            Err(StorageError::ResponseNotFound { ref id }) if id == "resp_missing"
        ));
        assert!(matches!(
            store.get_input_items("resp_missing").await,
            Err(StorageError::ResponseNotFound { ref id }) if id == "resp_missing"
        ));
        assert!(matches!(
            store.rehydrate("resp_missing").await,
            Err(StorageError::ResponseNotFound { ref id }) if id == "resp_missing"
        ));
        assert!(matches!(
            ResponseStore::disabled().get_snapshot("resp_missing").await,
            Err(StorageError::NotConfigured)
        ));
    }

    #[test]
    fn test_response_metadata_default() {
        let meta = ResponseMetadata::default();
        assert!(meta.model.is_empty());
        assert!(meta.previous_response_id.is_none());
    }
}
