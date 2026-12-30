//! Replay the recorded sampling requests through the native gateway. Every response reports the values the engine
//! receives, as in the native recording. The HTTP recording differs only in the top-p of the greedy request.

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
async fn responses_report_the_sampling_values_the_engine_receives() {
    // The engine does not use top-p for greedy decoding. Only vLLM's HTTP server reports that, as 1.
    for (capture, greedy_top_p) in [(HTTP, "1.0"), (NATIVE, "0.8")] {
        let cassette: Value = serde_yaml::from_str(capture).unwrap();
        // The second exchange retrieves the first response.
        let [omitted, retrieved, streamed, explicit, greedy] = array(&cassette["turns"]) else {
            panic!("expected five recorded exchanges")
        };
        assert_eq!(sampling(&response(retrieved)), sampling(&response(omitted)));

        // The temperature and top-p the engine receives, and the top-p the recorded backend reported.
        let turns = [
            (omitted, [0.7, 0.8], "0.8"),
            (streamed, [0.7, 0.8], "0.8"),
            (explicit, [0.3, 0.8], "0.8"),
            (greedy, [0.0, 0.8], greedy_top_p),
        ];
        let steps = turns.iter().map(|_| Generation::text("hello")).collect();
        let model = value_str(&omitted["request"]["body"]["model"]);
        let (url, queue, observations, server) = gateway::start(steps, model, |_| {}).await;
        let (client, responses) = (client(), format!("{url}/v1/responses"));
        for (turn, received, recorded_top_p) in turns {
            let expected = received.map(|value: f32| format!("{value:?}"));
            assert_eq!(sampling(&response(turn)), [expected[0].as_str(), recorded_top_p]);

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
                assert_eq!(sampling(snapshot), expected, "{snapshot}");
            }
        }
        assert!(queue.lock().unwrap().is_empty());
        server.abort();
    }
}
