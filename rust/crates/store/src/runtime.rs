//! Runtime state and node reports: what a host knows about a server, and what
//! the machine running a node-hosted server reports back.

use sqlx::Row;

use toolhome_core::error::AppError;
use toolhome_core::models::{EventLevel, NodeReport, RuntimeState, RuntimeStatus, new_id, now};

use crate::servers::db_error;
use crate::{SqliteStore, parse_iso, time};

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeReportInput {
    pub slug: String,
    pub status: RuntimeStatus,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub probe_ok: Option<bool>,
    #[serde(default)]
    pub probe_detail: Option<String>,
    #[serde(default)]
    pub tools: Option<i64>,
}

impl SqliteStore {
    pub async fn get_runtime_state(
        &self,
        server_id: &str,
    ) -> Result<Option<RuntimeState>, AppError> {
        let row = sqlx::query("SELECT * FROM runtime_states WHERE server_id = ?")
            .bind(server_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(db_error)?;
        row.as_ref().map(parse_runtime).transpose()
    }

    pub async fn save_runtime_state(&self, state: &RuntimeState) -> Result<RuntimeState, AppError> {
        sqlx::query(
            "INSERT INTO runtime_states
             (server_id, status, protocol_version, protocol_era, process_id, restart_count,
              last_success_at, last_error, updated_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(server_id) DO UPDATE SET
               status = excluded.status,
               protocol_version = excluded.protocol_version,
               protocol_era = excluded.protocol_era,
               process_id = excluded.process_id,
               restart_count = excluded.restart_count,
               last_success_at = excluded.last_success_at,
               last_error = excluded.last_error,
               updated_at = excluded.updated_at",
        )
        .bind(&state.server_id)
        .bind(state.status.as_str())
        .bind(&state.protocol_version)
        .bind(state.protocol_era.map(|era| match era {
            toolhome_core::models::ProtocolEra::Modern => "modern",
            toolhome_core::models::ProtocolEra::Legacy => "legacy",
        }))
        .bind(state.process_id)
        .bind(state.restart_count)
        .bind(state.last_success_at.map(time::to_iso))
        .bind(&state.last_error)
        .bind(time::to_iso(state.updated_at))
        .execute(&self.pool)
        .await
        .map_err(db_error)?;
        Ok(state.clone())
    }

    pub async fn save_node_reports(
        &self,
        node_id: &str,
        reports: &[NodeReportInput],
    ) -> Result<Vec<NodeReport>, AppError> {
        let mut saved = Vec::new();
        for input in reports {
            let server = self.get_server_by_slug(&input.slug).await?.ok_or_else(|| {
                AppError::new(
                    toolhome_core::error::ErrorCode::ServerNotFound,
                    format!("Unknown server: {}", input.slug),
                )
            })?;
            let record = NodeReport {
                server_id: server.id.clone(),
                node_id: node_id.to_string(),
                status: input.status,
                last_error: input.error.clone(),
                probe_ok: input.probe_ok,
                probe_detail: input.probe_detail.clone(),
                tools: input.tools,
                reported_at: now(),
            };
            sqlx::query(
                "INSERT INTO node_reports
                 (server_id, node_id, status, last_error, probe_ok, probe_detail, tools, reported_at)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?)
                 ON CONFLICT(server_id) DO UPDATE SET
                   node_id = excluded.node_id,
                   status = excluded.status,
                   last_error = excluded.last_error,
                   probe_ok = excluded.probe_ok,
                   probe_detail = excluded.probe_detail,
                   tools = excluded.tools,
                   reported_at = excluded.reported_at",
            )
            .bind(&record.server_id)
            .bind(&record.node_id)
            .bind(record.status.as_str())
            .bind(&record.last_error)
            .bind(record.probe_ok.map(i64::from))
            .bind(&record.probe_detail)
            .bind(record.tools)
            .bind(time::to_iso(record.reported_at))
            .execute(&self.pool)
            .await
            .map_err(db_error)?;
            saved.push(record);
        }
        Ok(saved)
    }

    pub async fn get_node_report(&self, server_id: &str) -> Result<Option<NodeReport>, AppError> {
        let row = sqlx::query("SELECT * FROM node_reports WHERE server_id = ?")
            .bind(server_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(db_error)?;
        row.as_ref().map(parse_node_report).transpose()
    }

    pub async fn delete_old_tool_calls_since(
        &self,
        before: chrono::DateTime<chrono::Utc>,
    ) -> Result<u64, AppError> {
        self.delete_old_tool_calls(before).await
    }

    /// Time-bucketed call series for the dashboard.
    pub async fn tool_call_series(
        &self,
        bucket_seconds: i64,
    ) -> Result<Vec<serde_json::Value>, AppError> {
        let rows = sqlx::query(
            "SELECT CAST(strftime('%s', started_at) AS INTEGER) / ? AS bucket,
                    COUNT(*) AS total,
                    SUM(CASE WHEN status = 'success' THEN 1 ELSE 0 END) AS success
             FROM tool_calls
             GROUP BY bucket ORDER BY bucket DESC LIMIT 500",
        )
        .bind(bucket_seconds.max(1))
        .fetch_all(&self.pool)
        .await
        .map_err(db_error)?;
        Ok(rows
            .iter()
            .map(|row| {
                serde_json::json!({
                    "bucket": row.get::<i64, _>("bucket"),
                    "total": row.get::<i64, _>("total"),
                    "success": row.get::<i64, _>("success"),
                })
            })
            .collect())
    }

    /// Export/import support: a redacted-by-default JSON snapshot of a config.
    /// A redacted-by-default export shaped exactly like the TypeScript
    /// `exportConfig`: portable records with `credentialRef` links, no ids or
    /// timestamps, and transport headers redacted unless secrets are included.
    pub async fn export_config(
        &self,
        include_secrets: bool,
    ) -> Result<serde_json::Value, AppError> {
        let servers = self.list_servers().await?;
        let clis = self.list_clis().await?;
        let credentials = self.list_credentials().await?;
        let installations = self.list_installations().await?;
        let server_slug_by_id: std::collections::HashMap<String, String> = servers
            .iter()
            .map(|server| (server.id.clone(), server.slug.clone()))
            .collect();
        let cli_slug_by_id: std::collections::HashMap<String, String> = clis
            .iter()
            .map(|cli| (cli.id.clone(), cli.slug.clone()))
            .collect();

        let mut credential_rows = Vec::with_capacity(credentials.len());
        for credential in &credentials {
            let mut row = serde_json::json!({
                "ref": credential.id,
                "name": credential.name,
                "type": credential.credential_type,
            });
            if include_secrets {
                if let Some(stored) = self.get_credential_payload(&credential.id).await? {
                    if let Some(object) = row.as_object_mut() {
                        object.insert(
                            "payload".into(),
                            serde_json::to_value(stored.payload).unwrap_or_default(),
                        );
                    }
                }
            }
            credential_rows.push(row);
        }

        let export_rows: Vec<serde_json::Value> = servers
            .iter()
            .map(|server| {
                let transport = if include_secrets {
                    serde_json::to_value(&server.transport).unwrap_or_default()
                } else {
                    redact_transport(&server.transport)
                };
                serde_json::json!({
                    "slug": server.slug,
                    "name": server.name,
                    "kind": server.kind,
                    "nodeId": server.node_id,
                    "transport": transport,
                    "credentialRef": server.credential_id,
                    "enabled": server.enabled,
                    "settings": server.settings,
                })
            })
            .collect();
        let cli_rows: Vec<serde_json::Value> = clis
            .iter()
            .map(|cli| {
                serde_json::json!({
                    "slug": cli.slug,
                    "name": cli.name,
                    "command": cli.command,
                    "executionMode": cli.execution_mode,
                    "entrypoint": cli.entrypoint,
                    "authStrategy": cli.auth_strategy,
                    "containerVolumes": cli.container_volumes,
                    "platform": cli.platform,
                    "allowList": cli.allow_list,
                    "interactive": cli.interactive,
                    "credentialRef": cli.credential_id,
                    "credentialBindings": cli.credential_bindings,
                    "probe": cli.probe,
                    "enabled": cli.enabled,
                    "timeoutMs": cli.timeout_ms,
                    "maxOutputBytes": cli.max_output_bytes,
                })
            })
            .collect();
        let installation_rows: Vec<serde_json::Value> = installations
            .iter()
            .map(|installation| {
                let target_type = installation["targetType"].as_str().unwrap_or("server");
                let target_id = installation["targetId"].as_str().unwrap_or("");
                let entry_id = installation["entryId"].as_str().unwrap_or("");
                let target_slug = if target_type == "cli" {
                    cli_slug_by_id
                        .get(target_id)
                        .cloned()
                        .unwrap_or_else(|| entry_id.to_string())
                } else {
                    server_slug_by_id
                        .get(target_id)
                        .cloned()
                        .unwrap_or_else(|| entry_id.to_string())
                };
                serde_json::json!({
                    "entryId": entry_id,
                    "entryVersion": installation["entryVersion"],
                    "recipeRevision": installation["recipeRevision"],
                    "targetType": target_type,
                    "targetSlug": target_slug,
                    "credentialRef": installation["credentialId"],
                })
            })
            .collect();
        Ok(serde_json::json!({
            "version": 1,
            "secretsIncluded": include_secrets,
            "exportedAt": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            "credentials": credential_rows,
            "servers": export_rows,
            "clis": cli_rows,
            "installations": installation_rows,
        }))
    }
}

/// Header values are replaced with `[REDACTED]` in portable exports.
fn redact_transport(transport: &toolhome_core::models::Transport) -> serde_json::Value {
    let mut value = serde_json::to_value(transport).unwrap_or_default();
    if let Some(headers) = value.get_mut("headers").and_then(|h| h.as_object_mut()) {
        for (_, header) in headers.iter_mut() {
            *header = serde_json::Value::String("[REDACTED]".to_string());
        }
    }
    value
}

fn parse_runtime(row: &sqlx::sqlite::SqliteRow) -> Result<RuntimeState, AppError> {
    let status: String = row.get("status");
    Ok(RuntimeState {
        server_id: row.get("server_id"),
        status: RuntimeStatus::parse(&status).unwrap_or(RuntimeStatus::Unknown),
        protocol_version: row.get("protocol_version"),
        protocol_era: match row.get::<Option<String>, _>("protocol_era").as_deref() {
            Some("legacy") => Some(toolhome_core::models::ProtocolEra::Legacy),
            Some("modern") => Some(toolhome_core::models::ProtocolEra::Modern),
            _ => None,
        },
        process_id: row.get("process_id"),
        restart_count: row.get("restart_count"),
        last_success_at: row
            .get::<Option<String>, _>("last_success_at")
            .map(|value| parse_iso(&value)),
        last_error: row.get("last_error"),
        updated_at: parse_iso(&row.get::<String, _>("updated_at")),
    })
}

fn parse_node_report(row: &sqlx::sqlite::SqliteRow) -> Result<NodeReport, AppError> {
    let status: String = row.get("status");
    Ok(NodeReport {
        server_id: row.get("server_id"),
        node_id: row.get("node_id"),
        status: RuntimeStatus::parse(&status).unwrap_or(RuntimeStatus::Unknown),
        last_error: row.get("last_error"),
        probe_ok: row
            .get::<Option<i64>, _>("probe_ok")
            .map(|value| value != 0),
        probe_detail: row.get("probe_detail"),
        tools: row.get("tools"),
        reported_at: parse_iso(&row.get::<String, _>("reported_at")),
    })
}

/// Event helper for runtime changes.
pub fn runtime_event(server_id: &str, message: &str) -> toolhome_core::models::NewEvent {
    toolhome_core::models::NewEvent {
        level: EventLevel::Info,
        event_type: "server.runtime".into(),
        server_id: Some(server_id.to_string()),
        message: message.to_string(),
        detail: serde_json::json!({}),
    }
}

/// Identifier helper used by imports that need a fresh id.
pub fn new_row_id() -> String {
    new_id()
}
