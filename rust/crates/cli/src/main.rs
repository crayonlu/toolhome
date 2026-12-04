//! ToolHome command-line client. Every command goes through the control API,
//! so the CLI cannot drift from what the server actually exposes.

mod harness;
mod mcp_call;
mod migrate;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use reqwest::{Client, Method};
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;

#[derive(Debug, Parser)]
#[command(name = "toolhome", version, about = "Manage a ToolHome instance")]
struct Cli {
    /// Instance URL, defaults to TOOLHOME_URL, the saved login, or http://127.0.0.1:3344
    #[arg(long, env = "TOOLHOME_URL", global = true)]
    url: Option<String>,
    /// Control key, defaults to TOOLHOME_CONTROL_KEY
    ///
    /// `--key` is the TypeScript CLI's spelling, kept as an alias so existing
    /// scripts work unchanged.
    #[arg(long, env = "TOOLHOME_CONTROL_KEY", global = true, alias = "key")]
    control_key: Option<String>,
    /// human or json
    #[arg(long, default_value = "human", global = true)]
    output: String,
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Server management
    Server {
        #[command(subcommand)]
        action: ServerAction,
    },
    /// Hosted CLI management
    Cli {
        #[command(subcommand)]
        action: CliAction,
    },
    /// Credential management
    Credential {
        #[command(subcommand)]
        action: CredentialAction,
    },
    /// Market
    Market {
        #[command(subcommand)]
        action: MarketAction,
    },
    /// Access and control keys
    AccessKey {
        #[command(subcommand)]
        action: KeyAction,
    },
    ControlKey {
        #[command(subcommand)]
        action: KeyAction,
    },
    /// Observability
    Calls {
        #[command(subcommand)]
        action: CallsAction,
    },
    Events,
    Status,
    Doctor,
    /// Aggregate MCP endpoint details
    Endpoint,
    /// Move the MCP servers of local harness configs onto this instance
    Harness {
        #[command(subcommand)]
        action: HarnessAction,
    },
    /// Show a server capability snapshot
    Capability {
        server_id: String,
    },
    /// Config export / import
    Config {
        #[command(subcommand)]
        action: ConfigAction,
    },
    /// Node status
    Node {
        #[command(subcommand)]
        action: NodeAction,
    },
    /// Copy this instance into another ToolHome instance (both planes)
    Migrate {
        /// Target instance URL
        #[arg(long)]
        to: String,
        /// Target Control Key
        #[arg(long = "to-key")]
        to_key: String,
        /// mcp, cli or both
        #[arg(long, default_value = "mcp,cli")]
        planes: String,
        /// Report what would change without writing to the target
        #[arg(long)]
        dry_run: bool,
        /// Move each hosted CLI state volume, including its login
        #[arg(long = "with-state")]
        with_state: bool,
        /// Clear OAuth client registrations bound to this origin
        #[arg(long = "reset-oauth-clients")]
        reset_oauth_clients: bool,
        /// Issue an MCP Access Key on the target and print it
        #[arg(long = "issue-access-key")]
        issue_access_key: Option<String>,
    },
    /// Local MCP stdio gateway
    Mcp {
        #[command(subcommand)]
        action: McpAction,
    },
    /// Call one MCP tool and print its result (exits 0/1/2/3)
    #[command(name = "mcp-call")]
    McpCall {
        tool: String,
        /// Call /mcp/{slug} instead of the aggregate /mcp endpoint
        #[arg(long)]
        server: Option<String>,
        /// Tool arguments as a JSON object
        #[arg(long, default_value = "{}")]
        args: String,
        /// Read the JSON arguments object from stdin instead of --args
        #[arg(long = "args-stdin")]
        args_stdin: bool,
        /// MCP Access Key (default: $TOOLHOME_MCP_ACCESS_KEY)
        #[arg(long = "access-key", env = "TOOLHOME_MCP_ACCESS_KEY")]
        access_key: Option<String>,
        /// Connection timeout in milliseconds
        #[arg(long = "timeout-ms", default_value = "30000")]
        timeout_ms: u64,
        /// Print the full CallToolResult as JSON instead of just its text content
        #[arg(long)]
        json: bool,
    },
    /// Local connection settings (saved login)
    Auth {
        #[command(subcommand)]
        action: AuthAction,
    },
    /// Raw control API escape hatch
    Api {
        method: String,
        path: String,
    },
}

#[derive(Debug, Subcommand)]
enum McpAction {
    /// Spawn a stdio server with its stored credential, then hand over this process
    Launch { slug: String },
    /// Serve every node-placed server for this machine over one stdio connection
    Stdio {
        /// Node label whose servers this machine runs
        #[arg(long)]
        node: Option<String>,
        /// Tool exposure for this entry: full or compact
        #[arg(long = "tool-mode", default_value = "full")]
        tool_mode: String,
    },
}

#[derive(Debug, Subcommand)]
enum ServerAction {
    List,
    Get { id: String },
    Add { file: PathBuf },
    Update { id: String, file: PathBuf },
    Delete { id: String },
    Enable { id: String },
    Disable { id: String },
    Refresh { id: String },
    Restart { id: String },
    Test { id: String },
    Status { id: String },
    Logs { id: String },
}

#[derive(Debug, Subcommand)]
enum CliAction {
    /// Adopt an executable on PATH as a managed CLI
    Adopt {
        slug: String,
    },
    /// Refresh the CLI registry
    Sync,
    List,
    Get {
        id: String,
    },
    Add {
        file: PathBuf,
    },
    Update {
        id: String,
        file: PathBuf,
    },
    Delete {
        id: String,
    },
    Status {
        slug: String,
    },
    Exec {
        slug: String,
        /// argv passed verbatim to the hosted binary (never through a shell)
        argv: Vec<String>,
        /// Feed text to the remote process stdin
        #[arg(long)]
        stdin: Option<String>,
        /// Feed a file (or - for this terminal) to remote stdin
        #[arg(long = "stdin-file")]
        stdin_file: Option<String>,
        /// Kill the remote process after this many milliseconds
        #[arg(long)]
        timeout: Option<i64>,
        /// Cap output for this invocation
        #[arg(long = "max-output-bytes")]
        max_output_bytes: Option<i64>,
    },
    /// Write a hosted CLI container volume archive to stdout (JSON)
    ExportState {
        slug: String,
        /// Declared volume name, e.g. toolhome-gh-cli-state
        #[arg(long)]
        volume: String,
    },
    /// Replace a hosted CLI container volume from a file written by export-state
    ImportState {
        slug: String,
        file: PathBuf,
        #[arg(long)]
        volume: String,
    },
}

#[derive(Debug, Subcommand)]
enum CredentialAction {
    List,
    Get { id: String },
    Add { file: PathBuf },
    Update { id: String, file: PathBuf },
    Delete { id: String },
    Test { id: String },
    Revoke { id: String },
    Authorize { name: String },
}

#[derive(Debug, Subcommand)]
enum MarketAction {
    List,
    Install { id: String },
    Uninstall { id: String },
    Updates,
    Registry { query: String },
    Installations,
}

#[derive(Debug, Subcommand)]
enum KeyAction {
    List,
    Create { name: String },
    Revoke { id: String },
}

#[derive(Debug, Subcommand)]
enum CallsAction {
    List,
    Stats,
}

#[derive(Debug, Subcommand)]
enum ConfigAction {
    Export,
    Import {
        file: PathBuf,
    },
    ImportHarness {
        file: PathBuf,
        #[arg(default_value = "json")]
        format: String,
        #[arg(default_value = "mcpServers")]
        key: String,
        #[arg(long)]
        write_back: bool,
    },
}

#[derive(Debug, Subcommand)]
enum HarnessAction {
    /// List known harness configs and whether they exist on this machine
    List,
    /// Import the servers of harness configs, then print the /mcp snippet
    Import {
        /// Explicit config files (JSON mcpServers or TOML mcp_servers)
        files: Vec<String>,
        /// Known harness to read when no file is named
        #[arg(long = "harness")]
        harness: Vec<String>,
        /// Place stdio entries on this node label instead of the ToolHome host
        #[arg(long)]
        node: Option<String>,
        /// Show what would be imported without writing anything
        #[arg(long)]
        preview: bool,
        /// Update existing servers instead of reporting conflicts
        #[arg(long)]
        upsert: bool,
        /// Replace the migrated entries in each JSON file with one /mcp entry
        #[arg(long = "write-back")]
        write_back: bool,
        /// Issue an MCP Access Key for the harness entry
        #[arg(long = "issue-access-key")]
        issue_access_key: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
enum AuthAction {
    /// Save the connection settings used when no flags are passed
    Login {
        #[arg(long)]
        url: Option<String>,
        #[arg(long)]
        control_key: String,
        /// Node label this machine reports under (kept when omitted)
        #[arg(long)]
        node_id: Option<String>,
    },
    /// Forget the saved connection settings
    Logout,
}

#[derive(Debug, Subcommand)]
enum NodeAction {
    /// Show the local health of the servers placed on this machine
    Status {
        /// Node label (default: nodeId in the local config, else the hostname)
        #[arg(long)]
        node: Option<String>,
        /// Reconnect to each enabled server now and refresh its capabilities
        #[arg(long)]
        check: bool,
    },
    /// Publish this machine's view of its servers to the host
    Report {
        /// Node label (default: nodeId in the local config, else the hostname)
        #[arg(long)]
        node: Option<String>,
        #[arg(long)]
        check: bool,
    },
}

/// `--node`, then the saved login's node label, then this machine's hostname.
fn resolve_node_label(explicit: Option<&String>) -> String {
    if let Some(node) = explicit {
        return node.clone();
    }
    if let Some(node) = local_config().and_then(|config| config.node_id) {
        return node;
    }
    std::env::var("HOSTNAME")
        .ok()
        .or_else(|| {
            std::process::Command::new("hostname")
                .output()
                .ok()
                .and_then(|output| String::from_utf8(output.stdout).ok())
                .map(|text| text.trim().to_string())
        })
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| "local".to_string())
}

impl Cli {
    fn base(&self) -> String {
        let url = self
            .url
            .clone()
            .or_else(|| local_config().and_then(|config| config.url))
            .unwrap_or_else(|| "http://127.0.0.1:3344".to_string());
        url.trim_end_matches('/').to_string()
    }

    fn key(&self) -> Result<String> {
        if let Some(key) = &self.control_key {
            return Ok(key.clone());
        }
        if let Some(key) = local_config().and_then(|config| config.control_key) {
            return Ok(key);
        }
        bail!("TOOLHOME_CONTROL_KEY is required (or pass --control-key, or `auth login`)")
    }

    fn print(&self, value: Value) {
        if self.output == "json" {
            println!(
                "{}",
                serde_json::to_string_pretty(&value).unwrap_or_default()
            );
            return;
        }
        match value {
            Value::Array(items) => {
                for item in items {
                    println!("{}", pretty_line(&item));
                }
            }
            other => println!("{}", pretty_line(&other)),
        }
    }
}

/// The saved login: `TOOLHOME_CONFIG` or `~/.config/toolhome/config.json`,
/// reading the pre-0.4.0 `mcp-home` location when the new one is absent.
struct LocalConfig {
    url: Option<String>,
    control_key: Option<String>,
    node_id: Option<String>,
}

fn config_path() -> Option<PathBuf> {
    if let Ok(path) = std::env::var("TOOLHOME_CONFIG") {
        return Some(PathBuf::from(path));
    }
    let home = std::env::var("HOME").ok()?;
    let current = PathBuf::from(&home).join(".config/toolhome/config.json");
    if current.exists() {
        return Some(current);
    }
    let legacy = PathBuf::from(&home).join(".config/mcp-home/config.json");
    if legacy.exists() {
        return Some(legacy);
    }
    Some(current)
}

fn local_config() -> Option<LocalConfig> {
    let path = config_path()?;
    let text = std::fs::read_to_string(path).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    Some(LocalConfig {
        url: value
            .get("url")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
        control_key: value
            .get("controlKey")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
        node_id: value
            .get("nodeId")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
    })
}

fn save_login(url: &str, control_key: &str, node_id: Option<&str>) -> Result<PathBuf> {
    let path = config_path().ok_or_else(|| anyhow::anyhow!("cannot resolve the config path"))?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut value = serde_json::json!({"url": url, "controlKey": control_key});
    if let Some(node_id) = node_id {
        value["nodeId"] = Value::String(node_id.to_string());
    }
    std::fs::write(
        &path,
        format!(
            "{value}
"
        ),
    )?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(path)
}

fn clear_login() -> Result<PathBuf> {
    let path = config_path().ok_or_else(|| anyhow::anyhow!("cannot resolve the config path"))?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&path, "{}\n")?;
    Ok(path)
}

/// Runs a hosted CLI and prints its frames as they arrive.
///
/// JSON mode prints one line per frame plus the final outcome; human mode writes
/// stdout and stderr payloads verbatim. The exit status is 0 only for `ok`,
/// matching the TypeScript CLI.
async fn exec_stream(cli: &Cli, http: &Client, slug: &str, body: &Value) -> Result<()> {
    use futures::StreamExt;
    let url = format!("{}/cli/{slug}/exec", cli.base());
    let response = http
        .post(&url)
        .bearer_auth(cli.key()?)
        .json(body)
        .send()
        .await?;
    if !response.status().is_success() {
        let status = response.status();
        let value: Value = response.json().await.unwrap_or(Value::Null);
        eprintln!(
            "{}",
            serde_json::to_string_pretty(&value).unwrap_or_default()
        );
        std::process::exit(if status.as_u16() == 403 { 1 } else { 1 });
    }
    let json_mode = cli.output == "json";
    let mut stream = response.bytes_stream();
    let mut buffer = String::new();
    let mut outcome = Value::Null;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        buffer.push_str(&String::from_utf8_lossy(&chunk));
        while let Some(index) = buffer.find('\n') {
            let line: String = buffer.drain(..=index).collect();
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(frame) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };
            if json_mode {
                println!("{}", serde_json::to_string(&frame).unwrap_or_default());
            } else {
                match frame["type"].as_str() {
                    Some("stdout") => print!("{}", frame["data"].as_str().unwrap_or_default()),
                    Some("stderr") => eprint!("{}", frame["data"].as_str().unwrap_or_default()),
                    _ => {}
                }
            }
            if frame["type"] == "exit" {
                outcome = frame;
            }
        }
    }
    let result = outcome["result"].as_str().unwrap_or("error");
    if json_mode {
        let summary = serde_json::json!({
            "code": outcome["code"].clone(),
            "durationMs": outcome["durationMs"].clone(),
            "result": result,
        });
        println!("{}", serde_json::to_string(&summary).unwrap_or_default());
    } else {
        if result == "timeout" {
            eprintln!(
                "\ntimed out after {}ms",
                outcome["durationMs"].as_i64().unwrap_or_default()
            );
        }
        if outcome["truncated"] == true {
            eprintln!("\noutput truncated by the configured limit");
        }
    }
    std::process::exit(if result == "ok" { 0 } else { 1 });
}

/// Reads each target harness config, imports it on the instance, optionally
/// rewrites the file to a single `/mcp` entry, and issues an Access Key.
#[allow(clippy::too_many_arguments)]
async fn run_harness_import(
    cli: &Cli,
    http: &Client,
    files: Vec<String>,
    harness_ids: Vec<String>,
    node: Option<String>,
    preview: bool,
    upsert: bool,
    write_back: bool,
    issue_access_key: Option<String>,
) -> Result<Value> {
    let mut targets: Vec<(std::path::PathBuf, &'static str, &'static str)> = Vec::new();
    for file in &files {
        let path = std::path::PathBuf::from(file);
        let (format, key) = harness::describe_file(&path);
        targets.push((path, format, key));
    }
    for id in &harness_ids {
        let entry = harness::find(id).ok_or_else(|| {
            let known: Vec<&str> = harness::HARNESSES.iter().map(|item| item.id).collect();
            anyhow::anyhow!("Unknown harness \"{id}\"; known: {}", known.join(", "))
        })?;
        let path = harness::locate(entry)
            .ok_or_else(|| anyhow::anyhow!("{} has no config on this machine", entry.name))?;
        targets.push((path, entry.format, entry.key));
    }
    if targets.is_empty() {
        return Err(anyhow::anyhow!("name a config file or pass --harness <id>"));
    }
    let mut report = Vec::new();
    for (path, format, key) in targets {
        let text = std::fs::read_to_string(&path)
            .map_err(|error| anyhow::anyhow!("cannot read {}: {error}", path.display()))?;
        let imported = request(
            cli,
            http,
            Method::POST,
            "/api/v1/config/import-harness",
            Some(serde_json::json!({
                "text": text,
                "format": format,
                "key": key,
                "dryRun": preview,
                "nodeId": node,
                "upsert": upsert,
            })),
        )
        .await?;
        if write_back && !preview {
            if format == "toml" {
                return Err(anyhow::anyhow!(
                    "--write-back is only supported for JSON harness files ({})",
                    path.display()
                ));
            }
            let rewritten = harness::rewrite_json(&text, key, &format!("{}mcp", cli.base()))?;
            std::fs::write(&path, rewritten)?;
        }
        report.push(serde_json::json!({
            "path": path.display().to_string(),
            "format": format,
            "result": imported,
        }));
    }
    let mut value = serde_json::json!({"preview": preview, "files": report});
    if let Some(name) = issue_access_key {
        if !preview {
            let issued = request(
                cli,
                http,
                Method::POST,
                "/api/v1/access-keys",
                Some(serde_json::json!({"name": name})),
            )
            .await?;
            value["accessKey"] = issued;
        }
    }
    Ok(value)
}

/// `toolhome mcp launch <slug>`: spawn the stdio server with its configured
/// environment plus the credential values the host materialized, then hand this
/// process's stdio over to it.
async fn launch_stdio_server(cli: &Cli, http: &Client, slug: &str) -> Result<Value> {
    let servers = request(cli, http, Method::GET, "/api/v1/servers", None).await?;
    let server = servers
        .as_array()
        .and_then(|items| items.iter().find(|item| item["slug"] == *slug))
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("Unknown server: {slug}"))?;
    let id = server["id"].as_str().unwrap_or_default();
    let runtime = request(
        cli,
        http,
        Method::GET,
        &format!("/api/v1/servers/{id}/runtime"),
        None,
    )
    .await?;
    let transport = &runtime["transport"];
    if transport["type"].as_str() != Some("stdio") {
        return Err(anyhow::anyhow!(
            "Server {slug} is not a stdio server and cannot be launched here"
        ));
    }
    let command = transport["command"].as_str().unwrap_or_default();
    // ToolHome's own secrets must not reach a spawned third-party server.
    let mut env: std::collections::BTreeMap<String, String> = std::env::vars()
        .filter(|(key, _)| !key.starts_with("TOOLHOME_"))
        .collect();
    if let Some(configured) = transport["env"].as_object() {
        for (key, value) in configured {
            if let Some(text) = value.as_str() {
                env.insert(key.clone(), text.to_string());
            }
        }
    }
    if let Some(materialized) = runtime["credentialEnv"].as_object() {
        for (key, value) in materialized {
            if let Some(text) = value.as_str() {
                env.insert(key.clone(), text.to_string());
            }
        }
    }
    let mut process = std::process::Command::new(command);
    for arg in transport["args"].as_array().cloned().unwrap_or_default() {
        if let Some(arg) = arg.as_str() {
            process.arg(arg);
        }
    }
    if let Some(cwd) = transport["cwd"].as_str() {
        process.current_dir(cwd);
    }
    process.envs(&env);
    process.stdin(std::process::Stdio::inherit());
    process.stdout(std::process::Stdio::inherit());
    process.stderr(std::process::Stdio::inherit());
    let mut child = process.spawn()?;
    let status = child.wait()?;
    std::process::exit(status.code().unwrap_or(1));
}

fn pretty_line(value: &Value) -> String {
    let id = value.get("id").and_then(Value::as_str).unwrap_or("");
    let name = value
        .get("name")
        .or_else(|| value.get("slug"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let status = value
        .get("status")
        .or_else(|| value.get("state"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if id.is_empty() && name.is_empty() {
        serde_json::to_string(value).unwrap_or_default()
    } else {
        format!("{id}\t{name}\t{status}")
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let http = Client::new();
    let value = dispatch(&cli, &http).await?;
    cli.print(value);
    Ok(())
}

async fn request(
    cli: &Cli,
    http: &Client,
    method: Method,
    path: &str,
    body: Option<Value>,
) -> Result<Value> {
    let mut request = http
        .request(method, format!("{}{path}", cli.base()))
        .header("authorization", format!("Bearer {}", cli.key()?));
    if let Some(body) = body {
        request = request.json(&body);
    }
    let response = request.send().await.context("cannot reach ToolHome")?;
    let status = response.status();
    let text = response.text().await?;
    if !status.is_success() {
        bail!("HTTP {status}: {text}");
    }
    if text.trim().is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_str(&text).context("invalid JSON response")
}

fn read_json(path: &PathBuf) -> Result<Value> {
    let text = std::fs::read_to_string(path).with_context(|| format!("cannot read {:?}", path))?;
    serde_json::from_str(&text).context("invalid JSON file")
}

/// Resolves a CLI slug to its record id via the registry.
async fn resolve_cli_id(cli: &Cli, http: &Client, slug: &str) -> Result<String> {
    let list = request(cli, http, Method::GET, "/api/v1/clis", None).await?;
    list.as_array()
        .and_then(|items| {
            items
                .iter()
                .find(|item| item["slug"] == *slug || item["id"] == *slug)
        })
        .and_then(|item| item["id"].as_str())
        .map(str::to_string)
        .ok_or_else(|| anyhow::anyhow!("Unknown CLI: {slug}"))
}

/// Minimal percent-encoding for query values.
fn enc(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                encoded.push(byte as char)
            }
            _ => encoded.push_str(&format!("%{byte:02X}")),
        }
    }
    encoded
}

async fn dispatch(cli: &Cli, http: &Client) -> Result<Value> {
    use Commands as C;
    match &cli.command {
        C::Auth { action } => match action {
            AuthAction::Login {
                url,
                control_key,
                node_id,
            } => {
                let url = url
                    .clone()
                    .or_else(|| local_config().and_then(|config| config.url))
                    .or_else(|| std::env::var("TOOLHOME_URL").ok())
                    .ok_or_else(|| anyhow::anyhow!("--url is required the first time"))?;
                // Logging in replaces the connection settings only; the node
                // label decides the local mirror's key, so it survives.
                let node_id = node_id
                    .clone()
                    .or_else(|| local_config().and_then(|config| config.node_id));
                let path = save_login(&url, control_key, node_id.as_deref())?;
                Ok(serde_json::json!({"saved": path.display().to_string()}))
            }
            AuthAction::Logout => {
                let path = clear_login()?;
                Ok(serde_json::json!({"cleared": path.display().to_string()}))
            }
        },
        C::Mcp { action } => match action {
            McpAction::Stdio { node, tool_mode } => {
                if tool_mode != "full" && tool_mode != "compact" {
                    return Err(anyhow::anyhow!("--tool-mode must be full or compact"));
                }
                let label = resolve_node_label(node.as_ref());
                // The mirror holds this machine's copy; fall back to the main
                // database when the CLI runs next to the host's own data.
                let mirror = toolhome_node::mirror_path();
                let (store, node_filter) = if mirror.exists() {
                    let store = toolhome_store::SqliteStore::open(
                        &mirror,
                        toolhome_crypto::SecretBox::new(&toolhome_node::mirror_key(&label)),
                    )
                    .await?;
                    (store, Some(label.clone()))
                } else {
                    let config = toolhome_core::config::RuntimeConfig::from_env()?;
                    let store = toolhome_store::SqliteStore::open(
                        &config.database_path,
                        toolhome_crypto::SecretBox::new(&config.master_key),
                    )
                    .await?;
                    (store, Some(label.clone()))
                };
                let gateway = toolhome_node::LocalGateway::from_store_for_node(
                    &store,
                    node_filter.as_deref(),
                )
                .await?;
                // Credential values are materialized by the host, never stored
                // in the mirror; a child needs them at spawn time.
                let mut credential_env = std::collections::BTreeMap::new();
                for (server, _) in gateway.entries.iter() {
                    let runtime = request(
                        cli,
                        http,
                        Method::GET,
                        &format!("/api/v1/servers/{}/runtime", server.id),
                        None,
                    )
                    .await
                    .ok();
                    if let Some(variables) = runtime
                        .as_ref()
                        .and_then(|runtime| runtime["credentialEnv"].as_object())
                    {
                        let mapped = variables
                            .iter()
                            .filter_map(|(key, value)| {
                                value.as_str().map(|text| (key.clone(), text.to_string()))
                            })
                            .collect();
                        credential_env.insert(server.slug.clone(), mapped);
                    }
                }
                let gateway = toolhome_node::LocalGateway {
                    credential_env: std::sync::Arc::new(credential_env),
                    ..gateway
                };
                let service =
                    rmcp::service::serve_server(gateway, rmcp::transport::stdio()).await?;
                let _ = service.waiting().await;
                Ok(serde_json::Value::Null)
            }
            McpAction::Launch { slug } => launch_stdio_server(cli, http, slug).await,
        },
        C::McpCall {
            tool,
            server,
            args,
            args_stdin,
            access_key,
            timeout_ms,
            json,
        } => {
            let url = cli.base();
            let Some(key) = access_key.clone() else {
                eprintln!(
                    "--access-key is required (or set TOOLHOME_MCP_ACCESS_KEY); this is an MCP Access Key, not a Control Key"
                );
                std::process::exit(mcp_call::USAGE_ERROR);
            };
            let raw = if *args_stdin {
                use std::io::Read;
                let mut buffer = String::new();
                std::io::stdin().read_to_string(&mut buffer)?;
                buffer
            } else {
                args.clone()
            };
            let parsed: serde_json::Value = match serde_json::from_str::<Value>(&raw) {
                Ok(value) if value.is_object() => value,
                Ok(_) => {
                    eprintln!(
                        "could not parse tool arguments as a JSON object: arguments JSON must be an object"
                    );
                    std::process::exit(mcp_call::USAGE_ERROR);
                }
                Err(error) => {
                    eprintln!("could not parse tool arguments as a JSON object: {error}");
                    std::process::exit(mcp_call::USAGE_ERROR);
                }
            };
            let outcome =
                mcp_call::run(&url, server.as_deref(), &key, tool, parsed, *timeout_ms).await;
            if let Some(error) = &outcome.error {
                eprintln!("{error}");
            }
            if let Some(result) = &outcome.result {
                if *json {
                    println!("{}", serde_json::to_string_pretty(result)?);
                } else {
                    println!("{}", mcp_call::render_text(result));
                }
            }
            std::process::exit(outcome.exit_code);
        }
        C::Api { method, path } => {
            let method: Method = method.parse()?;
            request(cli, http, method, path, None).await
        }
        C::Status => request(cli, http, Method::GET, "/api/v1/overview", None).await,
        C::Doctor => request(cli, http, Method::GET, "/api/v1/diagnostics", None).await,
        C::Capability { server_id } => {
            request(
                cli,
                http,
                Method::GET,
                &format!("/api/v1/servers/{server_id}/capabilities"),
                None,
            )
            .await
        }
        C::Harness { action } => match action {
            HarnessAction::List => Ok(harness::list_entries()),
            HarnessAction::Import {
                files,
                harness: ids,
                node,
                preview,
                upsert,
                write_back,
                issue_access_key,
            } => {
                run_harness_import(
                    cli,
                    http,
                    files.clone(),
                    ids.clone(),
                    node.clone(),
                    *preview,
                    *upsert,
                    *write_back,
                    issue_access_key.clone(),
                )
                .await
            }
        },
        C::Endpoint => request(cli, http, Method::GET, "/api/v1/endpoints/aggregate", None).await,
        C::Migrate {
            to,
            to_key,
            planes,
            dry_run,
            with_state,
            reset_oauth_clients,
            issue_access_key,
        } => {
            let planes: Vec<&str> = planes.split(',').map(str::trim).collect();
            let source = migrate::Api::new(&cli.base(), &cli.key()?, http);
            let target = migrate::Api::new(to, to_key, http);
            let options = migrate::Options {
                planes_mcp: planes.iter().any(|plane| *plane == "mcp"),
                planes_cli: planes.iter().any(|plane| *plane == "cli"),
                dry_run: *dry_run,
                with_state: *with_state,
                reset_oauth_clients: *reset_oauth_clients,
                access_key_name: issue_access_key.clone(),
                target_url: to.clone(),
                log: Box::new(|line| eprintln!("{line}")),
            };
            migrate::migrate(&source, &target, &options).await
        }
        C::Events => request(cli, http, Method::GET, "/api/v1/events", None).await,
        C::Server { action } => {
            use ServerAction as A;
            match action {
                A::List => request(cli, http, Method::GET, "/api/v1/servers", None).await,
                A::Get { id } => {
                    request(
                        cli,
                        http,
                        Method::GET,
                        &format!("/api/v1/servers/{id}"),
                        None,
                    )
                    .await
                }
                A::Add { file } => {
                    request(
                        cli,
                        http,
                        Method::POST,
                        "/api/v1/servers",
                        Some(read_json(file)?),
                    )
                    .await
                }
                A::Update { id, file } => {
                    request(
                        cli,
                        http,
                        Method::PATCH,
                        &format!("/api/v1/servers/{id}"),
                        Some(read_json(file)?),
                    )
                    .await
                }
                A::Delete { id } => {
                    request(
                        cli,
                        http,
                        Method::DELETE,
                        &format!("/api/v1/servers/{id}"),
                        None,
                    )
                    .await
                }
                A::Enable { id } => {
                    request(
                        cli,
                        http,
                        Method::POST,
                        &format!("/api/v1/servers/{id}/enable"),
                        None,
                    )
                    .await
                }
                A::Disable { id } => {
                    request(
                        cli,
                        http,
                        Method::POST,
                        &format!("/api/v1/servers/{id}/disable"),
                        None,
                    )
                    .await
                }
                A::Refresh { id } => {
                    request(
                        cli,
                        http,
                        Method::POST,
                        &format!("/api/v1/servers/{id}/refresh"),
                        None,
                    )
                    .await
                }
                A::Restart { id } => {
                    request(
                        cli,
                        http,
                        Method::POST,
                        &format!("/api/v1/servers/{id}/restart"),
                        None,
                    )
                    .await
                }
                A::Test { id } => {
                    request(
                        cli,
                        http,
                        Method::POST,
                        &format!("/api/v1/servers/{id}/test"),
                        None,
                    )
                    .await
                }
                A::Status { id } => {
                    request(
                        cli,
                        http,
                        Method::GET,
                        &format!("/api/v1/servers/{id}/status"),
                        None,
                    )
                    .await
                }
                A::Logs { id } => {
                    request(
                        cli,
                        http,
                        Method::GET,
                        &format!("/api/v1/servers/{id}/logs"),
                        None,
                    )
                    .await
                }
            }
        }
        C::Cli { action } => {
            use CliAction as A;
            match action {
                A::Adopt { slug } => {
                    request(
                        cli,
                        http,
                        Method::POST,
                        "/api/v1/clis",
                        Some(serde_json::json!({
                            "slug": slug,
                            "name": slug,
                            "command": slug,
                            "executionMode": "host",
                            "allowList": {"allow": [], "deny": []},
                            "interactive": false,
                            "timeoutMs": 120000,
                            "maxOutputBytes": 65536
                        })),
                    )
                    .await
                }
                A::Sync => request(cli, http, Method::GET, "/api/v1/clis", None).await,
                A::List => request(cli, http, Method::GET, "/api/v1/clis", None).await,
                A::Get { id } => {
                    request(cli, http, Method::GET, &format!("/api/v1/clis/{id}"), None).await
                }
                A::Add { file } => {
                    request(
                        cli,
                        http,
                        Method::POST,
                        "/api/v1/clis",
                        Some(read_json(file)?),
                    )
                    .await
                }
                A::Update { id, file } => {
                    request(
                        cli,
                        http,
                        Method::PATCH,
                        &format!("/api/v1/clis/{id}"),
                        Some(read_json(file)?),
                    )
                    .await
                }
                A::Delete { id } => {
                    request(
                        cli,
                        http,
                        Method::DELETE,
                        &format!("/api/v1/clis/{id}"),
                        None,
                    )
                    .await
                }
                A::Status { slug } => {
                    // The probe result, not the record: same shape as the
                    // TypeScript CLI's `cli status`.
                    request(cli, http, Method::GET, &format!("/cli/{slug}/status"), None).await
                }
                A::Exec {
                    slug,
                    argv,
                    stdin,
                    stdin_file,
                    timeout,
                    max_output_bytes,
                } => {
                    if argv.is_empty() {
                        return Err(anyhow::anyhow!("At least one argv token is required"));
                    }
                    if stdin.is_some() && stdin_file.is_some() {
                        return Err(anyhow::anyhow!(
                            "--stdin and --stdin-file are mutually exclusive"
                        ));
                    }
                    let stdin = match (stdin, stdin_file.as_deref()) {
                        (Some(text), _) => Some(text.clone()),
                        (None, Some("-")) => {
                            use std::io::Read;
                            let mut buffer = String::new();
                            std::io::stdin().read_to_string(&mut buffer)?;
                            Some(buffer)
                        }
                        (None, Some(path)) => Some(
                            std::fs::read_to_string(path)
                                .map_err(|error| anyhow::anyhow!("cannot read {path}: {error}"))?,
                        ),
                        (None, None) => None,
                    };
                    let mut body = serde_json::json!({"argv": argv});
                    if let Some(stdin) = stdin {
                        body["stdin"] = serde_json::Value::String(stdin);
                    }
                    if let Some(timeout) = timeout {
                        body["timeoutMs"] = serde_json::json!(timeout);
                    }
                    if let Some(bytes) = max_output_bytes {
                        body["maxOutputBytes"] = serde_json::json!(bytes);
                    }
                    exec_stream(cli, http, slug, &body).await?;
                    // exec_stream exits the process with the run's status.
                    Ok(serde_json::Value::Null)
                }
                A::ExportState { slug, volume } => {
                    let id = resolve_cli_id(cli, http, slug).await?;
                    request(
                        cli,
                        http,
                        Method::GET,
                        &format!("/api/v1/clis/{id}/state?volume={}", enc(&volume)),
                        None,
                    )
                    .await
                }
                A::ImportState { slug, file, volume } => {
                    let id = resolve_cli_id(cli, http, slug).await?;
                    let body = read_json(file)?;
                    let archive = body
                        .get("archive")
                        .and_then(Value::as_str)
                        .ok_or_else(|| {
                            anyhow::anyhow!(
                                "The file must be the output of `toolhome cli export-state`"
                            )
                        })?
                        .to_string();
                    request(
                        cli,
                        http,
                        Method::POST,
                        &format!("/api/v1/clis/{id}/state?volume={}", enc(&volume)),
                        Some(serde_json::json!({ "archive": archive })),
                    )
                    .await
                }
            }
        }
        C::Credential { action } => {
            use CredentialAction as A;
            match action {
                A::List => request(cli, http, Method::GET, "/api/v1/credentials", None).await,
                A::Get { id } => {
                    request(
                        cli,
                        http,
                        Method::GET,
                        &format!("/api/v1/credentials/{id}"),
                        None,
                    )
                    .await
                }
                A::Add { file } => {
                    request(
                        cli,
                        http,
                        Method::POST,
                        "/api/v1/credentials",
                        Some(read_json(file)?),
                    )
                    .await
                }
                A::Update { id, file } => {
                    request(
                        cli,
                        http,
                        Method::PATCH,
                        &format!("/api/v1/credentials/{id}"),
                        Some(read_json(file)?),
                    )
                    .await
                }
                A::Delete { id } => {
                    request(
                        cli,
                        http,
                        Method::DELETE,
                        &format!("/api/v1/credentials/{id}"),
                        None,
                    )
                    .await
                }
                A::Test { id } => {
                    request(
                        cli,
                        http,
                        Method::POST,
                        &format!("/api/v1/credentials/{id}/test"),
                        None,
                    )
                    .await
                }
                A::Revoke { id } => {
                    request(
                        cli,
                        http,
                        Method::POST,
                        &format!("/api/v1/credentials/{id}/revoke"),
                        None,
                    )
                    .await
                }
                A::Authorize { name } => {
                    let list = request(cli, http, Method::GET, "/api/v1/credentials", None).await?;
                    let id = list
                        .as_array()
                        .and_then(|items| items.iter().find(|item| item["name"] == *name))
                        .and_then(|item| item["id"].as_str())
                        .ok_or_else(|| anyhow::anyhow!("Unknown credential: {name}"))?
                        .to_string();
                    request(
                        cli,
                        http,
                        Method::POST,
                        &format!("/api/v1/credentials/{id}/authorize"),
                        None,
                    )
                    .await
                }
            }
        }
        C::Market { action } => {
            use MarketAction as A;
            match action {
                A::List => request(cli, http, Method::GET, "/api/v1/market", None).await,
                A::Installations => {
                    request(cli, http, Method::GET, "/api/v1/market/installations", None).await
                }
                A::Updates => request(cli, http, Method::GET, "/api/v1/market/updates", None).await,
                A::Registry { query } => {
                    request(
                        cli,
                        http,
                        Method::GET,
                        &format!("/api/v1/market/registry?query={query}"),
                        None,
                    )
                    .await
                }
                A::Install { id } => {
                    request(
                        cli,
                        http,
                        Method::POST,
                        &format!("/api/v1/market/{id}/install"),
                        Some(serde_json::json!({"values": {}})),
                    )
                    .await
                }
                A::Uninstall { id } => {
                    request(
                        cli,
                        http,
                        Method::POST,
                        &format!("/api/v1/market/{id}/uninstall"),
                        None,
                    )
                    .await
                }
            }
        }
        C::AccessKey { action } => key_command(cli, http, "access-keys", action).await,
        C::ControlKey { action } => key_command(cli, http, "control-keys", action).await,
        C::Calls { action } => match action {
            CallsAction::List => request(cli, http, Method::GET, "/api/v1/calls", None).await,
            CallsAction::Stats => {
                request(cli, http, Method::GET, "/api/v1/calls/stats", None).await
            }
        },
        C::Config { action } => match action {
            ConfigAction::Export => {
                request(cli, http, Method::GET, "/api/v1/config/export", None).await
            }
            ConfigAction::Import { file } => {
                request(
                    cli,
                    http,
                    Method::POST,
                    "/api/v1/config/import",
                    Some(read_json(file)?),
                )
                .await
            }
            ConfigAction::ImportHarness {
                file,
                format,
                key,
                write_back,
            } => {
                let text = std::fs::read_to_string(file)?;
                let report = request(
                    cli,
                    http,
                    Method::POST,
                    "/api/v1/config/import-harness",
                    Some(serde_json::json!({"text": text, "format": format, "key": key})),
                )
                .await?;
                if *write_back {
                    let mut root: serde_json::Value = serde_json::from_str(&text)?;
                    if let Some(object) = root.get_mut(key).and_then(Value::as_object_mut) {
                        object.clear();
                        object.insert(
                            "toolhome".to_string(),
                            serde_json::json!({"url": format!("{}mcp", cli.base())}),
                        );
                    }
                    std::fs::write(file, serde_json::to_string_pretty(&root)?)?;
                }
                Ok(report)
            }
        },
        C::Node { action } => match action {
            NodeAction::Status { node, .. } => {
                let node = resolve_node_label(node.as_ref());
                toolhome_node::read_node_status(&node).await
            }
            NodeAction::Report { node, .. } => {
                let node = resolve_node_label(node.as_ref());
                let status = toolhome_node::read_node_status(&node).await?;
                let body = toolhome_node::node_report_body(&status);
                request(
                    cli,
                    http,
                    Method::POST,
                    &format!("/api/v1/nodes/{node}/report"),
                    Some(body),
                )
                .await
            }
        },
    }
}

async fn key_command(cli: &Cli, http: &Client, path: &str, action: &KeyAction) -> Result<Value> {
    match action {
        KeyAction::List => request(cli, http, Method::GET, &format!("/api/v1/{path}"), None).await,
        KeyAction::Create { name } => {
            request(
                cli,
                http,
                Method::POST,
                &format!("/api/v1/{path}"),
                Some(serde_json::json!({"name": name})),
            )
            .await
        }
        KeyAction::Revoke { id } => {
            request(
                cli,
                http,
                Method::DELETE,
                &format!("/api/v1/{path}/{id}"),
                None,
            )
            .await
        }
    }
}
