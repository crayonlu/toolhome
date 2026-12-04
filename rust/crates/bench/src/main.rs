//! End-to-end benchmark for the Rust gateway. Mirrors `scripts/bench-gateway.ts`
//! in the TypeScript tree: local fixture MCP upstream, real streamable HTTP in
//! both hops, p50/p95/p99 reported so the two implementations can be compared
//! under the same workload.

use std::sync::Arc;
use std::time::Instant;
use toolhome_market::MarketService;

use axum::Router;
use rmcp::ServiceExt;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, ContentBlock, ListToolsResult, ProtocolVersion,
    ServerCapabilities, ServerConfig, Tool,
};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::tower::{
    StreamableHttpServerConfig, StreamableHttpService,
};
use rmcp::{ErrorData, ServerHandler};
use tokio::net::TcpListener;
use toolhome_control::{AppState, router};
use toolhome_core::config::{McpToolMode, RuntimeConfig};
use toolhome_core::models::{ApiKeyKind, CreateServerInput, ProtocolMode, ServerKind, Transport};
use toolhome_crypto::{ApiKeyHasher, SecretBox, SessionService};
use toolhome_gateway::{Gateway, mcp_service};
use toolhome_oauth::OAuthServer;
use toolhome_store::{CreateKeyInput, SqliteStore};
use toolhome_upstream::UpstreamManager;

const SECRET: &str = "tch_mcp_bench-secret-000000000000000000";

#[derive(Clone)]
struct Fixture {
    tools: Vec<Tool>,
}

impl ServerHandler for Fixture {
    fn get_info(&self) -> ServerConfig {
        let mut capabilities = ServerCapabilities::default();
        capabilities.tools = Some(Default::default());
        let mut info = ServerConfig::default();
        info.protocol_version = ProtocolVersion::LATEST;
        info.capabilities = capabilities;
        info.server_info = rmcp::model::Implementation::new("fixture", "1");
        info
    }

    async fn list_tools(
        &self,
        _request: Option<rmcp::model::PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        Ok(ListToolsResult::with_all_items(self.tools.clone()))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let mut result = rmcp::model::CallToolResult::default();
        result.content = vec![ContentBlock::text(format!("ok:{}", request.name))];
        Ok(CallToolResponse::Complete(result))
    }
}

fn fixture_tools(count: usize) -> Vec<Tool> {
    (0..count)
        .map(|index| {
            let mut tool = Tool::default();
            tool.name = format!("tool_{index}_action").into();
            tool.description = Some(
                "Performs operation against the fixture resource. Supports filtering, pagination and projection."
                    .into(),
            );
            tool
        })
        .collect()
}

fn median(samples: &mut [f64]) -> f64 {
    samples.sort_by(|left, right| left.total_cmp(right));
    samples[samples.len() / 2]
}

fn percentile(samples: &[f64], p: f64) -> f64 {
    let mut sorted = samples.to_vec();
    sorted.sort_by(|left, right| left.total_cmp(right));
    let index = ((p / 100.0) * sorted.len() as f64).ceil() as usize;
    sorted[index.saturating_sub(1).min(sorted.len() - 1)]
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let value = |key: &str, default: &str| -> String {
        args.iter()
            .position(|argument| argument == key)
            .and_then(|index| args.get(index + 1))
            .cloned()
            .unwrap_or_else(|| default.to_string())
    };
    let mode = match value("--mode", "full").as_str() {
        "compact" => McpToolMode::Compact,
        _ => McpToolMode::Full,
    };
    let server_count: usize = value("--servers", "17").parse()?;
    let tool_count: usize = value("--tools", "40").parse()?;
    let iterations: usize = value("--iterations", "200").parse()?;
    let warmup: usize = value("--warmup", "30").parse()?;

    // One fixture process hosts every upstream path.
    let mut fixture_config = StreamableHttpServerConfig::default();
    fixture_config.allowed_hosts = vec!["127.0.0.1".to_string()];
    fixture_config.json_response = true;
    let tools = fixture_tools(tool_count);
    let fixture_service = StreamableHttpService::new(
        move || {
            Ok(Fixture {
                tools: tools.clone(),
            })
        },
        Arc::new(LocalSessionManager::default()),
        fixture_config,
    );
    let fixture_listener = TcpListener::bind("127.0.0.1:0").await?;
    let fixture_address = fixture_listener.local_addr()?;
    let fixture_app = Router::new().route_service("/mcp/{index}", fixture_service);
    tokio::spawn(async move {
        let _ = axum::serve(fixture_listener, fixture_app).await;
    });

    let config = RuntimeConfig {
        host: "127.0.0.1".into(),
        port: 0,
        public_url: url::Url::parse("http://127.0.0.1:3344")?,
        data_dir: std::env::temp_dir(),
        database_path: std::env::temp_dir()
            .join(format!("toolhome-bench-{}.sqlite", uuid::Uuid::new_v4())),
        master_key: "bench-master-key-0000000000000000000000000000".into(),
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
    let store = SqliteStore::open_in_memory(SecretBox::new(&config.master_key)).await?;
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
    let market = Arc::new(MarketService::new(
        store.clone(),
        config.data_dir.join("bin"),
    )?);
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
        config: Arc::new(config.clone()),
    };

    for index in 0..server_count {
        let server = store
            .create_server(CreateServerInput {
                slug: format!("bench-{index}"),
                name: format!("Bench {index}"),
                kind: ServerKind::Remote,
                node_id: None,
                transport: Transport::StreamableHttp {
                    url: format!("http://{fixture_address}/mcp/{index}"),
                    protocol_mode: ProtocolMode::Modern,
                    allow_sse_fallback: false,
                    headers: Default::default(),
                },
                credential_id: None,
                enabled: true,
                settings: Default::default(),
            })
            .await?;
        upstreams.refresh(&server).await?;
    }
    store
        .create_api_key(CreateKeyInput {
            kind: ApiKeyKind::Access,
            name: "bench".into(),
            prefix: "tch_mcp_bench".into(),
            digest: hasher.digest(SECRET),
            scope: None,
        })
        .await?;

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let app = router(state.clone());
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    // Raw JSON-RPC POSTs, exactly like scripts/bench-gateway.ts: no SDK-side
    // auto-pagination and no client-side aggregation in the measurement.
    let http = reqwest::Client::new();
    let endpoint = format!("http://{address}/mcp");
    let raw = |method: &str, body: serde_json::Value, name: Option<&str>| {
        let headers = |request: reqwest::RequestBuilder| -> reqwest::RequestBuilder {
            let request = request
                .header("content-type", "application/json")
                .header("accept", "application/json, text/event-stream")
                .header("MCP-Protocol-Version", "2026-07-28")
                .header("Mcp-Method", method)
                .header("authorization", format!("Bearer {SECRET}"));
            match name {
                Some(name) => request.header("Mcp-Name", name),
                None => request,
            }
        };
        headers(http.post(&endpoint).json(&body))
    };
    let list_body = serde_json::json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/list",
        "params": {"_meta": {
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientInfo": {"name": "bench", "version": "1"},
            "io.modelcontextprotocol/clientCapabilities": {}
        }}
    });
    let call_body = serde_json::json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {
            "name": match mode { McpToolMode::Full => "bench-0_tool-5f0-5faction", McpToolMode::Compact => "exec" },
            "arguments": match mode {
                McpToolMode::Full => serde_json::json!({"id": "x"}),
                McpToolMode::Compact => serde_json::json!({"tool": "bench-0_tool-5f0-5faction", "arguments": {"id": "x"}})
            },
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientInfo": {"name": "bench", "version": "1"},
                "io.modelcontextprotocol/clientCapabilities": {}
            }
        }
    });
    let call_name = match mode {
        McpToolMode::Full => "bench-0_tool-5f0-5faction",
        McpToolMode::Compact => "exec",
    };

    let mut list_samples = Vec::new();
    for _ in 0..warmup {
        let _ = raw("tools/list", list_body.clone(), None).send().await;
    }
    for _ in 0..iterations {
        let started = Instant::now();
        let response = raw("tools/list", list_body.clone(), None).send().await?;
        let _ = response.text().await?;
        list_samples.push(started.elapsed().as_secs_f64() * 1_000.0);
    }

    let mut call_samples = Vec::new();
    for _ in 0..warmup {
        let _ = raw("tools/call", call_body.clone(), Some(call_name))
            .send()
            .await;
    }
    for _ in 0..iterations {
        let started = Instant::now();
        let response = raw("tools/call", call_body.clone(), Some(call_name))
            .send()
            .await?;
        let _ = response.text().await?;
        call_samples.push(started.elapsed().as_secs_f64() * 1_000.0);
    }

    let mut find_samples = Vec::new();
    if matches!(mode, McpToolMode::Compact) {
        let find_body = serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {
                "name": "search",
                "arguments": {"action": "find", "query": "filter archived resources"},
                "_meta": {
                    "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                    "io.modelcontextprotocol/clientInfo": {"name": "bench", "version": "1"},
                    "io.modelcontextprotocol/clientCapabilities": {}
                }
            }
        });
        for _ in 0..warmup {
            let _ = raw("tools/call", find_body.clone(), Some("search"))
                .send()
                .await;
        }
        for _ in 0..iterations {
            let started = Instant::now();
            let response = raw("tools/call", find_body.clone(), Some("search"))
                .send()
                .await?;
            let _ = response.text().await?;
            find_samples.push(started.elapsed().as_secs_f64() * 1_000.0);
        }
    }

    println!();
    println!("# rust gateway benchmark");
    println!(
        "mode={} servers={} tools/server={} iterations={}",
        match mode {
            McpToolMode::Full => "full",
            McpToolMode::Compact => "compact",
        },
        server_count,
        tool_count,
        iterations
    );
    println!("| scenario | p50 ms | p95 ms | p99 ms |");
    println!("| --- | ---: | ---: | ---: |");
    let mut scenarios: Vec<(&str, &mut Vec<f64>)> = vec![
        ("tools/list", &mut list_samples),
        ("tools/call", &mut call_samples),
    ];
    if !find_samples.is_empty() {
        scenarios.push(("compact search find", &mut find_samples));
    }
    for (name, samples) in scenarios {
        println!(
            "| {name} | {:.2} | {:.2} | {:.2} |",
            median(samples),
            percentile(samples, 95.0),
            percentile(samples, 99.0)
        );
    }
    println!();
    upstreams.close().await;
    store.close().await;
    Ok(())
}
