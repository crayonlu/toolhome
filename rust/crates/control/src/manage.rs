//! Management MCP: a small MCP surface over the control plane, so an agent can
//! inspect and manage a ToolHome instance without using the REST API directly.

use axum::Json;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};

use crate::AppState;

fn tool(name: &str, description: &str, properties: Value) -> Value {
    json!({
        "name": name,
        "description": description,
        "inputSchema": {
            "type": "object",
            "properties": properties,
            "additionalProperties": false
        }
    })
}

fn tools() -> Vec<Value> {
    vec![
        tool(
            "home_status",
            "Overview of this ToolHome instance",
            json!({}),
        ),
        tool("server_list", "List configured MCP servers", json!({})),
        tool(
            "server_get",
            "Get one server by id",
            json!({"id": {"type": "string"}}),
        ),
        tool(
            "tool_list",
            "List tools exposed by a server slug",
            json!({"slug": {"type": "string"}}),
        ),
        tool(
            "calls_query",
            "Recent tool-call records",
            json!({"limit": {"type": "integer"}}),
        ),
        tool(
            "server_set_enabled",
            "Enable or disable a server",
            json!({"id": {"type": "string"}, "enabled": {"type": "boolean"}}),
        ),
        tool(
            "server_refresh",
            "Refresh a server's capability snapshot",
            json!({"id": {"type": "string"}}),
        ),
        tool(
            "server_restart",
            "Restart a server's upstream connection",
            json!({"id": {"type": "string"}}),
        ),
        tool(
            "market_search",
            "Search the curated Market catalog",
            json!({"query": {"type": "string"}}),
        ),
        tool(
            "market_install",
            "Install a Market entry",
            json!({"id": {"type": "string"}}),
        ),
        tool(
            "tool_set_visibility",
            "Hide or show one tool on the aggregate endpoint",
            json!({
                "serverId": {"type": "string"},
                "tool": {"type": "string"},
                "visibility": {"type": "string", "enum": ["inherit", "visible", "hidden"]}
            }),
        ),
    ]
}

fn text_result(text: String, is_error: bool) -> Value {
    json!({
        "resultType": "complete",
        "content": [{"type": "text", "text": text}],
        "isError": is_error,
    })
}

async fn call_tool(state: &AppState, name: &str, arguments: &Map<String, Value>) -> Value {
    let result = match name {
        "home_status" => state.store.list_servers().await.map(|servers| {
            json!({
                "servers": servers.len(),
                "enabled": servers.iter().filter(|server| server.enabled).count(),
            })
        }),
        "server_list" => state
            .store
            .list_servers()
            .await
            .map(|servers| json!(servers)),
        "server_get" => {
            let id = arguments.get("id").and_then(Value::as_str).unwrap_or("");
            state.store.get_server(id).await.map(|server| json!(server))
        }
        "tool_list" => {
            let slug = arguments.get("slug").and_then(Value::as_str).unwrap_or("");
            match state.store.get_server_by_slug(slug).await {
                Ok(Some(server)) => state.store.get_snapshot(&server.id).await.map(|snapshot| {
                    json!(snapshot.map(|s| (*s).tools.clone()).unwrap_or_default())
                }),
                Ok(None) => Err(toolhome_core::error::AppError::not_found("Unknown server")),
                Err(error) => Err(error),
            }
        }
        "calls_query" => {
            let limit = arguments.get("limit").and_then(Value::as_i64).unwrap_or(50);
            state
                .store
                .list_tool_calls(&toolhome_core::models::ToolCallFilter {
                    limit,
                    ..Default::default()
                })
                .await
                .map(|calls| json!(calls))
        }
        "server_set_enabled" => {
            let id = arguments.get("id").and_then(Value::as_str).unwrap_or("");
            let enabled = arguments
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let mut input = toolhome_core::models::UpdateServerInput::default();
            input.enabled = Some(enabled);
            state
                .store
                .update_server(id, input)
                .await
                .map(|server| json!(server))
        }
        "server_refresh" | "server_restart" => {
            let id = arguments.get("id").and_then(Value::as_str).unwrap_or("");
            match state.store.get_server(id).await {
                Ok(Some(server)) => state
                    .upstreams
                    .refresh(&server)
                    .await
                    .map(|snapshot| json!({"tools": snapshot.tools.len()})),
                Ok(None) => Err(toolhome_core::error::AppError::not_found("Unknown server")),
                Err(error) => Err(error),
            }
        }
        "market_search" => {
            let query = arguments.get("query").and_then(Value::as_str).unwrap_or("");
            let catalog = state.market.list().await.unwrap_or_default();
            let found: Vec<Value> = catalog
                .into_iter()
                .filter(|entry| {
                    query.is_empty()
                        || entry["id"].as_str().unwrap_or("").contains(query)
                        || entry["name"]
                            .as_str()
                            .unwrap_or("")
                            .to_lowercase()
                            .contains(&query.to_lowercase())
                })
                .collect();
            Ok(json!(found))
        }
        "market_install" => {
            let id = arguments.get("id").and_then(Value::as_str).unwrap_or("");
            state
                .market
                .install(id, Default::default())
                .await
                .map(|job| json!(job))
        }
        "tool_set_visibility" => {
            let server_id = arguments
                .get("serverId")
                .and_then(Value::as_str)
                .unwrap_or("");
            let tool = arguments.get("tool").and_then(Value::as_str).unwrap_or("");
            let visibility = arguments
                .get("visibility")
                .and_then(Value::as_str)
                .and_then(toolhome_core::models::OverrideVisibility::parse)
                .unwrap_or(toolhome_core::models::OverrideVisibility::Inherit);
            state
                .store
                .set_tool_projection(server_id, tool, visibility)
                .await
                .map(|_| json!({"updated": true}))
        }
        other => Err(toolhome_core::error::AppError::new(
            toolhome_core::error::ErrorCode::UnknownTool,
            format!("Unknown management tool: {other}"),
        )),
    };
    match result {
        Ok(value) => text_result(
            serde_json::to_string(&value).unwrap_or_else(|_| "null".to_string()),
            false,
        ),
        Err(error) => text_result(error.message, true),
    }
}

pub async fn serve(
    State(state): State<AppState>,
    headers: HeaderMap,
    request: Request,
) -> Response {
    if request.method() != Method::POST {
        return (StatusCode::METHOD_NOT_ALLOWED, "POST required").into_response();
    }
    let secret = headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "));
    let Some(secret) = secret else {
        return (StatusCode::UNAUTHORIZED, "Control credential required").into_response();
    };
    let digest = state.hasher.digest(secret);
    let key = match state
        .store
        .get_api_key_by_digest(toolhome_core::models::ApiKeyKind::Control, &digest)
        .await
    {
        Ok(Some(key)) if key.record.revoked_at.is_none() => key.record,
        _ => return (StatusCode::UNAUTHORIZED, "Control credential required").into_response(),
    };
    if key.scope != Some(toolhome_core::models::ControlScope::Admin) {
        return (StatusCode::FORBIDDEN, "Admin scope required").into_response();
    }

    let bytes = axum::body::to_bytes(request.into_body(), 4 * 1024 * 1024)
        .await
        .unwrap_or_default();
    let body: Value = match serde_json::from_slice(&bytes) {
        Ok(body) => body,
        Err(error) => {
            return Json(json!({
                "jsonrpc": "2.0", "id": null,
                "error": {"code": -32700, "message": error.to_string()}
            }))
            .into_response();
        }
    };
    let id = body.get("id").cloned().unwrap_or(Value::Null);
    let method = body.get("method").and_then(Value::as_str).unwrap_or("");
    // The management plane is modern-only: it has no initialize lifecycle, and
    // every call must name its protocol version in the per-request envelope.
    if method == "initialize" {
        let requested = body
            .get("params")
            .and_then(|params| params.get("protocolVersion"))
            .and_then(Value::as_str)
            .unwrap_or("");
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {
                    "code": -32022,
                    "message": format!("Unsupported protocol version: {requested}"),
                    "data": {"supported": ["2026-07-28"], "requested": requested},
                }
            })),
        )
            .into_response();
    }
    let names_version = body
        .get("params")
        .and_then(|params| params.get("_meta"))
        .and_then(|meta| meta.get("io.modelcontextprotocol/protocolVersion"))
        .and_then(Value::as_str)
        .is_some();
    if !names_version {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {
                    "code": -32022,
                    "message": "Unsupported protocol version: the request did not name a protocol version",
                    "data": {"supported": ["2026-07-28"]},
                }
            })),
        )
            .into_response();
    }
    let result = match method {
        "tools/list" => json!({"tools": tools()}),
        "tools/call" => {
            let name = body
                .get("params")
                .and_then(|params| params.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let arguments = body
                .get("params")
                .and_then(|params| params.get("arguments"))
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            call_tool(&state, name, &arguments).await
        }
        other => {
            return Json(json!({
                "jsonrpc": "2.0", "id": id,
                "error": {"code": -32601, "message": format!("Method not found: {other}")}
            }))
            .into_response();
        }
    };
    Json(json!({"jsonrpc": "2.0", "id": id, "result": result})).into_response()
}
