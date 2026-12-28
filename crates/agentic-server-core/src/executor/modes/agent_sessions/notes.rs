//! Memory notes. A write names the revision it is based on, and the database decides between two writers.

use super::{AgentRecordType, AgentSessionHandler, SessionError, SessionResult};
use crate::types::agent_sessions::history::{HistoryPageRequest, HistoryStoreDeleted};
use crate::types::agent_sessions::memory::{CreateMemoryNote, MemoryNote, UpdateMemoryNote};
use crate::types::agent_sessions::requests::SessionRequestError;
use crate::types::file_search::ListResponse;

fn missing(id: &str) -> SessionError {
    SessionError::NotFound {
        kind: "memory note",
        id: id.to_owned(),
    }
}

impl AgentSessionHandler {
    /// # Errors
    /// Returns an error for invalid fields, a missing store, a path that has a note, or a failed write.
    pub async fn create_note(&self, tenant: &str, store: &str, request: CreateMemoryNote) -> SessionResult<MemoryNote> {
        request.validate()?;
        self.retrieve_store(AgentRecordType::MemoryStore, tenant, store).await?;
        let note = self
            .store
            .create_note(tenant, store, &request.path, &request.content)
            .await?;
        note.ok_or(SessionError::NoteChanged)
    }

    /// Lists notes without their content, from the one after `after` on.
    ///
    /// # Errors
    /// Returns an error for a missing store or a cursor that never was a note of it.
    pub async fn list_notes(
        &self,
        tenant: &str,
        store: &str,
        page: &HistoryPageRequest,
        after: Option<&str>,
    ) -> SessionResult<ListResponse<MemoryNote>> {
        self.retrieve_store(AgentRecordType::MemoryStore, tenant, store).await?;
        if let Some(after) = after
            && !self.store.knows_note(tenant, store, after).await?
        {
            return Err(SessionRequestError::invalid("Invalid note cursor.", Some("after")).into());
        }
        let after = after.unwrap_or_default();
        let mut data = self.store.notes(tenant, store, after, page.limit.probe()).await?;
        let has_more = data.len() > page.limit.get();
        data.truncate(page.limit.get());
        for note in &mut data {
            note.content = None;
        }
        Ok(ListResponse {
            object: "list".into(),
            first_id: data.first().map(|note| note.id.clone()),
            last_id: data.last().map(|note| note.id.clone()),
            data,
            has_more,
        })
    }

    /// # Errors
    /// Returns an error if the store has no such note.
    pub async fn retrieve_note(&self, tenant: &str, store: &str, id: &str) -> SessionResult<MemoryNote> {
        self.store.note(tenant, store, id).await?.ok_or_else(|| missing(id))
    }

    /// # Errors
    /// Returns an error for invalid fields, a missing note, or a note with another revision.
    pub async fn update_note(
        &self,
        tenant: &str,
        store: &str,
        id: &str,
        request: UpdateMemoryNote,
    ) -> SessionResult<MemoryNote> {
        request.validate()?;
        let expected = request.expected_revision;
        match self
            .store
            .update_note(tenant, store, id, expected, &request.content)
            .await?
        {
            Some(note) => Ok(note),
            None => self
                .retrieve_note(tenant, store, id)
                .await
                .and(Err(SessionError::NoteChanged)),
        }
    }

    /// Deletes a note. As with `OpenAI`, repeating the deletion succeeds.
    ///
    /// # Errors
    /// Returns an error for a missing note, or a note with another revision.
    pub async fn delete_note(
        &self,
        tenant: &str,
        store: &str,
        id: String,
        expected_revision: i64,
    ) -> SessionResult<HistoryStoreDeleted> {
        if !self.store.delete_note(tenant, store, &id, expected_revision).await? {
            if self.store.note(tenant, store, &id).await?.is_some() {
                return Err(SessionError::NoteChanged);
            }
            if !self.store.knows_note(tenant, store, &id).await? {
                return Err(missing(&id));
            }
        }
        Ok(HistoryStoreDeleted { id, deleted: true })
    }
}
