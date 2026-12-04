//! Control plane: axum router, authentication, and the MCP/CLI endpoints.
//!
//! Control keys and MCP access keys are separate domains: different prefixes,
//! different digest rows, different middleware. A control key cannot be used as
//! an MCP identity and vice versa.

mod auth;
mod cli_plane;
pub mod manage;
mod openapi;
mod web;

pub use auth::{AuthPrincipal, ensure_bootstrap_control_key};

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use base64::Engine;

use axum::Json;
use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, patch, post};
use axum::{Router, body::Body};
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::Mutex;
use tower::ServiceExt;
use tower_http::limit::RequestBodyLimitLayer;
use tower_http::trace::TraceLayer;

use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::tower::StreamableHttpService;
use toolhome_cliplane::{evaluate_allow_list, exec_cli};
use toolhome_core::config::RuntimeConfig;
use toolhome_core::error::{AppError, ErrorBody, ErrorCode};
use toolhome_core::models::{
    ApiKeyKind, ControlScope, CreateCredentialInput, CreateServerInput, ProtocolMode, ServerKind,
    Transport, UpdateCredentialInput, UpdateServerInput,
};
use toolhome_crypto::{ApiKeyHasher, SessionService};
use toolhome_gateway::{
    Gateway, GatewayHandler, NotificationSink, Principal, SubscriptionRegistration, TaskCaptures,
    mcp_service,
};
use toolhome_market::MarketService;
use toolhome_oauth::OAuthServer;
use toolhome_store::{CreateCliInput, CreateKeyInput, EventFilter, SqliteStore, UpdateCliInput};
use toolhome_upstream::UpstreamManager;

#[derive(Clone)]
pub struct AppState {
    pub store: SqliteStore,
    pub upstreams: Arc<UpstreamManager>,
    pub gateway: Arc<Gateway>,
    pub hasher: Arc<ApiKeyHasher>,
    pub sessions: Arc<SessionService>,
    pub config: Arc<RuntimeConfig>,
    pub oauth: Arc<OAuthServer>,
    pub market: Arc<MarketService>,
    /// Long-lived MCP service: the session manager owns sessions across POSTs,
    /// so this must not be rebuilt per request.
    pub mcp: StreamableHttpService<GatewayHandler, LocalSessionManager>,
    /// One long-lived service per server slug: session state must survive across
    /// HTTP requests just as it does for the aggregate endpoint.
    pub mcp_per_server:
        Arc<Mutex<HashMap<String, StreamableHttpService<GatewayHandler, LocalSessionManager>>>>,
}

pub fn router(state: AppState) -> Router {
    let control = Router::new()
        .route(
            "/api/v1/session",
            post(create_session).delete(delete_session),
        )
        .route("/api/v1/openapi.json", get(openapi))
        .route("/api/v1/servers", get(list_servers).post(create_server))
        .route(
            "/api/v1/servers/{id}",
            get(get_server).patch(update_server).delete(delete_server),
        )
        .route("/api/v1/servers/{id}/refresh", post(refresh_server))
        .route("/api/v1/servers/{id}/enable", post(enable_server))
        .route("/api/v1/servers/{id}/disable", post(disable_server))
        .route("/api/v1/servers/{id}/capabilities", get(capabilities))
        .route("/api/v1/servers/{id}/test", post(test_server))
        .route("/api/v1/servers/{id}/restart", post(restart_server))
        .route("/api/v1/servers/{id}/runtime", get(runtime))
        .route("/api/v1/servers/{id}/status", get(status))
        .route("/api/v1/servers/{id}/logs", get(logs))
        .route("/api/v1/servers/{id}/endpoint", get(endpoint))
        .route(
            "/api/v1/servers/{id}/projection",
            get(projection).patch(set_projection),
        )
        .route(
            "/api/v1/credentials",
            get(list_credentials).post(create_credential),
        )
        .route(
            "/api/v1/credentials/{id}",
            get(get_credential)
                .patch(update_credential)
                .delete(delete_credential),
        )
        .route("/api/v1/credentials/{id}/test", post(test_credential))
        .route(
            "/api/v1/credentials/{id}/authorize",
            post(authorize_credential),
        )
        .route("/api/v1/credentials/{id}/revoke", post(revoke_credential))
        .route(
            "/api/v1/credentials/{id}/reset-oauth-registration",
            post(reset_oauth_registration),
        )
        .route(
            "/api/v1/access-keys",
            get(list_access_keys).post(create_access_key),
        )
        .route(
            "/api/v1/control-keys",
            get(list_control_keys).post(create_control_key),
        )
        .route("/api/v1/keys/{id}", delete(revoke_key))
        .route("/api/v1/access-keys/{id}", delete(revoke_access_key))
        .route("/api/v1/control-keys/{id}", delete(revoke_control_key))
        .route("/api/v1/overview", get(overview))
        .route("/api/v1/events", get(events))
        .route("/api/v1/calls", get(calls))
        .route("/api/v1/calls/stats", get(call_stats))
        .route("/api/v1/calls/series", get(call_series))
        .route("/api/v1/diagnostics", get(diagnostics))
        .route("/api/v1/endpoints/aggregate", get(aggregate_endpoint))
        .route("/api/v1/clis", get(list_clis).post(create_cli))
        .route(
            "/api/v1/clis/{id}",
            get(get_cli).patch(update_cli).delete(delete_cli),
        )
        .route("/api/v1/clis/{id}/exec", post(exec_cli_route))
        .route("/cli/{slug}/exec", post(cli_plane::cli_exec))
        .route("/cli/{slug}/status", get(cli_plane::cli_status))
        .route(
            "/api/v1/clis/{id}/state",
            get(export_cli_state).post(import_cli_state),
        )
        .route("/api/v1/nodes/{nodeId}/report", post(node_report))
        .route("/api/v1/config/export", get(export_config))
        .route("/api/v1/config/import", post(import_config))
        .route("/api/v1/config/import-harness", post(import_harness))
        .route("/api/v1/migrate", post(migrate_configuration))
        .route("/api/v1/secure-actions/{id}", get(get_secure_action))
        .route(
            "/api/v1/secure-actions/{id}/complete",
            post(complete_secure_action),
        )
        .route("/api/v1/market", get(market_list))
        .route("/api/v1/market/installations", get(market_installations))
        .route("/api/v1/market/updates", get(market_updates))
        .route("/api/v1/market/install/{jobId}", get(market_job))
        .route("/api/v1/market/registry", get(market_registry))
        .route(
            "/api/v1/market/registry/preview",
            get(market_registry_preview),
        )
        .route("/api/v1/market/{id}/install", post(market_install))
        .route("/api/v1/market/{id}/uninstall", post(market_uninstall))
        .route("/api/v1/market/{id}/update", post(market_update))
        // Unknown control paths still go through the control middleware first,
        // so an unauthenticated caller gets 401 (not the console's 404) exactly
        // as the TypeScript router does.
        .route("/api/v1/{*rest}", axum::routing::any(not_found))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            auth::control_middleware,
        ))
        .with_state(state.clone());

    Router::new()
        .route(
            "/.well-known/oauth-authorization-server",
            get(oauth_metadata),
        )
        .route("/.well-known/oauth-protected-resource", get(oauth_resource))
        .route(
            "/.well-known/oauth-protected-resource/mcp",
            get(oauth_resource),
        )
        .route(
            "/.well-known/oauth-protected-resource/mcp/{slug}",
            get(oauth_resource_slug),
        )
        .route("/oauth/register", post(oauth_register))
        .route("/oauth/authorize", get(oauth_authorize).post(oauth_approve))
        .route("/oauth/token", post(oauth_token))
        .route("/oauth/callback", get(oauth_callback))
        .route("/oauth/upstream/client/{id}", get(upstream_client_metadata))
        .route("/oauth/upstream/callback/{id}", get(upstream_callback))
        .route("/manage/mcp", post(manage::serve))
        .route(
            "/healthz",
            get(|| async { Json(serde_json::json!({"status": "ok"})) }),
        )
        .route("/readyz", get(readyz))
        .route("/", get(web::index))
        .route(
            "/mcp",
            post(mcp_aggregate).get(mcp_aggregate).delete(mcp_aggregate),
        )
        .route(
            "/mcp/{slug}",
            post(mcp_individual)
                .get(mcp_individual)
                .delete(mcp_individual),
        )
        .merge(control)
        .fallback(web::fallback)
        .layer(RequestBodyLimitLayer::new(16 * 1024 * 1024))
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

async fn readyz(State(state): State<AppState>) -> Response {
    if readiness(&state).await {
        Json(serde_json::json!({"status": "ready"})).into_response()
    } else {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({"status": "degraded"})),
        )
            .into_response()
    }
}

/// Readiness only covers servers this host can host: an enabled host-hosted
/// server that is not ready makes the instance degraded. Node-hosted servers run
/// on a client machine, so their state never counts here.
async fn readiness(state: &AppState) -> bool {
    let Ok(servers) = state.store.list_servers().await else {
        return false;
    };
    for server in servers {
        if !server.enabled || server.kind == toolhome_core::models::ServerKind::Node {
            continue;
        }
        let ready = state
            .store
            .get_runtime_state(&server.id)
            .await
            .ok()
            .flatten()
            .is_some_and(|runtime| runtime.status == toolhome_core::models::RuntimeStatus::Ready);
        if !ready {
            return false;
        }
    }
    true
}

// ── MCP endpoints ─────────────────────────────────────────────────────────

async fn authenticate_access(
    state: &AppState,
    headers: &HeaderMap,
    slug: Option<&str>,
) -> Result<Principal, AppError> {
    let value = headers
        .get("authorization")
        .and_then(|header| header.to_str().ok())
        .and_then(|header| header.strip_prefix("Bearer "))
        .ok_or_else(|| AppError::unauthorized("Bearer credential required"))?;
    if state.hasher.kind_for(value) == Some(ApiKeyKind::Control) {
        // The TypeScript plane treats a control key here as an invalid OAuth
        // token; keep the same wire shape.
        return Err(AppError::new(
            ErrorCode::InvalidToken,
            "OAuth access token is invalid or expired",
        ));
    }
    if state.hasher.kind_for(value) == Some(ApiKeyKind::Access) {
        let digest = state.hasher.digest(value);
        let stored = state
            .store
            .get_api_key_by_digest(ApiKeyKind::Access, &digest)
            .await?
            .ok_or_else(|| AppError::unauthorized("Bearer credential required"))?;
        if stored.record.revoked_at.is_some() {
            return Err(AppError::unauthorized("Access key was revoked"));
        }
        let _ = state.store.touch_api_key(&stored.record.id).await;
        return Ok(Principal {
            id: stored.record.id,
            kind: toolhome_core::models::PrincipalKind::AccessKey,
        });
    }
    // Downstream OAuth tokens are JWTs with exact endpoint audiences.
    let claims = state
        .oauth
        .verify_access_token(value, &state.oauth.resource_url(slug))?;
    Ok(Principal {
        id: claims.sub,
        kind: toolhome_core::models::PrincipalKind::OAuthClient,
    })
}

/// Rewrites the SDK's per-request-envelope validation error into the wording
/// the TypeScript plane publishes, so clients see one message for one failure.
fn compat_mcp_error_body(body: bytes::Bytes) -> bytes::Bytes {
    let Ok(mut value) = serde_json::from_slice::<Value>(&body) else {
        return body;
    };
    let Some(error) = value.get_mut("error") else {
        return body;
    };
    let Some(message) = error
        .get("message")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
    else {
        return body;
    };
    if !message
        .starts_with("Invalid params: request _meta is missing or has malformed required fields:")
    {
        return body;
    }
    let missing: Vec<&str> = message
        .split("malformed required fields: ")
        .nth(1)
        .map(|rest| rest.split(", ").collect())
        .unwrap_or_default();
    let envelope_missing: Vec<&str> = missing
        .iter()
        .map(|key| {
            if key.starts_with("io.modelcontextprotocol/") {
                "_meta"
            } else {
                *key
            }
        })
        .fold(Vec::new(), |mut acc, key| {
            if !acc.contains(&key) {
                acc.push(key);
            }
            acc
        });
    if let Some(object) = error.as_object_mut() {
        object.insert(
            "message".into(),
            Value::String(
                "Invalid params: the MCP-Protocol-Version header names protocol revision 2026-07-28, but the request is missing the required per-request envelope key(s): _meta"
                    .to_string(),
            ),
        );
        object.insert(
            "data".into(),
            serde_json::json!({"envelope": {"missing": envelope_missing}}),
        );
    }
    serde_json::to_vec(&value)
        .map(bytes::Bytes::from)
        .unwrap_or(body)
}

async fn mcp_aggregate(State(state): State<AppState>, request: Request) -> Response {
    let headers = request.headers().clone();
    let principal = match authenticate_access(&state, &headers, None).await {
        Ok(principal) => principal,
        Err(error) => return error_response(&error),
    };
    let adapted = match adapt_mcp_request(request).await {
        Ok(adapted) => adapted,
        Err(response) => return response,
    };
    if let Some(spec) = adapted.listen {
        return serve_listen(&state, spec, None).await;
    }
    let mut request = adapted.request;
    request.extensions_mut().insert(principal);
    match state.mcp.clone().oneshot(request).await {
        Ok(response) => convert_mcp_response(response).await,
        Err(error) => error_response(&AppError::internal(error.to_string())),
    }
}

async fn mcp_individual(
    State(state): State<AppState>,
    Path(slug): Path<String>,
    request: Request,
) -> Response {
    if state
        .store
        .get_server_by_slug(&slug)
        .await
        .ok()
        .flatten()
        .is_none()
    {
        return error_response(&AppError::new(
            ErrorCode::ServerNotFound,
            format!("Unknown server: {slug}"),
        ));
    }
    let headers = request.headers().clone();
    let principal = match authenticate_access(&state, &headers, Some(&slug)).await {
        Ok(principal) => principal,
        Err(error) => return error_response(&error),
    };
    let adapted = match adapt_mcp_request(request).await {
        Ok(adapted) => adapted,
        Err(response) => return response,
    };
    if let Some(spec) = adapted.listen {
        return serve_listen(&state, spec, Some(slug.clone())).await;
    }
    let mut request = adapted.request;
    request.extensions_mut().insert(principal);
    let service = {
        let mut services = state.mcp_per_server.lock().await;
        services
            .entry(slug.clone())
            .or_insert_with(|| {
                mcp_service(
                    state.gateway.clone(),
                    Some(slug.clone()),
                    state.config.allowed_hosts.clone(),
                    state.config.allowed_hosts.clone(),
                )
            })
            .clone()
    };
    match service.oneshot(request).await {
        Ok(response) => convert_mcp_response(response).await,
        Err(error) => error_response(&AppError::internal(error.to_string())),
    }
}

// ── SEP-2663 task bridge middleware ───────────────────────────────────────

/// The per-request envelope `_meta` key carrying the negotiated protocol
/// version (SEP-1319).
const PROTOCOL_VERSION_META_KEY: &str = "io.modelcontextprotocol/protocolVersion";
/// The internal prefix rewritten task methods use, matching the TypeScript
/// data plane so rmcp's capability gate does not shadow the pass-through.
const INTERNAL_TASK_PREFIX: &str = "toolhome.internal/tasks/";

/// Decodes an RFC-2047-style base64 header value (`=?base64?...?=`).
fn decode_header_value(value: &str) -> String {
    if let Some(encoded) = value.strip_prefix("=?base64?") {
        if let Some(encoded) = encoded.strip_suffix("?=") {
            return base64::engine::general_purpose::STANDARD
                .decode(encoded)
                .ok()
                .and_then(|bytes| String::from_utf8(bytes).ok())
                .unwrap_or_default();
        }
    }
    value.to_string()
}

fn request_id_key(value: &Value) -> String {
    match value {
        Value::Number(number) => number.to_string(),
        Value::String(text) => text.clone(),
        _ => String::new(),
    }
}

/// Adapts a downstream MCP request before the rmcp service sees it:
///
/// - validates the `mcp-name` header on task methods (must match `taskId`);
/// - rewrites modern-era canonical task methods to the internal prefix so
///   the gateway's pass-through bridge owns them;
/// - captures `params.task` from task-augmented `tools/call` requests into
///   request extensions keyed by the JSON-RPC id (rmcp's typed params drop
///   the field).
///
/// GET (listen streams) and DELETE (session termination) pass through
/// untouched, as do bodies that are not JSON-RPC.
struct AdaptedRequest {
    request: Request,
    /// A modern `subscriptions/listen` request, served by the control plane
    /// because the SDK's stateless tower cannot stream notifications for an
    /// open-ended handler.
    listen: Option<ListenSpec>,
}

struct ListenSpec {
    id: Value,
    filter: rmcp::model::SubscriptionFilter,
}

async fn adapt_mcp_request(request: Request) -> Result<AdaptedRequest, Response> {
    if request.method() != axum::http::Method::POST {
        return Ok(AdaptedRequest {
            request,
            listen: None,
        });
    }
    let (mut parts, body) = request.into_parts();
    let bytes = match axum::body::to_bytes(body, 16 * 1024 * 1024).await {
        Ok(bytes) => bytes,
        Err(error) => {
            return Err(error_response(&AppError::internal(error.to_string())));
        }
    };
    let mut body: Value = match serde_json::from_slice(&bytes) {
        Ok(value) => value,
        Err(_) => {
            // Not JSON-RPC: hand the raw bytes to the MCP service so it
            // answers with its own parse error.
            return Ok(AdaptedRequest {
                request: Request::from_parts(parts, Body::from(bytes)),
                listen: None,
            });
        }
    };
    let method = match body.get("method").and_then(Value::as_str) {
        Some(method) => method.to_string(),
        None => {
            return Ok(AdaptedRequest {
                request: Request::from_parts(parts, Body::from(bytes)),
                listen: None,
            });
        }
    };
    // The tower reads the method from `Mcp-Method` for notifications; accept a
    // body-only method the way the TypeScript plane does.
    if !parts.headers.contains_key("mcp-method") {
        if let Ok(value) = axum::http::HeaderValue::from_str(&method) {
            parts.headers.insert("mcp-method", value);
        }
    }

    if let Some(canonical) = toolhome_gateway::canonical_task_method(&method) {
        // Task header validation: `mcp-name` must carry the task ID.
        let task_id = body
            .get("params")
            .and_then(|params| params.get("taskId"))
            .and_then(Value::as_str)
            .ok_or_else(|| {
                error_response(
                    &AppError::new(ErrorCode::InvalidInput, "Task ID is required").with_status(400),
                )
            })?;
        let encoded = parts
            .headers
            .get("mcp-name")
            .and_then(|value| value.to_str().ok());
        let decoded = encoded.map(decode_header_value).unwrap_or_default();
        if decoded != task_id {
            return Err(error_response(
                &AppError::new(ErrorCode::InvalidInput, "Mcp-Name must match the task ID")
                    .with_status(400),
            ));
        }
        // Modern-era canonical methods rewrite to the internal prefix.
        if !method.starts_with(INTERNAL_TASK_PREFIX) {
            let modern = body
                .get("params")
                .and_then(|params| params.get("_meta"))
                .and_then(|meta| meta.get(PROTOCOL_VERSION_META_KEY))
                .and_then(Value::as_str)
                == Some("2026-07-28");
            if modern {
                let internal = format!(
                    "{INTERNAL_TASK_PREFIX}{}",
                    canonical.trim_start_matches("tasks/")
                );
                if let Some(object) = body.as_object_mut() {
                    object.insert("method".into(), Value::String(internal.clone()));
                }
                if let Ok(value) = axum::http::HeaderValue::from_str(&internal) {
                    parts.headers.insert("mcp-method", value);
                }
            }
        }
    } else if method == "tools/call" {
        // Capture the task augmentation rmcp's typed params would drop.
        let capture = body
            .get("params")
            .and_then(|params| params.get("task"))
            .filter(|task| !task.is_null())
            .cloned();
        if let Some(task) = capture {
            let id = body.get("id").map(request_id_key).unwrap_or_default();
            let mut captures = parts
                .extensions
                .get::<TaskCaptures>()
                .cloned()
                .unwrap_or_default();
            captures.captures.insert(id, task);
            parts.extensions.insert(captures);
        }
    }

    let rewritten = serde_json::to_vec(&body).unwrap_or_else(|_| bytes.to_vec());
    let listen = if method == "subscriptions/listen" {
        body.get("params")
            .and_then(|params| params.get("notifications"))
            .cloned()
            .and_then(|filter| {
                serde_json::from_value::<rmcp::model::SubscriptionFilter>(filter).ok()
            })
            .map(|filter| ListenSpec {
                id: body.get("id").cloned().unwrap_or(Value::Null),
                filter,
            })
    } else {
        None
    };
    Ok(AdaptedRequest {
        request: Request::from_parts(parts, Body::from(rewritten)),
        listen,
    })
}

/// Serves `subscriptions/listen` as an SSE stream fed by the gateway's sink
/// registry — the same ack/notification shapes the SDK produces.
async fn serve_listen(state: &AppState, spec: ListenSpec, slug: Option<String>) -> Response {
    // The acknowledgment echoes the JSON-RPC id with its original type: the
    // SDK correlates the subscription by request id, so "5" does not match 5.
    let subscription_id = spec.id.clone();
    let id = match &spec.id {
        Value::Number(number) => number.to_string(),
        Value::String(text) => text.clone(),
        _ => "0".to_string(),
    };
    let (sender, receiver) = tokio::sync::mpsc::unbounded_channel::<String>();
    state
        .gateway
        .register_sink(SubscriptionRegistration {
            sink: NotificationSink::Channel {
                id: id.clone(),
                subscription_id: subscription_id.clone(),
                sender: sender.clone(),
            },
            filter: spec.filter.clone(),
            slug,
        })
        .await;
    let acknowledgment = serde_json::json!({
        "jsonrpc": "2.0",
        "method": "notifications/subscriptions/acknowledged",
        "params": {
            "notifications": spec.filter,
            "_meta": {"io.modelcontextprotocol/subscriptionId": subscription_id},
        }
    });
    let _ = sender.send(acknowledgment.to_string());
    let stream = futures::stream::unfold(receiver, |mut receiver| async move {
        receiver.recv().await.map(|text| {
            let event = axum::response::sse::Event::default().data(text);
            (Ok::<_, std::convert::Infallible>(event), receiver)
        })
    });
    axum::response::Sse::new(stream).into_response()
}

// ── Control endpoints ─────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
struct SessionInput {
    name: Option<String>,
}

async fn create_session(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Option<Json<SessionInput>>,
) -> Response {
    let secret = match headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
    {
        Some(secret) => secret,
        None => return error_response(&AppError::unauthorized("Control credential required")),
    };
    let digest = state.hasher.digest(secret);
    let principal = match state
        .store
        .get_api_key_by_digest(ApiKeyKind::Control, &digest)
        .await
    {
        Ok(Some(stored)) if stored.record.revoked_at.is_none() => stored.record,
        _ => return error_response(&AppError::unauthorized("Control credential required")),
    };
    let requested_name = body.as_ref().and_then(|body| body.0.name.clone());
    let session_name = requested_name.as_deref().unwrap_or(&principal.name);
    let token = match state.sessions.issue(&principal.id, session_name) {
        Ok(token) => token,
        Err(error) => return error_response(&error),
    };
    let mut response = Json(serde_json::json!({
        "authenticated": true,
        "principal": {
            "id": principal.id,
            "name": session_name,
        },
    }))
    .into_response();
    let cookie = format!(
        "mcp_home_session={token}; Path=/; HttpOnly; SameSite=Strict; Max-Age=28800{}",
        if state.config.public_url.scheme() == "https" {
            "; Secure"
        } else {
            ""
        }
    );
    response.headers_mut().insert(
        axum::http::header::SET_COOKIE,
        cookie.parse().expect("valid cookie"),
    );
    response
}

async fn delete_session() -> Response {
    let mut response = Json(serde_json::json!({"authenticated": false})).into_response();
    response.headers_mut().insert(
        axum::http::header::SET_COOKIE,
        "mcp_home_session=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0"
            .parse()
            .expect("valid cookie"),
    );
    response
}

async fn openapi(State(state): State<AppState>) -> Response {
    Json(openapi::control_openapi(&state.config.public_url)).into_response()
}

/// The console's server view: the record plus its runtime state and, for
/// node-hosted servers, the machine's report with a staleness flag.
async fn server_view(
    state: &AppState,
    server: &toolhome_core::models::ServerRecord,
) -> serde_json::Value {
    server_view_with_node_report(state, server, true).await
}

async fn server_view_with_node_report(
    state: &AppState,
    server: &toolhome_core::models::ServerRecord,
    include_node_report: bool,
) -> serde_json::Value {
    let runtime = state
        .store
        .get_runtime_state(&server.id)
        .await
        .ok()
        .flatten();
    let node_report = if server.kind == toolhome_core::models::ServerKind::Node {
        match state.store.get_node_report(&server.id).await.ok().flatten() {
            Some(report) => {
                let age = chrono::Utc::now().signed_duration_since(report.reported_at);
                let stale = age.num_milliseconds() > NODE_REPORT_TTL_MS;
                let mut value = serde_json::to_value(&report).unwrap_or(serde_json::Value::Null);
                if let Some(object) = value.as_object_mut() {
                    object.insert("stale".into(), serde_json::Value::Bool(stale));
                }
                Some(value)
            }
            None => None,
        }
    } else {
        None
    };
    let mut value = serde_json::to_value(server).unwrap_or(serde_json::Value::Null);
    if let Some(object) = value.as_object_mut() {
        object.insert(
            "runtime".into(),
            serde_json::to_value(runtime).unwrap_or(serde_json::Value::Null),
        );
        if include_node_report {
            object.insert(
                "nodeReport".into(),
                node_report.unwrap_or(serde_json::Value::Null),
            );
        }
    }
    value
}

/// Node reports older than this are returned marked stale, not hidden.
const NODE_REPORT_TTL_MS: i64 = 5 * 60_000;

async fn list_servers(State(state): State<AppState>) -> Response {
    let servers = match state.store.list_servers().await {
        Ok(servers) => servers,
        Err(error) => return error_response(&error),
    };
    let mut items = Vec::with_capacity(servers.len());
    for server in &servers {
        items.push(server_view(&state, server).await);
    }
    Json(items).into_response()
}

async fn create_server(
    State(state): State<AppState>,
    Json(input): Json<CreateServerInput>,
) -> Response {
    let result = state.store.create_server(input).await;
    if let Ok(ref server) = result {
        if let Err(error) = state.upstreams.refresh(server).await {
            tracing::warn!("initial server refresh failed: {error}");
        }
    }
    match result {
        Ok(server) => (StatusCode::CREATED, Json(server)).into_response(),
        Err(error) => error_response(&error),
    }
}

async fn get_server(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    match state.store.get_server(&id).await {
        Ok(Some(server)) => {
            Json(server_view_with_node_report(&state, &server, false).await).into_response()
        }
        Ok(None) => error_response(&AppError::new(
            ErrorCode::ServerNotFound,
            "Server not found",
        )),
        Err(error) => error_response(&error),
    }
}

async fn update_server(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(input): Json<UpdateServerInput>,
) -> Response {
    let result = state.store.update_server(&id, input).await;
    if let Ok(ref server) = result {
        state.upstreams.disconnect(&server.id).await;
    }
    json(result)
}

async fn delete_server(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    let result = state.store.delete_server(&id).await;
    if result.is_ok() {
        state.upstreams.disconnect(&id).await;
    }
    match result {
        Ok(()) => Json(serde_json::json!({"deleted": true})).into_response(),
        Err(error) => error_response(&error),
    }
}

async fn refresh_server(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    let server = match state.store.get_server(&id).await {
        Ok(Some(server)) => server,
        Ok(None) => {
            return error_response(&AppError::new(
                ErrorCode::ServerNotFound,
                "Server not found",
            ));
        }
        Err(error) => return error_response(&error),
    };
    json(state.upstreams.refresh(&server).await)
}

async fn enable_server(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    set_enabled(state, id, true).await
}

async fn disable_server(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    set_enabled(state, id, false).await
}

async fn set_enabled(state: AppState, id: String, enabled: bool) -> Response {
    let mut input = UpdateServerInput::default();
    input.enabled = Some(enabled);
    json(state.store.update_server(&id, input).await)
}

async fn capabilities(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    match state.store.get_snapshot(&id).await {
        Ok(Some(snapshot)) => Json(snapshot).into_response(),
        Ok(None) => error_response(&AppError::new(
            ErrorCode::SnapshotUnavailable,
            "No snapshot",
        )),
        Err(error) => error_response(&error),
    }
}

async fn list_credentials(State(state): State<AppState>) -> Response {
    json(state.store.list_credentials().await)
}

async fn create_credential(
    State(state): State<AppState>,
    Json(input): Json<CreateCredentialInput>,
) -> Response {
    match state.store.create_credential(input).await {
        Ok(record) => (StatusCode::CREATED, Json(record)).into_response(),
        Err(error) => error_response(&error),
    }
}

async fn get_credential(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    match state.store.get_credential(&id).await {
        Ok(Some(record)) => Json(record).into_response(),
        Ok(None) => error_response(&AppError::new(
            ErrorCode::CredentialNotFound,
            "Credential not found",
        )),
        Err(error) => error_response(&error),
    }
}

async fn update_credential(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(input): Json<UpdateCredentialInput>,
) -> Response {
    json(state.store.update_credential(&id, input).await)
}

async fn delete_credential(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    // Match the TypeScript flow: remember attached servers, delete (FK SET
    // NULL), close their connections, then refresh them in the background.
    let attached: Vec<toolhome_core::models::ServerRecord> = state
        .store
        .list_servers()
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|server| server.credential_id.as_deref() == Some(id.as_str()))
        .collect();
    for server in &attached {
        state.upstreams.disconnect(&server.id).await;
    }
    match state.store.delete_credential(&id).await {
        Ok(()) => {
            let store = state.store.clone();
            let upstreams = state.upstreams.clone();
            tokio::spawn(async move {
                for server in attached {
                    if let Ok(Some(server)) = store.get_server(&server.id).await {
                        let _ = upstreams.refresh(&server).await;
                    }
                }
            });
            Json(serde_json::json!({"deleted": true})).into_response()
        }
        Err(error) => error_response(&error),
    }
}

#[derive(Debug, Deserialize)]
struct KeyInput {
    name: String,
    #[serde(default)]
    scope: Option<ControlScope>,
}

async fn list_access_keys(State(state): State<AppState>) -> Response {
    json(state.store.list_api_keys(ApiKeyKind::Access).await)
}

async fn list_control_keys(State(state): State<AppState>) -> Response {
    json(state.store.list_api_keys(ApiKeyKind::Control).await)
}

async fn create_access_key(State(state): State<AppState>, Json(input): Json<KeyInput>) -> Response {
    issue_key(state, ApiKeyKind::Access, input).await
}

async fn create_control_key(
    State(state): State<AppState>,
    Json(input): Json<KeyInput>,
) -> Response {
    issue_key(state, ApiKeyKind::Control, input).await
}

async fn issue_key(state: AppState, kind: ApiKeyKind, input: KeyInput) -> Response {
    let generated = state.hasher.generate(kind);
    let result = state
        .store
        .create_api_key(CreateKeyInput {
            kind,
            name: input.name,
            prefix: generated.prefix,
            digest: generated.digest,
            scope: if kind == ApiKeyKind::Control {
                Some(input.scope.unwrap_or(ControlScope::Admin))
            } else {
                None
            },
        })
        .await;
    match result {
        Ok(record) => (
            StatusCode::CREATED,
            Json(serde_json::json!({"key": record, "secret": generated.secret})),
        )
            .into_response(),
        Err(error) => error_response(&error),
    }
}

async fn revoke_key(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    // Admin scope is required by the middleware for every write route.
    let result = state.store.revoke_api_key(&id, ApiKeyKind::Access).await;
    let result = if result.is_err() {
        state.store.revoke_api_key(&id, ApiKeyKind::Control).await
    } else {
        result
    };
    match result {
        Ok(()) => Json(serde_json::json!({"revoked": true})).into_response(),
        Err(error) => error_response(&error),
    }
}

async fn overview(State(state): State<AppState>) -> Response {
    let servers = state.store.list_servers().await.unwrap_or_default();
    let clis = state.store.list_clis().await.unwrap_or_default();
    let credentials = state.store.list_credentials().await.unwrap_or_default();
    let mut states = Vec::with_capacity(servers.len());
    for server in &servers {
        states.push(
            state
                .store
                .get_runtime_state(&server.id)
                .await
                .ok()
                .flatten(),
        );
    }
    let unhealthy = states
        .iter()
        .filter(|runtime| {
            runtime.as_ref().is_some_and(|runtime| {
                !matches!(
                    runtime.status,
                    toolhome_core::models::RuntimeStatus::Ready
                        | toolhome_core::models::RuntimeStatus::Disabled
                        | toolhome_core::models::RuntimeStatus::Unknown
                )
            })
        })
        .count();
    let endpoints: serde_json::Map<String, serde_json::Value> = servers
        .iter()
        .map(|server| {
            (
                server.slug.clone(),
                serde_json::json!(state.config.mcp_endpoint(Some(&server.slug)).as_str()),
            )
        })
        .collect();
    Json(serde_json::json!({
        "servers": {
            "total": servers.len(),
            "enabled": servers.iter().filter(|server| server.enabled).count(),
            "remote": servers.iter().filter(|server| server.kind == toolhome_core::models::ServerKind::Remote).count(),
            "home": servers.iter().filter(|server| server.kind == toolhome_core::models::ServerKind::Home).count(),
            "node": servers.iter().filter(|server| server.kind == toolhome_core::models::ServerKind::Node).count(),
            "ready": states.iter().filter(|state| state.as_ref().is_some_and(|state| state.status == toolhome_core::models::RuntimeStatus::Ready)).count(),
            "unhealthy": unhealthy,
        },
        "clis": {"total": clis.len(), "enabled": clis.iter().filter(|cli| cli.enabled).count()},
        "credentials": credentials.len(),
        "accessKeys": state.store.count_api_keys(ApiKeyKind::Access).await.unwrap_or(0),
        "controlKeys": state.store.count_api_keys(ApiKeyKind::Control).await.unwrap_or(0),
        "ok": unhealthy == 0,
        "endpoints": {
            "aggregate": state.config.mcp_endpoint(None).as_str(),
            "individual": endpoints,
        },
    }))
    .into_response()
}

async fn events(State(state): State<AppState>, Query(params): Query<EventFilter>) -> Response {
    json(state.store.list_events(params).await)
}

#[derive(Debug, Deserialize)]
struct CallQuery {
    #[serde(default = "default_limit")]
    limit: i64,
    #[serde(default)]
    offset: i64,
}

fn default_limit() -> i64 {
    50
}

impl From<CallQuery> for toolhome_core::models::ToolCallFilter {
    fn from(query: CallQuery) -> Self {
        Self {
            limit: query.limit,
            offset: query.offset,
            ..Default::default()
        }
    }
}

async fn calls(State(state): State<AppState>, Query(query): Query<CallQuery>) -> Response {
    let filter: toolhome_core::models::ToolCallFilter = query.into();
    let items = match state.store.list_tool_calls(&filter).await {
        Ok(items) => items,
        Err(error) => return error_response(&error),
    };
    let total = match state.store.count_tool_calls(&filter).await {
        Ok(total) => total,
        Err(error) => return error_response(&error),
    };
    Json(serde_json::json!({"items": items, "total": total})).into_response()
}

async fn call_stats(State(state): State<AppState>, Query(query): Query<CallQuery>) -> Response {
    json(state.store.tool_call_stats(&query.into()).await)
}

async fn diagnostics(State(state): State<AppState>) -> Response {
    let servers = state.store.list_servers().await.unwrap_or_default();
    let clis = state.store.list_clis().await.unwrap_or_default();
    // One readiness rule for /readyz and this report so they cannot drift.
    let ok = readiness(&state).await;
    let mut server_rows = Vec::with_capacity(servers.len());
    for server in &servers {
        let runtime = state
            .store
            .get_runtime_state(&server.id)
            .await
            .ok()
            .flatten();
        let status = runtime
            .as_ref()
            .map(|runtime| runtime.status.as_str().to_string())
            .unwrap_or_else(|| "unknown".to_string());
        server_rows.push(serde_json::json!({
            "id": server.id,
            "slug": server.slug,
            "enabled": server.enabled,
            "status": status,
            "hasSnapshot": state.store.get_snapshot(&server.id).await.ok().flatten().is_some(),
        }));
    }
    let cli_rows: Vec<serde_json::Value> = clis
        .iter()
        .map(|cli| {
            serde_json::json!({
                "id": cli.id,
                "slug": cli.slug,
                "enabled": cli.enabled,
                "status": if cli.enabled { "configured" } else { "disabled" },
            })
        })
        .collect();
    Json(serde_json::json!({
        "ok": ok,
        "database": "ok",
        "servers": server_rows,
        "clis": cli_rows,
    }))
    .into_response()
}

async fn aggregate_endpoint(State(state): State<AppState>) -> Response {
    Json(serde_json::json!({
        "url": state.config.mcp_endpoint(None).as_str(),
        "authorization": {
            "type": "bearer",
            "credential": "MCP Access API Key or OAuth access token",
        },
    }))
    .into_response()
}

async fn list_clis(State(state): State<AppState>) -> Response {
    json(state.store.list_clis().await)
}

async fn create_cli(State(state): State<AppState>, Json(input): Json<CreateCliInput>) -> Response {
    match state.store.create_cli(input).await {
        Ok(record) => (StatusCode::CREATED, Json(record)).into_response(),
        Err(error) => error_response(&error),
    }
}

async fn get_cli(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    match state.store.get_cli(&id).await {
        Ok(Some(record)) => Json(record).into_response(),
        Ok(None) => error_response(&AppError::new(ErrorCode::CliNotFound, "CLI not found")),
        Err(error) => error_response(&error),
    }
}

async fn update_cli(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(input): Json<UpdateCliInput>,
) -> Response {
    json(state.store.update_cli(&id, input).await)
}

async fn delete_cli(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    match state.store.delete_cli(&id).await {
        Ok(()) => Json(serde_json::json!({"deleted": true})).into_response(),
        Err(error) => error_response(&error),
    }
}

#[derive(Debug, Deserialize)]
struct ExecInput {
    argv: Vec<String>,
    #[serde(default)]
    stdin: Option<String>,
}

async fn exec_cli_route(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(input): Json<ExecInput>,
) -> Response {
    let record = match state.store.get_cli(&id).await {
        Ok(Some(record)) => record,
        Ok(None) => return error_response(&AppError::new(ErrorCode::CliNotFound, "CLI not found")),
        Err(error) => return error_response(&error),
    };
    if !record.enabled {
        return error_response(&AppError::new(ErrorCode::CliNotFound, "CLI is disabled"));
    }
    match evaluate_allow_list(&input.argv, &record.allow_list) {
        toolhome_cliplane::AllowVerdict::Allow => {}
        toolhome_cliplane::AllowVerdict::Deny(reason) => {
            return error_response(&AppError::new(ErrorCode::Forbidden, reason));
        }
    }
    // Same launch path as the CLI plane: enforcement vars, credential bindings
    // and docker-mode container setup.
    let request = match cli_plane::build_exec_request(
        &state,
        &record,
        input.argv,
        input.stdin,
        record.timeout_ms,
        record.max_output_bytes,
    )
    .await
    {
        Ok(request) => request,
        Err(error) => return error_response(&error),
    };
    match exec_cli(request).await {
        Ok(outcome) => {
            let frames: Vec<String> = outcome
                .frames
                .iter()
                .map(toolhome_cliplane::ExecFrame::to_ndjson)
                .collect();
            (StatusCode::OK, frames.join("")).into_response()
        }
        Err(error) => error_response(&AppError::internal(error)),
    }
}

// ── CLI state volumes ─────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
struct StateQuery {
    volume: String,
}

fn state_volume_for(record: &toolhome_store::CliRecord, volume: &str) -> Result<String, Response> {
    toolhome_cliplane::declared_state_volume(record, volume).map_err(|error| error_response(&error))
}

/// `GET /api/v1/clis/{id}/state?volume=...`: reads one declared Docker volume
/// as a base64 tar archive.
async fn export_cli_state(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<StateQuery>,
) -> Response {
    let record = match state.store.get_cli(&id).await {
        Ok(Some(record)) => record,
        Ok(None) => return error_response(&AppError::new(ErrorCode::CliNotFound, "CLI not found")),
        Err(error) => return error_response(&error),
    };
    let volume = match state_volume_for(&record, &query.volume) {
        Ok(volume) => volume,
        Err(response) => return response,
    };
    let archive = match toolhome_cliplane::export_volume_archive(&volume).await {
        Ok(archive) => archive,
        Err(error) => return error_response(&error),
    };
    let bytes = archive.len();
    let _ = state
        .store
        .append_event(toolhome_core::models::NewEvent {
            level: toolhome_core::models::EventLevel::Info,
            event_type: "cli.state_exported".into(),
            server_id: None,
            message: format!("Exported the state of {} ({volume})", record.slug),
            detail: serde_json::json!({
                "plane": "cli",
                "slug": record.slug,
                "volume": volume,
                "bytes": bytes,
            }),
        })
        .await;
    Json(serde_json::json!({
        "volume": volume,
        "bytes": bytes,
        "archive": base64::engine::general_purpose::STANDARD.encode(archive),
    }))
    .into_response()
}

/// `POST /api/v1/clis/{id}/state?volume=...`: replaces one declared Docker
/// volume with the posted base64 tar archive.
async fn import_cli_state(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<StateQuery>,
    Json(body): Json<serde_json::Value>,
) -> Response {
    let record = match state.store.get_cli(&id).await {
        Ok(Some(record)) => record,
        Ok(None) => return error_response(&AppError::new(ErrorCode::CliNotFound, "CLI not found")),
        Err(error) => return error_response(&error),
    };
    let volume = match state_volume_for(&record, &query.volume) {
        Ok(volume) => volume,
        Err(response) => return response,
    };
    let encoded = match body.get("archive").and_then(Value::as_str) {
        Some(encoded) => encoded,
        None => {
            return error_response(&AppError::invalid(
                "Missing \"archive\" (a base64 tar of the volume)",
            ));
        }
    };
    let archive = match base64::engine::general_purpose::STANDARD.decode(encoded) {
        Ok(archive) => archive,
        Err(_) => {
            return error_response(&AppError::invalid("Invalid base64 archive payload"));
        }
    };
    let bytes = match toolhome_cliplane::import_volume_archive(&volume, &archive).await {
        Ok(bytes) => bytes,
        Err(error) => return error_response(&error),
    };
    let _ = state
        .store
        .append_event(toolhome_core::models::NewEvent {
            level: toolhome_core::models::EventLevel::Info,
            event_type: "cli.state_imported".into(),
            server_id: None,
            message: format!("Restored the state of {} ({volume})", record.slug),
            detail: serde_json::json!({
                "plane": "cli",
                "slug": record.slug,
                "volume": volume,
                "bytes": bytes,
            }),
        })
        .await;
    Json(serde_json::json!({"restored": true, "volume": volume, "bytes": bytes})).into_response()
}

/// rmcp returns a boxed body; axum handlers need `Body`.
async fn convert_response<B>(response: Response<B>) -> Response
where
    B: http_body::Body<Data = bytes::Bytes> + Send + 'static,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    let (parts, body) = response.into_parts();
    use http_body_util::BodyExt;
    let collected = body
        .collect()
        .await
        .map(|collected| collected.to_bytes())
        .unwrap_or_default();
    Response::from_parts(parts, Body::from(collected))
}

/// Response conversion for MCP endpoints: bodies are collected so the error
/// compat mapper can rewrite SDK wording before the response is returned.
async fn convert_mcp_response<B>(response: Response<B>) -> Response
where
    B: http_body::Body<Data = bytes::Bytes> + Send + 'static,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    let (parts, body) = response.into_parts();
    use http_body_util::BodyExt;
    let collected = body
        .collect()
        .await
        .map(|collected| collected.to_bytes())
        .unwrap_or_default();
    let mapped = compat_mcp_error_body(collected);
    Response::from_parts(parts, Body::from(mapped))
}

// ── Market endpoints ─────────────────────────────────────────────────────

async fn market_list(State(state): State<AppState>) -> Response {
    json(state.market.list().await)
}

async fn market_installations(State(state): State<AppState>) -> Response {
    json(state.market.installations().await)
}

async fn market_updates(State(state): State<AppState>) -> Response {
    json(state.market.updates().await)
}

async fn market_job(State(state): State<AppState>, Path(jobId): Path<String>) -> Response {
    json(state.market.get_job(&jobId).await)
}

#[derive(Debug, Deserialize)]
struct RegistryQuery {
    #[serde(default)]
    query: String,
    #[serde(default = "default_registry_limit")]
    limit: usize,
}

fn default_registry_limit() -> usize {
    20
}

#[derive(Debug, Deserialize)]
struct RegistryPreviewQuery {
    #[serde(default)]
    name: Option<String>,
}

async fn market_registry(Query(query): Query<RegistryQuery>) -> Response {
    // Read-only preview of the official MCP Registry: records are normalized
    // verbatim, and failures stay visible instead of fabricated entries.
    json(toolhome_market::registry::search(&query.query, query.limit as i64).await)
}

async fn market_registry_preview(Query(query): Query<RegistryPreviewQuery>) -> Response {
    let Some(name) = query.name.filter(|name| !name.is_empty()) else {
        return error_response(&AppError::invalid("A registry server name is required"));
    };
    json(toolhome_market::registry::preview(&name).await)
}

fn urlencoding(value: &str) -> String {
    value
        .bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (byte as char).to_string()
            }
            _ => format!("%{byte:02X}"),
        })
        .collect()
}

#[derive(Debug, Deserialize)]
struct MarketInstallInput {
    #[serde(default)]
    values: BTreeMap<String, String>,
}

async fn market_install(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(input): Json<MarketInstallInput>,
) -> Response {
    json(state.market.install(&id, input.values).await)
}

async fn market_uninstall(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    match state.market.uninstall(&id).await {
        Ok(()) => Json(serde_json::json!({"uninstalled": true})).into_response(),
        Err(error) => error_response(&error),
    }
}

async fn market_update(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    // A version pin change is an uninstall followed by a fresh install.
    if state.market.uninstall(&id).await.is_err() {
        return error_response(&AppError::not_found("Not installed"));
    }
    json(state.market.install(&id, BTreeMap::new()).await)
}

async fn get_secure_action(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    json(state.store.get_secure_action(&id).await)
}

#[derive(Debug, Deserialize)]
struct CompleteActionInput {
    #[serde(flatten)]
    values: serde_json::Map<String, serde_json::Value>,
}

async fn complete_secure_action(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(input): Json<CompleteActionInput>,
) -> Response {
    json(
        state
            .store
            .complete_secure_action(&id, &serde_json::Value::Object(input.values))
            .await,
    )
}

/// Converts a harness config file into ToolHome servers. This is the same
/// logical shape across JSON and TOML files: a map of named entries holding
/// either `command`/`args`/`env` or `url`/`headers`.
fn parse_harness(
    text: &str,
    format: &str,
    key: &str,
    node_id: Option<&str>,
) -> Result<Vec<(String, CreateServerInput)>, AppError> {
    let root: serde_json::Value = if format == "toml" {
        toml::from_str::<toml::Value>(text)
            .map_err(|error| {
                AppError::new(ErrorCode::InvalidInput, format!("invalid TOML: {error}"))
            })?
            .to_string()
            .parse::<serde_json::Value>()
            .map_err(|error| AppError::new(ErrorCode::InvalidInput, error.to_string()))?
    } else {
        serde_json::from_str(text).map_err(|error| {
            AppError::new(ErrorCode::InvalidInput, format!("invalid JSON: {error}"))
        })?
    };
    let entries = root
        .get(key)
        .or_else(|| root.get("mcpServers"))
        .and_then(Value::as_object)
        .ok_or_else(|| AppError::new(ErrorCode::InvalidInput, "no mcpServers object found"))?;
    let mut result = Vec::new();
    for (name, value) in entries {
        let slug = name
            .to_lowercase()
            .chars()
            .map(|character| {
                if character.is_ascii_alphanumeric() {
                    character
                } else {
                    '-'
                }
            })
            .collect::<String>()
            .trim_matches('-')
            .to_string();
        if slug.is_empty() {
            continue;
        }
        let transport = if let Some(url) = value.get("url").and_then(Value::as_str) {
            let mut headers = BTreeMap::new();
            if let Some(object) = value.get("headers").and_then(Value::as_object) {
                for (header, header_value) in object {
                    if let Some(text) = header_value.as_str() {
                        headers.insert(header.clone(), text.to_string());
                    }
                }
            }
            Transport::StreamableHttp {
                url: url.to_string(),
                protocol_mode: ProtocolMode::Auto,
                allow_sse_fallback: false,
                headers,
            }
        } else if let Some(command) = value.get("command").and_then(Value::as_str) {
            let args: Vec<String> = value
                .get("args")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|item| item.as_str().map(ToOwned::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            let mut env = BTreeMap::new();
            if let Some(object) = value.get("env").and_then(Value::as_object) {
                for (variable, variable_value) in object {
                    if let Some(text) = variable_value.as_str() {
                        env.insert(variable.clone(), text.to_string());
                    }
                }
            }
            Transport::Stdio {
                command: command.to_string(),
                args,
                cwd: None,
                env,
                protocol_mode: ProtocolMode::Auto,
            }
        } else {
            continue;
        };
        result.push((
            name.clone(),
            CreateServerInput {
                slug,
                name: name.clone(),
                // An stdio entry placed on a node runs on that machine; without
                // a node label it is hosted here.
                kind: match (&transport, node_id) {
                    (Transport::Stdio { .. }, Some(_)) => ServerKind::Node,
                    (Transport::Stdio { .. }, None) => ServerKind::Home,
                    _ => ServerKind::Remote,
                },
                node_id: if matches!(transport, Transport::Stdio { .. }) {
                    node_id.map(ToOwned::to_owned)
                } else {
                    None
                },
                transport,
                credential_id: None,
                enabled: true,
                settings: Default::default(),
            },
        ));
    }
    Ok(result)
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct HarnessInput {
    text: String,
    #[serde(default = "default_json_format")]
    format: String,
    #[serde(default = "default_harness_key")]
    key: String,
    #[serde(default)]
    dry_run: bool,
    #[serde(default)]
    node_id: Option<String>,
    /// Update an existing server with the same slug instead of reporting a
    /// conflict.
    #[serde(default)]
    upsert: bool,
}

fn default_json_format() -> String {
    "json".to_string()
}
fn default_harness_key() -> String {
    "mcpServers".to_string()
}

async fn import_harness(
    State(state): State<AppState>,
    Json(input): Json<HarnessInput>,
) -> Response {
    let entries = match parse_harness(
        &input.text,
        &input.format,
        &input.key,
        input.node_id.as_deref(),
    ) {
        Ok(entries) => entries,
        Err(error) => return error_response(&error),
    };
    let mut report =
        serde_json::json!({"imported": 0, "skipped": 0, "dryRun": input.dry_run, "servers": []});
    for (name, candidate) in entries {
        if input.dry_run {
            report["servers"]
                .as_array_mut()
                .unwrap()
                .push(serde_json::json!({"name": name, "slug": candidate.slug}));
            continue;
        }
        let candidate_for_update = candidate.clone();
        let created = match state.store.create_server(candidate).await {
            Err(error) if input.upsert && error.code == ErrorCode::Conflict => {
                match state
                    .store
                    .get_server_by_slug(&candidate_for_update.slug)
                    .await
                {
                    // Kind is immutable: a placement change needs a new record,
                    // so that case stays a conflict instead of a silent move.
                    Ok(Some(existing)) if existing.kind == candidate_for_update.kind => {
                        state
                            .store
                            .update_server(
                                &existing.id,
                                toolhome_core::models::UpdateServerInput {
                                    name: Some(candidate_for_update.name.clone()),
                                    node_id: Some(candidate_for_update.node_id.clone()),
                                    transport: Some(candidate_for_update.transport.clone()),
                                    credential_id: None,
                                    enabled: None,
                                    settings: None,
                                },
                            )
                            .await
                    }
                    _ => Err(error),
                }
            }
            other => other,
        };
        match created {
            Ok(server) => {
                report["imported"] =
                    serde_json::json!(report["imported"].as_i64().unwrap_or(0) + 1);
                report["servers"]
                    .as_array_mut()
                    .unwrap()
                    .push(serde_json::json!({"name": name, "slug": server.slug}));
            }
            Err(_) => {
                report["skipped"] = serde_json::json!(report["skipped"].as_i64().unwrap_or(0) + 1);
            }
        }
    }
    Json(report).into_response()
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct MigrateInput {
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    harness: Option<String>,
    #[serde(default)]
    dry_run: bool,
}

async fn migrate_configuration(
    State(state): State<AppState>,
    Json(input): Json<MigrateInput>,
) -> Response {
    let Some(text) = input.text else {
        return error_response(&AppError::new(ErrorCode::InvalidInput, "text is required"));
    };
    let key = input.harness.unwrap_or_else(|| "mcpServers".to_string());
    let request = HarnessInput {
        text,
        format: default_json_format(),
        key,
        dry_run: input.dry_run,
        node_id: None,
        upsert: false,
    };
    import_harness(State(state), Json(request)).await
}

// ── OAuth endpoints ──────────────────────────────────────────────────────

async fn revoke_access_key(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    match state.store.revoke_api_key(&id, ApiKeyKind::Access).await {
        Ok(()) => Json(serde_json::json!({"revoked": true})).into_response(),
        Err(error) => error_response(&error),
    }
}

async fn revoke_control_key(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    match state.store.revoke_api_key(&id, ApiKeyKind::Control).await {
        Ok(()) => Json(serde_json::json!({"revoked": true})).into_response(),
        Err(error) => error_response(&error),
    }
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct AuthorizeInput {
    #[serde(default)]
    server_id: Option<String>,
    #[serde(default)]
    force: bool,
}

/// `POST /api/v1/credentials/{id}/authorize` — start (or short-circuit) the
/// upstream authorization-code flow.
async fn authorize_credential(
    State(state): State<AppState>,
    Path(id): Path<String>,
    body: Option<Json<AuthorizeInput>>,
) -> Response {
    let input = body.map(|Json(value)| value).unwrap_or_default();
    let service = toolhome_upstream::oauth::UpstreamOAuth::new(
        &state.store,
        state.config.public_url.clone(),
        state.config.oauth_url_client_id,
    );
    match service.begin(&id, input.server_id, input.force).await {
        Ok(toolhome_upstream::oauth::BeginOutcome::Authorized {
            credential,
            server_id,
            ..
        }) => {
            let connection = reload_upstream(&state, &server_id).await;
            Json(serde_json::json!({
                "status": "authorized",
                "credential": credential,
                "serverId": server_id,
                "connection": connection,
            }))
            .into_response()
        }
        Ok(toolhome_upstream::oauth::BeginOutcome::AuthorizationRequired {
            credential,
            server_id,
            authorization_url,
            callback_url,
            ..
        }) => {
            // A pending authorization cannot keep a live upstream connection.
            state.upstreams.disconnect(&server_id).await;
            Json(serde_json::json!({
                "status": "authorization-required",
                "credential": credential,
                "serverId": server_id,
                "authorizationUrl": authorization_url,
                "callbackUrl": callback_url,
            }))
            .into_response()
        }
        Err(error) => error_response(&error),
    }
}

/// Drops the pooled connection and reconnects, reporting what happened.
async fn reload_upstream(state: &AppState, server_id: &str) -> serde_json::Value {
    let server = match state.store.get_server(server_id).await {
        Ok(Some(server)) => server,
        _ => return serde_json::json!({"refreshed": false, "reason": "server-not-found"}),
    };
    state.upstreams.disconnect(server_id).await;
    if !server.enabled {
        return serde_json::json!({"refreshed": false, "reason": "server-disabled"});
    }
    match state.upstreams.refresh(&server).await {
        Ok(_) => serde_json::json!({"refreshed": true}),
        Err(error) => serde_json::json!({"refreshed": false, "reason": error.to_string()}),
    }
}

/// `GET /oauth/upstream/client/{id}` — the URL-based client metadata document.
async fn upstream_client_metadata(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Response {
    let service = toolhome_upstream::oauth::UpstreamOAuth::new(
        &state.store,
        state.config.public_url.clone(),
        state.config.oauth_url_client_id,
    );
    match service.client_metadata(&id).await {
        Ok(metadata) => (
            [
                (axum::http::header::CONTENT_TYPE, "application/json"),
                (axum::http::header::CACHE_CONTROL, "public, max-age=300"),
            ],
            Json(metadata).to_string(),
        )
            .into_response(),
        Err(_) => (
            StatusCode::NOT_FOUND,
            [
                (axum::http::header::CONTENT_TYPE, "application/json"),
                (axum::http::header::CACHE_CONTROL, "no-store"),
            ],
            serde_json::json!({"error": "client_metadata_not_found"}).to_string(),
        )
            .into_response(),
    }
}

/// `GET /oauth/upstream/callback/{id}` — completes the authorization.
async fn upstream_callback(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(params): Query<std::collections::HashMap<String, String>>,
) -> Response {
    if params.contains_key("error") {
        return html_page(
            "Authorization was not completed",
            "Return to ToolHome and start the authorization flow again.",
            StatusCode::BAD_REQUEST,
        );
    }
    let (Some(code), Some(state_token)) = (params.get("code"), params.get("state")) else {
        return html_page(
            "Invalid authorization callback",
            "The callback is missing required parameters. Return to ToolHome and try again.",
            StatusCode::BAD_REQUEST,
        );
    };
    let service = toolhome_upstream::oauth::UpstreamOAuth::new(
        &state.store,
        state.config.public_url.clone(),
        state.config.oauth_url_client_id,
    );
    match service
        .callback(
            &id,
            code,
            state_token,
            params.get("iss").map(String::as_str),
        )
        .await
    {
        Ok(result) => {
            let server_id = result["server"]["id"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            let name = result["server"]["name"]
                .as_str()
                .unwrap_or("The server")
                .to_string();
            let _ = reload_upstream(&state, &server_id).await;
            html_page(
                "Authorization complete",
                &format!("{name} is connected. You can close this window."),
                StatusCode::OK,
            )
        }
        Err(error) => {
            tracing::warn!("upstream OAuth callback failed: {}", error.message);
            html_page(
                "Authorization failed",
                "The authorization response could not be verified. Return to ToolHome and try again.",
                StatusCode::BAD_REQUEST,
            )
        }
    }
}

/// The browser-facing result page: dark-mode aware, no scripts, no framing.
fn html_page(title: &str, message: &str, status: StatusCode) -> Response {
    let title = escape_html(title);
    let message = escape_html(message);
    let body = format!(
        r#"<!doctype html>
<html lang="en">
  <head>
    <meta charset="utf-8">
    <meta name="viewport" content="width=device-width, initial-scale=1">
    <title>{title} · ToolHome</title>
    <style>
      :root {{ color-scheme: light dark; font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif; }}
      * {{ box-sizing: border-box; }}
      body {{ margin: 0; min-height: 100vh; display: grid; place-items: center; background: #f5f5f2; color: #171714; }}
      main {{ width: min(520px, calc(100vw - 40px)); padding: 40px; border: 1px solid #d9d9d2; border-radius: 18px; background: #fff; }}
      p:first-child {{ margin: 0 0 24px; color: #6e6e67; font: 600 12px/1 ui-monospace, SFMono-Regular, monospace; letter-spacing: .12em; text-transform: uppercase; }}
      h1 {{ margin: 0 0 12px; font-size: 28px; letter-spacing: -.03em; }}
      p:last-child {{ margin: 0; color: #62625c; line-height: 1.6; }}
      @media (prefers-color-scheme: dark) {{
        body {{ background: #11110f; color: #f3f3ee; }}
        main {{ background: #191917; border-color: #34342f; }}
        p:first-child, p:last-child {{ color: #aaa99f; }}
      }}
    </style>
  </head>
  <body><main><p>ToolHome</p><h1>{title}</h1><p>{message}</p></main></body>
</html>"#
    );
    (
        status,
        [
            (
                axum::http::header::CONTENT_TYPE,
                "text/html; charset=utf-8",
            ),
            (axum::http::header::CACHE_CONTROL, "no-store"),
            (
                axum::http::header::CONTENT_SECURITY_POLICY,
                "default-src 'none'; style-src 'unsafe-inline'; frame-ancestors 'none'; base-uri 'none'",
            ),
        ],
        body,
    )
        .into_response()
}

fn escape_html(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#039;")
}

#[derive(Debug, Deserialize)]
struct CallbackQuery {
    code: String,
    state: String,
}

async fn oauth_callback(
    State(state): State<AppState>,
    Query(query): Query<CallbackQuery>,
) -> Response {
    // A browser redirect lands here; the code is then exchanged at the token
    // endpoint. Returning it makes the registered redirect_uri fully usable.
    Json(serde_json::json!({
        "code": query.code,
        "state": query.state,
        "tokenEndpoint": format!("{}oauth/token", state.config.public_url),
    }))
    .into_response()
}

async fn oauth_metadata(State(state): State<AppState>) -> Response {
    Json(state.oauth.authorization_server_metadata()).into_response()
}

#[derive(Debug, Deserialize)]
struct ResourceQuery {
    #[serde(default)]
    resource: Option<String>,
}

async fn oauth_resource(
    State(state): State<AppState>,
    Query(query): Query<ResourceQuery>,
) -> Response {
    let slug = query.resource.and_then(|value| {
        value
            .strip_prefix(&format!("{}mcp/", state.config.public_url))
            .map(ToOwned::to_owned)
    });
    Json(state.oauth.resource_metadata(slug.as_deref())).into_response()
}

async fn oauth_resource_slug(State(state): State<AppState>, Path(slug): Path<String>) -> Response {
    match state.store.get_server_by_slug(&slug).await {
        Ok(Some(_)) => Json(state.oauth.resource_metadata(Some(&slug))).into_response(),
        Ok(None) => error_response(&AppError::new(
            ErrorCode::ServerNotFound,
            "Server not found",
        )),
        Err(error) => error_response(&error),
    }
}

/// Unknown routes answer with the same plain-text body as the TypeScript
/// server instead of an empty 404.
pub(crate) async fn not_found() -> Response {
    (StatusCode::NOT_FOUND, "404 Not Found").into_response()
}

#[derive(Debug, Deserialize)]
struct RegisterInput {
    #[serde(default, rename = "redirect_uris")]
    redirect_uris: Vec<String>,
    #[serde(default, rename = "client_name")]
    client_name: Option<String>,
}

async fn oauth_register(
    State(state): State<AppState>,
    Json(input): Json<RegisterInput>,
) -> Response {
    let client = state.oauth.register(input.redirect_uris, input.client_name);
    Json(serde_json::json!({
        "client_id": client.client_id,
        "redirect_uris": client.redirect_uris,
        "client_name": client.client_name,
        "token_endpoint_auth_method": "none",
        "grant_types": ["authorization_code", "refresh_token"],
        "response_types": ["code"],
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
struct AuthorizeQuery {
    client_id: String,
    redirect_uri: String,
    response_type: String,
    code_challenge: String,
    #[serde(default)]
    code_challenge_method: Option<String>,
    resource: String,
    state: String,
}

async fn oauth_authorize(
    State(state): State<AppState>,
    Query(query): Query<AuthorizeQuery>,
) -> Response {
    if query.response_type != "code" {
        return error_response(&AppError::new(
            ErrorCode::InvalidInput,
            "unsupported response_type",
        ));
    }
    if query.code_challenge_method.as_deref().unwrap_or("S256") != "S256" {
        return error_response(&AppError::new(
            ErrorCode::InvalidInput,
            "unsupported code_challenge_method",
        ));
    }
    match state
        .oauth
        .begin_authorization(
            &query.client_id,
            &query.redirect_uri,
            &query.code_challenge,
            &query.resource,
            &query.state,
        )
        .await
    {
        Ok(url) => axum::response::Redirect::temporary(&url).into_response(),
        Err(error) => error_response(&error),
    }
}

#[derive(Debug, Deserialize)]
struct ApproveInput {
    state: String,
}

async fn oauth_approve(State(state): State<AppState>, Json(input): Json<ApproveInput>) -> Response {
    json(
        state
            .oauth
            .approve(&input.state)
            .await
            .map(|code| serde_json::json!({"code": code})),
    )
}

#[derive(Debug, Deserialize)]
struct TokenInput {
    #[serde(default)]
    grant_type: String,
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    client_id: Option<String>,
    #[serde(default)]
    code_verifier: Option<String>,
}

async fn oauth_token(State(state): State<AppState>, Json(input): Json<TokenInput>) -> Response {
    match input.grant_type.as_str() {
        "authorization_code" => {
            let code = input.code.unwrap_or_default();
            let client_id = input.client_id.unwrap_or_default();
            let verifier = input.code_verifier.unwrap_or_default();
            json(state.oauth.exchange(&code, &client_id, &verifier).await)
        }
        "refresh_token" => json(state.oauth.refresh(&input.code.unwrap_or_default())),
        _ => error_response(&AppError::new(
            ErrorCode::InvalidInput,
            "unsupported grant_type",
        )),
    }
}

// ── Extended server / credential / config endpoints ──────────────────────

async fn test_server(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    let server = match state.store.get_server(&id).await {
        Ok(Some(server)) => server,
        Ok(None) => {
            return error_response(&AppError::new(
                ErrorCode::ServerNotFound,
                "Server not found",
            ));
        }
        Err(error) => return error_response(&error),
    };
    json(state.upstreams.refresh(&server).await.map(|snapshot| {
        serde_json::json!({
            "ok": true,
            "protocolVersion": snapshot.protocol_version,
            "tools": snapshot.tools.len(),
        })
    }))
}

async fn restart_server(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    let server = match state.store.get_server(&id).await {
        Ok(Some(server)) => server,
        Ok(None) => {
            return error_response(&AppError::new(
                ErrorCode::ServerNotFound,
                "Server not found",
            ));
        }
        Err(error) => return error_response(&error),
    };
    state.upstreams.disconnect(&id).await;
    json(
        state
            .upstreams
            .refresh(&server)
            .await
            .map(|snapshot| serde_json::json!({"restarted": true, "tools": snapshot.tools.len()})),
    )
}

async fn runtime(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    let server = match state.store.get_server(&id).await {
        Ok(Some(server)) => server,
        Ok(None) => {
            return error_response(&AppError::new(
                ErrorCode::ServerNotFound,
                "Server not found",
            ));
        }
        Err(error) => return error_response(&error),
    };
    if !matches!(
        server.transport,
        toolhome_core::models::Transport::Stdio { .. }
    ) {
        return error_response(&AppError::new(
            ErrorCode::ServerHasNoLocalRuntime,
            format!("Server {} is remote and runs no local process", server.slug),
        ));
    }
    let mut credential_env: std::collections::BTreeMap<String, String> =
        std::collections::BTreeMap::new();
    if let Some(credential_id) = &server.credential_id {
        if let Ok(Some(payload)) = state.store.get_credential_payload(credential_id).await {
            if let toolhome_core::models::CredentialPayload::Env { variables } = payload.payload {
                credential_env = variables;
            }
        }
    }
    // Audited per read: only the variable names are recorded, never the values.
    let _ = state
        .store
        .append_event(toolhome_core::models::NewEvent {
            level: toolhome_core::models::EventLevel::Info,
            event_type: "server.runtime_read".into(),
            server_id: Some(server.id.clone()),
            message: format!("Materialized launch environment for {}", server.slug),
            detail: serde_json::json!({
                "kind": server.kind,
                "nodeId": server.node_id,
                "credentialEnvKeys": credential_env.keys().collect::<Vec<_>>(),
            }),
        })
        .await;
    Json(serde_json::json!({
        "serverId": server.id,
        "slug": server.slug,
        "kind": server.kind,
        "nodeId": server.node_id,
        "transport": server.transport,
        "credentialEnv": credential_env,
    }))
    .into_response()
}

async fn status(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    let server = match state.store.get_server(&id).await {
        Ok(Some(server)) => server,
        Ok(None) => {
            return error_response(&AppError::new(
                ErrorCode::ServerNotFound,
                "Server not found",
            ));
        }
        Err(error) => return error_response(&error),
    };
    let runtime = state.store.get_runtime_state(&id).await.unwrap_or(None);
    let snapshot = state.store.get_snapshot(&id).await.unwrap_or(None);
    Json(serde_json::json!({
        "server": server_view_with_node_report(&state, &server, false).await,
        "runtime": runtime,
        "snapshot": snapshot,
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
struct LogsQuery {
    #[serde(default = "default_limit")]
    limit: i64,
}

async fn logs(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<LogsQuery>,
) -> Response {
    json(
        state
            .store
            .list_events(EventFilter {
                server_id: Some(id),
                limit: query.limit,
                ..Default::default()
            })
            .await,
    )
}

async fn endpoint(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    let server = match state.store.get_server(&id).await {
        Ok(Some(server)) => server,
        Ok(None) => {
            return error_response(&AppError::new(
                ErrorCode::ServerNotFound,
                "Server not found",
            ));
        }
        Err(error) => return error_response(&error),
    };
    Json(serde_json::json!({
        "aggregateUrl": state.config.mcp_endpoint(None).as_str(),
        "individualUrl": state.config.mcp_endpoint(Some(&server.slug)).as_str(),
        "authorization": {
            "type": "bearer",
            "credential": "MCP Access API Key or OAuth access token",
        },
    }))
    .into_response()
}

async fn projection(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    match projection_view(&state, &id).await {
        Ok(value) => Json(value).into_response(),
        Err(error) => error_response(&error),
    }
}

/// The console's projection view: default visibility, the explicit override
/// map, and every snapshot tool with its effective visibility.
async fn projection_view(state: &AppState, id: &str) -> Result<serde_json::Value, AppError> {
    if state.store.get_server(id).await?.is_none() {
        return Err(AppError::new(ErrorCode::ServerNotFound, "Server not found"));
    }
    let default_visibility = state.store.get_server_projection(id).await?;
    let mut overrides = serde_json::Map::new();
    for (tool, visibility) in state.store.list_tool_projections(id).await? {
        if visibility != toolhome_core::models::OverrideVisibility::Inherit {
            overrides.insert(
                tool,
                serde_json::Value::String(visibility.as_str().to_string()),
            );
        }
    }
    let tools = state
        .store
        .get_snapshot(id)
        .await?
        .map(|snapshot| {
            snapshot
                .tools
                .iter()
                .map(|tool| {
                    let override_visibility = overrides
                        .get(tool.name.as_ref())
                        .and_then(|value| value.as_str());
                    let visible = match override_visibility {
                        Some(value) => value == "visible",
                        None => {
                            default_visibility != Some(toolhome_core::models::Visibility::Hidden)
                        }
                    };
                    serde_json::json!({
                        "name": tool.name,
                        "description": tool.description.clone().unwrap_or_default(),
                        "visible": visible,
                    })
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    Ok(serde_json::json!({
        "serverId": id,
        "defaultVisibility": default_visibility.map(|value| value.as_str()).unwrap_or("visible"),
        "overrides": overrides,
        "tools": tools,
    }))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProjectionInput {
    #[serde(default)]
    default_visibility: Option<toolhome_core::models::Visibility>,
    #[serde(default)]
    overrides: Vec<ProjectionOverride>,
}

#[derive(Debug, Deserialize)]
struct ProjectionOverride {
    tool: String,
    visibility: toolhome_core::models::OverrideVisibility,
}

async fn set_projection(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(input): Json<ProjectionInput>,
) -> Response {
    if let Some(visibility) = input.default_visibility {
        if let Err(error) = state.store.set_server_projection(&id, visibility).await {
            return error_response(&error);
        }
    }
    for override_ in input.overrides {
        if let Err(error) = state
            .store
            .set_tool_projection(&id, &override_.tool, override_.visibility)
            .await
        {
            return error_response(&error);
        }
    }
    json(Ok(serde_json::json!({"updated": true})))
}

#[derive(Debug, Deserialize)]
struct SeriesQuery {
    #[serde(default = "default_bucket")]
    bucket: String,
    #[serde(default)]
    from: Option<String>,
    #[serde(default)]
    to: Option<String>,
}

fn default_bucket() -> String {
    "1h".to_string()
}

async fn call_series(State(state): State<AppState>, Query(query): Query<SeriesQuery>) -> Response {
    let seconds = toolhome_core::models::parse_bucket_seconds(&query.bucket) as i64;
    let now = chrono::Utc::now();
    let from = query
        .from
        .as_deref()
        .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
        .map(|value| value.with_timezone(&chrono::Utc))
        .unwrap_or_else(|| now - chrono::Duration::hours(24));
    let to = query
        .to
        .as_deref()
        .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
        .map(|value| value.with_timezone(&chrono::Utc))
        .unwrap_or(now);
    let buckets = match state.store.tool_call_series(seconds).await {
        Ok(buckets) => buckets,
        Err(error) => return error_response(&error),
    };
    let by_bucket: std::collections::HashMap<i64, (i64, i64)> = buckets
        .iter()
        .filter_map(|item| {
            let bucket = item["bucket"].as_i64()?;
            let total = item["total"].as_i64().unwrap_or(0);
            let success = item["success"].as_i64().unwrap_or(0);
            Some((bucket, (total, success)))
        })
        .collect();
    let start = from.timestamp().div_euclid(seconds);
    let end = to.timestamp().div_euclid(seconds);
    let mut points = Vec::new();
    let mut bucket = start;
    while bucket <= end {
        let (total, success) = by_bucket.get(&bucket).copied().unwrap_or((0, 0));
        let timestamp = chrono::DateTime::from_timestamp(bucket * seconds, 0)
            .unwrap_or_else(|| chrono::DateTime::from_timestamp(0, 0).unwrap());
        points.push(serde_json::json!({
            "bucket": timestamp.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            "total": total,
            "success": success,
            "error": total - success,
        }));
        bucket += 1;
    }
    Json(serde_json::json!({"bucketSeconds": seconds, "points": points})).into_response()
}

async fn test_credential(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    match state.store.get_credential_payload(&id).await {
        Ok(Some(stored)) => {
            let expired = match &stored.payload {
                toolhome_core::models::CredentialPayload::OAuth(oauth) => oauth
                    .expires_at
                    .is_some_and(|expiry| expiry <= chrono::Utc::now()),
                _ => false,
            };
            Json(serde_json::json!({
                "ok": !expired,
                "type": stored.payload.kind().as_str(),
                "expired": expired,
            }))
            .into_response()
        }
        Ok(None) => error_response(&AppError::new(
            ErrorCode::CredentialNotFound,
            "Credential not found",
        )),
        Err(error) => error_response(&error),
    }
}

async fn revoke_credential(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    let service = toolhome_upstream::oauth::UpstreamOAuth::new(
        &state.store,
        state.config.public_url.clone(),
        state.config.oauth_url_client_id,
    );
    match service.revoke(&id).await {
        Ok(result) => {
            if let Some(server_id) = result["credential"]["id"].as_str() {
                let _ = server_id;
            }
            Json(result).into_response()
        }
        Err(error) => error_response(&error),
    }
}

async fn reset_oauth_registration(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Response {
    let service = toolhome_upstream::oauth::UpstreamOAuth::new(
        &state.store,
        state.config.public_url.clone(),
        state.config.oauth_url_client_id,
    );
    match service.reset_registration(&id).await {
        Ok(result) => Json(result).into_response(),
        Err(error) => error_response(&error),
    }
}

#[derive(Debug, Deserialize)]
struct NodeReportBody {
    servers: Vec<toolhome_store::NodeReportInput>,
}

async fn node_report(
    State(state): State<AppState>,
    Path(nodeId): Path<String>,
    Json(body): Json<NodeReportBody>,
) -> Response {
    json(state.store.save_node_reports(&nodeId, &body.servers).await)
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExportQuery {
    #[serde(default)]
    include_secrets: bool,
}

async fn export_config(
    State(state): State<AppState>,
    Query(query): Query<ExportQuery>,
) -> Response {
    json(state.store.export_config(query.include_secrets).await)
}

#[derive(Debug, Deserialize)]
struct ImportBody {
    #[serde(default)]
    servers: Vec<CreateServerInput>,
    #[serde(default)]
    credentials: Vec<CreateCredentialInput>,
    #[serde(default)]
    dry_run: bool,
}

async fn import_config(State(state): State<AppState>, Json(body): Json<ImportBody>) -> Response {
    let mut report =
        serde_json::json!({"credentials": 0, "servers": 0, "skipped": 0, "dryRun": body.dry_run});
    let mut ids: std::collections::BTreeMap<String, String> = std::collections::BTreeMap::new();
    for credential in &body.credentials {
        if body.dry_run {
            continue;
        }
        match state.store.create_credential(credential.clone()).await {
            Ok(record) => {
                ids.insert(record.name, record.id);
                report["credentials"] =
                    serde_json::json!(report["credentials"].as_i64().unwrap_or(0) + 1);
            }
            Err(_) => {
                report["skipped"] = serde_json::json!(report["skipped"].as_i64().unwrap_or(0) + 1);
            }
        }
    }
    for mut server in body.servers {
        if let Some(old) = server.credential_id.as_deref() {
            if let Some(new) = ids.get(old) {
                server.credential_id = Some(new.clone());
            }
        }
        if body.dry_run {
            continue;
        }
        match state.store.create_server(server).await {
            Ok(_) => {
                report["servers"] = serde_json::json!(report["servers"].as_i64().unwrap_or(0) + 1);
            }
            Err(_) => {
                report["skipped"] = serde_json::json!(report["skipped"].as_i64().unwrap_or(0) + 1);
            }
        }
    }
    Json(report).into_response()
}

// ── error helpers ─────────────────────────────────────────────────────────

fn json<T: serde::Serialize>(value: Result<T, AppError>) -> Response {
    match value {
        Ok(value) => Json(value).into_response(),
        Err(error) => error_response(&error),
    }
}

pub fn error_response(error: &AppError) -> Response {
    let mut response = (
        StatusCode::from_u16(error.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
        Json(ErrorBody::from(error)),
    )
        .into_response();
    if error.status == 401 {
        response.headers_mut().insert(
            axum::http::header::WWW_AUTHENTICATE,
            "Bearer realm=\"toolhome-control\""
                .parse()
                .expect("valid header"),
        );
    }
    response
}
