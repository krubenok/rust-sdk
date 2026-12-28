//! One validation boundary for preparing and consuming SEP-3676 tool calls.

pub(crate) mod schema;
#[cfg(test)]
mod tests;

use std::sync::Arc;

use serde_json::Value;

use self::schema::Schema;
use crate::model::{
    JsonObject, Tool, TypedResultError as Error, TypedResultLimits as Limits, TypedToolResult,
};

pub(crate) fn check_definition(tool: &Tool) -> Result<(), Error> {
    if tool.input_schema.get("type").and_then(Value::as_str) != Some("object") {
        return Err(Error::Invalid("inputSchema must describe an object"));
    }
    if tool.output_schema.is_none() {
        return Err(Error::Invalid("missing outputSchema"));
    }
    Ok(())
}

/// A snapshot scoped to a single call. No peer-supplied IDs or validators
/// outlive that call or bleed into a different authorization context.
pub(crate) struct PreparedTool {
    output: Arc<JsonObject>,
    validator: Schema,
    limits: Limits,
    #[cfg(feature = "server")]
    input: Schema,
}

impl PreparedTool {
    pub fn new(tool: &Tool, limits: Limits) -> Result<Self, Error> {
        check_definition(tool)?;
        let output = tool.output_schema.clone().expect("checked above");
        // Compile inputs for both roles to resolve references before execution.
        let input = Schema::compile(&tool.input_schema, None, true, &limits)?;
        #[cfg(not(feature = "server"))]
        drop(input);
        let validator = Schema::compile(&output, None, false, &limits)?;
        Ok(Self {
            output,
            validator,
            limits,
            #[cfg(feature = "server")]
            input,
        })
    }

    #[cfg(feature = "server")]
    pub fn check_input(&self, args: Option<&JsonObject>) -> Result<(), Error> {
        self.input.check(
            &Value::Object(args.cloned().unwrap_or_default()),
            "arguments",
        )
    }

    #[cfg(feature = "server")]
    pub fn runtime_schema(&self, value: &Value) -> Arc<JsonObject> {
        schema::narrow(&self.output, value, &self.limits)
            .map(Arc::new)
            .unwrap_or_else(|| self.output.clone())
    }

    pub fn validate(&self, reply: &mut TypedToolResult, render: bool) -> Result<(), Error> {
        if !reply.result_type.is_complete()
            || reply.extra.contains_key("content")
            || reply.extra.contains_key("structuredContent")
            || reply
                .extra
                .get("annotations")
                .is_some_and(|v| !v.is_object() || v.get("audience").is_some())
        {
            return Err(Error::Invalid("unexpected envelope fields"));
        }
        let mut envelope = Budget::schema(&self.limits);
        envelope.object(&reply.result_schema, 0)?;
        envelope.object(&reply.extra, 0)?;
        if let Some(meta) = &reply.meta {
            envelope.object(meta, 0)?;
        }
        let mut result = Budget::result(&self.limits);
        result.visit(&reply.result, 0)?;
        if reply.is_error {
            return if reply.result.is_string()
                && reply.result_schema.as_ref() == &crate::object!({"type":"string"})
            {
                Ok(())
            } else {
                Err(Error::Invalid("malformed execution error"))
            };
        }
        let mut validate = |schema: &Schema, name| {
            // A runtime pointer can reach a block in a named discovery
            // document's $defs, even if the runtime schema has no MCP URN.
            if render && result.has_media && (schema.has_blocks || self.validator.has_blocks) {
                // Only paths matched by the immutable MCP definitions become
                // attachments. A domain record may have a "type" field too.
                let evaluation = schema.validator.evaluate(&reply.result);
                if !evaluation.is_valid() {
                    return Err(Error::Invalid(name));
                }
                for entry in evaluation.iter_annotations() {
                    if entry.schema_location == "urn:mcp:content-block#" {
                        reply
                            .block_paths
                            .push(entry.instance_location.as_str().to_owned());
                    }
                }
                Ok(())
            } else {
                schema.check(&reply.result, name)
            }
        };
        validate(&self.validator, "outputSchema")?;
        if reply.result_schema != self.output {
            let runtime = Schema::compile(
                &reply.result_schema,
                Some(&self.output),
                false,
                &self.limits,
            )?;
            validate(&runtime, "resultSchema")?;
        }
        Ok(())
    }
}

// Distinguish a content block from an application record that happens to
// contain "type", "audience", or "_meta". Do not load the referenced URI.
fn block(map: &JsonObject) -> Option<&str> {
    let kind = map.get("type")?.as_str()?;
    let string = |key: &str| map.get(key).is_some_and(Value::is_string);
    match kind {
        "text" if string("text") => Some(kind),
        "audio" | "image" if string("data") && string("mimeType") => Some(kind),
        "resource_link" if string("uri") && string("name") => Some(kind),
        "resource"
            if map.get("resource").is_some_and(|r| {
                r.get("uri").is_some_and(Value::is_string)
                    && (r.get("text").is_some_and(Value::is_string)
                        || r.get("blob").is_some_and(Value::is_string))
            }) =>
        {
            Some(kind)
        }
        _ => None,
    }
}

/// Strip MCP audience on the server, and host-only block metadata at the
/// program boundary. Preserve unrelated domain records and other annotations.
pub(crate) fn clean(value: &mut Value, program: bool) {
    match value {
        Value::Object(map) => {
            if let Some(kind) = block(map) {
                if program {
                    if kind == "resource"
                        && let Some(resource) =
                            map.get_mut("resource").and_then(Value::as_object_mut)
                    {
                        resource.remove("_meta");
                    }
                    map.remove("_meta");
                } else if let Some(annotations) =
                    map.get_mut("annotations").and_then(Value::as_object_mut)
                {
                    annotations.remove("audience");
                }
            }
            for child in map.values_mut() {
                clean(child, program);
            }
        }
        Value::Array(items) => {
            for child in items {
                clean(child, program);
            }
        }
        _ => {}
    }
}

struct Budget {
    depth: usize,
    nodes: usize,
    bytes: usize,
    media: Option<usize>,
    result: bool,
    has_media: bool,
}

impl Budget {
    fn schema(limits: &Limits) -> Self {
        Self {
            depth: limits.max_depth,
            nodes: limits.max_schema_nodes,
            bytes: limits.max_schema_bytes,
            media: None,
            result: false,
            has_media: false,
        }
    }

    fn result(limits: &Limits) -> Self {
        Self {
            depth: limits.max_depth,
            nodes: limits.max_result_nodes.unwrap_or(usize::MAX),
            bytes: limits.max_result_bytes.unwrap_or(usize::MAX),
            media: limits.max_media_bytes,
            result: true,
            has_media: false,
        }
    }

    fn object(&mut self, map: &JsonObject, depth: usize) -> Result<(), Error> {
        if self.result
            && let Some(kind) = block(map)
        {
            if map
                .get("annotations")
                .and_then(|v| v.get("audience"))
                .is_some()
            {
                return Err(Error::Invalid("audience on MCP block"));
            }
            self.has_media |= kind != "text";
            let media = match kind {
                "audio" | "image" => map.get("data"),
                "resource" => map.get("resource").and_then(|r| r.get("blob")),
                _ => None,
            };
            if let (Some(remaining), Some(data)) = (&mut self.media, media.and_then(Value::as_str))
            {
                let size = data.trim_end_matches('=').len().saturating_mul(3) / 4;
                *remaining = remaining
                    .checked_sub(size)
                    .ok_or(Error::ResourceLimit("media bytes"))?;
            }
        }
        for (key, item) in map {
            self.bytes = self
                .bytes
                .checked_sub(key.len())
                .ok_or(Error::ResourceLimit("JSON bytes"))?;
            self.visit(item, depth + 1)?;
        }
        Ok(())
    }

    fn visit(&mut self, value: &Value, depth: usize) -> Result<(), Error> {
        if depth > self.depth {
            return Err(Error::ResourceLimit("JSON depth"));
        }
        self.nodes = self
            .nodes
            .checked_sub(1)
            .ok_or(Error::ResourceLimit("JSON nodes"))?;
        match value {
            Value::String(s) => {
                self.bytes = self
                    .bytes
                    .checked_sub(s.len())
                    .ok_or(Error::ResourceLimit("JSON bytes"))?
            }
            Value::Object(map) => self.object(map, depth)?,
            Value::Array(items) => {
                for child in items {
                    self.visit(child, depth + 1)?;
                }
            }
            _ => {}
        }
        Ok(())
    }
}
