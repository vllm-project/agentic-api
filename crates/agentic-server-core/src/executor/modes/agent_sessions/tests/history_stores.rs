use super::*;
use crate::types::agent_sessions::history::tool::{HistoryAccess, HistoryAnswer, HistoryOperation};
use crate::types::agent_sessions::history::{HistoryPageRequest, HistoryStoreParams};
use crate::types::io::InputMessage;

#[tokio::test]
async fn sqlite_history_store_contract() {
    history_store_contract(create_pool_with_schema(Some("sqlite::memory:")).await.unwrap()).await;
}

#[tokio::test]
#[ignore = "requires TEST_POSTGRES_URL pointing to an isolated PostgreSQL database"]
async fn postgres_history_store_contract() {
    let url = std::env::var("TEST_POSTGRES_URL").unwrap();
    history_store_contract(create_pool_with_schema(Some(&url)).await.unwrap()).await;
}

async fn assert_store_is_private(handler: &AgentSessionHandler, id: &str, page: &HistoryPageRequest) {
    assert!(handler.retrieve_store("other", id).await.is_err());
    assert!(
        handler
            .update_store("other", id, HistoryStoreParams::default())
            .await
            .is_err()
    );
    assert!(handler.delete_store("other", id.to_owned()).await.is_err());
    assert!(handler.list_members("other", id, page).await.is_err());
}

async fn history_store_contract(pool: Arc<DbPool>) {
    let handler = AgentSessionHandler::new(AgentStore::new(pool));
    let store = handler
        .create_store("owner", HistoryStoreParams::default())
        .await
        .unwrap();
    let id = store.id.as_str();
    let page = HistoryPageRequest::parse(std::iter::empty(), id).unwrap();
    assert_store_is_private(&handler, id, &page).await;
    let (source, turn) = waiting_session(&handler).await;
    let (reader, _) = waiting_session(&handler).await;
    let attach = || serde_json::from_value(json!({"agent":{"tools":[{"type":"history","store_id":id}]}})).unwrap();
    for session in [&source, &reader] {
        handler.update("owner", &session.id, attach()).await.unwrap();
    }
    let members = handler.list_members("owner", id, &page).await.unwrap();
    assert_eq!(members.data.len(), 2);
    let message: InputMessage = serde_json::from_value(json!({"role":"user","content":"Booking ZX721"})).unwrap();
    let item = SessionItem::from_message(message, &turn.id).unwrap();
    let public_id = item.id.clone();
    handler.store.create_items("owner", &turn, &[item]).await.unwrap();
    let mut access = HistoryAccess {
        tenant: "owner".into(),
        session: reader.id.clone(),
        stores: [id.to_owned()].into(),
    };
    let search = HistoryOperation::Search.parse(r#"{"query":"zx721"}"#).unwrap();
    let read = HistoryOperation::Read
        .parse(&json!({"session_id":source.id,"item_id":public_id}).to_string())
        .unwrap();
    for _ in 0..2 {
        let Some(HistoryAnswer::Hits { hits }) = handler.store.query_history(&access, &search).await.unwrap() else {
            panic!("expected search hits");
        };
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].r#ref.session_id, source.id);
        assert_eq!(hits[0].r#ref.item_id, public_id);
        let Some(HistoryAnswer::Message { item, .. }) = handler.store.query_history(&access, &read).await.unwrap()
        else {
            panic!("original item is missing");
        };
        assert_eq!(item.id, public_id);
        assert_eq!(item.history_text().as_deref(), Some("Booking ZX721"));
        let (_, rehydrated) = handler.store.rehydrate(&source.id).await.unwrap();
        assert!(rehydrated.iter().any(|item| item.id == public_id));
    }
    let filtered = HistoryOperation::Search
        .parse(&json!({"session_id":reader.id,"query":"ZX721"}).to_string())
        .unwrap();
    assert!(
        matches!(handler.store.query_history(&access,&filtered).await.unwrap(),Some(HistoryAnswer::Hits{hits}) if hits.is_empty())
    );
    let list = HistoryOperation::List
        .parse(&json!({"session_id":source.id,"limit":1}).to_string())
        .unwrap();
    assert!(matches!(
        handler.store.query_history(&access, &list).await.unwrap(),
        Some(HistoryAnswer::Hits { hits }) if hits.len() == 1 && hits[0].r#ref.item_id == public_id
    ));
    let detach = serde_json::from_value(json!({"agent":{"tools":[]}})).unwrap();
    handler.update("owner", &reader.id, detach).await.unwrap();
    assert!(handler.store.query_history(&access, &read).await.unwrap().is_none());
    handler.update("owner", &reader.id, attach()).await.unwrap();
    access.tenant = "other".into();
    assert!(handler.store.query_history(&access, &read).await.unwrap().is_none());
    assert!(
        matches!(handler.store.query_history(&access,&search).await.unwrap(),Some(HistoryAnswer::Hits{hits}) if hits.is_empty())
    );
    access.tenant = "owner".into();
    let foreign = handler
        .create_store("other", HistoryStoreParams::default())
        .await
        .unwrap();
    let swap = serde_json::from_value(json!({"agent":{"tools":[{"type":"history","store_id":foreign.id}]}})).unwrap();
    assert!(handler.update("owner", &reader.id, swap).await.is_err());
    assert!(
        handler.store.query_history(&access, &read).await.unwrap().is_some(),
        "failed update must roll back"
    );
    handler.delete("owner", &source.id).await.unwrap();
    assert!(handler.store.query_history(&access, &read).await.unwrap().is_none());
    assert!(
        matches!(handler.store.query_history(&access,&search).await.unwrap(),Some(HistoryAnswer::Hits{hits}) if hits.is_empty())
    );
    let remaining = handler.list_members("owner", id, &page).await.unwrap();
    assert_eq!(remaining.data.len(), 1);
    assert_eq!(remaining.data[0].id, reader.id);
    handler.delete_store("owner", store.id).await.unwrap();
    handler.delete_store("other", foreign.id).await.unwrap();
    assert!(handler.retrieve("owner", &reader.id).await.is_ok());
    discard_session(&handler, &reader).await;
    discard_session(&handler, &source).await;
}
