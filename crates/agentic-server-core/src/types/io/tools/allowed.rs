//! An entry of an `allowed_tools` tool choice.
//!
//! Each entry kind has its own shape, as the Responses API defines it: a function or custom tool by `name`, a built-in
//! tool by `type` alone, an MCP server by `server_label` (and optionally one of its tools), image generation by
//! `type`. An entry of a type the gateway does not know is kept as sent. Rejected entries fail with the API's wording.

use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

use crate::types::tools::NonEmptyToolName;
use crate::types::tools::names::BuiltInTool;

/// One entry of an `allowed_tools` tool choice.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AllowedTool {
    /// A declared function, by name.
    Function { name: NonEmptyToolName },
    /// A declared custom tool, by name.
    Custom { name: NonEmptyToolName },
    /// A built-in tool, by its wire type.
    BuiltIn(BuiltInSelector),
    /// An MCP server's tools, or one of them by name.
    Mcp {
        server_label: String,
        name: Option<NonEmptyToolName>,
    },
    /// The image generation tool, which the gateway does not provide.
    ImageGeneration,
    /// An entry of a type the gateway does not know, kept as sent.
    Other(UnknownAllowedTool),
}

/// A built-in tool named by an `allowed_tools` entry, with the wire type the entry spelled it as
/// (`web_search_preview` names web search too).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuiltInSelector {
    tool: BuiltInTool,
    wire_type: &'static str,
}

impl BuiltInSelector {
    /// The selector spelled with the tool's own wire type.
    #[must_use]
    pub const fn new(tool: BuiltInTool) -> Self {
        Self {
            tool,
            wire_type: tool.wire_type(),
        }
    }

    /// The built-in tool selected.
    #[must_use]
    pub const fn tool(&self) -> BuiltInTool {
        self.tool
    }

    /// The `type` the entry was written with.
    #[must_use]
    pub const fn wire_type(&self) -> &'static str {
        self.wire_type
    }

    /// The selector an entry of `type_` names: a selectable built-in tool by its own wire type, or web search by one
    /// of its aliases.
    fn from_wire_type(type_: &str) -> Option<Self> {
        SELECTABLE_BUILT_IN_TOOLS
            .into_iter()
            .find(|tool| tool.wire_type() == type_)
            .map(Self::new)
            .or_else(|| {
                WEB_SEARCH_ALIASES
                    .into_iter()
                    .find(|alias| *alias == type_)
                    .map(|wire_type| Self {
                        tool: BuiltInTool::WebSearch,
                        wire_type,
                    })
            })
    }
}

/// The built-in tools an `allowed_tools` entry can select; tool search and the Messages-only web fetch cannot be.
const SELECTABLE_BUILT_IN_TOOLS: [BuiltInTool; 5] = [
    BuiltInTool::FileSearch,
    BuiltInTool::WebSearch,
    BuiltInTool::Shell,
    BuiltInTool::CodeInterpreter,
    BuiltInTool::Computer,
];

/// The other wire types an entry may name web search by.
const WEB_SEARCH_ALIASES: [&str; 2] = ["web_search_preview", "web_search_preview_2025_03_11"];

/// Every entry `type` the gateway reads, in the order an error lists them.
fn supported_types() -> impl Iterator<Item = &'static str> {
    ["function", "custom", "mcp"]
        .into_iter()
        .chain(SELECTABLE_BUILT_IN_TOOLS.into_iter().map(BuiltInTool::wire_type))
        .chain(WEB_SEARCH_ALIASES)
        .chain(["image_generation"])
}

/// An `allowed_tools` entry of a type the gateway does not know, kept as sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownAllowedTool {
    type_: NonEmptyToolName,
    name: Option<NonEmptyToolName>,
}

impl UnknownAllowedTool {
    /// The entry's `type`.
    #[must_use]
    pub fn type_(&self) -> &str {
        self.type_.as_str()
    }

    /// The entry's `name`, if it has one.
    #[must_use]
    pub fn name(&self) -> Option<&str> {
        self.name.as_ref().map(NonEmptyToolName::as_str)
    }
}

/// The fields an entry may carry; which ones it must or must not carry depends on its `type`.
#[derive(Deserialize)]
#[serde(expecting = "an allowed_tools entry object")]
struct Fields {
    #[serde(rename = "type")]
    type_: NonEmptyToolName,
    name: Option<NonEmptyToolName>,
    server_label: Option<String>,
}

impl AllowedTool {
    /// Reads one entry; `path` is where it sits in the request (`tool_choice.tools[0]`), for the error text.
    pub(super) fn from_value(value: serde_json::Value, path: &str) -> Result<Self, String> {
        let fields: Fields = serde_json::from_value(value).map_err(|error| error.to_string())?;
        let missing = |field: &str| format!("Missing required parameter: '{path}.{field}'.");
        let unknown = |field: &str| format!("Unknown parameter: '{path}.{field}'.");
        let name_only = |name: Option<NonEmptyToolName>, server_label: Option<String>| {
            if server_label.is_some() {
                return Err(unknown("server_label"));
            }
            name.ok_or_else(|| missing("name"))
        };
        let no_fields = |name: &Option<NonEmptyToolName>, server_label: &Option<String>| {
            if name.is_some() {
                return Err(unknown("name"));
            }
            if server_label.is_some() {
                return Err(unknown("server_label"));
            }
            Ok(())
        };
        let Fields {
            type_,
            name,
            server_label,
        } = fields;
        match type_.as_str() {
            "function" => Ok(Self::Function {
                name: name_only(name, server_label)?,
            }),
            "custom" => Ok(Self::Custom {
                name: name_only(name, server_label)?,
            }),
            "mcp" => Ok(Self::Mcp {
                server_label: server_label.ok_or_else(|| missing("server_label"))?,
                name,
            }),
            "image_generation" => no_fields(&name, &server_label).map(|()| Self::ImageGeneration),
            "namespace" | "tool_search" => {
                let supported: Vec<String> = supported_types().map(|type_| format!("'{type_}'")).collect();
                let (last, rest) = supported.split_last().expect("the gateway reads some entry types");
                Err(format!(
                    "Invalid value: '{}'. Supported values are: {}, and {last}.",
                    type_.as_str(),
                    rest.join(", ")
                ))
            }
            other => match BuiltInSelector::from_wire_type(other) {
                Some(selector) => no_fields(&name, &server_label).map(|()| Self::BuiltIn(selector)),
                None => Ok(Self::Other(UnknownAllowedTool { type_, name })),
            },
        }
    }

    /// Reads an entry this gateway stored. An earlier version accepted some entries a request may no longer send (a
    /// built-in tool with a `name`, or an `mcp`, `image_generation`, `namespace` or `tool_search` entry kept as an
    /// unknown type); such an entry is read the way that version kept it, so a stored response still continues.
    pub(super) fn from_stored_value(value: serde_json::Value, path: &str) -> Result<Self, String> {
        Self::from_value(value.clone(), path).or_else(|error| {
            let Ok(Fields { type_, name, .. }) = serde_json::from_value::<Fields>(value) else {
                return Err(error);
            };
            // Function and custom entries always needed a name, so no stored entry of theirs fails today.
            if matches!(type_.as_str(), "function" | "custom") {
                return Err(error);
            }
            Ok(match BuiltInSelector::from_wire_type(type_.as_str()) {
                Some(selector) => Self::BuiltIn(selector),
                None => Self::Other(UnknownAllowedTool { type_, name }),
            })
        })
    }

    /// The entry's `type` as it appears on the wire.
    #[must_use]
    pub fn wire_type(&self) -> &str {
        match self {
            Self::Function { .. } => "function",
            Self::Custom { .. } => "custom",
            Self::BuiltIn(selector) => selector.wire_type(),
            Self::Mcp { .. } => "mcp",
            Self::ImageGeneration => "image_generation",
            Self::Other(unknown) => unknown.type_(),
        }
    }

    /// Whether the entry selects `tool`.
    #[must_use]
    pub fn selects(&self, tool: BuiltInTool) -> bool {
        matches!(self, Self::BuiltIn(selector) if selector.tool() == tool)
    }
}

impl Serialize for AllowedTool {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let (name, server_label) = match self {
            Self::Function { name } | Self::Custom { name } => (Some(name), None),
            Self::Mcp { server_label, name } => (name.as_ref(), Some(server_label)),
            Self::Other(unknown) => (unknown.name.as_ref(), None),
            Self::BuiltIn(_) | Self::ImageGeneration => (None, None),
        };
        let mut map = serializer.serialize_map(Some(
            1 + usize::from(name.is_some()) + usize::from(server_label.is_some()),
        ))?;
        map.serialize_entry("type", self.wire_type())?;
        if let Some(server_label) = server_label {
            map.serialize_entry("server_label", server_label)?;
        }
        if let Some(name) = name {
            map.serialize_entry("name", name)?;
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for AllowedTool {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = serde_json::Value::deserialize(deserializer)?;
        Self::from_value(value, "tool_choice.tools[]").map_err(de::Error::custom)
    }
}

#[cfg(feature = "openapi")]
impl utoipa::PartialSchema for AllowedTool {
    fn schema() -> utoipa::openapi::RefOr<utoipa::openapi::schema::Schema> {
        use utoipa::openapi::{
            ObjectBuilder, Ref,
            schema::{OneOfBuilder, SchemaType, Type},
        };
        let tag = |values: &[&'static str]| {
            ObjectBuilder::new()
                .schema_type(SchemaType::new(Type::String))
                .enum_values(Some(values.to_vec()))
        };
        OneOfBuilder::new()
            .item(
                ObjectBuilder::new()
                    .property("type", tag(&["function", "custom"]))
                    .required("type")
                    .property("name", Ref::from_schema_name("NonEmptyToolName"))
                    .required("name"),
            )
            .item(
                ObjectBuilder::new()
                    .property(
                        "type",
                        tag(&supported_types()
                            .filter(|type_| !matches!(*type_, "function" | "custom" | "mcp"))
                            .collect::<Vec<_>>()),
                    )
                    .required("type"),
            )
            .item(
                ObjectBuilder::new()
                    .property("type", tag(&["mcp"]))
                    .required("type")
                    .property(
                        "server_label",
                        ObjectBuilder::new().schema_type(SchemaType::new(Type::String)),
                    )
                    .required("server_label")
                    .property("name", Ref::from_schema_name("NonEmptyToolName")),
            )
            .into()
    }
}

#[cfg(feature = "openapi")]
impl utoipa::ToSchema for AllowedTool {
    fn name() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("AllowedTool")
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn parse(entry: serde_json::Value) -> Result<AllowedTool, String> {
        AllowedTool::from_value(entry, "tool_choice.tools[0]")
    }

    /// The shapes recorded against the Responses API in
    /// `tests/cassettes/tool_choice/allowed-tools-selectors-openai-reference-gpt-5.6-nonstreaming.yaml`; the error
    /// texts are the API's sentences, with the gateway's own list of supported entry types.
    #[test]
    fn entries_follow_the_recorded_api_shapes() {
        let accepted = [
            json!({"type": "function", "name": "get_weather"}),
            json!({"type": "custom", "name": "raw_patch"}),
            json!({"type": "shell"}),
            json!({"type": "code_interpreter"}),
            json!({"type": "web_search"}),
            json!({"type": "web_search_preview"}),
            json!({"type": "file_search"}),
            json!({"type": "image_generation"}),
            json!({"type": "mcp", "server_label": "microsoft_learn"}),
            json!({"type": "mcp", "server_label": "microsoft_learn", "name": "microsoft_docs_search"}),
        ];
        for entry in accepted {
            let tool = parse(entry.clone()).unwrap_or_else(|error| panic!("{entry}: {error}"));
            assert_eq!(serde_json::to_value(&tool).unwrap(), entry, "round trip");
        }
        for (entry, error) in [
            (
                json!({"type": "function"}),
                "Missing required parameter: 'tool_choice.tools[0].name'.",
            ),
            (
                json!({"type": "custom"}),
                "Missing required parameter: 'tool_choice.tools[0].name'.",
            ),
            (
                json!({"type": "shell", "name": "shell"}),
                "Unknown parameter: 'tool_choice.tools[0].name'.",
            ),
            (
                json!({"type": "code_interpreter", "name": "code_interpreter"}),
                "Unknown parameter: 'tool_choice.tools[0].name'.",
            ),
            (
                json!({"type": "web_search", "name": "web_search"}),
                "Unknown parameter: 'tool_choice.tools[0].name'.",
            ),
            (
                json!({"type": "file_search", "name": "file_search"}),
                "Unknown parameter: 'tool_choice.tools[0].name'.",
            ),
            (
                json!({"type": "mcp"}),
                "Missing required parameter: 'tool_choice.tools[0].server_label'.",
            ),
            (
                json!({"type": "namespace", "name": "crm"}),
                "Invalid value: 'namespace'. Supported values are: 'function', 'custom', 'mcp', 'file_search', \
                 'web_search', 'shell', 'code_interpreter', 'computer', 'web_search_preview', \
                 'web_search_preview_2025_03_11', and 'image_generation'.",
            ),
        ] {
            assert_eq!(parse(entry.clone()).unwrap_err(), error, "{entry}");
        }
    }

    #[test]
    fn built_in_entries_name_their_tool_and_keep_their_spelling() {
        for (type_, tool) in [
            ("shell", BuiltInTool::Shell),
            ("computer", BuiltInTool::Computer),
            ("code_interpreter", BuiltInTool::CodeInterpreter),
            ("file_search", BuiltInTool::FileSearch),
            ("web_search", BuiltInTool::WebSearch),
            ("web_search_preview", BuiltInTool::WebSearch),
            ("web_search_preview_2025_03_11", BuiltInTool::WebSearch),
        ] {
            let entry = parse(json!({"type": type_})).unwrap();
            assert!(entry.selects(tool), "{type_}");
            assert_eq!(entry.wire_type(), type_);
        }
    }

    #[test]
    fn unknown_entries_are_kept_as_sent() {
        for entry in [
            json!({"type": "computer_use_preview"}),
            json!({"type": "made_up_tool", "name": "x"}),
        ] {
            let tool = parse(entry.clone()).unwrap();
            assert!(matches!(tool, AllowedTool::Other(_)), "{entry}");
            assert_eq!(serde_json::to_value(&tool).unwrap(), entry);
        }
        for (entry, error) in [
            (json!({"type": ""}), "tool name must not be empty"),
            (json!({"type": 5}), "invalid type: integer `5`, expected a string"),
            (json!({"name": "x"}), "missing field `type`"),
        ] {
            assert_eq!(parse(entry.clone()).unwrap_err(), error, "{entry}");
        }
    }

    #[test]
    fn stored_entries_an_earlier_version_accepted_still_read() {
        for (stored, read) in [
            (json!({"type": "shell", "name": "shell"}), json!({"type": "shell"})),
            (
                json!({"type": "web_search", "name": "web_search"}),
                json!({"type": "web_search"}),
            ),
            (
                json!({"type": "code_interpreter", "name": "code_interpreter"}),
                json!({"type": "code_interpreter"}),
            ),
            (
                json!({"type": "mcp", "name": "docs"}),
                json!({"type": "mcp", "name": "docs"}),
            ),
            (
                json!({"type": "namespace", "name": "crm"}),
                json!({"type": "namespace", "name": "crm"}),
            ),
            (
                json!({"type": "function", "name": "f"}),
                json!({"type": "function", "name": "f"}),
            ),
        ] {
            let tool = AllowedTool::from_stored_value(stored.clone(), "tool_choice.tools[0]")
                .unwrap_or_else(|error| panic!("{stored}: {error}"));
            assert_eq!(serde_json::to_value(&tool).unwrap(), read, "{stored}");
        }
        assert!(AllowedTool::from_stored_value(json!({"type": "function"}), "tool_choice.tools[0]").is_err());
    }
}
