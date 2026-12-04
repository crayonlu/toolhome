//! End-to-end protocol bridge parity: MRTR `input_required` rounds, legacy
//! upstream sampling rounds held as adapter rounds, SEP-2663 tasks
//! pass-through, and listen notification fan-out — real MCP peers on the wire.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use http::Request as HttpRequest;
use rmcp::ClientHandler;
use rmcp::ServiceExt;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ClientCapabilities, ClientResult,
    ContentBlock, CustomNotification, CustomRequest, CustomResult, ErrorData, InputRequest,
    InputRequests, InputRequiredResult, InputResponses, JsonObject, ListToolsResult,
    ProtocolVersion, Role, SamplingContent, SamplingMessage, ServerCapabilities, ServerConfig,
    ServerNotification, ServerRequest, Tool, ToolsCapability,
};
use rmcp::service::{RequestContext, RoleClient, RoleServer};
use rmcp::transport::streamable_http_client::{
    StreamableHttpClientTransport, StreamableHttpClientTransportConfig,
};
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::tower::{
    StreamableHttpServerConfig, StreamableHttpService,
};
use rmcp::{ErrorData as SdkError, ServerHandler};
use tokio::net::TcpListener;
use toolhome_control::{AppState, ensure_bootstrap_control_key, router};
use toolhome_core::config::{McpToolMode, RuntimeConfig};
use toolhome_core::models::{
    ApiKeyKind, ControlScope, CreateServerInput, ProtocolMode, ServerKind, Transport,
};
use toolhome_crypto::{ApiKeyHasher, SecretBox, SessionService};
use toolhome_gateway::{Gateway, GatewayHandler, Principal, mcp_service};
use toolhome_oauth::OAuthServer;
use toolhome_store::{CreateKeyInput, SqliteStore};
use toolhome_upstream::UpstreamManager;
use tower::ServiceExt as TowerServiceExt;

// ── Modern fixture upstream ───────────────────────────────────────────────

/// Serves `ask` (MRTR input_required), `ping` (list_changed emission) and the
/// SEP-2663 task methods over the raw extension surface.
#[derive(Clone)]
struct ModernFixture;

impl ServerHandler for ModernFixture {
    fn get_info(&self) -> ServerConfig {
        let mut capabilities = ServerCapabilities::default();
        let mut tools = ToolsCapability::default();
        tools.list_changed = Some(true);
        capabilities.tools = Some(tools);
        let mut extensions = std::collections::BTreeMap::new();
        extensions.insert(
            rmcp::model::TASKS_EXTENSION_ID.to_string(),
            JsonObject::new(),
        );
        capabilities.extensions = Some(extensions);
        let mut info = ServerConfig::default();
        info.protocol_version = ProtocolVersion::LATEST;
        info.capabilities = capabilities;
        info.server_info = rmcp::model::Implementation::new("modern-fixture", "1.0.0");
        info
    }

    async fn list_tools(
        &self,
        _request: Option<rmcp::model::PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, SdkError> {
        let mut ask = Tool::default();
        ask.name = "ask".into();
        let mut ping = Tool::default();
        ping.name = "ping".into();
        Ok(ListToolsResult::with_all_items(vec![ask, ping]))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, SdkError> {
        match request.name.as_ref() {
            "ask" => {
                if request.request_state.is_none() {
                    let mut requests: InputRequests = BTreeMap::new();
                    requests.insert(
                        "confirm".to_string(),
                        InputRequest::ListRoots(Default::default()),
                    );
                    return Ok(CallToolResponse::InputRequired(InputRequiredResult::new(
                        Some(requests),
                        Some("upstream-ask-state".into()),
                    )));
                }
                let answer = request
                    .input_responses
                    .and_then(|responses| responses.get("confirm").cloned())
                    .map(|value| value.to_string())
                    .unwrap_or_default();
                let mut result = CallToolResult::default();
                result.content = vec![ContentBlock::text(format!("answered:{answer}"))];
                Ok(CallToolResponse::Complete(result))
            }
            "ping" => {
                let _ = _context
                    .peer
                    .send_notification(ServerNotification::ToolListChangedNotification(
                        rmcp::model::ToolListChangedNotification {
                            method: Default::default(),
                            extensions: Default::default(),
                        },
                    ))
                    .await;
                let mut result = CallToolResult::default();
                result.content = vec![ContentBlock::text("pinged")];
                Ok(CallToolResponse::Complete(result))
            }
            other => Err(SdkError::invalid_params(
                format!("Unknown tool: {other}"),
                None,
            )),
        }
    }

    async fn get_task(
        &self,
        request: rmcp::model::GetTaskParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<rmcp::model::GetTaskResult, SdkError> {
        let task = rmcp::model::Task::new(
            request.task_id.clone(),
            rmcp::model::TaskStatus::Working,
            "2026-01-01T00:00:00.000Z",
            "2026-01-01T00:00:00.000Z",
        );
        Ok(rmcp::model::GetTaskResult::new(
            rmcp::model::DetailedTask::new(task, rmcp::model::TaskPayload::Working),
        ))
    }
}

// ── Legacy fixture upstream ───────────────────────────────────────────────

/// Negotiates the 2025-11-25 era and sends a sampling request mid-call, which
/// the gateway must park as an adapter-held legacy round.
#[derive(Clone)]
struct LegacyFixture;

impl ServerHandler for LegacyFixture {
    fn get_info(&self) -> ServerConfig {
        let mut capabilities = ServerCapabilities::default();
        capabilities.tools = Some(Default::default());
        let mut info = ServerConfig::default();
        info.protocol_version = ProtocolVersion::V_2025_11_25;
        info.capabilities = capabilities;
        info.server_info = rmcp::model::Implementation::new("legacy-fixture", "1.0.0");
        info
    }

    async fn list_tools(
        &self,
        _request: Option<rmcp::model::PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, SdkError> {
        let mut probe = Tool::default();
        probe.name = "probe".into();
        let mut notify = Tool::default();
        notify.name = "notify".into();
        Ok(ListToolsResult::with_all_items(vec![probe, notify]))
    }

    fn discover(
        &self,
        _context: RequestContext<RoleServer>,
    ) -> impl std::future::Future<Output = Result<rmcp::model::DiscoverResult, SdkError>>
    + std::marker::Send
    + '_ {
        // Real 2025-era SDK servers do not implement server/discover; the
        // bridge falls back to the initialize handshake on method-not-found.
        std::future::ready(Err(SdkError::new(
            rmcp::model::ErrorCode::METHOD_NOT_FOUND,
            "Method not found: server/discover",
            None,
        )))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, SdkError> {
        if request.name.as_ref() == "notify" {
            // Legacy-era upstreams emit list_changed on the session stream.
            // Send it detached: a stateless response channel cannot drain a
            // notification while the call itself is still in flight.
            let peer = context.peer.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(50)).await;
                let _ = peer
                    .send_notification(ServerNotification::ToolListChangedNotification(
                        rmcp::model::ToolListChangedNotification {
                            method: Default::default(),
                            extensions: Default::default(),
                        },
                    ))
                    .await;
            });
            let mut result = CallToolResult::default();
            result.content = vec![ContentBlock::text("notified")];
            return Ok(CallToolResponse::Complete(result));
        }
        if request.name.as_ref() != "probe" {
            return Err(SdkError::invalid_params("Unknown tool", None));
        }
        let message = rmcp::model::SamplingMessage::user_text("who should I ask?");
        let sampled = context
            .peer
            .create_message(rmcp::model::CreateMessageRequestParams::new(
                vec![message],
                128,
            ))
            .await
            .map_err(|error| {
                SdkError::new(
                    rmcp::model::ErrorCode::INTERNAL_ERROR,
                    error.to_string(),
                    None,
                )
            })?;
        let text = match &sampled.message.content {
            SamplingContent::Single(block) => match block {
                rmcp::model::SamplingMessageContentBlock::Text(text) => text.text.clone(),
                _ => String::from("(non-text)"),
            },
            SamplingContent::Multiple(blocks) => blocks
                .iter()
                .find_map(|block| match block {
                    rmcp::model::SamplingMessageContentBlock::Text(text) => Some(text.text.clone()),
                    _ => None,
                })
                .unwrap_or_default(),
        };
        let mut result = CallToolResult::default();
        result.content = vec![ContentBlock::text(text)];
        Ok(CallToolResponse::Complete(result))
    }
}

// ── Downstream client with sampling support ───────────────────────────────

#[derive(Clone)]
struct SamplingClient;

impl ClientHandler for SamplingClient {
    async fn create_message(
        &self,
        _params: rmcp::model::CreateMessageRequestParams,
        _context: RequestContext<RoleClient>,
    ) -> Result<rmcp::model::CreateMessageResult, SdkError> {
        let message = rmcp::model::SamplingMessage::assistant_text("sampled:hello");
        Ok(rmcp::model::CreateMessageResult::new(
            message,
            "fixture-model".into(),
        ))
    }
}

// ── Harness ───────────────────────────────────────────────────────────────

async fn serve_fixture<H: ServerHandler + Send + Sync + Clone + 'static>(
    handler: H,
) -> (String, tokio::task::JoinHandle<()>) {
    let mut config = StreamableHttpServerConfig::default();
    config.allowed_hosts = vec!["127.0.0.1".to_string()];
    config.json_response = true;
    // Real legacy upstreams keep an initialize session, which is what makes
    // main-stream notifications deliverable.
    config.legacy_session_mode = true;
    let service = StreamableHttpService::new(
        move || Ok(handler.clone()),
        Arc::new(LocalSessionManager::default()),
        config,
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = Router::new().route_service("/mcp", service);
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{address}/mcp"), handle)
}

async fn gateway(
    upstream_url: &str,
    mode: McpToolMode,
    protocol_mode: ProtocolMode,
) -> (String, AppState, tokio::task::JoinHandle<()>) {
    let master_key = "e2e-master-key-000000000000000000000000000";
    let config = RuntimeConfig {
        host: "127.0.0.1".into(),
        port: 0,
        public_url: url::Url::parse("http://127.0.0.1:3344").unwrap(),
        data_dir: std::env::temp_dir().join("toolhome-bridge-e2e"),
        database_path: std::env::temp_dir().join(format!(
            "toolhome-bridge-e2e-{}.sqlite",
            uuid::Uuid::new_v4()
        )),
        master_key: master_key.into(),
        bootstrap_control_key: None,
        allowed_hosts: vec!["127.0.0.1".into()],
        log_level: toolhome_core::config::LogLevel::Error,
        oauth_url_client_id: true,
        web_dir: None,
        market_dir: std::env::temp_dir(),
        uv_index_url: None,
        calls_retention_days: 30,
        oauth_refresh_interval_seconds: 300,
        mcp_tool_mode: mode,
    };
    let store = SqliteStore::open_in_memory(SecretBox::new(&config.master_key))
        .await
        .unwrap();
    let hasher = Arc::new(ApiKeyHasher::new(&config.master_key));
    let upstreams = Arc::new(UpstreamManager::new(store.clone()));
    let gateway = Arc::new(Gateway::new(
        store.clone(),
        upstreams.clone(),
        mode,
        master_key,
    ));
    let mcp = mcp_service(
        gateway.clone(),
        None,
        config.allowed_hosts.clone(),
        config.allowed_hosts.clone(),
    );
    let oauth = Arc::new(OAuthServer::new(
        config.public_url.clone(),
        &config.master_key,
    ));
    let state = AppState {
        oauth,
        market: Arc::new(
            toolhome_market::MarketService::new(store.clone(), config.data_dir.join("bin"))
                .expect("market"),
        ),
        mcp,
        mcp_per_server: Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
        store: store.clone(),
        upstreams: upstreams.clone(),
        gateway: gateway.clone(),
        hasher: hasher.clone(),
        sessions: Arc::new(SessionService::new(&config.master_key)),
        config: Arc::new(config),
    };
    ensure_bootstrap_control_key(&state, None).await.unwrap();

    let server = store
        .create_server(CreateServerInput {
            slug: "fixture".into(),
            name: "Fixture".into(),
            kind: ServerKind::Remote,
            node_id: None,
            transport: Transport::StreamableHttp {
                url: upstream_url.to_string(),
                protocol_mode,
                allow_sse_fallback: false,
                headers: Default::default(),
            },
            credential_id: None,
            enabled: true,
            settings: Default::default(),
        })
        .await
        .unwrap();
    store
        .create_api_key(CreateKeyInput {
            kind: ApiKeyKind::Access,
            name: "e2e".into(),
            prefix: "tch_mcp_e2e".into(),
            digest: hasher.digest("tch_mcp_e2e-test-secret"),
            scope: None,
        })
        .await
        .unwrap();
    let _ = upstreams.refresh(&server).await.unwrap();

    // Upstream-originated list_changed / resource updates fan out to
    // downstream subscription sinks.
    toolhome_upstream::start_event_dispatcher(upstreams.clone());
    gateway.wire_upstream_events();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = router(state.clone());
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{address}"), state, handle)
}

async fn connect_client(
    url: &str,
    secret: &str,
) -> rmcp::service::RunningService<RoleClient, SamplingClient> {
    let mut config = StreamableHttpClientTransportConfig::default();
    config.uri = format!("{url}/mcp").into();
    config.allow_stateless = true;
    config.custom_headers.insert(
        http::HeaderName::from_static("authorization"),
        http::HeaderValue::from_str(&format!("Bearer {secret}")).unwrap(),
    );
    let transport = StreamableHttpClientTransport::with_client(reqwest::Client::new(), config);
    // 2026-07-28 semantics: discover lifecycle + per-request envelopes, the
    // way modern MCP clients negotiate with the gateway.
    use rmcp::service::{ClientLifecycleMode, ClientServiceExt};
    SamplingClient
        .serve_with_lifecycle(
            transport,
            ClientLifecycleMode::Discover {
                preferred_versions: vec![ProtocolVersion::V_2026_07_28],
            },
        )
        .await
        .unwrap()
}

const SECRET: &str = "tch_mcp_e2e-test-secret";

// ── Tests ─────────────────────────────────────────────────────────────────

#[tokio::test]
async fn input_required_round_trip_drives_to_completion() {
    let (upstream_url, upstream_handle) = serve_fixture(ModernFixture).await;
    let (gateway_url, _state, gateway_handle) =
        gateway(&upstream_url, McpToolMode::Full, ProtocolMode::Modern).await;
    let client = connect_client(&gateway_url, SECRET).await;

    // First round: the upstream asks for input; the gateway wraps the state.
    let mut params = CallToolRequestParams::default();
    params.name = "fixture_ask".into();
    let first = client
        .peer()
        .call_tool_once(params.clone())
        .await
        .expect("first call");
    let InputRequiredResult {
        input_requests,
        request_state,
        ..
    } = match first {
        CallToolResponse::InputRequired(result) => result,
        other => panic!("expected input_required, got {other:?}"),
    };
    let requests = input_requests.expect("parked input requests");
    assert!(requests.contains_key("confirm"));
    let minted = request_state.expect("minted request state");

    // Echo the state back with the downstream's responses; the gateway opens
    // the signed state and drives the upstream to completion.
    let mut responses: InputResponses = BTreeMap::new();
    responses.insert(
        "confirm".to_string(),
        serde_json::json!({"roots": [{"uri": "file:///x", "name": "x"}]}),
    );
    params.request_state = Some(minted);
    params.input_responses = Some(responses);
    let second = client.peer().call_tool_once(params).await.expect("retry");
    match second {
        CallToolResponse::Complete(result) => {
            assert!(
                matches!(&result.content[0], ContentBlock::Text(text) if text.text.starts_with("answered:"))
            );
        }
        other => panic!("expected completion, got {other:?}"),
    }

    client.cancel().await.unwrap();
    gateway_handle.abort();
    upstream_handle.abort();
}

#[tokio::test]
async fn legacy_sampling_round_parks_and_resumes() {
    let (upstream_url, upstream_handle) = serve_fixture(LegacyFixture).await;
    let (gateway_url, _state, gateway_handle) =
        gateway(&upstream_url, McpToolMode::Full, ProtocolMode::Auto).await;
    let client = connect_client(&gateway_url, SECRET).await;

    // The legacy upstream's in-flight sampling request parks; the downstream
    // sees input_required with the parked request listed.
    let mut params = CallToolRequestParams::default();
    params.name = "fixture_probe".into();
    let first = client
        .peer()
        .call_tool_once(params.clone())
        .await
        .expect("first call");
    let (parked, minted) = match first {
        CallToolResponse::InputRequired(result) => {
            let requests = result.input_requests.expect("parked inputs");
            let key = requests.keys().next().expect("one parked input").clone();
            (requests, result.request_state.expect("minted state"))
        }
        other => panic!("expected input_required, got {other:?}"),
    };
    assert_eq!(parked.len(), 1);

    // The downstream fulfils the parked sampling request through the echo.
    let mut responses: InputResponses = BTreeMap::new();
    for (key, request) in &parked {
        assert!(matches!(request, InputRequest::CreateMessage(_)));
        responses.insert(
            key.clone(),
            serde_json::json!({
                "model": "fixture-model",
                "role": "assistant",
                "content": {"type": "text", "text": "sampled:hello"}
            }),
        );
    }
    params.request_state = Some(minted);
    params.input_responses = Some(responses);
    let second = client.peer().call_tool_once(params).await.expect("retry");
    match second {
        CallToolResponse::Complete(result) => {
            assert!(
                matches!(&result.content[0], ContentBlock::Text(text) if text.text.as_str() == "sampled:hello")
            );
        }
        other => panic!("expected completion, got {other:?}"),
    }

    client.cancel().await.unwrap();
    gateway_handle.abort();
    upstream_handle.abort();
}

/// Sends one raw JSON-RPC POST through the control router.
async fn raw_mcp_post(
    state: &AppState,
    slug: Option<&str>,
    mcp_name: Option<&str>,
    body: serde_json::Value,
) -> (u16, serde_json::Value) {
    let path = match slug {
        Some(slug) => format!("/mcp/{slug}"),
        None => "/mcp".to_string(),
    };
    let mut builder = HttpRequest::builder()
        .method("POST")
        .uri(path)
        .header("host", "127.0.0.1")
        .header("authorization", format!("Bearer {SECRET}"))
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .header("mcp-protocol-version", "2026-07-28");
    if let Some(name) = mcp_name {
        builder = builder.header("mcp-name", name);
    }
    let request = builder.body(Body::from(body.to_string())).unwrap();
    let response = router(state.clone()).oneshot(request).await.unwrap();
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let value = match serde_json::from_slice::<serde_json::Value>(&bytes) {
        Ok(value) => value,
        Err(_) => serde_json::Value::Null,
    };
    (status, value)
}

fn task_request(task_id: &str) -> serde_json::Value {
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tasks/get",
        "params": {
            "taskId": task_id,
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientCapabilities": {
                    "extensions": { "io.modelcontextprotocol/tasks": {} }
                }
            }
        }
    })
}

#[tokio::test]
async fn tasks_bridge_passes_through_and_virtualizes_task_ids() {
    let (upstream_url, upstream_handle) = serve_fixture(ModernFixture).await;
    let (gateway_url, state, gateway_handle) =
        gateway(&upstream_url, McpToolMode::Full, ProtocolMode::Modern).await;
    let _ = gateway_url;

    // Individual endpoint: the task ID passes through unchanged.
    let (status, body) = raw_mcp_post(
        &state,
        Some("fixture"),
        Some("task-1"),
        task_request("task-1"),
    )
    .await;
    assert_eq!(status, 200, "individual tasks/get failed: {body}");
    assert_eq!(
        body["result"]["taskId"], "task-1",
        "individual task id must pass through: {body}"
    );

    // Aggregate endpoint: the virtual task ID routes to the upstream and the
    // response maps back to the virtual ID.
    let virtual_id = toolhome_core::naming::virtual_task_id("fixture", "task-1");
    let (status, body) =
        raw_mcp_post(&state, None, Some(&virtual_id), task_request(&virtual_id)).await;
    assert_eq!(status, 200, "aggregate tasks/get failed: {body}");
    assert_eq!(
        body["result"]["taskId"], virtual_id,
        "aggregate task id must virtualize: {body}"
    );

    // A mismatched mcp-name header is rejected before dispatch.
    let mut mismatch = task_request(&virtual_id);
    mismatch["params"]["taskId"] = serde_json::json!("other");
    let (status, body) = raw_mcp_post(&state, None, Some(&virtual_id), mismatch).await;
    assert_eq!(status, 400, "mismatched mcp-name must be rejected: {body}");
    assert_eq!(body["error"]["message"], "Mcp-Name must match the task ID");

    // A missing mcp-name header is rejected too.
    let request = HttpRequest::builder()
        .method("POST")
        .uri("/mcp")
        .header("authorization", format!("Bearer {SECRET}"))
        .header("content-type", "application/json")
        .header("mcp-protocol-version", "2026-07-28")
        .body(Body::from(task_request(&virtual_id).to_string()))
        .unwrap();
    let response = router(state.clone()).oneshot(request).await.unwrap();
    assert_eq!(response.status().as_u16(), 400);

    gateway_handle.abort();
    upstream_handle.abort();
}

#[tokio::test]
async fn list_changed_events_reach_a_listen_subscription() {
    let (upstream_url, upstream_handle) = serve_fixture(LegacyFixture).await;
    let (gateway_url, state, gateway_handle) =
        gateway(&upstream_url, McpToolMode::Full, ProtocolMode::Auto).await;
    let client = connect_client(&gateway_url, SECRET).await;

    // The downstream opens the modern listen stream; the control plane serves
    // it because the SDK tower cannot stream open-ended handlers statelessly.
    let mut filter = rmcp::model::SubscriptionFilter::default();
    filter.tools_list_changed = Some(true);
    let mut subscription = client
        .peer()
        .listen(filter)
        .await
        .expect("listen subscription");

    let before = state.gateway.delivered_events();
    let mut params = CallToolRequestParams::default();
    params.name = "fixture_notify".into();
    let reply = client.peer().call_tool_once(params).await.expect("notify");
    assert!(matches!(reply, CallToolResponse::Complete(_)));

    let notification = tokio::time::timeout(Duration::from_secs(10), subscription.next())
        .await
        .expect("notification within timeout")
        .expect("subscription yields")
        .expect("healthy subscription");
    assert!(matches!(
        notification,
        ServerNotification::ToolListChangedNotification(_)
    ));
    assert!(state.gateway.delivered_events() > before);

    client.cancel().await.unwrap();
    gateway_handle.abort();
    upstream_handle.abort();
}
