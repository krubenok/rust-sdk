//! Adapt one tool handler to the negotiated discovery and result contracts.

use std::sync::Arc;

use serde_json::{Value, json};

use super::ServerHandler;
use crate::{
    model::{
        CallToolRequestParams, CallToolResult, ContentBlock, ErrorData, JsonObject,
        ListToolsResult, ProtocolVersion, ResultType, ServerResult, Tool, TypedResultError,
        TypedToolResult,
    },
    typed_results::{PreparedTool, clean, schema::legacy_schema},
};

const MARCH: ProtocolVersion = ProtocolVersion::V_2027_03_30;

fn wrap(schema: &JsonObject) -> bool {
    schema.get("type").and_then(Value::as_str) != Some("object")
}

fn invalid(error: TypedResultError) -> ErrorData {
    ErrorData::internal_error(error.to_string(), None)
}

pub(super) fn project_listing(
    server: &impl ServerHandler,
    page: &mut ListToolsResult,
    version: Option<&ProtocolVersion>,
) -> Result<(), ErrorData> {
    if version == Some(&MARCH) {
        page.tools.retain(|tool| tool.output_schema.is_some());
        for tool in &page.tools {
            PreparedTool::new(tool, server.typed_result_limits()).map_err(invalid)?;
        }
    } else if server.supported_protocol_versions().contains(&MARCH) {
        for tool in &mut page.tools {
            legacy_schema(&mut tool.input_schema, false);
            if let Some(schema) = &mut tool.output_schema {
                let needs_wrap =
                    version.is_none_or(ProtocolVersion::has_initialize) && wrap(schema);
                legacy_schema(schema, needs_wrap);
            }
        }
    }
    Ok(())
}

pub(super) enum Projection {
    Released,
    Wrapped,
    Typed(Box<PreparedTool>),
}

impl Projection {
    pub fn prepare(
        server: &impl ServerHandler,
        request: &CallToolRequestParams,
        version: Option<&ProtocolVersion>,
        lookup: impl FnOnce(&str) -> Option<Tool>,
    ) -> Result<Self, ErrorData> {
        if version == Some(&MARCH) {
            let tool = lookup(&request.name)
                .filter(|t| t.name == request.name && t.output_schema.is_some())
                .ok_or_else(|| ErrorData::invalid_params("tool not found", None))?;
            let tool = PreparedTool::new(&tool, server.typed_result_limits()).map_err(invalid)?;
            return Ok(Self::Typed(Box::new(tool)));
        }
        if version.is_none_or(ProtocolVersion::has_initialize)
            && server.supported_protocol_versions().contains(&MARCH)
            && lookup(&request.name)
                .and_then(|t| t.output_schema)
                .is_some_and(|s| wrap(&s))
        {
            return Ok(Self::Wrapped);
        }
        Ok(Self::Released)
    }

    pub fn argument_error(
        &self,
        request: &CallToolRequestParams,
    ) -> Result<Option<TypedToolResult>, ErrorData> {
        if let Self::Typed(tool) = self
            && let Err(error) = tool.check_input(request.arguments.as_ref())
        {
            if matches!(error, TypedResultError::ResourceLimit(_)) {
                return Err(invalid(error));
            }
            return Ok(Some(execution_error("Invalid tool arguments".into())));
        }
        Ok(None)
    }

    pub fn complete(self, mut reply: CallToolResult) -> Result<ServerResult, ErrorData> {
        if matches!(self, Self::Wrapped)
            && let Some(value) = reply.structured_content.take()
        {
            reply.structured_content = Some(json!({"result":value}));
        }
        let Self::Typed(tool) = self else {
            return Ok(ServerResult::CallToolResult(reply));
        };
        let mut typed = if reply.is_error == Some(true) {
            let message = reply
                .content
                .iter()
                .find_map(ContentBlock::as_text)
                .map(|text| text.text.clone())
                .unwrap_or_else(|| "Tool execution failed".into());
            execution_error(message)
        } else {
            let mut value = match (reply.structured_content, reply.content.as_slice()) {
                (Some(value), _) => value,
                (None, [ContentBlock::Text(text)]) => Value::String(text.text.clone()),
                _ => return Err(ErrorData::internal_error("missing tool result", None)),
            };
            clean(&mut value, false);
            TypedToolResult {
                result_type: ResultType::COMPLETE,
                result_schema: reply
                    .result_schema
                    .unwrap_or_else(|| tool.runtime_schema(&value)),
                result: value,
                meta: None,
                is_error: false,
                extra: JsonObject::new(),
                block_paths: Vec::new(),
            }
        };
        typed.meta = reply.meta;
        tool.validate(&mut typed, false).map_err(invalid)?;
        Ok(ServerResult::TypedToolResult(typed))
    }
}

fn execution_error(message: String) -> TypedToolResult {
    TypedToolResult {
        result_type: ResultType::COMPLETE,
        result: Value::String(message),
        result_schema: Arc::new(crate::object!({"type":"string"})),
        is_error: true,
        meta: None,
        extra: JsonObject::new(),
        block_paths: Vec::new(),
    }
}
