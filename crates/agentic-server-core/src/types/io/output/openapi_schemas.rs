//! The `OpenAPI` schema of [`OutputItem`], a `type`-tagged union of the output item schemas.

use super::OutputItem;

impl utoipa::PartialSchema for OutputItem {
    fn schema() -> utoipa::openapi::RefOr<utoipa::openapi::schema::Schema> {
        use utoipa::openapi::Ref;
        use utoipa::openapi::schema::{AllOfBuilder, ObjectBuilder, OneOfBuilder, SchemaType, Type};

        fn tagged(type_value: &str, schema: &str) -> utoipa::openapi::RefOr<utoipa::openapi::schema::Schema> {
            AllOfBuilder::new()
                .item(
                    ObjectBuilder::new()
                        .property(
                            "type",
                            ObjectBuilder::new()
                                .schema_type(SchemaType::new(Type::String))
                                .enum_values(Some([type_value])),
                        )
                        .required("type"),
                )
                .item(Ref::from_schema_name(schema))
                .into()
        }

        OneOfBuilder::new()
            .discriminator(Some(utoipa::openapi::schema::Discriminator::new("type")))
            .item(tagged("message", "OutputMessage"))
            .item(tagged("function_call", "FunctionToolCall"))
            .item(tagged("code_interpreter_call", "CodeInterpreterCall"))
            .item(tagged("tool_search_call", "ToolSearchCall"))
            .item(tagged("tool_search_output", "ToolSearchOutputMessage"))
            .item(tagged("custom_tool_call", "CustomToolCall"))
            .item(tagged("shell_call", "ShellCall"))
            .item(tagged("computer_call", "ComputerCall"))
            .item(tagged("computer_call_output", "ComputerCallOutputMessage"))
            .item(tagged("file_search_call", "FileSearchCall"))
            .item(tagged("web_search_call", "WebSearchCall"))
            .item(tagged("mcp_call", "McpCall"))
            .item(tagged("mcp_list_tools", "McpListTools"))
            .item(tagged("reasoning", "ReasoningOutput"))
            .item(tagged("compaction", "CompactionItem"))
            .item(tagged("multi_agent_call", "MultiAgentCall"))
            .item(tagged("multi_agent_call_output", "MultiAgentCallOutput"))
            .item(tagged("agent_message", "AgentMessage"))
            .into()
    }
}
impl utoipa::ToSchema for OutputItem {
    fn name() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("OutputItem")
    }
}
