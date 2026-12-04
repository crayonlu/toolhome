//! Node-side local gateway. It serves the aggregate tool catalog from the
//! local capability mirror without spawning any upstream process, which is what
//! lets a machine with node-hosted servers answer discovery offline.

use std::sync::Arc;

use rmcp::ErrorData;
use rmcp::ServerHandler;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, ListToolsResult, ProtocolVersion, ServerCapabilities,
    ServerConfig, Tool,
};
use rmcp::service::{RequestContext, RoleServer};
use toolhome_core::models::{CapabilitySnapshot, ServerRecord};
use toolhome_core::naming;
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
}

impl LocalGateway {
    pub async fn from_store(store: &SqliteStore) -> Result<Self, anyhow::Error> {
        Self::from_store_for_node(store, None).await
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
}
