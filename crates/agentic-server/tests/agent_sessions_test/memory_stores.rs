//! Memory stores and their notes answer as recorded from `OpenAI`. No request reaches a model.
use super::support::replay::{IdPairs, compare_value, remap_ids};
use super::*;

/// `OpenAI`'s list had not caught up with two stores created a second earlier, so this page ended it. The gateway lists
/// a store at once, and so did `OpenAI` when the list was walked again.
const LAGGING_PAGE: &str = "store-pages/one-by-one-2";

fn step(turn: &Value) -> &str {
    turn["request"]["headers"]["x-run-id"].as_str().unwrap()
}

/// Sends the recorded requests to the gateway and compares each answer. A new store takes the ID that `OpenAI` gave
/// it, so the IDs of its notes, which derive from it, and the order of a list have to be `OpenAI`'s too.
async fn replay(recording: &str) -> usize {
    let (state, directory) = stored_state("http://127.0.0.1:9").await;
    let (url, server) = spawn_gateway(state).await;
    let db = format!("sqlite://{}", directory.path().join("sessions.db").display());
    let pool = create_pool_with_schema(Some(&db)).await.unwrap();
    let client = client();
    let capture: Value = serde_yaml::from_str(recording).unwrap();
    let mut ids = IdPairs::default();
    // The gateway asks for no beta header.
    let turns = capture["turns"].as_array().unwrap().iter();
    let mut turns: Vec<_> = turns.filter(|turn| !step(turn).ends_with("/no-beta-header")).collect();
    // Two writers raced here, and the one recorded second won. One after the other, the winner has to come first.
    if let Some(index) = turns.iter().position(|turn| step(turn) == "note-conflicts/update-one") {
        turns.swap(index, index + 1);
    }
    for turn in &turns {
        let (step, request) = (step(turn), &turn["request"]);
        let method = request["method"].as_str().unwrap().parse().unwrap();
        let path = request["path"].as_str().unwrap();
        let mut builder = client.request(method, format!("{url}{path}"));
        builder = builder.query(&remap_ids(&request["query_params"], &ids));
        if request["method"] == "POST" {
            builder = builder.json(&request["body"]);
        }
        if let Some(key) = request["headers"]["idempotency-key"].as_str() {
            builder = builder.header("idempotency-key", key);
        }
        let response = builder.send().await.unwrap();
        let status = response.status().as_u16();
        let text = response.text().await.unwrap();
        assert_eq!(turn["response"]["status_code"], status, "{step}: {text}");
        let mut body = serde_json::from_str(&text).unwrap_or(Value::String(text));
        let mut expected = turn["response"]["body"].clone();
        if status == 200 && request["method"] == "POST" && path.ends_with("_stores") {
            let id = expected["id"].as_str().unwrap();
            let renamed = sqlx::query("UPDATE agent_sessions SET id = $1 WHERE id = $2");
            let renamed = renamed.bind(id).bind(body["id"].as_str().unwrap());
            renamed.execute(pool.as_ref()).await.unwrap();
            body["id"] = json!(id);
        }
        if step == LAGGING_PAGE {
            assert_eq!(body["has_more"].take(), true, "{step}");
            assert!(body["next"].take().is_string(), "{step}");
            expected["has_more"].take();
        } else if let (Some(theirs), Some(ours)) = (expected["next"].as_str(), body["next"].as_str()) {
            ids.compare(theirs, ours, step);
            body["next"] = json!(theirs);
        }
        compare_value(&expected, &body, step, &mut ids, false);
    }
    for (theirs, ours) in ids.forward.iter().filter(|(theirs, _)| theirs.starts_with("note_")) {
        assert_eq!(theirs, ours);
    }
    server.abort();
    turns.len()
}

#[tokio::test]
async fn recorded_store_requests_get_openais_answers() {
    let recording =
        include_str!("../../../agentic-server-core/tests/cassettes/agent_sessions/sessions-memory-stores-openai.yaml");
    assert_eq!(replay(recording).await, 43);
}

#[tokio::test]
async fn recorded_note_requests_get_openais_answers() {
    let recording =
        include_str!("../../../agentic-server-core/tests/cassettes/agent_sessions/sessions-memory-notes-openai.yaml");
    assert_eq!(replay(recording).await, 90);
}
