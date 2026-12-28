//! Resolve references within this call. Never share a peer's schemas with
//! another tool or connection and never load a URI from the network or disk.

use std::{collections::HashMap, sync::LazyLock};

use jsonschema::{Draft, PatternOptions, Registry, Uri, Validator, uri};
use schemars::{generate::SchemaSettings, transform::RecursiveTransform};
use serde_json::{Value, json};

use super::{Budget, Error, Limits};
use crate::model::{ContentBlock, JsonObject};

const CONTENT: &str = "urn:mcp:content-block";
const BLOCKS: [(&str, &str); 4] = [
    ("urn:mcp:image", "image"),
    ("urn:mcp:audio", "audio"),
    ("urn:mcp:resource-link", "resource_link"),
    ("urn:mcp:embedded-resource", "resource"),
];

/// Generate both the immutable registry and older clients' inline schemas
/// from the SDK's own types. Drop Rust-specific format hints (e.g. uint64)
/// and documentation only on these generated definitions.
fn content_schema(inline: bool) -> Value {
    let schema = SchemaSettings::draft2020_12()
        .for_serialize()
        .with(|settings| {
            settings.inline_subschemas = inline;
            settings.meta_schema = None;
        })
        .with_transform(RecursiveTransform(|schema: &mut schemars::Schema| {
            schema.remove("format");
            schema.remove("description");
            // Only SDK block definitions constrain these fields. Match full
            // base64 quanta and one optional final, possibly unpadded quantum.
            // This regular pattern needs no backtracking or decoded buffer.
            if let Some(props) = schema.get_mut("properties").and_then(Value::as_object_mut) {
                for name in ["data", "blob"] {
                    if let Some(field) = props.get_mut(name) {
                        field["pattern"] = json!(r"^(?:[A-Za-z0-9+/]{4})*(?:[A-Za-z0-9+/]{2}(?:==)?|[A-Za-z0-9+/]{3}=?)?$");
                    }
                }
            }
            // Optional block fields are omitted on the wire. Schemars also
            // allows null for Option<T>, which these MCP fields do not.
            if let Some(types) = schema.get_mut("type").and_then(Value::as_array_mut) {
                types.retain(|ty| ty != "null");
            }
            if let Some(branches) = schema.get_mut("anyOf").and_then(Value::as_array_mut) {
                branches.retain(|branch| branch["type"] != "null");
            }
        }))
        .into_generator()
        .into_root_schema_for::<ContentBlock>();
    let mut content = serde_json::to_value(schema).expect("SDK content schema");
    content["oneOf"]
        .as_array_mut()
        .expect("content union")
        .push(json!({"type":"string"}));
    content
}

fn builtins(input: bool) -> Registry<'static> {
    let mut content = content_schema(false);
    content["$id"] = json!(CONTENT);
    let annotations = &mut content["$defs"]["Annotations"]["properties"];
    annotations["priority"] = json!({"type":"number","minimum":0,"maximum":1});
    if !input {
        annotations["audience"] = Value::Bool(false);
    }
    let mut registry = Registry::new()
        .draft(Draft::Draft202012)
        .add(CONTENT, content)
        .expect("MCP content identifier");
    for (id, kind) in BLOCKS {
        registry = registry
            .add(
                id,
                json!({
                    "$id":id, "$ref":CONTENT, "type":"object", "properties":{"type":{"const":kind}}
                }),
            )
            .expect("MCP block identifier");
    }
    registry.prepare().expect("closed SDK content registry")
}

static INPUTS: LazyLock<Registry<'static>> = LazyLock::new(|| builtins(true));
static RESULTS: LazyLock<Registry<'static>> = LazyLock::new(|| builtins(false));

const ROOT: &str = "json-schema:///";
const INVALID: Error = Error::Invalid("invalid JSON Schema or unresolved reference");

fn named(schema: &JsonObject) -> Option<&str> {
    schema
        .get("$id")?
        .as_str()
        .filter(|id| Uri::parse(*id).is_ok())
}

// Traverse schema positions only. A property called "$id" or the contents
// of "default" and "examples" cannot introduce a binding or be rewritten.
enum Children {
    Map,
    List,
    Single,
    None,
}

fn children(keyword: &str) -> Children {
    match keyword {
        "properties" | "patternProperties" | "dependentSchemas" | "$defs" | "definitions" => {
            Children::Map
        }
        "allOf" | "anyOf" | "oneOf" | "prefixItems" => Children::List,
        "not"
        | "if"
        | "then"
        | "else"
        | "items"
        | "contains"
        | "additionalProperties"
        | "unevaluatedProperties"
        | "unevaluatedItems"
        | "propertyNames"
        | "contentSchema" => Children::Single,
        _ => Children::None,
    }
}

#[derive(Default)]
struct Index<'a> {
    ids: HashMap<String, &'a JsonObject>,
    refs: Vec<(Uri<String>, &'a str)>,
}

impl<'a> Index<'a> {
    fn inspect(
        &mut self,
        schema: &'a JsonObject,
        base: &Uri<String>,
        limits: &Limits,
    ) -> Result<(), Error> {
        if schema.get("$schema").is_some_and(|v| {
            !matches!(
                v.as_str(),
                Some(
                    "https://json-schema.org/draft/2020-12/schema"
                        | "https://json-schema.org/draft/2020-12/schema#"
                )
            )
        }) || schema.contains_key("$async")
        {
            return Err(Error::Invalid("expected JSON Schema 2020-12"));
        }
        let id;
        let base = if let Some(name) = schema.get("$id").and_then(Value::as_str) {
            id = uri::resolve_against(&base.borrow(), name).map_err(|_| INVALID)?;
            let name = id.as_str().trim_end_matches('#');
            if CONTENT.eq_ignore_ascii_case(name)
                || BLOCKS.iter().any(|(key, _)| key.eq_ignore_ascii_case(name))
                || self.ids.insert(name.into(), schema).is_some()
            {
                return Err(Error::Invalid("conflicting schema identifier"));
            }
            &id
        } else {
            base
        };
        for key in ["$ref", "$dynamicRef"] {
            if let Some(reference) = schema.get(key).and_then(Value::as_str) {
                self.refs.push((base.clone(), reference));
            }
        }
        let mut visit = |value: &'a Value| {
            if let Some(sub) = value.as_object() {
                self.inspect(sub, base, limits)?;
            }
            Ok::<_, Error>(())
        };
        if schema
            .get("pattern")
            .and_then(Value::as_str)
            .is_some_and(|pattern| pattern.len() > limits.max_pattern_bytes)
        {
            return Err(Error::ResourceLimit("pattern bytes"));
        }
        for (key, value) in schema {
            match children(key) {
                Children::Map => {
                    if let Some(map) = value.as_object() {
                        for (name, sub) in map {
                            if key == "patternProperties" && name.len() > limits.max_pattern_bytes {
                                return Err(Error::ResourceLimit("pattern bytes"));
                            }
                            visit(sub)?;
                        }
                    }
                }
                Children::List => {
                    if let Some(items) = value.as_array() {
                        for sub in items {
                            visit(sub)?;
                        }
                    }
                }
                Children::Single => visit(value)?,
                Children::None => {}
            }
        }
        Ok(())
    }
}

pub(super) struct Schema {
    pub validator: Validator,
    pub has_blocks: bool,
}

impl Schema {
    pub fn compile(
        doc: &JsonObject,
        pinned: Option<&JsonObject>,
        input: bool,
        limits: &Limits,
    ) -> Result<Self, Error> {
        Budget::schema(limits).object(doc, 0)?;
        if let Some(reference) = doc.get("$ref").and_then(Value::as_str)
            && (matches!(reference, "" | "#")
                || Some(reference) == doc.get("$id").and_then(Value::as_str))
        {
            return Err(Error::Invalid("bare root reference"));
        }
        let root = uri::from_str(ROOT).expect("valid schema base");
        let mut index = Index::default();
        index.inspect(doc, &root, limits)?;
        let registry = if input { &*INPUTS } else { &*RESULTS };
        let document = Value::Object(doc.clone());
        let mut builder = registry
            .add(ROOT, &document)
            .map_err(|_| INVALID)?
            .draft(Draft::Draft202012);
        if let Some(output) = pinned {
            if !index.ids.is_empty() {
                let mut previous = Index::default();
                previous.inspect(output, &root, limits)?;
                if index
                    .ids
                    .iter()
                    .any(|(id, schema)| previous.ids.get(id).is_some_and(|other| schema != other))
                {
                    return Err(Error::Invalid("conflicting schema identifier"));
                }
            }
            if let Some(name) = named(output) {
                builder = builder
                    .add(name, Value::Object(output.clone()))
                    .map_err(|_| INVALID)?;
            }
        }
        // The registry uses a non-fetching retriever. Also set offline on
        // the validator in case another dependency enables HTTP features.
        let registry = builder.prepare().map_err(|_| INVALID)?;
        let mut has_blocks = false;
        for (base, reference) in index.refs {
            // Compiling only the reachable graph misses invalid JSON pointers
            // in unused $defs and inactive branches.
            registry
                .resolver(base)
                .lookup(reference)
                .map_err(|_| INVALID)?;
            has_blocks |= reference.starts_with("urn:mcp:");
        }
        let validator = jsonschema::options()
            .offline()
            .with_draft(Draft::Draft202012)
            .with_registry(&registry)
            .with_pattern_options(
                PatternOptions::fancy_regex().backtrack_limit(limits.max_pattern_backtracks),
            )
            .with_base_uri(ROOT)
            .build(&document)
            .map_err(|_| INVALID)?;
        Ok(Self {
            validator,
            has_blocks,
        })
    }

    pub fn check(&self, value: &Value, field: &'static str) -> Result<(), Error> {
        self.validator.validate(value).map_err(|e| match e.kind() {
            jsonschema::error::ValidationErrorKind::BacktrackLimitExceeded { .. } => {
                Error::ResourceLimit("pattern backtracking")
            }
            _ => Error::Invalid(field),
        })
    }
}

/// Narrow only when a single self-contained branch validates. Never infer
/// containment between two JSON Schemas.
#[cfg(feature = "server")]
pub(super) fn narrow(output: &JsonObject, value: &Value, limits: &Limits) -> Option<JsonObject> {
    let key = if output.contains_key("oneOf") {
        "oneOf"
    } else {
        "anyOf"
    };
    let branches = output.get(key)?.as_array()?;
    if branches.len() > 64 {
        return None;
    }
    let mut selected = None;
    for (i, branch) in branches.iter().enumerate() {
        let mut candidate = branch.as_object()?.clone();
        if let Some(id) = named(output) {
            candidate = crate::object!({"$ref":format!("{}#/{key}/{i}", id.trim_end_matches('#'))});
        } else if let Some(defs) = output.get("$defs") {
            candidate.entry("$defs").or_insert_with(|| defs.clone());
        }
        let schema = Schema::compile(&candidate, Some(output), false, limits).ok()?;
        if schema.validator.is_valid(value) && selected.replace(candidate).is_some() {
            return None;
        }
    }
    selected
}

// Earlier clients have no MCP URN registry. Use inline SDK definitions so
// they can compile our listings in isolation, including inside a schema with
// its own base URI. Keep the 2025 object wrapper and its local refs in sync.
#[cfg(feature = "server")]
pub(crate) fn legacy_schema(schema: &mut std::sync::Arc<JsonObject>, wrap: bool) {
    use std::sync::Arc;

    static INLINE: LazyLock<Value> = LazyLock::new(|| content_schema(true));

    fn visit(schema: &mut JsonObject, wrap: bool) {
        let rebase = wrap && !schema.contains_key("$id");
        let child = |v: &mut Value| {
            if let Some(sub) = v.as_object_mut() {
                visit(sub, rebase);
            }
        };
        for (key, value) in schema.iter_mut() {
            match children(key) {
                Children::Map => {
                    if let Some(map) = value.as_object_mut() {
                        map.values_mut().for_each(child);
                    }
                }
                Children::List => {
                    if let Some(items) = value.as_array_mut() {
                        items.iter_mut().for_each(child);
                    }
                }
                Children::Single => child(value),
                Children::None => {}
            }
        }
        for key in ["$ref", "$dynamicRef"] {
            let Some(reference) = schema.get(key).and_then(Value::as_str) else {
                continue;
            };
            let id = reference.trim_end_matches('#');
            let replacement = if id == CONTENT {
                INLINE.clone()
            } else if let Some((_, kind)) = BLOCKS.iter().find(|(urn, _)| id == *urn) {
                INLINE["oneOf"]
                    .as_array()
                    .expect("content union")
                    .iter()
                    .find(|v| v["properties"]["type"]["const"] == *kind)
                    .expect("SDK block kind")
                    .clone()
            } else {
                if rebase && (reference == "#" || reference.starts_with("#/")) {
                    schema.insert(
                        key.into(),
                        Value::String(format!("#/properties/result{}", &reference[1..])),
                    );
                }
                continue;
            };
            schema.remove(key);
            if let Some(all) = schema
                .entry("allOf")
                .or_insert_with(|| json!([]))
                .as_array_mut()
            {
                all.push(replacement);
            }
        }
    }
    let doc = Arc::make_mut(schema);
    visit(doc, wrap);
    if wrap {
        let mut inner = std::mem::take(doc);
        if let Some(dialect) = inner.remove("$schema") {
            doc.insert("$schema".into(), dialect);
        }
        doc.insert("type".into(), json!("object"));
        doc.insert("properties".into(), json!({"result":inner}));
        doc.insert("required".into(), json!(["result"]));
    }
}
