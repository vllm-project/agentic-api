//! Files and vector store routes backed by the core retrieval service.

use agentic_core::executor::ExecutorError;
use agentic_core::proxy::ProxyAuth;
use agentic_core::tool::file_search::{FileSearchService, FileUpload, MAX_FILE_BYTES};
use agentic_core::types::file_search::{
    AttachFileRequest, CreateVectorStoreRequest, FileExpirationAnchor, FileExpiresAfter, FileSearchError, ListParams,
    SearchRequest, UpdateVectorStoreFileRequest, UpdateVectorStoreRequest,
};
#[path = "multipart_limits.rs"]
mod multipart_limits;
use axum::extract::multipart::{Field, MultipartError};
use axum::extract::rejection::QueryRejection;
use axum::extract::{DefaultBodyLimit, Path, Query, Request, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use http::{StatusCode, header};
use multipart_limits::{BoundedMultipart, MultipartLimit};
use serde::Serialize;

use crate::app::AppState;
use crate::handler::common::{body_too_large, executor_error_response, read_json};

pub(crate) fn router(max_request_body_size: usize) -> Router<AppState> {
    Router::new()
        .route("/v1/files", post(upload_file).get(list_files))
        .route("/v1/files/{file_id}", get(get_file).delete(delete_file))
        .route("/v1/files/{file_id}/content", get(file_content))
        .route("/v1/vector_stores", post(create_vector_store).get(list_vector_stores))
        .route(
            "/v1/vector_stores/{store_id}",
            get(get_vector_store)
                .post(update_vector_store)
                .delete(delete_vector_store),
        )
        .route(
            "/v1/vector_stores/{store_id}/files",
            post(attach_file).get(list_vector_store_files),
        )
        .route(
            "/v1/vector_stores/{store_id}/files/{file_id}",
            get(get_vector_store_file)
                .post(update_vector_store_file)
                .delete(detach_file),
        )
        .route(
            "/v1/vector_stores/{store_id}/files/{file_id}/content",
            get(vector_store_file_content),
        )
        .route("/v1/vector_stores/{store_id}/search", post(search))
        .layer(DefaultBodyLimit::max(max_request_body_size))
}

fn service(state: &AppState) -> Result<&FileSearchService, Box<Response>> {
    state
        .exec_ctx
        .file_handler
        .service()
        .map_err(|error| Box::new(executor_error_response(error)))
}

fn error(error: FileSearchError) -> Response {
    executor_error_response(error.into())
}

fn invalid(message: impl Into<String>) -> Response {
    error(FileSearchError::InvalidRequest(message.into()))
}

/// A Files API upload rejection, in the recorded envelope: `invalid_request_error`, `code: null`.
fn rejected(message: impl Into<String>) -> Response {
    error(FileSearchError::FileRejected {
        message: message.into(),
        param: None,
    })
}

fn required(field: &str) -> Response {
    rejected(format!("'{field}' is a required property"))
}

fn result<T: Serialize>(value: Result<T, impl Into<ExecutorError>>) -> Response {
    match value {
        Ok(value) => Json(value).into_response(),
        Err(failure) => executor_error_response(failure.into()),
    }
}

fn query(params: Result<Query<ListParams>, QueryRejection>) -> Result<ListParams, Box<Response>> {
    params
        .map(|Query(value)| value)
        .map_err(|rejection| Box::new(invalid(rejection.body_text())))
}

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = "/v1/files",
    request_body(content = crate::openapi::FileUploadRequest, content_type = "multipart/form-data"),
    responses((status = 200, description = "Success", body = agentic_core::types::file_search::FileObject), (status = 400, description = "Invalid request", body = crate::openapi::ApiErrorResponse), (status = 404, description = "Object not found", body = crate::openapi::ApiErrorResponse)),
    security(("bearer_auth" = [])), tag = "file_search",
))]
pub(crate) async fn upload_file(
    State(state): State<AppState>,
    multipart: Result<BoundedMultipart, Response>,
) -> Response {
    let mut multipart = match multipart {
        Ok(BoundedMultipart(multipart)) => multipart,
        Err(rejection) => return rejection,
    };
    let mut purpose = None;
    let mut anchor = None;
    let mut seconds = None;
    let mut uploaded = None;
    loop {
        let mut field = match multipart.next_field().await {
            Ok(Some(field)) => field,
            Ok(None) => break,
            Err(failure) => return discard_upload(uploaded, multipart_error(&failure)).await,
        };
        match field.name() {
            Some("file") if uploaded.is_none() => match read_file_part(&state, &mut field).await {
                Ok(part) => uploaded = Some(part),
                Err(rejection) => return *rejection,
            },
            name => {
                let slot = match name {
                    Some("purpose") => &mut purpose,
                    Some("expires_after[anchor]") => &mut anchor,
                    Some("expires_after[seconds]") => &mut seconds,
                    _ => {
                        return discard_upload(
                            uploaded,
                            rejected("Expected one file, one purpose, and optional expires_after fields"),
                        )
                        .await;
                    }
                };
                if slot.is_some() {
                    return discard_upload(uploaded, rejected("Duplicate multipart field")).await;
                }
                *slot = match multipart_scalar(&mut field).await {
                    Ok(value) => Some(value),
                    Err(rejection) => return discard_upload(uploaded, *rejection).await,
                };
            }
        }
    }
    let Some(purpose) = purpose else {
        return discard_upload(uploaded, required("purpose")).await;
    };
    let Some((upload, filename, content_type)) = uploaded else {
        return required("file");
    };
    let expires_after = match (anchor.as_deref(), seconds) {
        (None, None) => None,
        (Some("created_at"), Some(seconds)) => {
            let Ok(seconds) = seconds.parse() else {
                upload.abort().await;
                return rejected("expires_after.seconds must be an integer");
            };
            Some(FileExpiresAfter {
                anchor: FileExpirationAnchor::CreatedAt,
                seconds,
            })
        }
        _ => {
            upload.abort().await;
            return rejected("expires_after requires anchor=created_at and seconds");
        }
    };
    result(upload.finish(&filename, &content_type, &purpose, expires_after).await)
}

async fn read_file_part(
    state: &AppState,
    field: &mut Field<'_>,
) -> Result<(FileUpload, String, String), Box<Response>> {
    let filename = field
        .file_name()
        .map(str::to_owned)
        .ok_or_else(|| Box::new(rejected("File field requires a filename")))?;
    let content_type = field.content_type().unwrap_or("application/octet-stream").to_owned();
    let mut upload = service(state)?
        .begin_file_upload()
        .map_err(|failure| Box::new(error(failure)))?;
    let mut size = 0usize;
    loop {
        let chunk = match field.chunk().await {
            Ok(Some(chunk)) => chunk,
            Ok(None) => return Ok((upload, filename, content_type)),
            Err(failure) => {
                upload.abort().await;
                return Err(Box::new(multipart_error(&failure)));
            }
        };
        size = size.saturating_add(chunk.len());
        if size > MAX_FILE_BYTES {
            upload.abort().await;
            return Err(Box::new(executor_error_response(ExecutorError::PayloadTooLarge(
                "File exceeds 512 MiB".into(),
            ))));
        }
        if let Err(failure) = upload.write(&chunk).await {
            upload.abort().await;
            return Err(Box::new(error(failure)));
        }
    }
}

async fn discard_upload(uploaded: Option<(FileUpload, String, String)>, response: Response) -> Response {
    if let Some((upload, _, _)) = uploaded {
        upload.abort().await;
    }
    response
}

async fn multipart_scalar(field: &mut Field<'_>) -> Result<String, Box<Response>> {
    let mut value = Vec::new();
    while let Some(chunk) = field
        .chunk()
        .await
        .map_err(|failure| Box::new(multipart_error(&failure)))?
    {
        if value.len().saturating_add(chunk.len()) > 32 {
            return Err(Box::new(rejected("Multipart scalar exceeds 32 bytes")));
        }
        value.extend_from_slice(&chunk);
    }
    String::from_utf8(value).map_err(|_| Box::new(rejected("Multipart scalar must be UTF-8")))
}

fn multipart_error(failure: &MultipartError) -> Response {
    match multipart_limits::limit_failure(failure) {
        Some(MultipartLimit::Framing) => {
            executor_error_response(ExecutorError::PayloadTooLarge("Multipart framing exceeds 8 KiB".into()))
        }
        Some(MultipartLimit::Body) => body_too_large(ProxyAuth::OpenAiBearer),
        None if failure.status() == StatusCode::PAYLOAD_TOO_LARGE => body_too_large(ProxyAuth::OpenAiBearer),
        None => rejected("Malformed multipart upload"),
    }
}

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = "/v1/files",
    params(("limit" = Option<usize>, Query, description = "Page size, 1 to 10000, defaults to 10000"), ("after" = Option<String>, Query), ("before" = Option<String>, Query), ("order" = Option<String>, Query), ("purpose" = Option<String>, Query, description = "Filter files by purpose")),
    responses((status = 200, description = "Success", body = agentic_core::types::file_search::ListResponse<agentic_core::types::file_search::FileObject>), (status = 400, description = "Invalid request", body = crate::openapi::ApiErrorResponse), (status = 404, description = "Object not found", body = crate::openapi::ApiErrorResponse)),
    security(("bearer_auth" = [])), tag = "file_search",
))]
pub(crate) async fn list_files(
    State(state): State<AppState>,
    params: Result<Query<ListParams>, QueryRejection>,
) -> Response {
    let params = match query(params) {
        Ok(params) => params,
        Err(error) => return *error,
    };
    result(state.exec_ctx.file_handler.list(&params).await)
}

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = "/v1/files/{file_id}",
    params(("file_id" = String, Path, description = "Object identifier")),
    responses((status = 200, description = "Success", body = agentic_core::types::file_search::FileObject), (status = 400, description = "Invalid request", body = crate::openapi::ApiErrorResponse), (status = 404, description = "Object not found", body = crate::openapi::ApiErrorResponse)),
    security(("bearer_auth" = [])), tag = "file_search",
))]
pub(crate) async fn get_file(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    result(state.exec_ctx.file_handler.retrieve(&id).await)
}

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = "/v1/files/{file_id}/content",
    params(("file_id" = String, Path, description = "Object identifier")),
    responses((status = 200, description = "Original uploaded bytes", body = Vec<u8>, content_type = "application/octet-stream"), (status = 400, description = "Invalid request", body = crate::openapi::ApiErrorResponse), (status = 404, description = "Object not found", body = crate::openapi::ApiErrorResponse)),
    security(("bearer_auth" = [])), tag = "file_search",
))]
pub(crate) async fn file_content(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    let search = match service(&state) {
        Ok(service) => service,
        Err(error) => return *error,
    };
    match search.download_file(&id).await {
        Ok(download) => (
            [
                (header::CONTENT_TYPE, "application/octet-stream".to_owned()),
                (header::CONTENT_DISPOSITION, "attachment".to_owned()),
                (header::CONTENT_LENGTH, download.bytes.to_string()),
            ],
            axum::body::Body::from_stream(download),
        )
            .into_response(),
        Err(failure) => error(failure),
    }
}

#[cfg_attr(feature = "openapi", utoipa::path(
    delete, path = "/v1/files/{file_id}",
    params(("file_id" = String, Path, description = "Object identifier")),
    responses((status = 200, description = "Success", body = agentic_core::types::file_search::DeleteObject), (status = 400, description = "Invalid request", body = crate::openapi::ApiErrorResponse), (status = 404, description = "Object not found", body = crate::openapi::ApiErrorResponse)),
    security(("bearer_auth" = [])), tag = "file_search",
))]
pub(crate) async fn delete_file(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    result(state.exec_ctx.file_handler.delete(&id).await)
}

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = "/v1/vector_stores",
    request_body = agentic_core::types::file_search::CreateVectorStoreRequest,
    responses((status = 200, description = "Success", body = agentic_core::types::file_search::VectorStoreObject), (status = 400, description = "Invalid request", body = crate::openapi::ApiErrorResponse), (status = 404, description = "Object not found", body = crate::openapi::ApiErrorResponse)),
    security(("bearer_auth" = [])), tag = "file_search",
))]
pub(crate) async fn create_vector_store(State(state): State<AppState>, req: Request) -> Response {
    let search = match service(&state) {
        Ok(service) => service,
        Err(error) => return *error,
    };
    let request: CreateVectorStoreRequest = match read_json(req.into_body(), state.max_request_body_size).await {
        Ok(request) => request,
        Err(error) => return error,
    };
    result(search.create_vector_store(request).await)
}

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = "/v1/vector_stores",
    params(("limit" = Option<usize>, Query, description = "Page size, 1 to 100"), ("after" = Option<String>, Query), ("before" = Option<String>, Query), ("order" = Option<String>, Query)),
    responses((status = 200, description = "Success", body = agentic_core::types::file_search::ListResponse<agentic_core::types::file_search::VectorStoreObject>), (status = 400, description = "Invalid request", body = crate::openapi::ApiErrorResponse), (status = 404, description = "Object not found", body = crate::openapi::ApiErrorResponse)),
    security(("bearer_auth" = [])), tag = "file_search",
))]
pub(crate) async fn list_vector_stores(
    State(state): State<AppState>,
    params: Result<Query<ListParams>, QueryRejection>,
) -> Response {
    let search = match service(&state) {
        Ok(service) => service,
        Err(error) => return *error,
    };
    let params = match query(params) {
        Ok(params) => params,
        Err(error) => return *error,
    };
    if params.purpose.is_some() {
        return invalid("'purpose' is not supported when listing vector stores");
    }
    result(search.list_vector_stores(&params).await)
}

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = "/v1/vector_stores/{store_id}",
    params(("store_id" = String, Path, description = "Object identifier")),
    responses((status = 200, description = "Success", body = agentic_core::types::file_search::VectorStoreObject), (status = 400, description = "Invalid request", body = crate::openapi::ApiErrorResponse), (status = 404, description = "Object not found", body = crate::openapi::ApiErrorResponse)),
    security(("bearer_auth" = [])), tag = "file_search",
))]
pub(crate) async fn get_vector_store(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    let search = match service(&state) {
        Ok(service) => service,
        Err(error) => return *error,
    };
    result(search.get_vector_store(&id).await)
}

#[cfg_attr(feature = "openapi", utoipa::path(
    delete, path = "/v1/vector_stores/{store_id}",
    params(("store_id" = String, Path, description = "Object identifier")),
    responses((status = 200, description = "Success", body = agentic_core::types::file_search::DeleteObject), (status = 400, description = "Invalid request", body = crate::openapi::ApiErrorResponse), (status = 404, description = "Object not found", body = crate::openapi::ApiErrorResponse)),
    security(("bearer_auth" = [])), tag = "file_search",
))]
pub(crate) async fn delete_vector_store(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    let search = match service(&state) {
        Ok(service) => service,
        Err(error) => return *error,
    };
    result(search.delete_vector_store(&id).await)
}

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = "/v1/vector_stores/{store_id}/files",
    params(("store_id" = String, Path, description = "Object identifier")),
    request_body = agentic_core::types::file_search::AttachFileRequest,
    responses((status = 200, description = "Success", body = agentic_core::types::file_search::VectorStoreFileObject), (status = 400, description = "Invalid request", body = crate::openapi::ApiErrorResponse), (status = 404, description = "Object not found", body = crate::openapi::ApiErrorResponse)),
    security(("bearer_auth" = [])), tag = "file_search",
))]
pub(crate) async fn attach_file(State(state): State<AppState>, Path(id): Path<String>, req: Request) -> Response {
    let search = match service(&state) {
        Ok(service) => service,
        Err(error) => return *error,
    };
    let request: AttachFileRequest = match read_json(req.into_body(), state.max_request_body_size).await {
        Ok(request) => request,
        Err(error) => return error,
    };
    result(search.attach_file(&id, request).await)
}

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = "/v1/vector_stores/{store_id}/files",
    params(("store_id" = String, Path, description = "Object identifier"), ("limit" = Option<usize>, Query, description = "Page size, 1 to 100"), ("filter" = Option<agentic_core::types::file_search::AttachmentStatus>, Query), ("after" = Option<String>, Query), ("before" = Option<String>, Query), ("order" = Option<String>, Query)),
    responses((status = 200, description = "Success", body = agentic_core::types::file_search::ListResponse<agentic_core::types::file_search::VectorStoreFileObject>), (status = 400, description = "Invalid request", body = crate::openapi::ApiErrorResponse), (status = 404, description = "Object not found", body = crate::openapi::ApiErrorResponse)),
    security(("bearer_auth" = [])), tag = "file_search",
))]
pub(crate) async fn list_vector_store_files(
    State(state): State<AppState>,
    Path(id): Path<String>,
    params: Result<Query<ListParams>, QueryRejection>,
) -> Response {
    let search = match service(&state) {
        Ok(service) => service,
        Err(error) => return *error,
    };
    let params = match query(params) {
        Ok(params) => params,
        Err(error) => return *error,
    };
    if params.purpose.is_some() {
        return invalid("'purpose' is not supported when listing vector store files");
    }
    result(search.list_vector_store_files(&id, &params).await)
}

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = "/v1/vector_stores/{store_id}/files/{file_id}",
    params(("store_id" = String, Path, description = "Object identifier"), ("file_id" = String, Path, description = "Object identifier")),
    responses((status = 200, description = "Success", body = agentic_core::types::file_search::VectorStoreFileObject), (status = 400, description = "Invalid request", body = crate::openapi::ApiErrorResponse), (status = 404, description = "Object not found", body = crate::openapi::ApiErrorResponse)),
    security(("bearer_auth" = [])), tag = "file_search",
))]
pub(crate) async fn get_vector_store_file(
    State(state): State<AppState>,
    Path((store_id, file_id)): Path<(String, String)>,
) -> Response {
    let search = match service(&state) {
        Ok(service) => service,
        Err(error) => return *error,
    };
    result(search.get_vector_store_file(&store_id, &file_id).await)
}

#[cfg_attr(feature = "openapi", utoipa::path(
    delete, path = "/v1/vector_stores/{store_id}/files/{file_id}",
    params(("store_id" = String, Path, description = "Object identifier"), ("file_id" = String, Path, description = "Object identifier")),
    responses((status = 200, description = "Success", body = agentic_core::types::file_search::DeleteObject), (status = 400, description = "Invalid request", body = crate::openapi::ApiErrorResponse), (status = 404, description = "Object not found", body = crate::openapi::ApiErrorResponse)),
    security(("bearer_auth" = [])), tag = "file_search",
))]
pub(crate) async fn detach_file(
    State(state): State<AppState>,
    Path((store_id, file_id)): Path<(String, String)>,
) -> Response {
    let search = match service(&state) {
        Ok(service) => service,
        Err(error) => return *error,
    };
    result(search.detach_file(&store_id, &file_id).await)
}

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = "/v1/vector_stores/{store_id}/search",
    params(("store_id" = String, Path, description = "Object identifier")),
    request_body = agentic_core::types::file_search::SearchRequest,
    responses((status = 200, description = "Success", body = agentic_core::types::file_search::SearchResponse), (status = 400, description = "Invalid request", body = crate::openapi::ApiErrorResponse), (status = 404, description = "Object not found", body = crate::openapi::ApiErrorResponse)),
    security(("bearer_auth" = [])), tag = "file_search",
))]
pub(crate) async fn search(State(state): State<AppState>, Path(id): Path<String>, req: Request) -> Response {
    let search = match service(&state) {
        Ok(service) => service,
        Err(error) => return *error,
    };
    let request: SearchRequest = match read_json(req.into_body(), state.max_request_body_size).await {
        Ok(request) => request,
        Err(error) => return error,
    };
    result(search.search(&[id], &request).await)
}

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = "/v1/vector_stores/{store_id}",
    params(("store_id" = String, Path, description = "Object identifier")),
    request_body = agentic_core::types::file_search::UpdateVectorStoreRequest,
    responses((status = 200, description = "Success", body = agentic_core::types::file_search::VectorStoreObject), (status = 400, description = "Invalid request", body = crate::openapi::ApiErrorResponse), (status = 404, description = "Object not found", body = crate::openapi::ApiErrorResponse)),
    security(("bearer_auth" = [])), tag = "file_search",
))]
pub(crate) async fn update_vector_store(
    State(state): State<AppState>,
    Path(id): Path<String>,
    req: Request,
) -> Response {
    let search = match service(&state) {
        Ok(service) => service,
        Err(error) => return *error,
    };
    let request: UpdateVectorStoreRequest = match read_json(req.into_body(), state.max_request_body_size).await {
        Ok(request) => request,
        Err(error) => return error,
    };
    result(search.update_vector_store(&id, request).await)
}

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = "/v1/vector_stores/{store_id}/files/{file_id}",
    params(("store_id" = String, Path, description = "Object identifier"), ("file_id" = String, Path, description = "Object identifier")),
    request_body = agentic_core::types::file_search::UpdateVectorStoreFileRequest,
    responses((status = 200, description = "Success", body = agentic_core::types::file_search::VectorStoreFileObject), (status = 400, description = "Invalid request", body = crate::openapi::ApiErrorResponse), (status = 404, description = "Object not found", body = crate::openapi::ApiErrorResponse)),
    security(("bearer_auth" = [])), tag = "file_search",
))]
pub(crate) async fn update_vector_store_file(
    State(state): State<AppState>,
    Path((store_id, file_id)): Path<(String, String)>,
    req: Request,
) -> Response {
    let search = match service(&state) {
        Ok(service) => service,
        Err(error) => return *error,
    };
    let request: UpdateVectorStoreFileRequest = match read_json(req.into_body(), state.max_request_body_size).await {
        Ok(request) => request,
        Err(error) => return error,
    };
    result(search.update_vector_store_file(&store_id, &file_id, request).await)
}

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = "/v1/vector_stores/{store_id}/files/{file_id}/content",
    params(("store_id" = String, Path, description = "Object identifier"), ("file_id" = String, Path, description = "Object identifier")),
    responses((status = 200, description = "Success", body = agentic_core::types::file_search::VectorStoreFileContentPage), (status = 400, description = "Invalid request", body = crate::openapi::ApiErrorResponse), (status = 404, description = "Object not found", body = crate::openapi::ApiErrorResponse)),
    security(("bearer_auth" = [])), tag = "file_search",
))]
pub(crate) async fn vector_store_file_content(
    State(state): State<AppState>,
    Path((store_id, file_id)): Path<(String, String)>,
) -> Response {
    let search = match service(&state) {
        Ok(service) => service,
        Err(error) => return *error,
    };
    result(search.vector_store_file_content(&store_id, &file_id).await)
}
