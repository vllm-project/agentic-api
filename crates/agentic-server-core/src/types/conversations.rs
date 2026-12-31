//! Types for the OpenAI-compatible Conversations API.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::io::InOutItem;
use super::request_response::{JsonKind, WireJson};

/// Fallback tenant identifier used for unscoped local conversations and standalone response items.
pub const DEFAULT_TENANT_ID: &str = "default_tenant";

const MAX_METADATA_PAIRS: usize = 16;
const MAX_METADATA_KEY_CHARS: usize = 64;
const MAX_METADATA_VALUE_CHARS: usize = 512;

/// String key-value metadata of a conversation, response, vector store or Agents session.
///
/// Decoding keeps what the client sent, so rows saved before the limits applied still load. Request admission checks
/// the limits with [`Self::ensure_within_limits`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema), schema(value_type = BTreeMap<String, String>))]
pub struct ConversationMetadata(BTreeMap<String, WireJson>);

impl ConversationMetadata {
    #[must_use]
    pub const fn new() -> Self {
        Self(BTreeMap::new())
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The string stored under `key`.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&str> {
        match self.0.get(key) {
            Some(WireJson::String(value)) => Some(value),
            _ => None,
        }
    }

    /// Checks the metadata of a request: at most 16 pairs, keys of 1 to 64 characters, string values of up to 512.
    ///
    /// # Errors
    ///
    /// Returns [`InvalidMetadata`] for the first rule the metadata breaks.
    pub fn ensure_within_limits(&self) -> Result<(), InvalidMetadata> {
        if self.0.len() > MAX_METADATA_PAIRS {
            return Err(InvalidMetadata::TooManyPairs { count: self.0.len() });
        }
        for (key, value) in &self.0 {
            let length = key.chars().count();
            if length == 0 {
                return Err(InvalidMetadata::EmptyKey);
            }
            let param = || format!("metadata.{key}");
            if length > MAX_METADATA_KEY_CHARS {
                let start: String = key.chars().take(3).collect();
                let end: String = key.chars().skip(length - 3).collect();
                return Err(InvalidMetadata::KeyTooLong {
                    param: param(),
                    excerpt: format!("{start}...{end}"),
                    length,
                });
            }
            let WireJson::String(value) = value else {
                return Err(InvalidMetadata::ValueNotString {
                    param: param(),
                    received: value.kind(),
                });
            };
            let length = value.chars().count();
            if length > MAX_METADATA_VALUE_CHARS {
                return Err(InvalidMetadata::ValueTooLong { param: param(), length });
            }
        }
        Ok(())
    }
}

impl<const N: usize> From<[(String, String); N]> for ConversationMetadata {
    fn from(pairs: [(String, String); N]) -> Self {
        Self(pairs.map(|(key, value)| (key, WireJson::String(value))).into())
    }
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
        "Invalid property name in 'metadata': '{excerpt}' is too long. Expected a string with maximum length 64, but got a string with length {length} instead."
    )]
    KeyTooLong {
        param: String,
        excerpt: String,
        length: usize,
    },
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
    pub metadata: Option<ConversationMetadata>,

    /// Optional initial items to add to the conversation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub items: Option<Vec<InOutItem>>,
}

/// Request to update a conversation's metadata.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct UpdateConversationRequest {
    /// Metadata as a JSON object.
    pub metadata: ConversationMetadata,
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
