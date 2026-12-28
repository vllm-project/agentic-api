//! Schema for the valid initial-input union; invalid JSON kinds are validation-only.
use super::SessionInput;
use utoipa::openapi::schema::{AllOfBuilder, ArrayBuilder, ObjectBuilder, OneOfBuilder, Schema, SchemaType, Type};
use utoipa::openapi::{Ref, RefOr};

impl utoipa::PartialSchema for SessionInput {
    fn schema() -> RefOr<Schema> {
        let items = OneOfBuilder::new()
            .item(Ref::from_schema_name("InputMessage"))
            .item(tagged("function_call", "InputFunctionToolCall"))
            .item(tagged("function_call_output", "FunctionToolResultMessage"));
        OneOfBuilder::new()
            .item(ObjectBuilder::new().schema_type(SchemaType::new(Type::String)))
            .item(ArrayBuilder::new().items(items))
            .into()
    }
}
impl utoipa::ToSchema for SessionInput {}

fn tagged(kind: &str, schema: &str) -> RefOr<Schema> {
    AllOfBuilder::new()
        .item(Ref::from_schema_name(schema))
        .item(
            ObjectBuilder::new()
                .property(
                    "type",
                    ObjectBuilder::new()
                        .schema_type(SchemaType::new(Type::String))
                        .enum_values(Some([kind])),
                )
                .required("type"),
        )
        .into()
}
