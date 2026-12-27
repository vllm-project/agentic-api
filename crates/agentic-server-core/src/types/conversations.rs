//! Types for the OpenAI-compatible Conversations API.

use std::collections::BTreeMap;
use std::ops::Deref;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::io::InOutItem;
use super::request_response::JsonKind;

/// Fallback tenant identifier used for unscoped local conversations and standalone response items.
pub const DEFAULT_TENANT_ID: &str = "default_tenant";

/// String key-value metadata as it is stored and returned, for conversations and responses alike. Requests carry
/// [`RequestMetadata`]; rows saved before its limits applied still load.
pub type ConversationMetadata = BTreeMap<String, String>;

const MAX_METADATA_PAIRS: usize = 16;
const MAX_METADATA_KEY_CHARS: usize = 64;
const MAX_METADATA_VALUE_CHARS: usize = 512;

/// Metadata a request may carry: at most 16 pairs, with keys of 1 to 64 characters and values of up to 512.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "BTreeMap<String, Value>", into = "ConversationMetadata")]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema), schema(value_type = BTreeMap<String, String>))]
pub struct RequestMetadata(ConversationMetadata);

impl RequestMetadata {
    /// The rule that `metadata` in a request body breaks. Serde reduces it to a parse message, so a body that does not
    /// decode is asked again for the error `OpenAI` reports.
    #[must_use]
    pub fn violation(body: &[u8]) -> Option<InvalidMetadata> {
        #[derive(Deserialize)]
        struct Body {
            metadata: BTreeMap<String, Value>,
        }
        let body: Body = serde_json::from_slice(body).ok()?;
        Self::try_from(body.metadata).err()
    }
}

impl Deref for RequestMetadata {
    type Target = ConversationMetadata;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl From<RequestMetadata> for ConversationMetadata {
    fn from(metadata: RequestMetadata) -> Self {
        metadata.0
    }
}

impl TryFrom<BTreeMap<String, Value>> for RequestMetadata {
    type Error = InvalidMetadata;

    fn try_from(metadata: BTreeMap<String, Value>) -> Result<Self, Self::Error> {
        if metadata.len() > MAX_METADATA_PAIRS {
            return Err(InvalidMetadata::TooManyPairs { count: metadata.len() });
        }
        metadata
            .into_iter()
            .map(metadata_pair)
            .collect::<Result<_, _>>()
            .map(Self)
    }
}

fn metadata_pair((key, value): (String, Value)) -> Result<(String, String), InvalidMetadata> {
    if key.is_empty() {
        return Err(InvalidMetadata::EmptyKey);
    }
    let length = key.chars().count();
    if length > MAX_METADATA_KEY_CHARS {
        return Err(InvalidMetadata::KeyTooLong {
            param: metadata_param(&key),
            length,
        });
    }
    let received = match value {
        Value::String(value) => {
            let length = value.chars().count();
            if length > MAX_METADATA_VALUE_CHARS {
                return Err(InvalidMetadata::ValueTooLong {
                    param: metadata_param(&key),
                    length,
                });
            }
            return Ok((key, value));
        }
        Value::Null => JsonKind::Null,
        Value::Bool(_) => JsonKind::Boolean,
        Value::Number(number) if number.is_f64() => JsonKind::Decimal,
        Value::Number(_) => JsonKind::Integer,
        Value::Array(_) => JsonKind::Array,
        Value::Object(_) => JsonKind::Object,
    };
    Err(InvalidMetadata::ValueNotString {
        param: metadata_param(&key),
        received,
    })
}

fn metadata_param(key: &str) -> String {
    format!("metadata.{key}")
}

/// Request metadata `OpenAI` refuses, reported with its wording, code and parameter.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum InvalidMetadata {
    #[error(
        "Invalid 'metadata': too many properties. Expected an object with at most 16 properties, but got an object with {count} properties instead."
    )]
    TooManyPairs { count: usize },
    #[error("Invalid property name in 'metadata': empty string. Property names must have a minimum length of 1.")]
    EmptyKey,
    #[error(
        "Invalid property name in 'metadata': 'kkk...kkk' is too long. Expected a string with maximum length 64, but got a string with length {length} instead."
    )]
    KeyTooLong { param: String, length: usize },
    #[error(
        "Invalid '{param}': string too long. Expected a string with maximum length 512, but got a string with length {length} instead."
    )]
    ValueTooLong { param: String, length: usize },
    #[error("Invalid type for '{param}': expected a string, but got {received} instead.")]
    ValueNotString { param: String, received: JsonKind },
}

impl InvalidMetadata {
    /// Machine-readable error code for the API error envelope.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::TooManyPairs { .. } => "object_above_max_properties",
            Self::EmptyKey => "empty_property_name",
            Self::KeyTooLong { .. } => "property_name_above_max_length",
            Self::ValueTooLong { .. } => "string_above_max_length",
            Self::ValueNotString { .. } => "invalid_type",
        }
    }

    /// Request parameter the error names.
    #[must_use]
    pub fn param(&self) -> &str {
        match self {
            Self::TooManyPairs { .. } => "metadata",
            Self::EmptyKey => "metadata[]",
            Self::KeyTooLong { param, .. } | Self::ValueTooLong { param, .. } | Self::ValueNotString { param, .. } => {
                param
            }
        }
    }
}

/// Request to create a new conversation.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct CreateConversationRequest {
    /// Optional metadata as a JSON object.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<RequestMetadata>,

    /// Optional initial items to add to the conversation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub items: Option<Vec<InOutItem>>,
}

/// Request to update a conversation's metadata.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct UpdateConversationRequest {
    /// Metadata as a JSON object.
    pub metadata: RequestMetadata,
}

/// Response for a conversation resource.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ConversationResponse {
    /// Unique conversation identifier.
    pub id: String,

    /// Object type, always "conversation".
    pub object: String,

    /// Creation timestamp as Unix timestamp in seconds.
    pub created_at: i64,

    /// Metadata as a JSON object.
    #[serde(default)]
    pub metadata: ConversationMetadata,
}

/// Request to append up to 20 items to a conversation.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct CreateItemRequest {
    /// Items to append in the supplied order.
    pub items: Vec<InOutItem>,
}

impl ConversationResponse {
    /// Create a new conversation response.
    #[must_use]
    pub fn new(id: String, created_at: i64, metadata: ConversationMetadata) -> Self {
        Self {
            id,
            object: "conversation".to_string(),
            created_at,
            metadata,
        }
    }
}

#[cfg(test)]
mod tests;
