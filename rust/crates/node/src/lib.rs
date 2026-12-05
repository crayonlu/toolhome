//! Node-side local gateway. It serves the aggregate tool catalog from the
//! local capability mirror without spawning any upstream process, which is what
//! lets a machine with node-hosted servers answer discovery offline.

use std::sync::Arc;

use rmcp::ErrorData;
use rmcp::ServerHandler;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ClientConfig, ContentBlock,
    Implementation, ListToolsResult, ProtocolVersion, ServerCapabilities, ServerConfig, Tool,
};
use rmcp::service::{ClientLifecycleMode, ClientServiceExt, RequestContext, RoleServer};
use serde_json::Value;
use toolhome_core::config::McpToolMode;
use toolhome_core::models::{CapabilitySnapshot, ServerRecord};
use toolhome_core::naming;
use toolhome_gateway::compact::{self, COMPACT_BUDGET_BYTES, CompactCatalog};
use toolhome_store::SqliteStore;

/// Path of the node mirror: `$TOOLHOME_NODE_MIRROR`, else
/// `~/.config/toolhome/node.sqlite` (the TypeScript node agent's location).
pub fn mirror_path() -> std::path::PathBuf {
    if let Ok(path) = std::env::var("TOOLHOME_NODE_MIRROR") {
        return std::path::PathBuf::from(path);
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    std::path::PathBuf::from(home).join(".config/toolhome/node.sqlite")
}

/// The deterministic key the mirror is encrypted with; it holds no secrets.
pub fn mirror_key(node_id: &str) -> String {
    format!("toolhome-local-node:{node_id}")
}

/// Local health of the servers placed on this machine, read from the mirror.
pub async fn read_node_status(node_id: &str) -> Result<serde_json::Value, anyhow::Error> {
    let path = mirror_path();
    let exists = path.exists();
    let mut servers: Vec<serde_json::Value> = Vec::new();
    if exists {
        let store =
            SqliteStore::open(&path, toolhome_crypto::SecretBox::new(&mirror_key(node_id))).await?;
        let mut records: Vec<ServerRecord> = store
            .list_servers()
            .await?
            .into_iter()
            .filter(|server| {
                server.kind == toolhome_core::models::ServerKind::Node
                    && server.node_id.as_deref() == Some(node_id)
            })
            .collect();
        records.sort_by(|left, right| left.slug.cmp(&right.slug));
        for server in records {
            let runtime = store.get_runtime_state(&server.id).await.ok().flatten();
            let snapshot = store.get_snapshot(&server.id).await.ok().flatten();
            let transport = match &server.transport {
                toolhome_core::models::Transport::Stdio { command, args, .. } => {
                    format!("{command} {}", args.join(" ")).trim().to_string()
                }
                toolhome_core::models::Transport::StreamableHttp { url, .. } => url.clone(),
            };
            servers.push(serde_json::json!({
                "slug": server.slug,
                "enabled": server.enabled,
                "status": runtime.as_ref().map(|value| value.status.as_str()).unwrap_or("unknown"),
                "lastError": runtime.as_ref().and_then(|value| value.last_error.clone()),
                "updatedAt": runtime.as_ref().map(|value| value.updated_at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)),
                "transportSummary": transport,
                "tools": snapshot.as_ref().map(|value| value.tools.len()),
                "resources": snapshot.as_ref().map(|value| value.resources.len()),
                "prompts": snapshot.as_ref().map(|value| value.prompts.len()),
            }));
        }
        store.close().await;
    }
    Ok(serde_json::json!({
        "nodeId": node_id,
        "mirrorPath": path.display().to_string(),
        "mirrorExists": exists,
        "servers": servers,
    }))
}

/// The body the host accepts for `POST /api/v1/nodes/{id}/report`.
pub fn node_report_body(status: &serde_json::Value) -> serde_json::Value {
    let servers: Vec<serde_json::Value> = status["servers"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .map(|server| {
            serde_json::json!({
                "slug": server["slug"],
                "status": server["status"],
                "error": server["lastError"],
                "tools": server["tools"],
            })
        })
        .collect();
    serde_json::json!({"servers": servers})
}

#[derive(Clone)]
pub struct LocalGateway {
    pub entries: Arc<Vec<(ServerRecord, CapabilitySnapshot)>>,
    /// Credential values per slug, materialized by the host at session start;
    /// the mirror itself never holds secrets.
    pub credential_env:
        Arc<std::collections::BTreeMap<String, std::collections::BTreeMap<String, String>>>,
    /// `full` lists every aggregate tool; `compact` exposes only `search`/`exec`.
    pub mode: McpToolMode,
}

impl LocalGateway {
    pub async fn from_store(store: &SqliteStore) -> Result<Self, anyhow::Error> {
        Self::from_store_for_node(store, None).await
    }

    /// Build the gateway from freshly fetched entries (control-plane records and
    /// snapshots) instead of the mirror, so a server added on the host is
    /// visible immediately and server ids match the host for runtime lookups.
    pub fn from_entries(entries: Vec<(ServerRecord, CapabilitySnapshot)>) -> Self {
        let mut entries = entries;
        entries.sort_by(|left, right| left.0.slug.cmp(&right.0.slug));
        Self {
            entries: Arc::new(entries),
            credential_env: Arc::new(Default::default()),
            mode: McpToolMode::Full,
        }
    }

    /// Only the servers placed on `node_id` (or every server when `None`).
    pub async fn from_store_for_node(
        store: &SqliteStore,
        node_id: Option<&str>,
    ) -> Result<Self, anyhow::Error> {
        let mut entries = Vec::new();
        for server in store.list_servers().await? {
            if !server.enabled {
                continue;
            }
            if let Some(node) = node_id {
                if server.kind != toolhome_core::models::ServerKind::Node
                    || server.node_id.as_deref() != Some(node)
                {
                    continue;
                }
            }
            if let Some(snapshot) = store.get_snapshot(&server.id).await? {
                entries.push((server, (*snapshot).clone()));
            }
        }
        entries.sort_by(|left, right| left.0.slug.cmp(&right.0.slug));
        Ok(Self {
            entries: Arc::new(entries),
            credential_env: Arc::new(Default::default()),
            mode: McpToolMode::Full,
        })
    }

    /// All aggregate tool names from the local mirror.
    pub fn tool_names(&self) -> Vec<String> {
        let mut names = Vec::new();
        for (server, snapshot) in self.entries.iter() {
            for tool in &snapshot.tools {
                names.push(naming::aggregate_tool_name(&server.slug, &tool.name));
            }
        }
        names.sort();
        names
    }

    /// Compact `search`/`exec` surface over the entries already loaded in memory.
    async fn compact_call(
        &self,
        request: &CallToolRequestParams,
    ) -> Result<CallToolResult, ErrorData> {
        let rows: Vec<(ServerRecord, CapabilitySnapshot)> = self.entries.iter().cloned().collect();
        let catalog = CompactCatalog::from_snapshots(&rows, &|_: &str, _: &str| true);
        let name = request.name.as_ref();
        let arguments = request.arguments.clone().unwrap_or_default();
        match name {
            "search" => {
                let action = arguments
                    .get("action")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let value = match action {
                    "servers" => {
                        serde_json::json!({"kind": "servers", "servers": catalog.servers()})
                    }
                    "find" => {
                        let query = arguments.get("query").and_then(Value::as_str).unwrap_or("");
                        if query.is_empty() {
                            return Ok(compact::error_result(
                                "invalid_arguments",
                                "query is required",
                                "fix_arguments",
                            ));
                        }
                        let server = arguments.get("server").and_then(Value::as_str);
                        serde_json::json!({"kind": "find", "tools": catalog.find(query, server, 10)})
                    }
                    "describe" => {
                        let tool = arguments.get("tool").and_then(Value::as_str).unwrap_or("");
                        match catalog.describe(tool) {
                            Some(value) => value,
                            None => {
                                return Ok(compact::error_result(
                                    "unknown_tool",
                                    "Unknown tool",
                                    "retry_search",
                                ));
                            }
                        }
                    }
                    _ => {
                        return Ok(compact::error_result(
                            "invalid_arguments",
                            "action must be servers, find or describe",
                            "fix_arguments",
                        ));
                    }
                };
                Ok(if compact::within_budget(&value, COMPACT_BUDGET_BYTES) {
                    compact::json_result(value)
                } else {
                    compact::error_result(
                        "definition_too_large",
                        "Result exceeds the discovery budget",
                        "use_individual",
                    )
                })
            }
            "exec" => {
                let tool = arguments.get("tool").and_then(Value::as_str).unwrap_or("");
                if !catalog.known(tool) {
                    return Ok(compact::error_result(
                        "unknown_tool",
                        "Unknown tool",
                        "retry_search",
                    ));
                }
                let mut target = None;
                for (server, snapshot) in self.entries.iter() {
                    for candidate in &snapshot.tools {
                        if naming::aggregate_tool_name(&server.slug, &candidate.name) == tool {
                            target = Some((server.clone(), candidate.name.clone()));
                            break;
                        }
                    }
                    if target.is_some() {
                        break;
                    }
                }
                let Some((server, tool_name)) = target else {
                    return Ok(compact::unknown_tool_result(tool));
                };
                let call_args = arguments
                    .get("arguments")
                    .and_then(Value::as_object)
                    .cloned();
                let credential_env = self
                    .credential_env
                    .get(&server.slug)
                    .cloned()
                    .unwrap_or_default();
                match run_on_server(&server, &tool_name, call_args, &credential_env).await {
                    Ok(result) => Ok(result),
                    Err(message) => {
                        let mut result = CallToolResult::default();
                        result.content = vec![ContentBlock::text(message)];
                        result.is_error = Some(true);
                        Ok(result)
                    }
                }
            }
            _ => Ok(compact::unknown_tool_result(name)),
        }
    }
}

/// Spawns one node-placed server, calls a tool and disconnects.
async fn run_on_server(
    server: &ServerRecord,
    tool: &str,
    arguments: Option<serde_json::Map<String, serde_json::Value>>,
    credential_env: &std::collections::BTreeMap<String, String>,
) -> Result<rmcp::model::CallToolResult, String> {
    use rmcp::ServiceExt;
    match &server.transport {
        toolhome_core::models::Transport::Stdio {
            command,
            args,
            cwd,
            env,
            ..
        } => {
            let mut process = tokio::process::Command::new(command);
            process.args(args);
            // ToolHome's own secrets must not reach a third-party server.
            process.env_clear();
            for (key, value) in std::env::vars() {
                if !key.starts_with("TOOLHOME_") {
                    process.env(key, value);
                }
            }
            for (key, value) in env {
                process.env(key, value);
            }
            for (key, value) in credential_env {
                process.env(key, value);
            }
            if let Some(cwd) = cwd {
                process.current_dir(cwd);
            }
            let transport = rmcp::transport::TokioChildProcess::new(process)
                .map_err(|error| format!("cannot launch {}: {error}", server.slug))?;
            let client = ()
                .serve(transport)
                .await
                .map_err(|error| format!("cannot connect to {}: {error}", server.slug))?;
            let mut params = CallToolRequestParams::default();
            params.name = tool.to_string().into();
            params.arguments = arguments;
            let response = client.peer().call_tool_once(params).await;
            let _ = client.cancel().await;
            match response {
                Ok(rmcp::model::CallToolResponse::Complete(result)) => Ok(result),
                Ok(_) => Err(format!(
                    "{} returned an unsupported tool response",
                    server.slug
                )),
                Err(error) => Err(format!("{} failed: {error}", server.slug)),
            }
        }
        toolhome_core::models::Transport::StreamableHttp {
            url,
            headers,
            allow_sse_fallback,
            ..
        } => {
            let mut config =
                rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig::default();
            config.uri = url.clone().into();
            config.allow_stateless = true;
            for (name, value) in headers {
                if let (Ok(name), Ok(value)) = (
                    http::HeaderName::from_bytes(name.as_bytes()),
                    http::HeaderValue::from_str(value),
                ) {
                    config.custom_headers.insert(name, value);
                }
            }
            let _ = allow_sse_fallback;
            let transport =
                rmcp::transport::streamable_http_client::StreamableHttpClientTransport::with_client(
                    reqwest::Client::new(),
                    config,
                );
            let client = ()
                .serve(transport)
                .await
                .map_err(|error| format!("cannot connect to {}: {error}", server.slug))?;
            let mut params = CallToolRequestParams::default();
            params.name = tool.to_string().into();
            params.arguments = arguments;
            let response = client.peer().call_tool_once(params).await;
            let _ = client.cancel().await;
            match response {
                Ok(rmcp::model::CallToolResponse::Complete(result)) => Ok(result),
                Ok(_) => Err(format!(
                    "{} returned an unsupported tool response",
                    server.slug
                )),
                Err(error) => Err(format!("{} failed: {error}", server.slug)),
            }
        }
    }
}

/// Discover one node server's surfaces by connecting to it locally. Node
/// servers are always stdio, and the host cannot run them, so a snapshot has to
/// be produced on this machine. Returns `None` if the server cannot be reached.
pub async fn discover_snapshot(server: &ServerRecord) -> Option<CapabilitySnapshot> {
    let toolhome_core::models::Transport::Stdio {
        command,
        args,
        cwd,
        env,
        ..
    } = &server.transport
    else {
        return None;
    };
    let mut process = tokio::process::Command::new(command);
    process.args(args);
    // ToolHome's own secrets must not reach a third-party server.
    process.env_clear();
    for (key, value) in std::env::vars() {
        if !key.starts_with("TOOLHOME_") {
            process.env(key, value);
        }
    }
    for (key, value) in env {
        process.env(key, value);
    }
    if let Some(cwd) = cwd {
        process.current_dir(cwd);
    }
    let transport = rmcp::transport::TokioChildProcess::new(process).ok()?;
    let mut client_config = ClientConfig::default();
    client_config.protocol_version = ProtocolVersion::V_2025_11_25;
    client_config.client_info = Implementation::new("toolhome-probe", env!("CARGO_PKG_VERSION"));
    let client = client_config
        .serve_with_lifecycle(transport, ClientLifecycleMode::Initialize)
        .await
        .ok()?;
    let (protocol_version, capabilities, server_info, instructions) = match client.peer_info() {
        Some(info) => (
            info.protocol_version.to_string(),
            serde_json::to_value(&info.capabilities).unwrap_or(serde_json::Value::Null),
            Some(serde_json::to_value(&info.server_info).unwrap_or_default()),
            info.instructions.clone(),
        ),
        None => (String::new(), serde_json::Value::Null, None, None),
    };
    let has = |key: &str| capabilities.get(key).is_some();
    let tools = if has("tools") {
        client.list_all_tools().await.unwrap_or_default()
    } else {
        Vec::new()
    };
    let prompts = if has("prompts") {
        client.list_all_prompts().await.unwrap_or_default()
    } else {
        Vec::new()
    };
    let resources = if has("resources") {
        client.list_all_resources().await.unwrap_or_default()
    } else {
        Vec::new()
    };
    let resource_templates = if has("resources") {
        client
            .list_all_resource_templates()
            .await
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let _ = client.cancel().await;
    let protocol_era = if protocol_version.starts_with("2026") {
        toolhome_core::models::ProtocolEra::Modern
    } else {
        toolhome_core::models::ProtocolEra::Legacy
    };
    Some(CapabilitySnapshot {
        server_id: server.id.clone(),
        version: 1,
        protocol_version,
        protocol_era,
        server_info,
        capabilities,
        instructions,
        tools,
        resources,
        resource_templates,
        prompts,
        list_results: Default::default(),
        fingerprint: String::new(),
        refreshed_at: chrono::Utc::now(),
    })
}

/// Probe one node server: connect and complete the MCP initialize handshake,
/// returning a `RuntimeState` (ready/unreachable). Node servers are stdio.
pub async fn probe(server: &ServerRecord) -> toolhome_core::models::RuntimeState {
    use toolhome_core::models::{ProtocolEra, RuntimeState, RuntimeStatus};
    let mut state = RuntimeState::unknown(server.id.clone());
    state.updated_at = chrono::Utc::now();
    let toolhome_core::models::Transport::Stdio {
        command,
        args,
        cwd,
        env,
        ..
    } = &server.transport
    else {
        state.status = RuntimeStatus::Unreachable;
        state.last_error = Some("only stdio node servers can be probed".into());
        return state;
    };
    let mut process = tokio::process::Command::new(command);
    process.args(args);
    process.env_clear();
    for (key, value) in std::env::vars() {
        if !key.starts_with("TOOLHOME_") {
            process.env(key, value);
        }
    }
    for (key, value) in env {
        process.env(key, value);
    }
    if let Some(cwd) = cwd {
        process.current_dir(cwd);
    }
    let transport = match rmcp::transport::TokioChildProcess::new(process) {
        Ok(transport) => transport,
        Err(error) => {
            state.status = RuntimeStatus::Unreachable;
            state.last_error = Some(error.to_string());
            return state;
        }
    };
    // Initialize with an older protocol version: strict servers (Azure) reject
    // the newest one, and legacy initialize avoids a discover probe that crashes
    // older servers.
    let mut client_config = ClientConfig::default();
    client_config.protocol_version = ProtocolVersion::V_2025_11_25;
    client_config.client_info = Implementation::new("toolhome-probe", env!("CARGO_PKG_VERSION"));
    let startup = client_config.serve_with_lifecycle(transport, ClientLifecycleMode::Initialize);
    match tokio::time::timeout(std::time::Duration::from_secs(75), startup).await {
        Ok(Ok(client)) => {
            if let Some(info) = client.peer_info() {
                let version = info.protocol_version.to_string();
                state.protocol_era = Some(if version.starts_with("2026") {
                    ProtocolEra::Modern
                } else {
                    ProtocolEra::Legacy
                });
                state.protocol_version = Some(version);
            }
            let _ = client.cancel().await;
            state.status = RuntimeStatus::Ready;
            state.last_success_at = Some(chrono::Utc::now());
        }
        Ok(Err(error)) => {
            state.status = RuntimeStatus::Unreachable;
            state.last_error = Some(error.to_string());
        }
        Err(_) => {
            state.status = RuntimeStatus::Unreachable;
            state.last_error = Some("probe timed out".into());
        }
    }
    state
}

/// Probe every enabled node server placed on this machine and persist the result
/// to the mirror's runtime states. Probes run concurrently. With `ttl`, servers
/// that already have a fresh non-unknown state are skipped (cheap re-checks).
pub async fn probe_and_record(
    node_id: &str,
    ttl: Option<std::time::Duration>,
) -> Result<usize, anyhow::Error> {
    use toolhome_core::models::{RuntimeStatus, ServerKind};
    let path = mirror_path();
    let store =
        SqliteStore::open(&path, toolhome_crypto::SecretBox::new(&mirror_key(node_id))).await?;
    let servers: Vec<ServerRecord> = store
        .list_servers()
        .await?
        .into_iter()
        .filter(|server| {
            server.enabled
                && server.kind == ServerKind::Node
                && server.node_id.as_deref() == Some(node_id)
        })
        .collect();
    let mut to_probe = Vec::new();
    for server in servers {
        if let Some(ttl) = ttl {
            if let Ok(Some(state)) = store.get_runtime_state(&server.id).await {
                let fresh = !matches!(state.status, RuntimeStatus::Unknown)
                    && (chrono::Utc::now() - state.updated_at)
                        .to_std()
                        .map(|age| age < ttl)
                        .unwrap_or(false);
                if fresh {
                    continue;
                }
            }
        }
        to_probe.push(server);
    }
    let probed = to_probe.len();
    // Bound concurrency: heavy stdio servers (npx/uvx cold starts) contend badly
    // when every probe is spawned at once.
    for chunk in to_probe.chunks(4) {
        let mut handles = Vec::new();
        for server in chunk {
            let probe_store = store.clone();
            let server = server.clone();
            handles.push(tokio::spawn(async move {
                let state = probe(&server).await;
                let _ = probe_store.save_runtime_state(&state).await;
            }));
        }
        for handle in handles {
            let _ = handle.await;
        }
    }
    store.close().await;
    Ok(probed)
}

impl ServerHandler for LocalGateway {
    fn get_info(&self) -> ServerConfig {
        let mut capabilities = ServerCapabilities::default();
        capabilities.tools = Some(Default::default());
        let mut info = ServerConfig::default();
        info.protocol_version = ProtocolVersion::LATEST;
        info.capabilities = capabilities;
        info.server_info =
            rmcp::model::Implementation::new("toolhome-local", env!("CARGO_PKG_VERSION"));
        info
    }

    async fn list_tools(
        &self,
        _request: Option<rmcp::model::PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        if self.mode == McpToolMode::Compact {
            return Ok(ListToolsResult::with_all_items(
                toolhome_gateway::compact_tools(),
            ));
        }
        let mut tools: Vec<Tool> = Vec::new();
        for (server, snapshot) in self.entries.iter() {
            for tool in &snapshot.tools {
                let mut exposed = tool.clone();
                exposed.name = naming::aggregate_tool_name(&server.slug, &tool.name).into();
                tools.push(exposed);
            }
        }
        tools.sort_by(|left, right| left.name.cmp(&right.name));
        Ok(ListToolsResult::with_all_items(tools))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        if self.mode == McpToolMode::Compact {
            return Ok(CallToolResponse::Complete(
                self.compact_call(&request).await?,
            ));
        }
        // Resolve the exposed aggregate name back to one server and one upstream
        // tool, then spawn that server for the call. Children are not kept warm:
        // a node session runs few calls and a stale child is worse than a spawn.
        let mut target = None;
        for (server, snapshot) in self.entries.iter() {
            for tool in &snapshot.tools {
                if naming::aggregate_tool_name(&server.slug, &tool.name) == request.name {
                    target = Some((server.clone(), tool.name.clone()));
                    break;
                }
            }
            if target.is_some() {
                break;
            }
        }
        let Some((server, tool_name)) = target else {
            return Err(ErrorData::invalid_params(
                format!("Unknown tool: {}", request.name),
                None,
            ));
        };
        let arguments = request.arguments.clone();
        let credential_env = self
            .credential_env
            .get(&server.slug)
            .cloned()
            .unwrap_or_default();
        match run_on_server(&server, &tool_name, arguments, &credential_env).await {
            Ok(result) => Ok(CallToolResponse::Complete(result)),
            Err(message) => {
                let mut result = rmcp::model::CallToolResult::default();
                result.content = vec![rmcp::model::ContentBlock::text(message)];
                result.is_error = Some(true);
                Ok(CallToolResponse::Complete(result))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use toolhome_core::models::{CapabilitySnapshot, ListResults, ProtocolEra};

    #[tokio::test]
    async fn mirror_exposes_aggregate_names_without_upstreams() {
        let store = SqliteStore::open_in_memory(toolhome_crypto::SecretBox::new(
            "node-test-master-key-0000000000000000000000",
        ))
        .await
        .unwrap();
        let server = store
            .create_server(toolhome_core::models::CreateServerInput {
                slug: "gh".into(),
                name: "GitHub".into(),
                kind: toolhome_core::models::ServerKind::Remote,
                node_id: None,
                transport: toolhome_core::models::Transport::StreamableHttp {
                    url: "https://example.test/mcp".into(),
                    protocol_mode: toolhome_core::models::ProtocolMode::Modern,
                    allow_sse_fallback: false,
                    headers: Default::default(),
                },
                credential_id: None,
                enabled: true,
                settings: Default::default(),
            })
            .await
            .unwrap();
        let mut tool = rmcp::model::Tool::default();
        tool.name = "search_code".into();
        let snapshot = CapabilitySnapshot {
            server_id: server.id,
            version: 1,
            protocol_version: "2026-07-28".into(),
            protocol_era: ProtocolEra::Modern,
            server_info: None,
            capabilities: serde_json::json!({"tools": {}}),
            instructions: None,
            tools: vec![tool],
            resources: vec![],
            resource_templates: vec![],
            prompts: vec![],
            list_results: ListResults::default(),
            fingerprint: "fp".into(),
            refreshed_at: chrono::Utc::now(),
        };
        store.save_snapshot(&snapshot).await.unwrap();
        let gateway = LocalGateway::from_store(&store).await.unwrap();
        assert_eq!(gateway.tool_names(), vec!["gh_search-5fcode"]);
    }

    #[tokio::test]
    async fn compact_surface_searches_and_rejects_unknown_exec() {
        use toolhome_core::models::{CreateServerInput, ProtocolMode, ServerKind, Transport};
        let store = SqliteStore::open_in_memory(toolhome_crypto::SecretBox::new(
            "node-test-master-key-0000000000000000000000",
        ))
        .await
        .unwrap();
        let server = store
            .create_server(CreateServerInput {
                slug: "gh".into(),
                name: "GitHub".into(),
                kind: ServerKind::Node,
                node_id: Some("laptop".into()),
                transport: Transport::Stdio {
                    command: "true".into(),
                    args: vec![],
                    cwd: None,
                    env: Default::default(),
                    protocol_mode: ProtocolMode::Legacy,
                },
                credential_id: None,
                enabled: true,
                settings: Default::default(),
            })
            .await
            .unwrap();
        let mut tool = rmcp::model::Tool::default();
        tool.name = "search_code".into();
        tool.description = Some("search code in a repository".into());
        let snapshot = CapabilitySnapshot {
            server_id: server.id.clone(),
            version: 1,
            protocol_version: "2024-11-05".into(),
            protocol_era: ProtocolEra::Legacy,
            server_info: None,
            capabilities: serde_json::json!({"tools": {}}),
            instructions: None,
            tools: vec![tool],
            resources: vec![],
            resource_templates: vec![],
            prompts: vec![],
            list_results: ListResults::default(),
            fingerprint: "fp".into(),
            refreshed_at: chrono::Utc::now(),
        };
        let mut gateway = LocalGateway::from_entries(vec![(server, snapshot)]);
        gateway.mode = McpToolMode::Compact;

        let mut req = CallToolRequestParams::default();
        req.name = "search".into();
        req.arguments =
            Some(serde_json::from_value(serde_json::json!({"action": "servers"})).unwrap());
        let servers = gateway.compact_call(&req).await.unwrap();
        let value = servers.structured_content.unwrap();
        assert_eq!(value["kind"], "servers");
        assert!(
            value["servers"]
                .as_array()
                .unwrap()
                .iter()
                .any(|s| s["name"] == "gh")
        );

        req.arguments = Some(
            serde_json::from_value(serde_json::json!({"action": "find", "query": "search code"}))
                .unwrap(),
        );
        let found = gateway.compact_call(&req).await.unwrap();
        let value = found.structured_content.unwrap();
        assert!(
            value["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t["tool"] == "gh_search-5fcode")
        );

        req.name = "exec".into();
        req.arguments = Some(
            serde_json::from_value(serde_json::json!({"tool": "nope", "arguments": {}})).unwrap(),
        );
        let unknown = gateway.compact_call(&req).await.unwrap();
        assert_eq!(unknown.is_error, Some(true));
        assert_eq!(unknown.structured_content.unwrap()["code"], "unknown_tool");
    }
}
