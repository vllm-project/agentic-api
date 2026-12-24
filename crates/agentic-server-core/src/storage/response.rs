//! Response storage operations and queries.

use std::collections::{HashMap, HashSet};
use std::convert::TryFrom;
use std::sync::Arc;

use super::models::background::{Claim, claim_in_tx};
use super::models::{item, response};
use super::pool::DbPool;
use super::types::item::{decode_public, encode};
use super::types::response::{encode_history, snapshot_output_count};
use super::types::{ResponseCheckpoint, ResponseData, ResponseMetadata, StorageError, StoreResult};
use crate::types::io::InOutItem;
use crate::types::request_response::ResponsePayload;

mod background;

/// One response turn to store: its row, the history it extends, and the claim that queues a background turn.
struct ResponseWrite<'a> {
    response_id: &'a str,
    parent: Option<&'a ResponseCheckpoint>,
    new_items: Vec<InOutItem>,
    snapshot: Option<&'a ResponsePayload>,
    metadata: &'a ResponseMetadata,
    claim: Option<Claim<'a>>,
}

/// Response storage operations.
#[derive(Clone, Debug)]
pub struct ResponseStore {
    pool: Option<Arc<DbPool>>,
}

impl ResponseStore {
    /// Creates a disabled response store (no persistence).
    ///
    /// Useful for testing or when response storage is not configured.
    #[must_use]
    pub fn disabled() -> Self {
        Self { pool: None }
    }

    /// Creates a new response store with database pool.
    ///
    /// # Arguments
    ///
    /// * `pool` - Connection pool for database access
    #[must_use]
    pub fn new(pool: Arc<DbPool>) -> Self {
        Self { pool: Some(pool) }
    }

    /// Returns a reference to the database pool.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::NotConfigured`] if store is disabled (no pool configured).
    fn pool(&self) -> StoreResult<&DbPool> {
        self.pool.as_deref().ok_or(StorageError::NotConfigured)
    }

    /// Reassigns legacy responses from `default_tenant` (or an unowned pre-migration row) to `tenant_id`.
    ///
    /// The selected responses and every response connected to them by `previous_response_id` move together,
    /// along with the history items they own, in one transaction. Rows already owned by another tenant,
    /// conversation turns, and active background responses are refused so an operator cannot split a
    /// response from its conversation, job, or history. Returns every moved response ID in sorted order.
    ///
    /// # Errors
    /// Returns [`StorageError::Validation`] for an empty target, a missing or ineligible response, or a
    /// history item owned by another tenant; returns [`StorageError::InvalidResponseHistory`] when a selected
    /// response has malformed history references; returns a database error when a query or update fails.
    pub async fn reassign_legacy_responses(
        &self,
        tenant_id: &str,
        response_ids: &[String],
    ) -> StoreResult<Vec<String>> {
        super::recovery::reassign_legacy_responses(self.pool()?, tenant_id, response_ids).await
    }

    /// Loads a stored response row owned by `tenant_id` or maps absence to [`StorageError::ResponseNotFound`].
    async fn fetch_row(&self, tenant_id: &str, response_id: &str) -> StoreResult<response::Response> {
        response::get(self.pool()?, tenant_id, response_id)
            .await?
            .ok_or_else(|| StorageError::ResponseNotFound {
                id: response_id.to_owned(),
            })
    }

    /// Retrieves typed continuation metadata and history references without decoding the response snapshot.
    ///
    /// # Errors
    ///
    /// Returns an error if the response is missing or invalid, the database query fails, or the store is disabled.
    pub async fn get(&self, tenant_id: &str, response_id: &str) -> StoreResult<ResponseData> {
        self.fetch_row(tenant_id, response_id)
            .await
            .and_then(ResponseData::try_from)
    }

    /// Retrieves the response snapshot with optional result expansions, or `None` when it was stored
    /// without one (a `store: false` session checkpoint).
    ///
    /// # Errors
    ///
    /// Returns an error if the response is missing, the snapshot is invalid, the database query fails, or the
    /// store is disabled.
    pub async fn get_snapshot(&self, tenant_id: &str, response_id: &str) -> StoreResult<Option<ResponsePayload>> {
        self.fetch_row(tenant_id, response_id)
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
    pub async fn delete(&self, tenant_id: &str, response_id: &str) -> StoreResult<()> {
        let mut tx = self.pool()?.begin().await?;
        if !response::delete_in_tx(&mut tx, tenant_id, response_id).await? {
            return Err(StorageError::ResponseNotFound {
                id: response_id.to_owned(),
            });
        }
        tx.commit().await?;
        Ok(())
    }

    /// Resolve supplied public item IDs to their stored public items for `tenant_id`, in one query, when storage is
    /// configured. Public IDs are scoped to the tenant that stored them.
    ///
    /// # Errors
    /// Returns an error if the database query fails or a stored item is invalid.
    pub async fn get_input_items_by_id(
        &self,
        tenant_id: &str,
        ids: &[String],
    ) -> StoreResult<HashMap<String, InOutItem>> {
        let Some(pool) = self.pool.as_deref().filter(|_| !ids.is_empty()) else {
            return Ok(HashMap::new());
        };
        let mut items = HashMap::new();
        for row in item::get_tenant_items_by_public_id(pool, tenant_id, ids).await? {
            items.insert(row.public_id.clone(), decode_public(&row)?);
        }
        Ok(items)
    }

    /// Loads the public items a response was generated from: its history without its own output, in history
    /// order. Returns `None` for a response stored without a snapshot, whose output is unknown.
    ///
    /// # Errors
    /// Returns an error for a missing response, missing or invalid history, unavailable storage, or query failure.
    pub async fn get_input_items(&self, tenant_id: &str, response_id: &str) -> StoreResult<Option<Vec<InOutItem>>> {
        let row = self.fetch_row(tenant_id, response_id).await?;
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

    /// Loads a response's checkpoint together with its full history.
    ///
    /// # Errors
    ///
    /// Returns an error if the response or a history item is missing or invalid, the database query
    /// fails, or the store is disabled.
    pub async fn rehydrate(
        &self,
        tenant_id: &str,
        response_id: &str,
    ) -> StoreResult<(ResponseCheckpoint, Vec<InOutItem>)> {
        let response = self.get(tenant_id, response_id).await?;
        let items = self
            .history(&response)
            .await?
            .iter()
            .map(InOutItem::try_from)
            .collect::<StoreResult<_>>()?;
        Ok((response.into(), items))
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
        tenant_id: &str,
        response_id: &str,
        parent: Option<&ResponseCheckpoint>,
        new_items: Vec<InOutItem>,
        snapshot: Option<&ResponsePayload>,
        metadata: &ResponseMetadata,
    ) -> StoreResult<Vec<String>> {
        let write = ResponseWrite {
            response_id,
            parent,
            new_items,
            snapshot,
            metadata,
            claim: None,
        };
        self.insert(tenant_id, write).await
    }

    /// [`Self::persist`], also marking the row as a `queued` background response for `claim`'s owner.
    async fn insert(&self, tenant_id: &str, write: ResponseWrite<'_>) -> StoreResult<Vec<String>> {
        let ResponseWrite {
            response_id,
            parent,
            new_items,
            snapshot,
            metadata,
            claim,
        } = write;
        let pool = self.pool()?;

        let previous_response_id = parent.and_then(|parent| parent.response_id.as_deref());
        let mut item_ids = parent.map(|parent| parent.history_item_ids.clone()).unwrap_or_default();
        if let Some(parent_id) = previous_response_id {
            // Deleting an ancestor since rehydration removed its rows from the parent's history; do not restore them.
            let current: HashSet<_> = self
                .get(tenant_id, parent_id)
                .await?
                .history_item_ids
                .into_iter()
                .collect();
            item_ids.retain(|id| current.contains(id));
        }
        let new_items = new_items.iter().map(encode).collect::<StoreResult<Vec<_>>>()?;
        let snapshot_json = snapshot.map(String::try_from).transpose()?;
        let metadata_json = String::try_from(metadata)?;

        let mut tx = pool.begin().await?;

        // History rows get their own row IDs, so repeated public IDs keep every position.
        let created = item::create_in_tx(&mut tx, new_items, None, tenant_id).await?;
        item_ids.extend(created.into_iter().map(|item| item.id));
        let history_item_ids_json = encode_history(&item_ids)?;

        response::create_in_tx(
            &mut tx,
            response::NewResponse {
                id: response_id,
                tenant_id,
                conversation_id: None,
                previous_response_id,
                history_item_ids: Some(&history_item_ids_json),
                snapshot: snapshot_json.as_deref(),
                metadata: Some(&metadata_json),
            },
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
    use crate::types::tenant::DEFAULT_TENANT_ID;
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
                DEFAULT_TENANT_ID,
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
            .get_input_items(DEFAULT_TENANT_ID, "resp_items")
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
            .persist(
                DEFAULT_TENANT_ID,
                "resp_a",
                None,
                vec![message("msg_a")],
                None,
                &metadata,
            )
            .await
            .unwrap();
        let (a, _) = store.rehydrate(DEFAULT_TENANT_ID, "resp_a").await.unwrap();
        store
            .persist(
                DEFAULT_TENANT_ID,
                "resp_b",
                Some(&a),
                vec![message("msg_b")],
                None,
                &metadata,
            )
            .await
            .unwrap();
        // C rehydrates B, then A is deleted before C persists.
        let (b, _) = store.rehydrate(DEFAULT_TENANT_ID, "resp_b").await.unwrap();
        store.delete(DEFAULT_TENANT_ID, "resp_a").await.unwrap();
        store
            .persist(
                DEFAULT_TENANT_ID,
                "resp_c",
                Some(&b),
                vec![message("msg_c")],
                None,
                &metadata,
            )
            .await
            .unwrap();
        let (_, history) = store.rehydrate(DEFAULT_TENANT_ID, "resp_c").await.unwrap();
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
                DEFAULT_TENANT_ID,
                "resp_items",
                None,
                vec![InOutItem::Output(output)],
                None,
                &ResponseMetadata::default(),
            )
            .await
            .expect("serialize code interpreter response history");

        let response = store.get(DEFAULT_TENANT_ID, "resp_items").await.unwrap();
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
                DEFAULT_TENANT_ID,
                "resp_items",
                None,
                vec![InOutItem::Output(projection.clone())],
                None,
                &ResponseMetadata::default(),
            )
            .await
            .expect("serialize response history");

        let (_, history) = store.rehydrate(DEFAULT_TENANT_ID, "resp_items").await.unwrap();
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
                DEFAULT_TENANT_ID,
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
                DEFAULT_TENANT_ID,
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
            .get_input_items(DEFAULT_TENANT_ID, "resp_items")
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
            store.get(DEFAULT_TENANT_ID, "resp_missing").await,
            Err(StorageError::ResponseNotFound { ref id }) if id == "resp_missing"
        ));
        assert!(matches!(
            store.get_snapshot(DEFAULT_TENANT_ID, "resp_missing").await,
            Err(StorageError::ResponseNotFound { ref id }) if id == "resp_missing"
        ));
        assert!(matches!(
            store.get_input_items(DEFAULT_TENANT_ID, "resp_missing").await,
            Err(StorageError::ResponseNotFound { ref id }) if id == "resp_missing"
        ));
        assert!(matches!(
            store.rehydrate(DEFAULT_TENANT_ID, "resp_missing").await,
            Err(StorageError::ResponseNotFound { ref id }) if id == "resp_missing"
        ));
        assert!(matches!(
            ResponseStore::disabled()
                .get_snapshot(DEFAULT_TENANT_ID, "resp_missing")
                .await,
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
