use std::sync::Arc;

use serde_json::{Value, json};

use super::{
    ClientLifecycleMode, Peer, RoleClient, RunningService, Service, ServiceError, ToolValidation,
};
use crate::{
    model::{
        CallToolRequestParams, CallToolResult, ContentBlock, DEFAULT_MRTR_MAX_ROUNDS, JsonObject,
        ProtocolVersion, ServerResult, Tool, TypedResultError::Invalid, TypedResultLimits,
        TypedToolResult,
    },
    typed_results::{PreparedTool, clean},
};

impl ClientLifecycleMode {
    /// Prefer typed results on 2027-03-30, negotiate 2026-07-28 when needed,
    /// and retain the initialize fallback for legacy servers.
    pub fn auto() -> Self {
        Self::Auto {
            preferred_versions: vec![ProtocolVersion::V_2027_03_30, ProtocolVersion::V_2026_07_28],
            legacy_version: Some(ProtocolVersion::LATEST_WITH_INITIALIZE),
        }
    }
}

impl Peer<RoleClient> {
    pub(super) fn uses_typed_results(&self) -> bool {
        self.client_request_metadata
            .get()
            .is_some_and(|metadata| metadata.protocol_version == ProtocolVersion::V_2027_03_30)
    }

    /// Change local validation budgets for subsequent calls on this connection.
    /// Does not change the negotiated revision or transport response limits.
    pub fn set_typed_result_limits(&self, limits: TypedResultLimits) {
        *self
            .state
            .typed_result_limits
            .write()
            .unwrap_or_else(|p| p.into_inner()) = limits;
    }

    pub(super) async fn pin_tool(
        &self,
        params: &CallToolRequestParams,
        supplied: Option<&Tool>,
    ) -> Result<Option<PreparedTool>, ServiceError> {
        if !self.uses_typed_results() {
            return Ok(None);
        }
        let limits = *self
            .state
            .typed_result_limits
            .read()
            .unwrap_or_else(|p| p.into_inner());
        let tools;
        let definition = if let Some(tool) = supplied {
            if tool.name != params.name {
                return Err(Invalid("mismatched tool name").into());
            }
            tool
        } else {
            tools = self.list_all_tools().await?;
            let mut matches = tools.iter().filter(|tool| tool.name == params.name);
            let tool = matches.next().ok_or(Invalid("missing tool definition"))?;
            if matches.next().is_some() {
                return Err(Invalid("ambiguous tool definition").into());
            }
            tool
        };
        Ok(Some(PreparedTool::new(definition, limits)?))
    }
}

impl<S: Service<RoleClient>> RunningService<RoleClient, S> {
    /// Execute once, handling input rounds and returning a validated envelope
    /// to the host. Requires the 2027-03-30 revision. Check `is_error` before
    /// using the value or call [`TypedToolResult::into_value`].
    pub async fn call_tool_typed(
        &self,
        params: CallToolRequestParams,
    ) -> Result<TypedToolResult, ServiceError> {
        self.typed_call(params, None).await
    }

    /// Use a definition already discovered on this connection, under the same
    /// authorization context. Refresh it after any identity or listing change.
    pub async fn call_tool_typed_with_definition(
        &self,
        params: CallToolRequestParams,
        definition: &Tool,
    ) -> Result<TypedToolResult, ServiceError> {
        self.typed_call(params, Some(definition)).await
    }

    async fn typed_call(
        &self,
        params: CallToolRequestParams,
        definition: Option<&Tool>,
    ) -> Result<TypedToolResult, ServiceError> {
        if !self.peer.uses_typed_results() {
            return Err(Invalid("typed results were not negotiated").into());
        }
        let validation = ToolValidation {
            pinned: self.peer.pin_tool(&params, definition).await?,
            render: false,
        };
        match self
            .tool_result(params, DEFAULT_MRTR_MAX_ROUNDS, validation)
            .await?
        {
            ServerResult::TypedToolResult(reply) => Ok(reply),
            _ => Err(ServiceError::UnexpectedResponse),
        }
    }

    /// Return the native program value without MCP metadata. Catch execution
    /// failures via [`ServiceError::ToolExecution`]. On earlier revisions
    /// preserve structured content (even `null` and `{"result": ...}`), then
    /// fall back to a single text string or the array of content blocks.
    pub async fn call_tool_value(
        &self,
        params: CallToolRequestParams,
    ) -> Result<Value, ServiceError> {
        self.value_call(params, None).await
    }

    /// Like [`Self::call_tool_value`], using an existing discovery snapshot.
    /// Reuse only on the same connection and under the same authorization
    /// context. Refresh it when the listing or identity changes. Earlier
    /// revisions preserve their structured value or fall back to content.
    pub async fn call_tool_value_with_definition(
        &self,
        params: CallToolRequestParams,
        definition: &Tool,
    ) -> Result<Value, ServiceError> {
        self.value_call(params, Some(definition)).await
    }

    async fn value_call(
        &self,
        params: CallToolRequestParams,
        definition: Option<&Tool>,
    ) -> Result<Value, ServiceError> {
        if self.peer.uses_typed_results() {
            return self.typed_call(params, definition).await?.into_value();
        }
        let reply = self.call_tool(params).await?;
        if reply.is_error == Some(true) {
            return Err(ServiceError::ToolExecution(
                reply
                    .content
                    .iter()
                    .find_map(ContentBlock::as_text)
                    .map(|text| text.text.clone())
                    .unwrap_or_else(|| "Tool execution failed".into()),
            ));
        }
        let mut value = match reply.structured_content {
            Some(value) => value,
            None => match reply.content.as_slice() {
                [ContentBlock::Text(text)] => return Ok(Value::String(text.text.clone())),
                _ => serde_json::to_value(reply.content)
                    .map_err(|_| ServiceError::UnexpectedResponse)?,
            },
        };
        clean(&mut value, true);
        Ok(value)
    }

    /// Return a validated program value alongside its runtime schema. Keep the
    /// schema in the host. Requires the 2027-03-30 revision.
    pub async fn call_tool_value_with_schema(
        &self,
        params: CallToolRequestParams,
    ) -> Result<(Value, Arc<JsonObject>), ServiceError> {
        let reply = self.call_tool_typed(params).await?;
        let schema = reply.result_schema.clone();
        Ok((reply.into_value()?, schema))
    }
}

impl TypedToolResult {
    /// Strip host metadata and surface execution failures as Rust errors.
    pub fn into_value(mut self) -> Result<Value, ServiceError> {
        if self.is_error {
            let Value::String(message) = self.result else {
                return Err(Invalid("expected string error").into());
            };
            return Err(ServiceError::ToolExecution(message));
        }
        clean(&mut self.result, true);
        Ok(self.result)
    }

    pub(super) fn into_chat(mut self) -> CallToolResult {
        clean(&mut self.result, true);
        let mut content = Vec::new();
        // Avoid cloning a large result unless there is a payload to replace.
        let mut display = (!self.block_paths.is_empty()).then(|| self.result.clone());
        if let Some(display) = &mut display {
            for path in self.block_paths {
                if let Some(item) = display.pointer_mut(&path)
                    && let Ok(block) = serde_json::from_value::<ContentBlock>(item.clone())
                    && !matches!(block, ContentBlock::Text(_))
                {
                    content.push(block);
                    *item = json!({"attachment": content.len(), "type":item["type"]});
                }
            }
        }
        let text = match display.as_ref().unwrap_or(&self.result) {
            Value::String(s) => s.clone(),
            value => value.to_string(),
        };
        content.insert(0, ContentBlock::text(text));
        CallToolResult {
            content,
            structured_content: (!self.is_error).then_some(self.result),
            result_schema: Some(self.result_schema),
            is_error: Some(self.is_error),
            meta: self.meta,
            ..Default::default()
        }
    }
}
