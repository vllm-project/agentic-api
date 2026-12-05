//! Local HTTP contracts for model-assisted retrieval; never calls external models.
use agentic_core::{
    storage::create_pool_with_schema,
    tool::file_search::FileSearchService,
    types::file_search::{
        AttachFileRequest, AttributeValue, ChunkingStrategy, CreateVectorStoreRequest, FileSearchConfig, SearchMode,
        SearchQuery, SearchRequest,
    },
};
use axum::{Json, extract::State, http::StatusCode};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Notify;

#[derive(Clone, Default)]
struct Fixture {
    requests: Arc<Mutex<Vec<(String, Value)>>>,
    rerank_response: Arc<Mutex<Option<Value>>>,
    block_next_rerank: Arc<AtomicBool>,
    rerank_started: Arc<Notify>,
    rerank_continue: Arc<Notify>,
    chat_fail: Arc<Mutex<bool>>,
}
async fn chat(State(state): State<Fixture>, Json(input): Json<Value>) -> (StatusCode, Json<Value>) {
    state.requests.lock().unwrap().push(("chat".into(), input.clone()));
    if *state.chat_fail.lock().unwrap() {
        return (StatusCode::BAD_GATEWAY, Json(json!({"error":"private-secret"})));
    }
    let messages = input["messages"].as_array().unwrap();
    let prompt = messages[0]["content"].as_str().unwrap();
    let output = if messages.len() == 2 {
        "aquatic context"
    } else if prompt.contains("habitat") {
        "reefs"
    } else {
        "coral"
    };
    (
        StatusCode::OK,
        Json(json!({"choices":[{"message":{"content": output}}]})),
    )
}
async fn embed(State(state): State<Fixture>, Json(input): Json<Value>) -> Json<Value> {
    state.requests.lock().unwrap().push(("embed".into(), input.clone()));
    let data: Vec<_> = input["input"].as_array().unwrap().iter().enumerate().map(|(index,text)| {
        let text = text.as_str().unwrap();
        json!({"index":index,"embedding":if text.contains("aquatic") || text=="ocean coral" {vec![1.0,0.0]} else {vec![0.0,1.0]}})
    }).collect();
    Json(json!({"model":input["model"],"data":data}))
}
async fn rerank(State(state): State<Fixture>, Json(input): Json<Value>) -> Json<Value> {
    state.requests.lock().unwrap().push(("rerank".into(), input.clone()));
    if state.block_next_rerank.swap(false, Ordering::Relaxed) {
        state.rerank_started.notify_one();
        state.rerank_continue.notified().await;
    }
    if let Some(output) = state.rerank_response.lock().unwrap().clone() {
        return Json(output);
    }
    let data: Vec<_> = input["documents"].as_array().unwrap().iter().enumerate().map(|(index,text)| {
        json!({"index":index,"relevance_score": if text.as_str().unwrap().contains("preferred") {0.95} else {0.1}})
    }).collect();
    Json(json!({"results":data}))
}

#[tokio::test]
async fn rerank_rechecks_attachment_revisions_and_keeps_live_duplicates() {
    for keep_duplicate in [false, true] {
        let setup = setup(false).await;
        let store = setup
            .service
            .create_vector_store(CreateVectorStoreRequest::default())
            .await
            .unwrap();
        let file_id = attach(&setup.service, &store.id, "coral preferred text", None).await;
        let mut stores = vec![store.id.clone()];
        if keep_duplicate {
            let duplicate = setup
                .service
                .create_vector_store(CreateVectorStoreRequest::default())
                .await
                .unwrap();
            setup
                .service
                .attach_file(
                    &duplicate.id,
                    AttachFileRequest {
                        file_id: file_id.clone(),
                        attributes: [("source".into(), AttributeValue::String("live".into()))].into(),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            stores.push(duplicate.id);
        }
        setup.state.block_next_rerank.store(true, Ordering::Relaxed);
        let service = setup.service.clone();
        let task = tokio::spawn(async move {
            let request =
                serde_json::from_value(json!({"query":"coral","ranking_options":{"ranker":"neural"}})).unwrap();
            service.search(&stores, &request).await
        });
        tokio::time::timeout(Duration::from_secs(5), setup.state.rerank_started.notified())
            .await
            .unwrap();
        setup.service.detach_file(&store.id, &file_id).await.unwrap();
        setup
            .service
            .attach_file(
                &store.id,
                AttachFileRequest {
                    file_id: file_id.clone(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        setup.state.rerank_continue.notify_one();
        let data = task.await.unwrap().unwrap().data;
        assert_eq!(data.len(), usize::from(keep_duplicate));
        if let Some(result) = data.first() {
            assert_eq!(result.file_id, file_id);
            assert_eq!(result.attributes["source"], AttributeValue::String("live".into()));
            assert!((result.score - 0.95).abs() < f64::EPSILON);
        }
    }
}
struct Setup {
    service: FileSearchService,
    state: Fixture,
    _files: tempfile::TempDir,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for Setup {
    fn drop(&mut self) {
        self.task.abort();
    }
}
async fn setup(embedding: bool) -> Setup {
    let state = Fixture::default();
    let app = axum::Router::new()
        .route("/v1/chat/completions", axum::routing::post(chat))
        .route("/v1/embeddings", axum::routing::post(embed))
        .route("/rerank", axum::routing::post(rerank))
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let files = tempfile::tempdir().unwrap();
    let mut config: FileSearchConfig = serde_json::from_value(json!({"vector_stores":{
        "default_provider_id":"local",
        "providers":{"local":{"base_url":base,"models":["embed","chat","org/rerank"]}},
        "default_reranker_model":{"provider_id":"local","model_id":"org/rerank"},
        "contextual_retrieval_params":{"model":{"provider_id":"local","model_id":"chat"}},
        "rewrite_query_params":{"model":{"provider_id":"local","model_id":"chat"},"temperature":0.0}
    }}))
    .unwrap();
    config.files_storage_dir = Some(files.path().to_owned());
    if embedding {
        // Exercise grouped embedding routing, including provider-local model names.
        let mut wire = serde_json::to_value(&config).unwrap();
        wire["vector_stores"]["default_embedding_model"] =
            json!({"provider_id":"local","model_id":"embed","embedding_dimensions":2});
        config = serde_json::from_value(wire).unwrap();
    }
    let pool = create_pool_with_schema(Some("sqlite::memory:")).await.unwrap();
    let service = FileSearchService::new(
        pool,
        Arc::new(
            reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap(),
        ),
        config,
    )
    .unwrap();
    Setup {
        service,
        state,
        _files: files,
        task,
    }
}
async fn attach(service: &FileSearchService, store: &str, text: &str, strategy: Option<ChunkingStrategy>) -> String {
    let file = service
        .upload_file("source.txt", "text/plain", "assistants", text.as_bytes().to_vec())
        .await
        .unwrap();
    service
        .attach_file(
            store,
            AttachFileRequest {
                file_id: file.id.clone(),
                chunking_strategy: strategy,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    file.id
}
fn query(text: &str) -> SearchRequest {
    SearchRequest {
        query: SearchQuery::Text(text.into()),
        ..Default::default()
    }
}
fn contextual() -> ChunkingStrategy {
    serde_json::from_value(json!({"type":"contextual","contextual":{}})).unwrap()
}

#[tokio::test]
async fn contextual_embedding_changes_retrieval_but_preserves_original_source() {
    let setup = setup(true).await;
    let store = setup
        .service
        .create_vector_store(CreateVectorStoreRequest::default())
        .await
        .unwrap();
    let id = attach(&setup.service, &store.id, "unadorned source", Some(contextual())).await;
    let result = setup
        .service
        .search(
            &[store.id],
            &SearchRequest {
                search_mode: Some(SearchMode::Semantic),
                ..query("aquatic")
            },
        )
        .await
        .unwrap();
    assert_eq!(result.data[0].file_id, id);
    assert_eq!(result.data[0].content[0].text, "unadorned source");
    {
        let requests = setup.state.requests.lock().unwrap();
        let embedded = requests.iter().find(|(kind, _)| kind == "embed").unwrap();
        assert_eq!(embedded.1["input"][0], "aquatic context\n\nunadorned source");
    }
}

#[tokio::test]
async fn rewrite_changes_retrieval_and_reported_query_preserving_zero_temperature() {
    let setup = setup(false).await;
    let store = setup
        .service
        .create_vector_store(CreateVectorStoreRequest::default())
        .await
        .unwrap();
    let id = attach(&setup.service, &store.id, "coral reefs", None).await;
    assert!(
        setup
            .service
            .search(std::slice::from_ref(&store.id), &query("ocean"))
            .await
            .unwrap()
            .data
            .is_empty()
    );
    let result = setup
        .service
        .search(
            &[store.id],
            &SearchRequest {
                rewrite_query: true,
                query: SearchQuery::Texts(vec!["ocean".into(), "habitat".into()]),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(result.search_query, vec!["coral", "reefs"]);
    assert_eq!(result.data[0].file_id, id);
    let requests = setup.state.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    for query in ["ocean", "habitat"] {
        let (_, request) = requests
            .iter()
            .find(|(_, request)| request["messages"][0]["content"].as_str().unwrap().contains(query))
            .unwrap();
        assert_eq!(request["temperature"], 0.0);
    }
}

#[tokio::test]
async fn reranker_sees_candidates_before_truncation_and_none_bypasses_model() {
    let setup = setup(false).await;
    let store = setup
        .service
        .create_vector_store(CreateVectorStoreRequest::default())
        .await
        .unwrap();
    attach(&setup.service, &store.id, "coral coral coral", None).await;
    let preferred = attach(
        &setup.service,
        &store.id,
        "coral preferred with many other words to reduce lexical score",
        None,
    )
    .await;
    for ranker in ["neural", "classifier"] {
        let request: SearchRequest =
            serde_json::from_value(json!({"query":"coral","max_num_results":1,"ranking_options":{"ranker":ranker}}))
                .unwrap();
        let result = setup
            .service
            .search(std::slice::from_ref(&store.id), &request)
            .await
            .unwrap();
        assert_eq!(result.data[0].file_id, preferred);
        assert!((result.data[0].score - 0.95).abs() < f64::EPSILON);
    }
    let request: SearchRequest =
        serde_json::from_value(json!({"query":"coral","max_num_results":1,"ranking_options":{"ranker":"none"}}))
            .unwrap();
    setup.service.search(&[store.id], &request).await.unwrap();
    let requests = setup.state.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].1["model"], "org/rerank");
    assert_eq!(requests[0].1["documents"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn failed_context_is_atomic_and_rerank_protocol_errors_are_not_partial_results() {
    let setup = setup(true).await;
    let store = setup
        .service
        .create_vector_store(CreateVectorStoreRequest::default())
        .await
        .unwrap();
    *setup.state.chat_fail.lock().unwrap() = true;
    let file = setup
        .service
        .upload_file("failed.txt", "text/plain", "assistants", b"failed source".to_vec())
        .await
        .unwrap();
    let error = setup
        .service
        .attach_file(
            &store.id,
            AttachFileRequest {
                file_id: file.id,
                chunking_strategy: Some(contextual()),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert_eq!(error.status_code(), 502);
    assert!(!error.public_message().contains("private-secret"));
    assert_eq!(
        setup
            .service
            .get_vector_store(&store.id)
            .await
            .unwrap()
            .file_counts
            .total,
        0
    );
    assert!(
        !setup
            .state
            .requests
            .lock()
            .unwrap()
            .iter()
            .any(|(kind, _)| kind == "embed")
    );
    *setup.state.chat_fail.lock().unwrap() = false;
    attach(&setup.service, &store.id, "coral one", None).await;
    attach(&setup.service, &store.id, "coral two", None).await;
    for results in [
        json!([]),
        json!([{"index":0,"relevance_score":0.9},{"index":0,"relevance_score":0.2}]),
        json!([{"index":0,"relevance_score":0.9},{"index":2,"relevance_score":0.2}]),
        json!([{"index":0,"relevance_score":2.0},{"index":1,"relevance_score":0.2}]),
        json!([{"index":0,"relevance_score":-0.1},{"index":1,"relevance_score":0.2}]),
    ] {
        *setup.state.rerank_response.lock().unwrap() = Some(json!({"results":results}));
        let request: SearchRequest = serde_json::from_value(
            json!({"query":"coral","search_mode":"keyword","ranking_options":{"ranker":"neural"}}),
        )
        .unwrap();
        assert_eq!(
            setup
                .service
                .search(std::slice::from_ref(&store.id), &request)
                .await
                .unwrap_err()
                .status_code(),
            502
        );
    }
}

#[tokio::test]
async fn contextual_document_limit_counts_tokens_and_prevents_model_calls() {
    let setup = setup(true).await;
    let store = setup
        .service
        .create_vector_store(CreateVectorStoreRequest::default())
        .await
        .unwrap();
    let dense_text = "🪸".repeat(40_000);
    let file = setup
        .service
        .upload_file("dense.txt", "text/plain", "assistants", dense_text.into_bytes())
        .await
        .unwrap();
    let error = setup
        .service
        .attach_file(
            &store.id,
            AttachFileRequest {
                file_id: file.id,
                chunking_strategy: Some(contextual()),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert!(error.to_string().contains("max_document_tokens"));
    assert!(setup.state.requests.lock().unwrap().is_empty());
}
