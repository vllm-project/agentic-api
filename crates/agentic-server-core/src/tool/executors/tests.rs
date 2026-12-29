use crate::tool::{ToolDeclaration, responses_declarations};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use super::{GatewayExecutorRegistration, GatewayExecutors, validate_mcp_approval_source};
use crate::config::ToolRuntimeConfig;
use crate::tool::mcp::McpServerEntry;
use crate::tool::mcp::approval::MCP_APPROVAL_SCOPE;
use crate::tool::mcp::{McpDiscoveredHandler, McpHandler};
use crate::tool::{GatewayExecutor, ToolError};
use crate::types::tools::{McpDiscoveredToolParam, McpToolParam, ResponsesTool};

impl GatewayExecutors {
    pub(in crate::tool) fn with_code_interpreter(executor: super::CodeInterpreterExecutor) -> Self {
        Self {
            code_interpreter: Some(Arc::new(executor)),
            ..Self::default()
        }
    }
}

fn mcp_param(value: serde_json::Value) -> McpToolParam {
    serde_json::from_value(value).unwrap()
}

fn discovered_handler(tool_name: &str) -> McpDiscoveredHandler {
    McpDiscoveredHandler {
        param: McpDiscoveredToolParam {
            server_label: "counter".to_owned(),
            tool_name: tool_name.to_owned(),
            internal_name: format!("mcp__counter__{tool_name}"),
            tool: serde_json::from_value(serde_json::json!({
                "name": tool_name,
                "inputSchema": {"type": "object"}
            }))
            .unwrap(),
        },
        handler: Arc::new(McpHandler::discovered_tool_spec_only()),
    }
}

#[tokio::test]
async fn historical_configured_mcp_schemas_stay_request_scoped() {
    let config = ToolRuntimeConfig {
        mcp_servers: HashMap::from([(
            "counter".to_owned(),
            McpServerEntry::Http {
                url: "http://127.0.0.1:1/mcp".to_owned(),
                headers: None,
                allowed_tools: Some(vec!["read".to_owned()]),
                require_approval: Some("never".to_owned()),
                description: None,
                defer_loading: None,
            },
        )]),
        ..ToolRuntimeConfig::default()
    };
    let mut executors = GatewayExecutors::from_config(Arc::new(reqwest::Client::new()), &config).unwrap();
    let param = mcp_param(serde_json::json!({"server_label":"counter"}));
    let listing = serde_json::from_value(serde_json::json!({
        "id":"mcpl_history", "server_label":"counter", "tools":[
            {"name":"read", "input_schema":{"type":"object"}},
            {"name":"delete", "input_schema":{"type":"object"}}
        ]
    }))
    .unwrap();
    let restored = executors.mcp_server_tools(&param, Some(listing)).await.unwrap();
    assert_eq!(restored.discovered_handlers.len(), 1);
    assert_eq!(restored.discovered_handlers[0].param.tool_name, "read");
    assert!(
        executors.mcp_discovered.read().await.is_empty(),
        "client history must not seed shared definitions"
    );
    let independent = executors.mcp_server_tools(&param, None).await;
    assert!(
        matches!(independent, Err(ToolError::Execution(_))),
        "independent discovery must contact the configured server"
    );
}

const CALL_COUNTING_MCP: &str = r"
import json, os, sys
for line in sys.stdin:
    request = json.loads(line)
    method = request['method']
    if method == 'initialize':
        result = {'protocolVersion': '2025-06-18', 'capabilities': {'tools': {}},
            'serverInfo': {'name': 'counter', 'version': '1'}}
    elif method == 'tools/list':
        result = {'tools': [{'name': 'increment', 'inputSchema': {'type': 'object'}}]}
    elif method == 'tools/call':
        with open(os.environ['CALLS'], 'a+') as calls:
            calls.write('x')
            calls.seek(0)
            count = len(calls.read())
        if count == 1:
            sys.exit(1)
        result = {'content': [{'type': 'text', 'text': str(count)}]}
    else:
        continue
    print(json.dumps({'jsonrpc': '2.0', 'id': request['id'], 'result': result}), flush=True)
";

#[tokio::test]
async fn configured_stdio_server_restarts_after_its_process_exits_without_repeating_the_call() {
    let directory = tempfile::tempdir().unwrap();
    let calls = directory.path().join("calls");
    let config = ToolRuntimeConfig {
        mcp_servers: HashMap::from([(
            "counter".to_owned(),
            McpServerEntry::Stdio {
                command: if cfg!(windows) { "python" } else { "python3" }.to_owned(),
                args: vec!["-c".to_owned(), CALL_COUNTING_MCP.to_owned()],
                env: Some(HashMap::from([(
                    "CALLS".to_owned(),
                    calls.to_str().unwrap().to_owned(),
                )])),
                cwd: None,
                allowed_tools: None,
                require_approval: Some("never".to_owned()),
                description: None,
                defer_loading: None,
            },
        )]),
        ..ToolRuntimeConfig::default()
    };
    let mut executors = GatewayExecutors::from_config(Arc::new(reqwest::Client::new()), &config).unwrap();
    let param = mcp_param(serde_json::json!({"server_label": "counter"}));
    let mut tools = executors.mcp_server_tools(&param, None).await.unwrap();
    let McpDiscoveredHandler { param, handler } = tools.discovered_handlers.remove(0);
    let increment = || handler.execute("call", "increment", "{}", &param);

    increment().await.expect_err("the process exits during the call");
    assert_eq!(std::fs::read_to_string(&calls).unwrap(), "x");

    // Until the client has reaped the process, calls fail without reaching a server.
    let recovered = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            if let Ok(output) = increment().await {
                break output;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("a new process must serve later calls");
    assert_eq!(recovered.output, "2");
}

#[test]
fn mcp_execution_allows_explicit_never_approval_policy() {
    let param = mcp_param(serde_json::json!({
        "server_label": "counter",
        "server_url": "http://localhost:8000/mcp",
        "require_approval": "never"
    }));

    validate_mcp_approval_source(&param, false).unwrap();
}

#[test]
fn mcp_execution_uses_configured_never_approval_policy() {
    let param = mcp_param(serde_json::json!({
        "server_label": "counter"
    }));

    validate_mcp_approval_source(&param, true).unwrap();
}

#[test]
fn mcp_execution_rejects_omitted_approval_policy() {
    let param = mcp_param(serde_json::json!({
        "server_label": "counter",
        "server_url": "http://localhost:8000/mcp"
    }));

    let error = validate_mcp_approval_source(&param, false).unwrap_err();
    assert!(error.to_string().contains("gateway configuration or the request"));
}

/// A caller without an approval step gets a `require_approval` filter accepted only when every tool the request can call
/// runs without approval, so that a gated tool never runs unapproved. A caller with one gets any filter accepted.
#[tokio::test]
async fn mcp_discovery_rejects_gated_tools_without_an_approval_step() {
    let config = ToolRuntimeConfig {
        mcp_servers: HashMap::from([(
            "counter".to_owned(),
            McpServerEntry::Http {
                url: "http://127.0.0.1:1/mcp".to_owned(),
                headers: None,
                allowed_tools: None,
                require_approval: Some("never".to_owned()),
                description: None,
                defer_loading: None,
            },
        )]),
        ..ToolRuntimeConfig::default()
    };
    let listing = || {
        serde_json::from_value(serde_json::json!({
            "id":"mcpl_history", "server_label":"counter", "tools":[
                {"name":"read", "input_schema":{"type":"object"}},
                {"name":"delete", "input_schema":{"type":"object"}}
            ]
        }))
        .unwrap()
    };
    for (param, callable) in [
        (serde_json::json!({"require_approval": "never"}), 2),
        (
            serde_json::json!({"require_approval": {"never": {"tool_names": ["read", "delete"]}}}),
            2,
        ),
        (
            serde_json::json!({"require_approval": {"never": {"tool_names": ["read"]}}, "allowed_tools": ["read"]}),
            1,
        ),
    ] {
        let mut param = param;
        param["server_label"] = serde_json::json!("counter");
        let mut executors = GatewayExecutors::from_config(Arc::new(reqwest::Client::new()), &config).unwrap();
        let tools = executors
            .mcp_server_tools(&mcp_param(param.clone()), Some(listing()))
            .await
            .unwrap_or_else(|error| panic!("{param}: {error}"));
        assert_eq!(tools.discovered_handlers.len(), callable, "{param}");
    }
    for policy in [
        serde_json::json!({"never": {"tool_names": ["read"]}}),
        serde_json::json!({"always": {"tool_names": ["delete"]}, "never": {"tool_names": ["read"]}}),
        serde_json::json!({}),
    ] {
        let mut executors = GatewayExecutors::from_config(Arc::new(reqwest::Client::new()), &config).unwrap();
        let param = mcp_param(serde_json::json!({"server_label": "counter", "require_approval": policy}));
        let Err(ToolError::Config(message)) = executors.mcp_server_tools(&param, Some(listing())).await else {
            panic!("{policy} gates a callable tool");
        };
        assert!(
            message.contains("requires approval for tool '") && message.contains(MCP_APPROVAL_SCOPE),
            "{message}"
        );
        executors.mcp_approvals = true;
        let tools = executors.mcp_server_tools(&param, Some(listing())).await.unwrap();
        assert_eq!(tools.discovered_handlers.len(), 2, "{policy}");
    }
}

/// Discovery runs the declaration's own checks, as request validation does, before it connects.
#[tokio::test]
async fn mcp_discovery_rejects_what_the_declaration_check_rejects() {
    for (param, message) in [
        (
            serde_json::json!({"server_label": "counter", "server_url": "http://localhost:8000/mcp",
                "require_approval": {"never": {"read_only": true}}}),
            "read_only is not supported",
        ),
        (
            serde_json::json!({"server_label": "counter", "connector_id": "connector_dropbox"}),
            "connector_id is not supported",
        ),
    ] {
        let mut executors = GatewayExecutors::default();
        let Err(error) = executors.mcp_server_tools(&mcp_param(param), None).await else {
            panic!("{message}");
        };
        assert!(
            matches!(&error, ToolError::Config(text) if text.contains(message)),
            "{error}"
        );
    }
}

#[test]
fn request_validation_rejects_code_interpreter_without_a_ready_executor() {
    let tools = [ToolDeclaration::from(
        serde_json::from_value::<ResponsesTool>(serde_json::json!({
            "type": "code_interpreter",
            "container": {"type": "auto"}
        }))
        .expect("valid declaration"),
    )];

    let error = GatewayExecutors::default()
        .validate_declarations(Some(&tools))
        .expect_err("an unregistered executor must fail closed");

    assert!(matches!(error, ToolError::Config(message) if message.contains("code_interpreter")));
}

fn declarations(value: serde_json::Value) -> Vec<ToolDeclaration> {
    let tools: Vec<ResponsesTool> = serde_json::from_value(value).expect("valid declarations");
    crate::tool::responses_declarations(&tools)
}

fn weather_function(extra: &serde_json::Value) -> serde_json::Value {
    let mut function = serde_json::json!({
        "type": "function",
        "name": "get_weather",
        "parameters": {"type": "object", "properties": {"city": {"type": "string"}}}
    });
    function
        .as_object_mut()
        .expect("object")
        .extend(extra.as_object().expect("object").clone());
    function
}

#[test]
fn async_is_accepted_on_function_custom_and_namespace_member_tools() {
    let raw: Vec<ResponsesTool> = serde_json::from_value(serde_json::json!([
        weather_function(&serde_json::json!({"async": true})),
        {"type": "custom", "name": "echo", "async": true},
        {
            "type": "namespace",
            "name": "weather_tools",
            "description": "Demo weather tools.",
            "tools": [weather_function(&serde_json::json!({"name": "get_forecast", "async": true}))]
        }
    ]))
    .expect("valid declarations");
    let tools = responses_declarations(&raw);

    GatewayExecutors::default()
        .validate_declarations(Some(&tools))
        .expect("async is accepted on client function, custom, and namespace member tools");
    assert!(raw.iter().all(ResponsesTool::declares_async));
}

/// Matches the recorded `OpenAI` behavior: `async` anywhere else is an unknown parameter at its
/// declared index (namespace members do not shift the index).
#[test]
fn async_on_other_tool_types_is_an_unknown_parameter_at_its_declared_index() {
    let rejected = [
        serde_json::json!({"type": "web_search", "async": true}),
        serde_json::json!({"type": "shell", "environment": {"type": "local"}, "async": true}),
        serde_json::json!({"type": "tool_search", "execution": "client", "async": true}),
        serde_json::json!({"type": "mcp", "server_label": "docs", "server_url": "https://example.test/mcp", "async": false}),
        serde_json::json!({"type": "file_search", "async": true}),
        serde_json::json!({"type": "code_interpreter", "container": {"type": "auto"}, "async": true}),
        serde_json::json!({"type": "namespace", "name": "weather_tools", "async": true, "tools": []}),
    ];
    for declaration in rejected {
        let tools = declarations(serde_json::json!([
            {
                "type": "namespace",
                "name": "first",
                "tools": [weather_function(&serde_json::json!({})), weather_function(&serde_json::json!({"name": "other"}))]
            },
            declaration.clone()
        ]));
        let error = GatewayExecutors::default()
            .validate_declarations(Some(&tools))
            .expect_err("async is rejected outside function and custom tools");
        assert!(
            matches!(&error, ToolError::UnknownParameter { param } if param == "tools[1].async"),
            "{declaration}: {error:?}"
        );
    }
}

#[test]
fn default_config_never_registers_the_operator_gated_code_interpreter() {
    let executors = GatewayExecutors::from_config(Arc::new(reqwest::Client::new()), &ToolRuntimeConfig::default())
        .expect("default tool configuration");
    assert!(executors.code_interpreter_executor().is_none());
}

#[test]
fn web_fetch_executor_follows_the_operator_switch() {
    let client = Arc::new(reqwest::Client::new());
    assert!(
        GatewayExecutors::from_config(Arc::clone(&client), &ToolRuntimeConfig::default())
            .unwrap()
            .require_web_fetch()
            .is_ok()
    );
    let Err(error) = GatewayExecutors::default().require_web_fetch() else {
        panic!("a default registry has no web_fetch executor");
    };
    assert!(matches!(&error, ToolError::Config(message) if message == super::WEB_FETCH_UNAVAILABLE));
    let enabled = GatewayExecutors::from_config(Arc::clone(&client), &ToolRuntimeConfig::default()).unwrap();
    assert!(enabled.require_web_fetch().is_ok());
    let config = ToolRuntimeConfig {
        web_fetch: crate::config::WebFetchConfig::default().with_enabled(false),
        ..ToolRuntimeConfig::default()
    };
    let disabled = GatewayExecutors::from_config(client, &config).unwrap();
    assert!(disabled.require_web_fetch().is_err());
    assert!(format!("{disabled:?}").contains("web_fetch: false"));
}

#[tokio::test]
async fn configured_mcp_server_rejects_request_connection_override() {
    let mut executors = GatewayExecutors::default();
    executors.insert(GatewayExecutorRegistration::Mcp {
        server_label: "counter".to_owned(),
        handlers: vec![discovered_handler("read")],
    });
    let param = mcp_param(serde_json::json!({
        "server_label": "counter",
        "server_url": "http://localhost:8000/mcp",
        "require_approval": "never"
    }));

    let Err(error) = executors.mcp_server_tools(&param, None).await else {
        panic!("request connection override must fail");
    };
    assert!(error.to_string().contains("configured by the gateway"));
    assert!(error.to_string().contains("omit server_url"));
}

#[tokio::test]
async fn unavailable_configured_mcp_server_does_not_block_startup() {
    let mut servers = HashMap::new();
    servers.insert(
        "unavailable".to_owned(),
        McpServerEntry::Http {
            url: "http://127.0.0.1:1/mcp".to_owned(),
            headers: None,
            allowed_tools: Some(vec!["read".to_owned()]),
            require_approval: Some("never".to_owned()),
            description: None,
            defer_loading: None,
        },
    );
    let config = ToolRuntimeConfig {
        mcp_servers: servers,
        ..ToolRuntimeConfig::default()
    };

    let executors = GatewayExecutors::from_config(Arc::new(reqwest::Client::new()), &config);

    assert!(executors.is_ok());
}

#[tokio::test]
async fn configured_allowed_tools_cannot_be_expanded_by_request() {
    let mut executors = GatewayExecutors::default();
    executors.insert(GatewayExecutorRegistration::Mcp {
        server_label: "counter".to_owned(),
        handlers: vec![discovered_handler("read")],
    });
    let param = mcp_param(serde_json::json!({
        "server_label": "counter",
        "allowed_tools": ["read", "delete"]
    }));

    let tools = executors.mcp_server_tools(&param, None).await.unwrap();

    assert_eq!(tools.discovered_handlers.len(), 1);
    assert_eq!(tools.discovered_handlers[0].param.tool_name, "read");
}

#[tokio::test]
async fn cached_mcp_server_tools_apply_request_allowed_tools_with_fresh_output_id() {
    let mut executors = GatewayExecutors::default();
    executors.insert(GatewayExecutorRegistration::Mcp {
        server_label: "counter".to_owned(),
        handlers: vec![discovered_handler("read"), discovered_handler("delete")],
    });
    let param = mcp_param(serde_json::json!({
        "server_label": "counter",
        "allowed_tools": ["read"],
        "require_approval": "never"
    }));

    let first = executors.mcp_server_tools(&param, None).await.unwrap();
    let first_output_id = first.list_tools_item.id.clone();
    let second = executors.mcp_server_tools(&param, None).await.unwrap();

    assert_eq!(first.discovered_handlers.len(), 1);
    assert_eq!(first.discovered_handlers[0].param.tool_name, "read");
    assert_eq!(first.list_tools_item.tools.len(), 1);
    assert_eq!(first.list_tools_item.tools[0].name, "read");
    assert_ne!(first_output_id, second.list_tools_item.id);
}

/// Recorded reference (`mcp-failures`): an `allowed_tools` filter that matches nothing lists no tools and the
/// request completes.
#[tokio::test]
async fn cached_mcp_handlers_accept_an_empty_final_allowed_set() {
    let mut executors = GatewayExecutors::default();
    executors.insert(GatewayExecutorRegistration::Mcp {
        server_label: "counter".to_owned(),
        handlers: vec![discovered_handler("delete")],
    });
    let param = mcp_param(serde_json::json!({
        "server_label": "counter",
        "allowed_tools": ["read"],
        "require_approval": "never"
    }));

    let tool_set = executors
        .mcp_server_tools(&param, None)
        .await
        .expect("an empty allowed set is not an error");

    assert!(tool_set.discovered_handlers.is_empty());
    assert!(tool_set.list_tools_item.tools.is_empty());
    assert!(tool_set.list_tools_item.error.is_none());
}
