use std::sync::Arc;

use agentic_core::{
    storage::{DbPool, create_pool_with_schema},
    tool::file_search::FileSearchService,
    types::file_search::{
        AttachmentStatus, CreateVectorStoreRequest, FileObject, FileSearchConfig, ListOrder, ListParams,
        ParsedFileContent, SearchRequest, UpdateVectorStoreRequest, VectorStoreObject, VectorStoreStatus,
    },
};
use serde_json::{Value, json};

async fn fixture(database: &str) -> (FileSearchService, Arc<DbPool>, tempfile::TempDir) {
    let pool = create_pool_with_schema(Some(database)).await.unwrap();
    let files = tempfile::tempdir().unwrap();
    let service = FileSearchService::new(
        pool.clone(),
        Arc::new(reqwest::Client::new()),
        FileSearchConfig {
            files_storage_dir: Some(files.path().to_owned()),
            ..FileSearchConfig::default()
        },
    )
    .unwrap();
    (service, pool, files)
}

fn patch(value: Value) -> UpdateVectorStoreRequest {
    serde_json::from_value(value).unwrap()
}

async fn create(service: &FileSearchService, value: Value) -> VectorStoreObject {
    let request: CreateVectorStoreRequest = serde_json::from_value(value).unwrap();
    service.create_vector_store(request).await.unwrap()
}

async fn upload(service: &FileSearchService, text: &str) -> FileObject {
    service
        .upload_file("lifecycle.txt", "text/plain", "user_data", text.as_bytes().to_vec())
        .await
        .unwrap()
}

async fn exercise_nullable_fields(database: &str) {
    let (service, _, _files) = fixture(database).await;
    let store = create(
        &service,
        json!({"name": "before", "description": "lunar qualification", "metadata": {"scope": "original"},
            "expires_after": {"anchor": "last_active_at", "days": 2}}),
    )
    .await;
    assert_eq!(store.expires_at.unwrap() - store.last_active_at.unwrap(), 172_800);

    let unchanged = service
        .update_vector_store(&store.id, patch(json!({"name":"after"})))
        .await
        .unwrap();
    assert_eq!(unchanged.name, "after");
    assert_eq!(unchanged.description.as_deref(), Some("lunar qualification"));
    assert_eq!(unchanged.metadata, store.metadata);
    assert_eq!(unchanged.expires_after, store.expires_after);

    let cleared = service
        .update_vector_store(&store.id, patch(json!({"metadata":null,"expires_after":null})))
        .await
        .unwrap();
    assert_eq!(cleared.name, "after");
    assert!(cleared.metadata.is_none());
    assert!(cleared.expires_at.is_none());
    assert!(cleared.expires_after.is_none());
}

#[tokio::test]
async fn omitted_and_null_store_fields_round_trip() {
    exercise_nullable_fields("sqlite::memory:").await;
}

#[tokio::test]
#[ignore = "requires TEST_POSTGRES_URL pointing to a disposable PostgreSQL database"]
async fn postgres_omitted_and_null_store_fields_round_trip() {
    let url = std::env::var("TEST_POSTGRES_URL").expect("TEST_POSTGRES_URL must be set");
    exercise_nullable_fields(&url).await;
}

#[tokio::test]
async fn parsed_content_preserves_original_text_for_new_and_legacy_attachments() {
    let (service, pool, _files) = fixture("sqlite::memory:").await;
    let text = "Lunar catalogue 🪐.\n".repeat(400);
    let file = upload(&service, &text).await;
    let store = create(&service, json!({"file_ids":[file.id]})).await;
    for legacy in [false, true] {
        if legacy {
            sqlx::query("UPDATE file_search_attachments SET parsed_content = NULL WHERE store_id = $1")
                .bind(&store.id)
                .execute(pool.as_ref())
                .await
                .unwrap();
        }
        let content = service.vector_store_file_content(&store.id, &file.id).await.unwrap();
        assert!(!content.has_more);
        assert!(content.next_page.is_none());
        let [ParsedFileContent::Text { text: parsed }] = content.data.as_slice() else {
            panic!("expected one original-text item");
        };
        assert_eq!(parsed, &text);
    }
}

#[tokio::test]
async fn status_filter_applies_before_page_limit() {
    let (service, pool, _files) = fixture("sqlite::memory:").await;
    let first = upload(&service, "First lunar file").await;
    let second = upload(&service, "Second lunar file").await;
    let third = upload(&service, "Third lunar file").await;
    let store = create(&service, json!({"file_ids":[first.id, second.id, third.id]})).await;
    sqlx::query(
        "UPDATE file_search_attachments SET status = 'failed', created_at = 0 WHERE store_id = $1 AND file_id = $2",
    )
    .bind(&store.id)
    .bind(&first.id)
    .execute(pool.as_ref())
    .await
    .unwrap();
    let mut params = ListParams {
        order: Some(ListOrder::Asc),
        filter: Some(AttachmentStatus::Completed),
        limit: Some(1),
        ..ListParams::default()
    };
    let page = service.list_vector_store_files(&store.id, &params).await.unwrap();
    assert!(page.has_more);
    assert_ne!(page.data[0].id, first.id);
    params.after = page.last_id;
    let next = service.list_vector_store_files(&store.id, &params).await.unwrap();
    assert!(!next.has_more);
    assert_ne!(next.data[0].id, page.data[0].id);
    assert_ne!(next.data[0].id, first.id);
    let store = service.get_vector_store(&store.id).await.unwrap();
    assert_eq!(store.file_counts.completed, 2);
    assert_eq!(store.file_counts.failed, 1);
}

async fn exercise_expiration(database: &str) {
    let (service, pool, _files) = fixture(database).await;
    let file = upload(&service, "Original lunar policy.").await;
    let store = create(
        &service,
        json!({"file_ids":[file.id],"expires_after":{"anchor":"last_active_at","days":1}}),
    )
    .await;
    sqlx::query("UPDATE file_search_stores SET expires_at = 1 WHERE id = $1")
        .bind(&store.id)
        .execute(pool.as_ref())
        .await
        .unwrap();
    let expired = service.get_vector_store(&store.id).await.unwrap();
    assert_eq!(expired.status, VectorStoreStatus::Expired);
    assert_eq!(expired.file_counts.total, 0);
    let request: SearchRequest = serde_json::from_value(json!({"query":"lunar"})).unwrap();
    assert_eq!(
        service
            .search(std::slice::from_ref(&store.id), &request)
            .await
            .unwrap_err()
            .status_code(),
        404
    );
    for response in [
        service.get_vector_store_file(&store.id, &file.id).await.map(|_| ()),
        service.vector_store_file_content(&store.id, &file.id).await.map(|_| ()),
        service.detach_file(&store.id, &file.id).await.map(|_| ()),
    ] {
        assert_eq!(response.unwrap_err().status_code(), 404);
    }
    assert_eq!(service.cleanup_expired_vector_stores(1).await.unwrap(), 1);
    assert_eq!(service.cleanup_expired_vector_stores(1).await.unwrap(), 0);
    let remaining: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM file_search_chunks WHERE store_id = $1")
        .bind(&store.id)
        .fetch_one(pool.as_ref())
        .await
        .unwrap();
    assert_eq!(remaining, 0);
    assert_eq!(service.file_content(&file.id).await.unwrap(), b"Original lunar policy.");
}

#[tokio::test]
async fn expires_before_cleanup_and_preserves_source_upload() {
    exercise_expiration("sqlite::memory:").await;
}

#[tokio::test]
#[ignore = "requires TEST_POSTGRES_URL pointing to a disposable PostgreSQL database"]
async fn postgres_expires_before_cleanup_and_preserves_source_upload() {
    let url = std::env::var("TEST_POSTGRES_URL").expect("TEST_POSTGRES_URL must be set");
    exercise_expiration(&url).await;
}

#[tokio::test]
#[ignore = "requires TEST_POSTGRES_URL pointing to a disposable PostgreSQL database"]
async fn postgres_cleanup_rechecks_deadline_after_contended_policy_update() {
    let url = std::env::var("TEST_POSTGRES_URL").expect("TEST_POSTGRES_URL must be set");
    let (service, pool, _files) = fixture(&url).await;
    let file = upload(&service, "Lunar study").await;
    let store = create(&service, json!({"file_ids":[file.id]})).await;
    sqlx::query("UPDATE file_search_stores SET expires_at = 1 WHERE id = $1")
        .bind(&store.id)
        .execute(pool.as_ref())
        .await
        .unwrap();
    let mut policy = pool.begin().await.unwrap();
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *policy)
        .await
        .unwrap();
    sqlx::query("UPDATE file_search_stores SET expires_at = NULL WHERE id = $1")
        .bind(&store.id)
        .execute(&mut *policy)
        .await
        .unwrap();
    let cleanup = tokio::spawn({
        let service = service.clone();
        async move { service.cleanup_expired_vector_stores(1000).await }
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE $1 = ANY(pg_blocking_pids(pid)))",
            )
            .bind(pid)
            .fetch_one(pool.as_ref())
            .await
            .unwrap();
            if waiting {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("expiration cleanup must wait on the policy writer");
    policy.commit().await.unwrap();
    assert_eq!(cleanup.await.unwrap().unwrap(), 0);
    assert_eq!(
        service.get_vector_store(&store.id).await.unwrap().status,
        VectorStoreStatus::Completed
    );
    assert!(service.get_vector_store_file(&store.id, &file.id).await.is_ok());
}
