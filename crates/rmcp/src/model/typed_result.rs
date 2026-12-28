//! Unified tool results for the 2027-03-30 revision (SEP-3676).

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{CallToolResult, JsonObject, MetaObject, ResultType, deserialize_present_option};

/// The completed, host-facing `tools/call` envelope. The program receives
/// `result` alone. The schema and metadata are for the host.
///
/// The `result` field is required even when its value is JSON `null`. Use the
/// client's tool methods to validate both schemas before consuming a response.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct TypedToolResult {
    #[serde(default)]
    pub result_type: ResultType,
    pub result: Value,
    pub result_schema: Arc<JsonObject>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_error: bool,
    #[serde(
        rename = "_meta",
        default,
        deserialize_with = "deserialize_present_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub meta: Option<MetaObject>,
    // Keep extensions until the negotiated decoder can reject mixed envelopes
    // and audience hints. A loose legacy decoder would silently drop them.
    #[serde(flatten)]
    pub(crate) extra: JsonObject,
    // Local evidence from the successful validation, never peer-authored.
    #[serde(skip)]
    pub(crate) block_paths: Vec<String>,
}

impl CallToolResult {
    /// Specify a per-call schema, for example the columns of an empty query.
    /// Earlier peers receive the usual content and structured content.
    pub fn with_result_schema(mut self, schema: impl Into<Arc<JsonObject>>) -> Self {
        self.result_schema = Some(schema.into());
        self
    }

    /// Override the text mirror or supply rich blocks for earlier peers.
    /// The formatter runs only in an earlier revision's request handler.
    #[cfg(feature = "server")]
    pub fn with_legacy_content(
        mut self,
        format: impl FnOnce(&Value) -> Vec<super::ContentBlock>,
    ) -> Self {
        if crate::service::originating_protocol_version()
            != Some(super::ProtocolVersion::V_2027_03_30)
            && let Some(value) = &self.structured_content
        {
            self.content = format(value);
        }
        self
    }
}

/// Local resource budgets for validating tool schemas and results. Limits
/// are independent of transport byte limits. No result is silently truncated.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct TypedResultLimits {
    /// Maximum nesting depth in schemas and values.
    pub max_depth: usize,
    /// Node budget per schema, including the host envelope for a runtime schema.
    pub max_schema_nodes: usize,
    /// Combined UTF-8 bytes of names and strings in each schema or envelope.
    pub max_schema_bytes: usize,
    /// Maximum size of an individual pattern in UTF-8 bytes.
    pub max_pattern_bytes: usize,
    /// Maximum backtracking steps per pattern match.
    pub max_pattern_backtracks: usize,
    /// Optional node budget for a result.
    pub max_result_nodes: Option<usize>,
    /// Optional budget for UTF-8 bytes of names and strings in a result.
    pub max_result_bytes: Option<usize>,
    /// Optional budget for decoded image, audio and embedded blob bytes.
    pub max_media_bytes: Option<usize>,
}

impl Default for TypedResultLimits {
    fn default() -> Self {
        Self {
            max_depth: 64,
            max_schema_nodes: 10_000,
            max_schema_bytes: 4_000_000,
            max_pattern_bytes: 1024,
            max_pattern_backtracks: 1_000_000,
            max_result_nodes: None,
            max_result_bytes: None,
            max_media_bytes: None,
        }
    }
}

/// Validation failures never echo the untrusted instance or schema.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum TypedResultError {
    /// A local policy was exceeded. This does not indicate a protocol violation.
    #[error("tool validation resource limit exceeded: {0}")]
    ResourceLimit(&'static str),
    #[error("invalid tool result: {0}")]
    Invalid(&'static str),
}
