//! Attribute limits shared by stored metadata and search filters.

use super::{AttributeValue, FileAttributes, FileSearchError, invalid};

pub(super) fn valid_attribute_key(key: &str) -> bool {
    !key.is_empty() && key.chars().take(65).count() <= 64
}

pub(crate) fn validate_attributes(attributes: &FileAttributes) -> Result<(), FileSearchError> {
    if attributes.len() > 16 {
        return invalid("attributes accepts at most 16 keys");
    }
    for (key, value) in attributes {
        if !valid_attribute_key(key) {
            return invalid("attribute keys must contain 1 to 64 characters");
        }
        validate_attribute_value(value)?;
    }
    Ok(())
}

pub(super) fn validate_attribute_value(value: &AttributeValue) -> Result<(), FileSearchError> {
    match value {
        AttributeValue::String(value) if value.chars().take(513).count() > 512 => {
            invalid("attribute values must not exceed 512 characters")
        }
        AttributeValue::Number(value) if !value.is_finite() => invalid("attribute numbers must be finite"),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::{AttributeValue, validate_attributes};
    use crate::types::file_search::SearchRequest;

    #[test]
    fn attributes_and_filters_measure_unicode_scalar_values() {
        for glyph in ["a", "界", "😀"] {
            for (key_length, value_length, valid) in [(64, 512, true), (65, 512, false), (64, 513, false)] {
                let key = glyph.repeat(key_length);
                let value = glyph.repeat(value_length);
                let attributes = [(key.clone(), AttributeValue::String(value.clone()))].into();
                assert_eq!(validate_attributes(&attributes).is_ok(), valid);
                for (operator, filter_value) in [("eq", serde_json::json!(value)), ("in", serde_json::json!([value]))] {
                    let request: SearchRequest = serde_json::from_value(serde_json::json!({
                        "query": "policy",
                        "filters": {"type": operator, "key": key, "value": filter_value}
                    }))
                    .unwrap();
                    assert_eq!(request.validate().is_ok(), valid);
                }
            }
        }
    }
}
