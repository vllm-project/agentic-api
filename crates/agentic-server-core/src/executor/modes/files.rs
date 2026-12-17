//! Files API operations and resolution of `file_id` references for request execution.
//!
//! This is the access seam between request execution and the gateway file store, next to
//! [`ConversationHandler`](super::ConversationHandler) and [`ResponseHandler`](super::ResponseHandler).
//! It owns the executor's one file service. One [`FileHandler::resolve`] returns the lookup used by
//! the model-facing lowering of the input it was given. Stored history, checkpoints, session
//! parents and agent tree snapshots keep the client's reference.

use std::collections::{HashMap, HashSet};

use crate::executor::error::{ExecutorError, ExecutorResult};
use crate::tool::file_search::FileSearchService;
use crate::types::file_search::{DeleteObject, FileObject, FileSearchError, ListParams, ListResponse};
use crate::types::io::input::{FileReference, ResolvedFiles, model_file_references};
use crate::types::request_response::RequestPayload;

/// Owns Files API operations and reads content behind `file_id` references.
#[derive(Debug, Clone, Default)]
pub struct FileHandler {
    service: Option<FileSearchService>,
}

impl FileHandler {
    #[must_use]
    pub fn new(service: FileSearchService) -> Self {
        Self { service: Some(service) }
    }

    /// The executor's one file service.
    ///
    /// # Errors
    /// Returns unavailable when file storage is not configured.
    pub fn service(&self) -> ExecutorResult<&FileSearchService> {
        self.service
            .as_ref()
            .ok_or_else(|| FileSearchError::Unavailable("File search requires configured persistence".into()).into())
    }

    /// Uploads a file through the configured file service.
    ///
    /// # Errors
    /// Returns the service's upload validation, resource-limit, or storage error.
    pub async fn upload(
        &self,
        filename: &str,
        content_type: &str,
        purpose: &str,
        bytes: Vec<u8>,
    ) -> ExecutorResult<FileObject> {
        Ok(self
            .service()?
            .upload_file(filename, content_type, purpose, bytes)
            .await?)
    }

    /// Lists files using the Files API pagination rules.
    ///
    /// # Errors
    /// Returns pagination, cursor, or storage errors.
    pub async fn list(&self, params: &ListParams) -> ExecutorResult<ListResponse<FileObject>> {
        Ok(self.service()?.list_files(params).await?)
    }

    /// Retrieves a file's public metadata.
    ///
    /// # Errors
    /// Returns not-found or storage errors.
    pub async fn retrieve(&self, id: &str) -> ExecutorResult<FileObject> {
        Ok(self.service()?.get_file(id).await?)
    }

    /// Downloads a file whose purpose allows Files API content retrieval.
    ///
    /// # Errors
    /// Returns not-found, disallowed-purpose, resource-limit, or storage errors.
    pub async fn content(&self, id: &str) -> ExecutorResult<Vec<u8>> {
        let service = self.service()?;
        let file = service.get_file(id).await?;
        if file.purpose != "vision" {
            return Err(FileSearchError::FileRejected {
                message: format!("Not allowed to download files of purpose: {}", file.purpose),
                param: None,
            }
            .into());
        }
        Ok(service.file_content(id).await?)
    }

    /// Deletes a file and its indexed attachments.
    ///
    /// # Errors
    /// Returns not-found or storage errors.
    pub async fn delete(&self, id: &str) -> ExecutorResult<DeleteObject> {
        Ok(self.service()?.delete_file(id).await?)
    }

    /// Read every file the request's model-facing input references once and return the content keyed by `file_id`.
    ///
    /// The lookup holds exactly the references the model-facing request will read: screenshots kept as files that the
    /// model is no longer sent are not read. A missing file is reported with
    /// `OpenAI`'s `Files [<id>...] were not found` envelope. Each file kind is checked once, where its reference is
    /// lowered, and the resolved body is size-checked after serialization.
    ///
    /// # Errors
    /// Returns one not-found error listing every missing id or a file store error. The
    /// lookup is never stored.
    pub(crate) async fn resolve_model_input(&self, request: &RequestPayload) -> ExecutorResult<ResolvedFiles> {
        self.resolve_references(model_file_references(
            &request.input,
            request.declares_server_computer(),
        ))
        .await
    }

    async fn resolve_references(&self, references: Vec<FileReference>) -> ExecutorResult<ResolvedFiles> {
        if references.is_empty() {
            return Ok(HashMap::new());
        }
        let Some(service) = self.service.as_ref() else {
            return Err(no_store_error(&references[0]));
        };

        let mut files = ResolvedFiles::new();
        let mut missing: Vec<String> = Vec::new();
        let mut read: HashSet<&str> = HashSet::new();
        for reference in &references {
            if !read.insert(reference.file_id.as_str()) {
                continue;
            }
            match read_file(service, &reference.file_id).await {
                Ok(file) => {
                    files.insert(reference.file_id.clone(), file);
                }
                Err(FileSearchError::FileNotFound { .. }) => {
                    missing.push(reference.file_id.clone());
                }
                Err(error) => return Err(error.into()),
            }
        }
        if !missing.is_empty() {
            return Err(ExecutorError::FileReferencesNotFound { ids: missing });
        }
        Ok(files)
    }
}

async fn read_file(service: &FileSearchService, file_id: &str) -> Result<(FileObject, Vec<u8>), FileSearchError> {
    let object = service.get_file(file_id).await?;
    let bytes = service.file_content(file_id).await?;
    Ok((object, bytes))
}

fn no_store_error(reference: &FileReference) -> ExecutorError {
    ExecutorError::InvalidRequest(format!(
        "{}: {} with file_id requires the gateway file store; configure file storage or send the content inline",
        reference.location, reference.part
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::io::ResponsesInput;

    fn model_request(input: ResponsesInput) -> RequestPayload {
        RequestPayload {
            input,
            ..RequestPayload::default()
        }
    }
    use crate::storage::create_pool_with_schema;
    use crate::types::file_search::FileSearchConfig;
    use serde_json::json;
    use std::sync::Arc;

    async fn file_search() -> (FileSearchService, tempfile::TempDir) {
        let pool = create_pool_with_schema(Some("sqlite::memory:")).await.unwrap();
        let files = tempfile::tempdir().unwrap();
        let config = FileSearchConfig {
            files_storage_dir: Some(files.path().to_owned()),
            ..FileSearchConfig::default()
        };
        let service =
            FileSearchService::new(pool, Arc::new(reqwest::Client::new()), config).expect("file search service");
        (service, files)
    }

    fn input(value: serde_json::Value) -> ResponsesInput {
        serde_json::from_value(value).expect("input items")
    }

    fn message(error: ExecutorError) -> String {
        match error {
            ExecutorError::InvalidRequest(message) => message,
            other => panic!("expected an invalid request, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn resolves_message_and_tool_output_references_once() {
        let (service, _files) = file_search().await;
        let text = service
            .upload_file("notes.txt", "text/plain", "assistants", b"hello".to_vec())
            .await
            .unwrap();
        let image = service
            .upload_file("plot.png", "image/png", "vision", b"png bytes".to_vec())
            .await
            .unwrap();
        let input = input(json!([
            {"role": "user", "content": [
                {"type": "input_image", "file_id": &image.id, "detail": "high"},
                {"type": "input_file", "file_id": &text.id}
            ]},
            {"type": "function_call_output", "call_id": "call_1", "output": [
                {"type": "input_file", "file_id": &text.id},
                {"type": "input_image", "file_id": &image.id}
            ]}
        ]));

        let files = FileHandler::new(service)
            .resolve_model_input(&model_request(input))
            .await
            .unwrap();
        assert_eq!(files.len(), 2, "a repeated reference is read once");
        let (object, bytes) = files.get(&text.id).expect("text content");
        assert_eq!(object.filename, "notes.txt");
        assert_eq!(bytes, b"hello");
        assert_eq!(
            files.get(&image.id).map(|(object, _)| object.filename.as_str()),
            Some("plot.png")
        );
    }

    #[tokio::test]
    async fn every_screenshot_of_a_client_function_named_computer_is_read() {
        // Without a gateway-run computer, a function named `computer` is the client's own and all four of its files
        // are read; with one, its oldest screenshot is outdated and is not.
        let (service, _files) = file_search().await;
        let mut input = Vec::new();
        for index in 0..4 {
            let file = service
                .upload_file("screen.png", "image/png", "vision", b"png".to_vec())
                .await
                .unwrap();
            input.push(
                json!({"type": "function_call", "call_id": format!("call_{index}"), "name": "computer",
                "arguments": "{}"}),
            );
            input.push(
                json!({"type": "function_call_output", "call_id": format!("call_{index}"),
                "output": [{"type": "input_image", "file_id": file.id}]}),
            );
        }
        for (tools, read) in [
            (json!([]), 4),
            (json!([{"type": "computer", "execution": "server"}]), 3),
        ] {
            let request: RequestPayload =
                serde_json::from_value(json!({"model": "test-model", "input": input, "tools": tools})).unwrap();
            let files = FileHandler::new(service.clone())
                .resolve_model_input(&request)
                .await
                .unwrap();
            assert_eq!(files.len(), read, "{tools}");
        }
    }

    #[tokio::test]
    async fn missing_references_use_openai_envelope_and_list_every_id() {
        let (service, _files) = file_search().await;
        let first = format!("file-{}", uuid::Uuid::now_v7());
        let second = format!("file-{}", uuid::Uuid::now_v7());
        let input = input(json!([
            {"role": "user", "content": [
                {"type": "input_text", "text": "a"},
                {"type": "input_file", "file_id": first},
                {"type": "input_file", "file_id": second}
            ]}
        ]));
        let error = FileHandler::new(service)
            .resolve_model_input(&model_request(input))
            .await
            .unwrap_err();
        assert_eq!(error.http_status(), http::StatusCode::NOT_FOUND);
        assert_eq!(error.error_type(), "invalid_request_error");
        assert_eq!(error.error_code(), "invalid_request_error");
        assert_eq!(error.error_param(), None);
        assert_eq!(error.to_string(), format!("Files [{first}, {second}] were not found"));
    }

    #[tokio::test]
    async fn references_resolve_without_checking_their_kind() {
        let (service, _files) = file_search().await;
        let text = service
            .upload_file("notes.txt", "text/plain", "assistants", b"hello".to_vec())
            .await
            .unwrap();
        let image = service
            .upload_file("colors.png", "image/png", "vision", b"png".to_vec())
            .await
            .unwrap();

        // The part kind is checked once, where each reference is lowered, not here.
        for (part, file_id) in [("input_image", &text.id), ("input_file", &image.id)] {
            let input = input(json!([{"role": "user", "content": [{"type": part, "file_id": file_id}]}]));
            let files = FileHandler::new(service.clone())
                .resolve_model_input(&model_request(input))
                .await
                .unwrap();
            assert_eq!(files.len(), 1);
        }
    }

    #[tokio::test]
    async fn references_require_a_configured_file_store() {
        for (kind, part) in [("input_image", "input_image"), ("input_file", "input_file")] {
            let input = input(json!([{"role": "user", "content": [{"type": kind, "file_id": "file-1"}]}]));
            let error = FileHandler::default()
                .resolve_model_input(&model_request(input))
                .await
                .unwrap_err();
            assert_eq!(error.http_status(), http::StatusCode::BAD_REQUEST);
            assert_eq!(
                message(error),
                format!(
                    "input[0].content[0]: {part} with file_id requires the gateway file store; configure file \
                     storage or send the content inline"
                )
            );
        }
        assert!(
            FileHandler::default()
                .resolve_model_input(&RequestPayload::default())
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn restored_compaction_windows_are_resolved() {
        use crate::types::io::CompactionItem;
        let (service, _files) = file_search().await;
        let text = service
            .upload_file("notes.txt", "text/plain", "assistants", b"hello".to_vec())
            .await
            .unwrap();
        let retained: Vec<crate::types::io::InputItem> = serde_json::from_value(json!([
            {"role": "user", "content": [{"type": "input_file", "file_id": &text.id}]}
        ]))
        .unwrap();
        let compaction = CompactionItem::carrying(None, "summary".into(), retained).unwrap();
        let input = ResponsesInput::from(vec![crate::types::io::InputItem::Compaction(compaction)]);

        let files = FileHandler::new(service)
            .resolve_model_input(&model_request(input))
            .await
            .unwrap();
        assert!(files.contains_key(&text.id));
    }
}
