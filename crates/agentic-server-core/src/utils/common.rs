use std::fmt::Write as _;
use std::sync::atomic::{AtomicUsize, Ordering};

use chrono::Utc;
use uuid::Uuid;

#[must_use]
pub fn uuid7_str(prefix: &str) -> String {
    format!("{}{}", prefix, Uuid::now_v7())
}

#[must_use]
pub fn utcnow_str() -> i64 {
    Utc::now().timestamp()
}

/// `bytes` as lowercase hex, two digits per byte.
#[must_use]
pub fn lowercase_hex(bytes: &[u8]) -> String {
    let mut hex = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

/// A stable 64-bit FNV-1a hash, for names that must not change across processes.
pub(crate) fn stable_name_hash(value: &str) -> u64 {
    value.as_bytes().iter().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

/// Serialize any type to JSON string.
///
/// Strict serialization - returns error if serialization fails.
/// Used in persistence operations where we control the data types.
///
/// # Errors
///
/// Returns `serde_json::Error` if serialization fails.
pub fn serialize_to_string<T: serde::Serialize>(value: &T) -> Result<String, serde_json::Error> {
    serde_json::to_string(value)
}

/// Count serialized JSON bytes without allocating the complete JSON buffer.
/// Returns `None` as soon as the serialization exceeds `limit`.
///
/// # Errors
/// Returns a serialization error unrelated to the size limit.
pub fn serialized_size_up_to<T: serde::Serialize>(value: &T, limit: usize) -> Result<Option<usize>, serde_json::Error> {
    struct Counter {
        used: usize,
        limit: usize,
        exceeded: bool,
    }
    impl std::io::Write for Counter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if bytes.len() > self.limit.saturating_sub(self.used) {
                self.exceeded = true;
                return Err(std::io::Error::other("serialized size limit exceeded"));
            }
            self.used += bytes.len();
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut counter = Counter {
        used: 0,
        limit,
        exceeded: false,
    };
    let result = serde_json::to_writer(&mut counter, value);
    if counter.exceeded {
        return Ok(None);
    }
    result?;
    Ok(Some(counter.used))
}

/// Serialize any type to a `serde_json::Value`.
///
/// # Errors
///
/// Returns `serde_json::Error` if serialization fails.
pub fn serialize_to_value<T: serde::Serialize>(value: &T) -> Result<serde_json::Value, serde_json::Error> {
    serde_json::to_value(value)
}

/// Serializes `value` to a `serde_json::Value` and passes it to `then`,
/// logging `message` at `debug` level and returning `default` if
/// serialization fails.
///
/// Graceful serialization - used where callers fall back to a default result
/// rather than propagate a serialization error.
pub fn serialize_to_value_or_custom_default<T: serde::Serialize, R>(
    value: &T,
    message: &str,
    then: impl FnOnce(serde_json::Value) -> R,
    default: R,
) -> R {
    match serde_json::to_value(value) {
        Ok(config) => then(config),
        Err(error) => {
            tracing::debug!(error = %error, message);
            default
        }
    }
}

/// Deserialize JSON string to any type.
///
/// Strict deserialization - returns error if deserialization fails.
/// Used when we need explicit error handling for data integrity.
///
/// # Errors
///
/// Returns `serde_json::Error` if deserialization fails.
pub fn deserialize_from_str<T: serde::de::DeserializeOwned>(json_str: &str) -> Result<T, serde_json::Error> {
    serde_json::from_str(json_str)
}

/// Deserialize JSON string to any type with Default fallback.
///
/// Graceful deserialization - returns default value on error or empty string.
/// Used in read operations where we accept corrupted data gracefully.
#[must_use]
pub fn deserialize_from_str_or_default<T: serde::de::DeserializeOwned + Default>(json_str: &str) -> T {
    serde_json::from_str(json_str).unwrap_or_default()
}

/// Deserialize JSON string to any type, returning None on error.
///
/// Optional deserialization - returns None if JSON is invalid.
/// Convenience function for cases where None represents missing data.
#[must_use]
pub fn deserialize_from_str_opt<T: serde::de::DeserializeOwned>(json_str: &str) -> Option<T> {
    serde_json::from_str(json_str).ok()
}

/// Deserialize optional JSON String to any type, returning default on error or if None.
///
/// Graceful optional deserialization - returns default value for T if missing or invalid.
#[must_use]
pub fn deserialize_from_string_opt_or_default<T: serde::de::DeserializeOwned + Default>(
    json_str: &Option<String>,
) -> T {
    json_str
        .as_ref()
        .and_then(|s| deserialize_from_str_opt::<T>(s))
        .unwrap_or_default()
}

/// Deserialize optional JSON String to any type, returning None on error or if None.
///
/// Optional deserialization - returns None if missing or invalid JSON.
#[must_use]
pub fn deserialize_from_string_opt<T: serde::de::DeserializeOwned>(json_str: &Option<String>) -> Option<T> {
    json_str.as_ref().and_then(|s| deserialize_from_str_opt::<T>(s))
}

/// Deserialize a `serde_json::Value` into `T`.
///
/// # Errors
///
/// Returns `serde_json::Error` if the value's shape does not match `T`.
pub fn deserialize_from_value<T: serde::de::DeserializeOwned>(
    value: serde_json::Value,
) -> Result<T, serde_json::Error> {
    serde_json::from_value(value)
}

/// Deserializes a `serde_json::Value` and passes it to `then`, logging
/// `message` at `debug` level and returning `default` if deserialization fails.
///
/// Graceful deserialization - used where callers fall back to a default result
/// rather than propagate a deserialization error.
pub fn deserialize_from_value_or_custom_default<T: serde::de::DeserializeOwned, R>(
    value: serde_json::Value,
    message: &str,
    then: impl FnOnce(T) -> R,
    default: R,
) -> R {
    match serde_json::from_value(value) {
        Ok(value) => then(value),
        Err(error) => {
            tracing::debug!(error = %error, message);
            default
        }
    }
}

/// Deserialize a `serde_json::Value` into `T`, returning `None` on type mismatch.
#[must_use]
pub fn deserialize_from_value_opt<T: serde::de::DeserializeOwned>(value: serde_json::Value) -> Option<T> {
    serde_json::from_value(value).ok()
}

/// Deserializes a JSON array that may be `null` or absent into a `Vec`, treating both as empty.
///
/// # Errors
///
/// Returns the deserializer's error when the value is neither `null` nor an array of `T`.
pub fn deserialize_nullable_vec<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::Deserialize<'de>,
{
    <Option<Vec<T>> as serde::Deserialize>::deserialize(deserializer).map(Option::unwrap_or_default)
}

/// Serde `deserialize_with` helper: deserializes an explicit JSON `null` as the field's default
/// instead of failing. Pair it with `#[serde(default)]` so an absent field also defaults.
///
/// # Errors
///
/// Returns the deserializer's error when the value is neither `null` nor a valid `T`.
pub fn null_as_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Default + serde::Deserialize<'de>,
{
    <Option<T> as serde::Deserialize>::deserialize(deserializer).map(Option::unwrap_or_default)
}

/// Serialize any type to JSON bytes, returning an empty `Vec` on error.
#[must_use]
pub fn serialize_to_vec_or_default<T: serde::Serialize>(value: &T) -> Vec<u8> {
    serde_json::to_vec(value).unwrap_or_default()
}

/// Adds `bytes` to `used` when the total stays within `limit`; `false` leaves `used` unchanged.
/// Each byte budget built on it keeps its own release rule and capacity error.
pub(crate) fn try_add_within(used: &AtomicUsize, bytes: usize, limit: usize) -> bool {
    used.fetch_update(Ordering::AcqRel, Ordering::Acquire, |used| {
        used.checked_add(bytes).filter(|total| *total <= limit)
    })
    .is_ok()
}

#[cfg(test)]
mod tests {
    use serde::Deserialize;
    use serde_json::json;

    use super::*;

    #[test]
    fn lowercase_hex_encodes_each_byte_with_two_digits() {
        assert_eq!(lowercase_hex(&[]), "");
        assert_eq!(lowercase_hex(&[0x00, 0x0f, 0x10, 0xff]), "000f10ff");
    }

    #[test]
    fn stable_name_hash_is_deterministic_and_distinguishes_names() {
        let first = stable_name_hash("weather");
        assert_eq!(first, stable_name_hash("weather"));
        assert_ne!(first, stable_name_hash("forecast"));
    }

    #[test]
    fn serialized_size_up_to_counts_exact_and_rejects_over_limit() {
        let value = json!({"a": 1});
        let exact = serde_json::to_string(&value).expect("serialize").len();
        assert_eq!(serialized_size_up_to(&value, exact).expect("serialize"), Some(exact));
        assert_eq!(serialized_size_up_to(&value, exact - 1).expect("serialize"), None);
        assert_eq!(
            serialized_size_up_to(&value, usize::MAX).expect("serialize"),
            Some(exact)
        );
    }

    #[test]
    fn serialize_helpers_round_trip_typed_values() {
        let value = json!({"n": 7});
        let text = serialize_to_string(&value).expect("serialize");
        let back: serde_json::Value = deserialize_from_str(&text).expect("deserialize");
        assert_eq!(back, value);
        assert_eq!(serialize_to_value(&value).expect("serialize"), value);
        assert_eq!(deserialize_from_value_opt::<i64>(json!(5)).expect("typed value"), 5);
        assert_eq!(deserialize_from_value_opt::<i64>(json!("x")), None);
        assert_eq!(deserialize_from_str_or_default::<i64>("not-json"), 0);
    }

    #[test]
    fn nullable_vec_and_null_as_default_accept_null_and_absent() {
        #[derive(Debug, PartialEq, Deserialize)]
        struct Example {
            #[serde(default, deserialize_with = "deserialize_nullable_vec")]
            values: Vec<i64>,
            #[serde(default, deserialize_with = "null_as_default")]
            count: i64,
        }
        let from_null: Example = serde_json::from_str(r#"{"values":null,"count":null}"#).expect("null fields");
        assert_eq!(from_null.values, Vec::<i64>::new());
        assert_eq!(from_null.count, 0);
        let absent: Example = serde_json::from_str("{}").expect("absent fields");
        assert_eq!(absent.values, Vec::<i64>::new());
        assert_eq!(absent.count, 0);
        let present: Example = serde_json::from_str(r#"{"values":[1,2],"count":3}"#).expect("present fields");
        assert_eq!(present.values, vec![1, 2]);
        assert_eq!(present.count, 3);
    }
}
