//! Tool visibility: a cached index over two small tables.

use std::collections::BTreeMap;
use std::sync::Arc;

use sqlx::Row;

use toolhome_core::error::AppError;
use toolhome_core::models::{
    OverrideVisibility, ProjectionEntry, ProjectionIndex, Visibility, now,
};

use crate::servers::db_error;
use crate::{SqliteStore, time};

impl SqliteStore {
    pub(crate) fn snapshot_cache(
        &self,
    ) -> &tokio::sync::RwLock<
        std::collections::HashMap<String, Arc<toolhome_core::models::CapabilitySnapshot>>,
    > {
        &self.snapshots
    }

    pub(crate) fn projection_cache(&self) -> &tokio::sync::RwLock<Option<Arc<ProjectionIndex>>> {
        &self.projection_index
    }

    pub(crate) async fn invalidate_projection_index(&self) {
        *self.projection_cache().write().await = None;
    }

    /// Rebuilt on first read after any projection write.
    pub async fn get_projection_index(&self) -> Result<Arc<ProjectionIndex>, AppError> {
        if let Some(cached) = self.projection_cache().read().await.as_ref() {
            return Ok(cached.clone());
        }
        let mut index = ProjectionIndex::default();
        let servers = sqlx::query("SELECT * FROM server_projections")
            .fetch_all(&self.pool)
            .await
            .map_err(db_error)?;
        for row in &servers {
            let server_id: String = row.get("server_id");
            let default: String = row.get("default_visibility");
            index.insert(
                server_id,
                ProjectionEntry {
                    default_visibility: Visibility::parse(&default),
                    overrides: BTreeMap::new(),
                },
            );
        }
        let tools = sqlx::query("SELECT * FROM tool_projections")
            .fetch_all(&self.pool)
            .await
            .map_err(db_error)?;
        for row in &tools {
            let server_id: String = row.get("server_id");
            let name: String = row.get("upstream_tool_name");
            let visibility: String = row.get("visibility");
            let Some(visibility) = Visibility::parse(&visibility) else {
                continue;
            };
            let mut entry = index
                .entry(&server_id)
                .cloned()
                .unwrap_or_else(|| ProjectionEntry {
                    default_visibility: None,
                    overrides: BTreeMap::new(),
                });
            entry.overrides.insert(name, visibility);
            index.insert(server_id, entry);
        }
        let shared = Arc::new(index);
        *self.projection_cache().write().await = Some(shared.clone());
        Ok(shared)
    }

    pub async fn set_server_projection(
        &self,
        server_id: &str,
        default_visibility: Visibility,
    ) -> Result<(), AppError> {
        sqlx::query(
            "INSERT INTO server_projections (server_id, default_visibility, updated_at)
             VALUES (?, ?, ?)
             ON CONFLICT(server_id) DO UPDATE SET
               default_visibility = excluded.default_visibility,
               updated_at = excluded.updated_at",
        )
        .bind(server_id)
        .bind(default_visibility.as_str())
        .bind(time::now_iso())
        .execute(&self.pool)
        .await
        .map_err(db_error)?;
        self.invalidate_projection_index().await;
        Ok(())
    }

    pub async fn set_tool_projection(
        &self,
        server_id: &str,
        tool_name: &str,
        visibility: OverrideVisibility,
    ) -> Result<(), AppError> {
        if visibility == OverrideVisibility::Inherit {
            sqlx::query(
                "DELETE FROM tool_projections WHERE server_id = ? AND upstream_tool_name = ?",
            )
            .bind(server_id)
            .bind(tool_name)
            .execute(&self.pool)
            .await
            .map_err(db_error)?;
        } else {
            sqlx::query(
                "INSERT INTO tool_projections (server_id, upstream_tool_name, visibility, updated_at)
                 VALUES (?, ?, ?, ?)
                 ON CONFLICT(server_id, upstream_tool_name) DO UPDATE SET
                   visibility = excluded.visibility,
                   updated_at = excluded.updated_at",
            )
            .bind(server_id)
            .bind(tool_name)
            .bind(visibility.as_str())
            .bind(time::now_iso())
            .execute(&self.pool)
            .await
            .map_err(db_error)?;
        }
        self.invalidate_projection_index().await;
        Ok(())
    }

    pub async fn get_server_projection(
        &self,
        server_id: &str,
    ) -> Result<Option<Visibility>, AppError> {
        let row =
            sqlx::query("SELECT default_visibility FROM server_projections WHERE server_id = ?")
                .bind(server_id)
                .fetch_optional(&self.pool)
                .await
                .map_err(db_error)?;
        Ok(row.and_then(|row| {
            let value: String = row.get("default_visibility");
            Visibility::parse(&value)
        }))
    }

    pub async fn list_tool_projections(
        &self,
        server_id: &str,
    ) -> Result<Vec<(String, OverrideVisibility)>, AppError> {
        let rows = sqlx::query(
            "SELECT upstream_tool_name, visibility FROM tool_projections
             WHERE server_id = ? ORDER BY upstream_tool_name",
        )
        .bind(server_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db_error)?;
        Ok(rows
            .iter()
            .filter_map(|row| {
                let name: String = row.get("upstream_tool_name");
                let visibility: String = row.get("visibility");
                OverrideVisibility::parse(&visibility).map(|visibility| (name, visibility))
            })
            .collect())
    }

    /// Convenience used by tests and the console: the timestamp of the last edit.
    pub async fn projection_updated_at(
        &self,
        server_id: &str,
    ) -> Result<Option<chrono::DateTime<chrono::Utc>>, AppError> {
        let row = sqlx::query("SELECT updated_at FROM server_projections WHERE server_id = ?")
            .bind(server_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(db_error)?;
        Ok(row.map(|row| {
            let value: String = row.get("updated_at");
            crate::parse_iso(&value)
        }))
    }

    /// Marks a projection write with the current time, used by importers.
    pub fn touch() -> chrono::DateTime<chrono::Utc> {
        now()
    }
}
