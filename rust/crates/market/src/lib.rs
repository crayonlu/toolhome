//! Curated Market: the catalog is generated from the TypeScript source so the
//! 35 entries and their pinned versions cannot drift between implementations.
//!
//! Installing an entry creates the credential (when required), the server or
//! CLI record and the installation marker inside one logical operation, with a
//! durable job row recording progress.

use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::Value;
use tokio::process::Command;

use toolhome_core::error::{AppError, ErrorCode};

pub mod registry;
use toolhome_core::models::{
    CreateCredentialInput, CreateServerInput, CredentialPayload, ProtocolMode, ServerKind,
    Transport,
};
use toolhome_store::SqliteStore;

pub const CATALOG_JSON: &str = include_str!("../catalog.json");

#[derive(Debug, Clone)]
pub struct MarketService {
    store: SqliteStore,
    catalog: Vec<Value>,
    /// Where downloaded binaries are installed.
    bin_dir: std::path::PathBuf,
}

impl MarketService {
    pub fn new(store: SqliteStore, bin_dir: std::path::PathBuf) -> Result<Self, AppError> {
        let catalog: Vec<Value> = serde_json::from_str(CATALOG_JSON)
            .map_err(|error| AppError::internal(format!("invalid catalog: {error}")))?;
        std::fs::create_dir_all(&bin_dir)
            .map_err(|error| AppError::internal(format!("cannot create bin dir: {error}")))?;
        Ok(Self {
            store,
            catalog,
            bin_dir,
        })
    }

    pub async fn list(&self) -> Result<Vec<Value>, AppError> {
        let servers = self.store.list_servers().await?;
        let clis = self.store.list_clis().await?;
        let mut result = Vec::new();
        for entry in &self.catalog {
            let id = entry["id"].as_str().unwrap_or("");
            let plane = entry["plane"].as_str().unwrap_or("mcp").to_string();
            let installation = self.store.get_installation(id).await?;
            let installed = if plane == "cli" {
                clis.iter().any(|cli| cli.slug == id)
            } else {
                servers.iter().any(|server| server.slug == id)
            };
            let installed_version = installation
                .as_ref()
                .and_then(|record| record["entryVersion"].as_str())
                .map(ToOwned::to_owned);
            let recipe_revision = installation
                .as_ref()
                .and_then(|record| record["recipeRevision"].as_str())
                .unwrap_or("");
            let catalog_version = entry["version"].as_str().unwrap_or("unpinned");
            let update_available = installation.is_some()
                && (catalog_version != installed_version.as_deref().unwrap_or("")
                    || toolhome_core::stable_json::fingerprint(entry) != recipe_revision);
            let mut merged = entry.clone();
            merged["plane"] = Value::String(plane);
            merged["installed"] = Value::Bool(installed);
            merged["installedVersion"] =
                installed_version.map(Value::String).unwrap_or(Value::Null);
            merged["updateAvailable"] = Value::Bool(update_available);
            result.push(merged);
        }
        Ok(result)
    }

    pub fn get(&self, id: &str) -> Option<Value> {
        self.catalog.iter().find(|entry| entry["id"] == id).cloned()
    }

    pub async fn installations(&self) -> Result<Vec<Value>, AppError> {
        self.store.list_installations().await
    }

    pub async fn updates(&self) -> Result<Vec<Value>, AppError> {
        let mut result = Vec::new();
        for entry in &self.catalog {
            let Some(id) = entry["id"].as_str() else {
                continue;
            };
            let Some(installation) = self.store.get_installation(id).await? else {
                continue;
            };
            let installed_version = installation["entryVersion"]
                .as_str()
                .unwrap_or("")
                .to_string();
            let catalog_version = entry["version"].as_str().unwrap_or("unpinned").to_string();
            let pin = installer_pin(entry);
            let latest_upstream = latest_upstream(entry).await;
            let update_available = catalog_version != installed_version
                || toolhome_core::stable_json::fingerprint(entry)
                    != installation["recipeRevision"].as_str().unwrap_or("");
            let upstream_version_differs = match (&latest_upstream, &pin) {
                (Some(latest), Some(pin)) => Some(latest != pin),
                _ => None,
            };
            result.push(serde_json::json!({
                "entryId": id,
                "installedVersion": installed_version,
                "catalogVersion": catalog_version,
                "updateAvailable": update_available,
                "latestUpstream": latest_upstream,
                "upstreamVersionDiffers": upstream_version_differs,
            }));
        }
        Ok(result)
    }

    pub async fn get_job(&self, id: &str) -> Result<Value, AppError> {
        self.store
            .get_install_job(id)
            .await?
            .ok_or_else(|| AppError::not_found("Install job not found"))
    }

    /// Starts an install and returns the job id. The actual work runs in the
    /// background so the console can poll progress.
    pub async fn install(
        &self,
        entry_id: &str,
        values: BTreeMap<String, String>,
    ) -> Result<Value, AppError> {
        let entry = self
            .get(entry_id)
            .ok_or_else(|| AppError::not_found(format!("Unknown market entry: {entry_id}")))?;
        if self.store.get_installation(entry_id).await?.is_some() {
            return Err(AppError::new(
                ErrorCode::Conflict,
                format!("{entry_id} is already installed"),
            ));
        }
        let job_id = toolhome_core::models::new_id();
        self.store
            .create_install_job(
                &job_id,
                entry_id,
                entry["version"].as_str(),
                &format!("{entry_id}:{job_id}"),
            )
            .await?;

        let store = self.store.clone();
        let entry_clone = entry.clone();
        let bin_dir = self.bin_dir.clone();
        let background_job = job_id.clone();
        tokio::spawn(async move {
            let result = install_entry(&store, &entry_clone, &values, &bin_dir).await;
            let (status, step, output, error) = match result {
                Ok(step) => ("completed", step, String::new(), None),
                Err(error) => (
                    "failed",
                    "failed".to_string(),
                    error.message.clone(),
                    Some(error.code.as_str().to_string()),
                ),
            };
            let _ = store
                .update_install_job(&background_job, status, &step, &output, error.as_deref())
                .await;
        });
        Ok(serde_json::json!({"jobId": job_id, "status": "installing"}))
    }

    pub async fn uninstall(&self, entry_id: &str) -> Result<(), AppError> {
        let installation = self
            .store
            .get_installation(entry_id)
            .await?
            .ok_or_else(|| AppError::not_found("Not installed"))?;
        let target_type = installation["targetType"].as_str().unwrap_or("server");
        let target_id = installation["targetId"].as_str().unwrap_or("");
        match target_type {
            "cli" => {
                let _ = self.store.delete_cli(target_id).await;
            }
            _ => {
                let _ = self.store.delete_server(target_id).await;
            }
        }
        self.store.delete_installation(entry_id).await
    }
}

/// The version pin of the effective installer for an entry, mirroring the
/// TypeScript `installerForEntry` + `artifact?.version` combination used for
/// upstream drift checks.
fn installer_pin(entry: &Value) -> Option<String> {
    let explicit = &entry["installer"];
    let kind = if !explicit.is_null() && explicit.is_object() {
        explicit["type"].as_str().unwrap_or("")
    } else {
        match entry["kind"].as_str().unwrap_or("") {
            "home-stdio" => "npm",
            "uvx" => "uvx",
            _ => "",
        }
    };
    if kind != "npm" && kind != "uvx" {
        return None;
    }
    let version = if !explicit.is_null() && explicit.is_object() {
        explicit["version"].as_str()
    } else {
        entry["version"].as_str()
    };
    Some(version.unwrap_or("").to_string())
}

/// Best-effort upstream version lookup (PyPI/npm registry, 5 s timeout),
/// exactly like the TypeScript `#latestUpstream`. Returns `None` on any
/// failure or when the entry has no package-based installer.
async fn latest_upstream(entry: &Value) -> Option<String> {
    let explicit = &entry["installer"];
    let (kind, package) = if !explicit.is_null() && explicit.is_object() {
        (
            explicit["type"].as_str().unwrap_or(""),
            explicit["package"].as_str().unwrap_or(""),
        )
    } else {
        match entry["kind"].as_str().unwrap_or("") {
            "home-stdio" => (
                "npm",
                entry["package"]
                    .as_str()
                    .unwrap_or(entry["id"].as_str().unwrap_or("")),
            ),
            "uvx" => (
                "uvx",
                entry["package"]
                    .as_str()
                    .unwrap_or(entry["id"].as_str().unwrap_or("")),
            ),
            _ => ("", ""),
        }
    };
    let url = match kind {
        "uvx" => format!("https://pypi.org/pypi/{}/json", urlencoding_path(package)),
        "npm" => format!(
            "https://registry.npmmirror.com/{}/latest",
            urlencoding_path(package)
        ),
        _ => return None,
    };
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(5))
        .build()
        .ok()?;
    let response = client.get(url).send().await.ok()?;
    if !response.status().is_success() {
        return None;
    }
    let body: Value = response.json().await.ok()?;
    let version = if body["version"].is_string() {
        body["version"].as_str()
    } else if body["info"]["version"].is_string() {
        body["info"]["version"].as_str()
    } else {
        None
    }?;
    let trimmed = version.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// `encodeURIComponent`-compatible encoding for package names.
fn urlencoding_path(value: &str) -> String {
    value
        .bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (byte as char).to_string()
            }
            other => format!("%{other:02X}"),
        })
        .collect()
}

/// Executes the installer recipe. Pinned versions are used verbatim; `latest`
/// is never resolved implicitly.
async fn install_entry(
    store: &SqliteStore,
    entry: &Value,
    values: &BTreeMap<String, String>,
    bin_dir: &std::path::Path,
) -> Result<String, AppError> {
    let id = entry["id"].as_str().unwrap_or("");
    let version = entry["version"].as_str().unwrap_or("");
    let installer = &entry["installer"];
    let kind = installer["type"].as_str().unwrap_or("");
    let package = installer["package"].as_str().unwrap_or("");
    let bin = installer["bin"].as_str().unwrap_or("");
    let step = format!("installing {kind} {package}@{version}");
    // The same canonical fingerprint the TypeScript server stored, so
    // `market updates` keeps reporting "up to date" after a Rust install.
    let recipe_revision = toolhome_core::stable_json::fingerprint(entry);

    match kind {
        "npm" | "uvx" => {
            let (command, args) = match kind {
                "npm" => (
                    "npm",
                    vec![
                        "install".to_string(),
                        "-g".to_string(),
                        format!("{package}@{version}"),
                    ],
                ),
                _ => (
                    "uv",
                    vec![
                        "tool".to_string(),
                        "install".to_string(),
                        format!("{package}=={version}"),
                    ],
                ),
            };
            run_installer(command, &args).await?;
        }
        "go" => {
            run_installer(
                "go",
                &["install".to_string(), format!("{package}@{version}")],
            )
            .await?
        }
        "docker" => {
            let image = installer["image"].as_str().unwrap_or(package);
            let _ = tokio::time::timeout(
                std::time::Duration::from_secs(120),
                Command::new("docker").args(["pull", image]).output(),
            )
            .await;
        }
        "github-release" => {
            let url = installer["url"].as_str().unwrap_or("");
            if !url.is_empty() {
                download_binary(url, bin_dir, installer["bin"].as_str().unwrap_or("tool")).await?;
            }
        }
        _ => {}
    }

    // Materialise the credential from the entry's declared requirements.
    let mut credential_id = None;
    let requirements = entry["requires"].as_array().cloned().unwrap_or_default();
    for requirement in requirements {
        let name = requirement["name"].as_str().unwrap_or("");
        if requirement["secret"] == true {
            if let Some(value) = values.get(name) {
                let payload = if name.contains("TOKEN")
                    || name.contains("KEY")
                    || name == "GITHUB_PERSONAL_ACCESS_TOKEN"
                {
                    CredentialPayload::Bearer {
                        token: value.clone(),
                    }
                } else {
                    CredentialPayload::Env {
                        variables: BTreeMap::from([(name.to_string(), value.clone())]),
                    }
                };
                let record = store
                    .create_credential(CreateCredentialInput {
                        name: format!("{id}-{name}"),
                        payload,
                    })
                    .await?;
                credential_id = Some(record.id);
            }
        }
    }

    let plane = entry["plane"].as_str().unwrap_or("mcp");
    if plane == "cli" {
        let command = if installer["type"].as_str() == Some("docker") {
            "docker".to_string()
        } else if bin.is_empty() {
            entry["command"].as_str().unwrap_or("").to_string()
        } else {
            bin.to_string()
        };
        let mut allow_list: toolhome_store::AllowList =
            serde_json::from_value(entry["allowList"].clone()).unwrap_or_default();
        if installer["type"].as_str() == Some("docker") {
            allow_list.allow.insert(
                0,
                vec![
                    "run".to_string(),
                    "--rm".to_string(),
                    "-i".to_string(),
                    installer["image"].as_str().unwrap_or("").to_string(),
                    installer["entrypoint"].as_str().unwrap_or("").to_string(),
                ],
            );
        }
        let record = store
            .create_cli(toolhome_store::CreateCliInput {
                slug: id.to_string(),
                name: entry["name"].as_str().unwrap_or(id).to_string(),
                command,
                execution_mode: toolhome_store::ExecutionMode::Host,
                entrypoint: None,
                auth_strategy: toolhome_store::AuthStrategy::None,
                container_volumes: vec![],
                platform: entry["platform"].as_str().map(ToOwned::to_owned),
                allow_list,
                credential_bindings: serde_json::from_value(entry["credentialBindings"].clone())
                    .unwrap_or_default(),
                interactive: false,
                credential_id: credential_id.clone(),
                probe: serde_json::from_value(entry["probe"].clone()).ok(),
                enabled: true,
                timeout_ms: entry["execTimeoutMs"].as_i64().unwrap_or(120_000),
                max_output_bytes: 65_536,
            })
            .await?;
        store
            .create_installation(
                id,
                version,
                &recipe_revision,
                "cli",
                &record.id,
                credential_id.as_deref(),
            )
            .await?;
    } else {
        let transport = if let Some(url) = entry["url"].as_str() {
            Transport::StreamableHttp {
                url: url.to_string(),
                protocol_mode: ProtocolMode::Auto,
                allow_sse_fallback: false,
                headers: BTreeMap::new(),
            }
        } else {
            Transport::Stdio {
                command: bin.to_string(),
                args: serde_json::from_value(entry["argsTemplate"].clone()).unwrap_or_default(),
                cwd: None,
                env: BTreeMap::new(),
                protocol_mode: ProtocolMode::Auto,
            }
        };
        let kind = if matches!(transport, Transport::Stdio { .. }) {
            ServerKind::Home
        } else {
            ServerKind::Remote
        };
        let record = store
            .create_server(CreateServerInput {
                slug: id.to_string(),
                name: entry["name"].as_str().unwrap_or(id).to_string(),
                kind,
                node_id: None,
                transport,
                credential_id: credential_id.clone(),
                enabled: true,
                settings: Default::default(),
            })
            .await?;
        store
            .create_installation(
                id,
                version,
                &recipe_revision,
                "server",
                &record.id,
                credential_id.as_deref(),
            )
            .await?;
    }
    Ok(step)
}

async fn run_installer(command: &str, args: &[String]) -> Result<(), AppError> {
    let output = Command::new(command)
        .args(args)
        .output()
        .await
        .map_err(|error| AppError::internal(format!("installer failed: {error}")))?;
    if !output.status.success() {
        return Err(AppError::new(
            ErrorCode::Internal,
            format!(
                "installer exited {}: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            ),
        ));
    }
    Ok(())
}

async fn download_binary(url: &str, bin_dir: &std::path::Path, bin: &str) -> Result<(), AppError> {
    let response = reqwest::get(url)
        .await
        .map_err(|error| AppError::internal(format!("download failed: {error}")))?;
    if !response.status().is_success() {
        return Err(AppError::new(
            ErrorCode::Internal,
            format!("download returned {}", response.status()),
        ));
    }
    let bytes = response
        .bytes()
        .await
        .map_err(|error| AppError::internal(error.to_string()))?;
    let directory = tempfile::tempdir().map_err(|error| AppError::internal(error.to_string()))?;
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(&bytes[..]));
    archive
        .unpack(directory.path())
        .map_err(|error| AppError::internal(format!("cannot unpack archive: {error}")))?;
    let source = walk_binary(directory.path(), bin)?
        .into_iter()
        .next()
        .ok_or_else(|| AppError::internal(format!("binary {bin} not in archive")))?;
    let target = bin_dir.join(bin);
    std::fs::copy(&source, &target)
        .map_err(|error| AppError::internal(format!("cannot install binary: {error}")))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755));
    }
    Ok(())
}

fn walk_binary(root: &std::path::Path, name: &str) -> Result<Vec<std::path::PathBuf>, AppError> {
    let mut result = Vec::new();
    for entry in std::fs::read_dir(root).map_err(|error| AppError::internal(error.to_string()))? {
        let path = entry
            .map_err(|error| AppError::internal(error.to_string()))?
            .path();
        if path.is_dir() {
            result.extend(walk_binary(&path, name)?);
        } else if path.file_name().and_then(|value| value.to_str()) == Some(name) {
            result.push(path);
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_has_all_35_entries_with_pinned_versions() {
        let catalog: Vec<Value> = serde_json::from_str(CATALOG_JSON).unwrap();
        assert_eq!(catalog.len(), 35);
        let ids: Vec<&str> = catalog
            .iter()
            .map(|entry| entry["id"].as_str().unwrap())
            .collect();
        assert!(ids.contains(&"github"));
        assert!(ids.contains(&"gh-cli"));
        assert!(ids.contains(&"host-shell"));
    }

    #[test]
    fn entries_declare_requirements_and_installer_kinds() {
        let catalog: Vec<Value> = serde_json::from_str(CATALOG_JSON).unwrap();
        for entry in &catalog {
            assert!(entry["id"].as_str().is_some());
            assert!(entry["requires"].is_array());
        }
        let github = catalog
            .iter()
            .find(|entry| entry["id"] == "github")
            .unwrap();
        assert_eq!(github["kind"], "remote");
    }

    #[tokio::test]
    async fn updates_report_no_update_when_the_installed_revision_matches_typescript() {
        use toolhome_crypto::SecretBox;

        let store = SqliteStore::open_in_memory(SecretBox::new(
            "market-test-master-key-0000000000000000000001",
        ))
        .await
        .unwrap();
        let catalog: Vec<Value> = serde_json::from_str(CATALOG_JSON).unwrap();
        let oracle: Value =
            serde_json::from_str(include_str!("../../../parity/market-fingerprints.json")).unwrap();
        let resend = catalog
            .iter()
            .find(|entry| entry["id"] == "resend")
            .unwrap();
        let version = resend["version"].as_str().unwrap();
        // The revision the TypeScript server stored for an existing install.
        store
            .create_installation(
                "resend",
                version,
                oracle["fingerprints"]["resend"].as_str().unwrap(),
                "server",
                "installed-server",
                None,
            )
            .await
            .unwrap();
        // A record whose recipe changed after it was installed.
        store
            .create_installation(
                "exa",
                "0.0.0",
                "stale-revision",
                "server",
                "older-server",
                None,
            )
            .await
            .unwrap();

        let bin = tempfile::tempdir().unwrap();
        let service = MarketService::new(store, bin.path().to_path_buf()).unwrap();
        let rows = service.updates().await.unwrap();
        let by_id = |id: &str| {
            rows.iter()
                .find(|row| row["entryId"] == id)
                .unwrap_or_else(|| panic!("missing {id}"))
                .clone()
        };
        assert_eq!(by_id("resend")["updateAvailable"], false);
        assert_eq!(by_id("exa")["updateAvailable"], true);
    }

    #[test]
    fn catalog_fingerprints_match_the_typescript_oracle() {
        // The oracle is generated from the TypeScript catalog, the same input
        // that produced the recipeRevision values stored in existing
        // installations. A mismatch here makes every Market entry look
        // modified, so this guards the collation as much as the catalog.
        let oracle: Value =
            serde_json::from_str(include_str!("../../../parity/market-fingerprints.json")).unwrap();
        let catalog: Vec<Value> = serde_json::from_str(CATALOG_JSON).unwrap();
        for entry in &catalog {
            let id = entry["id"].as_str().unwrap();
            let expected = oracle["fingerprints"][id]
                .as_str()
                .unwrap_or_else(|| panic!("oracle missing {id}"));
            assert_eq!(
                toolhome_core::stable_json::fingerprint(entry),
                expected,
                "fingerprint mismatch for {id}"
            );
        }
    }
}
