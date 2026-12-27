//! Replay the recorded sampling requests through the native gateway. Every response reports the values both recorded
//! backends reported for the same model.

use serde_json::Value;

use super::gateway::{self, Generation};
use super::qualification::response;
use super::{array, client, events, value_str};

const HTTP: &str = include_str!("../cassettes/sampling/http.yaml");
const NATIVE: &str = include_str!("../cassettes/sampling/native.yaml");

fn sampling(response: &Value) -> [String; 2] {
    ["temperature", "top_p"].map(|field| response[field].to_string())
}

#[tokio::test]
async fn responses_report_the_sampling_values_the_engine_uses() {
    for capture in [HTTP, NATIVE] {
        let cassette: Value = serde_yaml::from_str(capture).unwrap();
        // The second exchange retrieves the first response.
        let [omitted, retrieved, streamed, explicit, greedy] = array(&cassette["turns"]) else {
            panic!("expected five recorded exchanges")
        };
        assert_eq!(sampling(&response(retrieved)), sampling(&response(omitted)));

        // The temperature and top-p the engine receives. It then turns top-p off for greedy decoding.
        let turns = [
            (omitted, [0.7, 0.8]),
            (streamed, [0.7, 0.8]),
            (explicit, [0.3, 0.8]),
            (greedy, [0.0, 0.8]),
        ];
        let steps = turns.iter().map(|_| Generation::text("hello")).collect();
        let model = value_str(&omitted["request"]["body"]["model"]);
        let (url, queue, observations, server) = gateway::start(steps, model, |_| {}).await;
        let (client, responses) = (client(), format!("{url}/v1/responses"));
        for (turn, received) in turns {
            let body = &turn["request"]["body"];
            let reply = client.post(&responses).json(body).send().await.unwrap();
            let raw = reply.error_for_status().unwrap().text().await.unwrap();
            let mut snapshots: Vec<Value> = if body["stream"] == true {
                events(raw.lines())
                    .into_iter()
                    .filter_map(|mut event| event.get_mut("response").map(Value::take))
                    .collect()
            } else {
                vec![serde_json::from_str(&raw).unwrap()]
            };
            assert_eq!(snapshots.len(), if body["stream"] == true { 3 } else { 1 });
            let stored = format!("{responses}/{}", value_str(&snapshots[0]["id"]));
            snapshots.push(client.get(stored).send().await.unwrap().json().await.unwrap());

            assert_eq!(observations.sampling.lock().unwrap().pop(), Some(received));
            for snapshot in &snapshots {
                assert_eq!(sampling(snapshot), sampling(&response(turn)), "{snapshot}");
            }
        }
        assert!(queue.lock().unwrap().is_empty());
        server.abort();
    }
}
