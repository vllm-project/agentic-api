//! API operations for vector-store metadata and attachment lifecycle.

use std::{
    collections::BTreeMap,
    sync::{Arc, atomic::AtomicBool},
};

use super::{CancelIngestionOnDrop, FileSearchService, ingest};
use crate::types::file_search::{
    AttachmentStatus, FileSearchError, ParsedFileContent, UpdateVectorStoreFileRequest, UpdateVectorStoreRequest,
    VectorStoreExpiresAfter, VectorStoreFileContentPage, VectorStoreFileObject, VectorStoreObject, invalid,
    validate_attributes,
};

pub(super) fn validate_store_fields(
    name: Option<&str>,
    metadata: Option<&BTreeMap<String, String>>,
    expiration: Option<&VectorStoreExpiresAfter>,
) -> Result<(), FileSearchError> {
    if name.is_some_and(|name| name.len() > 256) {
        return invalid("vector store name must not exceed 256 bytes");
    }
    if metadata.is_some_and(|metadata| {
        metadata.len() > 16
            || metadata
                .iter()
                .any(|(key, value)| key.is_empty() || key.len() > 64 || value.len() > 512)
    }) {
        return invalid("metadata accepts at most 16 entries, with 1 to 64 byte keys and values up to 512 bytes");
    }
    if let Some(expiration) = expiration {
        expiration.validate()?;
    }
    Ok(())
}

impl FileSearchService {
    /// Updates provided vector-store fields.
    ///
    /// # Errors
    /// Returns validation, not-found, or storage errors.
    pub async fn update_vector_store(
        &self,
        id: &str,
        request: UpdateVectorStoreRequest,
    ) -> Result<VectorStoreObject, FileSearchError> {
        validate_store_fields(
            request.name.0.as_ref().and_then(Option::as_deref),
            request.metadata.0.as_ref().and_then(Option::as_ref),
            request.expires_after.0.as_ref().and_then(Option::as_ref),
        )?;
        self.storage.update_store(id, request).await?;
        self.storage.store_object(id).await
    }

    /// Replaces attachment attributes in its metadata and search data.
    ///
    /// # Errors
    /// Returns validation, not-found, or storage errors.
    pub async fn update_vector_store_file(
        &self,
        store_id: &str,
        file_id: &str,
        request: UpdateVectorStoreFileRequest,
    ) -> Result<VectorStoreFileObject, FileSearchError> {
        let _permit = self.permit()?;
        validate_attributes(&request.attributes)?;
        self.storage
            .update_attachment(store_id, file_id, request.attributes)
            .await
    }

    /// Returns bounded parsed original text without overlapping search chunks.
    ///
    /// # Errors
    /// Returns not-found, parser, resource-limit, or storage errors.
    pub async fn vector_store_file_content(
        &self,
        store_id: &str,
        file_id: &str,
    ) -> Result<VectorStoreFileContentPage, FileSearchError> {
        let permit = self.permit()?;
        let text = if let Some(text) = self.storage.parsed_content(store_id, file_id).await? {
            text
        } else {
            let uploaded = self.storage.file(file_id).await?;
            let file = uploaded.object;
            let bytes = self
                .read_content(file_id, file.bytes, uploaded.content, permit.clone())
                .await?;
            let cancelled = Arc::new(AtomicBool::new(false));
            let _cancel_on_drop = CancelIngestionOnDrop(cancelled.clone());
            tokio::task::spawn_blocking(move || {
                let _permit = permit;
                ingest::extract_text(bytes, &file.filename, &uploaded.content_type, &cancelled)
            })
            .await??
        };
        if self.get_vector_store_file(store_id, file_id).await?.status != AttachmentStatus::Completed {
            return Err(FileSearchError::NotFound(
                "Completed vector store file not found".into(),
            ));
        }
        Ok(VectorStoreFileContentPage {
            object: "vector_store.file_content.page".into(),
            data: vec![ParsedFileContent::Text { text }],
            has_more: false,
            next_page: None,
        })
    }

    /// Removes search data from at most `limit` expired stores, preserving uploads and store metadata.
    ///
    /// # Errors
    /// Returns a validation error for limits outside 1–1000 or a storage error.
    pub async fn cleanup_expired_vector_stores(&self, limit: usize) -> Result<usize, FileSearchError> {
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        if !(1..=1000).contains(&limit) {
            return invalid("cleanup limit must be between 1 and 1000");
        }
        let mut expired = 0;
        for id in self.storage.due_store_ids(limit).await? {
            if self.storage.expire_store(&id).await? {
                expired += 1;
            }
        }
        Ok(expired)
    }
}
