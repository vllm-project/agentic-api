//! Conversation storage handler — owns all conversation store operations.

use crate::storage::conversation::{LatestTurnCheck, TurnWrite};
use crate::storage::{
    ConversationData, ConversationSnapshot, ConversationStore, QueuedTurn, ResponseCheckpoint, ResponseMetadata,
    StorageError,
};
use crate::types::conversations::{ConversationMetadata, ConversationResponse};
use crate::types::io::InOutItem;
use crate::types::io::{ItemPage, ListItemsResponse};
use crate::types::request_response::ResponsePayload;
use crate::utils::common::uuid7_str;

use crate::executor::error::{ExecutorError, ExecutorResult};
use crate::executor::request::RequestContext;

/// Handles all conversation store operations: creation, rehydration, and persistence.
#[derive(Clone, Debug)]
pub struct ConversationHandler {
    store: ConversationStore,
}

impl ConversationHandler {
    #[must_use]
    pub fn new(store: ConversationStore) -> Self {
        Self { store }
    }

    /// Creates a tenant-owned conversation with its metadata and initial history.
    ///
    /// # Errors
    /// Returns an error if more than 20 items are supplied or storage fails.
    pub async fn create(
        &self,
        tenant_id: &str,
        metadata: &ConversationMetadata,
        items: &[InOutItem],
    ) -> ExecutorResult<ConversationResponse> {
        if items.len() > 20 {
            return Err(ExecutorError::InvalidRequest(
                "a conversation accepts at most 20 initial items".into(),
            ));
        }
        InOutItem::admit_all(items, "items")?;
        let mut items = items.to_vec();
        self.mint_unknown_ids(tenant_id, &mut items).await?;
        let id = uuid7_str("conv_");
        self.store
            .create(&id, tenant_id, metadata, &items)
            .await
            .map(conversation_response)
            .map_err(ExecutorError::Storage)
    }

    /// `OpenAI` reuses a stored item named by a supplied ID and gives every other supplied ID a new one, so each copy of
    /// a repeated new ID becomes its own item.
    async fn mint_unknown_ids(&self, tenant_id: &str, items: &mut [InOutItem]) -> ExecutorResult<()> {
        let supplied: Vec<String> = items.iter().filter_map(InOutItem::id).map(str::to_owned).collect();
        if supplied.is_empty() {
            return Ok(());
        }
        let stored = self.store.stored_item_ids(tenant_id, &supplied).await?;
        for item in items
            .iter_mut()
            .filter(|item| item.id().is_some_and(|id| !stored.contains(id)))
        {
            item.set_id(item.minted_id());
        }
        Ok(())
    }

    /// Retrieves a tenant-owned conversation.
    ///
    /// # Errors
    /// Returns an error if the conversation does not exist or storage fails.
    pub async fn retrieve(&self, tenant_id: &str, conversation_id: &str) -> ExecutorResult<ConversationResponse> {
        self.store
            .retrieve(tenant_id, conversation_id)
            .await
            .map(conversation_response)
            .map_err(ExecutorError::Storage)
    }

    /// Updates metadata on a tenant-owned conversation.
    ///
    /// # Errors
    /// Returns an error if the conversation does not exist or storage fails.
    pub async fn update_metadata(
        &self,
        tenant_id: &str,
        conversation_id: &str,
        metadata: ConversationMetadata,
    ) -> ExecutorResult<ConversationResponse> {
        self.store
            .update_metadata(tenant_id, conversation_id, metadata)
            .await
            .map(conversation_response)
            .map_err(ExecutorError::Storage)
    }

    /// Deletes a tenant-owned conversation.
    ///
    /// # Errors
    /// Returns an error if the conversation does not exist or storage fails.
    pub async fn delete(&self, tenant_id: &str, conversation_id: &str) -> ExecutorResult<()> {
        self.store
            .delete(tenant_id, conversation_id)
            .await
            .map_err(ExecutorError::Storage)
    }

    /// Loads the conversation referenced by the request: its history items and the checkpoint of its latest turn.
    ///
    /// # Errors
    /// Returns `ExecutorError` if `conversation` is absent or does not exist, the store is
    /// disabled, or the database query fails.
    pub async fn rehydrate(&self, ctx: &RequestContext) -> ExecutorResult<ConversationSnapshot> {
        let conv_id = ctx
            .original_request
            .conversation
            .as_deref()
            .ok_or_else(|| ExecutorError::InvalidRequest("conversation is required for rehydrate".into()))?;
        self.store.rehydrate(conv_id).await.map_err(ExecutorError::Storage)
    }

    /// Creates items in a conversation, returning typed responses.
    ///
    /// # Errors
    /// Returns `ExecutorError` if conversation not found, items invalid, or database operation fails.
    pub async fn create_items(
        &self,
        tenant_id: &str,
        conversation_id: &str,
        mut items: Vec<InOutItem>,
    ) -> ExecutorResult<ListItemsResponse> {
        if items.is_empty() || items.len() > 20 {
            return Err(ExecutorError::InvalidRequest(
                "items must contain between 1 and 20 items".into(),
            ));
        }
        InOutItem::admit_all(&items, "items")?;
        self.mint_unknown_ids(tenant_id, &mut items).await?;
        let created = self
            .store
            .create_items(tenant_id, conversation_id, items)
            .await
            .map_err(ExecutorError::Storage)?;
        Ok(ListItemsResponse::new(created, false))
    }

    /// Lists items in a conversation with pagination.
    ///
    /// # Errors
    /// Returns `ExecutorError` if conversation not found or database query fails.
    pub async fn list_items(
        &self,
        tenant_id: &str,
        conversation_id: &str,
        page: ItemPage<'_>,
    ) -> ExecutorResult<ListItemsResponse> {
        // Fetch one extra item to determine if there are more items
        let mut items = self
            .store
            .list_items(tenant_id, conversation_id, page.limit.probe(), page.after, page.order)
            .await
            .map_err(ExecutorError::Storage)?;
        let has_more = items.len() > page.limit.get();
        items.truncate(page.limit.get());
        Ok(ListItemsResponse::new(items, has_more))
    }

    /// Retrieves a single item by ID.
    ///
    /// # Errors
    /// Returns `ExecutorError` if item not found or database query fails.
    pub async fn retrieve_item(
        &self,
        tenant_id: &str,
        conversation_id: &str,
        item_id: &str,
    ) -> ExecutorResult<InOutItem> {
        self.store
            .retrieve_item(tenant_id, conversation_id, item_id)
            .await
            .map_err(ExecutorError::Storage)
    }

    /// Deletes an item by ID, returning the updated conversation.
    ///
    /// # Errors
    /// Returns `ExecutorError` if item not found or database operation fails.
    pub async fn delete_item(
        &self,
        tenant_id: &str,
        conversation_id: &str,
        item_id: &str,
    ) -> ExecutorResult<ConversationResponse> {
        self.store
            .delete_item(tenant_id, conversation_id, item_id)
            .await
            .map(conversation_response)
            .map_err(ExecutorError::Storage)
    }

    /// Stores one conversation turn: only its own items, with its snapshot and metadata. The store tracks sequence
    /// numbers and appends, so prior history is never re-inserted.
    ///
    /// # Errors
    /// Returns `ExecutorError` if `conversation` is absent on the context,
    /// the store is disabled, or the database operation fails.
    pub async fn persist(
        &self,
        ctx: &RequestContext,
        items: Vec<InOutItem>,
        snapshot: Option<&ResponsePayload>,
        metadata: &ResponseMetadata,
    ) -> ExecutorResult<()> {
        let (conversation_id, checkpoint) = turn_target(ctx)?;
        let turn = TurnWrite {
            response_id: &ctx.response_id,
            items,
            snapshot,
            metadata,
            claim: None,
        };
        let stored = self
            .store
            .persist_turn(
                conversation_id,
                &checkpoint.history_item_ids,
                expected_latest(checkpoint),
                turn,
            )
            .await?;
        ensure_turn_stored(conversation_id, stored)
    }

    /// Stores a background turn as `queued`, as [`Self::persist`] stores a finished one; its job appends the output.
    ///
    /// # Errors
    /// As [`Self::persist`].
    pub(crate) async fn enqueue_background(&self, ctx: &RequestContext, turn: QueuedTurn<'_>) -> ExecutorResult<()> {
        let (conversation_id, checkpoint) = turn_target(ctx)?;
        let turn = TurnWrite {
            response_id: turn.response_id,
            items: turn.items,
            snapshot: Some(turn.snapshot),
            metadata: turn.metadata,
            claim: Some(turn.claim),
        };
        let stored = self
            .store
            .persist_turn(
                conversation_id,
                &checkpoint.history_item_ids,
                expected_latest(checkpoint),
                turn,
            )
            .await?;
        ensure_turn_stored(conversation_id, stored)
    }
}

fn expected_latest(checkpoint: &ResponseCheckpoint) -> LatestTurnCheck<'_> {
    if checkpoint.requires_latest {
        LatestTurnCheck::Exact(checkpoint.response_id.as_deref())
    } else {
        LatestTurnCheck::Any
    }
}

fn conversation_response(data: ConversationData) -> ConversationResponse {
    ConversationResponse::new(data.conversation_id, data.created_at, data.metadata)
}

/// The conversation a turn is stored in, and the checkpoint it continued.
fn turn_target(ctx: &RequestContext) -> ExecutorResult<(&str, &ResponseCheckpoint)> {
    let conversation_id = ctx
        .conversation_id
        .as_deref()
        .ok_or_else(|| ExecutorError::InvalidRequest("conversation is required for persist".into()))?;
    let checkpoint = ctx
        .checkpoint
        .as_ref()
        .ok_or_else(|| ExecutorError::InvalidRequest("conversation checkpoint is required for persist".into()))?;
    Ok((conversation_id, checkpoint))
}

fn ensure_turn_stored(conversation_id: &str, stored: bool) -> ExecutorResult<()> {
    if stored {
        return Ok(());
    }
    Err(ExecutorError::ConversationLocked {
        source: StorageError::ConversationConflict {
            conversation_id: conversation_id.to_owned(),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{ResponseCheckpoint, ResponseMetadata, create_pool_with_schema};
    use crate::test_support::TestContext;
    use crate::types::io::ResponsesInput;
    use crate::types::io::{InputItem, InputMessageContent};
    use crate::types::request_response::RequestPayload;

    fn disabled_handler() -> ConversationHandler {
        ConversationHandler::new(ConversationStore::disabled())
    }

    fn make_ctx(conversation_id: Option<&str>) -> RequestContext {
        let req = RequestPayload {
            model: "test".into(),
            input: ResponsesInput::Text("hi".into()),
            store: true,
            conversation: conversation_id.map(str::to_string),
            ..Default::default()
        };
        RequestContext {
            multi_agent_tree: None,
            enriched_request: req.clone(),
            original_request: req,
            new_input_items: vec![],
            response_id: "resp_test".into(),
            conversation_id: conversation_id.map(str::to_string),
            checkpoint: None,
            continuation: None,
        }
    }

    #[tokio::test]
    async fn test_rehydrate_missing_id_returns_error() {
        let result = disabled_handler().rehydrate(&make_ctx(None)).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_rehydrate_disabled_store_returns_error() {
        let result = disabled_handler().rehydrate(&make_ctx(Some("conv_1"))).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_persist_missing_conv_id_returns_error() {
        let result = disabled_handler()
            .persist(&make_ctx(None), vec![], None, &ResponseMetadata::default())
            .await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn persist_records_the_turn_and_its_metadata() -> Result<(), Box<dyn std::error::Error>> {
        use crate::types::io::ToolChoice;

        let pool = create_pool_with_schema(Some("sqlite://?mode=memory")).await?;
        let store = ConversationStore::new(pool);
        let conversation = store
            .create("conv_meta", "default_tenant", &ConversationMetadata::new(), &[])
            .await?;
        let handler = ConversationHandler::new(store.clone());
        let mut ctx = make_ctx(Some(&conversation.conversation_id));
        ctx.new_input_items = ctx.original_request.input.clone().into_canonical_items();
        ctx.checkpoint = Some(ResponseCheckpoint::default());
        ctx.enriched_request.tool_choice = Some(ToolChoice::Required);
        ctx.relax_tool_choice();

        let responses = crate::executor::ResponseHandler::new(crate::storage::ResponseStore::disabled());
        let exec = TestContext::new(String::new())
            .handlers(handler, responses)
            .build()
            .await;
        let input_only = crate::executor::persist::TurnOutput::Empty;
        crate::executor::persist::persist(ctx, input_only, None, &exec).await?;

        let snapshot = store.rehydrate(&conversation.conversation_id).await?;
        let metadata = snapshot.checkpoint.metadata.clone();
        assert_eq!(metadata.effective_tool_choice, ToolChoice::Required);
        assert_eq!(snapshot.items.len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn persist_appends_after_a_turn_stored_while_it_ran() -> Result<(), Box<dyn std::error::Error>> {
        let pool = create_pool_with_schema(Some("sqlite://?mode=memory")).await?;
        let store = ConversationStore::new(pool);
        let conversation = store
            .create("conv_append", "default_tenant", &ConversationMetadata::new(), &[])
            .await?;
        let handler = ConversationHandler::new(store.clone());
        let mut ctx = make_ctx(Some(&conversation.conversation_id));
        ctx.new_input_items = ctx.original_request.input.clone().into_canonical_items();
        ctx.checkpoint = Some(ResponseCheckpoint::default());
        let competing_items = Vec::from(&ResponsesInput::Text("competing input".into()))
            .into_iter()
            .map(InOutItem::Input)
            .collect();
        store
            .persist(
                &conversation.conversation_id,
                &[],
                "resp_competing",
                competing_items,
                None,
                &ResponseMetadata::default(),
            )
            .await?;

        // OpenAI stores a turn after whatever the conversation gained while it ran.
        handler
            .persist(&ctx, ctx.new_input_items.clone(), None, &ResponseMetadata::default())
            .await?;

        let snapshot = store.rehydrate(&conversation.conversation_id).await?;
        assert_eq!(snapshot.items.len(), 2);
        assert!(matches!(
            &snapshot.items[0],
            InOutItem::Input(InputItem::Message(message))
                if matches!(&message.content, InputMessageContent::Text(text) if text == "competing input")
        ));
        Ok(())
    }
}
