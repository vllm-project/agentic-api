use super::*;
use crate::types::agent_sessions::history::{HistoryPageRequest, HistoryStoreParams};

const KIND: AgentRecordType = AgentRecordType::MemoryStore;

#[tokio::test]
async fn sqlite_memory_store_contract() {
    memory_store_contract(create_pool_with_schema(Some("sqlite::memory:")).await.unwrap()).await;
}

#[tokio::test]
#[ignore = "requires TEST_POSTGRES_URL pointing to an isolated PostgreSQL database"]
async fn postgres_memory_store_contract() {
    let url = std::env::var("TEST_POSTGRES_URL").unwrap();
    memory_store_contract(create_pool_with_schema(Some(&url)).await.unwrap()).await;
}

fn params(body: serde_json::Value) -> HistoryStoreParams {
    serde_json::from_value(body).unwrap()
}

async fn memory_store_contract(pool: Arc<DbPool>) {
    let handler = AgentSessionHandler::new(AgentStore::new(pool));
    let (owner, other) = (uuid7_str("tenant_"), uuid7_str("tenant_"));
    let history = AgentRecordType::HistoryStore;
    let sessions = handler.create_store(history, &owner, params(json!({}))).await.unwrap();
    let mut ids = Vec::new();
    for name in ["first", "second", "third"] {
        let store = handler.create_store(KIND, &owner, params(json!({"name":name}))).await;
        ids.push(store.unwrap().id);
    }

    // The two kinds share a table, but no route of one kind reaches a store of the other.
    assert!(handler.retrieve_store(KIND, &owner, &sessions.id).await.is_err());
    assert!(handler.retrieve_store(history, &owner, &ids[0]).await.is_err());
    assert!(handler.delete_store(&owner, ids[0].clone()).await.is_err());
    let mut query = vec![("limit".into(), "2".into())];
    let mut listed = Vec::new();
    loop {
        let page = HistoryPageRequest::parse(query.clone().into_iter(), KIND.as_str()).unwrap();
        let page = handler.list_stores(KIND, &owner, &page).await.unwrap();
        listed.extend(page.data.into_iter().map(|store| store.id));
        let Some(next) = page.next else { break };
        assert!(
            HistoryPageRequest::parse([("page".into(), next.clone().into())].into_iter(), history.as_str()).is_err()
        );
        query.push(("page".into(), next.into()));
    }
    assert_eq!(listed, ids);

    // Two requests that set different fields at the same time both last.
    let (renamed, tagged) = tokio::join!(
        handler.update_store(KIND, &owner, &ids[0], params(json!({"name":"House style"}))),
        handler.update_store(KIND, &owner, &ids[0], params(json!({"metadata":{"team":"support"}})))
    );
    renamed.unwrap();
    tagged.unwrap();
    let store = handler.retrieve_store(KIND, &owner, &ids[0]).await.unwrap();
    assert_eq!(store.name.as_deref(), Some("House style"));
    assert_eq!(store.metadata.unwrap()["team"], "support");

    assert!(handler.retrieve_store(KIND, &other, &ids[0]).await.is_err());
    assert!(
        handler
            .update_store(KIND, &other, &ids[0], params(json!({})))
            .await
            .is_err()
    );
    let page = HistoryPageRequest::parse(std::iter::empty(), KIND.as_str()).unwrap();
    assert!(handler.list_stores(KIND, &other, &page).await.unwrap().data.is_empty());
}
