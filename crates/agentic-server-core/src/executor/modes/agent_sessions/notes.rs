//! Memory notes. A write names the revision it is based on, and the database decides between two writers.

use std::borrow::Cow;
use std::sync::Arc;

use futures::future::BoxFuture;

use super::{AgentRecordType, AgentSessionHandler, SessionError, SessionResult};
use crate::storage::StoreResult;
use crate::tool::memory::{MemoryHandler, MemoryProvider};
use crate::tool::{ToolError, ToolRegistry};
use crate::types::agent_sessions::history::{HistoryPageRequest, HistoryStoreDeleted};
use crate::types::agent_sessions::memory::tool::{MemoryAccess, MemoryAnswer, MemoryCall, NoteWrite};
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
        MemoryNote::validate_revision(expected_revision)?;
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

impl AgentSessionHandler {
    /// Bind model-facing memory calls to the notes the API serves.
    pub(crate) fn bind_memory(&self, registry: &mut ToolRegistry, access: &Arc<MemoryAccess>) -> Result<(), ToolError> {
        registry.attach_memory(MemoryHandler::new(Arc::new(self.clone())), access)
    }

    /// Visit every note of the store and keep what `pick` returns, one page of notes at a time.
    async fn pick_notes<T>(
        &self,
        access: &MemoryAccess,
        pick: impl Fn(&MemoryNote) -> Option<T>,
    ) -> StoreResult<Vec<T>> {
        let (mut picked, mut after) = (Vec::new(), String::new());
        loop {
            let notes = self.store.notes(&access.tenant, &access.store, &after, 100).await?;
            picked.extend(notes.iter().filter_map(&pick));
            let Some(last) = notes.into_iter().next_back() else {
                return Ok(picked);
            };
            after = last.id;
        }
    }

    /// Write the whole note. The revision that was read decides whether another writer came first; then read again.
    async fn write_note(
        &self,
        access: &MemoryAccess,
        write: NoteWrite,
        append: bool,
    ) -> StoreResult<Option<MemoryAnswer>> {
        let (tenant, store) = (access.tenant.as_str(), access.store.as_str());
        let id = MemoryNote::id_at(store, &write.path);
        for _ in 0..8 {
            let before = self.store.note(tenant, store, &id).await?;
            let text = match before.as_ref().filter(|_| append) {
                Some(note) => Cow::Owned(format!("{}{}", note.content.as_deref().unwrap_or_default(), write.text)),
                None => Cow::Borrowed(write.text.as_str()),
            };
            let written = match &before {
                Some(note) => self.store.update_note(tenant, store, &id, note.revision, &text).await?,
                None => self.store.create_note(tenant, store, &write.path, &text).await?,
            };
            if let Some(after) = written {
                return Ok(Some(write.answer(before.as_ref(), &after)));
            }
        }
        Ok(None)
    }
}

impl MemoryProvider for AgentSessionHandler {
    fn call_memory(
        &self,
        access: Arc<MemoryAccess>,
        call: MemoryCall,
    ) -> BoxFuture<'_, Result<MemoryAnswer, ToolError>> {
        Box::pin(async move {
            let unavailable = |_| ToolError::Execution("Memory is unavailable.".into());
            let append = matches!(call, MemoryCall::Append(_));
            match call {
                MemoryCall::Search(search) => {
                    let found = self.pick_notes(&access, |note| search.matches(note)).await;
                    Ok(search.answer(found.map_err(unavailable)?))
                }
                MemoryCall::List(list) => {
                    let files = self.pick_notes(&access, |note| list.size(note)).await;
                    Ok(list.answer(files.map_err(unavailable)?))
                }
                MemoryCall::Read(read) => {
                    let id = MemoryNote::id_at(&access.store, &read.path);
                    let note = self.store.note(&access.tenant, &access.store, &id).await;
                    let note = note.map_err(unavailable)?;
                    let note = note.ok_or_else(|| ToolError::Execution("Note file not found".into()))?;
                    read.answer(&note).map_err(ToolError::Execution)
                }
                MemoryCall::Write(write) | MemoryCall::Append(write) => {
                    MemoryNote::validate_path(&write.path).map_err(|error| ToolError::Execution(error.message))?;
                    let written = self.write_note(&access, write, append).await.map_err(unavailable)?;
                    written.ok_or_else(|| ToolError::Execution("Memory revision changed.".into()))
                }
            }
        })
    }
}
