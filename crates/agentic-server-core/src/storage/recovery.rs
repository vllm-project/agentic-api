//! Operator-controlled reassignment of legacy stored state to a principal tenant.

use std::collections::{BTreeMap, BTreeSet};

use super::models::{conversation, item, response};
use super::pool::{DbPool, DbTransaction};
use super::types::{StorageError, StoreResult};
use crate::types::tenant::DEFAULT_TENANT_ID;

/// Rows moved by an operator-controlled tenant reassignment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TenantReassignment {
    /// Moved response IDs in sorted order.
    pub responses: Vec<String>,
    /// Moved conversation IDs in sorted order.
    pub conversations: Vec<String>,
}

/// Reassigns legacy stored responses in `pool`; see [`super::response::ResponseStore::reassign_legacy_responses`].
///
/// # Errors
/// As [`super::response::ResponseStore::reassign_legacy_responses`].
pub async fn reassign_legacy_responses(
    pool: &DbPool,
    tenant_id: &str,
    response_ids: &[String],
) -> StoreResult<Vec<String>> {
    Ok(reassign_legacy_tenant(pool, tenant_id, response_ids, &[])
        .await?
        .responses)
}

/// Reassigns legacy conversations and their related responses and items in `pool`.
///
/// # Errors
/// As [`super::conversation::ConversationStore::reassign_legacy_conversations`].
pub async fn reassign_legacy_conversations(
    pool: &DbPool,
    tenant_id: &str,
    conversation_ids: &[String],
) -> StoreResult<TenantReassignment> {
    reassign_legacy_tenant(pool, tenant_id, &[], conversation_ids).await
}

/// Reassigns legacy responses and conversations in one transaction.
///
/// Standalone responses move with every response connected by `previous_response_id` and the history items
/// they own. Each selected conversation moves with all of its responses, items, and the history items those
/// responses reference. Rows already owned by another tenant, active background responses, conversation turns
/// selected by response ID, and cross-conversation references are refused so an operator cannot split state
/// across tenants.
///
/// # Errors
/// Returns [`StorageError::Validation`] for an empty target, a missing or ineligible row, or a conflicting
/// owner; returns [`StorageError::InvalidResponseHistory`] or [`StorageError::InvalidHistoryItem`] when a
/// response's history references are malformed or missing; returns a database error when a query or update
/// fails.
pub async fn reassign_legacy_tenant(
    pool: &DbPool,
    tenant_id: &str,
    response_ids: &[String],
    conversation_ids: &[String],
) -> StoreResult<TenantReassignment> {
    validate_target_tenant(tenant_id)?;
    let requested_responses = requested_ids("response", response_ids)?;
    let requested_conversations = requested_ids("conversation", conversation_ids)?;
    if requested_responses.is_empty() && requested_conversations.is_empty() {
        return Err(StorageError::Validation(
            "at least one response or conversation ID is required".to_owned(),
        ));
    }
    let mut tx = pool.begin().await?;
    let mut moved_responses = BTreeSet::new();
    let mut moved_items = BTreeSet::new();

    if !requested_responses.is_empty() {
        let responses = expand_chain(&mut tx, &requested_responses).await?;
        for id in &requested_responses {
            if !responses.contains_key(id) {
                return Err(StorageError::Validation(format!("response '{id}' was not found")));
            }
        }
        for row in responses.values() {
            ensure_legacy_standalone(row)?;
        }
        let response_ids: Vec<String> = responses.keys().cloned().collect();
        ensure_no_active_background(&mut tx, &response_ids).await?;
        let history_item_ids = history_item_ids(responses.values())?;
        validate_standalone_history_items(&mut tx, &history_item_ids).await?;
        moved_responses.extend(response_ids);
        moved_items.extend(history_item_ids);
    }

    for conversation_id in &requested_conversations {
        let conversation = load_legacy_conversation(&mut tx, conversation_id).await?;
        collect_conversation_rows(&mut tx, &conversation, &mut moved_responses, &mut moved_items).await?;
    }

    let moved_responses: Vec<String> = moved_responses.into_iter().collect();
    let moved_items: Vec<String> = moved_items.into_iter().collect();
    let moved_conversations: Vec<String> = requested_conversations.into_iter().collect();

    let responses_moved =
        response::reassign_legacy_tenant_in_tx(&mut tx, &moved_responses, DEFAULT_TENANT_ID, tenant_id).await?;
    if responses_moved != moved_responses.len() as u64 {
        return Err(StorageError::Validation(
            "stored responses changed while they were being reassigned".to_owned(),
        ));
    }
    if !moved_items.is_empty() {
        let items_moved =
            item::reassign_legacy_tenant_in_tx(&mut tx, &moved_items, DEFAULT_TENANT_ID, tenant_id).await?;
        if items_moved != moved_items.len() as u64 {
            return Err(StorageError::Validation(
                "stored history items changed while they were being reassigned".to_owned(),
            ));
        }
    }
    if !moved_conversations.is_empty() {
        let conversations_moved =
            conversation::reassign_legacy_tenant_in_tx(&mut tx, &moved_conversations, DEFAULT_TENANT_ID, tenant_id)
                .await?;
        if conversations_moved != moved_conversations.len() as u64 {
            return Err(StorageError::Validation(
                "stored conversations changed while they were being reassigned".to_owned(),
            ));
        }
    }
    tx.commit().await?;
    Ok(TenantReassignment {
        responses: moved_responses,
        conversations: moved_conversations,
    })
}

fn validate_target_tenant(tenant_id: &str) -> StoreResult<()> {
    if tenant_id.is_empty() || tenant_id == DEFAULT_TENANT_ID {
        return Err(StorageError::Validation(
            "target tenant must be a non-default tenant derived from a principal".to_owned(),
        ));
    }
    Ok(())
}

fn requested_ids(kind: &str, ids: &[String]) -> StoreResult<BTreeSet<String>> {
    if ids.iter().any(String::is_empty) {
        return Err(StorageError::Validation(format!("{kind} ID cannot be empty")));
    }
    Ok(ids.iter().cloned().collect())
}

async fn ensure_no_active_background(tx: &mut DbTransaction<'_>, response_ids: &[String]) -> StoreResult<()> {
    if let Some(active) = response::active_background_in_tx(tx, response_ids).await? {
        return Err(StorageError::Validation(format!(
            "response '{active}' is an active background response; stop its gateway job first"
        )));
    }
    Ok(())
}

async fn load_legacy_conversation(
    tx: &mut DbTransaction<'_>,
    conversation_id: &str,
) -> StoreResult<conversation::Conversation> {
    let rows = conversation::select_any_tenant_by_ids_in_tx(tx, &[conversation_id.to_owned()]).await?;
    let Some(conversation) = rows.into_iter().next() else {
        return Err(StorageError::Validation(format!(
            "conversation '{conversation_id}' was not found"
        )));
    };
    if !is_legacy_tenant(conversation.tenant_id.as_deref()) {
        return Err(StorageError::Validation(format!(
            "conversation '{conversation_id}' is owned by another tenant"
        )));
    }
    Ok(conversation)
}

async fn collect_conversation_rows(
    tx: &mut DbTransaction<'_>,
    conversation: &conversation::Conversation,
    moved_responses: &mut BTreeSet<String>,
    moved_items: &mut BTreeSet<String>,
) -> StoreResult<()> {
    let conversation_id = conversation.id.as_str();
    let responses = response::select_any_tenant_by_conversation_ids_in_tx(tx, &[conversation_id.to_owned()]).await?;
    let response_ids: BTreeSet<String> = responses.iter().map(|row| row.id.clone()).collect();
    for row in &responses {
        if !is_legacy_tenant(row.tenant_id.as_deref()) {
            return Err(StorageError::Validation(format!(
                "response '{}' belongs to conversation '{conversation_id}' and is owned by another tenant",
                row.id
            )));
        }
        if let Some(parent) = row.previous_response_id.as_deref()
            && !response_ids.contains(parent)
        {
            return Err(StorageError::Validation(format!(
                "response '{}' continues response '{parent}' outside conversation '{conversation_id}'",
                row.id
            )));
        }
    }
    if let Some(latest) = conversation.latest_response_id.as_deref()
        && !response_ids.contains(latest)
    {
        return Err(StorageError::Validation(format!(
            "conversation '{conversation_id}' latest response '{latest}' is outside the conversation"
        )));
    }
    let active_ids: Vec<String> = response_ids.iter().cloned().collect();
    ensure_no_active_background(tx, &active_ids).await?;

    let items = item::select_any_tenant_by_conversation_ids_in_tx(tx, &[conversation_id.to_owned()]).await?;
    for row in &items {
        if !is_legacy_tenant(row.tenant_id.as_deref()) {
            return Err(StorageError::Validation(format!(
                "item '{}' belongs to conversation '{conversation_id}' and is owned by another tenant",
                row.id
            )));
        }
    }
    let history_ids = history_item_ids(responses.iter())?;
    let history_items = item::select_any_tenant_by_ids_in_tx(tx, &history_ids).await?;
    let mut found = BTreeSet::new();
    for row in &history_items {
        if !is_legacy_tenant(row.tenant_id.as_deref()) {
            return Err(StorageError::Validation(format!(
                "history item '{}' is owned by another tenant",
                row.id
            )));
        }
        if let Some(other) = row.conversation_id.as_deref()
            && other != conversation_id
        {
            return Err(StorageError::Validation(format!(
                "history item '{}' belongs to another conversation",
                row.id
            )));
        }
        found.insert(row.id.clone());
    }
    if let Some(missing) = history_ids.iter().find(|id| !found.contains(*id)) {
        return Err(StorageError::InvalidHistoryItem {
            item_id: missing.clone(),
        });
    }
    moved_responses.extend(response_ids);
    moved_items.extend(items.into_iter().map(|row| row.id));
    moved_items.extend(found);
    Ok(())
}

async fn expand_chain(
    tx: &mut DbTransaction<'_>,
    requested: &BTreeSet<String>,
) -> StoreResult<BTreeMap<String, response::Response>> {
    let mut responses = load_responses(tx, requested).await?;
    let mut expanded = requested.clone();
    loop {
        let known: Vec<String> = responses.keys().cloned().collect();
        let parents: BTreeSet<String> = responses
            .values()
            .filter_map(|row| row.previous_response_id.as_ref())
            .filter(|parent_id| expanded.insert((*parent_id).clone()))
            .cloned()
            .collect();
        if !parents.is_empty() {
            let loaded = load_responses(tx, &parents).await?;
            if let Some(missing) = parents.iter().find(|id| !loaded.contains_key(*id)) {
                return Err(StorageError::Validation(format!(
                    "response chain references missing response '{missing}'"
                )));
            }
            responses.extend(loaded);
        }
        let mut added_child = false;
        for child in response::select_any_tenant_children_in_tx(tx, &known).await? {
            if !responses.contains_key(&child.id) && expanded.insert(child.id.clone()) {
                responses.insert(child.id.clone(), child);
                added_child = true;
            }
        }
        if parents.is_empty() && !added_child {
            return Ok(responses);
        }
    }
}

async fn load_responses(
    tx: &mut DbTransaction<'_>,
    ids: &BTreeSet<String>,
) -> StoreResult<BTreeMap<String, response::Response>> {
    let ids: Vec<String> = ids.iter().cloned().collect();
    Ok(response::select_any_tenant_by_ids_in_tx(tx, &ids)
        .await?
        .into_iter()
        .map(|row| (row.id.clone(), row))
        .collect())
}

fn history_item_ids<'a>(responses: impl IntoIterator<Item = &'a response::Response>) -> StoreResult<Vec<String>> {
    let mut item_ids = BTreeSet::new();
    for row in responses {
        let history = row
            .history_item_ids_vec()
            .map_err(|_| StorageError::InvalidResponseHistory {
                response_id: row.id.clone(),
            })?;
        item_ids.extend(history);
    }
    Ok(item_ids.into_iter().collect())
}

async fn validate_standalone_history_items(tx: &mut DbTransaction<'_>, history_item_ids: &[String]) -> StoreResult<()> {
    if history_item_ids.is_empty() {
        return Ok(());
    }
    let stored = item::select_any_tenant_by_ids_in_tx(tx, history_item_ids).await?;
    let mut found = BTreeSet::new();
    for row in &stored {
        if row.conversation_id.is_some() {
            return Err(StorageError::Validation(format!(
                "history item '{}' belongs to a conversation and cannot be reassigned",
                row.id
            )));
        }
        if !is_legacy_tenant(row.tenant_id.as_deref()) {
            return Err(StorageError::Validation(format!(
                "history item '{}' is owned by another tenant",
                row.id
            )));
        }
        found.insert(row.id.clone());
    }
    if let Some(missing) = history_item_ids.iter().find(|id| !found.contains(*id)) {
        return Err(StorageError::InvalidHistoryItem {
            item_id: missing.clone(),
        });
    }
    Ok(())
}

fn is_legacy_tenant(tenant_id: Option<&str>) -> bool {
    matches!(tenant_id, None | Some(DEFAULT_TENANT_ID))
}

fn ensure_legacy_standalone(row: &response::Response) -> StoreResult<()> {
    if row.conversation_id.is_some() {
        return Err(StorageError::Validation(format!(
            "response '{}' belongs to a conversation and cannot be reassigned; reassign its conversation instead",
            row.id
        )));
    }
    if !is_legacy_tenant(row.tenant_id.as_deref()) {
        return Err(StorageError::Validation(format!(
            "response '{}' is owned by another tenant",
            row.id
        )));
    }
    Ok(())
}
