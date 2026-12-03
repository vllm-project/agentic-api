//! The `type` of an `allowed_tools` entry in `tool_choice`.

use serde::{Deserialize, Serialize};

use crate::types::tools::NonEmptyToolName;

/// The `type` of an `allowed_tools` entry. The types the gateway reads are variants; any other
/// non-empty type is kept as sent. It is read through [`NonEmptyToolName`], so a malformed type
/// fails with that type's error.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "NonEmptyToolName", into = "String")]
pub enum AllowedToolType {
    Function,
    Custom,
    FileSearch,
    WebSearch,
    Other(UnknownAllowedToolType),
}

/// An `allowed_tools` entry type the gateway does not read, kept as sent. Only a type that is none
/// of the other [`AllowedToolType`] variants becomes one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownAllowedToolType(NonEmptyToolName);

impl AllowedToolType {
    /// The type as it appears on the wire.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Function => "function",
            Self::Custom => "custom",
            Self::FileSearch => "file_search",
            Self::WebSearch => "web_search",
            Self::Other(UnknownAllowedToolType(type_)) => type_.as_str(),
        }
    }
}

impl From<NonEmptyToolName> for AllowedToolType {
    fn from(type_: NonEmptyToolName) -> Self {
        match type_.as_str() {
            "function" => Self::Function,
            "custom" => Self::Custom,
            "file_search" => Self::FileSearch,
            "web_search" => Self::WebSearch,
            _ => Self::Other(UnknownAllowedToolType(type_)),
        }
    }
}

impl From<AllowedToolType> for String {
    fn from(type_: AllowedToolType) -> Self {
        match type_ {
            AllowedToolType::Other(UnknownAllowedToolType(type_)) => type_.into(),
            known => known.as_str().to_owned(),
        }
    }
}
