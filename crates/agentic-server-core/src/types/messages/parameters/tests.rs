use super::*;
use serde_json::json;

#[test]
fn local_mcp_validation_does_not_narrow_provider_serde_or_fingerprints() {
    let base = json!({
        "type":"url", "name":"s", "url":"https://example.com/mcp",
        "authorization_token":"synthetic-token", "provider_extension":{"keep":true}
    });
    for (field, value, expected) in [
        ("name", json!(""), McpServerValidationError::EmptyName),
        (
            "type",
            json!("provider_future"),
            McpServerValidationError::UnsupportedType,
        ),
        (
            "url",
            json!("http://example.com/mcp"),
            McpServerValidationError::InsecureUrl,
        ),
        (
            "tool_configuration",
            json!({"enabled":false,"allowed_tools":["read"],"provider_option":true}),
            McpServerValidationError::LegacyToolConfiguration,
        ),
    ] {
        let mut wire = base.clone();
        wire[field] = value;
        let server: McpServer = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(server.validate_connector(), Err(expected));
        assert_eq!(serde_json::to_value(&server).unwrap(), wire);
        wire.as_object_mut().unwrap().remove("authorization_token");
        assert_eq!(serde_json::to_value(&server.configuration).unwrap(), wire);
    }
    let server: McpServer = serde_json::from_value(base).unwrap();
    assert_eq!(server.validate_connector(), Ok(()));
}

#[test]
fn thinking_preserves_known_and_future_provider_configurations() {
    for value in [
        json!({"type":"enabled","budget_tokens":1024,"extension":null}),
        json!({"type":"disabled","extension":true}),
        json!({"type":"adaptive"}),
        json!({"type":"between_tools"}),
        json!({"type":"provider_future","options":{"mode":"雪","values":[null,1]}}),
    ] {
        let configuration: ThinkingConfig = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(serde_json::to_value(&configuration).unwrap(), value);
        assert_eq!(
            matches!(configuration, ThinkingConfig::Other(_)),
            value["type"] == "provider_future"
        );
    }
}

#[test]
fn unknown_thinking_fallback_does_not_hide_malformed_known_payloads() {
    for value in [
        json!(null),
        json!({}),
        json!({"type":42}),
        json!({"type":"enabled"}),
        json!({"type":"enabled","budget_tokens":"invalid"}),
        json!({"type":"enabled","budget_tokens":-1}),
        json!({"type":"enabled","budget_tokens":4_294_967_296_u64}),
    ] {
        assert!(
            serde_json::from_value::<ThinkingConfig>(value.clone()).is_err(),
            "{value}"
        );
    }
}

#[test]
fn cache_control_preserves_unknown_types_and_their_extension_fields() {
    for kind in ["ephemeral", "provider_future"] {
        let value = json!({"type":kind,"ttl":"1h","provider_extension":{"value":null}});
        let control: CacheControl = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(serde_json::to_value(&control).unwrap(), value);
        assert_eq!(
            matches!(control.kind, CacheControlKind::Other(_)),
            kind == "provider_future"
        );
    }
    for value in [json!({}), json!({"type":null}), json!({"type":4})] {
        assert!(serde_json::from_value::<CacheControl>(value).is_err());
    }
}

#[test]
fn thinking_keep_preserves_every_documented_form() {
    for keep in [
        json!("all"),
        json!({"type":"all"}),
        json!({"type":"thinking_turns","value":2}),
    ] {
        let edit = json!({"type":"clear_thinking_20251015","keep":keep});
        let typed: ContextEdit = serde_json::from_value(edit.clone()).unwrap();
        assert_eq!(serde_json::to_value(&typed).unwrap(), edit);
    }
    for keep in [
        json!("none"),
        json!({}),
        json!({"type":"none"}),
        json!({"type":"all","value":3}),
        json!({"type":"all","extra":1}),
        json!({"type":"thinking_turns"}),
        json!({"type":"thinking_turns","value":"all"}),
    ] {
        let edit = json!({"type":"clear_thinking_20251015","keep":keep});
        assert!(serde_json::from_value::<ContextEdit>(edit.clone()).is_err(), "{edit}");
    }
}
