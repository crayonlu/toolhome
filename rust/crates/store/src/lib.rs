//! SQLite persistence: the same schema, the same rows, the same semantics as
//! the TypeScript server, so a database can move between the two.
//!
//! Two read caches sit in front of the tables that the MCP hot path touches
//! (decoded capability snapshots and the projection index). Both are invalidated
//! exactly where the underlying rows change, which is what makes them safe
//! rather than merely fast.

mod calls;
mod clis;
mod credentials;
mod events;
mod keys;
mod projections;
mod runtime;
mod servers;
mod snapshots;

pub mod schema;
pub mod time;

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use sqlx::{Row, SqlitePool};
use tokio::sync::RwLock;

use toolhome_core::error::{AppError, ErrorCode};
use toolhome_core::models::{CapabilitySnapshot, ProjectionIndex};
use toolhome_crypto::SecretBox;

pub use clis::{
    AllowList, AuthStrategy, CliRecord, ContainerVolume, CreateCliInput, ExecutionMode, ProbeSpec,
    UpdateCliInput,
};
pub use credentials::{StoredCredential, StoredCredentialPayload};
pub use events::EventFilter;
pub use keys::CreateKeyInput;
pub use runtime::NodeReportInput;
pub use servers::CreateServerRow;
pub use snapshots::SnapshotWrite;

/// Shared handle. Cloning is cheap: the pool and the caches are behind Arcs.
#[derive(Clone)]
pub struct SqliteStore {
    pub(crate) pool: SqlitePool,
    pub(crate) secrets: Arc<SecretBox>,
    snapshots: Arc<RwLock<HashMap<String, Arc<CapabilitySnapshot>>>>,
    projection_index: Arc<RwLock<Option<Arc<ProjectionIndex>>>>,
}

impl std::fmt::Debug for SqliteStore {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SqliteStore")
            .finish_non_exhaustive()
    }
}

impl SqliteStore {
    pub async fn open(path: &Path, secrets: SecretBox) -> Result<Self, AppError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| AppError::internal(format!("cannot create data dir: {error}")))?;
        }
        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
            .busy_timeout(std::time::Duration::from_secs(5))
            .foreign_keys(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(8)
            .connect_with(options)
            .await
            .map_err(|error| AppError::internal(format!("cannot open database: {error}")))?;
        let store = Self {
            pool,
            secrets: Arc::new(secrets),
            snapshots: Arc::new(RwLock::new(HashMap::new())),
            projection_index: Arc::new(RwLock::new(None)),
        };
        store.migrate().await?;
        store.verify_master_key().await?;
        Ok(store)
    }

    pub async fn open_in_memory(secrets: SecretBox) -> Result<Self, AppError> {
        let options = SqliteConnectOptions::new()
            .in_memory(true)
            .foreign_keys(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .map_err(|error| AppError::internal(format!("cannot open database: {error}")))?;
        let store = Self {
            pool,
            secrets: Arc::new(secrets),
            snapshots: Arc::new(RwLock::new(HashMap::new())),
            projection_index: Arc::new(RwLock::new(None)),
        };
        store.migrate().await?;
        store.verify_master_key().await?;
        Ok(store)
    }

    async fn migrate(&self) -> Result<(), AppError> {
        for statement in schema::STATEMENTS {
            sqlx::query(statement)
                .execute(&self.pool)
                .await
                .map_err(|error| AppError::internal(format!("schema migration failed: {error}")))?;
        }
        Ok(())
    }

    /// The database records an encrypted marker; a different master key cannot
    /// read it, so booting with the wrong key fails immediately instead of
    /// silently locking every stored API key.
    async fn verify_master_key(&self) -> Result<(), AppError> {
        let row = sqlx::query(
            "SELECT metadata_value FROM metadata WHERE metadata_key = 'master-key-check'",
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(|error| AppError::internal(error.to_string()))?;
        let Some(row) = row else {
            let marker = self.secrets.encrypt(&serde_json::json!({
                "kind": "toolhome-master-key-check",
                "version": 1
            }));
            sqlx::query("INSERT INTO metadata (metadata_key, metadata_value) VALUES (?, ?)")
                .bind("master-key-check")
                .bind(marker)
                .execute(&self.pool)
                .await
                .map_err(|error| AppError::internal(error.to_string()))?;
            return Ok(());
        };
        let value: String = row.get("metadata_value");
        let decrypted = self.secrets.decrypt(&value).map_err(|_| {
            AppError::new(
                ErrorCode::Internal,
                "Stored data cannot be decrypted with TOOLHOME_MASTER_KEY",
            )
        })?;
        // A database written before the rename carries the legacy marker name;
        // it proves the same thing, so accepting it keeps the same volume
        // bootable across the cutover.
        let kind = decrypted.get("kind").and_then(|kind| kind.as_str());
        if !matches!(
            kind,
            Some("toolhome-master-key-check") | Some("mcp-home-master-key-check")
        ) {
            return Err(AppError::new(
                ErrorCode::Internal,
                "Stored data cannot be decrypted with TOOLHOME_MASTER_KEY",
            ));
        }
        Ok(())
    }

    /// Raw pool handle for tests and diagnostics only.
    #[doc(hidden)]
    pub fn pool_for_tests(&self) -> &SqlitePool {
        &self.pool
    }

    pub fn secrets(&self) -> &SecretBox {
        &self.secrets
    }

    /// Runs `operation` inside an immediate transaction.
    pub async fn transaction<'a, T, F>(&'a self, operation: F) -> Result<T, AppError>
    where
        F: for<'c> FnOnce(
            &'c mut sqlx::Transaction<'a, sqlx::Sqlite>,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<T, AppError>> + Send + 'c>,
        >,
    {
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|error| AppError::internal(error.to_string()))?;
        match operation(&mut tx).await {
            Ok(value) => {
                tx.commit()
                    .await
                    .map_err(|error| AppError::internal(error.to_string()))?;
                Ok(value)
            }
            Err(error) => {
                let _ = tx.rollback().await;
                // A snapshot or projection written inside the rolled-back
                // transaction must not stay cached.
                self.snapshots.write().await.clear();
                *self.projection_index.write().await = None;
                Err(error)
            }
        }
    }

    pub async fn close(&self) {
        self.snapshots.write().await.clear();
        *self.projection_index.write().await = None;
        self.pool.close().await;
    }
}

pub(crate) fn iso(timestamp: chrono::DateTime<chrono::Utc>) -> String {
    time::to_iso(timestamp)
}

pub(crate) fn parse_iso(value: &str) -> chrono::DateTime<chrono::Utc> {
    time::parse_iso(value)
}

// ── Market persistence ────────────────────────────────────────────────────

impl SqliteStore {
    pub async fn create_install_job(
        &self,
        id: &str,
        entry_id: &str,
        version: Option<&str>,
        idempotency_key: &str,
    ) -> Result<(), AppError> {
        let timestamp = crate::time::now_iso();
        sqlx::query(
            "INSERT INTO install_jobs
             (id, entry_id, requested_version, idempotency_key, status, step, bounded_output,
              result_reference, action_id, error_code, created_at, updated_at)
             VALUES (?, ?, ?, ?, 'installing', 'starting', '', NULL, NULL, NULL, ?, ?)",
        )
        .bind(id)
        .bind(entry_id)
        .bind(version)
        .bind(idempotency_key)
        .bind(&timestamp)
        .bind(&timestamp)
        .execute(&self.pool)
        .await
        .map_err(|error| AppError::internal(error.to_string()))?;
        Ok(())
    }

    pub async fn update_install_job(
        &self,
        id: &str,
        status: &str,
        step: &str,
        output: &str,
        error_code: Option<&str>,
    ) -> Result<(), AppError> {
        sqlx::query(
            "UPDATE install_jobs SET status = ?, step = ?, bounded_output = ?,
             error_code = ?, updated_at = ? WHERE id = ?",
        )
        .bind(status)
        .bind(step)
        .bind(output)
        .bind(error_code)
        .bind(crate::time::now_iso())
        .bind(id)
        .execute(&self.pool)
        .await
        .map_err(|error| AppError::internal(error.to_string()))?;
        Ok(())
    }

    pub async fn get_install_job(&self, id: &str) -> Result<Option<serde_json::Value>, AppError> {
        let row = sqlx::query("SELECT * FROM install_jobs WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.pool)
            .await
            .map_err(|error| AppError::internal(error.to_string()))?;
        Ok(row.map(|row| {
            serde_json::json!({
                "id": row.get::<String, _>("id"),
                "entryId": row.get::<String, _>("entry_id"),
                "status": row.get::<String, _>("status"),
                "step": row.get::<String, _>("step"),
                "boundedOutput": row.get::<String, _>("bounded_output"),
                "errorCode": row.get::<Option<String>, _>("error_code"),
            })
        }))
    }

    pub async fn create_installation(
        &self,
        entry_id: &str,
        entry_version: &str,
        recipe_revision: &str,
        target_type: &str,
        target_id: &str,
        credential_id: Option<&str>,
    ) -> Result<(), AppError> {
        sqlx::query(
            "INSERT INTO market_installations
             (id, source, entry_id, entry_version, recipe_revision, target_type, target_id,
              credential_id, installed_at)
             VALUES (?, 'curated', ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(toolhome_core::models::new_id())
        .bind(entry_id)
        .bind(entry_version)
        .bind(recipe_revision)
        .bind(target_type)
        .bind(target_id)
        .bind(credential_id)
        .bind(crate::time::now_iso())
        .execute(&self.pool)
        .await
        .map_err(|error| AppError::internal(error.to_string()))?;
        Ok(())
    }

    pub async fn list_installations(&self) -> Result<Vec<serde_json::Value>, AppError> {
        let rows = sqlx::query("SELECT * FROM market_installations ORDER BY installed_at DESC")
            .fetch_all(&self.pool)
            .await
            .map_err(|error| AppError::internal(error.to_string()))?;
        Ok(rows
            .iter()
            .map(|row| {
                serde_json::json!({
                    "id": row.get::<String, _>("id"),
                    "source": row.get::<String, _>("source"),
                    "entryId": row.get::<String, _>("entry_id"),
                    "entryVersion": row.get::<String, _>("entry_version"),
                    "recipeRevision": row.get::<String, _>("recipe_revision"),
                    "targetType": row.get::<String, _>("target_type"),
                    "targetId": row.get::<String, _>("target_id"),
                    "credentialId": row.get::<Option<String>, _>("credential_id"),
                    "installedAt": row.get::<String, _>("installed_at"),
                })
            })
            .collect())
    }

    pub async fn get_installation(
        &self,
        entry_id: &str,
    ) -> Result<Option<serde_json::Value>, AppError> {
        let row = sqlx::query("SELECT * FROM market_installations WHERE entry_id = ? LIMIT 1")
            .bind(entry_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(|error| AppError::internal(error.to_string()))?;
        Ok(row.map(|row| {
            serde_json::json!({
                "id": row.get::<String, _>("id"),
                "source": row.get::<String, _>("source"),
                "entryId": row.get::<String, _>("entry_id"),
                "entryVersion": row.get::<String, _>("entry_version"),
                // Required by `market updates`: without it every install looked
                // modified against its catalog recipe.
                "recipeRevision": row.get::<String, _>("recipe_revision"),
                "targetType": row.get::<String, _>("target_type"),
                "targetId": row.get::<String, _>("target_id"),
                "credentialId": row.get::<Option<String>, _>("credential_id"),
                "installedAt": row.get::<String, _>("installed_at"),
            })
        }))
    }

    pub async fn delete_installation(&self, entry_id: &str) -> Result<(), AppError> {
        sqlx::query("DELETE FROM market_installations WHERE entry_id = ?")
            .bind(entry_id)
            .execute(&self.pool)
            .await
            .map_err(|error| AppError::internal(error.to_string()))?;
        Ok(())
    }
}

// ── Secure actions ────────────────────────────────────────────────────────

impl SqliteStore {
    pub async fn create_secure_action(
        &self,
        id: &str,
        kind: &str,
        target: &str,
        principal_id: &str,
        values: &serde_json::Value,
        ttl_seconds: i64,
    ) -> Result<(), AppError> {
        let now = time::now_iso();
        let expires = chrono::Utc::now() + chrono::Duration::seconds(ttl_seconds);
        sqlx::query(
            "INSERT INTO secure_actions
             (id, kind, target, principal_id, status, values_json, expires_at, created_at)
             VALUES (?, ?, ?, ?, 'pending', ?, ?, ?)",
        )
        .bind(id)
        .bind(kind)
        .bind(target)
        .bind(principal_id)
        .bind(serde_json::to_string(values).unwrap_or_else(|_| "{}".into()))
        .bind(time::to_iso(expires))
        .bind(&now)
        .execute(&self.pool)
        .await
        .map_err(|error| AppError::internal(error.to_string()))?;
        Ok(())
    }

    pub async fn get_secure_action(&self, id: &str) -> Result<Option<serde_json::Value>, AppError> {
        let row = sqlx::query("SELECT * FROM secure_actions WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.pool)
            .await
            .map_err(|error| AppError::internal(error.to_string()))?;
        Ok(row.map(|row| {
            let status: String = row.get("status");
            let expires: String = row.get("expires_at");
            let expired = chrono::DateTime::parse_from_rfc3339(&expires)
                .map(|parsed| parsed.with_timezone(&chrono::Utc) < chrono::Utc::now())
                .unwrap_or(true);
            serde_json::json!({
                "id": row.get::<String, _>("id"),
                "kind": row.get::<String, _>("kind"),
                "target": row.get::<String, _>("target"),
                "status": if expired && status == "pending" { "expired" } else { status.as_str() },
                "expiresAt": expires,
            })
        }))
    }

    pub async fn complete_secure_action(
        &self,
        id: &str,
        values: &serde_json::Value,
    ) -> Result<serde_json::Value, AppError> {
        let action = self
            .get_secure_action(id)
            .await?
            .ok_or_else(|| AppError::not_found("Secure action not found"))?;
        if action["status"] != "pending" {
            return Err(AppError::new(
                ErrorCode::Conflict,
                "Secure action is no longer pending",
            ));
        }
        sqlx::query(
            "UPDATE secure_actions SET status = 'completed', values_json = ?, completed_at = ?
             WHERE id = ?",
        )
        .bind(serde_json::to_string(values).unwrap_or_else(|_| "{}".into()))
        .bind(time::now_iso())
        .bind(id)
        .execute(&self.pool)
        .await
        .map_err(|error| AppError::internal(error.to_string()))?;
        Ok(action)
    }
}

#[cfg(test)]
mod key_check_tests {
    use super::*;
    use toolhome_crypto::SecretBox;

    const KEY: &str = "store-key-check-master-key-000000000000000000001";

    /// A database written before the rename carries the legacy marker name; it
    /// proves the same thing and must stay bootable after the cutover.
    #[tokio::test]
    async fn accepts_the_legacy_master_key_marker() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("toolhome.sqlite");
        let store = SqliteStore::open(&path, SecretBox::new(KEY)).await.unwrap();
        let legacy = SecretBox::new(KEY).encrypt(&serde_json::json!({
            "kind": "mcp-home-master-key-check",
            "version": 1
        }));
        sqlx::query(
            "UPDATE metadata SET metadata_value = ? WHERE metadata_key = 'master-key-check'",
        )
        .bind(legacy)
        .execute(store.pool_for_tests())
        .await
        .unwrap();
        store.close().await;

        let reopened = SqliteStore::open(&path, SecretBox::new(KEY)).await.unwrap();
        reopened.close().await;
    }

    #[tokio::test]
    async fn refuses_a_marker_written_with_another_key() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("toolhome.sqlite");
        let store = SqliteStore::open(&path, SecretBox::new(KEY)).await.unwrap();
        store.close().await;
        let error = SqliteStore::open(
            &path,
            SecretBox::new("store-key-check-another-key-00000000000000000001"),
        )
        .await
        .unwrap_err();
        assert!(error.message.contains("cannot be decrypted"));
    }
}
