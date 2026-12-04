//! Hosted CLI records: argv allow-lists, runtime mode and credential bindings.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use sqlx::Row;

use toolhome_core::error::{AppError, ErrorCode};
use toolhome_core::models::{new_id, now, validate_slug};

use crate::servers::{db_error, is_unique_violation};
use crate::{SqliteStore, parse_iso, time};

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct AllowList {
    #[serde(default)]
    pub allow: Vec<Vec<String>>,
    #[serde(default)]
    pub deny: Vec<Vec<String>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExecutionMode {
    Host,
    Docker,
}

impl ExecutionMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Host => "host",
            Self::Docker => "docker",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum AuthStrategy {
    #[default]
    None,
    AzureServicePrincipal,
    TailscaleAuthKey,
}

impl AuthStrategy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::AzureServicePrincipal => "azure-service-principal",
            Self::TailscaleAuthKey => "tailscale-auth-key",
        }
    }

    pub fn parse(value: &str) -> Self {
        match value {
            "azure-service-principal" => Self::AzureServicePrincipal,
            "tailscale-auth-key" => Self::TailscaleAuthKey,
            _ => Self::None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ContainerVolume {
    pub source: String,
    pub target: String,
    #[serde(default)]
    pub read_only: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProbeSpec {
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CliRecord {
    pub id: String,
    pub slug: String,
    pub name: String,
    pub command: String,
    pub execution_mode: ExecutionMode,
    pub entrypoint: Option<String>,
    pub auth_strategy: AuthStrategy,
    pub container_volumes: Vec<ContainerVolume>,
    pub platform: Option<String>,
    pub allow_list: AllowList,
    pub credential_bindings: BTreeMap<String, String>,
    pub interactive: bool,
    pub credential_id: Option<String>,
    pub probe: Option<ProbeSpec>,
    pub enabled: bool,
    pub timeout_ms: i64,
    pub max_output_bytes: i64,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub updated_at: chrono::DateTime<chrono::Utc>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateCliInput {
    pub slug: String,
    pub name: String,
    pub command: String,
    #[serde(default = "default_mode")]
    pub execution_mode: ExecutionMode,
    #[serde(default)]
    pub entrypoint: Option<String>,
    #[serde(default)]
    pub auth_strategy: AuthStrategy,
    #[serde(default)]
    pub container_volumes: Vec<ContainerVolume>,
    #[serde(default)]
    pub platform: Option<String>,
    #[serde(default)]
    pub allow_list: AllowList,
    #[serde(default)]
    pub credential_bindings: BTreeMap<String, String>,
    #[serde(default)]
    pub interactive: bool,
    #[serde(default)]
    pub credential_id: Option<String>,
    #[serde(default)]
    pub probe: Option<ProbeSpec>,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    #[serde(default = "default_timeout")]
    pub timeout_ms: i64,
    #[serde(default = "default_output")]
    pub max_output_bytes: i64,
}

fn default_mode() -> ExecutionMode {
    ExecutionMode::Host
}
fn default_enabled() -> bool {
    true
}
fn default_timeout() -> i64 {
    120_000
}
fn default_output() -> i64 {
    65_536
}

impl CreateCliInput {
    pub fn validate(&self) -> Result<(), AppError> {
        validate_slug(&self.slug)?;
        if self.name.trim().is_empty() || self.name.chars().count() > 120 {
            return Err(AppError::invalid(
                "name must be between 1 and 120 characters",
            ));
        }
        if self.command.trim().is_empty() {
            return Err(AppError::invalid("command must not be empty"));
        }
        if !(1_000..=86_400_000).contains(&self.timeout_ms) {
            return Err(AppError::invalid(
                "timeoutMs must be between 1000 and 86400000",
            ));
        }
        if !(1_024..=16_777_216).contains(&self.max_output_bytes) {
            return Err(AppError::invalid(
                "maxOutputBytes must be between 1024 and 16777216",
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateCliInput {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub allow_list: Option<AllowList>,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub timeout_ms: Option<i64>,
    #[serde(default)]
    pub max_output_bytes: Option<i64>,
    #[serde(default)]
    pub credential_id: Option<Option<String>>,
}

impl SqliteStore {
    pub async fn list_clis(&self) -> Result<Vec<CliRecord>, AppError> {
        let rows = sqlx::query("SELECT * FROM clis ORDER BY slug")
            .fetch_all(&self.pool)
            .await
            .map_err(db_error)?;
        rows.iter().map(parse_cli).collect()
    }

    pub async fn get_cli(&self, id: &str) -> Result<Option<CliRecord>, AppError> {
        let row = sqlx::query("SELECT * FROM clis WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.pool)
            .await
            .map_err(db_error)?;
        row.as_ref().map(parse_cli).transpose()
    }

    pub async fn get_cli_by_slug(&self, slug: &str) -> Result<Option<CliRecord>, AppError> {
        let row = sqlx::query("SELECT * FROM clis WHERE slug = ?")
            .bind(slug)
            .fetch_optional(&self.pool)
            .await
            .map_err(db_error)?;
        row.as_ref().map(parse_cli).transpose()
    }

    pub async fn create_cli(&self, input: CreateCliInput) -> Result<CliRecord, AppError> {
        input.validate()?;
        let timestamp = now();
        let record = CliRecord {
            id: new_id(),
            slug: input.slug,
            name: input.name,
            command: input.command,
            execution_mode: input.execution_mode,
            entrypoint: input.entrypoint,
            auth_strategy: input.auth_strategy,
            container_volumes: input.container_volumes,
            platform: input.platform,
            allow_list: input.allow_list,
            credential_bindings: input.credential_bindings,
            interactive: input.interactive,
            credential_id: input.credential_id,
            probe: input.probe,
            enabled: input.enabled,
            timeout_ms: input.timeout_ms,
            max_output_bytes: input.max_output_bytes,
            created_at: timestamp,
            updated_at: timestamp,
        };
        let result = sqlx::query(
            "INSERT INTO clis
             (id, slug, name, command, execution_mode, entrypoint, auth_strategy,
              container_volumes_json, platform, allow_list_json, credential_bindings_json,
              interactive, credential_id, probe_json, enabled, timeout_ms, max_output_bytes,
              created_at, updated_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&record.id)
        .bind(&record.slug)
        .bind(&record.name)
        .bind(&record.command)
        .bind(record.execution_mode.as_str())
        .bind(&record.entrypoint)
        .bind(record.auth_strategy.as_str())
        .bind(json(&record.container_volumes))
        .bind(&record.platform)
        .bind(json(&record.allow_list))
        .bind(json(&record.credential_bindings))
        .bind(i64::from(record.interactive))
        .bind(&record.credential_id)
        .bind(record.probe.as_ref().map(json))
        .bind(i64::from(record.enabled))
        .bind(record.timeout_ms)
        .bind(record.max_output_bytes)
        .bind(time::to_iso(record.created_at))
        .bind(time::to_iso(record.updated_at))
        .execute(&self.pool)
        .await;
        if let Err(error) = result {
            if is_unique_violation(&error) {
                return Err(AppError::new(
                    ErrorCode::Conflict,
                    format!("A CLI with slug \"{}\" already exists", record.slug),
                ));
            }
            return Err(db_error(error));
        }
        Ok(record)
    }

    pub async fn update_cli(&self, id: &str, input: UpdateCliInput) -> Result<CliRecord, AppError> {
        let mut record = self
            .get_cli(id)
            .await?
            .ok_or_else(|| AppError::new(ErrorCode::CliNotFound, "CLI not found"))?;
        if let Some(name) = input.name {
            record.name = name;
        }
        if let Some(command) = input.command {
            record.command = command;
        }
        if let Some(allow_list) = input.allow_list {
            record.allow_list = allow_list;
        }
        if let Some(enabled) = input.enabled {
            record.enabled = enabled;
        }
        if let Some(timeout) = input.timeout_ms {
            record.timeout_ms = timeout;
        }
        if let Some(bytes) = input.max_output_bytes {
            record.max_output_bytes = bytes;
        }
        if let Some(credential_id) = input.credential_id {
            record.credential_id = credential_id;
        }
        record.updated_at = now();
        sqlx::query(
            "UPDATE clis SET name = ?, command = ?, allow_list_json = ?, enabled = ?,
             timeout_ms = ?, max_output_bytes = ?, credential_id = ?, updated_at = ? WHERE id = ?",
        )
        .bind(&record.name)
        .bind(&record.command)
        .bind(json(&record.allow_list))
        .bind(i64::from(record.enabled))
        .bind(record.timeout_ms)
        .bind(record.max_output_bytes)
        .bind(&record.credential_id)
        .bind(time::to_iso(record.updated_at))
        .bind(&record.id)
        .execute(&self.pool)
        .await
        .map_err(db_error)?;
        Ok(record)
    }

    pub async fn delete_cli(&self, id: &str) -> Result<(), AppError> {
        let result = sqlx::query("DELETE FROM clis WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await
            .map_err(db_error)?;
        if result.rows_affected() == 0 {
            return Err(AppError::new(ErrorCode::CliNotFound, "CLI not found"));
        }
        Ok(())
    }
}

fn json<T: Serialize + ?Sized>(value: &T) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "null".to_string())
}

fn parse_cli(row: &sqlx::sqlite::SqliteRow) -> Result<CliRecord, AppError> {
    let mode: String = row.get("execution_mode");
    let auth: String = row.get("auth_strategy");
    Ok(CliRecord {
        id: row.get("id"),
        slug: row.get("slug"),
        name: row.get("name"),
        command: row.get("command"),
        execution_mode: if mode == "docker" {
            ExecutionMode::Docker
        } else {
            ExecutionMode::Host
        },
        entrypoint: row.get("entrypoint"),
        auth_strategy: AuthStrategy::parse(&auth),
        container_volumes: serde_json::from_str(&row.get::<String, _>("container_volumes_json"))
            .unwrap_or_default(),
        platform: row.get("platform"),
        allow_list: serde_json::from_str(&row.get::<String, _>("allow_list_json"))
            .unwrap_or_default(),
        credential_bindings: serde_json::from_str(
            &row.get::<String, _>("credential_bindings_json"),
        )
        .unwrap_or_default(),
        interactive: row.get::<i64, _>("interactive") != 0,
        credential_id: row.get("credential_id"),
        probe: row
            .get::<Option<String>, _>("probe_json")
            .and_then(|value| serde_json::from_str(&value).ok()),
        enabled: row.get::<i64, _>("enabled") != 0,
        timeout_ms: row.get("timeout_ms"),
        max_output_bytes: row.get("max_output_bytes"),
        created_at: parse_iso(&row.get::<String, _>("created_at")),
        updated_at: parse_iso(&row.get::<String, _>("updated_at")),
    })
}
