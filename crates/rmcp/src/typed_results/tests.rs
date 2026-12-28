use serde_json::json;

use super::*;
use crate::object;

fn tool(output: JsonObject, limits: Limits) -> Result<PreparedTool, Error> {
    PreparedTool::new(
        &Tool::new("example", "", object!({"type":"object"})).with_raw_output_schema(output.into()),
        limits,
    )
}

fn validate(tool: &PreparedTool, envelope: Value) -> Result<(), Error> {
    let mut reply = serde_json::from_value(envelope).map_err(|_| Error::Invalid("wire"))?;
    tool.validate(&mut reply, false)
}

#[test]
fn null_is_a_value_and_execution_errors_have_a_separate_contract() {
    let fixed = tool(object!({"type":"null"}), Limits::default()).unwrap();
    validate(&fixed, json!({"result":null,"resultSchema":{}})).unwrap();
    validate(
        &fixed,
        json!({"result":"denied","resultSchema":{"type":"string"},"isError":true}),
    )
    .unwrap();
    for malformed in [
        json!({"result":null}),
        json!({"resultSchema":{}}),
        json!({"result":null,"resultSchema":false}),
        json!({"result":null,"resultSchema":{},"isError":null}),
        json!({"result":null,"resultSchema":{},"_meta":null}),
        json!({"result":null,"resultSchema":{},"content":null}),
        json!({"result":null,"resultSchema":{},"structuredContent":null}),
        json!({"result":null,"resultSchema":{},"resultType":"input_required"}),
        json!({"result":null,"resultSchema":{},"annotations":{"audience":[]}}),
        json!({"result":null,"resultSchema":{"type":"string"}}),
        json!({"result":"ok","resultSchema":{"type":"string"}}),
        json!({"result":"denied","resultSchema":{},"isError":true}),
        json!({"result":null,"resultSchema":{"type":"string"},"isError":true}),
    ] {
        assert!(validate(&fixed, malformed.clone()).is_err(), "{malformed}");
    }
}

#[test]
fn references_are_offline_and_bind_only_within_one_tool() {
    let output = object!({
        "$id":"urn:example:report",
        "$defs":{"Rows":{"type":"array","items":{"type":"integer"}}},
        "examples":[{"$id":"urn:mcp:image","$ref":"not-a-reference"}],
        "properties":{"$id":{"type":"string"}}
    });
    let report = tool(output.clone(), Limits::default()).unwrap();
    let response = json!({"result":[1],"resultSchema":{"$ref":"urn:example:report#/$defs/Rows"}});
    validate(&report, response.clone()).unwrap();
    validate(&report, json!({"result":[],"resultSchema":output})).unwrap();
    assert!(validate(&tool(object!({}), Limits::default()).unwrap(), response).is_err());
    for schema in [
        json!({"$ref":"#"}),
        json!({"$ref":"file:///tmp/schema"}),
        json!({"$ref":"https://example.org/schema"}),
        json!({"$defs":{"unused":{"$ref":"#/$defs/missing"}}}),
        json!({"if":{"const":false},"then":{"$ref":"urn:unknown"}}),
        json!({"$id":"urn:example:report","type":"array"}),
        json!({"$defs":{"overwrite":{"$id":"URN:MCP:image"}}}),
        json!({"$schema":"http://json-schema.org/draft-07/schema#"}),
    ] {
        assert!(
            validate(&report, json!({"result":[],"resultSchema":schema})).is_err(),
            "{schema}"
        );
    }
}

#[test]
fn content_schemas_separate_input_annotations_from_result_annotations() {
    let limits = Limits::default();
    let image = object!({"$ref":"urn:mcp:image"});
    let input = Schema::compile(&image, None, true, &limits).unwrap();
    let img = json!({"type":"image","mimeType":"image/png","data":"YQ==","annotations":{"audience":["user"]}});
    input.check(&img, "input").unwrap();
    let content = tool(object!({"$ref":"urn:mcp:content-block"}), limits).unwrap();
    for block in [
        json!("plain"),
        json!({"type":"text","text":"plain"}),
        json!({"type":"image","mimeType":"image/png","data":"YQ=="}),
        json!({"type":"audio","mimeType":"audio/wav","data":"YQ=="}),
        json!({"type":"resource_link","name":"a","uri":"file:///a"}),
        json!({"type":"resource","resource":{"uri":"file:///a","blob":"YQ=="}}),
    ] {
        validate(&content, json!({"result":block,"resultSchema":{}})).unwrap();
    }
    for invalid in [
        img,
        json!({"type":"audio","data":"YQ=="}),
        json!({"type":"text","text":"a","annotations":{"priority":1.1}}),
        json!({"type":"text","text":"a","annotations":null}),
        json!({"type":"text","text":"a","_meta":null}),
    ] {
        assert!(
            validate(&content, json!({"result":invalid,"resultSchema":{}})).is_err(),
            "{invalid}"
        );
    }
    let domain = tool(object!({}), limits).unwrap();
    validate(
        &domain,
        json!({"result":{"audience":"all","annotations":{"audience":[]}},"resultSchema":{}}),
    )
    .unwrap();
}

#[test]
fn local_limits_are_distinct_from_validation_errors() {
    let default = tool(object!({}), Limits::default()).unwrap();
    let response = json!({"result":vec![0;20_000],"resultSchema":{}});
    validate(&default, response.clone()).unwrap();
    let limits = Limits {
        max_result_nodes: Some(10),
        max_pattern_bytes: 1,
        ..Default::default()
    };
    let small = tool(object!({}), limits).unwrap();
    assert_eq!(
        validate(&small, response),
        Err(Error::ResourceLimit("JSON nodes"))
    );
    assert!(matches!(
        tool(object!({"patternProperties":{"ab":{}}}), limits),
        Err(Error::ResourceLimit("pattern bytes"))
    ));
    assert!(matches!(
        validate(
            &default,
            json!({"result":null,"resultSchema":{},"_meta":{"x":vec![0;10_000]}})
        ),
        Err(Error::ResourceLimit("JSON nodes"))
    ));
}

#[cfg(feature = "server")]
#[test]
fn only_a_unique_branch_can_narrow_a_union() {
    let output =
        object!({"$id":"urn:example:union","anyOf":[{"type":"integer"},{"type":"number"}]});
    let contract = tool(output.clone(), Limits::default()).unwrap();
    assert_eq!(*contract.runtime_schema(&json!(1)), output);
    assert_eq!(
        contract.runtime_schema(&json!(0.5))["$ref"],
        "urn:example:union#/anyOf/1"
    );
    let local = tool(
        object!({
            "$defs":{"name":{"type":"string"}},
            "oneOf":[{"type":"integer"},{"$ref":"#/$defs/name"}]
        }),
        Limits::default(),
    )
    .unwrap();
    let runtime = local.runtime_schema(&json!("name"));
    assert_eq!(runtime["$ref"], "#/$defs/name");
    validate(&local, json!({"result":"name","resultSchema":runtime})).unwrap();
}

#[cfg(feature = "server")]
#[test]
fn legacy_projection_inlines_only_mcp_refs_and_rebases_local_pointers() {
    let mut doc = Arc::new(object!({
        "$defs":{"media":{"$ref":"urn:mcp:content-block"}},
        "items":{"$ref":"#/$defs/media"},
        "type":"array",
        "examples":[{"$ref":"urn:mcp:image"}]
    }));
    schema::legacy_schema(&mut doc, true);
    let doc = json!(doc);
    assert_eq!(
        doc["properties"]["result"]["examples"][0]["$ref"],
        "urn:mcp:image"
    );
    assert!(!doc.to_string().contains("\"format\""));
    let validator = jsonschema::options().offline().build(&doc).unwrap();
    assert!(validator.is_valid(
        &json!({"result":[{"type":"resource_link","name":"a","uri":"file:///a","size":1}]})
    ));
    assert!(!validator.is_valid(&json!({"result":[{"type":"image"}]})));
}

#[test]
fn base64_is_checked_only_for_mcp_blocks_in_both_directions() {
    let limits = Limits::default();
    let domain = tool(object!({}), limits).unwrap();
    let mixed = tool(object!({"$ref":"urn:mcp:content-block"}), limits).unwrap();
    for (name, block) in [
        (
            "urn:mcp:image",
            json!({"type":"image","mimeType":"image/png","data":"%%%"}),
        ),
        (
            "urn:mcp:audio",
            json!({"type":"audio","mimeType":"audio/wav","data":"AA=A"}),
        ),
        (
            "urn:mcp:embedded-resource",
            json!({"type":"resource","resource":{"uri":"file:///a","blob":"A"}}),
        ),
    ] {
        let reference = object!({"$ref":name});
        let input = Schema::compile(&reference, None, true, &limits).unwrap();
        assert!(input.check(&block, "input").is_err());
        let response = json!({"result":block,"resultSchema":{}});
        validate(&domain, response.clone()).unwrap();
        assert!(validate(&mixed, response).is_err());
        assert!(validate(&domain, json!({"result":block,"resultSchema":reference})).is_err());
    }
    let large = "YQAB".repeat(262_144);
    let response =
        json!({"result":{"type":"image","mimeType":"image/png","data":large},"resultSchema":{}});
    validate(&mixed, response).unwrap();
}

#[test]
fn a_custom_item_must_match_both_schemas_before_delivery() {
    let closed = object!({"type":"array","items":{"$ref":"urn:mcp:content-block"}});
    let extended = object!({"type":"array","items":{"anyOf":[
        {"$ref":"urn:mcp:content-block"},
        {"type":"object","properties":{"type":{"const":"example/chart"}},"required":["type"]}
    ]}});
    let value = json!(["Summary", {"type":"example/chart","values":[1,2]}]);
    let closed_tool = tool(closed.clone(), Limits::default()).unwrap();
    let custom_tool = tool(extended.clone(), Limits::default()).unwrap();
    let wire = json!({"result":value,"resultSchema":extended});
    assert!(validate(&closed_tool, wire.clone()).is_err());
    assert!(validate(&custom_tool, json!({"result":value,"resultSchema":closed})).is_err());
    let mut reply: TypedToolResult = serde_json::from_value(wire).unwrap();
    custom_tool.validate(&mut reply, true).unwrap();
    assert!(reply.block_paths.is_empty());
    assert_eq!(reply.result, value);
}

#[test]
fn chat_follows_runtime_references_into_pinned_media_definitions() {
    let tool = tool(
        object!({
            "$id":"urn:example:report",
            "$defs":{"Picture":{"$ref":"urn:mcp:image"}}
        }),
        Limits::default(),
    )
    .unwrap();
    let mut response: TypedToolResult = serde_json::from_value(json!({
        "result":{"photo":{"type":"image","data":"YQ==","mimeType":"image/png"}},
        "resultSchema":{"properties":{"photo":{"$ref":"urn:example:report#/$defs/Picture"}}}
    }))
    .unwrap();
    tool.validate(&mut response, true).unwrap();
    assert!(response.block_paths.iter().any(|path| path == "/photo"));
}
