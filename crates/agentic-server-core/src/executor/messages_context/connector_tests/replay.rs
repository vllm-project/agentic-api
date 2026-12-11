//! Completed history and declaration projection with synthetic fixtures.
use super::*;
use crate::executor::messages_connector::pending_mcp_calls;
use crate::executor::messages_server_tools::{ClientToolResult, NativeServerTools};
use crate::types::messages::content::KnownContentBlock;
use crate::types::messages::parameters::McpServer;

#[tokio::test]
async fn disabled_tools_replay_without_becoming_executable() {
    let mut raw = request(false);
    raw["tools"][1]["configs"].as_object_mut().unwrap().remove("echo");
    raw["messages"] = json!([{"role":"assistant", "content":[
        {"type":"server_tool_use", "id":"search", "name":"tool_search_tool_regex", "input":{"pattern":"echo"}},
        {"type":"tool_search_tool_result", "tool_use_id":"search", "content":{"type":"tool_search_tool_search_result", "tool_references":[
            {"type":"tool_reference", "tool_name":"mcp__counter__echo"},
            {"type":"tool_reference", "tool_name":"mcp__counter__fail"}
        ]}},
        {"type":"mcp_tool_use", "id":"old", "server_name":"counter", "name":"echo", "input":{"text":"prior"}},
        {"type":"mcp_tool_result", "tool_use_id":"old", "content":[{"type":"text", "text":"prior output"}]}
    ]}]);
    let (mut ctx, registry) = prepare_fixture(raw.clone()).await;
    let key = MessagesResultKey::from_secret(&[7; 32]).unwrap();
    ctx.replay_server_tool_blocks(&key, &registry).unwrap();
    assert!(registry.lookup("mcp__counter__echo").is_none());
    assert!(registry.mcp_tool("mcp__counter__echo").is_none());
    assert_eq!(
        upstream_json(&ctx)["messages"][0]["content"][2]["name"],
        "mcp__counter__echo"
    );
    assert_eq!(
        upstream_json(&ctx)["messages"][0]["content"][1]["content"]["tool_references"],
        json!([
            {"type":"tool_reference", "tool_name":"mcp__counter__fail"}
        ])
    );
    assert_eq!(upstream_json(&ctx)["messages"][1]["content"][0]["type"], "tool_result");
    assert!(
        !ctx.input.options["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["name"] == "mcp__counter__echo")
    );

    raw.as_object_mut().unwrap().remove("mcp_servers");
    raw.as_object_mut().unwrap().remove("tools");
    let body = serde_json::to_vec(&raw).unwrap();
    let map = GatewayToolMap::default();
    let parsed = DecodedMessagesBody::new(&body)
        .parse_for_gateway(&map, &UpstreamServerTools::default())
        .unwrap()
        .unwrap();
    let mut ctx = MessagesRequestContext::new(parsed, &UpstreamServerTools::default()).unwrap();
    let registry = ctx.prepare_registry(&execution_context().await).await.unwrap();
    ctx.replay_server_tool_blocks(&key, &registry).unwrap();
    assert!(registry.is_empty());
    assert_eq!(upstream_json(&ctx)["messages"][0]["content"][2]["type"], "tool_use");
    assert_eq!(
        upstream_json(&ctx)["messages"][0]["content"][1]["content"]["tool_references"],
        json!([])
    );
    raw.as_object_mut().unwrap().remove("max_tokens");
    let count = crate::executor::prepare_messages_count_tokens(decode_body(&raw), &execution_context().await)
        .await
        .unwrap()
        .unwrap();
    let count: Value = serde_json::from_slice(&count).unwrap();
    assert_eq!(count["messages"][1]["content"][0]["tool_use_id"], "old");
}

#[tokio::test]
async fn parallel_calls_project_before_results_and_replay_in_order() {
    let (_, registry) = prepare(false).await;
    assert!(
        NativeServerTools::default()
            .client_tool_use(
                &json!({"type":"server_tool_use", "id":"search", "name":"mcp__counter__echo", "input":{}}),
                &registry,
                false,
            )
            .is_none()
    );
    let calls = vec![
        json!({"type":"tool_use", "id":"a", "name":"mcp__counter__echo", "input":{}}),
        json!({"type":"tool_use", "id":"b", "name":"mcp__counter__echo", "input":{}}),
    ];
    let results = [
        GatewayToolResult::new("a", "first".to_owned(), false),
        GatewayToolResult::new("b", "second".to_owned(), false),
    ];
    let results = results
        .iter()
        .map(|result| ClientToolResult::Mcp(KnownContentBlock::mcp_tool_result(result)))
        .collect::<Vec<_>>();
    let projected = NativeServerTools::default()
        .executed_round(&calls, &registry, &GatewayToolMap::default(), &results)
        .unwrap();
    assert_eq!(projected[0]["id"], "a");
    assert_eq!(projected[1]["id"], "b");
    assert_eq!(projected[2]["tool_use_id"], "a");
    assert_eq!(projected[3]["tool_use_id"], "b");
    let mut raw = json!({"tools":[], "messages":[{"role":"assistant", "content":projected}]});
    let mut history: Vec<MessageParam> = serde_json::from_value(raw["messages"].take()).unwrap();
    normalize_replayed_mcp(&mut history, raw["tools"].as_array(), &registry).unwrap();
    raw["messages"] = serde_json::to_value(history).unwrap();
    assert_eq!(raw["messages"].as_array().unwrap().len(), 2);
    assert_eq!(raw["messages"][0]["content"].as_array().unwrap().len(), 2);
    assert_eq!(raw["messages"][1]["role"], "user");
    assert_eq!(raw["messages"][1]["content"][1]["tool_use_id"], "b");
}

#[tokio::test]
async fn historical_names_reuse_shared_collision_handling_without_execution_grants() {
    let (_, registry) = prepare(false).await;
    let mut raw = json!({"messages":[{"role":"assistant", "content":[
        {"type":"mcp_tool_use", "id":"a", "server_name":"counter", "name":"echo.", "input":{}},
        {"type":"mcp_tool_use", "id":"b", "server_name":"counter", "name":"echo_", "input":{}},
        {"type":"mcp_tool_use", "id":"c", "server_name":"counter", "name":"echo.", "input":{}},
        {"type":"mcp_tool_use", "id":"d", "server_name":"counter", "name":"echo", "input":{}}
    ]}]});
    let mut history: Vec<MessageParam> = serde_json::from_value(raw["messages"].take()).unwrap();
    normalize_replayed_mcp(&mut history, raw["tools"].as_array(), &registry).unwrap();
    raw["messages"] = serde_json::to_value(history).unwrap();
    let blocks = raw["messages"][0]["content"].as_array().unwrap();
    assert_eq!(blocks[0]["name"], blocks[2]["name"]);
    assert_ne!(blocks[0]["name"], blocks[1]["name"]);
    assert_eq!(blocks[3]["name"], "mcp__counter__echo");
    assert!(!registry.is_gateway_owned_name(blocks[0]["name"].as_str().unwrap()));
}

#[tokio::test]
async fn connector_cache_boundaries_preserve_tool_order() {
    let mut raw = request(false);
    raw["tools"] = json!([
        {"name":"before", "input_schema":{"type":"object"}},
        {"type":"mcp_toolset", "mcp_server_name":"counter", "cache_control":{"type":"ephemeral","ttl":"1h"}},
        {"name":"after", "input_schema":{"type":"object"}, "cache_control":{"type":"ephemeral"}}
    ]);
    let (ctx, _) = prepare_fixture(raw).await;
    let tools = ctx.input.options["tools"].as_array().unwrap();
    assert_eq!(
        tools
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect::<Vec<_>>(),
        [
            "before",
            "mcp__counter__echo",
            "mcp__counter__fail",
            "mcp__counter__disabled",
            "after"
        ]
    );
    assert!(tools[1].get("cache_control").is_none());
    assert!(tools[2].get("cache_control").is_none());
    assert_eq!(tools[3]["cache_control"], json!({"type":"ephemeral","ttl":"1h"}));
    assert_eq!(tools[4]["cache_control"], json!({"type":"ephemeral"}));
}

#[test]
fn empty_toolset_cache_boundary_is_rejected_instead_of_lost() {
    let mut raw = json!({"mcp_servers":[], "tools":[
        {"name":"client", "input_schema":{"type":"object"}},
        {"type":"mcp_toolset", "mcp_server_name":"s", "cache_control":{"type":"ephemeral"}}
    ]});
    let declarations = registry_tools(
        Some(&vec![serde_json::from_value(raw["tools"][1].clone()).unwrap()]),
        &GatewayToolMap::default(),
        &UpstreamServerTools::default(),
        &[serde_json::from_value(json!({"type":"url", "name":"s", "url":"https://example.com/mcp"})).unwrap()],
    )
    .unwrap();
    let error = normalize_connector(&mut raw, &declarations).unwrap_err();
    assert!(error.to_string().contains("empty MCP toolset"));
    raw["tools"] = json!([{ "type":"mcp_toolset", "mcp_server_name":"s" }]);
    normalize_connector(&mut raw, &declarations).unwrap();
    assert_eq!(raw["tools"], json!([]));
}

#[test]
fn hosted_search_optional_defer_loading_retains_null_semantics() {
    for flag in [Value::Null, json!(false), json!(true), json!("false")] {
        let mut raw = json!({"mcp_servers":[{"type":"url", "name":"s", "url":"https://example.com/mcp"}], "tools":[
            {"type":"tool_search_tool_regex_20251119", "name":"tool_search_tool_regex", "defer_loading":flag},
            {"type":"mcp_toolset", "mcp_server_name":"s"}
        ]});
        let declarations = MessagesToolDeclarations::deserialize(&raw).unwrap();
        let tools = registry_tools(
            declarations.tools.as_ref(),
            &GatewayToolMap::default(),
            &UpstreamServerTools::default(),
            &Vec::<McpServer>::deserialize(&raw["mcp_servers"]).unwrap(),
        )
        .unwrap();
        let result = normalize_connector(&mut raw, &tools);
        assert_eq!(result.is_ok(), flag.is_null() || flag == false);
    }
}

#[tokio::test]
async fn declaration_normalization_does_not_split_combined_server_tool_history() {
    let history = json!([{"role":"assistant", "content":[
        {"type":"server_tool_use", "id":"srvtoolu_gw_search", "name":"web_search", "input":{"query":"rust"}},
        {"type":"mcp_tool_use", "id":"mcp", "name":"echo", "server_name":"s", "input":{"text":"ok"}},
        {"type":"web_search_tool_result", "tool_use_id":"srvtoolu_gw_search", "content":[]},
        {"type":"mcp_tool_result", "tool_use_id":"mcp", "is_error":false, "content":[{"type":"text","text":"ok"}]}
    ]}]);
    let mut raw = request(false);
    raw["messages"] = history.clone();
    let (ctx, _) = prepare_fixture(raw).await;
    assert!(ctx.input.options.get("mcp_servers").is_none());
    assert_eq!(
        upstream_json(&ctx)["messages"],
        history,
        "native replay must see the intact assistant call/result group"
    );
}

#[tokio::test]
async fn pending_mcp_uses_the_same_gateway_alias_classification_as_live_calls() {
    let mut raw = request(false);
    raw["tools"]
        .as_array_mut()
        .unwrap()
        .push(json!({"type":"web_search_20250305", "name":"web_search"}));
    let (_, registry) = prepare_fixture(raw.clone()).await;
    raw["messages"] = json!([
        {"role":"assistant", "content":[
            {"type":"mcp_tool_use", "id":"pending", "server_name":"counter", "name":"echo", "input":{"text":"hello"}},
            {"type":"tool_use", "id":"gateway", "name":"WebSearch", "input":{"query":"rust"}},
            {"type":"tool_use", "id":"client", "name":"client_echo", "input":{}}
        ]},
        {"role":"user", "content":[{"type":"tool_result", "tool_use_id":"client", "content":"ok"}]}
    ]);
    let map = GatewayToolMap::from_pairs([("WebSearch", "web_search")]);
    let history: Vec<MessageParam> = serde_json::from_value(raw["messages"].clone()).unwrap();
    let calls = pending_mcp_calls(&history, &registry, &map).unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].id, "pending");
    assert_eq!(calls[0].name, "mcp__counter__echo");
    assert_eq!(calls[0].input.as_ref().unwrap()["text"], "hello");
}
