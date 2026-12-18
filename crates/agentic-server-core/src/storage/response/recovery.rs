//! Operator-controlled reassignment of legacy stored responses to a principal tenant.

use std::collections::{BTreeMap, BTreeSet};

use super::super::models::{item, response};
use super::super::pool::{DbPool, DbTransaction};
use super::super::types::{StorageError, StoreResult};
use super::ResponseStore;
use crate::types::tenant::DEFAULT_TENANT_ID;

impl ResponseStore {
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
        reassign_legacy_responses(self.pool()?, tenant_id, response_ids).await
    }
}

/// Reassigns legacy stored responses in `pool`; see [`ResponseStore::reassign_legacy_responses`].
///
/// # Errors
/// As [`ResponseStore::reassign_legacy_responses`].
pub async fn reassign_legacy_responses(
    pool: &DbPool,
    tenant_id: &str,
    response_ids: &[String],
) -> StoreResult<Vec<String>> {
    let requested = validate_reassignment(tenant_id, response_ids)?;
    let mut tx = pool.begin().await?;
    let responses = expand_chain(&mut tx, &requested).await?;
    for id in &requested {
        if !responses.contains_key(id) {
            return Err(StorageError::Validation(format!("response '{id}' was not found")));
        }
    }
    for row in responses.values() {
        ensure_legacy_standalone(row)?;
    }
    let moved_response_ids: Vec<String> = responses.keys().cloned().collect();
    if let Some(active) = response::active_background_in_tx(&mut tx, &moved_response_ids).await? {
        return Err(StorageError::Validation(format!(
            "response '{active}' is an active background response; stop its gateway job first"
        )));
    }
    let history_item_ids = history_item_ids(&responses)?;
    validate_history_items(&mut tx, &history_item_ids).await?;

    let moved =
        response::reassign_legacy_tenant_in_tx(&mut tx, &moved_response_ids, DEFAULT_TENANT_ID, tenant_id).await?;
    if moved != moved_response_ids.len() as u64 {
        return Err(StorageError::Validation(
            "stored responses changed while they were being reassigned".to_owned(),
        ));
    }
    if !history_item_ids.is_empty() {
        let moved_items =
            item::reassign_legacy_tenant_in_tx(&mut tx, &history_item_ids, DEFAULT_TENANT_ID, tenant_id).await?;
        if moved_items != history_item_ids.len() as u64 {
            return Err(StorageError::Validation(
                "stored history items changed while they were being reassigned".to_owned(),
            ));
        }
    }
    tx.commit().await?;
    Ok(moved_response_ids)
}

fn validate_reassignment(tenant_id: &str, response_ids: &[String]) -> StoreResult<BTreeSet<String>> {
    if response_ids.is_empty() {
        return Err(StorageError::Validation(
            "at least one response ID is required".to_owned(),
        ));
    }
    if tenant_id.is_empty() || tenant_id == DEFAULT_TENANT_ID {
        return Err(StorageError::Validation(
            "target tenant must be a non-default tenant derived from a principal".to_owned(),
        ));
    }
    let requested: BTreeSet<String> = response_ids.iter().cloned().collect();
    if requested.contains("") {
        return Err(StorageError::Validation("response ID cannot be empty".to_owned()));
    }
    Ok(requested)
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

fn history_item_ids(responses: &BTreeMap<String, response::Response>) -> StoreResult<Vec<String>> {
    let mut item_ids = BTreeSet::new();
    for row in responses.values() {
        let history = row
            .history_item_ids_vec()
            .map_err(|_| StorageError::InvalidResponseHistory {
                response_id: row.id.clone(),
            })?;
        item_ids.extend(history);
    }
    Ok(item_ids.into_iter().collect())
}

async fn validate_history_items(tx: &mut DbTransaction<'_>, history_item_ids: &[String]) -> StoreResult<()> {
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
            "response '{}' belongs to a conversation and cannot be reassigned",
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
