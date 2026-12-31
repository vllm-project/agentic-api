use super::*;
use serde_json::json;

#[test]
fn gateway_calls_keep_their_payload_and_unknown_types_are_rejected() {
    for wire in [
        json!({"type":"web_search_call", "id":"ws_1", "status":"completed", "action":{"type":"search", "query":"weather", "queries":["weather"], "sources":[{"url":"https://example.com"}]}}),
        json!({"type":"mcp_call", "id":"mcp_1", "name":"weather", "server_label":"weather", "arguments":"{}", "output":"sunny", "status":"completed"}),
    ] {
        let item: InOutItem = serde_json::from_value(wire.clone()).unwrap();
        let actual = serde_json::to_value(item).unwrap();
        for (key, value) in wire.as_object().unwrap() {
            assert_eq!(&actual[key], value, "{key}");
        }
    }
    assert!(serde_json::from_value::<InOutItem>(json!({"type":"future_item", "payload":42})).is_err());
    assert!(serde_json::from_value::<InOutItem>(json!({"type":"function_call_output"})).is_err());
}

#[test]
fn batch_requests_match_wire_contract() {
    let request: CreateItemRequest =
        serde_json::from_value(json!({"items":[{"role":"user", "content":"hello"}]})).unwrap();
    assert_eq!(request.items.len(), 1);
    assert!(serde_json::from_value::<CreateItemRequest>(json!({"item":{"role":"user", "content":"hello"}})).is_err());
}

fn metadata_error(metadata: &serde_json::Value) -> InvalidMetadata {
    let request: UpdateConversationRequest = serde_json::from_value(json!({ "metadata": metadata })).unwrap();
    request.metadata.ensure_within_limits().unwrap_err()
}

#[test]
fn metadata_limits_count_characters() {
    let pairs = |count: usize| (0..count).map(|index| (format!("k{index}"), json!("v"))).collect();
    let (key, value) = ("\u{5024}".repeat(64), "\u{5024}".repeat(512));
    for accepted in [serde_json::Value::Object(pairs(16)), json!({ key.clone(): value })] {
        let metadata: ConversationMetadata = serde_json::from_value(accepted.clone()).unwrap();
        assert_eq!(metadata.ensure_within_limits(), Ok(()));
        assert_eq!(serde_json::to_value(metadata).unwrap(), accepted);
    }

    for (metadata, code, param) in [
        (
            serde_json::Value::Object(pairs(17)),
            "object_above_max_properties",
            "metadata".to_owned(),
        ),
        (json!({"": "v"}), "empty_property_name", "metadata[]".to_owned()),
        (
            json!({ format!("{key}a"): "v" }),
            "property_name_above_max_length",
            format!("metadata.{key}a"),
        ),
        (
            json!({ "k": format!("{value}a") }),
            "string_above_max_length",
            "metadata.k".to_owned(),
        ),
    ] {
        let error = metadata_error(&metadata);
        assert_eq!((error.code(), error.param()), (code, param.as_str()));
    }
}

#[test]
fn metadata_errors_name_the_key_and_the_kind_the_client_sent() {
    let key = format!("ab\u{5024}{}xyz", "k".repeat(60));
    assert_eq!(
        metadata_error(&json!({ key: "v" })).to_string(),
        "Invalid property name in 'metadata': 'ab\u{5024}...xyz' is too long. Expected a string with maximum length 64, \
         but got a string with length 66 instead."
    );
    for (value, kind) in [
        (json!(null), "null"),
        (json!(true), "a boolean"),
        (json!(-1), "an integer"),
        (json!(1.5), "a decimal number"),
        (json!(["v"]), "an array"),
        (json!({"a": "v"}), "an object"),
    ] {
        let error = metadata_error(&json!({ "k": value }));
        assert_eq!(error.code(), "invalid_type");
        assert_eq!(
            error.to_string(),
            format!("Invalid type for 'metadata.k': expected a string, but got {kind} instead.")
        );
    }
}
