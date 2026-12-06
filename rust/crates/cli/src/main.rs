//! ToolHome command-line client. Every command goes through the control API,
//! so the CLI cannot drift from what the server actually exposes.

mod harness;
mod mcp_call;
mod migrate;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use reqwest::{Client, Method};
use serde_json::Value;
use std::path::PathBuf;

#[derive(Debug, Parser)]
#[command(name = "toolhome", version, about = "Manage a ToolHome instance")]
struct Cli {
    /// Instance URL, defaults to TOOLHOME_URL, the saved login, or http://127.0.0.1:3344
    #[arg(long, env = "TOOLHOME_URL", global = true)]
    url: Option<String>,
    /// Control key, defaults to TOOLHOME_CONTROL_KEY
    ///
    /// `--control-key` is kept as an alias so existing scripts work unchanged.
    #[arg(
        long = "key",
        env = "TOOLHOME_CONTROL_KEY",
        global = true,
        visible_alias = "control-key"
    )]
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
    Events {
        /// Maximum records
        #[arg(long, default_value = "100")]
        limit: String,
    },
    Status,
    Doctor,
    /// Print standard MCP endpoints
    Endpoint {
        #[command(subcommand)]
        action: EndpointAction,
    },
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
        /// JSON body file or - for stdin
        #[arg(long)]
        body: Option<String>,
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
    Capabilities { id: String },
    Endpoint { id: String },
}

#[derive(Debug, Subcommand)]
enum CliAction {
    /// Move a locally authenticated CLI login into this ToolHome instance
    Adopt {
        slug: Option<String>,
        /// Target instance URL (default: the configured instance)
        #[arg(long)]
        to: Option<String>,
        /// Target Control Key
        #[arg(long = "to-key")]
        to_key: Option<String>,
        /// Report what would be handed over without doing it
        #[arg(long = "dry-run")]
        dry_run: bool,
        /// Hand the credential over even when the instance already has a login
        #[arg(long)]
        force: bool,
    },
    /// Adopt every locally authenticated CLI this instance has installed
    Sync {
        /// Target instance URL (default: the configured instance)
        #[arg(long)]
        to: Option<String>,
        /// Target Control Key
        #[arg(long = "to-key")]
        to_key: Option<String>,
        /// Report what would be handed over without doing it
        #[arg(long = "dry-run")]
        dry_run: bool,
        /// Hand credentials over even when the instance already has a login
        #[arg(long)]
        force: bool,
    },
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
    /// Enable a hosted CLI
    Enable {
        id: String,
    },
    /// Disable a hosted CLI
    Disable {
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
        /// Instance URL (default: the configured instance)
        #[arg(long)]
        to: Option<String>,
        /// Control Key for --to
        #[arg(long = "to-key")]
        to_key: Option<String>,
    },
    /// Replace a hosted CLI container volume from a file written by export-state
    ImportState {
        slug: String,
        file: PathBuf,
        /// Declared volume name, e.g. toolhome-gh-cli-state
        #[arg(long)]
        volume: String,
        /// Instance URL (default: the configured instance)
        #[arg(long)]
        to: Option<String>,
        /// Control Key for --to
        #[arg(long = "to-key")]
        to_key: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
enum CredentialAction {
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
    Test {
        id: String,
    },
    Revoke {
        id: String,
    },
    /// Authorize an OAuth credential by name, open the browser, and wait
    Authorize {
        name: String,
        /// Associated remote MCP server (slug or name)
        #[arg(long)]
        server: Option<String>,
        /// Force a new authorization grant
        #[arg(long)]
        force: bool,
        /// Do not open the browser automatically
        #[arg(long = "no-open")]
        no_open: bool,
        /// Print the authorization URL and exit without waiting
        #[arg(long = "no-wait")]
        no_wait: bool,
        /// How long to wait for authorization, in seconds
        #[arg(long, default_value = "600")]
        timeout: u64,
    },
}

#[derive(Debug, Subcommand)]
enum MarketAction {
    List,
    /// Install a catalog entry (fill required values with --set KEY=value)
    Install {
        id: String,
        /// Set a value as KEY=value (repeatable)
        #[arg(long = "set", value_name = "KEY=VALUE")]
        set: Vec<String>,
    },
    Uninstall {
        id: String,
    },
    Updates,
    /// Search the official MCP Registry
    Registry {
        query: Option<String>,
        /// Maximum records to return (1-100)
        #[arg(long, default_value = "20")]
        limit: i64,
        /// Fetch one registry record by its exact name
        #[arg(long)]
        name: Option<String>,
    },
    Installations,
    /// Update an installed entry to the catalog pin
    Update {
        id: String,
    },
}

#[derive(Debug, Subcommand)]
enum KeyAction {
    List,
    Create { name: String },
    Revoke { id: String },
}

#[derive(Debug, Subcommand)]
enum CallsAction {
    /// List recent tool calls
    List {
        /// Maximum records
        #[arg(long, default_value = "50")]
        limit: String,
        /// Filter by server id
        #[arg(long)]
        server: Option<String>,
        /// Filter by upstream tool name
        #[arg(long)]
        tool: Option<String>,
        /// Filter by endpoint (aggregate|individual)
        #[arg(long)]
        endpoint: Option<String>,
        /// Filter by status
        #[arg(long)]
        status: Option<String>,
    },
    /// Show aggregate tool call statistics
    Stats {
        /// Filter by server id
        #[arg(long)]
        server: Option<String>,
        /// Filter by upstream tool name
        #[arg(long)]
        tool: Option<String>,
        /// Start time (ISO-8601)
        #[arg(long = "from")]
        from: Option<String>,
        /// End time (ISO-8601)
        #[arg(long)]
        to: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
enum EndpointAction {
    Aggregate,
    Server { id: String },
}

#[derive(Debug, Subcommand)]
enum ConfigAction {
    Export {
        file: Option<PathBuf>,
        /// Include plaintext credential secrets for a restorable backup
        #[arg(long = "include-secrets")]
        include_secrets: bool,
    },
    /// Apply a configuration export; --mode merge keeps records the target already has
    Import {
        file: PathBuf,
        /// create or merge
        #[arg(long, default_value = "create")]
        mode: String,
        /// Update records the target already has (merge mode)
        #[arg(long)]
        upsert: bool,
        /// Report what would change without writing anything
        #[arg(long = "dry-run")]
        dry_run: bool,
    },
    /// Import a harness config (JSON mcpServers or TOML mcp_servers)
    ImportHarness {
        file: PathBuf,
        /// Show what would be imported without writing anything
        #[arg(long)]
        preview: bool,
        /// Update existing servers (transport/env) instead of reporting conflicts
        #[arg(long)]
        upsert: bool,
        /// Place stdio entries on this node label instead of the ToolHome host
        #[arg(long)]
        node: Option<String>,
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
        /// Import another ToolHome instance endpoint instead of leaving it out
        #[arg(long = "include-gateways")]
        include_gateways: bool,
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
        bail!("TOOLHOME_CONTROL_KEY is required (or pass --key/--control-key, or `auth login`)")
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
    include_gateways: bool,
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
                "includeGateways": include_gateways,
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
    request_at(http, &cli.base(), &cli.key()?, method, path, body).await
}

async fn request_at(
    http: &Client,
    base: &str,
    key: &str,
    method: Method,
    path: &str,
    body: Option<Value>,
) -> Result<Value> {
    let mut request = http
        .request(method, format!("{base}{path}"))
        .header("authorization", format!("Bearer {key}"));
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

/// Keep the local node mirror in step with the control plane: add any node
/// server that exists on the host but not yet in the mirror, discovering its
/// capabilities here (the host cannot launch this machine's servers). Existing
/// mirror entries are left untouched, so a routine start stays cheap.
async fn sync_node_mirror(cli: &Cli, http: &Client, label: &str) -> Result<()> {
    use toolhome_core::models::ServerKind;
    let servers: Vec<toolhome_core::models::ServerRecord> =
        serde_json::from_value(request(cli, http, Method::GET, "/api/v1/servers", None).await?)
            .context("invalid /api/v1/servers response")?;
    let mirror = toolhome_node::mirror_path();
    let store = toolhome_store::SqliteStore::open(
        &mirror,
        toolhome_crypto::SecretBox::new(&toolhome_node::mirror_key(label)),
    )
    .await?;
    for server in servers.into_iter().filter(|server| {
        server.kind == ServerKind::Node && server.node_id.as_deref() == Some(label)
    }) {
        if !server.enabled {
            // Disabled on the host: drop any stale local copy so the mirror and
            // status line stop advertising a server the user turned off.
            if let Some(existing) = store.get_server_by_slug(&server.slug).await? {
                if let Err(error) = store.delete_server(&existing.id).await {
                    eprintln!("mirror prune skipped {}: {error}", server.slug);
                }
            }
            continue;
        }
        if store.get_server_by_slug(&server.slug).await?.is_some() {
            continue;
        }
        if let Some(snapshot) = toolhome_node::discover_snapshot(&server).await {
            if let Err(error) = store.replace_mirror_node(&server, &snapshot).await {
                eprintln!("mirror sync skipped {}: {error}", server.slug);
            }
        }
    }
    store.close().await;
    Ok(())
}

fn read_json(path: &PathBuf) -> Result<Value> {
    let text = std::fs::read_to_string(path).with_context(|| format!("cannot read {:?}", path))?;
    serde_json::from_str(&text).context("invalid JSON file")
}

/// Reads a JSON body from a path, or from stdin when the path is `-`.
fn read_json_arg(path: &str) -> Result<Value> {
    let text = if path == "-" {
        use std::io::Read;
        let mut buffer = String::new();
        std::io::stdin().read_to_string(&mut buffer)?;
        buffer
    } else {
        std::fs::read_to_string(path).with_context(|| format!("cannot read {path}"))?
    };
    serde_json::from_str(&text).context("invalid JSON body")
}

/// `--to`/`--to-key`: an explicitly named instance, else the configured one.
fn target_base_key(
    cli: &Cli,
    to: Option<&String>,
    to_key: Option<&String>,
) -> Result<(String, String)> {
    match to {
        None => Ok((cli.base(), cli.key()?)),
        Some(to) => {
            let key = to_key
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("--to-key is required with --to"))?;
            Ok((to.trim_end_matches('/').to_string(), key))
        }
    }
}

/// Resolves a CLI slug to its record id via the registry.
async fn resolve_cli_id_at(http: &Client, base: &str, key: &str, slug: &str) -> Result<String> {
    let list = request_at(http, base, key, Method::GET, "/api/v1/clis", None).await?;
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

/// Overwrites a file with the owner-only mode used for secrets.
fn write_private(path: &PathBuf, text: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    std::fs::write(path, text).with_context(|| format!("cannot write {:?}", path))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

/// Rewrites one progress line in place, matching the TypeScript CLI.
fn progress(message: &str) {
    use std::io::Write;
    eprint!("\r{message}   ");
    let _ = std::io::stderr().flush();
}

/// Repeated `--set KEY=value` pairs, last value winning.
fn parse_assignments(values: &[String]) -> Result<std::collections::BTreeMap<String, String>> {
    let mut result = std::collections::BTreeMap::new();
    for value in values {
        let (key, item) = value
            .split_once('=')
            .filter(|(key, _)| !key.is_empty())
            .ok_or_else(|| anyhow::anyhow!("Expected KEY=value, got \"{value}\""))?;
        result.insert(key.to_string(), item.to_string());
    }
    Ok(result)
}

/// `calls list` query, in the TypeScript CLI's order.
fn calls_list_query(
    limit: &str,
    server: Option<&str>,
    tool: Option<&str>,
    endpoint: Option<&str>,
    status: Option<&str>,
) -> String {
    let mut query = format!("limit={}", enc(limit));
    if let Some(server) = server.filter(|value| !value.is_empty()) {
        query.push_str(&format!("&server_id={}", enc(server)));
    }
    if let Some(tool) = tool.filter(|value| !value.is_empty()) {
        query.push_str(&format!("&tool={}", enc(tool)));
    }
    if let Some(endpoint) = endpoint.filter(|value| !value.is_empty()) {
        query.push_str(&format!("&endpoint_type={}", enc(endpoint)));
    }
    if let Some(status) = status.filter(|value| !value.is_empty()) {
        query.push_str(&format!("&status={}", enc(status)));
    }
    query
}

/// `calls stats` query, in the TypeScript CLI's order.
fn calls_stats_query(
    server: Option<&str>,
    tool: Option<&str>,
    from: Option<&str>,
    to: Option<&str>,
) -> String {
    let mut parts = Vec::new();
    if let Some(server) = server.filter(|value| !value.is_empty()) {
        parts.push(format!("server_id={}", enc(server)));
    }
    if let Some(tool) = tool.filter(|value| !value.is_empty()) {
        parts.push(format!("tool={}", enc(tool)));
    }
    if let Some(from) = from.filter(|value| !value.is_empty()) {
        parts.push(format!("from={}", enc(from)));
    }
    if let Some(to) = to.filter(|value| !value.is_empty()) {
        parts.push(format!("to={}", enc(to)));
    }
    parts.join("&")
}

struct ExecCapture {
    stdout: String,
    stderr: String,
}

/// Runs a hosted CLI and collects its frames, without exiting this process.
async fn exec_capture(
    http: &Client,
    base: &str,
    key: &str,
    slug: &str,
    body: Value,
) -> Result<ExecCapture> {
    let response = http
        .post(format!("{base}/cli/{slug}/exec"))
        .bearer_auth(key)
        .json(&body)
        .send()
        .await
        .context("cannot reach ToolHome")?;
    let status = response.status();
    let text = response.text().await?;
    if !status.is_success() {
        bail!("HTTP {status}: {text}");
    }
    let mut capture = ExecCapture {
        stdout: String::new(),
        stderr: String::new(),
    };
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(frame) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        match frame["type"].as_str() {
            Some("stdout") => capture
                .stdout
                .push_str(frame["data"].as_str().unwrap_or_default()),
            Some("stderr") => capture
                .stderr
                .push_str(frame["data"].as_str().unwrap_or_default()),
            _ => {}
        }
    }
    Ok(capture)
}

fn string_array(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

struct LocalResult {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

fn run_local(command: &str, args: &[String]) -> LocalResult {
    match std::process::Command::new(command)
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
    {
        Ok(output) => LocalResult {
            code: output.status.code(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        },
        Err(error) => LocalResult {
            code: None,
            stdout: String::new(),
            stderr: error.to_string(),
        },
    }
}

#[derive(PartialEq)]
enum AuthState {
    Yes,
    No,
    Unknown,
}

async fn authentication_state(
    http: &Client,
    base: &str,
    key: &str,
    slug: &str,
    verify: Option<&Value>,
) -> Result<AuthState> {
    if let Some(verify) = verify.filter(|value| value.is_object()) {
        let stdout = exec_capture(
            http,
            base,
            key,
            slug,
            serde_json::json!({"argv": string_array(verify.get("args"))}),
        )
        .await?
        .stdout;
        let expected = verify.get("expect").and_then(Value::as_str).unwrap_or("");
        return Ok(if stdout.contains(expected) {
            AuthState::Yes
        } else {
            AuthState::No
        });
    }
    let status = request_at(
        http,
        base,
        key,
        Method::GET,
        &format!("/cli/{slug}/status"),
        None,
    )
    .await?;
    if status["loggedIn"].as_bool() == Some(true) {
        return Ok(AuthState::Yes);
    }
    if status["installed"].as_bool() == Some(true) && status["version"].is_null() {
        return Ok(AuthState::Unknown);
    }
    Ok(AuthState::No)
}

struct AdoptOptions {
    slugs: Option<Vec<String>>,
    dry_run: bool,
    force: bool,
}

/// Hands the login state of locally authenticated platform CLIs to an instance.
async fn adopt_cli_credentials(
    http: &Client,
    base: &str,
    key: &str,
    options: AdoptOptions,
) -> Result<Value> {
    let catalog = request_at(http, base, key, Method::GET, "/api/v1/market", None).await?;
    let entries: Vec<&Value> = catalog
        .as_array()
        .into_iter()
        .flatten()
        .filter(|entry| entry["plane"] == "cli" && entry["installed"].as_bool() == Some(true))
        .filter(|entry| match &options.slugs {
            None => true,
            Some(slugs) => entry["id"]
                .as_str()
                .is_some_and(|id| slugs.iter().any(|slug| slug == id)),
        })
        .collect();
    let mut outcomes = Vec::new();
    for entry in entries {
        let slug = entry["id"].as_str().unwrap_or_default();
        let Some(state) = entry.get("localState").filter(|value| value.is_object()) else {
            outcomes.push(serde_json::json!({
                "slug": slug,
                "status": "undeclared",
                "detail": "this catalog entry declares no local-state policy",
            }));
            continue;
        };
        if let Some(manual) = state.get("manual").and_then(Value::as_str) {
            outcomes.push(serde_json::json!({
                "slug": slug,
                "status": "manual",
                "detail": manual,
            }));
            continue;
        }
        let extract = state.get("extract").filter(|value| value.is_object());
        let import = state.get("import").filter(|value| value.is_object());
        if state.get("credentialOnly").and_then(Value::as_bool) == Some(true)
            || extract.is_none()
            || import.is_none()
        {
            outcomes.push(serde_json::json!({
                "slug": slug,
                "status": "credential-only",
                "detail": "authenticates from credential values, which already travel with the configuration",
            }));
            continue;
        }
        let extract = extract.unwrap();
        let import = import.unwrap();
        let verify = state.get("verify");
        if !options.force
            && authentication_state(http, base, key, slug, verify).await? == AuthState::Yes
        {
            outcomes.push(serde_json::json!({"slug": slug, "status": "already-authenticated"}));
            continue;
        }
        let command = extract["command"].as_str().unwrap_or_default();
        let extract_args = string_array(extract.get("args"));
        let target = state.get("target").and_then(Value::as_str).unwrap_or(slug);
        if options.dry_run {
            outcomes.push(serde_json::json!({
                "slug": slug,
                "status": "adopted",
                "detail": format!(
                    "would run `{} {}` and send the result to {target}",
                    command,
                    extract_args.join(" ")
                ),
            }));
            continue;
        }
        let extracted = run_local(command, &extract_args);
        if extracted.code != Some(0) || extracted.stdout.trim().is_empty() {
            let detail = if extracted.stderr.trim().is_empty() {
                format!(
                    "local extraction returned nothing (exit {})",
                    extracted
                        .code
                        .map(|code| code.to_string())
                        .unwrap_or_else(|| "null".to_string())
                )
            } else {
                format!(
                    "local extraction failed: {}",
                    extracted.stderr.trim().lines().next().unwrap_or_default()
                )
            };
            outcomes.push(serde_json::json!({
                "slug": slug,
                "status": "failed",
                "detail": detail,
            }));
            continue;
        }
        let secret = extracted.stdout.trim();
        let stderr = match exec_capture(
            http,
            base,
            key,
            slug,
            serde_json::json!({
                "argv": string_array(import.get("args")),
                "stdin": format!("{secret}\n"),
            }),
        )
        .await
        {
            Ok(outcome) => outcome.stderr,
            Err(error) => {
                outcomes.push(serde_json::json!({
                    "slug": slug,
                    "status": "failed",
                    "detail": error.to_string(),
                }));
                continue;
            }
        };
        let confirmed = authentication_state(http, base, key, slug, verify).await?;
        if confirmed == AuthState::No {
            let detail = if stderr.trim().is_empty() {
                "the target still reports no login state".to_string()
            } else {
                format!(
                    "the target rejected the credential: {}",
                    stderr.trim().lines().next().unwrap_or_default()
                )
            };
            outcomes.push(serde_json::json!({
                "slug": slug,
                "status": "failed",
                "detail": detail,
            }));
            continue;
        }
        eprintln!("{slug}: credential accepted");
        let detail = match (confirmed, verify) {
            (AuthState::Unknown, _) => {
                "handed over, but this entry reports no login state to confirm it"
            }
            (_, None) => "reported by the status probe",
            (_, Some(verify)) => {
                let args = string_array(verify.get("args"));
                let rendered = format!("verified with `{}`", args.join(" "));
                outcomes.push(serde_json::json!({
                    "slug": slug,
                    "status": "adopted",
                    "detail": rendered,
                }));
                continue;
            }
        };
        outcomes.push(serde_json::json!({
            "slug": slug,
            "status": "adopted",
            "detail": detail,
        }));
    }
    Ok(Value::Array(outcomes))
}

fn resolve_credential(credentials: &Value, value: &str) -> Result<Value> {
    let items: Vec<&Value> = credentials.as_array().into_iter().flatten().collect();
    if let Some(found) = items.iter().find(|item| item["id"] == value) {
        return Ok((*found).clone());
    }
    let exact: Vec<&Value> = items
        .iter()
        .copied()
        .filter(|item| item["name"] == value)
        .collect();
    if exact.len() == 1 {
        return Ok(exact[0].clone());
    }
    let loose: Vec<&Value> = items
        .iter()
        .copied()
        .filter(|item| {
            item["name"]
                .as_str()
                .is_some_and(|name| name.to_lowercase() == value.to_lowercase())
        })
        .collect();
    if loose.len() == 1 {
        return Ok(loose[0].clone());
    }
    if exact.len() > 1 {
        bail!("Multiple credentials named \"{value}\"; use a unique name or the credential id");
    }
    let names = items
        .iter()
        .filter_map(|item| item["name"].as_str())
        .collect::<Vec<_>>()
        .join(", ");
    bail!(
        "Credential \"{value}\" not found. Available credentials: {}",
        if names.is_empty() { "(none)" } else { &names }
    )
}

fn resolve_server(servers: &Value, value: &str) -> Result<Value> {
    let items: Vec<&Value> = servers.as_array().into_iter().flatten().collect();
    if let Some(found) = items.iter().find(|item| item["slug"] == value) {
        return Ok((*found).clone());
    }
    if let Some(found) = items.iter().find(|item| item["id"] == value) {
        return Ok((*found).clone());
    }
    let named: Vec<&Value> = items
        .iter()
        .copied()
        .filter(|item| item["name"] == value)
        .collect();
    if named.len() == 1 {
        return Ok(named[0].clone());
    }
    if named.len() > 1 {
        bail!("Multiple servers named \"{value}\"; use a unique slug or the server id");
    }
    let names = items
        .iter()
        .map(|item| {
            format!(
                "{} ({})",
                item["slug"].as_str().unwrap_or_default(),
                item["name"].as_str().unwrap_or_default()
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    bail!(
        "Server \"{value}\" not found. Available servers: {}",
        if names.is_empty() { "(none)" } else { &names }
    )
}

struct AuthorizeOptions {
    server: Option<String>,
    force: bool,
    no_open: bool,
    no_wait: bool,
    timeout: u64,
}

fn open_url(url: &str) {
    let (command, args): (&str, Vec<&str>) = if cfg!(target_os = "macos") {
        ("open", vec![url])
    } else if cfg!(target_os = "windows") {
        ("cmd", vec!["/c", "start", "", url])
    } else {
        ("xdg-open", vec![url])
    };
    let _ = std::process::Command::new(command)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}

/// Opens the browser (unless `--no-open`), then polls until authorization ends.
async fn run_authorize(
    cli: &Cli,
    http: &Client,
    name: &str,
    options: AuthorizeOptions,
) -> Result<()> {
    if options.timeout < 1 {
        bail!("Expected a positive integer, got \"{}\"", options.timeout);
    }
    let credentials = request(cli, http, Method::GET, "/api/v1/credentials", None).await?;
    let credential = resolve_credential(&credentials, name)?;
    let credential_id = credential["id"].as_str().unwrap_or_default().to_string();
    let servers = request(cli, http, Method::GET, "/api/v1/servers", None).await?;
    let bound: Vec<&Value> = servers
        .as_array()
        .into_iter()
        .flatten()
        .filter(|server| server["credentialId"] == credential["id"])
        .collect();
    let server_id = if let Some(server) = &options.server {
        let resolved = resolve_server(&servers, server)?;
        if resolved["credentialId"] != credential["id"] {
            bail!("Server \"{server}\" is not attached to credential \"{name}\"");
        }
        resolved["id"].as_str().unwrap_or_default().to_string()
    } else if bound.len() == 1 {
        bound[0]["id"].as_str().unwrap_or_default().to_string()
    } else if bound.is_empty() {
        bail!("Credential \"{name}\" is not attached to any server; pass --server");
    } else {
        bail!(
            "Credential \"{name}\" is attached to {} servers; pass --server to disambiguate",
            bound.len()
        );
    };
    let result = request(
        cli,
        http,
        Method::POST,
        &format!("/api/v1/credentials/{credential_id}/authorize"),
        Some(serde_json::json!({
            "serverId": server_id.clone(),
            // The control API deserializer uses the snake_case field.
            "server_id": server_id,
            "force": options.force,
        })),
    )
    .await?;
    if cli.output == "json" {
        println!(
            "{}",
            serde_json::to_string_pretty(&result).unwrap_or_default()
        );
    }
    if result["status"].as_str() == Some("authorized") {
        println!("✓ \"{name}\" is already authorized.");
        std::process::exit(0);
    }
    let Some(authorization_url) = result["authorizationUrl"].as_str() else {
        bail!(
            "Authorization did not return a URL (status \"{}\")",
            result["status"].as_str().unwrap_or_default()
        );
    };
    if options.no_open {
        println!("Visit this URL to authorize \"{name}\":\n  {authorization_url}");
    } else {
        println!("Opening browser for \"{name}\"...");
        open_url(authorization_url);
        println!("If the browser did not open, visit:\n  {authorization_url}");
    }
    if options.no_wait {
        std::process::exit(0);
    }
    println!(
        "Waiting for authorization to complete (up to {}s). Press Ctrl+C to cancel...",
        options.timeout
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(options.timeout);
    loop {
        tokio::time::sleep(std::time::Duration::from_millis(2_000)).await;
        if std::time::Instant::now() > deadline {
            println!(
                "✗ Timed out after {}s with no authorization.\nIf you haven't finished yet, open the URL above or re-run this command.",
                options.timeout
            );
            std::process::exit(1);
        }
        let current = request(
            cli,
            http,
            Method::GET,
            &format!("/api/v1/credentials/{credential_id}"),
            None,
        )
        .await?;
        let status = current["status"].as_str().unwrap_or("pending");
        if status != "pending" {
            if status == "ready" {
                println!("✓ \"{name}\" authorized successfully.");
                std::process::exit(0);
            }
            println!("✗ Authorization ended with status \"{status}\".");
            std::process::exit(1);
        }
    }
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
                let mode = if tool_mode == "compact" {
                    toolhome_core::config::McpToolMode::Compact
                } else {
                    toolhome_core::config::McpToolMode::Full
                };
                let label = resolve_node_label(node.as_ref());
                // Keep the offline mirror in step with the control plane: add
                // host node servers that are not in the mirror yet (discovered on
                // this machine). Existing entries are preserved, so this is cheap.
                let _ = sync_node_mirror(cli, http, &label).await;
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
                let mut gateway = toolhome_node::LocalGateway::from_store_for_node(
                    &store,
                    node_filter.as_deref(),
                )
                .await?;
                gateway.mode = mode;
                // Refresh node health in the background so the status line
                // reflects reality. The TTL keeps it from probing on every
                // start; the probe never blocks serving.
                if mirror.exists() {
                    let probe_label = label.clone();
                    tokio::spawn(async move {
                        let _ = toolhome_node::probe_and_record(
                            &probe_label,
                            Some(std::time::Duration::from_secs(600)),
                        )
                        .await;
                    });
                }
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
                gateway.credential_env = std::sync::Arc::new(credential_env);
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
        C::Api { method, path, body } => {
            let method: Method = method.parse()?;
            let body = match body {
                Some(body) => Some(read_json_arg(body)?),
                None => None,
            };
            request(cli, http, method, path, body).await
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
                include_gateways,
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
                    *include_gateways,
                    issue_access_key.clone(),
                )
                .await
            }
        },
        C::Endpoint { action } => match action {
            EndpointAction::Aggregate => {
                request(cli, http, Method::GET, "/api/v1/endpoints/aggregate", None).await
            }
            EndpointAction::Server { id } => {
                request(
                    cli,
                    http,
                    Method::GET,
                    &format!("/api/v1/servers/{id}/endpoint"),
                    None,
                )
                .await
            }
        },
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
        C::Events { limit } => {
            request(
                cli,
                http,
                Method::GET,
                &format!("/api/v1/events?limit={}", enc(limit)),
                None,
            )
            .await
        }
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
                A::Capabilities { id } => {
                    request(
                        cli,
                        http,
                        Method::GET,
                        &format!("/api/v1/servers/{id}/capabilities"),
                        None,
                    )
                    .await
                }
                A::Endpoint { id } => {
                    request(
                        cli,
                        http,
                        Method::GET,
                        &format!("/api/v1/servers/{id}/endpoint"),
                        None,
                    )
                    .await
                }
            }
        }
        C::Cli { action } => {
            use CliAction as A;
            match action {
                A::Adopt {
                    slug,
                    to,
                    to_key,
                    dry_run,
                    force,
                } => {
                    let (base, key) = target_base_key(cli, to.as_ref(), to_key.as_ref())?;
                    adopt_cli_credentials(
                        http,
                        &base,
                        &key,
                        AdoptOptions {
                            slugs: slug.clone().map(|slug| vec![slug]),
                            dry_run: *dry_run,
                            force: *force,
                        },
                    )
                    .await
                }
                A::Sync {
                    to,
                    to_key,
                    dry_run,
                    force,
                } => {
                    let (base, key) = target_base_key(cli, to.as_ref(), to_key.as_ref())?;
                    adopt_cli_credentials(
                        http,
                        &base,
                        &key,
                        AdoptOptions {
                            slugs: None,
                            dry_run: *dry_run,
                            force: *force,
                        },
                    )
                    .await
                }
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
                A::Enable { id } => {
                    request(
                        cli,
                        http,
                        Method::PATCH,
                        &format!("/api/v1/clis/{id}"),
                        Some(serde_json::json!({"enabled": true})),
                    )
                    .await
                }
                A::Disable { id } => {
                    request(
                        cli,
                        http,
                        Method::PATCH,
                        &format!("/api/v1/clis/{id}"),
                        Some(serde_json::json!({"enabled": false})),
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
                A::ExportState {
                    slug,
                    volume,
                    to,
                    to_key,
                } => {
                    let (base, key) = target_base_key(cli, to.as_ref(), to_key.as_ref())?;
                    let id = resolve_cli_id_at(http, &base, &key, slug).await?;
                    request_at(
                        http,
                        &base,
                        &key,
                        Method::GET,
                        &format!("/api/v1/clis/{id}/state?volume={}", enc(&volume)),
                        None,
                    )
                    .await
                }
                A::ImportState {
                    slug,
                    file,
                    volume,
                    to,
                    to_key,
                } => {
                    let (base, key) = target_base_key(cli, to.as_ref(), to_key.as_ref())?;
                    let id = resolve_cli_id_at(http, &base, &key, slug).await?;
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
                    request_at(
                        http,
                        &base,
                        &key,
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
                A::Authorize {
                    name,
                    server,
                    force,
                    no_open,
                    no_wait,
                    timeout,
                } => {
                    run_authorize(
                        cli,
                        http,
                        name,
                        AuthorizeOptions {
                            server: server.clone(),
                            force: *force,
                            no_open: *no_open,
                            no_wait: *no_wait,
                            timeout: *timeout,
                        },
                    )
                    .await?;
                    Ok(Value::Null)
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
                A::Registry { query, limit, name } => {
                    if let Some(name) = name {
                        return request(
                            cli,
                            http,
                            Method::GET,
                            &format!("/api/v1/market/registry/preview?name={}", enc(name)),
                            None,
                        )
                        .await;
                    }
                    if *limit < 1 {
                        return Err(anyhow::anyhow!("--limit must be a positive number"));
                    }
                    let query = query.as_deref().unwrap_or("");
                    request(
                        cli,
                        http,
                        Method::GET,
                        &format!("/api/v1/market/registry?query={}&limit={limit}", enc(query)),
                        None,
                    )
                    .await
                }
                A::Install { id, set } => {
                    let values = parse_assignments(set)?;
                    let started = request(
                        cli,
                        http,
                        Method::POST,
                        &format!("/api/v1/market/{id}/install"),
                        Some(serde_json::json!({"values": values})),
                    )
                    .await?;
                    if started["status"].as_str() == Some("awaiting_secret") {
                        if let Some(url) = started["actionUrl"].as_str() {
                            println!(
                                "This entry needs a secret. Open this one-time URL in your browser to continue:\n{url}"
                            );
                        }
                    }
                    let Some(job_id) = started["jobId"].as_str().map(ToOwned::to_owned) else {
                        return Ok(started);
                    };
                    loop {
                        let job = request(
                            cli,
                            http,
                            Method::GET,
                            &format!("/api/v1/market/install/{job_id}"),
                            None,
                        )
                        .await?;
                        let status = job["status"].as_str().unwrap_or("");
                        if status != "installing" {
                            if status == "failed" {
                                return Err(anyhow::anyhow!(
                                    "{}",
                                    job["error"].as_str().unwrap_or("Install failed")
                                ));
                            }
                            if status != "awaiting_secret" {
                                return Ok(job
                                    .get("result")
                                    .cloned()
                                    .unwrap_or_else(|| job.clone()));
                            }
                            if cli.output != "json" {
                                progress("waiting for secret in browser…");
                            }
                        } else if cli.output != "json" {
                            progress(&format!(
                                "installing: {}…",
                                job["step"].as_str().unwrap_or("")
                            ));
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(1_500)).await;
                    }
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
                A::Update { id } => {
                    let started = request(
                        cli,
                        http,
                        Method::POST,
                        &format!("/api/v1/market/{id}/update"),
                        None,
                    )
                    .await?;
                    let Some(job_id) = started["jobId"].as_str().map(ToOwned::to_owned) else {
                        return Ok(started);
                    };
                    if started["status"].as_str() == Some("up_to_date") {
                        return Ok(started);
                    }
                    loop {
                        let job = request(
                            cli,
                            http,
                            Method::GET,
                            &format!("/api/v1/market/install/{job_id}"),
                            None,
                        )
                        .await?;
                        let status = job["status"].as_str().unwrap_or("");
                        if status != "updating" {
                            if status == "failed" {
                                return Err(anyhow::anyhow!(
                                    "{}",
                                    job["error"].as_str().unwrap_or("Update failed")
                                ));
                            }
                            return Ok(job.get("result").cloned().unwrap_or_else(|| job.clone()));
                        }
                        if cli.output != "json" {
                            progress(&format!(
                                "updating: {}…",
                                job["step"].as_str().unwrap_or("")
                            ));
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(1_500)).await;
                    }
                }
            }
        }
        C::AccessKey { action } => key_command(cli, http, "access-keys", action).await,
        C::ControlKey { action } => key_command(cli, http, "control-keys", action).await,
        C::Calls { action } => match action {
            CallsAction::List {
                limit,
                server,
                tool,
                endpoint,
                status,
            } => {
                let query = calls_list_query(
                    limit,
                    server.as_deref(),
                    tool.as_deref(),
                    endpoint.as_deref(),
                    status.as_deref(),
                );
                request(
                    cli,
                    http,
                    Method::GET,
                    &format!("/api/v1/calls?{query}"),
                    None,
                )
                .await
            }
            CallsAction::Stats {
                server,
                tool,
                from,
                to,
            } => {
                let query = calls_stats_query(
                    server.as_deref(),
                    tool.as_deref(),
                    from.as_deref(),
                    to.as_deref(),
                );
                request(
                    cli,
                    http,
                    Method::GET,
                    &format!("/api/v1/calls/stats?{query}"),
                    None,
                )
                .await
            }
        },
        C::Config { action } => match action {
            ConfigAction::Export {
                file,
                include_secrets,
            } => {
                if *include_secrets && file.is_none() {
                    return Err(anyhow::anyhow!(
                        "--include-secrets requires a destination file"
                    ));
                }
                let value = request(
                    cli,
                    http,
                    Method::GET,
                    &format!(
                        "/api/v1/config/export?includeSecrets={}",
                        if *include_secrets { "true" } else { "false" }
                    ),
                    None,
                )
                .await?;
                match file {
                    Some(file) => {
                        write_private(
                            file,
                            &format!("{}\n", serde_json::to_string_pretty(&value)?),
                        )?;
                        Ok(serde_json::json!({
                            "written": file.display().to_string(),
                            "secretsIncluded": include_secrets,
                        }))
                    }
                    None => Ok(value),
                }
            }
            ConfigAction::Import {
                file,
                mode,
                upsert,
                dry_run,
            } => {
                let body = read_json(file)?;
                let mut object = match body {
                    Value::Object(object) => object,
                    _ => serde_json::Map::new(),
                };
                object.insert("mode".to_string(), Value::String(mode.clone()));
                object.insert("upsert".to_string(), Value::Bool(*upsert));
                object.insert("dryRun".to_string(), Value::Bool(*dry_run));
                // The control API deserializer uses the snake_case field.
                object.insert("dry_run".to_string(), Value::Bool(*dry_run));
                request(
                    cli,
                    http,
                    Method::POST,
                    "/api/v1/config/import",
                    Some(Value::Object(object)),
                )
                .await
            }
            ConfigAction::ImportHarness {
                file,
                preview,
                upsert,
                node,
            } => {
                let text = if file == std::path::Path::new("-") {
                    use std::io::Read;
                    let mut buffer = String::new();
                    std::io::stdin().read_to_string(&mut buffer)?;
                    buffer
                } else {
                    std::fs::read_to_string(file)
                        .with_context(|| format!("cannot read {:?}", file))?
                };
                let (format, key) = if file == std::path::Path::new("-") {
                    ("json", "mcpServers")
                } else {
                    harness::describe_file(file)
                };
                let mut body = serde_json::Map::new();
                body.insert("text".to_string(), Value::String(text));
                body.insert("format".to_string(), Value::String(format.to_string()));
                body.insert("key".to_string(), Value::String(key.to_string()));
                body.insert("preview".to_string(), Value::Bool(*preview));
                // The control API deserializer uses the snake_case field.
                body.insert("dryRun".to_string(), Value::Bool(*preview));
                body.insert("upsert".to_string(), Value::Bool(*upsert));
                if *upsert {
                    body.insert("mode".to_string(), Value::String("upsert".to_string()));
                }
                if let Some(node) = node {
                    body.insert("node".to_string(), Value::String(node.clone()));
                    body.insert("nodeId".to_string(), Value::String(node.clone()));
                }
                request(
                    cli,
                    http,
                    Method::POST,
                    "/api/v1/config/import-harness",
                    Some(Value::Object(body)),
                )
                .await
            }
        },
        C::Node { action } => match action {
            NodeAction::Status { node, check } => {
                let node = resolve_node_label(node.as_ref());
                if *check {
                    let _ = toolhome_node::probe_and_record(&node, None).await;
                }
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

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Cli {
        Cli::try_parse_from(args).expect("arguments parse")
    }

    #[test]
    fn root_key_accepts_both_spellings() {
        assert_eq!(
            parse(&["toolhome", "--key", "k1", "status"])
                .control_key
                .as_deref(),
            Some("k1")
        );
        assert_eq!(
            parse(&["toolhome", "--control-key", "k2", "status"])
                .control_key
                .as_deref(),
            Some("k2")
        );
    }

    #[test]
    fn server_capabilities_and_endpoint_parse() {
        match parse(&["toolhome", "server", "capabilities", "srv-1"]).command {
            Commands::Server {
                action: ServerAction::Capabilities { id },
            } => assert_eq!(id, "srv-1"),
            other => panic!("unexpected command: {other:?}"),
        }
        match parse(&["toolhome", "server", "endpoint", "srv-2"]).command {
            Commands::Server {
                action: ServerAction::Endpoint { id },
            } => assert_eq!(id, "srv-2"),
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn endpoint_subcommands_parse() {
        assert!(matches!(
            parse(&["toolhome", "endpoint", "aggregate"]).command,
            Commands::Endpoint {
                action: EndpointAction::Aggregate
            }
        ));
        match parse(&["toolhome", "endpoint", "server", "srv-3"]).command {
            Commands::Endpoint {
                action: EndpointAction::Server { id },
            } => assert_eq!(id, "srv-3"),
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn cli_enable_disable_and_adopt_flags_parse() {
        match parse(&["toolhome", "cli", "enable", "gh"]).command {
            Commands::Cli {
                action: CliAction::Enable { id },
            } => assert_eq!(id, "gh"),
            other => panic!("unexpected command: {other:?}"),
        }
        assert!(matches!(
            parse(&["toolhome", "cli", "disable", "gh"]).command,
            Commands::Cli {
                action: CliAction::Disable { .. }
            }
        ));
        match parse(&[
            "toolhome",
            "cli",
            "adopt",
            "gh",
            "--to",
            "https://target",
            "--to-key",
            "k",
            "--dry-run",
            "--force",
        ])
        .command
        {
            Commands::Cli {
                action:
                    CliAction::Adopt {
                        slug,
                        to,
                        to_key,
                        dry_run,
                        force,
                    },
            } => {
                assert_eq!(slug.as_deref(), Some("gh"));
                assert_eq!(to.as_deref(), Some("https://target"));
                assert_eq!(to_key.as_deref(), Some("k"));
                assert!(dry_run && force);
            }
            other => panic!("unexpected command: {other:?}"),
        }
        match parse(&[
            "toolhome",
            "cli",
            "sync",
            "--to",
            "https://target",
            "--to-key",
            "k",
            "--dry-run",
        ])
        .command
        {
            Commands::Cli {
                action:
                    CliAction::Sync {
                        to,
                        to_key,
                        dry_run,
                        force,
                    },
            } => {
                assert_eq!(to.as_deref(), Some("https://target"));
                assert_eq!(to_key.as_deref(), Some("k"));
                assert!(dry_run && !force);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn cli_state_commands_accept_target_flags() {
        match parse(&[
            "toolhome",
            "cli",
            "export-state",
            "gh",
            "--volume",
            "vol",
            "--to",
            "https://target",
            "--to-key",
            "k",
        ])
        .command
        {
            Commands::Cli {
                action:
                    CliAction::ExportState {
                        slug,
                        volume,
                        to,
                        to_key,
                    },
            } => {
                assert_eq!(slug, "gh");
                assert_eq!(volume, "vol");
                assert_eq!(to.as_deref(), Some("https://target"));
                assert_eq!(to_key.as_deref(), Some("k"));
            }
            other => panic!("unexpected command: {other:?}"),
        }
        assert!(matches!(
            parse(&[
                "toolhome",
                "cli",
                "import-state",
                "gh",
                "state.json",
                "--volume",
                "vol",
                "--to",
                "https://target",
                "--to-key",
                "k",
            ])
            .command,
            Commands::Cli {
                action: CliAction::ImportState { .. }
            }
        ));
    }

    #[test]
    fn credential_authorize_flags_parse() {
        match parse(&[
            "toolhome",
            "credential",
            "authorize",
            "github",
            "--server",
            "gh",
            "--force",
            "--no-open",
            "--no-wait",
            "--timeout",
            "30",
        ])
        .command
        {
            Commands::Credential {
                action:
                    CredentialAction::Authorize {
                        name,
                        server,
                        force,
                        no_open,
                        no_wait,
                        timeout,
                    },
            } => {
                assert_eq!(name, "github");
                assert_eq!(server.as_deref(), Some("gh"));
                assert!(force && no_open && no_wait);
                assert_eq!(timeout, 30);
            }
            other => panic!("unexpected command: {other:?}"),
        }
        match parse(&["toolhome", "credential", "authorize", "github"]).command {
            Commands::Credential {
                action: CredentialAction::Authorize { timeout, .. },
            } => assert_eq!(timeout, 600),
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn market_commands_parse_registry_install_update() {
        match parse(&[
            "toolhome", "market", "registry", "github", "--limit", "7", "--name", "com.x/y",
        ])
        .command
        {
            Commands::Market {
                action: MarketAction::Registry { query, limit, name },
            } => {
                assert_eq!(query.as_deref(), Some("github"));
                assert_eq!(limit, 7);
                assert_eq!(name.as_deref(), Some("com.x/y"));
            }
            other => panic!("unexpected command: {other:?}"),
        }
        match parse(&[
            "toolhome", "market", "install", "gh", "--set", "A=1", "--set", "B=two",
        ])
        .command
        {
            Commands::Market {
                action: MarketAction::Install { id, set },
            } => {
                assert_eq!(id, "gh");
                assert_eq!(set, vec!["A=1", "B=two"]);
            }
            other => panic!("unexpected command: {other:?}"),
        }
        assert!(matches!(
            parse(&["toolhome", "market", "update", "gh"]).command,
            Commands::Market {
                action: MarketAction::Update { .. }
            }
        ));
    }

    #[test]
    fn config_commands_parse_new_flags() {
        match parse(&[
            "toolhome",
            "config",
            "export",
            "backup.json",
            "--include-secrets",
        ])
        .command
        {
            Commands::Config {
                action:
                    ConfigAction::Export {
                        file,
                        include_secrets,
                    },
            } => {
                assert_eq!(file.as_deref(), Some(std::path::Path::new("backup.json")));
                assert!(include_secrets);
            }
            other => panic!("unexpected command: {other:?}"),
        }
        match parse(&[
            "toolhome",
            "config",
            "import",
            "backup.json",
            "--mode",
            "merge",
            "--upsert",
            "--dry-run",
        ])
        .command
        {
            Commands::Config {
                action:
                    ConfigAction::Import {
                        mode,
                        upsert,
                        dry_run,
                        ..
                    },
            } => {
                assert_eq!(mode, "merge");
                assert!(upsert && dry_run);
            }
            other => panic!("unexpected command: {other:?}"),
        }
        match parse(&[
            "toolhome",
            "config",
            "import-harness",
            "servers.json",
            "--preview",
            "--upsert",
            "--node",
            "laptop",
        ])
        .command
        {
            Commands::Config {
                action:
                    ConfigAction::ImportHarness {
                        preview,
                        upsert,
                        node,
                        ..
                    },
            } => {
                assert!(preview && upsert);
                assert_eq!(node.as_deref(), Some("laptop"));
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn harness_import_accepts_include_gateways() {
        match parse(&[
            "toolhome",
            "harness",
            "import",
            "--harness",
            "grok",
            "--include-gateways",
        ])
        .command
        {
            Commands::Harness {
                action:
                    HarnessAction::Import {
                        include_gateways, ..
                    },
            } => assert!(include_gateways),
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn events_calls_and_api_flags_parse() {
        match parse(&["toolhome", "events", "--limit", "5"]).command {
            Commands::Events { limit } => assert_eq!(limit, "5"),
            other => panic!("unexpected command: {other:?}"),
        }
        match parse(&[
            "toolhome",
            "calls",
            "list",
            "--limit",
            "10",
            "--server",
            "srv",
            "--tool",
            "t",
            "--endpoint",
            "aggregate",
            "--status",
            "ok",
        ])
        .command
        {
            Commands::Calls {
                action:
                    CallsAction::List {
                        limit,
                        server,
                        tool,
                        endpoint,
                        status,
                    },
            } => {
                assert_eq!(limit, "10");
                assert_eq!(server.as_deref(), Some("srv"));
                assert_eq!(tool.as_deref(), Some("t"));
                assert_eq!(endpoint.as_deref(), Some("aggregate"));
                assert_eq!(status.as_deref(), Some("ok"));
            }
            other => panic!("unexpected command: {other:?}"),
        }
        match parse(&[
            "toolhome",
            "calls",
            "stats",
            "--server",
            "srv",
            "--tool",
            "t",
            "--from",
            "2026-01-01",
            "--to",
            "2026-01-02",
        ])
        .command
        {
            Commands::Calls {
                action:
                    CallsAction::Stats {
                        server,
                        tool,
                        from,
                        to,
                    },
            } => {
                assert_eq!(server.as_deref(), Some("srv"));
                assert_eq!(tool.as_deref(), Some("t"));
                assert_eq!(from.as_deref(), Some("2026-01-01"));
                assert_eq!(to.as_deref(), Some("2026-01-02"));
            }
            other => panic!("unexpected command: {other:?}"),
        }
        match parse(&[
            "toolhome",
            "api",
            "POST",
            "/api/v1/x",
            "--body",
            "body.json",
        ])
        .command
        {
            Commands::Api { body, .. } => assert_eq!(body.as_deref(), Some("body.json")),
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn assignments_parse_key_value_pairs() {
        let parsed = parse_assignments(&["A=1".to_string(), "B=two=2".to_string()]).unwrap();
        assert_eq!(parsed.get("A").map(String::as_str), Some("1"));
        assert_eq!(parsed.get("B").map(String::as_str), Some("two=2"));
        assert!(parse_assignments(&["missing".to_string()]).is_err());
        assert!(parse_assignments(&["=value".to_string()]).is_err());
    }

    #[test]
    fn calls_queries_match_the_typescript_order() {
        assert_eq!(
            calls_list_query(
                "10",
                Some("srv 1"),
                Some("github.search"),
                Some("aggregate"),
                Some("ok")
            ),
            "limit=10&server_id=srv%201&tool=github.search&endpoint_type=aggregate&status=ok"
        );
        assert_eq!(
            calls_stats_query(
                None,
                Some("t"),
                Some("2026-01-01T00:00:00Z"),
                Some("2026-01-02T00:00:00Z")
            ),
            "tool=t&from=2026-01-01T00%3A00%3A00Z&to=2026-01-02T00%3A00%3A00Z"
        );
        assert_eq!(calls_stats_query(None, None, None, None), "");
    }
}
