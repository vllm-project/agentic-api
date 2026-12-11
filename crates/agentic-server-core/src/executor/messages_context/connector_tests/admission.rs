//! Local preparation, routing, and shared discovery admission.
use super::*;
use crate::executor::gateway::MAX_CONCURRENT_MATERIALIZATIONS;
use crate::tool::mcp::McpDiscoveredHandler;
use crate::types::tools::McpDiscoveredToolParam;

#[test]
fn connector_mode_admission_preserves_provider_ownership() {
    let server = json!([{"type":"url", "name":"counter", "url":"https://mcp.example/mcp"}]);
    let toolset = json!([{"type":"mcp_toolset", "mcp_server_name":"counter"}]);
    let history = json!([{"role":"assistant", "content":[
        {"type":"mcp_tool_use", "id":"prior", "name":"echo", "server_name":"counter", "input":{}},
        {"type":"mcp_tool_result", "tool_use_id":"prior", "content":"prior"}
    ]}]);
    let gateway_map = GatewayToolMap::default();
    let upstream = UpstreamServerTools::default();
    for (servers, tools, expected) in [
        (Some(server.clone()), Some(toolset.clone()), Some(ConnectorMode::Local)),
        (Some(json!([])), Some(toolset), Some(ConnectorMode::Local)),
        (Some(server), None, None),
        (Some(json!([])), None, Some(ConnectorMode::ReplayOnly)),
        (Some(json!([{"type":"future-provider-connector"}])), None, None),
        (Some(Value::Null), None, Some(ConnectorMode::ReplayOnly)),
        (None, None, Some(ConnectorMode::ReplayOnly)),
    ] {
        let mut request = json!({"model":"test", "max_tokens":128, "messages":history});
        let fields = request.as_object_mut().unwrap();
        if let Some(servers) = servers {
            fields.insert("mcp_servers".to_owned(), servers);
        }
        if let Some(tools) = tools {
            fields.insert("tools".to_owned(), tools);
        }
        let generation = decode_body(&request)
            .parse_for_gateway(&gateway_map, &upstream)
            .unwrap();
        assert_eq!(generation.map(|parsed| parsed.connector_mode), expected, "{request}");
        request.as_object_mut().unwrap().remove("max_tokens");
        let count = decode_body(&request).parse_count_tokens(&upstream).unwrap();
        assert_eq!(count.map(|parsed| parsed.connector_mode), expected, "{request}");
    }

    let malformed = json!({"model":"test", "max_tokens":128, "messages":[],
        "mcp_servers":[{"type":"future-provider-connector"}], "tools":[{"type":"mcp_toolset"}]});
    let body = serde_json::to_vec(&malformed).unwrap();
    assert!(
        DecodedMessagesBody::new(&body)
            .parse_for_gateway(&gateway_map, &upstream)
            .is_err()
    );
    assert!(DecodedMessagesBody::new(&body).parse_count_tokens(&upstream).is_err());
}

#[tokio::test]
async fn opaque_upstream_rounds_can_continue_but_cannot_seed_a_thread() {
    use crate::types::messages::thread::MESSAGE_THREADS_BETA;
    let pool = crate::storage::create_pool_with_schema(Some("sqlite::memory:"))
        .await
        .unwrap();
    let store = MessagesThreadStore::new(Arc::clone(&pool));
    let create =
        br#"{"model":"m","max_tokens":16,"messages":[{"role":"user","content":"hi"}],"thread":{"type":"create"}}"#;
    let opaque = json!({"type":"text","text":"proof","citations":[{}]});
    for retention in [
        ThreadRetention::Discard,
        ThreadRetention::Ready,
        ThreadRetention::Paused,
    ] {
        let mut ctx = store
            .prepare(
                ParsedMessagesRequest::parse(create).unwrap(),
                store.owner(&[b"alice"]),
                vec![MESSAGE_THREADS_BETA.to_owned()],
            )
            .await
            .unwrap()
            .into_context(&UpstreamServerTools::default())
            .unwrap();
        ctx.append_round(std::slice::from_ref(&opaque), vec![]);
        assert_eq!(upstream_json(&ctx)["messages"][1]["content"][0], opaque);
        let result = ctx.complete_thread(&json!([]), retention).await;
        if retention == ThreadRetention::Discard {
            result.unwrap();
        } else {
            assert!(matches!(result, Err(ExecutorError::UpstreamProtocol(_))));
        }
    }
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM message_threads")
        .fetch_one(pool.as_ref())
        .await
        .unwrap();
    assert_eq!(count, 0);
}

#[tokio::test]
async fn proxy_replay_preserves_provider_history_and_only_expands_our_native_tool() {
    let exec = execution_context().await;
    let id = "srvtoolu_gw_search";
    let supported = json!({"role":"user","content":[{"type":"provider_block","extension":[1,null]}]});
    let unmodeled = json!({"role":"provider_role","content":{"data":[1,null]},"extension":false});
    for (prior, other_block) in [
        (&supported, json!({"type":"text","text":"search"})),
        (&unmodeled, json!({"type":"text","text":"search"})),
        (&supported, json!({"type":"thinking","thinking":{"provider":[3,4]}})),
    ] {
        let raw = json!({"model":"m","max_tokens":1,"vendor_option":{"x":null},"messages":[
            prior, {"role":"assistant","content":[
                other_block, {"type":"server_tool_use","id":id,"name":"web_search","input":{"query":"rust"}},
                {"type":"web_search_tool_result","tool_use_id":id,"content":[]}
            ]}
        ]});
        let mut body = decode_body(&raw);
        assert!(
            body.parse_for_gateway(&GatewayToolMap::default(), &UpstreamServerTools::default())
                .unwrap()
                .is_none()
        );
        let bytes = body.replay_for_proxy(&exec).unwrap().expect("replayed body");
        let forwarded: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(forwarded["vendor_option"], raw["vendor_option"]);
        assert_eq!(&forwarded["messages"][0], prior);
        assert_eq!(forwarded["messages"][1]["content"][0], other_block);
        assert_eq!(forwarded["messages"][1]["content"][1]["type"], "tool_use");
        assert_eq!(forwarded["messages"][2]["content"][0]["tool_use_id"], "search");
    }
    for content in [None, Some(Value::Null)] {
        let mut result = json!({"type":"web_search_tool_result", "tool_use_id": id});
        if let Some(content) = content {
            result["content"] = content;
        }
        let detail =
            serde_json::from_value::<crate::types::messages::ServerToolResultBlock>(result.clone()).unwrap_err();
        let raw = json!({"model":"m","max_tokens":1, "messages":[{"role":"assistant", "content":[result]}]});
        let mut body = decode_body(&raw);
        assert!(
            body.parse_for_gateway(&GatewayToolMap::default(), &UpstreamServerTools::default())
                .unwrap()
                .is_none()
        );
        let error = body.replay_for_proxy(&exec).unwrap_err();
        assert!(
            error
                .to_string()
                .contains(&format!("invalid gateway web_search_tool_result block: {detail}"))
        );
    }
}

#[tokio::test]
async fn count_tokens_preserves_provider_owned_mcp_when_rewriting_a_native_tool() {
    let raw = json!({"model":"test", "mcp_servers":[{"type":"future-provider-connector"}],
    "tools":[{"type":"web_search_20250305", "name":"web_search"}], "messages":[
        {"role":"assistant", "content":[
            {"type":"mcp_tool_use", "id":"prior", "name":"echo", "server_name":"counter", "input":{}},
            {"type":"mcp_tool_result", "tool_use_id":"prior", "content":"prior"}
        ]}
    ]});
    let normalized = crate::executor::prepare_messages_count_tokens(decode_body(&raw), &execution_context().await)
        .await
        .unwrap()
        .unwrap();
    let normalized: Value = serde_json::from_slice(&normalized).unwrap();
    assert_eq!(normalized["mcp_servers"], raw["mcp_servers"]);
    assert_eq!(normalized["messages"], raw["messages"]);
    assert_eq!(normalized["tools"][0]["name"], "web_search");
    assert!(normalized["tools"][0].get("type").is_none());
}

#[tokio::test]
async fn upstream_native_tools_stay_opaque_when_mcp_history_needs_replay() {
    let upstream = UpstreamServerTools::parse("web_search_20250305,web_fetch_20250910").unwrap();
    let map = GatewayToolMap::default();
    let mut raw = json!({"model":"test", "max_tokens":128,
        "tools":[
            {"type":"web_search_20250305", "name":"web_search", "allowed_domains":["example.com"], "provider_extension":true},
            {"type":"web_fetch_20250910", "name":"web_fetch", "max_content_tokens":128}
        ],
        "messages":[{"role":"assistant", "content":[
            {"type":"mcp_tool_use", "id":"old", "server_name":"counter", "name":"echo", "input":{"text":"hello"}},
            {"type":"mcp_tool_result", "tool_use_id":"old", "is_error":false, "content":"hello"}
        ]}, {"role":"user", "content":"continue"}]});
    let expected_tools = raw["tools"].clone();
    let parsed = decode_body(&raw).parse_for_gateway(&map, &upstream).unwrap().unwrap();
    let mut ctx = MessagesRequestContext::new(parsed, &upstream).unwrap();
    let mut exec = execution_context().await;
    exec.messages.upstream_server_tools = upstream.clone();
    let registry = ctx.prepare_registry(&exec).await.unwrap();
    assert!(registry.is_empty());
    assert!(ctx.native.tool("web_search").is_none());
    assert!(ctx.native.tool("web_fetch").is_none());
    assert_eq!(ctx.input.options["tools"], expected_tools);
    ctx.replay_server_tool_blocks(&MessagesResultKey::from_secret(&[7; 32]).unwrap(), &registry)
        .unwrap();
    assert_eq!(upstream_json(&ctx)["messages"][0]["content"][0]["type"], "tool_use");
    assert_eq!(upstream_json(&ctx)["messages"][1]["content"][0]["type"], "tool_result");

    raw.as_object_mut().unwrap().remove("max_tokens");
    let normalized = crate::executor::prepare_messages_count_tokens(decode_body(&raw), &exec)
        .await
        .unwrap()
        .unwrap();
    let normalized: Value = serde_json::from_slice(&normalized).unwrap();
    assert_eq!(normalized["tools"], expected_tools);
    assert!(normalized.get("max_tokens").is_none());
    assert_eq!(normalized["messages"][0]["content"][0]["type"], "tool_use");
    assert_eq!(normalized["messages"][1]["content"][0]["type"], "tool_result");
}

#[tokio::test]
async fn routing_and_count_tokens_keep_connector_validation_local() {
    let map = GatewayToolMap::default();
    let count_body = json!({"model":"test", "messages":[], "mcp_servers":[], "tools":[], "extension":true});
    let normalized =
        crate::executor::prepare_messages_count_tokens(decode_body(&count_body), &execution_context().await)
            .await
            .unwrap();
    assert!(
        normalized.is_none(),
        "legacy connector configuration stays byte-preserving"
    );
    let mut raw = request(false);
    assert!(
        decode_body(&raw)
            .parse_for_gateway(&map, &UpstreamServerTools::default())
            .unwrap()
            .is_some()
    );
    raw["tool_choice"] = json!({"type":"tool"});
    assert!(
        decode_body(&raw)
            .parse_for_gateway(&map, &UpstreamServerTools::default())
            .is_err()
    );
    raw = request(false);
    raw["mcp_servers"] = json!([{"type":"url", "url":"https://mcp.example", "name":"unused"}]);
    assert!(
        crate::executor::prepare_messages_count_tokens(decode_body(&raw), &execution_context().await)
            .await
            .is_err()
    );
    let mut ctx = messages_context(request(false)).unwrap();
    let error = ctx.prepare_registry(&execution_context().await).await.unwrap_err();
    assert!(!error.to_string().contains("connector-secret"));
    assert!(error.to_string().contains("no valid request-declared configuration"));
}

#[tokio::test]
async fn token_counting_replays_pending_history_without_execution_admission() {
    let raw = json!({"model":"test", "tools":null, "mcp_servers":null, "opaque":{"provider":true}, "messages":[
        {"role":"assistant", "provider_message":true, "content":[
            {"type":"mcp_tool_use", "id":"pending", "server_name":"old", "name":"echo", "input":{"text":"hello"}},
            {"type":"tool_use", "id":"client", "name":"client_echo", "input":{}}
        ]}
    ]});
    let body = crate::executor::prepare_messages_count_tokens(decode_body(&raw), &execution_context().await)
        .await
        .unwrap()
        .unwrap();
    let normalized: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(normalized["tools"], Value::Null);
    assert_eq!(normalized["opaque"], raw["opaque"]);
    assert_eq!(normalized["messages"][0]["provider_message"], true);
    assert_eq!(normalized["messages"][0]["content"][0]["type"], "tool_use");
    assert_eq!(
        normalized["messages"][0]["content"][1],
        raw["messages"][0]["content"][1]
    );
    assert!(normalized.get("max_tokens").is_none());
}

#[tokio::test]
async fn preparation_waits_for_shared_materialization_capacity() {
    for count_tokens in [false, true] {
        let mut exec = execution_context().await;
        exec.gateway_executors.insert(GatewayExecutorRegistration::Mcp {
            server_label: "counter".to_owned(),
            handlers: vec![McpDiscoveredHandler {
                param: McpDiscoveredToolParam {
                    server_label: "counter".to_owned(),
                    tool_name: "echo".to_owned(),
                    internal_name: "mcp__counter__echo".to_owned(),
                    tool: serde_json::from_value(json!({"name":"echo", "inputSchema":{"type":"object"}})).unwrap(),
                },
                handler: Arc::new(McpHandler::discovered_tool_spec_only()),
            }],
        });
        let mut permits = Vec::new();
        for _ in 0..MAX_CONCURRENT_MATERIALIZATIONS {
            permits.push(exec.gateway_scheduler_policy.acquire_materialization_permit().await);
        }
        let mut raw = request(false);
        if count_tokens {
            raw.as_object_mut().unwrap().remove("max_tokens");
        }
        let body = serde_json::to_vec(&raw).unwrap();
        let mut prepared = Box::pin(async {
            if count_tokens {
                crate::executor::prepare_messages_count_tokens(DecodedMessagesBody::new(&body), &exec)
                    .await
                    .map(|_| ())
            } else {
                messages_context(raw).unwrap().prepare_registry(&exec).await.map(|_| ())
            }
        });
        assert!(futures::poll!(prepared.as_mut()).is_pending());
        drop(permits.pop());
        let error = prepared.await.unwrap_err();
        assert!(error.to_string().contains("configured"), "{error}");
        assert!(!error.to_string().contains("connector-secret"));
    }
}

#[tokio::test]
async fn discovery_failure_stops_messages_and_count_tokens_before_inference() {
    let mut raw = request(false);
    raw["mcp_servers"][0]["url"] = json!("https://127.0.0.1:1/mcp");
    let mut ctx = messages_context(raw.clone()).unwrap();
    let error = ctx.prepare_registry(&execution_context().await).await.unwrap_err();
    assert!(error.to_string().contains("MCP connector discovery failed"));
    assert!(!error.to_string().contains("connector-secret"));
    let error = crate::executor::prepare_messages_count_tokens(decode_body(&raw), &execution_context().await)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("MCP connector discovery failed"));
    assert!(!error.to_string().contains("connector-secret"));
}
