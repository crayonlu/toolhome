//! The CLI data plane and static console hosting.
//!
//! These run over real HTTP against the real router: the NDJSON stream, the
//! allow-list verdicts, the admin gate, the status probe shape, the root banner
//! and the console's static/SPA behaviour.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use axum::Router;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use toolhome_control::{AppState, router};
use toolhome_core::config::{LogLevel, McpToolMode, RuntimeConfig};
use toolhome_core::models::ToolCallFilter;
use toolhome_core::models::{
    ApiKeyKind, ControlScope, CreateServerInput, ProtocolMode, ServerKind, Transport,
};
use toolhome_crypto::{ApiKeyHasher, SecretBox, SessionService};
use toolhome_gateway::{Gateway, mcp_service};
use toolhome_market::MarketService;
use toolhome_oauth::OAuthServer;
use toolhome_store::{AllowList, CreateCliInput, CreateKeyInput, ProbeSpec, SqliteStore};
use toolhome_upstream::UpstreamManager;

const MASTER: &str = "cli-plane-master-key-0000000000000000000000";
const ADMIN: &str = "tch_ctl_admin-secret-00000000000000000000000001";
const AGENT: &str = "tch_ctl_agent-secret-00000000000000000000000002";

struct Harness {
    url: String,
    state: AppState,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

async fn harness(web_dir: Option<std::path::PathBuf>) -> Harness {
    let config = RuntimeConfig {
        host: "127.0.0.1".into(),
        port: 0,
        public_url: url::Url::parse("http://127.0.0.1:3344").unwrap(),
        data_dir: std::env::temp_dir().join("toolhome-cli-plane"),
        database_path: std::env::temp_dir().join(format!(
            "toolhome-cli-plane-{}.sqlite",
            uuid::Uuid::new_v4()
        )),
        master_key: MASTER.into(),
        bootstrap_control_key: None,
        allowed_hosts: vec!["127.0.0.1".into()],
        log_level: LogLevel::Error,
        oauth_url_client_id: true,
        web_dir,
        market_dir: std::env::temp_dir(),
        uv_index_url: None,
        calls_retention_days: 30,
        oauth_refresh_interval_seconds: 300,
        mcp_tool_mode: McpToolMode::Full,
    };
    let store = SqliteStore::open_in_memory(SecretBox::new(&config.master_key))
        .await
        .unwrap();
    let hasher = Arc::new(ApiKeyHasher::new(&config.master_key));
    let upstreams = Arc::new(UpstreamManager::new(store.clone()));
    let gateway = Arc::new(Gateway::new(
        store.clone(),
        upstreams.clone(),
        McpToolMode::Full,
        MASTER,
    ));
    let mcp = mcp_service(
        gateway.clone(),
        None,
        config.allowed_hosts.clone(),
        config.allowed_hosts.clone(),
    );
    let market = Arc::new(MarketService::new(store.clone(), config.data_dir.join("bin")).unwrap());
    let oauth = Arc::new(OAuthServer::new(
        config.public_url.clone(),
        &config.master_key,
    ));
    let state = AppState {
        oauth,
        market,
        mcp,
        mcp_per_server: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
        store: store.clone(),
        upstreams,
        gateway,
        hasher: hasher.clone(),
        sessions: Arc::new(SessionService::new(&config.master_key)),
        config: Arc::new(config),
    };
    for (name, secret, scope) in [
        ("admin", ADMIN, ControlScope::Admin),
        ("agent", AGENT, ControlScope::Agent),
    ] {
        store
            .create_api_key(CreateKeyInput {
                kind: ApiKeyKind::Control,
                name: name.into(),
                prefix: "tch_ctl_cli".into(),
                digest: hasher.digest(secret),
                scope: Some(scope),
            })
            .await
            .unwrap();
    }
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app: Router = router(state.clone());
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Harness {
        url: format!("http://{address}"),
        state,
        handle,
    }
}

fn client() -> reqwest::Client {
    reqwest::Client::new()
}

async fn create_cli(
    state: &AppState,
    slug: &str,
    command: &str,
    allow_list: AllowList,
    probe: Option<ProbeSpec>,
) {
    state
        .store
        .create_cli(CreateCliInput {
            slug: slug.into(),
            name: slug.into(),
            command: command.into(),
            execution_mode: toolhome_store::ExecutionMode::Host,
            entrypoint: None,
            auth_strategy: toolhome_store::AuthStrategy::None,
            container_volumes: Vec::new(),
            platform: None,
            allow_list,
            credential_bindings: BTreeMap::new(),
            interactive: false,
            credential_id: None,
            probe,
            enabled: true,
            timeout_ms: 5_000,
            max_output_bytes: 4_096,
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn root_banner_health_and_readiness() {
    let harness = harness(None).await;
    let http = client();

    let root = http.get(format!("{}/", harness.url)).send().await.unwrap();
    assert_eq!(root.status(), 200);
    let body: Value = root.json().await.unwrap();
    assert_eq!(body["name"], "ToolHome");
    assert_eq!(body["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(body["endpoints"]["mcp"], "/mcp");
    assert_eq!(body["endpoints"]["controlApi"], "/api/v1");
    assert_eq!(body["endpoints"]["openapi"], "/api/v1/openapi.json");

    let health = http
        .get(format!("{}/healthz", harness.url))
        .send()
        .await
        .unwrap();
    assert_eq!(health.status(), 200);
    assert_eq!(
        health.json::<Value>().await.unwrap(),
        json!({"status": "ok"})
    );

    // No servers yet, so the instance is ready.
    let ready = http
        .get(format!("{}/readyz", harness.url))
        .send()
        .await
        .unwrap();
    assert_eq!(ready.status(), 200);
    assert_eq!(ready.json::<Value>().await.unwrap()["status"], "ready");

    // An enabled host-hosted server that has never reported ready degrades the
    // instance; a node-hosted one never counts.
    harness
        .state
        .store
        .create_server(CreateServerInput {
            slug: "local".into(),
            name: "Local".into(),
            kind: ServerKind::Remote,
            node_id: None,
            transport: Transport::StreamableHttp {
                url: "http://127.0.0.1:1/mcp".into(),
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
    // A node-hosted server runs elsewhere and never counts against readiness.
    harness
        .state
        .store
        .create_server(CreateServerInput {
            slug: "node".into(),
            name: "Node".into(),
            kind: ServerKind::Node,
            node_id: Some("laptop".into()),
            transport: Transport::Stdio {
                command: "/usr/bin/true".into(),
                args: Vec::new(),
                cwd: None,
                env: Default::default(),
                protocol_mode: ProtocolMode::Modern,
            },
            credential_id: None,
            enabled: true,
            settings: Default::default(),
        })
        .await
        .unwrap();
    let ready = http
        .get(format!("{}/readyz", harness.url))
        .send()
        .await
        .unwrap();
    assert_eq!(ready.status(), 503);
    assert_eq!(ready.json::<Value>().await.unwrap()["status"], "degraded");

    let diagnostics: Value = http
        .get(format!("{}/api/v1/diagnostics", harness.url))
        .bearer_auth(ADMIN)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(diagnostics["ok"], false);
    let statuses: Vec<&str> = diagnostics["servers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["slug"].as_str().unwrap())
        .collect();
    assert!(statuses.contains(&"local"));
    assert!(statuses.contains(&"node"));
}

#[tokio::test]
async fn cli_exec_streams_ndjson_and_records_the_call() {
    let harness = harness(None).await;
    let http = client();
    create_cli(
        &harness.state,
        "printer",
        "printf",
        AllowList::default(),
        None,
    )
    .await;

    let response = http
        .post(format!("{}/cli/printer/exec", harness.url))
        .bearer_auth(ADMIN)
        .json(&json!({"argv": ["value=42\n"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(
        response
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok()),
        Some("application/x-ndjson")
    );
    assert_eq!(
        response
            .headers()
            .get("cache-control")
            .and_then(|value| value.to_str().ok()),
        Some("no-store")
    );
    let body = response.text().await.unwrap();
    let frames: Vec<Value> = body
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert!(
        frames
            .iter()
            .any(|frame| frame["type"] == "stdout" && frame["data"] == "value=42\n"),
        "stdout frame missing: {body}"
    );
    let exit = frames.last().expect("exit frame");
    assert_eq!(exit["type"], "exit");
    assert_eq!(exit["code"], 0);
    assert_eq!(exit["result"], "ok");
    assert!(exit["durationMs"].is_number(), "durationMs missing: {exit}");

    // The run is mirrored into the calls panel and the audit trail.
    let calls = harness
        .state
        .store
        .list_tool_calls(&ToolCallFilter {
            limit: 10,
            endpoint_type: Some(toolhome_core::models::EndpointType::Cli),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].exposed_tool_name, "printer");
    assert_eq!(calls[0].upstream_tool_name, "value=42\n");
    assert_eq!(
        calls[0].status,
        toolhome_core::models::ToolCallStatus::Success
    );
    let events = harness
        .state
        .store
        .list_events(toolhome_store::EventFilter {
            server_id: None,
            level: None,
            limit: 10,
        })
        .await
        .unwrap();
    assert!(events.iter().any(|event| event.event_type == "cli.exec"));
}

#[tokio::test]
async fn cli_exec_enforces_the_allow_list_and_the_admin_scope() {
    let harness = harness(None).await;
    let http = client();
    create_cli(
        &harness.state,
        "denied",
        "printf",
        AllowList {
            allow: Vec::new(),
            deny: vec![vec!["--danger".to_string()]],
        },
        None,
    )
    .await;

    let denied = http
        .post(format!("{}/cli/denied/exec", harness.url))
        .bearer_auth(ADMIN)
        .json(&json!({"argv": ["--danger", "x"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status(), 403);
    let body: Value = denied.json().await.unwrap();
    assert_eq!(body["error"]["code"], "cli_denied");

    let agent = http
        .post(format!("{}/cli/denied/exec", harness.url))
        .bearer_auth(AGENT)
        .json(&json!({"argv": ["ok"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(agent.status(), 403);
    assert_eq!(
        agent.json::<Value>().await.unwrap()["error"]["message"],
        "This operation requires an admin control key"
    );

    let unknown = http
        .post(format!("{}/cli/missing/exec", harness.url))
        .bearer_auth(ADMIN)
        .json(&json!({"argv": ["ok"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(unknown.status(), 404);
    assert_eq!(
        unknown.json::<Value>().await.unwrap()["error"]["code"],
        "cli_not_found"
    );

    let not_json = http
        .post(format!("{}/cli/denied/exec", harness.url))
        .bearer_auth(ADMIN)
        .header("content-type", "application/json")
        .body("not json")
        .send()
        .await
        .unwrap();
    assert_eq!(not_json.status(), 400);
    assert_eq!(
        not_json.json::<Value>().await.unwrap()["error"]["message"],
        "Request body must be JSON"
    );
}

#[tokio::test]
async fn cli_status_runs_the_declared_probe() {
    let harness = harness(None).await;
    let http = client();
    create_cli(
        &harness.state,
        "probed",
        "printf",
        AllowList::default(),
        Some(ProbeSpec {
            command: "printf".into(),
            args: vec!["version=1.2.3\nloggedIn=true\n".into()],
        }),
    )
    .await;
    create_cli(
        &harness.state,
        "unprobed",
        "printf",
        AllowList::default(),
        None,
    )
    .await;

    let response = http
        .get(format!("{}/cli/probed/status", harness.url))
        .bearer_auth(ADMIN)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(
        response
            .headers()
            .get("cache-control")
            .and_then(|value| value.to_str().ok()),
        Some("no-store")
    );
    let status: Value = response.json().await.unwrap();
    assert_eq!(status["installed"], true);
    assert_eq!(status["version"], "1.2.3");
    assert_eq!(status["loggedIn"], true);
    assert!(status["lastCheckedAt"].is_string());

    let bare = http
        .get(format!("{}/cli/unprobed/status", harness.url))
        .bearer_auth(ADMIN)
        .send()
        .await
        .unwrap();
    let bare: Value = bare.json().await.unwrap();
    assert!(bare["installed"].is_null());
    assert!(bare["version"].is_null());
    assert_eq!(bare["loggedIn"], false);
}

#[tokio::test]
async fn console_files_survive_the_spa_fallback_and_traversal() {
    let web_dir = std::env::temp_dir().join(format!("toolhome-web-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(web_dir.join("assets")).unwrap();
    std::fs::write(web_dir.join("index.html"), "<html>console</html>").unwrap();
    std::fs::write(web_dir.join("assets/app.js"), "console.log(1)").unwrap();
    let harness = harness(Some(web_dir)).await;
    let http = client();

    // A navigation gets the shell, even at a client-side route.
    let index = http
        .get(format!("{}/dashboard", harness.url))
        .header("accept", "text/html")
        .send()
        .await
        .unwrap();
    assert_eq!(index.status(), 200);
    assert!(
        index
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .starts_with("text/html")
    );
    assert!(index.text().await.unwrap().contains("console"));

    let asset = http
        .get(format!("{}/assets/app.js", harness.url))
        .send()
        .await
        .unwrap();
    assert_eq!(asset.status(), 200);
    assert!(
        asset
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .contains("javascript")
    );

    // A missing asset is a plain 404, not the HTML shell.
    let missing = http
        .get(format!("{}/assets/missing.js", harness.url))
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), 404);
    assert_eq!(missing.text().await.unwrap(), "404 Not Found");

    // Traversal is refused by the path guard (unit-tested in `web`); HTTP
    // clients normalize `..` away before sending, so it cannot be exercised
    // here. A named file still serves directly.
    let direct = http
        .get(format!("{}/index.html", harness.url))
        .send()
        .await
        .unwrap();
    assert_eq!(direct.status(), 200);

    // API paths are never shadowed by the console: unauthenticated callers get
    // the control middleware's 401, authenticated ones a plain 404.
    let anonymous = http
        .get(format!("{}/api/v1/missing", harness.url))
        .header("accept", "text/html")
        .send()
        .await
        .unwrap();
    assert_eq!(anonymous.status(), 401);
    assert_eq!(
        anonymous.json::<Value>().await.unwrap()["error"]["code"],
        "unauthorized"
    );
    let api = http
        .get(format!("{}/api/v1/missing", harness.url))
        .bearer_auth(ADMIN)
        .header("accept", "text/html")
        .send()
        .await
        .unwrap();
    assert_eq!(api.status(), 404);
    assert_eq!(api.text().await.unwrap(), "404 Not Found");
}
