use std::borrow::Cow;

use schemars::JsonSchema;
use serde::Serialize;

use crate::{
    handler::server::tool::IntoCallToolResult,
    model::{CallToolResponse, CallToolResult},
};

/// Json wrapper for structured output
///
/// When used with tools, this wrapper indicates that the value should be
/// serialized as structured JSON content with an associated schema.
/// The framework will place the JSON in the `structured_content` field
/// of the tool result, with a serialized copy in `content` as a text block.
///
/// A `T` whose schema root is not `"type": "object"` (`Vec<U>`, `i32`,
/// `Option<S>`, tagged enums) is listed without `outputSchema` for peers
/// before `2026-07-28`. Non-object values also lose `structuredContent` and
/// reach those peers through the text block.
///
/// With `typed-results` and an explicitly enabled `2027-03-30` revision,
/// return `Json<T>` for any JSON value. The SDK sends one validated value on
/// that revision and wraps non-object types in `{"result": value}` for peers
/// whose revision requires structured content to be an object.
#[expect(clippy::exhaustive_structs, reason = "intentionally exhaustive")]
pub struct Json<T>(pub T);

// Implement JsonSchema for Json<T> to delegate to T's schema
impl<T: JsonSchema> JsonSchema for Json<T> {
    fn schema_name() -> Cow<'static, str> {
        T::schema_name()
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        T::json_schema(generator)
    }
}

// Implementation for Json<T> to create structured content
impl<T: Serialize + JsonSchema + 'static> IntoCallToolResult for Json<T> {
    fn into_call_tool_result(self) -> Result<CallToolResponse, crate::ErrorData> {
        let value = serde_json::to_value(self.0).map_err(|e| {
            crate::ErrorData::internal_error(
                format!("Failed to serialize structured content: {}", e),
                None,
            )
        })?;

        // Avoid creating a duplicate text mirror when the wire carries only
        // the native value.
        #[cfg(feature = "typed-results")]
        if crate::service::originating_protocol_version()
            == Some(crate::model::ProtocolVersion::V_2027_03_30)
        {
            return Ok(CallToolResult {
                structured_content: Some(value),
                ..Default::default()
            }
            .into());
        }
        Ok(CallToolResult::structured(value).into())
    }
}
