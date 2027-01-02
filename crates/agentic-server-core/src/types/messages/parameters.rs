//! Typed Messages parameters shared by admission, fingerprints, and forwarding.

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::fmt;
use thiserror::Error;
#[cfg(feature = "openapi")]
use utoipa::{
    PartialSchema, ToSchema,
    openapi::{
        ObjectBuilder, RefOr,
        schema::{AnyOfBuilder, Schema, Type},
    },
};

pub use crate::types::RequestField;

/// Optional wire field whose present value must satisfy its type, including rejecting null.
pub(super) fn present_value<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(deserializer).map(Some)
}

/// Known thinking parameters validate their payload; future provider types retain all fields.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub enum ThinkingConfig {
    Known(KnownThinkingConfig),
    Other(ProviderThinkingConfig),
}

impl<'de> Deserialize<'de> for ThinkingConfig {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        // A malformed known type must not fall through to the opaque provider form.
        let known = KnownThinkingConfig::deserialize(&value).map_err(serde::de::Error::custom)?;
        match known {
            KnownThinkingConfig::Unknown => ProviderThinkingConfig::deserialize(value)
                .map(Self::Other)
                .map_err(serde::de::Error::custom),
            known => Ok(Self::Known(known)),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum KnownThinkingConfig {
    Enabled {
        budget_tokens: u32,
        #[serde(flatten)]
        extra: HashMap<String, Value>,
    },
    BetweenTools {
        #[serde(flatten)]
        extra: HashMap<String, Value>,
    },
    Adaptive {
        #[serde(flatten)]
        extra: HashMap<String, Value>,
    },
    Disabled {
        #[serde(flatten)]
        extra: HashMap<String, Value>,
    },
    #[serde(other)]
    Unknown,
}

/// A provider thinking configuration the gateway forwards without interpreting.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ProviderThinkingConfig {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(flatten)]
    pub extra: HashMap<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct CacheControl {
    #[serde(rename = "type")]
    pub kind: CacheControlKind,
    #[serde(default, skip_serializing_if = "RequestField::is_missing")]
    #[cfg_attr(feature = "openapi", schema(value_type = Option<String>))]
    pub ttl: RequestField<String>,
    #[serde(flatten)]
    pub extra: HashMap<String, Value>,
}

impl PartialEq for CacheControl {
    fn eq(&self, other: &Self) -> bool {
        // Older thread checkpoints omitted a null TTL. Both spellings select the same cache policy.
        let Self { kind, ttl, extra } = self;
        kind == &other.kind && ttl.as_ref() == other.ttl.as_ref() && extra == &other.extra
    }
}

/// Known cache-control types stay typed; future spellings are preserved verbatim.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheControlKind {
    Ephemeral,
    #[serde(untagged)]
    Other(String),
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct McpServer {
    #[serde(flatten)]
    pub configuration: McpServerFingerprint,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authorization_token: Option<String>,
}

#[derive(Debug, PartialEq, Eq, Error)]
pub(crate) enum McpServerValidationError {
    #[error("MCP server names must be non-empty")]
    EmptyName,
    #[error("Messages MCP connector requires URL servers")]
    UnsupportedType,
    #[error("Messages MCP server URLs must use HTTPS")]
    InsecureUrl,
    #[error("Messages MCP connector uses mcp_toolset; move legacy tool_configuration to default_config/configs")]
    LegacyToolConfiguration,
}

impl McpServer {
    /// Validate local execution without narrowing upstream-only serde or fingerprints.
    pub(crate) fn validate_connector(&self) -> Result<(), McpServerValidationError> {
        let config = &self.configuration;
        if config.name.is_empty() {
            return Err(McpServerValidationError::EmptyName);
        }
        if config.kind != "url" {
            return Err(McpServerValidationError::UnsupportedType);
        }
        if !config.url.starts_with("https://") {
            return Err(McpServerValidationError::InsecureUrl);
        }
        if config.tool_configuration.is_some() {
            return Err(McpServerValidationError::LegacyToolConfiguration);
        }
        Ok(())
    }
}

impl fmt::Debug for McpServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("McpServer")
            .field("name", &self.configuration.name)
            .field(
                "authorization_token",
                &self.authorization_token.as_ref().map(|_| "[redacted]"),
            )
            .finish_non_exhaustive()
    }
}

/// Includes all configuration fields, but cannot contain an authorization token.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct McpServerFingerprint {
    #[serde(rename = "type")]
    pub kind: String,
    pub name: String,
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_configuration: Option<McpToolConfiguration>,
    #[serde(flatten)]
    pub extra: HashMap<String, Value>,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct McpToolConfiguration {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_tools: Option<Vec<String>>,
    #[serde(flatten)]
    pub extra: HashMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "openapi", schema(as = MessagesContextManagement))]
pub struct ContextManagement {
    #[serde(default, skip_serializing_if = "RequestField::is_missing")]
    #[cfg_attr(feature = "openapi", schema(value_type = Option<Vec<ContextEdit>>))]
    pub edits: RequestField<Vec<ContextEdit>>,
    #[serde(flatten)]
    pub extra: HashMap<String, Value>,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(tag = "type")]
pub enum ContextEdit {
    #[serde(rename = "clear_thinking_20251015")]
    ClearThinking {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        keep: Option<ThinkingKeep>,
        #[serde(flatten)]
        extra: HashMap<String, Value>,
    },
    #[serde(other)]
    Unsupported,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(untagged)]
pub enum ThinkingKeep {
    All(KeepAll),
    AllTurns(AllThinkingTurns),
    Recent(ThinkingTurns),
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum KeepAll {
    All,
}

/// The object spelling of `keep: "all"`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct AllThinkingTurns {
    #[serde(rename = "type")]
    pub kind: KeepAll,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(untagged)]
pub enum Container {
    Id(String),
    Configuration(ContainerConfig),
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ContainerConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skills: Option<Vec<ContainerSkill>>,
    #[serde(flatten)]
    pub extra: HashMap<String, Value>,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ContainerSkill {
    #[serde(rename = "type")]
    pub kind: String,
    pub skill_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(flatten)]
    pub extra: HashMap<String, Value>,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Fallback {
    pub model: String,
    #[serde(flatten)]
    pub extra: HashMap<String, Value>,
}

/// Compaction is passed through for ordinary Messages and refused for threads.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct CompactionConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(flatten)]
    pub extra: HashMap<String, Value>,
}

/// Anthropic accepts default routing or an explicitly ordered fallback chain.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(untagged)]
pub enum Fallbacks {
    Default(DefaultFallbackRouting),
    Models(Vec<Fallback>),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "lowercase")]
pub enum DefaultFallbackRouting {
    Default,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ThinkingTurns {
    #[serde(rename = "type")]
    pub kind: ThinkingTurnsKind,
    pub value: u32,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum ThinkingTurnsKind {
    ThinkingTurns,
}

#[cfg(feature = "openapi")]
impl PartialSchema for ThinkingConfig {
    fn schema() -> RefOr<Schema> {
        AnyOfBuilder::new()
            .item(KnownThinkingConfig::schema())
            .item(ProviderThinkingConfig::schema())
            .into()
    }
}
#[cfg(feature = "openapi")]
impl ToSchema for ThinkingConfig {}

#[cfg(feature = "openapi")]
impl PartialSchema for CacheControlKind {
    fn schema() -> RefOr<Schema> {
        ObjectBuilder::new().schema_type(Type::String).into()
    }
}
#[cfg(feature = "openapi")]
impl ToSchema for CacheControlKind {}

#[cfg(test)]
mod tests;
