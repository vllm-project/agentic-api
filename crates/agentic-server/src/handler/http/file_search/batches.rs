//! File batch routes backed by the durable ingestion service.

use agentic_core::types::file_search::{CreateFileBatchRequest, ListParams};
use axum::extract::rejection::QueryRejection;
use axum::extract::{Path, Query, Request, State};
use axum::response::Response;

use super::{query, result, service};
use crate::{app::AppState, handler::common::read_json};

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = "/v1/vector_stores/{store_id}/file_batches",
    params(("store_id" = String, Path)),
    request_body = agentic_core::types::file_search::CreateFileBatchRequest,
    responses((status = 200, description = "Success", body = agentic_core::types::file_search::FileBatchObject), (status = 400, description = "Invalid request", body = crate::openapi::ApiErrorResponse), (status = 404, description = "Object not found", body = crate::openapi::ApiErrorResponse), (status = 409, description = "Existing unfinished or unsuccessful attachment", body = crate::openapi::ApiErrorResponse), (status = 503, description = "Batch ingestion unavailable", body = crate::openapi::ApiErrorResponse)),
    security(("bearer_auth" = [])), tag = "file_search",
))]
pub(crate) async fn create_file_batch(
    State(state): State<AppState>,
    Path(store_id): Path<String>,
    req: Request,
) -> Response {
    let search = match service(&state) {
        Ok(service) => service,
        Err(error) => return *error,
    };
    let request: CreateFileBatchRequest = match read_json(req.into_body(), state.max_request_body_size).await {
        Ok(request) => request,
        Err(error) => return error,
    };
    result(search.create_file_batch(&store_id, request).await)
}

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = "/v1/vector_stores/{store_id}/file_batches/{batch_id}",
    params(("store_id" = String, Path), ("batch_id" = String, Path)),
    responses((status = 200, description = "Success", body = agentic_core::types::file_search::FileBatchObject), (status = 400, description = "Invalid request", body = crate::openapi::ApiErrorResponse), (status = 404, description = "Object not found", body = crate::openapi::ApiErrorResponse)),
    security(("bearer_auth" = [])), tag = "file_search",
))]
pub(crate) async fn get_file_batch(
    State(state): State<AppState>,
    Path((store_id, batch_id)): Path<(String, String)>,
) -> Response {
    let search = match service(&state) {
        Ok(service) => service,
        Err(error) => return *error,
    };
    result(search.get_file_batch(&store_id, &batch_id).await)
}

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = "/v1/vector_stores/{store_id}/file_batches/{batch_id}/cancel",
    params(("store_id" = String, Path), ("batch_id" = String, Path)),
    responses((status = 200, description = "Success", body = agentic_core::types::file_search::FileBatchObject), (status = 400, description = "Invalid request", body = crate::openapi::ApiErrorResponse), (status = 404, description = "Object not found", body = crate::openapi::ApiErrorResponse)),
    security(("bearer_auth" = [])), tag = "file_search",
))]
pub(crate) async fn cancel_file_batch(
    State(state): State<AppState>,
    Path((store_id, batch_id)): Path<(String, String)>,
) -> Response {
    let search = match service(&state) {
        Ok(service) => service,
        Err(error) => return *error,
    };
    result(search.cancel_file_batch(&store_id, &batch_id).await)
}

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = "/v1/vector_stores/{store_id}/file_batches/{batch_id}/files",
    params(("store_id" = String, Path), ("batch_id" = String, Path), ("filter" = Option<agentic_core::types::file_search::AttachmentStatus>, Query), ("limit" = Option<usize>, Query, description="Page size, 1 to 100"), ("order" = Option<String>, Query), ("before" = Option<String>, Query), ("after" = Option<String>, Query)),
    responses((status = 200, description = "Success", body = agentic_core::types::file_search::ListResponse<agentic_core::types::file_search::VectorStoreFileObject>), (status = 400, description = "Invalid request", body = crate::openapi::ApiErrorResponse), (status = 404, description = "Object not found", body = crate::openapi::ApiErrorResponse)),
    security(("bearer_auth" = [])), tag = "file_search",
))]
pub(crate) async fn list_file_batch_files(
    State(state): State<AppState>,
    Path((store_id, batch_id)): Path<(String, String)>,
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
    result(search.list_file_batch_files(&store_id, &batch_id, &params).await)
}
