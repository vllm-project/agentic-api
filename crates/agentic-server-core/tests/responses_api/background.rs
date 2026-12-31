//! Replays the background recordings. A background create returns `queued` and its job calls the model later, so the
//! mocked model answers each call with its recorded completion, holds the long prompt open until the gateway drops it,
//! as a cancel or a delete does, and holds the turns a case must keep running until the replay releases them.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::{Json, Router, routing::post};
use serde_json::Value;
use tokio::net::TcpListener;
use tokio::sync::{Semaphore, watch};

use super::{cassette, counterpart, replay_turn, spawn_gateway};

/// The recorder's prompt for a turn that runs until it is cancelled or deleted.
const LONG_PROMPT: &str = "Write a story";
const WAIT: Duration = Duration::from_secs(10);
/// The `background-edges` case whose foreground turn is sent while the background turn runs, which finishes first.
const BACKGROUND_FIRST: &str = "outputs-background-first";
/// `background-edges` turns where the gateway differs from `OpenAI`, as both recordings show. When a background turn
/// on a conversation finishes while a foreground turn on it runs, `OpenAI` leaves the background turn's items out of
/// the conversation and keeps the foreground turn's; the gateway adds the background turn's items and refuses the
/// foreground turn's answer to the same call with `conversation_locked`.
const RECORDED_DIFFERENCES: &[&str] = &[
    "outputs-background-first/foreground",
    "outputs-background-first/items-background-done",
    "outputs-background-first/items",
    "outputs-background-first/follow-up",
];

/// What an input's last item says, a message's text or a tool output: the key the mocked model answers by. A turn's
/// new input is the end of the model request, so a recorded request and the gateway's model call share it.
fn last_input(input: &Value) -> String {
    if let Some(text) = input.as_str() {
        return text.to_owned();
    }
    let item = input.as_array().and_then(|items| items.last()).expect("an input item");
    if let Some(output) = item["output"].as_str() {
        return output.to_owned();
    }
    let content = &item["content"];
    content
        .as_str()
        .or_else(|| content[0]["text"].as_str())
        .expect("input text")
        .to_owned()
}

fn case(turn: &Value) -> &str {
    turn["request"]["headers"]["x-run-id"].as_str().unwrap_or_default()
}

fn is_create(turn: &Value) -> bool {
    turn["request"]["method"] == "POST" && turn["request"]["path"] == "/v1/responses"
}

fn is_terminal(response: &Value) -> bool {
    matches!(response["status"].as_str(), Some("completed" | "incomplete"))
}

/// The recorded completions by input key, in the order their creates were sent: a foreground response, or a background
/// one as a later retrieval returned it. A create the provider refused keeps its place with no completion.
fn completions(turns: &[Value]) -> HashMap<String, VecDeque<Option<Value>>> {
    let mut slots = Vec::new();
    let mut pending = HashMap::new();
    for turn in turns {
        let body = &turn["response"]["body"];
        if is_create(turn) {
            let key = last_input(&turn["request"]["body"]["input"]);
            let completion = (turn["response"]["status_code"] == 200 && is_terminal(body)).then(|| body.clone());
            // A queued background create gets its completion from a later retrieval; a streamed one is not replayed.
            if completion.is_none()
                && let Some(id) = body["id"].as_str()
            {
                pending.insert(id.to_owned(), slots.len());
            }
            slots.push((key, completion));
        } else if turn["request"]["method"] == "GET"
            && is_terminal(body)
            && let Some(slot) = body["id"].as_str().and_then(|id| pending.remove(id))
        {
            slots[slot].1 = Some(body.clone());
        }
    }
    let mut by_key: HashMap<String, VecDeque<Option<Value>>> = HashMap::new();
    for (key, completion) in slots {
        by_key.entry(key).or_default().push_back(completion);
    }
    by_key
}

/// A model call held until the replay releases it.
struct Gate {
    permits: Semaphore,
    /// Whether the current model call is waiting, without retaining earlier arrivals for a reused input key.
    reached: watch::Sender<bool>,
}

/// Model calls held until the replay releases them, one release per call, by input key.
#[derive(Clone, Default)]
struct Gates(Arc<HashMap<String, Arc<Gate>>>);

impl Gates {
    fn new(keys: impl IntoIterator<Item = String>) -> Self {
        Self(Arc::new(
            keys.into_iter()
                .map(|key| {
                    (
                        key,
                        Arc::new(Gate {
                            permits: Semaphore::new(0),
                            reached: watch::channel(false).0,
                        }),
                    )
                })
                .collect(),
        ))
    }

    async fn pass(&self, key: &str) {
        if let Some(gate) = self.0.get(key) {
            gate.reached.send_replace(true);
            gate.permits.acquire().await.unwrap().forget();
            gate.reached.send_replace(false);
        }
    }

    /// Waits until the model call for `key` has arrived and is held at its gate.
    async fn wait_reached(&self, key: &str) {
        if let Some(gate) = self.0.get(key) {
            let mut arrival = gate.reached.subscribe();
            let reached = tokio::time::timeout(WAIT, arrival.wait_for(|waiting| *waiting)).await;
            assert!(matches!(reached, Ok(Ok(_))), "model call for {key:?} was not reached");
        }
    }

    fn release(&self, key: &str) {
        self.0[key].permits.add_permits(1);
    }
}

#[tokio::test]
async fn reused_input_gate_waits_for_the_current_model_call() {
    let gates = Gates::new(["reused prompt".to_owned()]);
    gates.release("reused prompt");
    gates.pass("reused prompt").await;
    let mut reached = Box::pin(gates.wait_reached("reused prompt"));
    assert!(futures::poll!(reached.as_mut()).is_pending());
    let next = gates.clone();
    let call = tokio::spawn(async move { next.pass("reused prompt").await });
    reached.await;
    gates.release("reused prompt");
    call.await.unwrap();
}

/// A model that answers each call with the next recorded completion for its input key, gives every answer new item
/// IDs as a real model does, and answers a call whose create the provider refused with that key's first completion.
async fn spawn_model(
    completions: HashMap<String, VecDeque<Option<Value>>>,
    gates: Gates,
) -> (String, tokio::task::JoinHandle<()>) {
    let fallback: HashMap<String, Value> = completions
        .iter()
        .filter_map(|(key, queue)| Some((key.clone(), queue.iter().flatten().next()?.clone())))
        .collect();
    let state = Arc::new((Mutex::new(completions), fallback, Mutex::new(0_usize)));
    let router = Router::new().route(
        "/v1/responses",
        post(move |Json(request): Json<Value>| {
            let (state, gates) = (Arc::clone(&state), gates.clone());
            async move {
                let key = last_input(&request["input"]);
                if key.starts_with(LONG_PROMPT) {
                    std::future::pending::<()>().await;
                }
                let recorded = state
                    .0
                    .lock()
                    .unwrap()
                    .get_mut(&key)
                    .and_then(VecDeque::pop_front)
                    .flatten();
                let mut body = recorded
                    .or_else(|| state.1.get(&key).cloned())
                    .unwrap_or_else(|| panic!("no recorded completion for {key:?}"));
                gates.pass(&key).await;
                let call = {
                    let mut calls = state.2.lock().unwrap();
                    *calls += 1;
                    *calls
                };
                for item in body["output"].as_array_mut().unwrap() {
                    if let Some(id) = item["id"].as_str() {
                        item["id"] = format!("{id}{call}").into();
                    }
                }
                Json(body)
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (url, server)
}

/// Poll the gateway until a background response leaves `queued` and `in_progress`, as the recorder polled the provider
/// before its next call.
async fn wait_finished(client: &reqwest::Client, url: &str, id: &str) {
    let polled = tokio::time::timeout(WAIT, async {
        loop {
            let text = client
                .get(format!("{url}/v1/responses/{id}"))
                .bearer_auth("test-key")
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap();
            let response: Value = serde_json::from_str(&text).unwrap();
            if !matches!(response["status"].as_str(), Some("queued" | "in_progress")) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await;
    assert!(polled.is_ok(), "{id} did not finish");
}

/// A gateway with a mocked model for one recording, torn down by [`Replay::finish`].
struct Replay {
    client: reqwest::Client,
    url: String,
    gateway: tokio::process::Child,
    model: tokio::task::JoinHandle<()>,
    home: std::path::PathBuf,
    gates: Gates,
    ids: HashMap<String, String>,
}

impl Replay {
    async fn start(turns: &[Value], held_keys: impl IntoIterator<Item = String>) -> Self {
        let gates = Gates::new(held_keys);
        let (model_url, model) = spawn_model(completions(turns), gates.clone()).await;
        let home = std::env::temp_dir().join(format!("responses-replay-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir(&home).unwrap();
        let client = reqwest::Client::builder().timeout(WAIT).build().unwrap();
        let (url, gateway) = spawn_gateway(&model_url, &home, &client).await;
        Self {
            client,
            url,
            gateway,
            model,
            home,
            gates,
            ids: HashMap::new(),
        }
    }

    async fn turn(&mut self, turn: &Value, expected: &Value, location: &str) {
        replay_turn(&self.client, &self.url, turn, expected, &mut self.ids, location).await;
    }

    async fn wait_finished(&self, recorded_id: &str) {
        wait_finished(&self.client, &self.url, &self.ids[recorded_id]).await;
    }

    async fn finish(mut self) {
        self.gateway.kill().await.unwrap();
        self.gateway.wait().await.unwrap();
        self.model.abort();
        let _ = self.model.await;
        std::fs::remove_dir_all(&self.home).unwrap();
    }
}

async fn replay_background(provider: &str, turns: &[Value]) {
    let mut replay = Replay::start(turns, []).await;
    let reference = cassette("background", "openai").expect("OpenAI reference is required for error contracts");
    for (index, turn) in turns.iter().enumerate() {
        let location = format!("background/{provider} t{}", index + 1);
        let expected = if provider == "openai" {
            turn
        } else {
            counterpart(&reference, index, turn)
        };
        replay.turn(turn, expected, &location).await;
        let request = &turn["request"];
        if request["body"]["background"] == true
            && turn["response"]["status_code"] == 200
            && !last_input(&request["body"]["input"]).starts_with(LONG_PROMPT)
        {
            replay
                .wait_finished(turn["response"]["body"]["id"].as_str().unwrap())
                .await;
        }
    }
    replay.finish().await;
}

/// The recorded `store: false` background request, the last turn, is not replayed: `OpenAI` queues it, while the
/// gateway rejects it with `400` until it can keep an unstored response for polling.
async fn replay_recording(provider: &str, unstored_status: u64) {
    let turns = cassette("background", provider).expect("required Responses recording missing");
    let (last, replayed) = turns.split_last().unwrap();
    assert_eq!(last["request"]["body"]["store"], false);
    assert_eq!(last["response"]["status_code"], unstored_status);
    replay_background(provider, replayed).await;
}

#[tokio::test]
async fn replay_background_openai() {
    replay_recording("openai", 200).await;
}

#[tokio::test]
async fn replay_background_gateway() {
    replay_recording("gateway", 400).await;
}

/// Replays `background-edges`. A case's background turn runs until the turn that retrieves it, where the recorder
/// waited for it to finish. In [`BACKGROUND_FIRST`], the foreground turn is sent while the background turn runs and
/// answers only after it has finished and the conversation has been listed, as recorded. The gateway's recording
/// replays the [`RECORDED_DIFFERENCES`] against itself; `OpenAI`'s skips them.
async fn replay_background_edges(provider: &str) {
    let turns = cassette("background-edges", provider).expect("required Responses recording missing");
    let reference = cassette("background-edges", "openai").expect("OpenAI reference is required for error contracts");
    let held_keys = turns.iter().filter(|turn| is_create(turn)).filter_map(|turn| {
        let key = last_input(&turn["request"]["body"]["input"]);
        let held =
            turn["request"]["body"]["background"] == true || case(turn) == format!("{BACKGROUND_FIRST}/foreground");
        (held && !key.starts_with(LONG_PROMPT)).then_some(key)
    });
    let mut replay = Replay::start(&turns, held_keys.collect::<HashSet<_>>()).await;
    let mut running = HashMap::<&str, (String, String)>::new();
    let mut done = HashSet::new();
    for (index, turn) in turns.iter().enumerate() {
        if done.contains(&index) {
            continue;
        }
        let name = case(turn);
        let (prefix, step) = name.split_once('/').unwrap();
        let location = format!("background-edges/{provider} t{} {name}", index + 1);
        let differs = RECORDED_DIFFERENCES.contains(&name);
        if differs && provider == "openai" {
            continue;
        }
        let expected = if provider == "openai" || differs {
            turn
        } else {
            counterpart(&reference, index, turn)
        };
        if prefix == BACKGROUND_FIRST && step == "foreground" {
            let (background, background_key) = running.remove(prefix).unwrap();
            let listing = turns
                .iter()
                .position(|turn| case(turn) == format!("{BACKGROUND_FIRST}/items-background-done"))
                .unwrap();
            done.insert(listing);
            let listing_expected = &turns[listing];
            let key = last_input(&turn["request"]["body"]["input"]);
            let (mut foreground_ids, mut listing_ids) = (replay.ids.clone(), replay.ids.clone());
            let gateway_background = replay.ids[&background].clone();
            let (client, url, gates) = (replay.client.clone(), replay.url.clone(), replay.gates.clone());
            tokio::join!(
                replay_turn(&client, &url, turn, expected, &mut foreground_ids, &location),
                async {
                    // The foreground turn rehydrates before its model call. Holding the background turn until that
                    // call arrives keeps the foreground's checkpoint stale when the background turn persists, so the
                    // gateway refuses the foreground answer with `conversation_locked`.
                    gates.wait_reached(&key).await;
                    gates.release(&background_key);
                    wait_finished(&client, &url, &gateway_background).await;
                    let location = format!("background-edges/{provider} t{} listing", listing + 1);
                    replay_turn(
                        &client,
                        &url,
                        &turns[listing],
                        listing_expected,
                        &mut listing_ids,
                        &location,
                    )
                    .await;
                    gates.release(&key);
                },
            );
            replay.ids.extend(foreground_ids);
            replay.ids.extend(listing_ids);
            continue;
        }
        if step == "background-get"
            && let Some((background, key)) = running.remove(prefix)
        {
            replay.gates.release(&key);
            replay.wait_finished(&background).await;
        }
        replay.turn(turn, expected, &location).await;
        if step == "background" && turn["response"]["status_code"] == 200 {
            let recorded = turn["response"]["body"]["id"].as_str().unwrap().to_owned();
            running.insert(prefix, (recorded, last_input(&turn["request"]["body"]["input"])));
        }
    }
    replay.finish().await;
}

#[tokio::test]
async fn replay_background_edges_openai() {
    replay_background_edges("openai").await;
}

#[tokio::test]
async fn replay_background_edges_gateway() {
    replay_background_edges("gateway").await;
}

/// Replays the `background-stream` turns the gateway serves: a foreground response retrieved with `stream=true` or
/// `starting_after`. The streamed background turns are not served until the follow-up named in the gateway's `stream`
/// error, so only the gateway's own refusal of the streamed create is replayed.
#[tokio::test]
async fn replay_background_stream() {
    let reference = cassette("background-stream", "openai").expect("required Responses recording missing");
    for provider in ["openai", "gateway"] {
        let turns = cassette("background-stream", provider).expect("required Responses recording missing");
        let mut replay = Replay::start(&turns, []).await;
        for (index, turn) in turns.iter().enumerate() {
            let location = format!("background-stream/{provider} t{} {}", index + 1, case(turn));
            if case(turn).starts_with("foreground/") {
                replay.turn(turn, counterpart(&reference, index, turn), &location).await;
            } else if provider == "gateway" && case(turn) == "streamed/create" {
                assert_eq!(turn["response"]["status_code"], 400, "{location}");
                replay.turn(turn, turn, &location).await;
            }
        }
        replay.finish().await;
    }
}
