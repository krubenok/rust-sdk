//! SEP-3676 fixtures. The SDK owns negotiation, validation and wire encoding.

use std::borrow::Cow;

use rmcp::{ErrorData, RoleServer, ServerHandler, model::*, object, service::RequestContext};
use serde_json::{Value, json};

#[derive(Clone)]
pub(super) struct TypedTools(Vec<Tool>);

impl TypedTools {
    pub(super) fn new() -> Self {
        let tool = |name, input: JsonObject, output: JsonObject| {
            Tool::new_with_raw(name, None, input).with_raw_output_schema(output.into())
        };
        let empty = || object!({"type": "object"});
        let echo = |name, key: &str, schema: JsonObject| {
            let input =
                object!({"type": "object", "properties": { (key): schema }, "required": [key]});
            tool(name, input, schema)
        };

        Self(vec![
            tool(
                "typed_lookup",
                object!({"type": "object", "properties": {"fail": {"type": "boolean"}}}),
                object!({"anyOf": [{"type": "integer", "minimum": 0}, {"type": "null"}]}),
            ),
            tool("typed_log", empty(), object!({"type": "string"})),
            tool("typed_notify", empty(), object!({"type": "null"})),
            tool("typed_pause", empty(), object!({"type": "integer"})),
            tool("typed_query", empty(), object!({})),
            tool(
                "typed_record",
                empty(),
                object!({
                    "type": "object",
                    "properties": {"enabled": {"type": "boolean"}, "audience": {"type": "string"}},
                    "required": ["enabled", "audience"]
                }),
            ),
            echo(
                "typed_custom",
                "items",
                object!({"type":"array","items":{"anyOf":[
                    {"$ref":"urn:mcp:content-block"},
                    {"type":"object","properties":{
                        "type":{"const":"example/chart"},
                        "values":{"type":"array","items":{"type":"number"}}
                    },"required":["type","values"]}
                ]}}),
            ),
            echo("typed_media", "image", object!({"$ref": "urn:mcp:image"})),
            echo(
                "typed_mixed",
                "items",
                object!({"type": "array", "items": {"$ref": "urn:mcp:content-block"}}),
            ),
        ])
    }
}

impl ServerHandler for TypedTools {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
    }

    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        Cow::Borrowed(&[
            ProtocolVersion::V_2027_03_30,
            ProtocolVersion::V_2026_07_28,
            ProtocolVersion::V_2025_11_25,
        ])
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        self.0.iter().find(|tool| tool.name == name).cloned()
    }

    async fn list_tools(
        &self,
        _: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        Ok(ListToolsResult {
            tools: self.0.clone(),
            ..Default::default()
        })
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let mut args = request.arguments.unwrap_or_default();
        let reply = match request.name.as_ref() {
            "typed_lookup" if args.get("fail") == Some(&Value::Bool(true)) => {
                CallToolResult::error(vec![ContentBlock::text("Lookup rejected")])
            }
            "typed_lookup" => CallToolResult::structured(json!(0)),
            "typed_log" => CallToolResult::structured(json!("Build failed.\nMissing file: main.ts")),
            "typed_notify" => CallToolResult::structured(Value::Null),
            "typed_pause" if request.request_state.as_deref() != Some("resume") => {
                return Ok(InputRequiredResult::from_request_state("resume").into());
            }
            "typed_pause" => CallToolResult::structured(json!(42)),
            "typed_query" => CallToolResult::structured(json!([])).with_result_schema(object!({
                "type": "array",
                "items": {"type": "object", "properties": {"id": {"type": "integer"}}, "required": ["id"]}
            })),
            "typed_record" => CallToolResult::structured(json!({"enabled": false, "audience": "developers"})),
            "typed_media" => CallToolResult::structured(args.remove("image").unwrap_or_default()),
            "typed_mixed" | "typed_custom" => {
                CallToolResult::structured(args.remove("items").unwrap_or_default())
            }
            _ => return Err(ErrorData::invalid_params("Unknown tool", None)),
        };
        Ok(reply.into())
    }
}
