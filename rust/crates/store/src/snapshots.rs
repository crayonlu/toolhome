//! Capability snapshots: the decoded form is cached, the row is the truth.
//!
//! A snapshot is read once per enabled server on every aggregate list and again
//! on every routed call, and decoding one means parsing ten JSON columns. The
//! cache is invalidated in `save_snapshot`, `delete_snapshot`, `delete_server`
//! and on transaction rollback, so it can never serve a row that no longer
//! exists.

use std::sync::Arc;

use sqlx::Row;

use toolhome_core::error::{AppError, ErrorCode};
use toolhome_core::models::{CapabilitySnapshot, ListResults, ProtocolEra};
use toolhome_core::stable_json;

use crate::servers::db_error;
use crate::{SqliteStore, parse_iso, time};

/// Everything needed to persist a snapshot, already assembled by discovery.
#[derive(Debug, Clone)]
pub struct SnapshotWrite {
    pub snapshot: CapabilitySnapshot,
}

impl SqliteStore {
    pub async fn get_snapshot(
        &self,
        server_id: &str,
    ) -> Result<Option<Arc<CapabilitySnapshot>>, AppError> {
        if let Some(cached) = self.snapshot_cache().read().await.get(server_id) {
            return Ok(Some(cached.clone()));
        }
        let row = sqlx::query("SELECT * FROM capability_snapshots WHERE server_id = ?")
            .bind(server_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(db_error)?;
        let Some(row) = row else { return Ok(None) };
        let snapshot = Arc::new(parse_snapshot(&row)?);
        self.snapshot_cache()
            .write()
            .await
            .insert(server_id.to_string(), snapshot.clone());
        Ok(Some(snapshot))
    }

    pub async fn save_snapshot(
        &self,
        snapshot: &CapabilitySnapshot,
    ) -> Result<Arc<CapabilitySnapshot>, AppError> {
        sqlx::query(
            "INSERT INTO capability_snapshots
             (server_id, version, protocol_version, protocol_era, server_info_json, capabilities_json,
              instructions, tools_json, resources_json, resource_templates_json, prompts_json,
              tools_result_json, resources_result_json, resource_templates_result_json,
              prompts_result_json, fingerprint, refreshed_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(server_id) DO UPDATE SET
               version = excluded.version,
               protocol_version = excluded.protocol_version,
               protocol_era = excluded.protocol_era,
               server_info_json = excluded.server_info_json,
               capabilities_json = excluded.capabilities_json,
               instructions = excluded.instructions,
               tools_json = excluded.tools_json,
               resources_json = excluded.resources_json,
               resource_templates_json = excluded.resource_templates_json,
               prompts_json = excluded.prompts_json,
               tools_result_json = excluded.tools_result_json,
               resources_result_json = excluded.resources_result_json,
               resource_templates_result_json = excluded.resource_templates_result_json,
               prompts_result_json = excluded.prompts_result_json,
               fingerprint = excluded.fingerprint,
               refreshed_at = excluded.refreshed_at",
        )
        .bind(&snapshot.server_id)
        .bind(snapshot.version)
        .bind(&snapshot.protocol_version)
        .bind(match snapshot.protocol_era {
            ProtocolEra::Modern => "modern",
            ProtocolEra::Legacy => "legacy",
        })
        .bind(snapshot.server_info.as_ref().map(to_json))
        .bind(to_json(&snapshot.capabilities))
        .bind(&snapshot.instructions)
        .bind(to_json(&serde_json::to_value(&snapshot.tools).unwrap_or_default()))
        .bind(to_json(
            &serde_json::to_value(&snapshot.resources).unwrap_or_default(),
        ))
        .bind(to_json(
            &serde_json::to_value(&snapshot.resource_templates).unwrap_or_default(),
        ))
        .bind(to_json(
            &serde_json::to_value(&snapshot.prompts).unwrap_or_default(),
        ))
        .bind(to_json(&snapshot.list_results.tools))
        .bind(to_json(&snapshot.list_results.resources))
        .bind(to_json(&snapshot.list_results.resource_templates))
        .bind(to_json(&snapshot.list_results.prompts))
        .bind(&snapshot.fingerprint)
        .bind(time::to_iso(snapshot.refreshed_at))
        .execute(&self.pool)
        .await
        .map_err(db_error)?;
        // The row this entry described is gone; the read below re-decodes it.
        self.invalidate_snapshot(&snapshot.server_id).await;
        self.get_snapshot(&snapshot.server_id)
            .await?
            .ok_or_else(|| AppError::internal("Snapshot insert failed"))
    }

    pub async fn delete_snapshot(&self, server_id: &str) -> Result<(), AppError> {
        sqlx::query("DELETE FROM capability_snapshots WHERE server_id = ?")
            .bind(server_id)
            .execute(&self.pool)
            .await
            .map_err(db_error)?;
        self.invalidate_snapshot(server_id).await;
        Ok(())
    }

    pub(crate) async fn invalidate_snapshot(&self, server_id: &str) {
        self.snapshot_cache().write().await.remove(server_id);
    }

    /// Fingerprint used to detect a real catalog change.
    pub fn snapshot_fingerprint(snapshot: &CapabilitySnapshot) -> String {
        let value = serde_json::json!({
            "tools": snapshot.tools,
            "prompts": snapshot.prompts,
            "resources": snapshot.resources,
            "templates": snapshot.resource_templates,
            "instructions": snapshot.instructions,
        });
        stable_json::fingerprint(&value)
    }
}

/// JSON column encoding shared by the snapshot columns.
fn to_json<T: serde::Serialize + ?Sized>(value: &T) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "null".to_string())
}

fn parse_snapshot(row: &sqlx::sqlite::SqliteRow) -> Result<CapabilitySnapshot, AppError> {
    let era: String = row.get("protocol_era");
    let text = |column: &str| -> String { row.get::<String, _>(column) };
    let parse = |column: &str| -> Result<serde_json::Value, AppError> {
        serde_json::from_str(&text(column)).map_err(|error| {
            AppError::internal(format!("invalid snapshot column {column}: {error}"))
        })
    };
    let parse_list = |column: &str| -> Result<serde_json::Value, AppError> { parse(column) };
    Ok(CapabilitySnapshot {
        server_id: row.get("server_id"),
        version: row.get("version"),
        protocol_version: row.get("protocol_version"),
        protocol_era: if era == "legacy" {
            ProtocolEra::Legacy
        } else {
            ProtocolEra::Modern
        },
        server_info: row
            .get::<Option<String>, _>("server_info_json")
            .map(|value| serde_json::from_str(&value).unwrap_or(serde_json::Value::Null)),
        capabilities: parse("capabilities_json")?,
        instructions: row.get("instructions"),
        tools: serde_json::from_value(parse("tools_json")?).unwrap_or_default(),
        resources: serde_json::from_value(parse("resources_json")?).unwrap_or_default(),
        resource_templates: serde_json::from_value(parse("resource_templates_json")?)
            .unwrap_or_default(),
        prompts: serde_json::from_value(parse("prompts_json")?).unwrap_or_default(),
        list_results: ListResults {
            tools: parse_list("tools_result_json")?,
            resources: parse_list("resources_result_json")?,
            resource_templates: parse_list("resource_templates_result_json")?,
            prompts: parse_list("prompts_result_json")?,
        },
        fingerprint: row.get("fingerprint"),
        refreshed_at: parse_iso(&row.get::<String, _>("refreshed_at")),
    })
}

impl SqliteStore {
    /// Empty snapshot helper used when a server has never been discovered.
    pub fn missing_snapshot(server_id: &str) -> AppError {
        AppError::new(
            ErrorCode::SnapshotUnavailable,
            format!("Server {server_id} has no capability snapshot"),
        )
    }
}
