//! Server records and their placement rules.

use sqlx::{Row, SqlitePool};

use toolhome_core::error::{AppError, ErrorCode};
use toolhome_core::models::{
    CreateServerInput, ServerKind, ServerRecord, ServerSettings, Transport, UpdateServerInput,
    new_id, now,
};

use crate::{SqliteStore, parse_iso, time};

/// Row-level input used by tests and imports that already validated placement.
#[derive(Debug, Clone)]
pub struct CreateServerRow {
    pub record: ServerRecord,
}

impl SqliteStore {
    pub async fn list_servers(&self) -> Result<Vec<ServerRecord>, AppError> {
        let rows = sqlx::query("SELECT * FROM servers ORDER BY slug")
            .fetch_all(&self.pool)
            .await
            .map_err(db_error)?;
        rows.iter().map(parse_server).collect()
    }

    pub async fn get_server(&self, id: &str) -> Result<Option<ServerRecord>, AppError> {
        let row = sqlx::query("SELECT * FROM servers WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.pool)
            .await
            .map_err(db_error)?;
        row.as_ref().map(parse_server).transpose()
    }

    pub async fn get_server_by_slug(&self, slug: &str) -> Result<Option<ServerRecord>, AppError> {
        let row = sqlx::query("SELECT * FROM servers WHERE slug = ?")
            .bind(slug)
            .fetch_optional(&self.pool)
            .await
            .map_err(db_error)?;
        row.as_ref().map(parse_server).transpose()
    }

    pub async fn create_server(&self, input: CreateServerInput) -> Result<ServerRecord, AppError> {
        input.validate()?;
        let timestamp = now();
        let record = ServerRecord {
            id: new_id(),
            slug: input.slug,
            name: input.name,
            kind: input.kind,
            node_id: input.node_id,
            transport: input.transport,
            credential_id: input.credential_id,
            enabled: input.enabled,
            settings: input.settings,
            created_at: timestamp,
            updated_at: timestamp,
        };
        let transport = serde_json::to_string(&record.transport)
            .map_err(|error| AppError::internal(error.to_string()))?;
        let settings = serde_json::to_string(&record.settings)
            .map_err(|error| AppError::internal(error.to_string()))?;
        let result = sqlx::query(
            "INSERT INTO servers
             (id, slug, name, kind, node_id, transport_json, credential_id, enabled, settings_json, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&record.id)
        .bind(&record.slug)
        .bind(&record.name)
        .bind(record.kind.as_str())
        .bind(&record.node_id)
        .bind(transport)
        .bind(&record.credential_id)
        .bind(i64::from(record.enabled))
        .bind(settings)
        .bind(time::to_iso(record.created_at))
        .bind(time::to_iso(record.updated_at))
        .execute(&self.pool)
        .await;
        if let Err(error) = result {
            if is_unique_violation(&error) {
                return Err(AppError::new(
                    ErrorCode::Conflict,
                    format!("A server with slug \"{}\" already exists", record.slug),
                ));
            }
            return Err(db_error(error));
        }
        Ok(record)
    }

    /// Read-modify-write: a single-user control plane edits one record at a
    /// time, and this keeps the partial-update semantics identical without
    /// building dynamic SQL.
    pub async fn update_server(
        &self,
        id: &str,
        input: UpdateServerInput,
    ) -> Result<ServerRecord, AppError> {
        let mut record = self
            .get_server(id)
            .await?
            .ok_or_else(|| AppError::new(ErrorCode::ServerNotFound, "Server not found"))?;

        if let Some(name) = input.name {
            if name.trim().is_empty() || name.chars().count() > 120 {
                return Err(AppError::invalid(
                    "name must be between 1 and 120 characters",
                ));
            }
            record.name = name;
        }
        if let Some(node_id) = input.node_id {
            if let Some(node) = &node_id {
                toolhome_core::models::validate_node_id(node)?;
            }
            record.node_id = node_id;
        }
        if let Some(transport) = input.transport {
            record.transport = transport;
        }
        if let Some(credential_id) = input.credential_id {
            record.credential_id = credential_id;
        }
        if let Some(enabled) = input.enabled {
            record.enabled = enabled;
        }
        if let Some(partial) = input.settings {
            let mut settings = record.settings.clone();
            if let Some(value) = partial.connect_timeout_ms {
                settings.connect_timeout_ms = value;
            }
            if let Some(value) = partial.request_timeout_ms {
                settings.request_timeout_ms = value;
            }
            if let Some(value) = partial.max_total_timeout_ms {
                settings.max_total_timeout_ms = value;
            }
            if let Some(value) = partial.max_concurrency {
                settings.max_concurrency = value;
            }
            if let Some(value) = partial.restart {
                settings.restart = value;
            }
            if let Some(value) = partial.url_client_id {
                settings.url_client_id = Some(value);
            }
            settings.validate()?;
            record.settings = settings;
        }
        record.validate_placement()?;
        record.updated_at = now();

        let transport = serde_json::to_string(&record.transport)
            .map_err(|error| AppError::internal(error.to_string()))?;
        let settings = serde_json::to_string(&record.settings)
            .map_err(|error| AppError::internal(error.to_string()))?;
        sqlx::query(
            "UPDATE servers SET name = ?, node_id = ?, transport_json = ?, credential_id = ?,
             enabled = ?, settings_json = ?, updated_at = ? WHERE id = ?",
        )
        .bind(&record.name)
        .bind(&record.node_id)
        .bind(transport)
        .bind(&record.credential_id)
        .bind(i64::from(record.enabled))
        .bind(settings)
        .bind(time::to_iso(record.updated_at))
        .bind(&record.id)
        .execute(&self.pool)
        .await
        .map_err(db_error)?;
        Ok(record)
    }

    pub async fn delete_server(&self, id: &str) -> Result<(), AppError> {
        let result = sqlx::query("DELETE FROM servers WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await
            .map_err(db_error)?;
        if result.rows_affected() == 0 {
            return Err(AppError::new(ErrorCode::ServerNotFound, "Server not found"));
        }
        // The snapshot and projection rows cascade; the cached copies must go too.
        self.invalidate_snapshot(id).await;
        self.invalidate_projection_index().await;
        Ok(())
    }

    /// Write one control-plane record into the local node mirror verbatim, with
    /// the host's id (runtime lookups resolve by id), replacing any prior copy
    /// by id or slug. The snapshot is stored under the same id. Mirror-only.
    pub async fn replace_mirror_node(
        &self,
        record: &ServerRecord,
        snapshot: &toolhome_core::models::CapabilitySnapshot,
    ) -> Result<(), AppError> {
        let transport = serde_json::to_string(&record.transport)
            .map_err(|error| AppError::internal(error.to_string()))?;
        let settings = serde_json::to_string(&record.settings)
            .map_err(|error| AppError::internal(error.to_string()))?;
        let mut tx = self.pool.begin().await.map_err(db_error)?;
        // A previous copy may exist under the same slug with an older id; drop
        // both so exactly one fresh row remains (the snapshot cascades).
        sqlx::query("DELETE FROM servers WHERE id = ? OR slug = ?")
            .bind(&record.id)
            .bind(&record.slug)
            .execute(&mut *tx)
            .await
            .map_err(db_error)?;
        sqlx::query(
            "INSERT INTO servers
             (id, slug, name, kind, node_id, transport_json, credential_id, enabled, settings_json, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&record.id)
        .bind(&record.slug)
        .bind(&record.name)
        .bind(record.kind.as_str())
        .bind(&record.node_id)
        .bind(transport)
        .bind(&record.credential_id)
        .bind(i64::from(record.enabled))
        .bind(settings)
        .bind(time::to_iso(record.created_at))
        .bind(time::to_iso(record.updated_at))
        .execute(&mut *tx)
        .await
        .map_err(db_error)?;
        tx.commit().await.map_err(db_error)?;
        self.invalidate_snapshot(&record.id).await;
        self.invalidate_projection_index().await;
        let mut snapshot = snapshot.clone();
        snapshot.server_id = record.id.clone();
        self.save_snapshot(&snapshot).await?;
        Ok(())
    }
}

fn parse_server(row: &sqlx::sqlite::SqliteRow) -> Result<ServerRecord, AppError> {
    let kind: String = row.get("kind");
    let transport: String = row.get("transport_json");
    let settings: String = row.get("settings_json");
    Ok(ServerRecord {
        id: row.get("id"),
        slug: row.get("slug"),
        name: row.get("name"),
        kind: match kind.as_str() {
            "remote" => ServerKind::Remote,
            "home" => ServerKind::Home,
            "node" => ServerKind::Node,
            other => {
                return Err(AppError::internal(format!("unknown server kind: {other}")));
            }
        },
        node_id: row.get("node_id"),
        transport: serde_json::from_str::<Transport>(&transport)
            .map_err(|error| AppError::internal(format!("invalid transport: {error}")))?,
        credential_id: row.get("credential_id"),
        enabled: row.get::<i64, _>("enabled") != 0,
        settings: serde_json::from_str::<ServerSettings>(&settings).unwrap_or_default(),
        created_at: parse_iso(&row.get::<String, _>("created_at")),
        updated_at: parse_iso(&row.get::<String, _>("updated_at")),
    })
}

pub(crate) fn db_error(error: sqlx::Error) -> AppError {
    AppError::internal(format!("database error: {error}"))
}

pub(crate) fn is_unique_violation(error: &sqlx::Error) -> bool {
    matches!(error, sqlx::Error::Database(database) if database.message().contains("UNIQUE"))
}

pub(crate) async fn exists(pool: &SqlitePool, table: &str, id: &str) -> Result<bool, AppError> {
    let sql = format!("SELECT 1 FROM {table} WHERE id = ?");
    let row = sqlx::query(&sql)
        .bind(id)
        .fetch_optional(pool)
        .await
        .map_err(db_error)?;
    Ok(row.is_some())
}
