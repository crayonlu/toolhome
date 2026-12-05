//! ToolHome server binary (Rust implementation).
//!
//! The web console is intentionally out of scope: this binary serves the MCP
//! data plane, the control API and the CLI plane with the same wire contract.

use std::sync::Arc;
use toolhome_market::MarketService;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use tokio::net::TcpListener;
use toolhome_control::{AppState, ensure_bootstrap_control_key, router};
use toolhome_core::config::RuntimeConfig;
use toolhome_crypto::{ApiKeyHasher, SecretBox, SessionService};
use toolhome_gateway::{Gateway, GatewayHandler, Principal, mcp_service};
use toolhome_oauth::OAuthServer;
use toolhome_store::SqliteStore;
use toolhome_upstream::UpstreamManager;

#[derive(Debug, Parser)]
#[command(
    name = "toolhome-server",
    version,
    about = "Self-hosted home for MCP servers and hosted CLIs"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Run the server (default when no subcommand is given).
    Serve,
    /// Print a short health report and exit.
    Doctor,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command.unwrap_or(Commands::Serve) {
        Commands::Serve => serve().await,
        Commands::Doctor => doctor().await,
    }
}

async fn runtime() -> Result<(RuntimeConfig, AppState)> {
    let config = RuntimeConfig::from_env()?;
    let secrets = SecretBox::new(&config.master_key);
    let store = SqliteStore::open(&config.database_path, secrets)
        .await
        .with_context(|| format!("cannot open {}", config.database_path.display()))?;
    let hasher = Arc::new(ApiKeyHasher::new(&config.master_key));
    let sessions = Arc::new(SessionService::new(&config.master_key));
    let upstreams = Arc::new(UpstreamManager::new(store.clone()));
    let gateway = Arc::new(Gateway::new(
        store.clone(),
        upstreams.clone(),
        config.mcp_tool_mode,
        &config.master_key,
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
        gateway: gateway.clone(),
        hasher: hasher.clone(),
        sessions,
        config: Arc::new(config.clone()),
    };
    // Upstream list-changed / resource-update events fan out to downstream
    // subscription sinks through the gateway.
    toolhome_upstream::start_event_dispatcher(upstreams.clone());
    gateway.wire_upstream_events();
    ensure_bootstrap_control_key(&state, config.bootstrap_control_key.as_deref()).await?;
    start_oauth_refresh_sweep(&state, config.oauth_refresh_interval_seconds);
    Ok((config, state))
}

/// Connects every enabled host-hosted server once and clears the state another
/// machine left behind for its node servers.
async fn warm_up(state: &AppState) {
    let Ok(servers) = state.store.list_servers().await else {
        return;
    };
    // Two at a time: discovery writes snapshots and runtime state, and a wider
    // fan-out makes SQLite report `database is locked` instead of waiting.
    for chunk in servers.chunks(2) {
        let mut set = tokio::task::JoinSet::new();
        for server in chunk {
            let server = server.clone();
            if !server.enabled {
                continue;
            }
            if server.is_host_hosted() {
                let upstreams = state.upstreams.clone();
                set.spawn(async move {
                    if let Err(error) = upstreams.refresh(&server).await {
                        tracing::warn!("warm-up refresh failed for {}: {error}", server.slug);
                    }
                });
            } else if let Ok(Some(runtime)) = state.store.get_runtime_state(&server.id).await {
                // A server placed on a node runs elsewhere: any state this host
                // recorded is stale and must not be judged as readiness.
                if runtime.status != toolhome_core::models::RuntimeStatus::Unknown
                    || runtime.last_error.is_some()
                {
                    let cleared = toolhome_core::models::RuntimeState::unknown(server.id.clone());
                    let _ = state.store.save_runtime_state(&cleared).await;
                }
            }
        }
        while set.join_next().await.is_some() {}
    }
}

/// Refreshes OAuth access tokens before they expire and reconnects the servers
/// that use them, once per configured interval.
fn start_oauth_refresh_sweep(state: &AppState, interval_seconds: u64) {
    let state = state.clone();
    tokio::spawn(async move {
        let interval = std::time::Duration::from_secs(interval_seconds.max(1));
        let mut ticker = tokio::time::interval(interval);
        loop {
            ticker.tick().await;
            let oauth = toolhome_upstream::oauth::UpstreamOAuth::new(
                &state.store,
                state.config.public_url.clone(),
                state.config.oauth_url_client_id,
            );
            let refreshed = match oauth.refresh_expiring().await {
                Ok(refreshed) => refreshed,
                Err(error) => {
                    tracing::warn!("OAuth refresh sweep failed: {}", error.message);
                    continue;
                }
            };
            if refreshed.is_empty() {
                continue;
            }
            let Ok(servers) = state.store.list_servers().await else {
                continue;
            };
            for server in servers {
                let Some(credential_id) = &server.credential_id else {
                    continue;
                };
                if !refreshed.contains(credential_id) || !server.enabled {
                    continue;
                }
                state.upstreams.disconnect(&server.id).await;
                if let Err(error) = state.upstreams.refresh(&server).await {
                    tracing::warn!(
                        "reconnect after OAuth refresh failed for {}: {error}",
                        server.slug
                    );
                }
            }
        }
    });
}

async fn serve() -> Result<()> {
    tracing_subscriber::fmt()
        .json()
        .with_target(false)
        .with_max_level(match toolhome_core::config::LogLevel::Info {
            toolhome_core::config::LogLevel::Debug => tracing::Level::DEBUG,
            toolhome_core::config::LogLevel::Info => tracing::Level::INFO,
            toolhome_core::config::LogLevel::Warn => tracing::Level::WARN,
            toolhome_core::config::LogLevel::Error => tracing::Level::ERROR,
        })
        .init();
    let (config, state) = runtime().await?;
    // The TypeScript application connects every enabled host-hosted server while
    // it boots, so `/readyz` and the console reflect the whole set. Do the same,
    // concurrently, without holding up the listener.
    let warm_state = state.clone();
    tokio::spawn(async move {
        warm_up(&warm_state).await;
    });
    let address = format!("{}:{}", config.host, config.port);
    let listener = TcpListener::bind(&address)
        .await
        .with_context(|| format!("cannot bind {address}"))?;
    tracing::info!(%address, public_url = %config.public_url, "toolhome is listening");

    let app = router(state.clone());
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    state.gateway.upstreams.close().await;
    state.store.close().await;
    Ok(())
}

async fn doctor() -> Result<()> {
    let (config, state) = runtime().await?;
    let servers = state.store.list_servers().await?;
    println!("toolhome {}", env!("CARGO_PKG_VERSION"));
    println!("database: {}", config.database_path.display());
    println!("servers: {}", servers.len());
    println!("public url: {}", config.public_url);
    Ok(())
}

async fn shutdown_signal() {
    let mut sigterm = match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
    {
        Ok(signal) => signal,
        Err(_) => return,
    };
    let mut sigint = match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
    {
        Ok(signal) => signal,
        Err(_) => return,
    };
    tokio::select! {
        _ = sigterm.recv() => {}
        _ = sigint.recv() => {}
    }
}
