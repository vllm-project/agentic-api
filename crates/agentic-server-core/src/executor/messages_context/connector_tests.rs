//! Connector acceptance checks with a deterministic MCP protocol fixture and mock inference.
mod admission;
mod replay;
use super::*;
use crate::executor::messages_connector::{normalize_connector as normalize_typed_connector, normalize_replayed_mcp};
use crate::executor::{
    ConversationHandler, ExecutionContext, MessagesUpstream, ResponseHandler, run_messages_loop, run_messages_stream,
};
use crate::storage::{ConversationStore, ResponseStore};
use crate::tool::{
    GatewayExecutorRegistration, GatewayExecutors, McpClient, McpHandler, ToolDeclaration, ToolRegistry, ToolType,
    registry_tools,
};
use crate::types::tools::{McpApprovalMode, McpApprovalPolicy};
use futures::StreamExt;
use serde_json::{Value, json};
use std::fmt::Write as _;
use std::sync::Arc;

fn execution_context() -> ExecutionContext {
    let mut exec = ExecutionContext::new(
        ConversationHandler::new(ConversationStore::disabled()),
        ResponseHandler::new(ResponseStore::disabled()),
        Arc::new(reqwest::Client::new()),
        "http://upstream.invalid".to_owned(),
    );
    exec.gateway_executors = GatewayExecutors::default();
    exec.messages_gateway_tools = GatewayToolMap::default();
    exec.messages_upstream_server_tools = UpstreamServerTools::default();
    exec
}

fn normalize_connector(raw: &mut Value, tools: &[ToolDeclaration]) -> ExecutorResult<()> {
    let declarations = Option::<Vec<ToolParam>>::deserialize(&raw["tools"])
        .unwrap()
        .unwrap_or_default();
    normalize_typed_connector(raw, &declarations, tools)
}

fn request(stream: bool) -> Value {
    json!({"model":"test", "max_tokens":128, "stream":stream,
        "mcp_servers":[{"type":"url", "name":"counter", "url":"https://mcp.example/mcp", "authorization_token":"connector-secret"}],
        "tools":[{"type":"tool_search_tool_regex_20251119", "name":"tool_search_tool_regex"},
            {"type":"mcp_toolset", "mcp_server_name":"counter", "default_config":{"enabled":false},
            "configs":{"echo":{"enabled":true}, "fail":{"enabled":true, "defer_loading":true}}}],
        "messages":[{"role":"user", "content":"use echo"}]})
}

const MCP_FIXTURE: &str = r"
import sys, json
for line in sys.stdin:
    req = json.loads(line)
    if 'id' not in req:
        continue
    method = req.get('method')
    if method == 'initialize':
        result = {'protocolVersion':'2025-06-18', 'capabilities':{'tools':{}}, 'serverInfo':{'name':'fixture', 'version':'1'}}
    elif method == 'tools/list':
        result = {'tools':[{'name':name, 'description':name, 'inputSchema':{'type':'object'}} for name in ['echo','fail','disabled']]}
    elif method == 'tools/call':
        failed = req['params']['name'] == 'fail'
        result = {'content':[{'type':'text', 'text':'fixture error' if failed else 'fixture output: '+req['params']['arguments']['text']}], 'isError':failed}
    else:
        continue
    print(json.dumps({'jsonrpc':'2.0','id':req['id'],'result':result}), flush=True)
";

async fn prepare(stream: bool) -> (MessagesRequestContext, ToolRegistry) {
    prepare_fixture(request(stream)).await
}

async fn prepare_fixture(raw: Value) -> (MessagesRequestContext, ToolRegistry) {
    let mut ctx = MessagesRequestContext::from_value(raw).unwrap();
    let client = Arc::new(
        McpClient::connect_stdio(
            if cfg!(windows) { "python" } else { "python3" },
            &["-c".to_owned(), MCP_FIXTURE.to_owned()],
            None,
            None,
        )
        .await
        .unwrap(),
    );
    let handlers = McpHandler::discovered_tool_handlers("counter", client, None)
        .await
        .unwrap();
    let mut executors = GatewayExecutors::default();
    executors.insert(GatewayExecutorRegistration::Mcp {
        server_label: "counter".to_owned(),
        handlers,
    });
    let mut tools = registry_tools(
        ctx.tools(),
        &GatewayToolMap::default(),
        &UpstreamServerTools::default(),
        ctx.typed.mcp_servers.as_deref().unwrap(),
    )
    .unwrap();
    // Inject a configured fixture binding after testing the wire-to-typed conversion;
    // production request-declared connections retain the shared outbound host policy.
    for tool in &mut tools {
        if let ToolDeclaration::Mcp(param) = tool {
            assert_eq!(param.authorization.as_deref(), Some("connector-secret"));
            assert_eq!(
                param.require_approval,
                Some(McpApprovalPolicy::Mode(McpApprovalMode::Never))
            );
            param.server_url = None;
            param.authorization = None;
        }
    }
    let registry = ToolRegistry::build_with_handlers(&mut tools, &mut executors)
        .await
        .unwrap();
    normalize_connector(&mut ctx.raw, &tools).unwrap();
    (ctx, registry)
}

#[tokio::test]
async fn discovered_ownership_configuration_credentials_and_replay() {
    let (mut ctx, registry) = prepare(false).await;
    assert_eq!(registry.lookup("mcp__counter__echo").unwrap().tool_type, ToolType::Mcp);
    assert!(registry.lookup("mcp__counter__disabled").is_none());
    assert_eq!(ctx.raw["tools"].as_array().unwrap().len(), 3);
    let deferred = ctx.raw["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|tool| tool["name"].as_str().unwrap().starts_with("mcp__"))
        .find(|t| t["name"] == "mcp__counter__fail")
        .unwrap();
    assert_eq!(deferred["defer_loading"], true);
    assert!(!ctx.upstream_body().unwrap().contains("connector-secret"));
    assert!(!format!("{ctx:?}").contains("connector-secret"));
    assert!(
        !format!(
            "{:?}",
            ParsedMessagesRequest::parse(&serde_json::to_vec(&request(false)).unwrap()).unwrap()
        )
        .contains("connector-secret")
    );
    let normalized_tools = ctx.raw["tools"].clone();
    ctx.raw = request(false);
    ctx.raw["messages"] = json!([{"role":"assistant", "content":[
        {"type":"mcp_tool_use", "id":"call", "server_name":"counter", "name":"echo", "input":{"text":"hello"}},
        {"type":"mcp_tool_result", "tool_use_id":"call", "is_error":false, "content":[{"type":"text", "text":"hello"}]},
        {"type":"text", "text":"done", "cache_control":{"type":"ephemeral"}}
    ]}]);
    // Replay lowering uses the same normalized tools and preserves extension fields.
    let mut tools = registry_tools(
        ctx.tools(),
        &GatewayToolMap::default(),
        &UpstreamServerTools::default(),
        ctx.typed.mcp_servers.as_deref().unwrap(),
    )
    .unwrap();
    if let ToolDeclaration::Mcp(param) = &mut tools[0] {
        param.discovered_tools = normalized_tools
            .as_array()
            .unwrap()
            .iter()
            .filter(|tool| tool["name"].as_str().unwrap().starts_with("mcp__"))
            .map(|tool| crate::types::tools::McpDiscoveredToolParam {
                server_label: "counter".to_owned(),
                tool_name: tool["name"]
                    .as_str()
                    .unwrap()
                    .trim_start_matches("mcp__counter__")
                    .to_owned(),
                internal_name: tool["name"].as_str().unwrap().to_owned(),
                tool: serde_json::from_value(json!({"name":"echo", "inputSchema":{"type":"object"}})).unwrap(),
            })
            .collect();
    }
    normalize_connector(&mut ctx.raw, &tools).unwrap();
    normalize_replayed_mcp(&mut ctx.raw, &registry).unwrap();
    assert_eq!(ctx.raw["messages"][0]["content"][0]["type"], "tool_use");
    assert_eq!(ctx.raw["messages"][0]["content"][0]["name"], "mcp__counter__echo");
    assert_eq!(
        ctx.raw["messages"][2]["content"][0]["cache_control"]["type"],
        "ephemeral"
    );
    assert_eq!(ctx.raw["messages"][1]["role"], "user");
    assert_eq!(ctx.raw["messages"][1]["content"][0]["type"], "tool_result");
    assert_eq!(ctx.raw["messages"][1]["content"][0]["tool_use_id"], "call");
}

async fn inference_fixture(
    stream: bool,
    failed: bool,
    mixed: bool,
) -> (
    ExecutionContext,
    Arc<tokio::sync::Mutex<Vec<Value>>>,
    tokio::task::JoinHandle<()>,
) {
    let requests = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let capture = Arc::clone(&requests);
    let app = axum::Router::new().route("/v1/messages", axum::routing::post(move |axum::Json(body):axum::Json<Value>| {
        let capture = Arc::clone(&capture);
        async move {
            let mut requests = capture.lock().await;
            let round = requests.len();
            requests.push(body);
            drop(requests);
            let mut content = if round == 0 { vec![json!({"type":"tool_use", "id":"call", "name":if failed {"mcp__counter__fail"} else {"mcp__counter__echo"}, "input":{"text":"hello"}})] }
                else { vec![json!({"type":"text", "text":"done"})] };
            if failed && round == 0 {
                content.splice(0..0, [
                    json!({"type":"server_tool_use", "id":"search", "name":"tool_search_tool_regex", "input":{"pattern":"fail"}}),
                    json!({"type":"tool_search_tool_result", "tool_use_id":"search", "content":{"type":"tool_search_tool_search_result", "tool_references":[{"type":"tool_reference", "tool_name":"mcp__counter__fail"}]}}),
                ]);
            }
            if mixed && round == 0 { content.push(json!({"type":"tool_use", "id":"client", "name":"client_echo", "input":{}})); }
            let stop = if round == 0 { "tool_use" } else { "end_turn" };
            if stream {
                let mut events = vec![json!({"type":"message_start", "message":{"id":"msg", "content":[], "usage":{"input_tokens":2}}})];
                for (index, block) in content.into_iter().enumerate() {
                    let mut start = block.clone();
                    let streamed_input = failed && matches!(block["type"].as_str(), Some("tool_use" | "server_tool_use"));
                    if streamed_input { start["input"] = json!({}); }
                    events.push(json!({"type":"content_block_start", "index":index, "content_block":start}));
                    if streamed_input {
                        let arguments = block["input"].to_string();
                        let (left, right) = arguments.split_at(arguments.len() / 2);
                        for partial in [left, right] {
                            events.push(json!({"type":"content_block_delta", "index":index, "delta":{"type":"input_json_delta", "partial_json":partial}}));
                        }
                    }
                    events.push(json!({"type":"content_block_stop", "index":index}));
                }
                events.push(json!({"type":"message_delta", "delta":{"stop_reason":stop}, "usage":{"output_tokens":3}}));
                events.push(json!({"type":"message_stop"}));
                let mut body = String::new();
                for event in &events { write!(body, "data: {event}\n\n").unwrap(); }
                axum::response::IntoResponse::into_response(([ (http::header::CONTENT_TYPE, "text/event-stream") ], body))
            } else {
                axum::response::IntoResponse::into_response(axum::Json(json!({"type":"message", "role":"assistant", "content":content, "stop_reason":stop, "usage":{"input_tokens":2,"output_tokens":3}})))
            }
        }
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let exec = ExecutionContext::new(
        ConversationHandler::new(ConversationStore::disabled()),
        ResponseHandler::new(ResponseStore::disabled()),
        Arc::new(reqwest::Client::new()),
        format!("http://{address}"),
    );
    (exec, requests, task)
}

#[tokio::test]
async fn mcp_calls_and_errors_use_the_same_loop_in_both_response_modes() {
    for stream in [false, true] {
        for failed in [false, true] {
            for mixed in [false, true] {
                let (ctx, registry) = prepare(stream).await;
                let (exec, requests, task) = inference_fixture(stream, failed, mixed).await;
                let upstream = MessagesUpstream::new(&exec.llm_base_url, None, http::HeaderMap::new());
                let content = if stream {
                    let response = run_messages_stream(ctx, Arc::new(registry), Arc::new(exec), upstream)
                        .await
                        .unwrap();
                    let frames = response.body.collect::<Vec<_>>().await.join("");
                    assert_eq!(frames.matches("event: message_start").count(), 1);
                    assert_eq!(frames.matches("event: message_stop").count(), 1);
                    let events = frames
                        .lines()
                        .filter_map(|line| line.strip_prefix("data: "))
                        .map(|data| serde_json::from_str::<Value>(data).unwrap())
                        .collect::<Vec<_>>();
                    let indices = events
                        .iter()
                        .filter(|event| event["type"] == "content_block_start")
                        .map(|event| event["index"].as_u64().unwrap())
                        .collect::<Vec<_>>();
                    assert_eq!(indices, (0..indices.len() as u64).collect::<Vec<_>>());
                    let terminal = events.iter().find(|event| event["type"] == "message_delta").unwrap();
                    assert_eq!(terminal["usage"]["output_tokens"], if mixed { 3 } else { 6 });
                    events
                        .iter()
                        .filter(|event| event["type"] == "content_block_start")
                        .map(|event| event["content_block"].clone())
                        .collect::<Vec<_>>()
                } else {
                    let response = run_messages_loop(ctx, &registry, &exec, &upstream).await.unwrap();
                    assert_eq!(response.body["usage"]["output_tokens"], if mixed { 3 } else { 6 });
                    response.body["content"].as_array().unwrap().clone()
                };
                let call = content.iter().find(|block| block["type"] == "mcp_tool_use").unwrap();
                assert_eq!(call["id"], "call");
                assert_eq!(call["server_name"], "counter");
                assert_eq!(call["name"], if failed { "fail" } else { "echo" });
                if mixed {
                    assert!(!content.iter().any(|block| block["type"] == "mcp_tool_result"));
                    assert_eq!(requests.lock().await.len(), 1);
                    task.abort();
                    let _ = task.await;
                    continue;
                }
                let result = content.iter().find(|block| block["type"] == "mcp_tool_result").unwrap();
                assert_eq!(result["tool_use_id"], "call");
                assert_eq!(result["is_error"], failed, "stream={stream}, result={result}");
                assert_eq!(result["content"][0]["type"], "text");
                assert!(result["content"][0]["text"].as_str().unwrap().contains(if failed {
                    "fixture error"
                } else {
                    "fixture output: hello"
                }));
                let requests = requests.lock().await;
                assert_eq!(requests.len(), if mixed { 1 } else { 2 });
                if !mixed {
                    assert_eq!(requests[1]["messages"][2]["content"][0]["tool_use_id"], "call");
                    if failed {
                        assert_eq!(requests[1]["messages"][1]["content"][0]["type"], "server_tool_use");
                        assert_eq!(requests[1]["messages"][1]["content"][0]["input"]["pattern"], "fail");
                        assert_eq!(
                            requests[1]["messages"][1]["content"][1]["content"]["tool_references"][0]["tool_name"],
                            "mcp__counter__fail"
                        );
                    }
                }
                drop(requests);
                task.abort();
                let _ = task.await;
            }
        }
    }
}
