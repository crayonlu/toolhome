//! API key rows. Only the HMAC digest is stored; the secret is returned once.

use sqlx::Row;

use toolhome_core::error::{AppError, ErrorCode};
use toolhome_core::models::{ApiKeyKind, ApiKeyRecord, ControlScope, StoredApiKey, new_id, now};

use crate::servers::{db_error, is_unique_violation};
use crate::{SqliteStore, parse_iso, time};

#[derive(Debug, Clone)]
pub struct CreateKeyInput {
    pub kind: ApiKeyKind,
    pub name: String,
    pub prefix: String,
    pub digest: String,
    pub scope: Option<ControlScope>,
}

#[derive(Debug, Clone)]
pub struct IssuedKey {
    pub record: ApiKeyRecord,
    pub secret: String,
}

impl SqliteStore {
    pub async fn list_api_keys(&self, kind: ApiKeyKind) -> Result<Vec<ApiKeyRecord>, AppError> {
        let rows = sqlx::query("SELECT * FROM api_keys WHERE kind = ? ORDER BY created_at")
            .bind(kind.as_str())
            .fetch_all(&self.pool)
            .await
            .map_err(db_error)?;
        rows.iter().map(parse_key).collect()
    }

    pub async fn create_api_key(&self, input: CreateKeyInput) -> Result<ApiKeyRecord, AppError> {
        let timestamp = now();
        let id = new_id();
        let result = sqlx::query(
            "INSERT INTO api_keys (id, kind, name, prefix, digest, scope, created_at)
             VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&id)
        .bind(input.kind.as_str())
        .bind(&input.name)
        .bind(&input.prefix)
        .bind(&input.digest)
        .bind(input.scope.map(|scope| scope.as_str()))
        .bind(time::to_iso(timestamp))
        .execute(&self.pool)
        .await;
        if let Err(error) = result {
            if is_unique_violation(&error) {
                return Err(AppError::new(
                    ErrorCode::Conflict,
                    "This key already exists",
                ));
            }
            return Err(db_error(error));
        }
        Ok(ApiKeyRecord {
            id,
            kind: input.kind,
            name: input.name,
            prefix: input.prefix,
            scope: input.scope,
            created_at: timestamp,
            last_used_at: None,
            revoked_at: None,
        })
    }

    pub async fn get_api_key(
        &self,
        id: &str,
        kind: ApiKeyKind,
    ) -> Result<Option<ApiKeyRecord>, AppError> {
        let row = sqlx::query("SELECT * FROM api_keys WHERE id = ? AND kind = ?")
            .bind(id)
            .bind(kind.as_str())
            .fetch_optional(&self.pool)
            .await
            .map_err(db_error)?;
        row.as_ref().map(parse_key).transpose()
    }

    /// Authentication path: digest lookup, then a revoked check by the caller.
    pub async fn get_api_key_by_digest(
        &self,
        kind: ApiKeyKind,
        digest: &str,
    ) -> Result<Option<StoredApiKey>, AppError> {
        let row = sqlx::query("SELECT * FROM api_keys WHERE kind = ? AND digest = ?")
            .bind(kind.as_str())
            .bind(digest)
            .fetch_optional(&self.pool)
            .await
            .map_err(db_error)?;
        let Some(row) = row else { return Ok(None) };
        Ok(Some(StoredApiKey {
            record: parse_key(&row)?,
            digest: row.get("digest"),
        }))
    }

    pub async fn revoke_api_key(&self, id: &str, kind: ApiKeyKind) -> Result<(), AppError> {
        let result = sqlx::query(
            "UPDATE api_keys SET revoked_at = COALESCE(revoked_at, ?) WHERE id = ? AND kind = ?",
        )
        .bind(time::now_iso())
        .bind(id)
        .bind(kind.as_str())
        .execute(&self.pool)
        .await
        .map_err(db_error)?;
        if result.rows_affected() == 0 {
            return Err(AppError::not_found("API key not found"));
        }
        Ok(())
    }

    pub async fn touch_api_key(&self, id: &str) -> Result<(), AppError> {
        sqlx::query("UPDATE api_keys SET last_used_at = ? WHERE id = ?")
            .bind(time::now_iso())
            .bind(id)
            .execute(&self.pool)
            .await
            .map_err(db_error)?;
        Ok(())
    }

    pub async fn count_api_keys(&self, kind: ApiKeyKind) -> Result<i64, AppError> {
        sqlx::query_scalar("SELECT COUNT(*) FROM api_keys WHERE kind = ? AND revoked_at IS NULL")
            .bind(kind.as_str())
            .fetch_one(&self.pool)
            .await
            .map_err(db_error)
    }
}

fn parse_key(row: &sqlx::sqlite::SqliteRow) -> Result<ApiKeyRecord, AppError> {
    let kind: String = row.get("kind");
    let kind = match kind.as_str() {
        "control" => ApiKeyKind::Control,
        "access" => ApiKeyKind::Access,
        other => return Err(AppError::internal(format!("unknown key kind: {other}"))),
    };
    let scope: Option<String> = row.get("scope");
    let scope = match scope.as_deref() {
        Some("admin") => Some(ControlScope::Admin),
        Some("agent") => Some(ControlScope::Agent),
        _ => None,
    };
    Ok(ApiKeyRecord {
        id: row.get("id"),
        kind,
        name: row.get("name"),
        prefix: row.get("prefix"),
        scope,
        created_at: parse_iso(&row.get::<String, _>("created_at")),
        last_used_at: row
            .get::<Option<String>, _>("last_used_at")
            .map(|value| parse_iso(&value)),
        revoked_at: row
            .get::<Option<String>, _>("revoked_at")
            .map(|value| parse_iso(&value)),
    })
}
