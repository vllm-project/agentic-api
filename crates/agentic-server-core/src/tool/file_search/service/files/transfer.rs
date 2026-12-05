//! Bounded Files API upload staging and download streams.

use std::io::Cursor;
use std::pin::Pin;
use std::task::{Context, Poll};

use bytes::Bytes;
use futures::Stream;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt, DuplexStream};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::sync::{CancellationToken, DropGuard};

use super::{
    FileObject, FileSearchError, FileSearchService, UPLOAD_RENEW_INTERVAL, decode_content, lease_deadline, rejected,
};
use crate::storage::file_search::{FilePublicationFailure, StoredFileContent};
use crate::tool::file_search::service::{MAX_FILE_BYTES, size_i64};
use crate::types::file_search::{FILE_PURPOSES, FileExpirationAnchor, FileExpiresAfter, cancelled_upload_error};
use crate::types::io::input::{IMAGE_MEDIA_TYPES, is_image_media_type};

const TRANSFER_CHUNK_SIZE: usize = 64 * 1024;
const MIN_EXPIRATION_SECONDS: u32 = 3_600;
const MAX_EXPIRATION_SECONDS: u32 = 2_592_000;

/// Applies the Files API upload rules in the order the recorded responses check them.
fn validate_upload(filename: &str, content_type: &str, purpose: &str, bytes: usize) -> Result<(), FileSearchError> {
    if filename.is_empty() || filename.len() > 255 || filename.chars().any(char::is_control) {
        return Err(rejected(
            "filename must contain 1 to 255 bytes without control characters",
            None,
        ));
    }
    if !FILE_PURPOSES.contains(&purpose) {
        let accepted = FILE_PURPOSES.map(|purpose| format!("'{purpose}'")).join(", ");
        return Err(rejected(
            format!("'{purpose}' is not one of [{accepted}] - 'purpose'"),
            Some("purpose"),
        ));
    }
    let media_type = content_type
        .split_once(';')
        .map_or(content_type, |(media_type, _)| media_type)
        .trim();
    if purpose == "vision" && !is_image_media_type(media_type) {
        let supported = IMAGE_MEDIA_TYPES
            .map(|accepted| format!("\"{}\"", accepted.strip_prefix("image/").unwrap_or(accepted)))
            .join(", ");
        return Err(rejected(
            format!("Invalid file format {media_type}. Supported formats: {supported}"),
            None,
        ));
    }
    if bytes == 0 {
        return Err(rejected("File is empty.", None));
    }
    if bytes > MAX_FILE_BYTES {
        return Err(rejected("file must contain 1 byte to 512 MiB", None));
    }
    if content_type.is_empty() || content_type.len() > 256 || content_type.chars().any(char::is_control) {
        return Err(rejected(
            "content_type must contain 1 to 256 bytes without control characters",
            None,
        ));
    }
    Ok(())
}

fn expiration_seconds(purpose: &str, expires_after: Option<FileExpiresAfter>) -> Result<Option<u32>, FileSearchError> {
    match expires_after {
        Some(FileExpiresAfter {
            anchor: FileExpirationAnchor::CreatedAt,
            seconds,
        }) if (MIN_EXPIRATION_SECONDS..=MAX_EXPIRATION_SECONDS).contains(&seconds) => Ok(Some(seconds)),
        Some(_) => Err(rejected(
            "expires_after.seconds must be between 3600 and 2592000",
            Some("expires_after"),
        )),
        None => Ok((purpose == "batch").then_some(MAX_EXPIRATION_SECONDS)),
    }
}

struct UploadMetadata {
    filename: String,
    content_type: String,
    purpose: String,
    expiration: Option<u32>,
}

/// A bounded upload. Dropping the handle cancels staging and metadata publication.
pub struct FileUpload {
    writer: DuplexStream,
    metadata: oneshot::Sender<UploadMetadata>,
    task: JoinHandle<Result<FileObject, FileSearchError>>,
    bytes: usize,
    cancel_on_drop: DropGuard,
}

impl FileUpload {
    /// Sends bytes to the blob provider with backpressure.
    ///
    /// # Errors
    /// Returns a size limit or write error.
    pub async fn write(&mut self, bytes: &[u8]) -> Result<(), FileSearchError> {
        self.bytes = self.bytes.saturating_add(bytes.len());
        if self.bytes > MAX_FILE_BYTES {
            return Err(rejected("file must contain 1 byte to 512 MiB", None));
        }
        self.writer
            .write_all(bytes)
            .await
            .map_err(|source| FileSearchError::FileStorage {
                operation: "upload",
                source,
            })
    }

    /// Validates all metadata before allowing the upload to become visible.
    ///
    /// # Errors
    /// Returns validation, storage, or publication errors.
    pub async fn finish(
        mut self,
        filename: &str,
        content_type: &str,
        purpose: &str,
        expires_after: Option<FileExpiresAfter>,
    ) -> Result<FileObject, FileSearchError> {
        let expiration = validate_upload(filename, content_type, purpose, self.bytes)
            .and_then(|()| expiration_seconds(purpose, expires_after));
        let expiration = match expiration {
            Ok(expiration) => expiration,
            Err(error) => {
                self.abort().await;
                return Err(error);
            }
        };
        if let Err(source) = self.writer.shutdown().await {
            self.abort().await;
            return Err(FileSearchError::FileStorage {
                operation: "upload finish",
                source,
            });
        }
        let _ = self.metadata.send(UploadMetadata {
            filename: filename.into(),
            content_type: content_type.into(),
            purpose: purpose.into(),
            expiration,
        });
        self.task.await?
    }

    /// Cancels a rejected upload and waits for its staging permit to be released.
    pub async fn abort(self) {
        drop(self.cancel_on_drop);
        drop(self.writer);
        drop(self.metadata);
        let _ = self.task.await;
    }
}

/// An opened blob reader with a bounded buffer and a verified byte count.
#[derive(Debug)]
pub struct FileDownload {
    pub bytes: u64,
    receiver: mpsc::Receiver<Result<Bytes, FileSearchError>>,
}

impl Stream for FileDownload {
    type Item = Result<Bytes, FileSearchError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.receiver.poll_recv(cx)
    }
}

async fn forward_download(
    mut reader: Box<dyn AsyncRead + Send + Unpin>,
    bytes: u64,
    sender: &mpsc::Sender<Result<Bytes, FileSearchError>>,
) -> Result<(), FileSearchError> {
    let mut remaining = bytes;
    while !sender.is_closed() {
        let mut buffer = vec![0; TRANSFER_CHUNK_SIZE];
        let len = reader
            .read(&mut buffer)
            .await
            .map_err(|source| FileSearchError::FileStorage {
                operation: "download",
                source,
            })?;
        if len as u64 > remaining || (len == 0 && remaining != 0) {
            return Err(FileSearchError::Unavailable("Blob size changed while reading".into()));
        }
        if len == 0 {
            break;
        }
        remaining -= len as u64;
        if remaining == 0 {
            let mut extra = [0];
            reader.read_exact(&mut extra).await.map_or_else(
                |error| {
                    if error.kind() == std::io::ErrorKind::UnexpectedEof {
                        Ok(())
                    } else {
                        Err(FileSearchError::FileStorage {
                            operation: "download",
                            source: error,
                        })
                    }
                },
                |_| Err(FileSearchError::Unavailable("Blob size changed while reading".into())),
            )?;
        }
        buffer.truncate(len);
        if sender.send(Ok(Bytes::from(buffer))).await.is_err() || remaining == 0 {
            break;
        }
    }
    Ok(())
}

impl FileSearchService {
    /// Stores uploaded bytes locally and publishes their SQL metadata afterwards.
    ///
    /// # Errors
    /// Returns validation, resource-limit, or storage errors.
    pub async fn upload_file(
        &self,
        filename: &str,
        content_type: &str,
        purpose: &str,
        bytes: Vec<u8>,
    ) -> Result<FileObject, FileSearchError> {
        let mut upload = self.begin_file_upload()?;
        if let Err(error) = upload.write(&bytes).await {
            upload.abort().await;
            return Err(error);
        }
        upload.finish(filename, content_type, purpose, None).await
    }

    /// Begins bounded staging before multipart metadata is available.
    ///
    /// # Errors
    /// Returns a capacity error when another transfer owns every permit.
    pub fn begin_file_upload(&self) -> Result<FileUpload, FileSearchError> {
        let permit = self.permit()?;
        let (writer, mut reader) = tokio::io::duplex(TRANSFER_CHUNK_SIZE);
        let (metadata, receive) = oneshot::channel::<UploadMetadata>();
        let storage = self.storage.clone();
        let files = self.files.clone();
        let cancelled = CancellationToken::new();
        let cancel_on_drop = cancelled.clone().drop_guard();
        // The caller joins this operation normally. On caller cancellation it
        // retains its permit and finishes rollback/cleanup without abandoning I/O.
        let task = tokio::spawn(async move {
            let _permit = permit;
            let id = format!("file-{}", uuid::Uuid::now_v7());
            let owner_token = uuid::Uuid::now_v7().to_string();
            storage.stage_blob_cleanup(&id, &owner_token, lease_deadline()).await?;
            // Keep the lease live while a pluggable blob provider publishes.
            // If another instance claims an expired lease, SQL publication is
            // fenced by this token and cannot expose missing content.
            let published = {
                let mut publish = Box::pin(files.publish_stream(&id, &mut reader, &cancelled));
                let mut renewal =
                    tokio::time::interval_at(Instant::now() + UPLOAD_RENEW_INTERVAL, UPLOAD_RENEW_INTERVAL);
                let mut renewal_failure = None;
                let result = loop {
                    tokio::select! {
                        biased;
                        _ = renewal.tick(), if renewal_failure.is_none() => {
                            let failure = match storage.refresh_blob_cleanup(&id, &owner_token, lease_deadline()).await {
                                Ok(true) => None,
                                Ok(false) => Some(FileSearchError::Unavailable("Upload ownership expired; retry the upload".into())),
                                Err(error) => Some(error),
                            };
                            if let Some(error) = failure {
                                cancelled.cancel();
                                renewal_failure = Some(error);
                            }
                        }
                        result = &mut publish => break result,
                    }
                };
                // Cancellation is only a signal. Wait until the provider has
                // drained its in-flight filesystem/network work before remove.
                renewal_failure.map_or(result, Err)
            };
            let uploaded = match published {
                Ok(bytes) => tokio::select! {
                    biased;
                    () = cancelled.cancelled() => Err(cancelled_upload_error()),
                    result = receive => result.map(|metadata| (bytes, metadata)).map_err(|_| cancelled_upload_error()),
                },
                Err(error) => Err(error),
            };
            let (bytes, metadata) = match uploaded {
                Ok(pair) => pair,
                Err(error) => {
                    files.remove(&id).await?;
                    storage.complete_blob_cleanup(&id, &owner_token).await?;
                    return Err(error);
                }
            };
            let created_at = chrono::Utc::now().timestamp();
            let file = FileObject {
                id,
                object: "file".into(),
                bytes: size_i64(bytes)?,
                created_at,
                filename: metadata.filename,
                purpose: metadata.purpose,
                status: "processed".into(),
                expires_at: metadata.expiration.map(|seconds| created_at + i64::from(seconds)),
            };
            match storage
                .upload_file_metadata(&file, &metadata.content_type, &owner_token, &cancelled)
                .await
            {
                Ok(()) => Ok(file),
                Err(FilePublicationFailure::SafeToRemove(error)) => {
                    files.remove(&file.id).await?;
                    storage.complete_blob_cleanup(&file.id, &owner_token).await?;
                    Err(error)
                }
                Err(FilePublicationFailure::Indeterminate(error)) => Err(error),
            }
        });
        Ok(FileUpload {
            writer,
            metadata,
            task,
            bytes: 0,
            cancel_on_drop,
        })
    }

    /// Opens a public download with bounded backpressure.
    ///
    /// # Errors
    /// Returns not-found, disallowed-purpose, resource-limit, or storage errors.
    pub async fn download_file(&self, id: &str) -> Result<FileDownload, FileSearchError> {
        let permit = self.permit()?;
        let file = self.file_for_download(id).await?;
        let bytes = u64::try_from(file.object.bytes).map_err(|_| FileSearchError::ProviderProtocol)?;
        let (sender, receiver) = mpsc::channel(2);
        let (ready, opened) = oneshot::channel();
        let files = self.files.clone();
        let id = id.to_owned();
        tokio::spawn(async move {
            let _permit = permit;
            let reader = match file.content {
                StoredFileContent::Blob => files.open_read(&id, file.object.bytes, MAX_FILE_BYTES).await,
                StoredFileContent::LegacyInlineBase64(legacy) => {
                    tokio::task::spawn_blocking(move || decode_content(&legacy))
                        .await
                        .map_err(FileSearchError::from)
                        .and_then(std::convert::identity)
                        .and_then(|decoded| {
                            if decoded.len() as u64 == bytes {
                                Ok(Box::new(Cursor::new(decoded)) as Box<dyn AsyncRead + Send + Unpin>)
                            } else {
                                Err(FileSearchError::Unavailable("Legacy blob size mismatch".into()))
                            }
                        })
                }
            };
            match reader {
                Ok(reader) => {
                    if ready.send(Ok(())).is_ok()
                        && let Err(error) = forward_download(reader, bytes, &sender).await
                    {
                        let _ = sender.send(Err(error)).await;
                    }
                }
                Err(error) => {
                    let _ = ready.send(Err(error));
                }
            }
        });
        opened
            .await
            .map_err(|_| FileSearchError::Unavailable("Download reader stopped".into()))??;
        Ok(FileDownload { bytes, receiver })
    }
}
