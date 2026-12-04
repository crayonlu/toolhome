//! Credential records: payloads are encrypted before they reach a column.

use sqlx::Row;

use toolhome_core::error::{AppError, ErrorCode};
use toolhome_core::models::{
    CreateCredentialInput, CredentialPayload, CredentialRecord, CredentialStatus, CredentialType,
    UpdateCredentialInput, new_id, now,
};

use crate::servers::{db_error, is_unique_violation};
use crate::{SqliteStore, parse_iso, time};

#[derive(Debug, Clone)]
pub struct StoredCredential {
    pub record: CredentialRecord,
    pub payload: CredentialPayload,
}

#[derive(Debug, Clone)]
pub struct StoredCredentialPayload {
    pub id: String,
    pub name: String,
    pub payload: CredentialPayload,
}

impl SqliteStore {
    pub async fn list_credentials(&self) -> Result<Vec<CredentialRecord>, AppError> {
        let rows = sqlx::query("SELECT * FROM credentials ORDER BY name")
            .fetch_all(&self.pool)
            .await
            .map_err(db_error)?;
        rows.iter().map(parse_credential).collect()
    }

    pub async fn get_credential(&self, id: &str) -> Result<Option<CredentialRecord>, AppError> {
        let row = sqlx::query("SELECT * FROM credentials WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.pool)
            .await
            .map_err(db_error)?;
        row.as_ref().map(parse_credential).transpose()
    }

    pub async fn get_credential_by_name(
        &self,
        name: &str,
    ) -> Result<Option<CredentialRecord>, AppError> {
        let row =
            sqlx::query("SELECT * FROM credentials WHERE name = ? ORDER BY created_at LIMIT 1")
                .bind(name)
                .fetch_optional(&self.pool)
                .await
                .map_err(db_error)?;
        row.as_ref().map(parse_credential).transpose()
    }

    /// Decrypts the payload. Callers that only need metadata use
    /// `get_credential` so the plaintext never leaves the store unnecessarily.
    pub async fn get_credential_payload(
        &self,
        id: &str,
    ) -> Result<Option<StoredCredentialPayload>, AppError> {
        let row = sqlx::query("SELECT id, name, encrypted_payload FROM credentials WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.pool)
            .await
            .map_err(db_error)?;
        let Some(row) = row else { return Ok(None) };
        let encrypted: String = row.get("encrypted_payload");
        let value = self.secrets.decrypt(&encrypted).map_err(|_| {
            AppError::new(
                ErrorCode::Internal,
                "Stored credentials cannot be decrypted with TOOLHOME_MASTER_KEY",
            )
        })?;
        let payload: CredentialPayload = serde_json::from_value(value)
            .map_err(|error| AppError::internal(format!("invalid credential payload: {error}")))?;
        Ok(Some(StoredCredentialPayload {
            id: row.get("id"),
            name: row.get("name"),
            payload,
        }))
    }

    pub async fn create_credential(
        &self,
        input: CreateCredentialInput,
    ) -> Result<CredentialRecord, AppError> {
        if input.name.trim().is_empty() || input.name.chars().count() > 120 {
            return Err(AppError::invalid(
                "name must be between 1 and 120 characters",
            ));
        }
        input.payload.validate()?;
        let timestamp = now();
        let id = new_id();
        let payload = serde_json::to_value(&input.payload)
            .map_err(|error| AppError::internal(error.to_string()))?;
        let encrypted = self.secrets.encrypt(&payload);
        let status = status_for(&input.payload, timestamp);
        let expires_at = match &input.payload {
            CredentialPayload::OAuth(oauth) => oauth.expires_at,
            _ => None,
        };
        let result = sqlx::query(
            "INSERT INTO credentials (id, name, type, encrypted_payload, status, expires_at, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&id)
        .bind(&input.name)
        .bind(input.payload.kind().as_str())
        .bind(encrypted)
        .bind(status.as_str())
        .bind(expires_at.map(time::to_iso))
        .bind(time::to_iso(timestamp))
        .bind(time::to_iso(timestamp))
        .execute(&self.pool)
        .await;
        if let Err(error) = result {
            if is_unique_violation(&error) {
                return Err(AppError::new(
                    ErrorCode::Conflict,
                    "A credential with this name already exists",
                ));
            }
            return Err(db_error(error));
        }
        Ok(CredentialRecord {
            id,
            name: input.name,
            credential_type: input.payload.kind(),
            status,
            expires_at,
            created_at: timestamp,
            updated_at: timestamp,
        })
    }

    pub async fn update_credential(
        &self,
        id: &str,
        input: UpdateCredentialInput,
    ) -> Result<CredentialRecord, AppError> {
        let existing = self
            .get_credential(id)
            .await?
            .ok_or_else(|| AppError::new(ErrorCode::CredentialNotFound, "Credential not found"))?;
        let name = input.name.unwrap_or_else(|| existing.name.clone());
        if name.trim().is_empty() || name.chars().count() > 120 {
            return Err(AppError::invalid(
                "name must be between 1 and 120 characters",
            ));
        }
        let timestamp = now();
        let (payload, credential_type, status, expires_at) = match input.payload {
            Some(payload) => {
                payload.validate()?;
                let status = status_for(&payload, timestamp);
                let expires_at = match &payload {
                    CredentialPayload::OAuth(oauth) => oauth.expires_at,
                    _ => None,
                };
                let kind = payload.kind();
                (Some(payload), kind, status, expires_at)
            }
            None => (
                None,
                existing.credential_type,
                existing.status.clone(),
                existing.expires_at,
            ),
        };
        match payload {
            Some(payload) => {
                let value = serde_json::to_value(&payload)
                    .map_err(|error| AppError::internal(error.to_string()))?;
                let encrypted = self.secrets.encrypt(&value);
                sqlx::query(
                    "UPDATE credentials SET name = ?, type = ?, encrypted_payload = ?, status = ?,
                     expires_at = ?, updated_at = ? WHERE id = ?",
                )
                .bind(&name)
                .bind(credential_type.as_str())
                .bind(encrypted)
                .bind(status.as_str())
                .bind(expires_at.map(time::to_iso))
                .bind(time::to_iso(timestamp))
                .bind(id)
                .execute(&self.pool)
                .await
                .map_err(db_error)?;
            }
            None => {
                sqlx::query("UPDATE credentials SET name = ?, updated_at = ? WHERE id = ?")
                    .bind(&name)
                    .bind(time::to_iso(timestamp))
                    .bind(id)
                    .execute(&self.pool)
                    .await
                    .map_err(db_error)?;
            }
        }
        Ok(CredentialRecord {
            id: id.to_string(),
            name,
            credential_type,
            status,
            expires_at,
            created_at: existing.created_at,
            updated_at: timestamp,
        })
    }

    /// Deleting a credential clears `credential_id` on attached servers/CLIs
    /// through `ON DELETE SET NULL`, matching the TypeScript store. The control
    /// layer invalidates those upstreams afterwards.
    pub async fn delete_credential(&self, id: &str) -> Result<(), AppError> {
        let result = sqlx::query("DELETE FROM credentials WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await
            .map_err(db_error)?;
        if result.rows_affected() == 0 {
            return Err(AppError::new(
                ErrorCode::CredentialNotFound,
                "Credential not found",
            ));
        }
        Ok(())
    }
}

fn status_for(
    payload: &CredentialPayload,
    timestamp: chrono::DateTime<chrono::Utc>,
) -> CredentialStatus {
    match payload {
        CredentialPayload::OAuth(oauth) => {
            if oauth.access_token.is_none() {
                CredentialStatus::Pending
            } else if oauth.expires_at.is_some_and(|expiry| expiry <= timestamp) {
                CredentialStatus::Expired
            } else {
                CredentialStatus::Ready
            }
        }
        _ => CredentialStatus::Ready,
    }
}

fn parse_credential(row: &sqlx::sqlite::SqliteRow) -> Result<CredentialRecord, AppError> {
    let kind: String = row.get("type");
    let credential_type = CredentialType::parse(&kind)
        .ok_or_else(|| AppError::internal(format!("unknown credential type: {kind}")))?;
    let status: String = row.get("status");
    let status = match status.as_str() {
        "ready" => CredentialStatus::Ready,
        "expired" => CredentialStatus::Expired,
        "invalid" => CredentialStatus::Invalid,
        "pending" => CredentialStatus::Pending,
        other => {
            return Err(AppError::internal(format!(
                "unknown credential status: {other}"
            )));
        }
    };
    Ok(CredentialRecord {
        id: row.get("id"),
        name: row.get("name"),
        credential_type,
        status,
        expires_at: row
            .get::<Option<String>, _>("expires_at")
            .map(|value| parse_iso(&value)),
        created_at: parse_iso(&row.get::<String, _>("created_at")),
        updated_at: parse_iso(&row.get::<String, _>("updated_at")),
    })
}
