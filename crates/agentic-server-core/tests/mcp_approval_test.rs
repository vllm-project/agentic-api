//! The MCP approval step: a gated call ends the response with an `mcp_approval_request`, and a later request resumes it
//! through `previous_response_id` or through a conversation.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use agentic_core::executor::{ExecuteRequest, ExecutorError};
use agentic_core::types::conversations::ConversationMetadata;
use agentic_core::types::io::{ItemOrder, ItemPage, McpApprovalRequest, McpCall, OutputItem};
use agentic_core::types::request_response::{RequestPayload, ResponsePayload};
use axum::Router;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::post;
use either::Either;
use futures::StreamExt;
use serde_json::{Value, json};
use tokio::sync::Mutex;

mod support;

use support::replay::{IdPairs, remap_ids};

const READ: &str = "mcp__records__read_record";
const UPDATE: &str = "mcp__records__update_record";

/// A stateless MCP server that keeps the calls it ran, as `[tool, arguments]`.
struct Records {
    url: String,
    calls: Arc<Mutex<Vec<Value>>>,
}

impl Records {
    async fn spawn(tools: &[&str]) -> Self {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let ran = Arc::clone(&calls);
        let schema = json!({"type": "object", "properties": {}});
        let tools: Vec<_> = tools
            .iter()
            .map(|name| json!({"name": name, "inputSchema": schema}))
            .collect();
        let app = Router::new().route(
            "/mcp",
            post(move |axum::Json(request): axum::Json<Value>| {
                let (ran, tools) = (Arc::clone(&ran), tools.clone());
                async move {
                    let id = request["id"].clone();
                    if id.is_null() {
                        return StatusCode::ACCEPTED.into_response();
                    }
                    let result = match request["method"].as_str().unwrap() {
                        "initialize" => json!({"protocolVersion": "2025-06-18", "capabilities": {"tools": {}},
                            "serverInfo": {"name": "records", "version": "0"}}),
                        "tools/list" => json!({"tools": tools}),
                        "tools/call" => {
                            let params = &request["params"];
                            ran.lock().await.push(json!([params["name"], params["arguments"]]));
                            let text = format!("done: {}", params["arguments"]["record"]);
                            json!({"content": [{"type": "text", "text": text}], "isError": false})
                        }
                        other => panic!("unexpected MCP operation {other}"),
                    };
                    axum::Json(json!({"jsonrpc": "2.0", "id": id, "result": result})).into_response()
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self { url, calls }
    }

    async fn calls(&self) -> Vec<Value> {
        self.calls.lock().await.clone()
    }

    fn tool(&self, require_approval: &Value) -> Value {
        json!({"type": "mcp", "server_label": "records", "server_url": self.url, "require_approval": require_approval})
    }
}

/// How a later request reaches the response it resumes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lookup {
    PreviousResponse,
    Conversation,
}

const LOOKUPS: [Lookup; 2] = [Lookup::PreviousResponse, Lookup::Conversation];

struct Chat {
    fixture: support::TestFixture,
    records: Records,
    tools: Value,
    conversation: Option<String>,
}

impl Chat {
    /// A chat whose model answers with `model` in order, on tools under `require_approval`.
    async fn new(lookup: Lookup, require_approval: Value, model: Vec<support::MockResponse>) -> Self {
        let fixture = support::TestFixture::new_with_responses(model).await;
        let records = Records::spawn(&["read_record", "update_record"]).await;
        let conversation = if lookup == Lookup::Conversation {
            let handler = &fixture.exec_ctx.conv_handler;
            let created = handler
                .create("default_tenant", &ConversationMetadata::new(), &[])
                .await;
            Some(created.unwrap().id)
        } else {
            None
        };
        Self {
            tools: json!([records.tool(&require_approval)]),
            fixture,
            records,
            conversation,
        }
    }

    /// The request that sends `input` after `previous`. A conversation does not keep the tools, so it sends them again.
    fn request(&self, previous: Option<&str>, input: &Value) -> RequestPayload {
        let mut request = json!({"model": "test-model", "store": true, "input": input});
        if let Some(conversation) = &self.conversation {
            request["conversation"] = json!(conversation);
        } else if let Some(previous) = previous {
            request["previous_response_id"] = json!(previous);
            return serde_json::from_value(request).unwrap();
        }
        request["tools"] = self.tools.clone();
        serde_json::from_value(request).unwrap()
    }

    async fn run(&self, request: RequestPayload) -> Result<ResponsePayload, Box<ExecutorError>> {
        ExecuteRequest::new(request, Arc::clone(&self.fixture.exec_ctx))
            .run()
            .await
            .map(support::unwrap_blocking)
            .map_err(Box::new)
    }

    async fn send(&self, previous: Option<&str>, input: &Value) -> ResponsePayload {
        let response = self.run(self.request(previous, input)).await.unwrap();
        assert_eq!(response.status, "completed");
        response
    }

    /// Asserts that `request` is a 400 with `message`, and that nothing ran for it.
    async fn refuses(&self, request: RequestPayload, message: &str) {
        let before = (self.records.calls().await, self.fixture.request_bodies().await.len());
        let error = self.run(request).await.expect_err(message);
        assert_eq!(error.http_status(), StatusCode::BAD_REQUEST, "{error}");
        assert_eq!(error.error_type(), "invalid_request_error", "{error}");
        assert!(error.to_string().contains(message), "{error}");
        let after = (self.records.calls().await, self.fixture.request_bodies().await.len());
        assert_eq!(after, before, "no call and no inference for a refused request");
    }
}

/// One model response calling each `(tool, record)`.
fn model_calls(calls: &[(&str, &str)]) -> support::MockResponse {
    let support::MockResponse::Json(body) = support::function_call_response("fc_0", "call_0", "", "") else {
        panic!("function call fixture is JSON");
    };
    let mut response: Value = serde_json::from_str(&body).unwrap();
    response["output"] = calls
        .iter()
        .enumerate()
        .map(|(index, (name, record))| {
            json!({"id": format!("fc_{record}{index}"), "type": "function_call", "call_id": format!("call_{index}"),
                   "name": name, "arguments": json!({"record": record}).to_string(), "status": "completed"})
        })
        .collect();
    support::MockResponse::Json(response.to_string())
}

/// A call the MCP server ran.
fn ran(tool: &str, record: &str) -> Value {
    json!([tool, {"record": record}])
}

fn answer(request: &McpApprovalRequest, approve: bool) -> Value {
    json!({"type": "mcp_approval_response", "approval_request_id": request.id, "approve": approve})
}

fn approval_requests(response: &ResponsePayload) -> Vec<&McpApprovalRequest> {
    let requests = response.output.iter().filter_map(|item| match item {
        OutputItem::McpApprovalRequest(request) => Some(request),
        _ => None,
    });
    requests.collect()
}

fn mcp_calls(response: &ResponsePayload) -> Vec<&McpCall> {
    let calls = response.output.iter().filter_map(|item| match item {
        OutputItem::McpCall(call) => Some(call),
        _ => None,
    });
    calls.collect()
}

fn kinds(response: &ResponsePayload) -> Vec<String> {
    let output = serde_json::to_value(&response.output).unwrap();
    let kinds = output.as_array().unwrap().iter();
    kinds.map(|item| item["type"].as_str().unwrap().to_owned()).collect()
}

/// The function calls and outputs the model read in upstream request `index`, as `(name or "output", text)`.
async fn model_history(chat: &Chat, index: usize) -> Vec<(String, String)> {
    let body = chat.fixture.request_bodies().await[index].clone();
    assert!(
        !body.to_string().contains("mcp_approval"),
        "the model never sees approval items: {body}"
    );
    let input = body["input"].as_array().cloned().unwrap_or_default();
    let item = |item: &Value| match item["type"].as_str() {
        Some("function_call") => Some((
            item["name"].as_str()?.to_owned(),
            item["arguments"].as_str()?.to_owned(),
        )),
        Some("function_call_output") => Some(("output".to_owned(), item["output"].as_str()?.to_owned())),
        _ => None,
    };
    input.iter().filter_map(item).collect()
}

fn pair(name: &str, record: &str, output: &str) -> Vec<(String, String)> {
    vec![
        (name.to_owned(), json!({"record": record}).to_string()),
        ("output".to_owned(), output.to_owned()),
    ]
}

/// What a provider answered in each turn, in a form both share: the status, the error, and the items with each approval
/// request named after the turn that made it. IDs are reduced to their prefix; reasoning, message texts and tool results
/// are left out. Models may choose different arguments, but each approved call must use its own stored request.
fn outline(turns: &[(String, u16, Value)]) -> Vec<Value> {
    let mut requests = HashMap::new();
    let mut outlined = Vec::new();
    for (name, status, body) in turns {
        let mut items = Vec::new();
        for item in items_of(body).filter(|item| item["type"] != "reasoning") {
            if item["type"] == "mcp_approval_request" {
                let id = item["id"].as_str().unwrap().to_owned();
                requests.insert(id, (format!("the request of {name}"), item));
            }
            let answers = item["approval_request_id"].as_str().map(|id| {
                let (name, approved) = requests.get(id).expect("the call answers a stored approval request");
                if item["type"] == "mcp_call" {
                    for field in ["server_label", "name"] {
                        assert_eq!(item[field], approved[field], "{name}: {field}");
                    }
                    assert_eq!(
                        serde_json::from_str::<Value>(item["arguments"].as_str().unwrap()).unwrap(),
                        serde_json::from_str::<Value>(approved["arguments"].as_str().unwrap()).unwrap(),
                        "{name}: the approved arguments must be preserved"
                    );
                }
                name
            });
            // An MCP server may list its tools in another order each time.
            let tools = item["tools"].as_array().map(|tools| {
                let names = tools.iter().filter_map(|tool| tool["name"].as_str());
                names.collect::<BTreeSet<_>>()
            });
            items.push(json!({
                "type": item["type"],
                "id": item["id"].as_str().and_then(|id| id.split_once('_')).map(|(prefix, _)| prefix),
                "server_label": item["server_label"],
                "name": item["name"],
                "tools": tools,
                "status": item["status"],
                "error": item["error"],
                "answers": answers,
                "approve": item["approve"],
                "reason": item["reason"],
            }));
        }
        let mut error = body["error"].clone();
        if let Some(message) = error["message"].as_str() {
            let named = requests
                .iter()
                .fold(message.to_owned(), |text, (id, (name, _))| text.replace(id, name));
            error["message"] = json!(named);
        }
        outlined.push(json!({
            "status": status, "error": error, "items": items,
            "response_status": body["status"], "tool_choice": body["tool_choice"],
            "incomplete_details": body["incomplete_details"],
        }));
    }
    outlined
}

/// The items a response body returns, or a conversation listing holds.
fn items_of(body: &Value) -> impl Iterator<Item = &Value> {
    let items = body.get("output").or_else(|| body.get("data"));
    items.and_then(Value::as_array).into_iter().flatten()
}

/// The IDs that later requests name: a response or a conversation, and the approval requests in it.
fn named_ids(body: &Value) -> Vec<String> {
    let requests = items_of(body).filter(|item| item["type"] == "mcp_approval_request");
    let ids = std::iter::once(body).chain(requests).map(|named| named["id"].as_str());
    ids.flatten().map(str::to_owned).collect()
}

/// The turn the gateway refuses where `OpenAI` does not: `mcp-approval` t7 filters by `read_only`, which the gateway does
/// not support.
const REFUSED: (&str, &str) = ("mcp-approval", "t7");

/// The turn where `OpenAI` does not finish: in `mcp-approval-tool-choice` t6 an approval comes with
/// `tool_choice: "required"`, and after the approved call `OpenAI`'s model ends `incomplete` (`max_messages`) without
/// calling again. The gateway keeps the forced choice for the round after the approved call, so the model calls the
/// gated tool once more and the response ends with a new approval request, as t8 does on both providers.
const LOOPED: (&str, &str) = ("mcp-approval-tool-choice", "t6");

type Recording = support::Cassette<Value>;

/// The turns of a `MCP_RECORD_CASE=approval` recording: `OpenAI` with `gpt-5.6-sol`, the gateway serving
/// `Qwen/Qwen3.8-27B-FP8` on vLLM. The body of a streamed turn is the response it ends with.
fn recording(scenario: &str, provider: &str, stream: bool) -> Recording {
    let model = if provider == "openai" {
        "gpt-5.6-sol"
    } else {
        "Qwen-Qwen3.8-27B-FP8"
    };
    let mode = if stream { "streaming" } else { "nonstreaming" };
    let path = format!(
        "{}/tests/cassettes/mcp/{scenario}-{provider}-{model}-{mode}.yaml",
        env!("CARGO_MANIFEST_DIR")
    );
    let text = std::fs::read_to_string(&path).unwrap_or_else(|error| panic!("{path}: {error}"));
    let mut recording: Recording = serde_yaml::from_str(&text).unwrap();
    for turn in &mut recording.turns {
        if let Some(last) = recorded_events(turn).last() {
            turn.response.body = Some(last["response"].clone());
        }
    }
    recording
}

/// The events of a recorded turn; none if it was not streamed or got an error.
fn recorded_events(turn: &support::Turn<Value>) -> Vec<Value> {
    let lines = turn.response.sse.iter().flatten().flat_map(|entry| entry.lines());
    support::named_sse_events(lines)
}

fn recorded(recording: &Recording) -> Vec<(String, u16, Value)> {
    let turns = recording.turns.iter().map(|turn| {
        let response = &turn.response;
        (
            turn.filename.clone(),
            response.status_code.unwrap(),
            response.body.clone().unwrap(),
        )
    });
    turns.collect()
}

/// Sends a request as the HTTP route does and returns the response it ends with, after the events of its stream.
async fn send(
    fixture: &support::TestFixture,
    request: RequestPayload,
) -> Result<(Vec<Value>, Value), Box<ExecutorError>> {
    let stream = match ExecuteRequest::new(request, Arc::clone(&fixture.exec_ctx))
        .run_http()
        .await?
    {
        Either::Left(response) => return Ok((Vec::new(), serde_json::to_value(response).unwrap())),
        Either::Right(stream) => stream,
    };
    let mut events = support::streamed_sse_events(&stream.collect::<Vec<_>>().await);
    let last = events.pop().unwrap();
    assert_eq!(last["type"], "response.completed", "{last}");
    let response = last["response"].clone();
    assert_items_streamed(&events, response["output"].as_array().unwrap());
    for start in &events[..2] {
        for field in ["tools", "tool_choice"] {
            assert_eq!(start["response"][field], response[field], "{}: {field}", start["type"]);
        }
    }
    Ok((events, response))
}

/// Asserts that a stream starts its response once, then adds and finishes each item of `output` in order.
fn assert_items_streamed(events: &[Value], output: &[Value]) {
    let of = |kind: &str| -> Vec<&Value> { events.iter().filter(|event| event["type"] == kind).collect() };
    for (index, event) in events.iter().enumerate() {
        assert_eq!(event["sequence_number"], index, "{event}");
    }
    assert_eq!(events[0]["type"], "response.created");
    assert_eq!(events[1]["type"], "response.in_progress");
    assert_eq!(of("response.created").len(), 1);
    let (added, done) = (of("response.output_item.added"), of("response.output_item.done"));
    assert_eq!((added.len(), done.len()), (output.len(), output.len()), "{events:#?}");
    for (index, item) in output.iter().enumerate() {
        assert_eq!(
            (&added[index]["output_index"], &done[index]["output_index"]),
            (&json!(index), &json!(index))
        );
        assert_eq!(added[index]["item"]["id"], item["id"]);
        assert_eq!(&done[index]["item"], item);
        assert!(added[index]["sequence_number"].as_u64() < done[index]["sequence_number"].as_u64());
    }
}

/// What this code did with the requests of a recording.
struct Replay {
    answers: Vec<(String, u16, Value)>,
    /// The events of each turn that was streamed, without the last one.
    streams: Vec<Vec<Value>>,
    /// The MCP calls that ran.
    calls: Vec<Value>,
    /// The upstream requests.
    upstream: Vec<Value>,
}

/// Sends the requests of a recording through this code. The model repeats the calls and messages of the recording, but
/// for the turns that never reach it.
async fn replay(scenario: &str, recording: &Recording, stream: bool) -> Replay {
    let turns = recording.turns.iter();
    let turns = turns.filter(|turn| REFUSED != (scenario, turn.filename.as_str()));
    let answers = turns.filter_map(|turn| turn.response.body.as_ref());
    let model = answers.filter(|body| body["object"] == "response").flat_map(items_of);
    let model = model
        .enumerate()
        .filter_map(|(index, item)| match item["type"].as_str().unwrap() {
            "message" => Some(support::text_response("DONE")),
            "mcp_approval_request" | "mcp_call" if item["approval_request_id"].is_null() => {
                let name = format!("mcp__microsoft_learn__{}", item["name"].as_str().unwrap());
                let arguments = item["arguments"].as_str().unwrap();
                let (id, call_id) = (format!("fc_{index}"), format!("call_{index}"));
                Some(support::function_call_response(&id, &call_id, &name, arguments))
            }
            _ => None,
        });
    let model = model.map(|answer| if stream { support::streamed(answer) } else { answer });
    let fixture = support::TestFixture::new_with_responses(model.collect()).await;
    let server = Records::spawn(&[
        "microsoft_docs_search",
        "microsoft_code_sample_search",
        "microsoft_docs_fetch",
    ])
    .await;
    let conversations = &fixture.exec_ctx.conv_handler;
    let (mut ids, mut conversation) = (IdPairs::default(), String::new());
    let (mut answers, mut streams) = (Vec::new(), Vec::new());
    for turn in &recording.turns {
        let mut events = Vec::new();
        let (status, body) = if turn.request.path == "/v1/responses" {
            let mut request = remap_ids(&turn.request.body, &ids);
            request["tools"][0]["server_url"] = json!(server.url);
            request["stream"] = json!(stream);
            match send(&fixture, serde_json::from_value(request).unwrap()).await {
                Ok((streamed, response)) => {
                    events = streamed;
                    (200, response)
                }
                Err(error) => (
                    error.http_status().as_u16(),
                    serde_json::from_slice(&error.into_response_body()).unwrap(),
                ),
            }
        } else if turn.request.method == "POST" {
            let created = conversations
                .create("default_tenant", &ConversationMetadata::new(), &[])
                .await
                .unwrap();
            conversation.clone_from(&created.id);
            (200, serde_json::to_value(created).unwrap())
        } else {
            let page = ItemPage {
                order: ItemOrder::Asc,
                ..ItemPage::default()
            };
            let listed = conversations.list_items("default_tenant", &conversation, page).await;
            (200, serde_json::to_value(listed.unwrap()).unwrap())
        };
        let recorded = named_ids(turn.response.body.as_ref().unwrap());
        for (theirs, ours) in recorded.iter().zip(named_ids(&body)) {
            ids.compare(theirs, &ours, &turn.filename);
        }
        answers.push((turn.filename.clone(), status, body));
        streams.push(events);
    }
    Replay {
        answers,
        streams,
        calls: server.calls().await,
        upstream: fixture.request_bodies().await,
    }
}

/// The events that present items, with what they say of a call. The deltas of a message are the model's own.
fn presented(events: &[Value]) -> Vec<Value> {
    let presents =
        |event: &&Value| event["item"].is_object() || event["type"].as_str().unwrap().starts_with("response.mcp_");
    let presented = events.iter().filter(presents).map(|event| {
        let item = &event["item"];
        json!({
            "event": event["type"], "output_index": event["output_index"], "item": item["type"], "status": item["status"],
            "has_arguments": item["arguments"].as_str().map(|arguments| !arguments.is_empty()),
            "names_a_request": item["approval_request_id"].is_string(),
        })
    });
    presented.collect()
}

/// Asserts that the gateway answers every turn as `OpenAI` does, but for the `refused` ones and [`LOOPED`].
fn assert_answers_as_openai(
    scenario: &str,
    openai: &[(String, u16, Value)],
    gateway: &[(String, u16, Value)],
    refused: &[(&str, &str)],
) {
    assert_eq!(gateway.len(), openai.len(), "{scenario}");
    let outlines = outline(openai).into_iter().zip(outline(gateway));
    for ((name, status, _), (openai, mut gateway)) in openai.iter().zip(outlines) {
        if refused.contains(&(scenario, name)) {
            assert_eq!((status, &gateway["status"]), (&200, &json!(400)), "{scenario} {name}");
        } else if (scenario, name.as_str()) == LOOPED {
            assert_eq!(openai["response_status"], "incomplete");
            assert_eq!(openai["incomplete_details"], json!({"reason": "max_messages"}));
            assert_eq!(gateway["response_status"], "completed");
            assert!(gateway["incomplete_details"].is_null());
            assert_eq!(openai["items"].as_array().unwrap().len(), 1);
            assert_eq!(openai["items"][0]["type"], "mcp_call");
            assert_eq!(gateway["items"].as_array().unwrap().len(), 2);
            assert_eq!(
                gateway["items"].as_array_mut().unwrap().pop().unwrap()["type"],
                "mcp_approval_request",
                "{scenario} {name}"
            );
            gateway["response_status"].clone_from(&openai["response_status"]);
            gateway["incomplete_details"].clone_from(&openai["incomplete_details"]);
            assert_eq!(gateway, openai, "{scenario} {name}");
        } else {
            assert_eq!(gateway, openai, "{scenario} {name}");
        }
    }
}

/// `mcp-approval` declares one `require_approval` form in each turn. `mcp-approval-resume` answers requests: through
/// `previous_response_id` an approval (t2), a refusal (t4), a repeated answer (t5) and one for another response's request
/// (t7); inline with other arguments (t8); then in a conversation an approval (t11), its listing (t12) and a repeated
/// answer (t13). `OpenAI` got the same requests as streams, and a stream presents the items as its own does.
#[tokio::test]
async fn openais_recorded_requests_get_the_same_answers() {
    let search = |query: &str| json!(["microsoft_docs_search", {"query": query}]);
    for (scenario, ran) in [
        ("mcp-approval", None),
        (
            "mcp-approval-resume",
            Some(vec![search("Azure Functions timer trigger"); 3]),
        ),
    ] {
        for stream in [false, true] {
            let openai = recording(scenario, "openai", stream);
            let gateway = replay(scenario, &openai, stream).await;
            assert_answers_as_openai(scenario, &recorded(&openai), &gateway.answers, &[REFUSED]);
            assert!(
                ran.as_ref().is_none_or(|ran| &gateway.calls == ran),
                "t2, t8 and t11 run one call each: {:?}",
                gateway.calls
            );
            for (turn, events) in openai.turns.iter().zip(&gateway.streams) {
                if REFUSED != (scenario, turn.filename.as_str()) {
                    let expected = presented(&recorded_events(turn));
                    assert_eq!(presented(events), expected, "{scenario} {}", turn.filename);
                }
            }
        }
    }
}

/// The gateway's own recording of the same requests, with an open model on vLLM behind it. `mcp-approval-tool-choice`
/// answers with `tool_choice: "none"` (t2, t4), with `"required"` sent again (t6, t8), and with none after `"required"`
/// (t10).
#[test]
fn the_recorded_gateway_answers_as_openai_does() {
    for scenario in ["mcp-approval", "mcp-approval-resume", "mcp-approval-tool-choice"] {
        let (openai, gateway) = (
            recording(scenario, "openai", false),
            recording(scenario, "gateway", false),
        );
        assert_answers_as_openai(scenario, &recorded(&openai), &recorded(&gateway), &[REFUSED]);
    }
}

/// Replay all ten tool-choice turns through the current gateway, including approve/deny with `none` and `required`,
/// and omission after `required`. Check the actual inference requests as well as the public response and MCP calls.
#[tokio::test]
async fn the_recorded_tool_choices_reach_inference() {
    let scenario = "mcp-approval-tool-choice";
    let gateway = recording(scenario, "gateway", false);
    let Replay {
        answers,
        calls,
        upstream,
        ..
    } = replay(scenario, &gateway, false).await;
    assert_eq!(outline(&answers), outline(&recorded(&gateway)));
    assert_eq!(upstream.len(), gateway.turns.len(), "each turn has one inference round");
    for (request, turn) in upstream.iter().zip(&gateway.turns) {
        let expected = turn.request.body["tool_choice"].as_str().unwrap_or("auto");
        let actual = request["tool_choice"].as_str().unwrap_or("auto");
        assert_eq!(actual, expected, "{}", turn.filename);
    }
    let approved: Vec<_> = gateway
        .turns
        .iter()
        .filter_map(|turn| turn.response.body.as_ref())
        .flat_map(items_of)
        .filter(|item| item["type"] == "mcp_call")
        .map(|item| {
            let arguments: Value = serde_json::from_str(item["arguments"].as_str().unwrap()).unwrap();
            json!([item["name"], arguments])
        })
        .collect();
    assert_eq!(approved.len(), 3, "only t2, t6 and t10 approve a call");
    assert_eq!(calls, approved);
}

/// A request blocks its history until it is answered: the turn that leaves one open names it, and runs nothing.
#[tokio::test]
async fn a_turn_cannot_leave_a_request_unanswered() {
    for lookup in LOOKUPS {
        let model = vec![
            model_calls(&[(UPDATE, "A"), (UPDATE, "B")]),
            support::text_response("Updated B."),
        ];
        let chat = Chat::new(lookup, json!("always"), model).await;
        let first = chat.send(None, &json!("Update records A and B.")).await;
        let requests = approval_requests(&first);
        let (a, b) = (requests[0], requests[1]);
        for (input, open) in [
            (json!("Never mind."), format!("{}, {}", a.id, b.id)),
            (json!([answer(b, true)]), a.id.clone()),
        ] {
            let message = format!("The following MCP approval requests do not have an approval: {open}");
            chat.refuses(chat.request(Some(&first.id), &input), &message).await;
        }
        chat.send(Some(&first.id), &json!([answer(a, false), answer(b, true)]))
            .await;
        assert_eq!(chat.records.calls().await, [ran("update_record", "B")], "{lookup:?}");
    }
}

/// An ungated call in the same round still runs; only the gated one waits.
#[tokio::test]
async fn ungated_calls_of_the_round_run_and_the_gated_one_waits() {
    let model = vec![
        model_calls(&[(READ, "A"), (UPDATE, "A")]),
        support::text_response("Updated."),
    ];
    let policy = json!({"never": {"tool_names": ["read_record"]}});
    let chat = Chat::new(Lookup::PreviousResponse, policy, model).await;
    let first = chat.send(None, &json!("Read record A, then update it.")).await;
    assert_eq!(kinds(&first), ["mcp_list_tools", "mcp_call", "mcp_approval_request"]);
    assert_eq!(chat.records.calls().await, [ran("read_record", "A")]);

    let input = json!([answer(approval_requests(&first)[0], true)]);
    let second = chat.send(Some(&first.id), &input).await;
    assert_eq!(kinds(&second), ["mcp_call", "message"]);
    assert_eq!(
        chat.records.calls().await,
        [ran("read_record", "A"), ran("update_record", "A")]
    );
    let history = [pair(READ, "A", "done: \"A\""), pair(UPDATE, "A", "done: \"A\"")].concat();
    assert_eq!(model_history(&chat, 1).await, history);
}

/// Approving runs the call once with the arguments the model asked for, before the model continues; the next turn reads
/// it from the history without running it again.
#[tokio::test]
async fn an_approved_call_runs_once_and_the_model_continues() {
    for lookup in LOOKUPS {
        let model = vec![
            model_calls(&[(UPDATE, "A")]),
            support::text_response("Updated."),
            support::text_response("Record A."),
        ];
        let chat = Chat::new(lookup, json!("always"), model).await;
        let first = chat.send(None, &json!("Update record A.")).await;
        let request = approval_requests(&first)[0];

        let second = chat.send(Some(&first.id), &json!([answer(request, true)])).await;
        assert_eq!(kinds(&second).last().unwrap(), "message", "{lookup:?}");
        let calls = mcp_calls(&second);
        assert_eq!(calls.len(), 1, "{lookup:?}");
        assert_eq!(calls[0].approval_request_id.as_ref(), Some(&request.id), "{lookup:?}");
        assert_eq!(
            (&calls[0].name, &calls[0].arguments),
            (&request.name, &request.arguments),
            "{lookup:?}"
        );
        assert_eq!(calls[0].output.as_deref(), Some("done: \"A\""), "{lookup:?}");
        assert_eq!(chat.records.calls().await, [ran("update_record", "A")], "{lookup:?}");
        assert_eq!(
            model_history(&chat, 1).await,
            pair(UPDATE, "A", "done: \"A\""),
            "{lookup:?}"
        );

        chat.send(Some(&second.id), &json!("Which record?")).await;
        assert_eq!(
            chat.records.calls().await.len(),
            1,
            "{lookup:?}: the history does not run it again"
        );
        assert_eq!(
            model_history(&chat, 2).await,
            pair(UPDATE, "A", "done: \"A\""),
            "{lookup:?}"
        );
    }
}

/// Refusing runs nothing, returns no call, and tells the model why.
#[tokio::test]
async fn a_refused_call_never_runs_and_the_model_reads_the_refusal() {
    for lookup in LOOKUPS {
        let model = vec![
            model_calls(&[(UPDATE, "A")]),
            support::text_response("Left as it is."),
            support::text_response("Yes."),
        ];
        let chat = Chat::new(lookup, json!("always"), model).await;
        let first = chat.send(None, &json!("Update record A.")).await;
        let mut refusal = answer(approval_requests(&first)[0], false);
        refusal["reason"] = json!("Record A is locked.");
        let second = chat.send(Some(&first.id), &json!([refusal])).await;
        assert!(mcp_calls(&second).is_empty(), "{lookup:?}");
        assert!(chat.records.calls().await.is_empty(), "{lookup:?}");
        let told = pair(
            UPDATE,
            "A",
            "The user did not approve this tool call. Reason: Record A is locked.",
        );
        assert_eq!(model_history(&chat, 1).await, told, "{lookup:?}");
        chat.send(Some(&second.id), &json!("Is it locked?")).await;
        assert_eq!(
            model_history(&chat, 2).await,
            told,
            "{lookup:?}: the next turn reads the same history"
        );
    }
}

/// Each request of a round has its own answer.
#[tokio::test]
async fn two_requests_take_two_answers() {
    let model = vec![
        model_calls(&[(UPDATE, "A"), (UPDATE, "B")]),
        support::text_response("Updated B."),
    ];
    let chat = Chat::new(Lookup::PreviousResponse, json!("always"), model).await;
    let first = chat.send(None, &json!("Update records A and B.")).await;
    let requests = approval_requests(&first);
    assert_eq!(requests.len(), 2);
    let input = json!([answer(requests[1], true), answer(requests[0], false)]);
    let second = chat.send(Some(&first.id), &input).await;
    assert_eq!(chat.records.calls().await, [ran("update_record", "B")]);
    assert_eq!(
        mcp_calls(&second)[0].approval_request_id.as_ref(),
        Some(&requests[1].id)
    );
    let history = [
        pair(UPDATE, "A", "The user did not approve this tool call."),
        pair(UPDATE, "B", "done: \"B\""),
    ];
    assert_eq!(model_history(&chat, 1).await, history.concat());
}

/// An approval holds for the call the model asked for. The request sent back with another record runs the stored call,
/// as on `OpenAI`; next to the history that holds it, it is a duplicate item.
#[tokio::test]
async fn an_approval_cannot_be_moved_to_other_arguments() {
    for lookup in LOOKUPS {
        let model = vec![model_calls(&[(UPDATE, "A")]), support::text_response("Updated.")];
        let chat = Chat::new(lookup, json!("always"), model).await;
        let first = chat.send(None, &json!("Update record A.")).await;
        let request = approval_requests(&first)[0];
        let mut changed = serde_json::to_value(OutputItem::McpApprovalRequest(request.clone())).unwrap();
        changed["arguments"] = json!(r#"{"record":"B"}"#);
        let moved = json!([changed, answer(request, true)]);
        chat.refuses(chat.request(Some(&first.id), &moved), "Duplicate item found")
            .await;
        let input = match lookup {
            Lookup::PreviousResponse => moved,
            Lookup::Conversation => json!([answer(request, true)]),
        };
        let resumed = chat.send(None, &input).await;
        assert_eq!(mcp_calls(&resumed)[0].arguments, request.arguments, "{lookup:?}");
        assert_eq!(chat.records.calls().await, [ran("update_record", "A")], "{lookup:?}");
    }
}

/// Without storage the client sends the request back with its answer.
#[tokio::test]
async fn an_unstored_request_is_resumed_from_the_input() {
    let model = vec![model_calls(&[(UPDATE, "A")]), support::text_response("Updated.")];
    let chat = Chat::new(Lookup::PreviousResponse, json!("always"), model).await;
    let unstored = |input: Value| {
        let mut request = chat.request(None, &input);
        request.store = false;
        request
    };
    let first = chat.run(unstored(json!("Update record A."))).await.unwrap();
    let request = approval_requests(&first)[0];
    let asked = OutputItem::McpApprovalRequest(request.clone());
    let input = json!([{"role": "user", "content": "Update record A."}, asked, answer(request, true)]);
    let second = chat.run(unstored(input)).await.unwrap();
    assert_eq!(mcp_calls(&second)[0].approval_request_id.as_ref(), Some(&request.id));
    assert_eq!(chat.records.calls().await, [ran("update_record", "A")]);
}

/// Running or refusing the approved calls is not an inference round: as recorded from `OpenAI`
/// (`mcp-approval-tool-choice` t6 and t8), the first round of the answering turn still gets a forced `tool_choice`,
/// whether the call ran or not.
#[tokio::test]
async fn an_answer_keeps_a_forced_tool_choice() {
    for approve in [true, false] {
        let model = vec![model_calls(&[(UPDATE, "A")]), support::text_response("Done.")];
        let chat = Chat::new(Lookup::PreviousResponse, json!("always"), model).await;
        let mut request = chat.request(None, &json!("Update record A."));
        request.tool_choice = Some(serde_json::from_value(json!("required")).unwrap());
        let first = chat.run(request).await.unwrap();
        let second = chat
            .send(Some(&first.id), &json!([answer(approval_requests(&first)[0], approve)]))
            .await;
        assert_eq!(serde_json::to_value(&second).unwrap()["tool_choice"], "required");
        let bodies = chat.fixture.request_bodies().await;
        assert_eq!(
            (&bodies[0]["tool_choice"], &bodies[1]["tool_choice"]),
            (&json!("required"), &json!("required"))
        );
    }
}

/// An answer can come with `tool_choice: "none"`: the approved call runs, and the model may not call another tool.
#[tokio::test]
async fn an_answer_can_forbid_further_calls() {
    let model = vec![model_calls(&[(UPDATE, "A")]), support::text_response("Done.")];
    let chat = Chat::new(Lookup::PreviousResponse, json!("always"), model).await;
    let first = chat.send(None, &json!("Update record A.")).await;
    let mut resumed = chat.request(Some(&first.id), &json!([answer(approval_requests(&first)[0], true)]));
    resumed.tool_choice = Some(serde_json::from_value(json!("none")).unwrap());
    let second = chat.run(resumed).await.unwrap();
    assert_eq!(kinds(&second), ["mcp_call", "message"]);
    assert_eq!(chat.fixture.request_bodies().await[1]["tool_choice"], "none");
}

/// An approved call counts toward `max_tool_calls` like any other. One the limit refuses does not run in a later turn,
/// whatever that turn approves.
#[tokio::test]
async fn an_approved_call_over_the_tool_call_limit_never_runs() {
    let model = vec![
        model_calls(&[(UPDATE, "A"), (UPDATE, "B")]),
        support::text_response("Updated A."),
        model_calls(&[(UPDATE, "C")]),
        support::text_response("Updated C."),
    ];
    let chat = Chat::new(Lookup::PreviousResponse, json!("always"), model).await;
    let first = chat.send(None, &json!("Update records A and B.")).await;
    let both: Value = approval_requests(&first)
        .into_iter()
        .map(|request| answer(request, true))
        .collect();
    let mut limited = chat.request(Some(&first.id), &both);
    limited.max_tool_calls = Some(serde_json::from_value(json!(1)).unwrap());
    let second = chat.run(limited).await.unwrap();
    assert_eq!(kinds(&second), ["mcp_call", "message"]);
    let read = model_history(&chat, 1).await;
    let outputs: Vec<_> = read.iter().filter(|(kind, _)| kind == "output").collect();
    assert_eq!(outputs[0].1, r#"done: "A""#);
    assert!(outputs[1].1.contains("Reached tool call limit of 1"), "{read:?}");

    let third = chat.send(Some(&second.id), &json!("Update record C.")).await;
    let input = json!([answer(approval_requests(&third)[0], true)]);
    chat.send(Some(&third.id), &input).await;
    assert_eq!(
        chat.records.calls().await,
        [ran("update_record", "A"), ran("update_record", "C")]
    );
}

/// A tool search loads a deferred gated tool in the first turn. The answer finds it loaded from the history.
#[tokio::test]
async fn an_answer_reaches_a_tool_that_a_search_loaded() {
    let search = json!({"paths": ["mcp_records"], "query": "update"}).to_string();
    for (approve, ran, output) in [
        (true, vec![ran("update_record", "A")], r#"done: "A""#),
        (false, vec![], "The user did not approve this tool call."),
    ] {
        let model = vec![
            support::function_call_response("fc_s", "call_s", "tool_search", &search),
            model_calls(&[(UPDATE, "A")]),
            support::text_response("Done."),
        ];
        let mut chat = Chat::new(Lookup::PreviousResponse, json!("always"), model).await;
        chat.tools[0]["defer_loading"] = json!(true);
        chat.tools = json!([{"type": "tool_search"}, chat.tools[0]]);
        let first = chat.send(None, &json!("Update record A.")).await;
        assert_eq!(kinds(&first).last().map(String::as_str), Some("mcp_approval_request"));
        let input = json!([answer(approval_requests(&first)[0], approve)]);
        let second = chat.send(Some(&first.id), &input).await;
        assert_eq!(mcp_calls(&second).len(), ran.len());
        assert_eq!(chat.records.calls().await, ran);
        assert!(model_history(&chat, 2).await.ends_with(&pair(UPDATE, "A", output)));
    }
}

/// The approved tool must still be one this request can call.
#[tokio::test]
async fn an_approved_tool_must_still_be_available() {
    let model = vec![model_calls(&[(UPDATE, "A")])];
    let chat = Chat::new(Lookup::PreviousResponse, json!("always"), model).await;
    let first = chat.send(None, &json!("Update record A.")).await;
    let input = json!([answer(approval_requests(&first)[0], true)]);
    let mut narrowed = chat.request(Some(&first.id), &input);
    let mut tool = chat.records.tool(&json!("always"));
    tool["allowed_tools"] = json!(["read_record"]);
    narrowed.tools = Some(serde_json::from_value(json!([tool])).unwrap());
    chat.refuses(
        narrowed,
        "The approved MCP tool 'update_record' of server 'records' is not available",
    )
    .await;
}

/// An agent tree has no approval step yet. A request that continues one need not name `multi_agent`, so the stored tree
/// refuses the answer.
#[tokio::test]
async fn a_stored_agent_tree_refuses_an_answer() {
    let model = vec![support::text_response("Done.")];
    let chat = Chat::new(Lookup::PreviousResponse, json!("never"), model).await;
    let mut request = chat.request(None, &json!("Read record A."));
    request.multi_agent = Some(serde_json::from_value(json!({"enabled": true})).unwrap());
    let first = chat.run(request).await.unwrap();
    let answered = json!([{"type": "mcp_approval_response", "approval_request_id": "mcpr_1", "approve": true}]);
    let continued = chat.request(Some(&first.id), &answered);
    chat.refuses(continued, "multi-agent continuation accepts new messages")
        .await;
}

/// The stored turn lists what the client sent and what it got back.
#[tokio::test]
async fn the_answer_is_stored_as_input() {
    let model = vec![model_calls(&[(UPDATE, "A")]), support::text_response("Updated.")];
    let chat = Chat::new(Lookup::PreviousResponse, json!("always"), model).await;
    let first = chat.send(None, &json!("Update record A.")).await;
    let request = approval_requests(&first)[0];
    let second = chat.send(Some(&first.id), &json!([answer(request, true)])).await;
    let handler = &chat.fixture.exec_ctx.resp_handler;
    let listed = handler.list_input_items(&second.id, ItemPage::default()).await.unwrap();
    let listed = serde_json::to_value(listed).unwrap();
    let kinds: Vec<_> = listed["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| &item["type"])
        .collect();
    // Newest first, as `GET /v1/responses/{id}/input_items` lists by default.
    assert_eq!(
        kinds,
        [
            "mcp_approval_response",
            "mcp_approval_request",
            "mcp_list_tools",
            "message"
        ]
    );
    assert_eq!(listed["data"][0]["approval_request_id"], json!(request.id));
}

/// The type of each event, with the type of its item.
fn told(events: &[Value]) -> Vec<String> {
    let name = |event: &Value| {
        let kind = event["type"].as_str().unwrap().trim_start_matches("response.");
        match event["item"]["type"].as_str() {
            Some(item) => format!("{kind} {item}"),
            None => kind.to_owned(),
        }
    };
    events.iter().map(name).collect()
}

/// A gated call never shows as a call: its request takes its place among the round's items, whatever the model does
/// next to it.
#[tokio::test]
async fn a_stream_asks_for_approval_in_place_of_the_call() {
    let policy = json!({"never": {"tool_names": ["read_record"]}});
    let call = [
        "output_item.added mcp_call",
        "mcp_call.in_progress",
        "mcp_call_arguments.delta",
        "mcp_call_arguments.done",
        "mcp_call.completed",
        "output_item.done mcp_call",
    ];
    let request = [
        "output_item.added mcp_approval_request",
        "output_item.done mcp_approval_request",
    ];
    for (calls, expected) in [
        (vec![(UPDATE, "A")], request.to_vec()),
        (vec![(READ, "A"), (UPDATE, "A")], [&call[..], &request].concat()),
        (vec![(UPDATE, "A"), (READ, "A")], [&request[..], &call].concat()),
        (vec![(UPDATE, "A"), (UPDATE, "B")], [request, request].concat()),
    ] {
        let model = vec![support::streamed(model_calls(&calls))];
        let chat = Chat::new(Lookup::PreviousResponse, policy.clone(), model).await;
        let mut first = chat.request(None, &json!("Update the records."));
        first.stream = true;
        let (events, _) = send(&chat.fixture, first).await.unwrap();
        let listed = events
            .iter()
            .position(|event| event["type"] == "response.output_item.done")
            .expect("the server's tools are listed first");
        assert_eq!(told(&events[listed + 1..]), expected, "{calls:?}");
    }
}

/// The stream of an answer starts with the approved call, which names its request in every item event. The model's own
/// start events, which come after the call has run, are not repeated. The gateway's start events echo the same settings:
/// here the tools that the answer inherits, and its own selector.
#[tokio::test]
async fn a_stream_starts_with_the_approved_call() {
    let model = vec![
        model_calls(&[(UPDATE, "A")]),
        support::streamed(support::text_response("Updated.")),
    ];
    let chat = Chat::new(Lookup::PreviousResponse, json!("always"), model).await;
    let first = chat.send(None, &json!("Update record A.")).await;
    let request = approval_requests(&first)[0];
    let mut second = chat.request(Some(&first.id), &json!([answer(request, true)]));
    second.stream = true;
    second.tool_choice = Some(serde_json::from_value(json!("none")).unwrap());
    let (events, response) = send(&chat.fixture, second).await.unwrap();
    assert_eq!(
        told(&events)[..9],
        [
            "created",
            "in_progress",
            "output_item.added mcp_call",
            "mcp_call.in_progress",
            "mcp_call_arguments.delta",
            "mcp_call_arguments.done",
            "mcp_call.completed",
            "output_item.done mcp_call",
            "output_item.added message",
        ]
    );
    for event in [&events[2], &events[7]] {
        assert_eq!(event["item"]["approval_request_id"], json!(request.id));
    }
    assert_eq!(events[0]["response"]["id"], response["id"]);
    assert_eq!(events[0]["response"]["tools"][0]["server_label"], "records");
    assert_eq!(events[0]["response"]["tool_choice"], "none");
    assert_eq!(chat.records.calls().await, [ran("update_record", "A")]);
}

/// An answer that no tool of the request can take is refused before the stream starts.
#[tokio::test]
async fn a_stream_does_not_start_for_an_unavailable_tool() {
    let chat = Chat::new(
        Lookup::PreviousResponse,
        json!("always"),
        vec![model_calls(&[(UPDATE, "A")])],
    )
    .await;
    let first = chat.send(None, &json!("Update record A.")).await;
    let mut second = chat.request(Some(&first.id), &json!([answer(approval_requests(&first)[0], true)]));
    let mut tool = chat.records.tool(&json!("always"));
    tool["allowed_tools"] = json!(["read_record"]);
    second.tools = Some(serde_json::from_value(json!([tool])).unwrap());
    second.stream = true;
    let error = send(&chat.fixture, second).await.expect_err("no stream");
    assert_eq!(error.http_status(), StatusCode::BAD_REQUEST);
    assert!(
        error
            .to_string()
            .contains("'update_record' of server 'records' is not available"),
        "{error}"
    );
}
