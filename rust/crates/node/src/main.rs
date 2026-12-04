//! Node process: local stdio gateway and status reporting.

use anyhow::Result;
use clap::{Parser, Subcommand};
use toolhome_core::config::RuntimeConfig;
use toolhome_crypto::SecretBox;
use toolhome_node::LocalGateway;
use toolhome_store::SqliteStore;

#[derive(Debug, Parser)]
#[command(name = "toolhome-node")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Serve the local capability mirror over stdio.
    Stdio,
    /// Report this node's status to the host.
    Status {
        #[arg(long, env = "TOOLHOME_URL", default_value = "http://127.0.0.1:3344")]
        url: String,
        #[arg(long, env = "TOOLHOME_NODE_ID", default_value = "local")]
        node: String,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let config = RuntimeConfig::from_env()?;
    let store =
        SqliteStore::open(&config.database_path, SecretBox::new(&config.master_key)).await?;
    match cli.command {
        Commands::Stdio => {
            let gateway = LocalGateway::from_store(&store).await?;
            let service = rmcp::service::serve_server(gateway, rmcp::transport::stdio()).await?;
            let _ = service.waiting().await;
            Ok(())
        }
        Commands::Status { url, node } => {
            let gateway = LocalGateway::from_store(&store).await?;
            let tools = gateway.tool_names().len();
            let body = serde_json::json!({
                "servers": [{
                    "slug": "local-mirror",
                    "status": "ready",
                    "probeOk": true,
                    "tools": tools
                }]
            });
            let key = std::env::var("TOOLHOME_CONTROL_KEY")?;
            let response = reqwest::Client::new()
                .post(format!(
                    "{}/api/v1/nodes/{node}/report",
                    url.trim_end_matches('/')
                ))
                .header("authorization", format!("Bearer {key}"))
                .json(&body)
                .send()
                .await?;
            if !response.status().is_success() {
                anyhow::bail!("status report failed: {}", response.status());
            }
            println!("reported {tools} tools from node {node}");
            Ok(())
        }
    }
}
