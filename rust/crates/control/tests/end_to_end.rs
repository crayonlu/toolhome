//! End-to-end parity: a real MCP client talks to the Rust gateway over streamable
//! HTTP, and the gateway talks to a real MCP upstream. No mocks on the wire.

use std::sync::Arc;
use std::time::Duration;
use toolhome_market::MarketService;

use axum::Router;
use rmcp::ClientHandler;
use rmcp::ServiceExt;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ListToolsResult,
    ProtocolVersion, ServerCapabilities, ServerConfig, Tool,
};
use rmcp::service::RequestContext;
use rmcp::service::{RoleClient, RoleServer};
use rmcp::transport::streamable_http_client::{
    StreamableHttpClientTransport, StreamableHttpClientTransportConfig,
};
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::tower::{
    StreamableHttpServerConfig, StreamableHttpService,
};
use rmcp::{ErrorData, ServerHandler};
use tokio::net::TcpListener;
use toolhome_control::{AppState, ensure_bootstrap_control_key, router};
use toolhome_core::config::{McpToolMode, RuntimeConfig};
use toolhome_core::models::{
    ApiKeyKind, ControlScope, CreateServerInput, OverrideVisibility, ProtocolMode, ServerKind,
    Transport, Visibility,
};
use toolhome_crypto::{ApiKeyHasher, SecretBox, SessionService};
use toolhome_gateway::{Gateway, GatewayHandler, Principal, mcp_service};
use toolhome_oauth::OAuthServer;
use toolhome_store::{CreateKeyInput, SqliteStore};
use toolhome_upstream::UpstreamManager;

#[derive(Clone)]
struct EchoHandler;

impl ServerHandler for EchoHandler {
    fn get_info(&self) -> ServerConfig {
        let mut capabilities = ServerCapabilities::default();
        capabilities.tools = Some(Default::default());
        let mut info = ServerConfig::default();
        info.protocol_version = ProtocolVersion::LATEST;
        info.capabilities = capabilities;
        info.server_info = rmcp::model::Implementation::new("fixture", "1.0.0");
        info
    }

    async fn list_tools(
        &self,
        _request: Option<rmcp::model::PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let mut tool = Tool::default();
        tool.name = "echo".into();
        tool.description = Some("Echo the supplied text".into());
        // A literal "-5f" that must NOT be decoded as an escaped underscore.
        let mut ambiguous = Tool::default();
        ambiguous.name = "a-5fb".into();
        Ok(ListToolsResult::with_all_items(vec![tool, ambiguous]))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let text = request
            .arguments
            .and_then(|arguments| arguments.get("text").cloned())
            .and_then(|value| value.as_str().map(ToOwned::to_owned))
            .unwrap_or_default();
        let mut result = CallToolResult::default();
        result.content = vec![ContentBlock::text(format!("echo:{text}"))];
        Ok(CallToolResponse::Complete(result))
    }
}

async fn fixture() -> (String, tokio::task::JoinHandle<()>) {
    let mut config = StreamableHttpServerConfig::default();
    config.allowed_hosts = vec!["127.0.0.1".to_string()];
    config.json_response = true;
    let service = StreamableHttpService::new(
        || Ok(EchoHandler),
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

async fn gateway(url: &str, mode: McpToolMode) -> (String, AppState, tokio::task::JoinHandle<()>) {
    let mut env = std::collections::HashMap::new();
    env.insert(
        "TOOLHOME_MASTER_KEY".to_string(),
        "e2e-master-key-000000000000000000000000000".to_string(),
    );
    let config = RuntimeConfig {
        host: "127.0.0.1".into(),
        port: 0,
        public_url: url::Url::parse("http://127.0.0.1:3344").unwrap(),
        data_dir: std::env::temp_dir().join("toolhome-e2e"),
        database_path: std::env::temp_dir()
            .join(format!("toolhome-e2e-{}.sqlite", uuid::Uuid::new_v4())),
        master_key: "e2e-master-key-000000000000000000000000000".into(),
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
    let _ = env;
    let store = SqliteStore::open_in_memory(SecretBox::new(&config.master_key))
        .await
        .unwrap();
    let hasher = Arc::new(ApiKeyHasher::new(&config.master_key));
    let upstreams = Arc::new(UpstreamManager::new(store.clone()));
    let gateway = Arc::new(Gateway::new(
        store.clone(),
        upstreams.clone(),
        mode,
        "e2e-master-key-000000000000000000000000000",
    ));
    let mcp = mcp_service(
        gateway.clone(),
        None,
        config.allowed_hosts.clone(),
        config.allowed_hosts.clone(),
    );
    let market =
        Arc::new(MarketService::new(store.clone(), config.data_dir.join("bin")).expect("market"));
    let oauth = Arc::new(OAuthServer::new(
        config.public_url.clone(),
        &config.master_key,
    ));
    let state = AppState {
        oauth,
        market,
        mcp,
        mcp_per_server: Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
        store: store.clone(),
        upstreams: upstreams.clone(),
        gateway,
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
                url: url.to_string(),
                protocol_mode: ProtocolMode::Modern,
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
            kind: ApiKeyKind::Control,
            name: "e2e-control".into(),
            prefix: "tch_ctl_e2e".into(),
            digest: hasher.digest("tch_ctl_e2e-control-secret"),
            scope: Some(ControlScope::Admin),
        })
        .await
        .unwrap();
    let created = store
        .create_api_key(CreateKeyInput {
            kind: ApiKeyKind::Access,
            name: "e2e".into(),
            prefix: "tch_mcp_e2e".into(),
            digest: hasher.digest("tch_mcp_e2e-test-secret"),
            scope: None,
        })
        .await
        .unwrap();
    let _ = created;
    let snapshot = upstreams.refresh(&server).await.unwrap();
    assert_eq!(snapshot.tools.len(), 2);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = router(state.clone());
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{address}"), state, handle)
}

async fn connect(url: &str, secret: &str) -> rmcp::service::RunningService<RoleClient, ()> {
    let mut config = StreamableHttpClientTransportConfig::default();
    config.uri = format!("{url}/mcp").into();
    config.allow_stateless = true;
    config.custom_headers.insert(
        http::HeaderName::from_static("authorization"),
        http::HeaderValue::from_str(&format!("Bearer {secret}")).unwrap(),
    );
    let transport = StreamableHttpClientTransport::with_client(reqwest::Client::new(), config);
    ().serve(transport).await.unwrap()
}

#[tokio::test]
async fn aggregate_lists_and_calls_a_real_upstream() {
    let (upstream_url, upstream_handle) = fixture().await;
    let (gateway_url, _state, gateway_handle) = gateway(&upstream_url, McpToolMode::Full).await;
    let service = connect(&gateway_url, "tch_mcp_e2e-test-secret").await;

    // The store authenticates by digest of the presented secret; use the digest
    // itself as the bearer so the lookup is deterministic for this test.
    let tools = service.list_all_tools().await.unwrap();
    assert_eq!(tools.len(), 2);
    let names: Vec<&str> = tools.iter().map(|tool| tool.name.as_ref()).collect();
    assert!(names.contains(&"fixture_echo"));
    assert!(names.contains(&"fixture_a-2d5fb"));

    let mut params = CallToolRequestParams::default();
    params.name = "fixture_echo".into();
    let mut arguments = serde_json::Map::new();
    arguments.insert("text".into(), serde_json::json!("hello"));
    params.arguments = Some(arguments);
    let result = service.call_tool(params).await.unwrap();
    assert_eq!(result.content.len(), 1);
    assert!(
        matches!(&result.content[0], ContentBlock::Text(text) if text.text.as_str() == "echo:hello")
    );

    service.cancel().await.unwrap();
    gateway_handle.abort();
    upstream_handle.abort();
}

#[tokio::test]
async fn compact_mode_exposes_only_search_and_exec() {
    let (upstream_url, upstream_handle) = fixture().await;
    let (gateway_url, _state, gateway_handle) = gateway(&upstream_url, McpToolMode::Compact).await;
    let service = connect(&gateway_url, "tch_mcp_e2e-test-secret").await;
    let tools = service.list_all_tools().await.unwrap();
    let names: Vec<&str> = tools.iter().map(|tool| tool.name.as_ref()).collect();
    assert_eq!(names, vec!["search", "exec"]);
    service.cancel().await.unwrap();
    gateway_handle.abort();
    upstream_handle.abort();
}

#[tokio::test]
async fn individual_endpoint_keeps_its_session_across_requests() {
    let (upstream_url, upstream_handle) = fixture().await;
    let (gateway_url, _state, gateway_handle) = gateway(&upstream_url, McpToolMode::Full).await;

    let mut client_config = StreamableHttpClientTransportConfig::default();
    client_config.uri = format!("{gateway_url}/mcp/fixture").into();
    client_config.allow_stateless = true;
    client_config.custom_headers.insert(
        http::HeaderName::from_static("authorization"),
        http::HeaderValue::from_str(&format!("Bearer {}", "tch_mcp_e2e-test-secret")).unwrap(),
    );
    let transport =
        StreamableHttpClientTransport::with_client(reqwest::Client::new(), client_config);
    let service = ().serve(transport).await.unwrap();
    let tools = service.list_all_tools().await.unwrap();
    assert_eq!(tools.len(), 2);
    // A second request on the same session used to fail with TransportChannelClosed.
    assert_eq!(service.list_all_tools().await.unwrap().len(), 2);
    service.cancel().await.unwrap();
    gateway_handle.abort();
    upstream_handle.abort();
}

#[tokio::test]
async fn control_api_closes_the_observability_and_config_loop() {
    let (upstream_url, upstream_handle) = fixture().await;
    let (gateway_url, state, gateway_handle) = gateway(&upstream_url, McpToolMode::Full).await;
    let server = state.store.list_servers().await.unwrap().remove(0);
    let http = reqwest::Client::new();
    let auth = |request: reqwest::RequestBuilder| {
        request.header("authorization", "Bearer tch_ctl_e2e-control-secret")
    };

    // A remote server runs no local process: the launch-spec endpoint refuses it.
    let runtime = auth(http.get(format!(
        "{gateway_url}/api/v1/servers/{}/runtime",
        server.id
    )))
    .send()
    .await
    .unwrap();
    assert_eq!(runtime.status(), 400);
    let runtime = runtime.json::<serde_json::Value>().await.unwrap();
    assert_eq!(runtime["error"]["code"], "server_has_no_local_runtime");

    let status = auth(http.get(format!("{gateway_url}/api/v1/servers/{}/status", server.id)))
        .send()
        .await
        .unwrap()
        .json::<serde_json::Value>()
        .await
        .unwrap();
    assert_eq!(status["server"]["id"], server.id.as_str());
    assert!(status["runtime"].is_object() || status["runtime"].is_null());

    let series = auth(http.get(format!("{gateway_url}/api/v1/calls/series?bucket=30m")))
        .send()
        .await
        .unwrap()
        .json::<serde_json::Value>()
        .await
        .unwrap();
    assert_eq!(series["bucketSeconds"], 1800);
    assert!(series["points"].is_array());

    let exported = auth(http.get(format!("{gateway_url}/api/v1/config/export")))
        .send()
        .await
        .unwrap()
        .json::<serde_json::Value>()
        .await
        .unwrap();
    assert_eq!(exported["version"], 1);
    assert_eq!(exported["secretsIncluded"], false);
    // Portable records carry credential refs, never payloads, when redacted.
    assert!(exported["credentials"].is_array());
    assert!(exported["credentials"][0].get("payload").is_none());

    let projection = serde_json::json!({
        "defaultVisibility": "hidden",
        "overrides": [{"tool": "echo", "visibility": "visible"}]
    });
    let response = auth(
        http.patch(format!(
            "{gateway_url}/api/v1/servers/{}/projection",
            server.id
        ))
        .json(&projection),
    )
    .send()
    .await
    .unwrap();
    assert!(response.status().is_success());
    let read = auth(http.get(format!(
        "{gateway_url}/api/v1/servers/{}/projection",
        server.id
    )))
    .send()
    .await
    .unwrap()
    .json::<serde_json::Value>()
    .await
    .unwrap();
    assert_eq!(read["defaultVisibility"], "hidden");

    // Node reports are only accepted for servers actually placed on the node.
    let created_node = auth(http.post(format!("{gateway_url}/api/v1/servers")).json(
        &serde_json::json!({
            "slug": "nodefixture",
            "name": "Node Fixture",
            "kind": "node",
            "nodeId": "laptop",
            "transport": {"type": "stdio", "command": "/usr/bin/true", "args": []},
            "credentialId": null,
            "enabled": true
        }),
    ))
    .send()
    .await
    .unwrap();
    assert!(created_node.status().is_success());
    let report = serde_json::json!({"servers": [{
        "slug": "nodefixture", "status": "ready", "error": null,
        "probeOk": true, "probeDetail": "ok", "tools": 2
    }]});
    let response = auth(
        http.post(format!("{gateway_url}/api/v1/nodes/laptop/report"))
            .json(&report),
    )
    .send()
    .await
    .unwrap();
    assert!(response.status().is_success());
    // Node reports surface in the list view (the console's server table).
    let listed = auth(http.get(format!("{gateway_url}/api/v1/servers")))
        .send()
        .await
        .unwrap()
        .json::<serde_json::Value>()
        .await
        .unwrap();
    let entry = listed
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["slug"] == "nodefixture")
        .expect("node server in list");
    assert_eq!(entry["nodeReport"]["nodeId"], "laptop");

    let _ = (
        Visibility::Hidden,
        OverrideVisibility::Visible,
        ControlScope::Admin,
    );
    gateway_handle.abort();
    upstream_handle.abort();
}

#[tokio::test]
async fn oauth_flow_grants_aggregate_access_with_exact_audience() {
    let (upstream_url, upstream_handle) = fixture().await;
    let (gateway_url, _state, gateway_handle) = gateway(&upstream_url, McpToolMode::Full).await;
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();

    let metadata = http
        .get(format!(
            "{gateway_url}/.well-known/oauth-authorization-server"
        ))
        .send()
        .await
        .unwrap()
        .json::<serde_json::Value>()
        .await
        .unwrap();
    assert_eq!(
        metadata["grant_types_supported"][1].as_str(),
        Some("refresh_token"),
        "unexpected metadata: {metadata}"
    );

    let registration = http
        .post(format!("{gateway_url}/oauth/register"))
        .json(&serde_json::json!({
            "redirect_uris": ["https://app.example.com/cb"],
            "client_name": "test"
        }))
        .send()
        .await
        .unwrap()
        .json::<serde_json::Value>()
        .await
        .unwrap();
    let client_id = registration["client_id"].as_str().unwrap().to_string();

    let verifier = "verifier-verifier-verifier-verifier-verifier-123";
    let challenge = toolhome_oauth::pkce_challenge(verifier);
    let authorize = http
        .get(format!("{gateway_url}/oauth/authorize"))
        .query(&[
            ("client_id", client_id.as_str()),
            ("redirect_uri", "https://app.example.com/cb"),
            ("response_type", "code"),
            ("code_challenge", challenge.as_str()),
            ("code_challenge_method", "S256"),
            ("resource", "http://127.0.0.1:3344/mcp"),
            ("state", "oauth-state"),
        ])
        .send()
        .await
        .unwrap();
    assert!(
        authorize.status().is_redirection(),
        "authorize status: {}",
        authorize.status()
    );

    let approve_response = http
        .post(format!("{gateway_url}/oauth/authorize"))
        .json(&serde_json::json!({"state": "oauth-state"}))
        .send()
        .await
        .unwrap();
    let code: serde_json::Value = approve_response.json().await.unwrap();
    let tokens = http
        .post(format!("{gateway_url}/oauth/token"))
        .json(&serde_json::json!({
            "grant_type": "authorization_code",
            "code": code["code"].as_str().unwrap(),
            "client_id": client_id,
            "code_verifier": verifier
        }))
        .send()
        .await
        .unwrap()
        .json::<serde_json::Value>()
        .await
        .unwrap();
    let token = tokens["access_token"].as_str().unwrap().to_string();

    let body = serde_json::json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/list",
        "params": {"_meta": {
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientInfo": {"name": "oauth-test", "version": "1"},
            "io.modelcontextprotocol/clientCapabilities": {}
        }}
    });
    let response = http
        .post(format!("{gateway_url}/mcp"))
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .header("MCP-Protocol-Version", "2026-07-28")
        .header("Mcp-Method", "tools/list")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert!(
        response.status().is_success(),
        "OAuth token should grant MCP access: {}",
        response.status()
    );

    gateway_handle.abort();
    upstream_handle.abort();
}

#[tokio::test]
async fn market_install_and_uninstall_closes_the_catalog_loop() {
    let (upstream_url, upstream_handle) = fixture().await;
    let (gateway_url, state, gateway_handle) = gateway(&upstream_url, McpToolMode::Full).await;
    let http = reqwest::Client::new();
    let auth = |request: reqwest::RequestBuilder| {
        request.header("authorization", "Bearer tch_ctl_e2e-control-secret")
    };

    let catalog = auth(http.get(format!("{gateway_url}/api/v1/market")))
        .send()
        .await
        .unwrap()
        .json::<serde_json::Value>()
        .await
        .unwrap();
    assert_eq!(catalog.as_array().unwrap().len(), 35);

    let started = auth(
        http.post(format!("{gateway_url}/api/v1/market/context7/install"))
            .json(&serde_json::json!({"values": {}})),
    )
    .send()
    .await
    .unwrap()
    .json::<serde_json::Value>()
    .await
    .unwrap();
    let job_id = started["jobId"].as_str().unwrap().to_string();

    let mut job = serde_json::Value::Null;
    for _ in 0..50 {
        job = auth(http.get(format!("{gateway_url}/api/v1/market/install/{job_id}")))
            .send()
            .await
            .unwrap()
            .json::<serde_json::Value>()
            .await
            .unwrap();
        if job["status"] == "completed" || job["status"] == "failed" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(job["status"], "completed", "job: {job}");

    let installations = auth(http.get(format!("{gateway_url}/api/v1/market/installations")))
        .send()
        .await
        .unwrap()
        .json::<serde_json::Value>()
        .await
        .unwrap();
    assert!(
        installations
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["entryId"] == "context7")
    );
    assert!(
        state
            .store
            .get_server_by_slug("context7")
            .await
            .unwrap()
            .is_some()
    );

    let response = auth(http.post(format!("{gateway_url}/api/v1/market/context7/uninstall")))
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success());
    assert!(
        state
            .store
            .get_server_by_slug("context7")
            .await
            .unwrap()
            .is_none()
    );

    gateway_handle.abort();
    upstream_handle.abort();
}

#[tokio::test]
async fn management_mcp_exposes_the_control_surface() {
    let (upstream_url, upstream_handle) = fixture().await;
    let (gateway_url, _state, gateway_handle) = gateway(&upstream_url, McpToolMode::Full).await;
    let http = reqwest::Client::new();
    let url = format!("{gateway_url}/manage/mcp");
    let auth = |request: reqwest::RequestBuilder| {
        request.header("authorization", "Bearer tch_ctl_e2e-control-secret")
    };

    let envelope = serde_json::json!({
        "_meta": {"io.modelcontextprotocol/protocolVersion": "2026-07-28"}
    });
    let listed = auth(http.post(&url).json(&serde_json::json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": envelope
    })))
    .send()
    .await
    .unwrap()
    .json::<serde_json::Value>()
    .await
    .unwrap();
    let names: Vec<&str> = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"server_list"));
    assert!(names.contains(&"market_install"));
    assert!(names.contains(&"tool_set_visibility"));

    let called = auth(http.post(&url).json(&serde_json::json!({
        "jsonrpc": "2.0", "id": 2, "method": "tools/call",
        "params": {
            "name": "home_status",
            "arguments": {},
            "_meta": {"io.modelcontextprotocol/protocolVersion": "2026-07-28"}
        }
    })))
    .send()
    .await
    .unwrap()
    .json::<serde_json::Value>()
    .await
    .unwrap();
    let text = called["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("servers"));
    assert_eq!(called["result"]["isError"], false);

    gateway_handle.abort();
    upstream_handle.abort();
}

#[tokio::test]
async fn harness_import_closes_the_migration_loop() {
    let (upstream_url, upstream_handle) = fixture().await;
    let (gateway_url, state, gateway_handle) = gateway(&upstream_url, McpToolMode::Full).await;
    let http = reqwest::Client::new();
    let auth = |request: reqwest::RequestBuilder| {
        request.header("authorization", "Bearer tch_ctl_e2e-control-secret")
    };

    let harness = serde_json::json!({
        "mcpServers": {
            "Legacy GH": {"command": "node", "args": ["/legacy/gh.js"], "env": {"TOKEN": "x"}},
            "Legacy HTTP": {"url": "https://legacy.example.test/mcp", "headers": {"X-Key": "v"}}
        }
    });
    let report = auth(
        http.post(format!("{gateway_url}/api/v1/config/import-harness"))
            .json(&serde_json::json!({
                "text": harness.to_string(),
                "format": "json",
                "key": "mcpServers",
                "dryRun": true
            })),
    )
    .send()
    .await
    .unwrap()
    .json::<serde_json::Value>()
    .await
    .unwrap();
    assert_eq!(report["imported"], 0);
    assert_eq!(report["servers"].as_array().unwrap().len(), 2);

    let report = auth(http.post(format!("{gateway_url}/api/v1/config/import-harness"))
        .json(&serde_json::json!({"text": harness.to_string(), "format": "json", "key": "mcpServers"})))
        .send().await.unwrap().json::<serde_json::Value>().await.unwrap();
    assert_eq!(report["imported"], 2);
    assert!(
        state
            .store
            .get_server_by_slug("legacy-gh")
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        state
            .store
            .get_server_by_slug("legacy-http")
            .await
            .unwrap()
            .is_some()
    );

    // A node label places stdio entries on that machine and leaves remote ones
    // on the host; upsert updates the existing record instead of conflicting.
    let placed = serde_json::json!({
        "mcpServers": {
            "Legacy GH": {"command": "node", "args": ["/legacy/gh2.js"]},
            "Legacy Node": {"command": "node", "args": ["/legacy/node.js"]}
        }
    });
    let report = auth(
        http.post(format!("{gateway_url}/api/v1/config/import-harness"))
            .json(&serde_json::json!({
                "text": placed.to_string(),
                "format": "json",
                "key": "mcpServers",
                "nodeId": "laptop",
                "upsert": true
            })),
    )
    .send()
    .await
    .unwrap()
    .json::<serde_json::Value>()
    .await
    .unwrap();
    // Kind is immutable, so the existing home entry stays a conflict rather
    // than being silently moved onto the node; the new entry lands there.
    assert_eq!(report["imported"], 1);
    assert_eq!(report["skipped"], 1);
    let unchanged = state
        .store
        .get_server_by_slug("legacy-gh")
        .await
        .unwrap()
        .expect("server");
    assert_eq!(unchanged.kind, ServerKind::Home);
    assert_eq!(unchanged.node_id, None);
    let node = state
        .store
        .get_server_by_slug("legacy-node")
        .await
        .unwrap()
        .expect("node server");
    assert_eq!(node.kind, ServerKind::Node);
    assert_eq!(node.node_id.as_deref(), Some("laptop"));

    // Upsert without a placement change updates the record in place.
    let rewritten = serde_json::json!({
        "mcpServers": {"Legacy GH": {"command": "node", "args": ["/legacy/gh2.js"]}}
    });
    let report = auth(
        http.post(format!("{gateway_url}/api/v1/config/import-harness"))
            .json(&serde_json::json!({
                "text": rewritten.to_string(),
                "format": "json",
                "key": "mcpServers",
                "upsert": true
            })),
    )
    .send()
    .await
    .unwrap()
    .json::<serde_json::Value>()
    .await
    .unwrap();
    assert_eq!(report["imported"], 1);
    let updated = state
        .store
        .get_server_by_slug("legacy-gh")
        .await
        .unwrap()
        .expect("server");
    assert_eq!(
        updated.transport,
        Transport::Stdio {
            command: "node".into(),
            args: vec!["/legacy/gh2.js".into()],
            cwd: None,
            env: Default::default(),
            protocol_mode: ProtocolMode::Auto,
        }
    );

    gateway_handle.abort();
    upstream_handle.abort();
}
