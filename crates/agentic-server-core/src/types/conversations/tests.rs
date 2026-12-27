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

fn metadata_error(metadata: &serde_json::Value) -> Option<(&'static str, String)> {
    let body = json!({"metadata": metadata}).to_string();
    let rejected = serde_json::from_str::<UpdateConversationRequest>(&body).is_err();
    let violation = RequestMetadata::violation(body.as_bytes());
    assert_eq!(rejected, violation.is_some(), "{metadata}");
    violation.map(|error| (error.code(), error.param().to_owned()))
}

#[test]
fn request_metadata_limits_count_characters() {
    let pairs = |count: usize| (0..count).map(|index| (format!("k{index}"), json!("v"))).collect();
    let (key, value) = ("\u{5024}".repeat(64), "\u{5024}".repeat(512));
    assert_eq!(metadata_error(&serde_json::Value::Object(pairs(16))), None);
    assert_eq!(metadata_error(&json!({ key.clone(): value })), None);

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
        (json!({"k": null}), "invalid_type", "metadata.k".to_owned()),
    ] {
        assert_eq!(metadata_error(&metadata), Some((code, param)));
    }
}

#[test]
fn a_body_without_a_metadata_violation_keeps_its_own_error() {
    for body in [
        r#"{"metadata": "text"}"#,
        r#"{"items": 1}"#,
        r#"{"items": 1, "metadata": {"k": "v"}}"#,
        "{",
    ] {
        assert!(
            serde_json::from_str::<CreateConversationRequest>(body).is_err(),
            "{body}"
        );
        assert_eq!(RequestMetadata::violation(body.as_bytes()), None, "{body}");
    }
}
