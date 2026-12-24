//! Memory stores answer as recorded from `OpenAI` (`--group memory-stores`). No request reaches a model.

use serde_json::Value;

use super::common::spawn_gateway;
use super::support::MockServer;
use super::support::replay::{IdPairs, compare_value, remap_ids};
use super::{client, stored_state};

pub(super) const STORES: &str = "/v1/agents/memory_stores";

/// `OpenAI`'s list had not caught up with two stores created a second earlier, so this page ended it. The gateway lists
/// a store at once, and so did `OpenAI` when the list was walked again.
const LAGGING_PAGE: &str = "store-pages/one-by-one-2";

fn recording(provider: &str) -> Vec<Value> {
    let path = format!(
        "{}/../agentic-server-core/tests/cassettes/agent_sessions/sessions-memory-stores-{provider}.yaml",
        env!("CARGO_MANIFEST_DIR")
    );
    let text = std::fs::read_to_string(&path).unwrap_or_else(|error| panic!("{path}: {error}"));
    let mut capture: Value = serde_yaml::from_str(&text).unwrap();
    let turns = capture["turns"].take();
    let turns = turns.as_array().unwrap().iter().filter(|turn| is_supported(turn));
    turns.cloned().collect()
}

/// The gateway has no history stores yet, and asks for no beta header.
fn is_supported(turn: &Value) -> bool {
    let path = turn["request"]["path"].as_str().unwrap();
    path.starts_with(STORES) && step(turn) != "store-validation/no-beta-header"
}

fn step(turn: &Value) -> &str {
    turn["request"]["headers"]["x-run-id"].as_str().unwrap()
}

/// Asserts that the gateway answered the `turn` of `OpenAI`'s recording in the same way, and pairs their IDs and cursors.
fn assert_answer(turn: &Value, status: u64, mut body: Value, ids: &mut IdPairs) {
    let step = step(turn);
    let mut expected = turn["response"]["body"].clone();
    assert_eq!(turn["response"]["status_code"], status, "{step}: {body}");
    if expected.is_object() {
        let (theirs, ours) = (expected["next"].take(), body["next"].take());
        if step == LAGGING_PAGE {
            let more = (expected["has_more"].take(), body["has_more"].take());
            assert_eq!(more, (Value::Bool(false), Value::Bool(true)));
        } else {
            assert_eq!(theirs.is_string(), ours.is_string(), "{step}: next");
            if let (Some(theirs), Some(ours)) = (theirs.as_str(), ours.as_str()) {
                ids.compare(theirs, ours, step);
            }
        }
    }
    compare_value(&expected, &body, step, ids, false);
}

#[tokio::test]
async fn recorded_store_requests_get_openais_answers() {
    let model = MockServer::start_deque(Vec::new()).await;
    let (state, _directory) = stored_state(model.url()).await;
    let (url, server) = spawn_gateway(state).await;
    let client = client();
    let mut ids = IdPairs::default();
    let turns = recording("openai");
    assert_eq!(turns.len(), 37);
    for turn in &turns {
        let request = &turn["request"];
        let path = request["path"].as_str().unwrap().to_owned();
        let path = ids
            .forward
            .iter()
            .fold(path, |path, (theirs, ours)| path.replace(theirs, ours));
        let method = request["method"].as_str().unwrap().parse().unwrap();
        let mut builder = client.request(method, format!("{url}{path}"));
        builder = builder.query(&remap_ids(&request["query_params"], &ids));
        if request["method"] == "POST" {
            builder = builder.json(&request["body"]);
        }
        let response = builder.send().await.unwrap();
        let status = u64::from(response.status().as_u16());
        let text = response.text().await.unwrap();
        let body = serde_json::from_str(&text).unwrap_or(Value::String(text));
        assert_answer(turn, status, body, &mut ids);
    }
    server.abort();
}

/// The gateway's walk has two pages more than `OpenAI`'s, which ended at [`LAGGING_PAGE`].
#[test]
fn the_recorded_gateway_answers_as_openai_does() {
    let (openai, gateway) = (recording("openai"), recording("gateway"));
    assert_eq!(gateway.len(), openai.len() + 2);
    let mut ids = IdPairs::default();
    let mut gateway = gateway.iter();
    for openai in &openai {
        let step = step(openai);
        let gateway = gateway
            .find(|turn| self::step(turn) == step)
            .unwrap_or_else(|| panic!("the gateway recording has no {step} after the step before it"));
        let status = gateway["response"]["status_code"].as_u64().unwrap();
        assert_answer(openai, status, gateway["response"]["body"].clone(), &mut ids);
    }
}
