use super::*;
use crate::types::agent_sessions::history::{HistoryPageRequest, HistoryStoreParams};
use crate::types::agent_sessions::memory::{CreateMemoryNote, MemoryNote, UpdateMemoryNote};
use futures::future::join_all;

const KIND: AgentRecordType = AgentRecordType::MemoryStore;

#[tokio::test]
async fn sqlite_memory_store_contract() {
    let pool = create_pool_with_schema(Some("sqlite::memory:")).await.unwrap();
    memory_store_contract(Arc::clone(&pool)).await;
    memory_note_contract(pool).await;
}

#[tokio::test]
#[ignore = "requires TEST_POSTGRES_URL pointing to an isolated PostgreSQL database"]
async fn postgres_memory_store_contract() {
    let url = std::env::var("TEST_POSTGRES_URL").unwrap();
    let pool = create_pool_with_schema(Some(&url)).await.unwrap();
    memory_store_contract(Arc::clone(&pool)).await;
    memory_note_contract(pool).await;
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

fn note(path: &str, content: &str) -> CreateMemoryNote {
    serde_json::from_value(json!({"path":path,"content":content})).unwrap()
}

fn edit(content: &str, expected_revision: i64) -> UpdateMemoryNote {
    serde_json::from_value(json!({"content":content,"expected_revision":expected_revision})).unwrap()
}

/// Exactly one of the racing writers succeeds, and the others learn that the note changed.
fn winner(results: Vec<SessionResult<MemoryNote>>) -> MemoryNote {
    let (won, lost): (Vec<_>, Vec<_>) = results.into_iter().partition(Result::is_ok);
    assert!(
        lost.iter()
            .all(|result| matches!(result, Err(SessionError::NoteChanged)))
    );
    let [Ok(note)] = <[_; 1]>::try_from(won).unwrap() else {
        unreachable!()
    };
    note
}

async fn memory_note_contract(pool: Arc<DbPool>) {
    let handler = AgentSessionHandler::new(AgentStore::new(pool));
    let (owner, other) = (uuid7_str("tenant_"), uuid7_str("tenant_"));
    let store = handler.create_store(KIND, &owner, params(json!({}))).await.unwrap().id;

    let writers = (0..8).map(|writer| handler.create_note(&owner, &store, note("style.md", &writer.to_string())));
    let created = winner(join_all(writers).await);
    assert_eq!(created.revision, 1);
    let id = created.id.as_str();
    let writers = ["a\0", "b\0", "c\0", "d\0"].map(|content| handler.update_note(&owner, &store, id, edit(content, 1)));
    let updated = winner(join_all(writers).await);
    assert_eq!((updated.revision, updated.created_at), (2, created.created_at));
    assert_eq!(handler.retrieve_note(&owner, &store, id).await.unwrap(), updated);

    for (tenant, store) in [(&other, store.as_str()), (&owner, "memstore_other")] {
        assert!(handler.retrieve_note(tenant, store, id).await.is_err());
        assert!(handler.update_note(tenant, store, id, edit("x", 2)).await.is_err());
        assert!(handler.delete_note(tenant, store, id.into(), 2).await.is_err());
        assert!(handler.create_note(tenant, store, note("new.md", "x")).await.is_err());
    }

    // The session routes do not reach a store or its notes.
    assert!(handler.delete(&owner, &store).await.is_err());
    assert_eq!(handler.retrieve_note(&owner, &store, id).await.unwrap(), updated);

    // A deletion loses the content but not the revisions.
    let stale = handler.delete_note(&owner, &store, id.into(), 1).await;
    assert!(matches!(stale, Err(SessionError::NoteChanged)));
    for _ in 0..2 {
        assert!(handler.delete_note(&owner, &store, id.into(), 2).await.unwrap().deleted);
    }
    assert!(handler.retrieve_note(&owner, &store, id).await.is_err());
    let page = HistoryPageRequest::parse(std::iter::empty(), "notes").unwrap();
    assert!(
        handler
            .list_notes(&owner, &store, &page, Some(id))
            .await
            .unwrap()
            .data
            .is_empty()
    );
    let again = handler
        .create_note(&owner, &store, note("style.md", "again"))
        .await
        .unwrap();
    assert_eq!((again.id.as_str(), again.revision), (id, 4));
    assert_eq!(again.created_at, created.created_at);
}
