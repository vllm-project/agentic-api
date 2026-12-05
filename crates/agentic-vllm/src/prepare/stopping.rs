//! Interpret vLLM's stop extensions only for native inference. HTTP upstreams receive their original values.

use serde::Deserialize;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use vllm_text::TextDecodeOptions;

use super::{invalid_parameter, unsupported};
use crate::Result;

#[derive(Default)]
pub(super) struct StopConditions {
    pub(super) decode: TextDecodeOptions,
    pub(super) token_ids: Option<Vec<u32>>,
}

impl StopConditions {
    pub(super) fn from_extensions(fields: &HashMap<String, Value>) -> Result<Self> {
        let mut stops = Self::default();
        for (name, value) in fields {
            match name.as_str() {
                "stop" => {
                    stops.decode.stop_strings = stop_strings(value, configured_limit("VLLM_MAX_STOP_STRINGS", 4))?;
                }
                "include_stop_str_in_output" => {
                    stops.decode.include_stop_str_in_output =
                        bool::deserialize(value).map_err(|e| invalid_parameter("include_stop_str_in_output", e))?;
                }
                "stop_token_ids" => {
                    stops.token_ids = stop_token_ids(value, configured_limit("VLLM_MAX_STOP_TOKEN_IDS", 128))?;
                }
                _ => return Err(unsupported("upstream extension fields").into()),
            }
        }
        Ok(stops)
    }
}

fn stop_strings(value: &Value, limit: usize) -> Result<Option<Vec<String>>> {
    let strings = match value {
        Value::Null => return Ok(None),
        Value::String(_) => std::slice::from_ref(value),
        Value::Array(strings) => strings,
        _ => return Err(invalid_parameter("stop", "expected a stop string or an array of stop strings").into()),
    };
    if strings.len() > limit {
        return Err(invalid_parameter("stop", format!("stop accepts at most {limit} strings")).into());
    }
    let mut result = Vec::with_capacity(strings.len());
    for value in strings {
        let word = value
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| invalid_parameter("stop", "stop entries must be nonempty strings"))?;
        result.push(word.to_owned());
    }
    Ok(Some(result))
}

fn stop_token_ids(value: &Value, limit: usize) -> Result<Option<Vec<u32>>> {
    if value.is_null() {
        return Ok(None);
    }
    let values = value
        .as_array()
        .ok_or_else(|| invalid_parameter("stop_token_ids", "expected an array of token IDs"))?;
    // vLLM applies this limit to distinct IDs. Bound extra allocations even for a long input array.
    let mut ids = Vec::with_capacity(values.len().min(limit));
    let mut seen = HashSet::new();
    for value in values {
        let id = u32::deserialize(value).map_err(|e| invalid_parameter("stop_token_ids", e))?;
        if seen.insert(id) {
            if ids.len() == limit {
                return Err(invalid_parameter(
                    "stop_token_ids",
                    format!("stop_token_ids accepts at most {limit} distinct IDs"),
                )
                .into());
            }
            ids.push(id);
        }
    }
    Ok(Some(ids))
}

fn configured_limit(variable: &str, default: usize) -> usize {
    std::env::var(variable)
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(default)
}

#[cfg(test)]
mod tests {
    use super::{stop_strings, stop_token_ids};
    use serde_json::json;

    #[test]
    fn configured_stop_limits_apply_at_the_boundary() {
        assert_eq!(stop_strings(&json!(["a", "b"]), 2).unwrap().unwrap(), ["a", "b"]);
        assert!(stop_strings(&json!(["a", "b", "a"]), 2).is_err());
        assert!(stop_strings(&json!("a"), 0).is_err());
        assert_eq!(stop_token_ids(&json!([3, 3, 1, 3]), 2).unwrap().unwrap(), [3, 1]);
        assert!(stop_token_ids(&json!([3, 1, 3, 2]), 2).is_err());
        assert!(stop_token_ids(&json!([0]), 0).is_err());
    }
}
