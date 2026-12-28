//! Exercise the public tool APIs over the stdio codec and Streamable HTTP.

use std::{
    borrow::Cow,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use rmcp::{
    ClientLifecycleMode, ClientServiceExt, Json, RoleClient, ServerHandler, ServiceError,
    ServiceExt, model::*, object, service::RunningService, tool, tool_handler, tool_router,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

const MARCH: ProtocolVersion = ProtocolVersion::V_2027_03_30;
const JULY: ProtocolVersion = ProtocolVersion::V_2026_07_28;
const LEGACY: ProtocolVersion = ProtocolVersion::V_2025_11_25;

#[derive(Clone, Default)]
struct Catalog {
    calls: Arc<AtomicUsize>,
    formats: Arc<AtomicUsize>,
}

#[tool_router]
impl Catalog {
    #[tool]
    fn rows(&self) -> Json<Vec<u32>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Json(vec![0, 1])
    }

    #[tool]
    fn text_only(&self) -> String {
        "[1,2]".into()
    }

    #[tool]
    fn nullable(&self) -> Json<Option<u32>> {
        Json(None)
    }

    #[tool]
    fn failed(&self) -> Result<Json<bool>, String> {
        Err("rejected".into())
    }

    #[tool(output_schema = Arc::new(object!({})))]
    fn dynamic(&self) -> CallToolResult {
        CallToolResult::structured(json!([]))
            .with_legacy_content(|_| {
                self.formats.fetch_add(1, Ordering::SeqCst);
                vec![ContentBlock::text("No rows")]
            })
            .with_result_schema(object!({"type":"array", "items":{"type":"integer"}}))
            .with_meta(Some(object!({"example.com/ui":"private"}).into()))
    }

    #[tool(output_schema = Arc::new(object!({"type":"array","items":{"anyOf":[
        {"$ref":"urn:mcp:content-block"},
        {"type":"object","properties":{"type":{"const":"example/chart"}},"required":["type"]}
    ]}})))]
    fn chart(&self) -> CallToolResult {
        CallToolResult::structured(json!(["Summary", {"type":"example/chart","values":[1,2]}]))
    }

    #[tool(output_schema = Arc::new(object!({"type":"array","items":{"$ref":"urn:mcp:content-block"}})))]
    fn media(&self) -> CallToolResult {
        CallToolResult::structured(json!([
            "hello",
            {
                "type":"image","data":"YQ==","mimeType":"image/png",
                "annotations":{"priority":0.5,"audience":["user"]}, "_meta":{"secret":1}
            },
            {"type":"resource", "resource":{"uri":"file:///a","text":"a","_meta":{"secret":2}}}
        ]))
    }
}

#[tool_handler]
impl ServerHandler for Catalog {
    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        Cow::Borrowed(ProtocolVersion::KNOWN_VERSIONS)
    }
}

type Client = RunningService<RoleClient, ClientConfig>;

async fn connect(
    server: impl rmcp::Service<rmcp::RoleServer>,
    mode: ClientLifecycleMode,
) -> Client {
    let (read, write) = tokio::io::duplex(8192);
    tokio::task::spawn_local(async move {
        server.serve(read).await.unwrap().waiting().await.unwrap();
    });
    ClientConfig::default()
        .with_protocol_version(LEGACY)
        .serve_with_lifecycle(write, mode)
        .await
        .unwrap()
}

fn call(name: &'static str) -> CallToolRequestParams {
    CallToolRequestParams::new(name)
}

#[tokio::test]
async fn one_handler_across_three_revisions() {
    async fn assert_revisions() {
        let server = Catalog::default();
        for (version, mode) in [
            (LEGACY, ClientLifecycleMode::Initialize),
            (
                JULY,
                ClientLifecycleMode::Discover {
                    preferred_versions: vec![JULY],
                },
            ),
            (MARCH, ClientLifecycleMode::auto()),
        ] {
            let client = connect(server.clone(), mode).await;
            assert_eq!(client.peer_info().unwrap().protocol_version, version);
            let tools = client.list_all_tools().await.unwrap();
            assert_eq!(
                tools.iter().any(|t| t.name == "text_only"),
                version != MARCH
            );
            let rows = tools.iter().find(|t| t.name == "rows").unwrap();
            let output = rows.output_schema.as_deref().unwrap();
            assert_eq!(
                output["type"],
                if version == LEGACY { "object" } else { "array" }
            );
            let expected = if version == LEGACY {
                json!({"result":[0,1]})
            } else {
                json!([0, 1])
            };
            assert_eq!(
                client
                    .call_tool_value_with_definition(call("rows"), rows)
                    .await
                    .unwrap(),
                expected
            );
            let nullable = client.call_tool_value(call("nullable")).await.unwrap();
            assert_eq!(
                nullable,
                if version == LEGACY {
                    json!({"result":null})
                } else {
                    Value::Null
                }
            );
            assert!(
                matches!(client.call_tool_value(call("failed")).await, Err(ServiceError::ToolExecution(s)) if s == "rejected")
            );
            if version == MARCH {
                let reply = client.call_tool_typed(call("dynamic")).await.unwrap();
                assert_eq!(reply.result_schema["items"]["type"], "integer");
                assert_eq!(reply.meta.unwrap()["example.com/ui"], "private");
            } else {
                assert!(client.call_tool_typed(call("rows")).await.is_err());
                assert_eq!(
                    client.call_tool_value(call("text_only")).await.unwrap(),
                    "[1,2]"
                );
                let reply = client.call_tool(call("dynamic")).await.unwrap();
                assert_eq!(reply.content[0].as_text().unwrap().text, "No rows");
                // Earlier clients can compile every discovered schema offline.
                for tool in &tools {
                    if let Some(schema) = &tool.output_schema {
                        let doc = json!(schema);
                        assert!(!doc.to_string().contains("urn:mcp:"));
                        jsonschema::options().offline().build(&doc).unwrap();
                    }
                }
            }
            client.cancel().await.unwrap();
        }
        assert_eq!(server.calls.load(Ordering::SeqCst), 3);
        assert_eq!(server.formats.load(Ordering::SeqCst), 2);
    }
    tokio::task::LocalSet::new()
        .run_until(assert_revisions())
        .await;
}

#[tokio::test]
async fn host_program_and_chat_views_preserve_only_their_own_data() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let client = connect(Catalog::default(), ClientLifecycleMode::auto()).await;
            let chart = client.call_tool(call("chart")).await.unwrap();
            assert_eq!(chart.content.len(), 1);
            assert_eq!(
                serde_json::from_str::<Value>(&chart.content[0].as_text().unwrap().text).unwrap(),
                json!(["Summary", {"type":"example/chart","values":[1,2]}])
            );
            let (value, runtime) = client
                .call_tool_value_with_schema(call("media"))
                .await
                .unwrap();
            assert_eq!(runtime["items"]["$ref"], "urn:mcp:content-block");
            assert_eq!(value[1]["annotations"], json!({"priority":0.5}));
            assert!(!value.to_string().contains("secret"));
            let chat = client.call_tool(call("media")).await.unwrap();
            assert_eq!(chat.structured_content.unwrap(), value);
            assert_eq!(chat.content.len(), 3);
            let summary = &chat.content[0].as_text().unwrap().text;
            assert!(!summary.contains("YQ==") && !summary.contains("secret"));
            assert_eq!(chat.content[1].as_image().unwrap().data, "YQ==");
            assert_eq!(chat.content[2].as_resource().unwrap().get_text(), "a");
            let mut limits = TypedResultLimits::default();
            limits.max_media_bytes = Some(0);
            client.set_typed_result_limits(limits);
            assert!(matches!(
                client.call_tool_value(call("media")).await,
                Err(ServiceError::TypedResult(TypedResultError::ResourceLimit(
                    "media bytes"
                )))
            ));
            client.cancel().await.unwrap();
        })
        .await;
}

#[tokio::test]
async fn serving_march_requires_explicit_review() {
    struct Released;
    impl ServerHandler for Released {}
    tokio::task::LocalSet::new()
        .run_until(async {
            let client = connect(Released, ClientLifecycleMode::auto()).await;
            assert_eq!(client.peer_info().unwrap().protocol_version, JULY);
            assert!(client.call_tool_typed(call("rows")).await.is_err());
            client.cancel().await.unwrap();
        })
        .await;
}

// Script only the remote peer. The client must fetch every page, retain the
// schema for the input round, and never retry a malformed terminal result.
#[tokio::test]
async fn pins_across_pages_and_input_rounds_without_replaying_side_effects() {
    async fn assert_calls() {
        let (read, write) = tokio::io::duplex(8192);
        let (rx, mut tx) = tokio::io::split(write);
        let mut lines = BufReader::new(rx).lines();
        let remote = tokio::task::spawn_local(async move {
            let discovery = DiscoverResult::new(
                vec![MARCH],
                ServerCapabilities::builder().enable_tools().build(),
            )
            .with_server_info(Implementation::new("scripted", "1"));
            let page = |schema: Value| {
                json!({"tools":[{
                    "name":"rows",
                    "inputSchema":{"type":"object"},
                    "outputSchema":schema
                }]})
            };
            let integer = json!({"type":"integer"});
            for (method, result) in [
                ("server/discover", json!(discovery)),
                ("tools/list", json!({"tools":[],"nextCursor":"more"})),
                ("tools/list", page(integer.clone())),
                (
                    "tools/call",
                    json!({"resultType":"input_required","requestState":"resume"}),
                ),
                ("tools/call", json!({"result":0,"resultSchema":integer})),
                // A supplied definition skips discovery for the next call.
                ("tools/call", json!({"result":1,"resultSchema":integer})),
                ("tools/list", page(json!({"type":"string"}))),
                ("tools/call", json!({"result":0,"resultSchema":integer})),
            ] {
                let line = lines.next_line().await.unwrap().unwrap();
                let req: Value = serde_json::from_str(&line).unwrap();
                assert_eq!(req["method"], method);
                let reply = json!({"jsonrpc":"2.0","id":req["id"],"result":result});
                tx.write_all(format!("{reply}\n").as_bytes()).await.unwrap();
            }
            assert!(lines.next_line().await.unwrap().is_none());
        });
        let client = ClientConfig::default()
            .serve_with_lifecycle(read, ClientLifecycleMode::auto())
            .await
            .unwrap();
        assert_eq!(client.call_tool_value(call("rows")).await.unwrap(), 0);
        let definition = Tool::new("rows", "", object!({"type":"object"}))
            .with_raw_output_schema(Arc::new(object!({"type":"integer"})));
        assert!(
            client
                .call_tool_value_with_definition(call("other"), &definition)
                .await
                .is_err()
        );
        let raw = ClientRequest::CallToolRequest(CallToolRequest::new(call("rows")));
        assert!(client.send_request(raw).await.is_err());
        assert_eq!(
            client
                .call_tool_value_with_definition(call("rows"), &definition)
                .await
                .unwrap(),
            1
        );
        assert!(matches!(
            client.call_tool_value(call("rows")).await,
            Err(ServiceError::TypedResult(TypedResultError::Invalid(
                "outputSchema"
            )))
        ));
        client.cancel().await.unwrap();
        remote.await.unwrap();
    }
    tokio::task::LocalSet::new().run_until(assert_calls()).await;
}

#[cfg(all(
    not(feature = "local"),
    feature = "transport-streamable-http-client-reqwest",
    feature = "transport-streamable-http-server"
))]
#[tokio::test]
async fn stateless_http_projects_each_request_on_the_negotiated_revision() {
    use rmcp::transport::{
        StreamableHttpClientTransport,
        streamable_http_server::{
            StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
        },
    };
    use tokio_util::sync::CancellationToken;

    let stop = CancellationToken::new();
    let config = StreamableHttpServerConfig::default()
        .with_legacy_session_mode(false)
        .with_json_response(true)
        .with_cancellation_token(stop.child_token());
    let service: StreamableHttpService<Catalog, LocalSessionManager> =
        StreamableHttpService::new(|| Ok(Catalog::default()), Default::default(), config);
    let app = axum::Router::new().route_service("/mcp", service);
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", socket.local_addr().unwrap());
    let shutdown = stop.clone().cancelled_owned();
    let server = tokio::spawn(async move {
        axum::serve(socket, app)
            .with_graceful_shutdown(shutdown)
            .await
            .unwrap()
    });

    for version in [MARCH, JULY] {
        let client = ClientConfig::default()
            .serve_with_lifecycle(
                StreamableHttpClientTransport::from_uri(url.clone()),
                ClientLifecycleMode::Discover {
                    preferred_versions: vec![version.clone()],
                },
            )
            .await
            .unwrap();
        let reply = client.call_tool(call("dynamic")).await.unwrap();
        assert_eq!(reply.structured_content, Some(json!([])));
        assert_eq!(reply.result_schema.is_some(), version == MARCH);
        let expected = if version == MARCH { "[]" } else { "No rows" };
        assert_eq!(reply.content[0].as_text().unwrap().text, expected);
        client.cancel().await.unwrap();
    }
    stop.cancel();
    server.await.unwrap();
}

#[tokio::test]
async fn manual_router_uses_its_own_tool_definition() {
    use rmcp::handler::server::router::{Router, tool::ToolRoute};

    tokio::task::LocalSet::new()
        .run_until(async {
            // The router overrides Catalog::rows, whose schema is an array.
            let definition = Tool::new("rows", "", object!({"type":"object"}))
                .with_raw_output_schema(Arc::new(object!({"type":"boolean"})));
            let router = Router::new(Catalog::default())
                .with_tool(ToolRoute::new_dyn(definition, |_| {
                    Box::pin(async { Ok(CallToolResult::structured(json!(false)).into()) })
                }));
            let client = connect(router, ClientLifecycleMode::auto()).await;
            let reply = client.call_tool_typed(call("rows")).await.unwrap();
            assert_eq!(reply.result_schema["type"], "boolean");
            assert_eq!(reply.result, false);
            client.cancel().await.unwrap();
        })
        .await;
}
