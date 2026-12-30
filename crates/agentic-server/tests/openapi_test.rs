// Integration tests for the OpenAPI spec and Swagger UI endpoints.
#![cfg(feature = "openapi")]

mod common;

use std::collections::BTreeSet;

use agentic_core::types::RequestPayload;
use agentic_server::app::{AppState, ServerConfig, build_router_with_auth};
use axum::body::Body;
use common::{spawn_mock_llm, test_config, test_state};
use http::{Request, StatusCode};
use tokio::net::TcpListener;
use tower::ServiceExt;

async fn spawn_gateway_with_docs(state: AppState) -> (String, tokio::task::JoinHandle<()>) {
    let config = ServerConfig {
        enable_openapi_docs: true,
        ..ServerConfig::from_env()
    };
    let router = build_router_with_auth(state, &config, None);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (format!("http://{addr}"), handle)
}

async fn fetch_spec() -> serde_json::Value {
    let (llm_url, _h1) = spawn_mock_llm().await;
    let (gw_url, _h2) = spawn_gateway_with_docs(test_state(&test_config(&llm_url)).await).await;

    let resp = reqwest::get(format!("{gw_url}/openapi.json")).await.unwrap();
    assert_eq!(resp.status(), 200);
    resp.json().await.unwrap()
}

#[tokio::test]
async fn openapi_docs_are_not_served_by_default() {
    let config = ServerConfig {
        enable_openapi_docs: false,
        ..ServerConfig::from_env()
    };
    let router = build_router_with_auth(test_state(&test_config("http://127.0.0.1:1")).await, &config, None);

    for path in ["/openapi.json", "/swagger-ui/"] {
        let response = router
            .clone()
            .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path} must be opt-in");
    }
}

#[tokio::test]
async fn function_tool_type_is_the_function_tag() {
    let spec = fetch_spec().await;
    let schemas = &spec["components"]["schemas"];
    assert_eq!(
        schemas["FunctionTool"]["properties"]["type"]["$ref"],
        "#/components/schemas/FunctionToolType"
    );
    assert_eq!(schemas["FunctionToolType"]["enum"], serde_json::json!(["function"]));
    assert!(
        schemas["FunctionTool"]["required"]
            .as_array()
            .is_some_and(|required| required.iter().any(|field| field == "type"))
    );
}

#[tokio::test]
async fn prompt_cache_options_schema_exposes_the_closed_mode_ttl_contract() {
    let spec = fetch_spec().await;
    let schemas = &spec["components"]["schemas"];
    assert_eq!(
        schemas["PromptCacheMode"]["enum"],
        serde_json::json!(["implicit", "explicit"])
    );
    assert_eq!(schemas["PromptCacheTtl"]["enum"], serde_json::json!(["30m"]));
    let options = &schemas["PromptCacheOptions"];
    assert_eq!(options["additionalProperties"], false);
    let properties = options["properties"].as_object().unwrap();
    assert_eq!(properties.len(), 2);
    assert!(properties.contains_key("mode"));
    assert!(properties.contains_key("ttl"));
    for name in ["RequestPayload", "CompactRequest", "ResponsePayload"] {
        assert!(!schemas[name]["properties"]["prompt_cache_options"].is_null());
    }
}

#[tokio::test]
async fn responses_capability_parameter_schemas_match_typed_decoding() {
    let spec = fetch_spec().await;
    let schema = serde_json::json!({
        "$ref":"#/components/schemas/RequestPayload", "components":spec["components"]
    });
    let validator = jsonschema::validator_for(&schema).expect("Responses request schema");
    for fields in [
        serde_json::json!({}),
        serde_json::json!({"top_logprobs":null,"reasoning":{"effort":null},"service_tier":null}),
        serde_json::json!({"top_logprobs":-1,"reasoning":{"effort":"none"},"service_tier":"fast"}),
        serde_json::json!({"top_logprobs":21,"reasoning":{"effort":"minimal"},"service_tier":"ultrafast"}),
        serde_json::json!({"reasoning":{"effort":"max"},"service_tier":"scale"}),
        serde_json::json!({"presence_penalty":0.5,"frequency_penalty":null}),
    ] {
        let mut wire = serde_json::json!({"model":"test-model","input":"hi"});
        wire.as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        assert!(validator.is_valid(&wire), "schema rejected {wire}");
        assert!(serde_json::from_value::<RequestPayload>(wire).is_ok());
    }
    for fields in [
        serde_json::json!({"top_logprobs":"3"}),
        serde_json::json!({"top_logprobs":1.5}),
        serde_json::json!({"presence_penalty":"0.5"}),
        serde_json::json!({"frequency_penalty":"0.5"}),
        serde_json::json!({"reasoning":{"effort":"hgih"}}),
        serde_json::json!({"service_tier":"custom"}),
    ] {
        let mut wire = serde_json::json!({"model":"test-model","input":"hi"});
        wire.as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        assert!(!validator.is_valid(&wire), "schema accepted {wire}");
        assert!(serde_json::from_value::<RequestPayload>(wire).is_err());
    }
    let compact = serde_json::json!({
        "$ref":"#/components/schemas/CompactRequest", "components":spec["components"]
    });
    let validator = jsonschema::validator_for(&compact).expect("compact request schema");
    assert!(validator.is_valid(&serde_json::json!({"model":"test-model","service_tier":"flex"})));
    assert!(!validator.is_valid(&serde_json::json!({"model":"test-model","service_tier":"custom"})));
}

#[tokio::test]
async fn openapi_json_returns_valid_spec() {
    let body = fetch_spec().await;

    assert!(
        body["openapi"].as_str().unwrap().starts_with("3."),
        "must be OpenAPI 3.x"
    );
    assert_eq!(body["info"]["title"], "vLLM Agentic API");
    assert_eq!(
        body["components"]["schemas"]["RequestPayload"]["additionalProperties"],
        true
    );

    let paths = body["paths"].as_object().expect("paths must be an object");
    for expected in [
        "/health",
        "/ready",
        "/v1/models",
        "/v1/responses",
        "/v1/responses/compact",
        "/v1/responses/{response_id}",
        "/v1/responses/{response_id}/cancel",
        "/v1/conversations",
        "/v1/messages",
        "/v1/messages/count_tokens",
    ] {
        assert!(paths.contains_key(expected), "missing path: {expected}");
    }

    let schemas = body["components"]["schemas"]
        .as_object()
        .expect("schemas must be an object");
    assert!(!schemas.is_empty(), "schemas must not be empty");
    for expected in ["RequestPayload", "ResponsePayload", "MessagesRequest"] {
        assert!(schemas.contains_key(expected), "missing schema: {expected}");
    }

    let security_schemes = body["components"]["securitySchemes"]
        .as_object()
        .expect("securitySchemes must be an object");
    assert!(
        security_schemes.contains_key("bearer_auth"),
        "bearer_auth scheme missing"
    );
}

const PUBLIC_API_OPERATIONS: &[(&str, &str)] = &[
    ("get", "/v1/agents/history_stores"),
    ("post", "/v1/agents/history_stores"),
    ("get", "/v1/agents/history_stores/{store_id}"),
    ("post", "/v1/agents/history_stores/{store_id}"),
    ("delete", "/v1/agents/history_stores/{store_id}"),
    ("get", "/v1/agents/history_stores/{store_id}/sessions"),
    ("get", "/v1/agents/memory_stores"),
    ("post", "/v1/agents/memory_stores"),
    ("get", "/v1/agents/memory_stores/{store_id}"),
    ("post", "/v1/agents/memory_stores/{store_id}"),
    ("get", "/v1/agents/memory_stores/{store_id}/notes"),
    ("post", "/v1/agents/memory_stores/{store_id}/notes"),
    ("get", "/v1/agents/memory_stores/{store_id}/notes/{note_id}"),
    ("post", "/v1/agents/memory_stores/{store_id}/notes/{note_id}"),
    ("delete", "/v1/agents/memory_stores/{store_id}/notes/{note_id}"),
    ("get", "/v1/agents/sessions"),
    ("post", "/v1/agents/sessions"),
    ("get", "/v1/agents/sessions/{id}"),
    ("post", "/v1/agents/sessions/{id}"),
    ("delete", "/v1/agents/sessions/{id}"),
    ("get", "/v1/agents/sessions/{id}/events"),
    ("post", "/v1/agents/sessions/{id}/events"),
    ("get", "/v1/agents/sessions/{id}/turns"),
    ("get", "/v1/agents/sessions/{id}/turns/{turn_id}"),
    ("get", "/v1/agents/sessions/{id}/items"),
    ("get", "/v1/agents/sessions/{id}/turns/{turn_id}/items"),
    ("get", "/v1/agents/sessions/{id}/subagents"),
    ("get", "/v1/agents/sessions/{id}/subagents/{subagent_id}/items"),
    (
        "get",
        "/v1/agents/sessions/{id}/subagents/{subagent_id}/turns/{turn_id}/items",
    ),
    ("get", "/v1/files"),
    ("post", "/v1/files"),
    ("get", "/v1/files/{file_id}"),
    ("delete", "/v1/files/{file_id}"),
    ("get", "/v1/files/{file_id}/content"),
    ("get", "/v1/vector_stores"),
    ("post", "/v1/vector_stores"),
    ("get", "/v1/vector_stores/{store_id}"),
    ("delete", "/v1/vector_stores/{store_id}"),
    ("get", "/v1/vector_stores/{store_id}/files"),
    ("post", "/v1/vector_stores/{store_id}/files"),
    ("get", "/v1/vector_stores/{store_id}/files/{file_id}"),
    ("delete", "/v1/vector_stores/{store_id}/files/{file_id}"),
    ("post", "/v1/vector_stores/{store_id}/search"),
    ("get", "/health"),
    ("get", "/ready"),
    ("post", "/v1/audio/transcriptions"),
    ("post", "/v1/audio/translations"),
    ("post", "/v1/chat/completions"),
    ("post", "/v1/completions"),
    ("post", "/v1/conversations"),
    ("get", "/v1/conversations/{conversation_id}"),
    ("post", "/v1/conversations/{conversation_id}"),
    ("delete", "/v1/conversations/{conversation_id}"),
    ("get", "/v1/conversations/{conversation_id}/items"),
    ("post", "/v1/conversations/{conversation_id}/items"),
    ("get", "/v1/conversations/{conversation_id}/items/{item_id}"),
    ("delete", "/v1/conversations/{conversation_id}/items/{item_id}"),
    ("post", "/v1/embeddings"),
    ("post", "/v1/messages"),
    ("post", "/v1/messages/count_tokens"),
    ("get", "/v1/models"),
    ("get", "/v1/models/{model}"),
    ("get", "/v1/responses"),
    ("post", "/v1/responses"),
    ("post", "/v1/responses/compact"),
    ("get", "/v1/responses/{response_id}"),
    ("delete", "/v1/responses/{response_id}"),
    ("get", "/v1/responses/{response_id}/input_items"),
    ("post", "/v1/responses/{response_id}/cancel"),
];

#[tokio::test]
async fn documented_operations_match_the_public_api_and_are_routable() {
    let (llm_url, _llm) = spawn_mock_llm().await;
    let (gateway_url, _gateway) = spawn_gateway_with_docs(test_state(&test_config(&llm_url)).await).await;
    let spec = reqwest::get(format!("{gateway_url}/openapi.json"))
        .await
        .unwrap()
        .json::<serde_json::Value>()
        .await
        .unwrap();
    let paths = spec["paths"].as_object().expect("paths must be an object");
    let actual = paths
        .iter()
        .flat_map(|(path, item)| {
            item.as_object().into_iter().flat_map(move |operations| {
                operations
                    .keys()
                    .filter(|method| matches!(method.as_str(), "get" | "post" | "put" | "patch" | "delete"))
                    .map(move |method| (method.clone(), path.clone()))
            })
        })
        .collect::<BTreeSet<_>>();
    let expected = PUBLIC_API_OPERATIONS
        .iter()
        .map(|&(method, path)| (method.to_owned(), path.to_owned()))
        .collect::<BTreeSet<_>>();
    assert_eq!(actual, expected, "update the public API inventory when routes change");

    let client = reqwest::Client::new();
    for path in paths.keys() {
        let request_path = path
            .replace("{id}", "sess_example")
            .replace("{turn_id}", "turn_example")
            .replace("{conversation_id}", "example-conversation")
            .replace("{item_id}", "example-item")
            .replace("{response_id}", "example-response")
            .replace("{model}", "org/example-model")
            .replace("{file_id}", "file_example")
            .replace("{store_id}", "vs_example");
        let response = client
            .request(reqwest::Method::TRACE, format!("{gateway_url}{request_path}"))
            .bearer_auth("test-key")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 405, "{path} is documented but not routed");
        let allowed = response
            .headers()
            .get("allow")
            .expect("routed path must report allowed methods")
            .to_str()
            .unwrap()
            .split(',')
            .map(str::trim)
            .collect::<BTreeSet<_>>();
        for (method, operation_path) in &actual {
            if operation_path == path {
                assert!(
                    allowed.contains(method.to_ascii_uppercase().as_str()),
                    "{method} {path} is not routed"
                );
            }
        }
    }
}

#[tokio::test]
async fn streaming_endpoints_declare_dual_media_types() {
    let body = fetch_spec().await;

    for path in ["/v1/responses", "/v1/messages"] {
        let response_200 = &body["paths"][path]["post"]["responses"]["200"]["content"];
        let media_types: Vec<&str> = response_200
            .as_object()
            .unwrap_or_else(|| panic!("{path} 200 must have content"))
            .keys()
            .map(String::as_str)
            .collect();
        assert!(
            media_types.contains(&"application/json"),
            "{path} 200 missing application/json, got: {media_types:?}"
        );
        assert!(
            media_types.contains(&"text/event-stream"),
            "{path} 200 missing text/event-stream, got: {media_types:?}"
        );
    }
}

#[tokio::test]
async fn messages_tool_choice_schema_matches_the_typed_boundary() {
    let spec = fetch_spec().await;
    let schema = serde_json::json!({"components":spec["components"], "$ref":"#/components/schemas/MessagesToolChoice"});
    let validator = jsonschema::validator_for(&schema).unwrap();
    for choice in [
        serde_json::json!({"type":"auto"}),
        serde_json::json!({"type":"any", "name":"extension", "disable_parallel_tool_use":false}),
        serde_json::json!({"type":"tool", "name":"client_echo", "disable_parallel_tool_use":true, "extension":[1,2]}),
        serde_json::json!({"type":"none"}),
    ] {
        assert!(validator.is_valid(&choice), "{choice}");
    }
    for choice in [
        serde_json::json!([]),
        serde_json::json!(false),
        serde_json::json!({"type":"future"}),
        serde_json::json!({"type":"tool"}),
        serde_json::json!({"type":"tool", "name":""}),
        serde_json::json!({"type":"tool", "name":42}),
        serde_json::json!({"type":"auto", "disable_parallel_tool_use":null}),
    ] {
        assert!(!validator.is_valid(&choice), "{choice}");
    }
}

#[tokio::test]
async fn error_envelopes_match_api_style() {
    let body = fetch_spec().await;

    for path in ["/v1/messages", "/v1/messages/count_tokens"] {
        let err_400 = &body["paths"][path]["post"]["responses"]["400"];
        let err_ref = err_400["content"]["application/json"]["schema"]["$ref"]
            .as_str()
            .unwrap_or_else(|| panic!("{path} 400 must reference a schema"));
        assert!(
            err_ref.contains("AnthropicErrorResponse"),
            "{path} 400 should use AnthropicErrorResponse, got: {err_ref}"
        );
    }

    for path in ["/v1/responses", "/v1/responses/compact"] {
        let err_400 = &body["paths"][path]["post"]["responses"]["400"];
        let err_ref = err_400["content"]["application/json"]["schema"]["$ref"]
            .as_str()
            .unwrap_or_else(|| panic!("{path} 400 must reference a schema"));
        assert!(
            err_ref.contains("ApiErrorResponse"),
            "{path} 400 should use ApiErrorResponse, got: {err_ref}"
        );
    }
}

#[tokio::test]
async fn input_file_wire_content_matches_the_published_schema() {
    let spec = fetch_spec().await;
    let schema = serde_json::json!({
        "$ref": "#/components/schemas/InputContent",
        "components": spec["components"],
    });
    let validator = jsonschema::validator_for(&schema).expect("valid input content schema");
    let file = serde_json::json!({
        "type": "input_file",
        "file_id": "file_document",
        "file_url": "https://example.invalid/document.pdf",
        "file_data": "data:application/pdf;base64,JVBERi0=",
        "filename": "document.pdf",
        "detail": "auto",
    });
    assert!(
        validator.is_valid(&file),
        "the schema must describe the preserved file wire format"
    );
    for field in ["file_id", "file_url", "file_data", "filename", "detail"] {
        let mut invalid = file.clone();
        invalid[field] = serde_json::json!(123);
        assert!(!validator.is_valid(&invalid), "{field} must remain a string");
    }
}

#[tokio::test]
async fn tagged_enum_discriminators_present() {
    let body = fetch_spec().await;
    let schemas = body["components"]["schemas"]
        .as_object()
        .expect("schemas must be an object");

    let responses_tool = &schemas["ResponsesTool"];
    let one_of = responses_tool["oneOf"].as_array().expect("ResponsesTool must be oneOf");
    let type_values: Vec<&str> = one_of
        .iter()
        .filter_map(|variant| variant["allOf"][0]["properties"]["type"]["enum"][0].as_str())
        .collect();
    for expected in ["function", "mcp", "web_search_preview", "custom"] {
        assert!(
            type_values.contains(&expected),
            "ResponsesTool missing discriminator value '{expected}', got: {type_values:?}"
        );
    }

    let input_content = &schemas["InputContent"];
    let one_of = input_content["oneOf"].as_array().expect("InputContent must be oneOf");
    let type_values: Vec<&str> = one_of
        .iter()
        .filter_map(|variant| variant["properties"]["type"]["enum"][0].as_str())
        .collect();
    for expected in ["input_text", "input_image", "output_text", "reasoning_text"] {
        assert!(
            type_values.contains(&expected),
            "InputContent missing discriminator value '{expected}', got: {type_values:?}"
        );
    }

    let input_item = &schemas["InputItem"];
    let one_of = input_item["oneOf"].as_array().expect("InputItem must be oneOf");
    let type_values: Vec<&str> = one_of
        .iter()
        .filter_map(|variant| {
            variant["properties"]["type"]["enum"][0]
                .as_str()
                .or_else(|| variant["allOf"][0]["properties"]["type"]["enum"][0].as_str())
        })
        .collect();
    for expected in ["compaction_trigger", "message", "web_search_call", "mcp_call"] {
        assert!(
            type_values.contains(&expected),
            "InputItem missing '{expected}', got: {type_values:?}"
        );
    }
    assert!(schemas.get("ConversationItem").is_none());
    assert_eq!(schemas["InOutItem"]["$ref"], "#/components/schemas/InputItem");
    assert_eq!(
        schemas["ResponsesInput"]["oneOf"][1]["items"]["$ref"],
        "#/components/schemas/InOutItem"
    );
    let output_types = schemas["OutputItem"]["oneOf"].as_array().unwrap();
    for kind in ["web_search_call", "mcp_call"] {
        assert!(
            output_types
                .iter()
                .any(|variant| variant["allOf"][0]["properties"]["type"]["enum"][0] == kind)
        );
    }
}

#[tokio::test]
async fn swagger_ui_returns_html() {
    let (llm_url, _h1) = spawn_mock_llm().await;
    let (gw_url, _h2) = spawn_gateway_with_docs(test_state(&test_config(&llm_url)).await).await;

    let resp = reqwest::get(format!("{gw_url}/swagger-ui/")).await.unwrap();
    assert_eq!(resp.status(), 200);

    let content_type = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        content_type.contains("text/html"),
        "swagger-ui should return HTML, got: {content_type}"
    );
}

#[tokio::test]
async fn collaboration_input_schemas_allow_omitted_ids_without_weakening_output() {
    let spec = fetch_spec().await;
    let schemas = &spec["components"]["schemas"];
    for name in ["MultiAgentCall", "MultiAgentCallOutput", "AgentMessage"] {
        let has_required_id = |name: &str| {
            schemas[name]["required"]
                .as_array()
                .unwrap()
                .iter()
                .any(|value| value == "id")
        };
        assert!(has_required_id(name), "{name} output requires id");
        assert!(
            !has_required_id(&format!("Input{name}")),
            "{name} input allows omitted id"
        );
    }
}

#[tokio::test]
async fn prompt_cache_retention_schema_matches_request_validation() {
    let spec = fetch_spec().await;
    let schemas = &spec["components"]["schemas"];
    assert_eq!(
        schemas["PromptCacheRetention"]["enum"],
        serde_json::json!(["in_memory", "24h"])
    );
    for name in ["RequestPayload", "CompactRequest"] {
        let property = &schemas[name]["properties"]["prompt_cache_retention"];
        assert!(!property.is_null(), "{name} must expose retention");
        let alternatives = property["oneOf"].as_array().expect("nullable retention alternatives");
        assert!(alternatives.iter().any(|schema| schema["type"] == "null"));
        assert!(
            alternatives
                .iter()
                .any(|schema| schema["enum"] == serde_json::json!(["in_memory", "24h"])
                    || schema["$ref"] == "#/components/schemas/PromptCacheRetention")
        );
        assert!(
            !schemas[name]["required"]
                .as_array()
                .unwrap()
                .iter()
                .any(|field| field == "prompt_cache_retention")
        );
    }
}
