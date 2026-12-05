//! Vector-store lifecycle and parsed attachment routes.

use agentic_core::types::file_search::{UpdateVectorStoreFileRequest, UpdateVectorStoreRequest};
use axum::extract::{Path, Request, State};
use axum::response::Response;

use super::{result, service};
use crate::{app::AppState, handler::common::read_json};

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
