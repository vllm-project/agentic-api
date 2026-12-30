//! Output items the upstream's token limit cuts off: the client sees them incomplete, and the conversation goes on.
use std::sync::Arc;

use agentic_core::executor::{ExecuteRequest, ExecutionContext, RequestContext, UpstreamBody, decode_upstream};
use agentic_core::tool::WebSearchHandler;
use agentic_core::types::conversations::ConversationMetadata;
use agentic_core::types::request_response::{RequestPayload, ResponsePayload};
use either::Either;
use futures::StreamExt;
use serde_json::{Value, json};

mod support;

struct CutOffCall {
    tool: Value,
    upstream_name: &'static str,
    upstream_arguments: &'static str,
    public: Value,
    output: Value,
}

fn cut_off_calls() -> [CutOffCall; 11] {
    let write_file = json!({"type": "function", "name": "write_file", "parameters": {"type": "object"}});
    let shell = json!({"type": "shell", "environment": {"type": "local"}});
    let shell_output = json!({"type": "shell_call_output", "call_id": "call_1", "status": "incomplete", "output": [
        {"stdout": "", "stderr": "", "outcome": {"type": "exit", "exit_code": 0}}]});
    let function_output = json!({"type": "function_call_output", "call_id": "call_1", "output": "not run"});
    [
        CutOffCall {
            tool: write_file.clone(),
            upstream_name: "write_file",
            upstream_arguments: r#"{"path":"story.txt","text":"Once upon"#,
            public: json!({"type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "write_file",
                "arguments": r#"{"path":"story.txt","text":"Once upon"#, "status": "incomplete"}),
            output: function_output.clone(),
        },
        CutOffCall {
            tool: json!({"type": "namespace", "name": "files", "tools": [write_file]}),
            upstream_name: "agentic_ns__files__write_file",
            upstream_arguments: r#"{"text":"Once"#,
            public: json!({"type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "write_file",
                "namespace": "files", "arguments": r#"{"text":"Once"#, "status": "incomplete"}),
            output: function_output.clone(),
        },
        CutOffCall {
            tool: json!({"type": "function", "name": "write_file", "parameters": {"type": "object"}, "async": true}),
            upstream_name: "write_file",
            upstream_arguments: r#"{"path"#,
            public: json!({"type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "write_file",
                "arguments": r#"{"path"#, "status": "incomplete", "async": true}),
            output: function_output,
        },
        CutOffCall {
            tool: json!({"type": "custom", "name": "write_doc"}),
            upstream_name: "write_doc",
            upstream_arguments: "Once upon",
            public: json!({"type": "custom_tool_call", "id": "ctc_1", "call_id": "call_1", "name": "write_doc",
                "input": "Once upon", "status": "incomplete"}),
            output: json!({"type": "custom_tool_call_output", "call_id": "call_1", "output": "not run"}),
        },
        CutOffCall {
            tool: json!({"type": "custom", "name": "write_doc"}),
            upstream_name: "write_doc",
            upstream_arguments: r#"{"input":"Once \"upon\" a\nti\u00"#,
            public: json!({"type": "custom_tool_call", "id": "ctc_1", "call_id": "call_1", "name": "write_doc",
                "input": "Once \"upon\" a\nti", "status": "incomplete"}),
            output: json!({"type": "custom_tool_call_output", "call_id": "call_1", "output": "not run"}),
        },
        CutOffCall {
            tool: json!({"type": "custom", "name": "write_doc"}),
            upstream_name: "write_doc",
            upstream_arguments: r#"{"input":"  "#,
            public: json!({"type": "custom_tool_call", "id": "ctc_1", "call_id": "call_1", "name": "write_doc",
                "input": "  ", "status": "incomplete"}),
            output: json!({"type": "custom_tool_call_output", "call_id": "call_1", "output": "not run"}),
        },
        CutOffCall {
            tool: json!({"type": "custom", "name": "write_doc"}),
            upstream_name: "write_doc",
            upstream_arguments: r#"{}{"input":"Once"#,
            public: json!({"type": "custom_tool_call", "id": "ctc_1", "call_id": "call_1", "name": "write_doc",
                "input": "Once", "status": "incomplete"}),
            output: json!({"type": "custom_tool_call_output", "call_id": "call_1", "output": "not run"}),
        },
        CutOffCall {
            tool: shell.clone(),
            upstream_name: "shell",
            upstream_arguments: "{}",
            public: json!({"type": "shell_call", "id": "sh_1", "call_id": "call_1", "status": "incomplete",
                "action": {"commands": []}}),
            output: shell_output.clone(),
        },
        CutOffCall {
            tool: shell.clone(),
            upstream_name: "shell",
            upstream_arguments: r#"{"commands":["pwd", "echo 'Once"#,
            public: json!({"type": "shell_call", "id": "sh_1", "call_id": "call_1", "status": "incomplete",
                "action": {"commands": ["pwd", "echo 'Once"]}}),
            output: shell_output.clone(),
        },
        CutOffCall {
            tool: shell,
            upstream_name: "shell",
            upstream_arguments: r#"{"comm"#,
            public: json!({"type": "shell_call", "id": "sh_1", "call_id": "call_1", "status": "incomplete",
                "action": {"commands": []}}),
            output: shell_output,
        },
        CutOffCall {
            tool: json!({"type": "computer"}),
            upstream_name: "computer",
            upstream_arguments: r#"{"actions":[{"type":"screenshot"}]}"#,
            public: json!({"type": "computer_call", "id": "cu_1", "call_id": "call_1", "status": "incomplete",
                "actions": [{"type": "screenshot"}]}),
            output: json!({"type": "computer_call_output", "call_id": "call_1",
                "output": {"type": "computer_screenshot", "image_url": "data:image/png;base64,AA=="}}),
        },
    ]
}

fn runs_multi_agent(call: &CutOffCall) -> bool {
    call.upstream_name != "computer"
}

fn function_call(name: &str, arguments: &str, status: &str) -> Value {
    json!({"type": "function_call", "id": "fc_1", "call_id": "call_1", "name": name, "arguments": arguments,
        "status": status})
}

fn cut_off_response(output: &Value) -> Value {
    json!({"id": "resp_upstream", "object": "response", "model": "test-model", "status": "incomplete",
        "incomplete_details": {"reason": "max_output_tokens"}, "output": [output]})
}

fn cut_off_call_response(stream: bool, name: &str, arguments: &str, status: &str) -> support::MockResponse {
    let item = function_call(name, arguments, status);
    if !stream {
        return support::MockResponse::Json(cut_off_response(&item).to_string());
    }
    let mut events = vec![json!({"type": "response.output_item.added", "output_index": 0,
        "item": function_call(name, "", "in_progress")})];
    events.extend(arguments.chars().map(|delta| {
        json!({"type": "response.function_call_arguments.delta", "output_index": 0, "item_id": "fc_1", "delta": delta})
    }));
    events.push(
        json!({"type": "response.function_call_arguments.done", "output_index": 0, "item_id": "fc_1",
        "name": name, "arguments": arguments}),
    );
    events.push(json!({"type": "response.output_item.done", "output_index": 0, "item": item}));
    stream_of(events, &item)
}

fn stream_of(items: Vec<Value>, output: &Value) -> support::MockResponse {
    let started = |kind: &str| json!({"type": kind, "response": {"id": "resp_upstream", "status": "in_progress"}});
    let mut body = [started("response.created"), started("response.in_progress")]
        .into_iter()
        .chain(items)
        .chain([json!({"type": "response.incomplete", "response": cut_off_response(output)})])
        .map(|event| format!("data: {event}\n\n"))
        .collect::<Vec<_>>();
    body.push("data: [DONE]\n\n".to_owned());
    support::MockResponse::Sse(body.concat())
}

fn request(stream: bool, tools: &Value) -> RequestPayload {
    serde_json::from_value(
        json!({"model": "test-model", "input": "Write a story", "stream": stream, "store": true,
        "max_output_tokens": 90, "tools": tools}),
    )
    .unwrap()
}

fn multi_agent(tool: &Value, input: Value) -> RequestPayload {
    let mut request = request(false, &json!([tool]));
    request.multi_agent = serde_json::from_value(json!({"enabled": true})).unwrap();
    request.input = serde_json::from_value(input).unwrap();
    request
}

fn user(text: &str) -> Value {
    json!({"role": "user", "content": text})
}

async fn replay(events: &[Value], tools: &Value) -> ResponsePayload {
    let request = request(true, tools);
    let context = RequestContext {
        approved_mcp_calls: None,
        multi_agent_tree: None,
        original_request: request.clone(),
        enriched_request: request,
        new_input_items: Vec::new(),
        response_id: "resp_replayed".to_owned(),
        conversation_id: None,
        checkpoint: None,
        continuation: None,
    };
    let sse: Vec<_> = events.iter().map(|event| format!("data: {event}\n\n")).collect();
    decode_upstream(context, UpstreamBody::Sse(&sse.concat()))
        .await
        .unwrap()
        .0
}

fn output(response: &ResponsePayload) -> Value {
    serde_json::to_value(&response.output).unwrap()
}

#[tokio::test]
async fn a_cut_off_client_call_is_returned_with_what_arrived() {
    for stream in [false, true] {
        for call in cut_off_calls() {
            let case = format!("{}, stream {stream}", call.public);
            let response = cut_off_call_response(stream, call.upstream_name, call.upstream_arguments, "incomplete");
            let fixture = support::TestFixture::new_with_responses(vec![response]).await;
            let (response, events) = support::run_to_end(request(stream, &json!([call.tool])), &fixture.exec_ctx).await;
            assert_eq!(response.status, "incomplete", "{case}");
            assert_eq!(output(&response), json!([call.public]), "{case}");
            if !stream {
                continue;
            }
            let finished = |kind: &str, field: &str| -> Value {
                let events = events.iter().filter(|event| event["type"] == kind);
                events.map(|event| event[field].clone()).collect()
            };
            assert_eq!(
                output(&replay(&events, &json!([call.tool])).await),
                json!([call.public]),
                "{case}"
            );
            let done = finished("response.output_item.done", "item");
            assert_eq!(done, json!([call.public]), "{case}");
            if let Some(input) = call.public.get("input") {
                let done = finished("response.custom_tool_call_input.done", "input");
                assert_eq!(done, json!([input]), "{case}");
            }
            if let Some(action) = call.public.get("action") {
                let done = finished("response.shell_call_command.done", "command");
                assert_eq!(done, action["commands"], "{case}");
            }
        }
    }
}

#[tokio::test]
async fn a_cut_off_client_call_does_not_block_the_next_turn() {
    for (in_conversation, answered) in [(false, false), (false, true), (true, false), (true, true)] {
        for call in cut_off_calls() {
            let case = format!("{}, conversation {in_conversation}, answered {answered}", call.public);
            let responses = vec![
                cut_off_call_response(false, call.upstream_name, call.upstream_arguments, "incomplete"),
                support::text_response("ok"),
            ];
            let fixture = support::TestFixture::new_with_responses(responses).await;
            let conversations = &fixture.exec_ctx.conv_handler;
            let conversation = if in_conversation {
                let metadata = ConversationMetadata::new();
                let created = conversations.create("default_tenant", &metadata, &[]).await;
                Some(created.unwrap().id)
            } else {
                None
            };
            let mut first = request(false, &json!([call.tool]));
            first.conversation.clone_from(&conversation);
            let (first, _) = support::run_to_end(first, &fixture.exec_ctx).await;

            let mut next = request(false, &json!([call.tool]));
            next.previous_response_id = conversation.is_none().then_some(first.id);
            next.conversation = conversation;
            let user = json!({"role": "user", "content": "Try again"});
            let input = if answered {
                json!([call.output, user])
            } else {
                json!([user])
            };
            next.input = serde_json::from_value(input).unwrap();
            let (answer, _) = support::run_to_end(next, &fixture.exec_ctx).await;
            assert_eq!(output(&answer)[0]["type"], "message", "{case}");

            let bodies = fixture.request_bodies().await;
            let model_input = bodies[1]["input"].as_array().unwrap();
            let sent: Vec<_> = model_input.iter().filter(|item| item["call_id"] == "call_1").collect();
            assert_eq!(sent.len(), if answered { 2 } else { 1 }, "{case}: {sent:?}");
            assert_eq!(sent[0]["type"], "function_call", "{case}");
            assert_eq!(sent[0]["status"], "incomplete", "{case}");
            if answered && let Some(status) = call.output.get("status") {
                assert_eq!(&sent[1]["status"], status, "{case}");
            }
            let notes = model_input.iter().filter(|item| item["role"] == "developer");
            assert_eq!(notes.count(), 0, "{case}");
        }
    }
}

#[tokio::test]
async fn a_cut_off_message_keeps_its_text() {
    let message = |status: &str, text: Option<&str>| {
        let content: Vec<_> = text
            .iter()
            .map(|text| json!({"type": "output_text", "text": text, "annotations": []}))
            .collect();
        json!({"type": "message", "id": "msg_1", "role": "assistant", "status": status, "content": content})
    };
    for text in [Some("Once upon a"), None] {
        let cut_off = message("incomplete", text);
        let streamed = vec![
            json!({"type": "response.output_item.added", "output_index": 0, "item": message("in_progress", None)}),
            json!({"type": "response.output_item.done", "output_index": 0, "item": cut_off}),
        ];
        for (stream, response) in [
            (
                false,
                support::MockResponse::Json(cut_off_response(&cut_off).to_string()),
            ),
            (true, stream_of(streamed, &cut_off)),
        ] {
            let fixture = support::TestFixture::new_with_responses(vec![response, support::text_response("ok")]).await;
            let (first, _) = support::run_to_end(request(stream, &json!([])), &fixture.exec_ctx).await;
            let first_output = output(&first);
            assert_eq!(
                first_output[0]["status"], "incomplete",
                "stream {stream}: {first_output}"
            );
            assert_eq!(first_output[0]["content"][0]["text"].as_str(), text, "stream {stream}");
            let mut next = request(false, &json!([]));
            next.previous_response_id = Some(first.id);
            support::run_to_end(next, &fixture.exec_ctx).await;
            let model_input = fixture.request_bodies().await[1]["input"].to_string();
            assert_eq!(
                model_input.contains("Once upon a"),
                text.is_some(),
                "stream {stream}: {model_input}"
            );
        }
    }
}

#[tokio::test]
async fn a_finished_call_with_unfinished_arguments_still_fails() {
    for (tool, name, arguments) in [
        (
            json!({"type": "custom", "name": "write_doc"}),
            "write_doc",
            r#"{"input":"Once upon"#,
        ),
        (
            json!({"type": "shell", "environment": {"type": "local"}}),
            "shell",
            r#"{"commands":["pwd"#,
        ),
    ] {
        let response = cut_off_call_response(true, name, arguments, "completed");
        let fixture = support::TestFixture::new_with_responses(vec![response]).await;
        let Either::Right(stream) = ExecuteRequest::new(request(true, &json!([tool])), fixture.exec_ctx.clone())
            .run()
            .await
            .unwrap()
        else {
            panic!("a streamed response");
        };
        let events = support::streamed_sse_events(&stream.collect::<Vec<_>>().await);
        assert_eq!(events.last().unwrap()["type"], "error", "{name}: {events:?}");
    }
}

#[tokio::test]
async fn a_replayed_cut_off_call_needs_no_output() {
    for call in cut_off_calls() {
        let fixture = support::TestFixture::new_with_responses(vec![support::text_response("ok")]).await;
        let mut replay = request(false, &json!([call.tool]));
        replay.store = false;
        replay.input = serde_json::from_value(json!([
            {"role": "user", "content": "Write a story"},
            call.public,
            {"role": "user", "content": "Try again"}
        ]))
        .unwrap();
        let (answer, _) = support::run_to_end(replay, &fixture.exec_ctx).await;
        assert_eq!(output(&answer)[0]["type"], "message", "{}", call.public);
    }
}

#[tokio::test]
async fn a_cut_off_gateway_call_fails_without_running() {
    let (search_url, search) = support::search_server(support::Search::Answers).await;
    let (whole, partial) = (r#"{"query":"rust"}"#, r#"{"query":"ru"#);
    for (stream, arguments) in [(false, whole), (false, partial), (true, whole), (true, partial)] {
        let response = cut_off_call_response(stream, "web_search", arguments, "incomplete");
        let fixture = support::TestFixture::new_with_responses(vec![response]).await;
        let mut ctx = ExecutionContext::clone(&fixture.exec_ctx);
        ctx.gateway_executors.insert(Arc::new(WebSearchHandler::with_api_key(
            Arc::new(reqwest::Client::new()),
            "search-key".to_owned(),
            &search_url,
        )));
        let (response, _) =
            support::run_to_end(request(stream, &json!([{"type": "web_search"}])), &Arc::new(ctx)).await;
        let output = output(&response);
        assert_eq!(output[0]["type"], "web_search_call", "stream {stream}: {output}");
        assert_eq!(output[0]["status"], "failed", "stream {stream}: {output}");
    }
    search.abort();
}

#[tokio::test]
async fn a_cut_off_collaboration_call_starts_no_agent() {
    for stream in [false, true] {
        let arguments = r#"{"task_name":"worker","message":"Write","fork_turns":"all"}"#;
        let response = cut_off_call_response(stream, "spawn_agent", arguments, "incomplete");
        let fixture = support::TestFixture::new_with_responses(vec![response]).await;
        let mut request = request(stream, &json!([]));
        request.multi_agent = serde_json::from_value(json!({"enabled": true})).unwrap();
        let (response, _) = support::run_to_end(request, &fixture.exec_ctx).await;
        let output = output(&response);
        assert!(
            output[1]["output"][0]["text"].as_str().unwrap().contains("cut off"),
            "{output}"
        );
        assert_eq!(fixture.request_bodies().await.len(), 1, "stream {stream}");
    }
}

#[tokio::test]
async fn a_cut_off_client_call_does_not_block_a_multi_agent_run() {
    for call in cut_off_calls().into_iter().filter(runs_multi_agent) {
        let cut_off = || cut_off_call_response(false, call.upstream_name, call.upstream_arguments, "incomplete");
        for input in [
            json!([user("Go on")]),
            json!([call.output, user("Go on")]),
            json!([call.output]),
        ] {
            let responses = vec![cut_off(), support::text_response("ok")];
            let fixture = support::TestFixture::new_with_responses(responses).await;
            let first = multi_agent(&call.tool, json!([user("Write a story")]));
            let (first, _) = support::run_to_end(first, &fixture.exec_ctx).await;
            assert_eq!(output(&first)[0]["status"], "incomplete", "{}", call.public);
            let mut next = multi_agent(&call.tool, input);
            next.previous_response_id = Some(first.id);
            let (answer, _) = support::run_to_end(next, &fixture.exec_ctx).await;
            assert_eq!(output(&answer)[0]["type"], "message", "{}", call.public);
        }

        let responses = vec![cut_off(), support::text_response("ok")];
        let fixture = support::TestFixture::new_with_responses(responses).await;
        let mut first = multi_agent(&call.tool, json!([user("Write a story")]));
        first.store = false;
        let (first, _) = support::run_to_end(first, &fixture.exec_ctx).await;
        let replayed = json!([user("Write a story"), output(&first)[0], user("Go on")]);
        let mut replay = multi_agent(&call.tool, replayed);
        replay.store = false;
        let (answer, _) = support::run_to_end(replay, &fixture.exec_ctx).await;
        assert_eq!(output(&answer)[0]["type"], "message", "replayed {}", call.public);
    }
}

#[tokio::test]
async fn a_multi_agent_turn_can_follow_a_single_agent_one_with_an_open_call() {
    let lookup = json!({"type": "function", "name": "lookup", "parameters": {"type": "object"}, "async": true});
    let lookup_output = json!({"type": "function_call_output", "call_id": "call_1", "output": "42"});
    let async_call = support::function_call_response("fc_1", "call_1", "lookup", "{}");
    let mut cases = vec![(lookup, lookup_output, vec![async_call, support::text_response("ok")])];
    for call in cut_off_calls().into_iter().filter(runs_multi_agent) {
        let cut_off = cut_off_call_response(false, call.upstream_name, call.upstream_arguments, "incomplete");
        cases.push((call.tool, call.output, vec![cut_off]));
    }
    for (tool, late_output, mut responses) in cases {
        responses.extend((0..2).map(|_| support::text_response("ok")));
        let fixture = support::TestFixture::new_with_responses(responses).await;
        let (mut previous, _) = support::run_to_end(request(false, &json!([tool])), &fixture.exec_ctx).await;
        for input in [json!([user("Go on")]), json!([late_output])] {
            let mut next = multi_agent(&tool, input);
            next.previous_response_id = Some(previous.id);
            (previous, _) = support::run_to_end(next, &fixture.exec_ctx).await;
            assert_eq!(output(&previous)[0]["type"], "message", "{tool}");
        }
    }
}

#[tokio::test]
async fn a_replayed_open_call_blocks_a_multi_agent_run_unless_it_is_async() {
    let tool = json!({"type": "function", "name": "lookup", "parameters": {"type": "object"}});
    for (is_async, inferences) in [(true, 1), (false, 0)] {
        let fixture = support::TestFixture::new_with_responses(vec![support::text_response("ok")]).await;
        let mut call = function_call("lookup", "{}", "completed");
        call["async"] = json!(is_async);
        let request = multi_agent(&tool, json!([user("Look it up"), call, user("Go on")]));
        let result = ExecuteRequest::new(request, Arc::clone(&fixture.exec_ctx)).run().await;
        assert_eq!(result.is_ok(), is_async);
        if let Err(error) = result {
            assert!(error.to_string().contains("No tool output found"), "{error}");
        }
        assert_eq!(fixture.request_bodies().await.len(), inferences);
    }
}

#[tokio::test]
async fn a_cut_off_client_tool_search_is_incomplete_and_does_not_block_the_next_turn() {
    let search = json!([{"type": "tool_search", "execution": "client", "description": "Find tools.",
        "parameters": {"type": "object", "properties": {"query": {"type": "string"}}}}]);
    for (stream, replayed) in [(false, false), (false, true), (true, false), (true, true)] {
        let cut_off = cut_off_call_response(stream, "tool_search", r#"{"query":"wea"#, "incomplete");
        let fixture = support::TestFixture::new_with_responses(vec![cut_off, support::text_response("ok")]).await;
        let (first, events) = support::run_to_end(request(stream, &search), &fixture.exec_ctx).await;
        let first_output = output(&first);
        assert_eq!(
            first_output[0]["type"], "tool_search_call",
            "stream {stream}: {first_output}"
        );
        assert_eq!(
            first_output[0]["status"], "incomplete",
            "stream {stream}: {first_output}"
        );
        if stream {
            let done = events
                .iter()
                .find(|event| event["type"] == "response.output_item.done")
                .unwrap();
            assert_eq!(done["item"], first_output[0]);
        }
        let mut next = request(false, &search);
        if replayed {
            let user = json!({"role": "user", "content": "Try again"});
            next.input = serde_json::from_value(json!([user, first_output[0], user])).unwrap();
        } else {
            next.previous_response_id = Some(first.id);
        }
        support::run_to_end(next, &fixture.exec_ctx).await;
        let model_input = fixture.request_bodies().await[1]["input"].to_string();
        assert!(!model_input.contains("call_1"), "stream {stream}: {model_input}");
    }
}

#[tokio::test]
async fn a_cut_off_client_call_accepts_its_output_after_a_compaction() {
    let compact_at_once = json!([{"type": "compaction", "compact_threshold": 1}]);
    let search =
        json!({"type": "tool_search", "execution": "client", "description": "d", "parameters": {"type":"object"}});
    for (multi_agent, searches) in [(false, false), (false, true), (true, false), (true, true)] {
        for call in cut_off_calls()
            .into_iter()
            .filter(|call| !multi_agent || runs_multi_agent(call))
        {
            for (explicit, answered) in [(false, false), (false, true), (true, false), (true, true)] {
                let case = format!(
                    "{}, multi-agent {multi_agent}, searches {searches}, explicit {explicit}, answered {answered}",
                    call.public
                );
                let mut responses = vec![
                    cut_off_call_response(false, call.upstream_name, call.upstream_arguments, "incomplete"),
                    support::text_response("summary"),
                ];
                responses.extend((0..4).map(|_| support::text_response("ok")));
                let fixture = support::TestFixture::new_with_responses(responses).await;
                let turn = |input: Value, previous: Option<String>| {
                    let tools = if searches {
                        json!([call.tool, search])
                    } else {
                        json!([call.tool])
                    };
                    let mut request = request(false, &tools);
                    request.multi_agent = serde_json::from_value(json!({"enabled": multi_agent})).unwrap();
                    request.input = serde_json::from_value(input).unwrap();
                    request.previous_response_id = previous;
                    request
                };
                let user = json!({"role": "user", "content": "Go on"});
                let (first, _) = support::run_to_end(turn(json!([user]), None), &fixture.exec_ctx).await;
                let mut compacting = if explicit {
                    turn(json!([user, {"type": "compaction_trigger"}]), Some(first.id))
                } else {
                    turn(json!([user]), Some(first.id))
                };
                if !explicit {
                    compacting.context_management = serde_json::from_value(compact_at_once.clone()).unwrap();
                }
                let (compacted, _) = support::run_to_end(compacting, &fixture.exec_ctx).await;
                assert!(output(&compacted).to_string().contains("compaction"), "{case}");
                let last_input = if answered { &call.output } else { &user };
                let answer = turn(json!([last_input]), Some(compacted.id));
                support::run_to_end(answer, &fixture.exec_ctx).await;
                let bodies = fixture.request_bodies().await;
                let model_input = bodies.last().unwrap()["input"].as_array().unwrap();
                let about_the_call = model_input.iter().filter(|item| item["call_id"] == "call_1").count();
                let expected = if answered { 2 } else { 0 };
                assert_eq!(about_the_call, expected, "{case}: {model_input:?}");
            }
        }
    }
}

#[tokio::test]
async fn a_cut_off_hosted_tool_search_loads_nothing() {
    let tools = json!([
        {"type": "tool_search"},
        {"type": "function", "name": "get_weather", "parameters": {"type": "object"}, "defer_loading": true}
    ]);
    for arguments in [r#"{"paths":["get_weather"]}"#, r#"{"paths":["get_w"#] {
        for stream in [false, true] {
            let response = cut_off_call_response(stream, "tool_search", arguments, "incomplete");
            let fixture = support::TestFixture::new_with_responses(vec![response]).await;
            let (response, _) = support::run_to_end(request(stream, &tools), &fixture.exec_ctx).await;
            let output = output(&response);
            assert_eq!(output[0]["status"], "completed", "stream {stream}: {output}");
            assert_eq!(output[1]["type"], "tool_search_output", "stream {stream}: {output}");
            assert_eq!(output[1]["tools"], json!([]), "stream {stream}: {output}");
        }
    }
}

#[tokio::test]
async fn a_finished_call_beside_a_cut_off_one_still_needs_its_output() {
    let call = |id: u8, arguments: &str, status: &str| {
        json!({"type": "function_call", "id": format!("fc_{id}"), "call_id": format!("call_{id}"),
            "name": "write_file", "arguments": arguments, "status": status})
    };
    let mut body = cut_off_response(&Value::Null);
    body["output"] = json!([call(1, "{}", "completed"), call(2, r#"{"text":"Once"#, "incomplete")]);
    let responses = vec![
        support::MockResponse::Json(body.to_string()),
        support::text_response("ok"),
    ];
    let fixture = support::TestFixture::new_with_responses(responses).await;
    let tools = json!([{"type": "function", "name": "write_file", "parameters": {"type": "object"}}]);
    let (first, _) = support::run_to_end(request(false, &tools), &fixture.exec_ctx).await;

    let mut unanswered = request(false, &tools);
    unanswered.previous_response_id = Some(first.id.clone());
    let refused = ExecuteRequest::new(unanswered, fixture.exec_ctx.clone()).run().await;
    let message = refused.err().expect("the finished call needs its output").to_string();
    assert!(message.contains("call_1"), "{message}");

    let mut answered = request(false, &tools);
    answered.previous_response_id = Some(first.id);
    let answer = json!([{"type": "function_call_output", "call_id": "call_1", "output": "ok"}]);
    answered.input = serde_json::from_value(answer).unwrap();
    let (response, _) = support::run_to_end(answered, &fixture.exec_ctx).await;
    assert_eq!(output(&response)[0]["type"], "message");
}
