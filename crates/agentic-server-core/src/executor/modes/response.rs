//! Response storage handler — owns all response store operations.

mod background;

use std::collections::HashSet;

use crate::storage::{
    ConversationSnapshot, ResponseCheckpoint, ResponseData, ResponseMetadata, ResponseStore, StorageError,
};
use crate::types::io::input::retain_window;
use crate::types::io::{InOutItem, InputItem};
use crate::types::io::{ItemOrder, ItemPage, ListItemsResponse};
use crate::types::request_response::ResponsePayload;

use crate::executor::background::{expire_if_stale, now_millis};
use crate::executor::error::{ExecutorError, ExecutorResult};
use crate::executor::request::RequestContext;

/// The conflict for a response stored without a snapshot, such as a `store: false` session checkpoint.
const NOT_RETRIEVABLE: &str = "stored response has no retrievable payload; create a new response with store=true";

/// Handles all response store operations: lookup, rehydration, and persistence.
#[derive(Clone, Debug)]
pub struct ResponseHandler {
    store: ResponseStore,
}

impl ResponseHandler {
    #[must_use]
    pub fn new(store: ResponseStore) -> Self {
        Self { store }
    }

    /// Retrieves the stored payload of a response created with `store=true`: the terminal response, or a background
    /// response's current status.
    ///
    /// # Errors
    /// Returns `ResponseNotFound` for missing IDs, a storage error for unavailable storage, and a conflict
    /// for records stored without a snapshot, such as `store: false` session checkpoints.
    pub async fn get_snapshot(&self, response_id: &str) -> ExecutorResult<ResponsePayload> {
        let snapshot = self
            .store
            .get_snapshot(response_id)
            .await?
            .ok_or_else(|| ExecutorError::Conflict(NOT_RETRIEVABLE.into()))?;
        // A background response whose owner stopped renewing its lease is failed when it is read.
        Ok(expire_if_stale(self, response_id, &snapshot, now_millis())
            .await?
            .unwrap_or(snapshot))
    }

    /// Deletes a stored response and removes its inherited context from response-chain descendants.
    ///
    /// # Errors
    /// Returns an error if the response is missing, history is malformed, or storage is unavailable.
    pub async fn delete(&self, response_id: &str) -> ExecutorResult<()> {
        let mut tx = self.store.begin_tx().await?;
        let root_ids = tx
            .get_history_ids(response_id)
            .await?
            .ok_or_else(|| StorageError::ResponseNotFound {
                id: response_id.to_owned(),
            })?;
        let inherited: HashSet<String> = root_ids.into_iter().collect();
        let mut parents = vec![response_id.to_owned()];
        while let Some(parent) = parents.pop() {
            // Children continue by `previous_response_id`, so none is a conversation turn.
            for (child_id, mut ids) in tx.children_history_ids(&parent).await? {
                ids.retain(|id| !inherited.contains(id));
                tx.update_history_ids(&child_id, &ids).await?;
                parents.push(child_id);
            }
        }
        if !tx.delete(response_id).await? {
            return Err(StorageError::ResponseNotFound {
                id: response_id.to_owned(),
            }
            .into());
        }
        tx.commit().await?;
        Ok(())
    }

    /// Resolve client references without overwriting the stored item with supplied content. An item ID may occur once
    /// in the input and the `history` it continues together.
    pub(crate) async fn resolve_input_items<'a>(
        &self,
        items: &mut [InOutItem],
        history: impl Iterator<Item = &'a InputItem>,
    ) -> ExecutorResult<()> {
        InOutItem::admit_all(items, "input")?;
        let mut seen = HashSet::new();
        let repeated = items
            .iter()
            .filter_map(InOutItem::id)
            .find(|id| !seen.insert((*id).to_owned()))
            .or_else(|| history.filter_map(InputItem::id).find(|id| seen.contains(*id)));
        if let Some(id) = repeated {
            return Err(ExecutorError::UnsupportedValue {
                param: Some("input".into()),
                code: None,
                message: format!(
                    "Duplicate item found with id {id}. Remove duplicate items from your input and try again."
                ),
            });
        }
        let mut stored = self
            .store
            .get_input_items_by_id(&seen.into_iter().collect::<Vec<_>>())
            .await?;
        for item in items {
            if let Some(stored) = item.id().and_then(|id| stored.remove(id)) {
                *item = stored.into_replayed_input();
            }
        }
        Ok(())
    }

    /// Lists stored context, excluding this response's own output.
    ///
    /// # Errors
    /// Returns an error for invalid pagination, missing history, or a response
    /// without a retrievable snapshot.
    pub async fn list_input_items(&self, response_id: &str, page: ItemPage<'_>) -> ExecutorResult<ListItemsResponse> {
        let (mut items, output_count) = self
            .store
            .get_public_history(response_id)
            .await?
            .ok_or_else(|| ExecutorError::Conflict(NOT_RETRIEVABLE.into()))?;
        // Both persistence paths append public outputs after the turn's inputs. Bound the suffix by the snapshot's
        // output count so an inherited output remains input even when a turn supplies no new items.
        for _ in 0..output_count {
            if !items.last().is_some_and(|item| matches!(item, InOutItem::Output(_))) {
                break;
            }
            items.pop();
        }
        if page.order == ItemOrder::Desc {
            items.reverse();
        }
        let start = match page.after.filter(|cursor| !cursor.is_empty()) {
            Some(cursor) => {
                // Match conversation pagination when a public ID occurs repeatedly.
                items
                    .iter()
                    .rposition(|item| item.id() == Some(cursor))
                    .ok_or_else(|| StorageError::ItemCursorNotFound { id: cursor.to_owned() })?
                    + 1
            }
            None => 0,
        };
        let limit = page.limit.get();
        let has_more = items.len() - start > limit;
        Ok(ListItemsResponse::new(
            items.into_iter().skip(start).take(limit).collect(),
            has_more,
        ))
    }

    /// Retrieves the stored response for `previous_response_id`.
    ///
    /// Reads `previous_response_id` from `ctx.original_request`.
    ///
    /// # Errors
    /// Returns `ExecutorError` if `previous_response_id` is absent, the response
    /// is not found, the store is disabled, or the database query fails.
    pub async fn get(&self, ctx: &RequestContext) -> ExecutorResult<ResponseData> {
        let prev_id = ctx
            .original_request
            .previous_response_id
            .as_deref()
            .ok_or_else(|| ExecutorError::InvalidRequest("previous_response_id is required for get".into()))?;
        self.store.get(prev_id).await.map_err(|error| {
            if error.is_not_found() {
                StorageError::PreviousResponseNotFound { id: prev_id.to_owned() }.into()
            } else {
                ExecutorError::Storage(error)
            }
        })
    }

    /// Takes the history the turn continues and resolves the turn's input against it.
    ///
    /// The history is the `conversation` snapshot's, else the session's retained parent's, else the stored
    /// `previous_response_id` chain's, loaded from storage; a turn with neither continues none and gets `None`. The
    /// checkpoint's rows start at the latest compaction a turn produced, and its `history` holds the items, kept from
    /// that compaction on for a session. A stored turn may not resend an item that history holds.
    ///
    /// # Errors
    /// Returns [`StorageError::PreviousResponseNotFound`] for an unknown `previous_response_id` or, for an unstored
    /// session turn, a parent the session does not retain; the duplicate-input error for a repeated item; or
    /// `ExecutorError` if the store is disabled or the history or input is invalid.
    pub async fn rehydrate(
        &self,
        ctx: &mut RequestContext,
        conversation: Option<ConversationSnapshot>,
    ) -> ExecutorResult<Option<ResponseCheckpoint>> {
        // A session turn's parent: `Some(None)` when its session retains none yet.
        let session = ctx.continuation.as_ref().map(|lease| lease.parent.as_deref());
        let store = ctx.original_request.store;
        let checkpoint = match (
            conversation,
            ctx.original_request.previous_response_id.as_deref(),
            session,
        ) {
            (Some(ConversationSnapshot { items, mut checkpoint }), _, _) => {
                checkpoint.continue_from_compaction(&items, &ctx.enriched_request);
                checkpoint.history = InOutItem::into_input_items(items);
                Some(checkpoint)
            }
            (None, Some(_), Some(Some(parent))) => Some(ResponseCheckpoint::clone(parent)),
            (None, Some(prev_id), Some(None)) if !store => {
                return Err(StorageError::PreviousResponseNotFound { id: prev_id.to_owned() }.into());
            }
            (None, Some(prev_id), session) => {
                let (mut checkpoint, history) = self.store.rehydrate(prev_id).await.map_err(|error| {
                    if error.is_not_found() {
                        StorageError::PreviousResponseNotFound { id: prev_id.to_owned() }.into()
                    } else {
                        ExecutorError::Storage(error)
                    }
                })?;
                checkpoint.continue_from_compaction(&history, &ctx.enriched_request);
                let history = InOutItem::into_input_items(history);
                checkpoint.history = if session.is_some() {
                    retain_window(history)
                } else {
                    history
                };
                Some(checkpoint)
            }
            (None, None, _) => None,
        };
        let history = checkpoint
            .iter()
            .filter(|_| store)
            .flat_map(|checkpoint| &checkpoint.history);
        self.resolve_input_items(&mut ctx.new_input_items, history).await?;
        Ok(checkpoint)
    }

    /// Resolves the stored parent reference and prunes any history rows removed by ancestor deletions since rehydration.
    pub(super) async fn parent_history<'a>(
        &self,
        parent: Option<&'a ResponseCheckpoint>,
    ) -> ExecutorResult<Option<(&'a str, Vec<String>)>> {
        let Some(parent) = parent else {
            return Ok(None);
        };
        let Some(parent_id) = parent.response_id.as_deref() else {
            return Ok(None);
        };
        let mut item_ids = parent.history_item_ids.clone();
        // Deleting an ancestor since rehydration removed its rows from the parent's history; do not restore them.
        let current: HashSet<_> = self.store.get(parent_id).await?.history_item_ids.into_iter().collect();
        item_ids.retain(|id| current.contains(id));
        Ok(Some((parent_id, item_ids)))
    }

    /// Stores one response turn: its items, snapshot and metadata, extending the history rehydration captured in
    /// `ctx.checkpoint`. Returns the turn's history rows.
    ///
    /// # Errors
    /// [`ExecutorError::Conflict`] when a turn is already stored under this response's id, or `ExecutorError` if the
    /// store is disabled or the database operation fails.
    pub async fn persist(
        &self,
        ctx: &RequestContext,
        items: Vec<InOutItem>,
        snapshot: Option<&ResponsePayload>,
        metadata: &ResponseMetadata,
    ) -> ExecutorResult<Vec<String>> {
        // A transient session parent has no stored history to extend.
        let parent = self
            .parent_history(ctx.checkpoint.as_ref().filter(|checkpoint| checkpoint.durable))
            .await?;
        let parent = parent.as_ref().map(|(id, ids)| (*id, ids.as_slice()));
        let result = self
            .store
            .persist(&ctx.response_id, parent, items, snapshot, metadata)
            .await;
        match result {
            Err(error) if error.is_unique_violation() => match self.store.get(&ctx.response_id).await {
                Ok(_) => Err(ExecutorError::Conflict(format!(
                    "a turn is already stored under '{}'",
                    ctx.response_id
                ))),
                Err(not_found) if not_found.is_not_found() => Err(ExecutorError::Storage(error)),
                Err(lookup_error) => Err(ExecutorError::Storage(lookup_error)),
            },
            result => result.map_err(ExecutorError::Storage),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TestContext;
    use crate::types::io::ResponsesInput;
    use crate::types::request_response::RequestPayload;

    fn disabled_handler() -> ResponseHandler {
        ResponseHandler::new(ResponseStore::disabled())
    }

    fn make_ctx(previous_response_id: Option<&str>) -> RequestContext {
        let req = RequestPayload {
            model: "test".into(),
            input: ResponsesInput::Text("hi".into()),
            store: true,
            previous_response_id: previous_response_id.map(str::to_string),
            ..Default::default()
        };
        RequestContext {
            multi_agent_tree: None,
            enriched_request: req.clone(),
            original_request: req,
            new_input_items: vec![],
            response_id: "resp_test".into(),
            conversation_id: None,
            checkpoint: None,
            continuation: None,
        }
    }

    #[tokio::test]
    async fn test_get_missing_prev_id_returns_error() {
        let result = disabled_handler().get(&make_ctx(None)).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_rehydrate_no_prev_id_returns_none() {
        let result = disabled_handler().rehydrate(&mut make_ctx(None), None).await;
        assert!(result.unwrap().is_none());
    }

    #[tokio::test]
    async fn test_rehydrate_disabled_store_returns_error() {
        let result = disabled_handler()
            .rehydrate(&mut make_ctx(Some("resp_prev")), None)
            .await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_persist_disabled_store_returns_error() {
        let result = disabled_handler()
            .persist(&make_ctx(None), vec![], None, &ResponseMetadata::default())
            .await;
        assert!(result.is_err());
    }

    /// A call and its output may share an ID prefix, so a reference resolves to the stored item whatever kind the
    /// client named. The recorded `OpenAI` Responses and Conversations behavior does the same.
    #[tokio::test]
    async fn stored_reference_resolves_to_the_stored_item_kind() {
        use crate::storage::create_pool_with_schema;
        use serde_json::json;

        let pool = create_pool_with_schema(Some("sqlite://?mode=memory")).await.unwrap();
        let store = ResponseStore::new(pool);
        let stored: Vec<InOutItem> = serde_json::from_value(json!([
            {"type": "function_call", "id": "fc_call", "call_id": "call_seed", "name": "lookup", "arguments": "{}"},
            {"type": "function_call_output", "id": "fc_output", "call_id": "call_seed", "output": "done"},
            {"type": "shell_call_output", "id": "sho_output", "call_id": "call_shell", "output": []}
        ]))
        .unwrap();
        store
            .persist("resp_seed", None, stored, None, &ResponseMetadata::default())
            .await
            .unwrap();
        let mut references: Vec<InOutItem> = serde_json::from_value(json!([
            {"type": "function_call_output", "id": "fc_call", "call_id": "call_other", "output": "changed"},
            {"type": "function_call", "id": "fc_output", "call_id": "call_other", "name": "other", "arguments": "{}"},
            {"type": "shell_call", "id": "sho_output", "call_id": "call_other", "action": {"commands": ["pwd"]}}
        ]))
        .unwrap();
        ResponseHandler::new(store)
            .resolve_input_items(&mut references, std::iter::empty())
            .await
            .unwrap();
        let resolved: Vec<_> = serde_json::to_value(&references)
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .map(|item| (item["id"].clone(), item["type"].clone(), item["call_id"].clone()))
            .collect();
        assert_eq!(
            resolved,
            [
                (json!("fc_call"), json!("function_call"), json!("call_seed")),
                (json!("fc_output"), json!("function_call_output"), json!("call_seed")),
                (json!("sho_output"), json!("shell_call_output"), json!("call_shell")),
            ]
        );
    }

    #[tokio::test]
    async fn persisted_metadata_keeps_public_selector_after_inference_relaxation() {
        use crate::storage::create_pool_with_schema;
        use crate::types::io::ToolChoice;

        let pool = create_pool_with_schema(Some("sqlite://?mode=memory")).await.unwrap();
        let store = ResponseStore::new(pool);
        let handler = ResponseHandler::new(store.clone());
        let mut ctx = make_ctx(None);
        ctx.enriched_request.tool_choice = Some(ToolChoice::Required);
        ctx.relax_tool_choice();
        assert_eq!(ctx.enriched_request.tool_choice, Some(ToolChoice::Auto));

        let conversations = crate::executor::ConversationHandler::new(crate::storage::ConversationStore::disabled());
        let exec = TestContext::new(String::new())
            .handlers(conversations, handler)
            .build()
            .await;
        let input_only = crate::executor::persist::TurnOutput::Empty;
        crate::executor::persist::persist(ctx, input_only, None, &exec)
            .await
            .unwrap();

        let stored = store.get("resp_test").await.unwrap();
        assert_eq!(stored.metadata.effective_tool_choice, ToolChoice::Required);
    }

    #[tokio::test]
    async fn deleting_an_ancestor_during_a_turn_does_not_restore_its_history() {
        use crate::storage::create_pool_with_schema;

        let pool = create_pool_with_schema(Some("sqlite://?mode=memory")).await.unwrap();
        let store = ResponseStore::new(pool);
        let handler = ResponseHandler::new(store.clone());
        let metadata = ResponseMetadata::default();
        let message = |id: &str| {
            InOutItem::Input(
                serde_json::from_value(serde_json::json!({"type": "message", "id": id, "role": "user", "content": id}))
                    .unwrap(),
            )
        };
        let mut ctx_a = make_ctx(None);
        ctx_a.response_id = "resp_a".into();
        handler
            .persist(&ctx_a, vec![message("msg_a")], None, &metadata)
            .await
            .unwrap();
        let (a, _) = store.rehydrate("resp_a").await.unwrap();
        let mut ctx_b = make_ctx(Some("resp_a"));
        ctx_b.response_id = "resp_b".into();
        ctx_b.checkpoint = Some(a);
        handler
            .persist(&ctx_b, vec![message("msg_b")], None, &metadata)
            .await
            .unwrap();
        // C rehydrates B, then A is deleted before C persists.
        let (b, _) = store.rehydrate("resp_b").await.unwrap();
        handler.delete("resp_a").await.unwrap();
        let mut ctx_c = make_ctx(Some("resp_b"));
        ctx_c.response_id = "resp_c".into();
        ctx_c.checkpoint = Some(b);
        handler
            .persist(&ctx_c, vec![message("msg_c")], None, &metadata)
            .await
            .unwrap();
        let (_, history) = store.rehydrate("resp_c").await.unwrap();
        let ids: Vec<_> = history.iter().map(InOutItem::id).collect();
        assert_eq!(ids, [Some("msg_b"), Some("msg_c")]);
    }
}
