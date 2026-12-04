//! Runtime configuration, parsed from the same environment variables with the
//! same defaults and the same validation rules as the TypeScript server.

use std::path::{Path, PathBuf};

use url::Url;

use crate::error::{AppError, ErrorCode};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpToolMode {
    Full,
    Compact,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogLevel {
    Debug,
    Info,
    Warn,
    Error,
}

#[derive(Debug, Clone)]
pub struct RuntimeConfig {
    pub host: String,
    pub port: u16,
    /// Canonical external origin: scheme, host and optional port only.
    pub public_url: Url,
    pub data_dir: PathBuf,
    pub database_path: PathBuf,
    pub master_key: String,
    pub bootstrap_control_key: Option<String>,
    pub allowed_hosts: Vec<String>,
    pub log_level: LogLevel,
    pub oauth_url_client_id: bool,
    pub web_dir: Option<PathBuf>,
    pub market_dir: PathBuf,
    pub uv_index_url: Option<Url>,
    pub calls_retention_days: i64,
    pub oauth_refresh_interval_seconds: u64,
    pub mcp_tool_mode: McpToolMode,
}

/// Reads configuration from a `KEY=VALUE` source, defaulting to the process
/// environment. Tests pass an explicit map so they never depend on ambient state.
pub trait EnvSource {
    fn get(&self, key: &str) -> Option<String>;
}

impl EnvSource for std::collections::HashMap<String, String> {
    fn get(&self, key: &str) -> Option<String> {
        std::collections::HashMap::get(self, key).cloned()
    }
}

struct ProcessEnv;

impl EnvSource for ProcessEnv {
    fn get(&self, key: &str) -> Option<String> {
        std::env::var(key).ok()
    }
}

impl RuntimeConfig {
    pub fn from_env() -> Result<Self, AppError> {
        Self::from_source(&ProcessEnv)
    }

    pub fn from_source(source: &dyn EnvSource) -> Result<Self, AppError> {
        let text = |key: &str| source.get(key).filter(|value| !value.is_empty());

        let host = text("TOOLHOME_HOST").unwrap_or_else(|| "127.0.0.1".to_string());
        let port = match text("TOOLHOME_PORT") {
            Some(value) => value
                .parse::<u16>()
                .map_err(|_| invalid("TOOLHOME_PORT must be a port number"))?,
            None => 3344,
        };

        let public_url = match text("TOOLHOME_PUBLIC_URL") {
            Some(value) => parse_public_url(&value)?,
            None => Url::parse("http://127.0.0.1:3344").expect("static url"),
        };

        let data_dir = PathBuf::from(text("TOOLHOME_DATA_DIR").unwrap_or_else(|| "./data".into()));
        std::fs::create_dir_all(&data_dir)
            .map_err(|error| invalid(format!("cannot create data dir: {error}")))?;
        restrict_permissions(&data_dir);

        let master_key = text("TOOLHOME_MASTER_KEY")
            .ok_or_else(|| invalid("TOOLHOME_MASTER_KEY is required"))?;
        if master_key.len() < 32 {
            return Err(invalid(
                "TOOLHOME_MASTER_KEY must be at least 32 characters",
            ));
        }

        let bootstrap_control_key = text("TOOLHOME_BOOTSTRAP_CONTROL_KEY");
        if let Some(key) = &bootstrap_control_key {
            if key.len() < 32 {
                return Err(invalid(
                    "TOOLHOME_BOOTSTRAP_CONTROL_KEY must be at least 32 characters",
                ));
            }
            if key == &master_key {
                return Err(invalid(
                    "Bootstrap Control Key must differ from the master key",
                ));
            }
        }

        let configured_hosts = text("TOOLHOME_ALLOWED_HOSTS")
            .map(|value| {
                value
                    .split(',')
                    .map(str::trim)
                    .filter(|part| !part.is_empty())
                    .map(ToOwned::to_owned)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let allowed_hosts = if configured_hosts.is_empty() {
            vec![public_url.host_str().unwrap_or("127.0.0.1").to_string()]
        } else {
            configured_hosts
        };

        let log_level = match text("TOOLHOME_LOG_LEVEL").as_deref() {
            Some("debug") => LogLevel::Debug,
            Some("warn") => LogLevel::Warn,
            Some("error") => LogLevel::Error,
            Some("info") | None => LogLevel::Info,
            Some(other) => return Err(invalid(format!("unknown TOOLHOME_LOG_LEVEL: {other}"))),
        };

        let oauth_url_client_id = match text("TOOLHOME_OAUTH_URL_CLIENT_ID").as_deref() {
            Some("false") => false,
            Some("true") | None => true,
            Some(other) => {
                return Err(invalid(format!(
                    "TOOLHOME_OAUTH_URL_CLIENT_ID must be true or false, got {other}"
                )));
            }
        };

        let market_dir = text("TOOLHOME_MARKET_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| data_dir.join("market"));

        let uv_index_url = match text("TOOLHOME_UV_INDEX_URL") {
            Some(value) => Some(
                Url::parse(&value)
                    .map_err(|_| invalid("TOOLHOME_UV_INDEX_URL must be a valid URL"))?,
            ),
            None => None,
        };

        let calls_retention_days = match text("TOOLHOME_CALLS_RETENTION_DAYS") {
            Some(value) => value
                .parse::<i64>()
                .map_err(|_| invalid("TOOLHOME_CALLS_RETENTION_DAYS must be an integer"))?,
            None => 30,
        };

        let oauth_refresh_interval_seconds = match text("TOOLHOME_OAUTH_REFRESH_INTERVAL_SECONDS") {
            Some(value) => {
                let parsed = value.parse::<u64>().map_err(|_| {
                    invalid("TOOLHOME_OAUTH_REFRESH_INTERVAL_SECONDS must be an integer")
                })?;
                if parsed == 0 || parsed > 86_400 {
                    return Err(invalid(
                        "TOOLHOME_OAUTH_REFRESH_INTERVAL_SECONDS must be between 1 and 86400",
                    ));
                }
                parsed
            }
            None => 300,
        };

        let mcp_tool_mode = match text("TOOLHOME_MCP_TOOL_MODE").as_deref() {
            Some("compact") => McpToolMode::Compact,
            Some("full") | None => McpToolMode::Full,
            Some(other) => return Err(invalid(format!("unknown TOOLHOME_MCP_TOOL_MODE: {other}"))),
        };

        Ok(Self {
            host,
            port,
            public_url,
            database_path: data_dir.join("toolhome.sqlite"),
            data_dir,
            master_key,
            bootstrap_control_key,
            allowed_hosts,
            log_level,
            oauth_url_client_id,
            web_dir: text("TOOLHOME_WEB_DIR").map(PathBuf::from),
            market_dir,
            uv_index_url,
            calls_retention_days,
            oauth_refresh_interval_seconds,
            mcp_tool_mode,
        })
    }

    /// `http://127.0.0.1:3344/mcp` for the aggregate endpoint.
    pub fn mcp_endpoint(&self, slug: Option<&str>) -> Url {
        let mut url = self.public_url.clone();
        match slug {
            None => url.set_path("/mcp"),
            Some(slug) => url.set_path(&format!("/mcp/{slug}")),
        }
        url
    }
}

fn parse_public_url(value: &str) -> Result<Url, AppError> {
    let url = Url::parse(value).map_err(|_| invalid("TOOLHOME_PUBLIC_URL must be a valid URL"))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(invalid("Public URL must use HTTP or HTTPS"));
    }
    if url.path() != "/" || url.query().is_some() || url.fragment().is_some() {
        return Err(invalid(
            "Public URL must be an origin without a path, query, or fragment",
        ));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(invalid("Public URL must not contain credentials"));
    }
    Ok(url)
}

fn invalid(message: impl Into<String>) -> AppError {
    AppError::new(ErrorCode::ValidationError, message)
}

#[cfg(unix)]
fn restrict_permissions(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
}

#[cfg(not(unix))]
fn restrict_permissions(_path: &Path) {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn base() -> HashMap<String, String> {
        HashMap::from([(
            "TOOLHOME_MASTER_KEY".to_string(),
            "master-key-000000000000000000000000000000".to_string(),
        )])
    }

    #[test]
    fn defaults_match_the_typescript_server() {
        let directory = tempfile::tempdir().unwrap();
        let mut env = base();
        env.insert(
            "TOOLHOME_DATA_DIR".into(),
            directory.path().to_string_lossy().into(),
        );
        let config = RuntimeConfig::from_source(&env).unwrap();
        assert_eq!(config.host, "127.0.0.1");
        assert_eq!(config.port, 3344);
        assert_eq!(config.public_url.as_str(), "http://127.0.0.1:3344/");
        assert_eq!(config.allowed_hosts, vec!["127.0.0.1".to_string()]);
        assert_eq!(config.calls_retention_days, 30);
        assert_eq!(config.oauth_refresh_interval_seconds, 300);
        assert_eq!(config.mcp_tool_mode, McpToolMode::Full);
        assert!(config.oauth_url_client_id);
        assert!(config.database_path.ends_with("toolhome.sqlite"));
    }

    #[test]
    fn rejects_a_public_url_with_a_path() {
        let mut env = base();
        env.insert(
            "TOOLHOME_PUBLIC_URL".into(),
            "https://example.com/mcp".into(),
        );
        let error = RuntimeConfig::from_source(&env).unwrap_err();
        assert_eq!(error.code, ErrorCode::ValidationError);
        assert!(error.message.contains("origin"));
    }

    #[test]
    fn rejects_a_short_master_key() {
        let mut env = HashMap::new();
        env.insert("TOOLHOME_MASTER_KEY".into(), "short".into());
        let error = RuntimeConfig::from_source(&env).unwrap_err();
        assert!(error.message.contains("32 characters"));
    }

    #[test]
    fn rejects_a_bootstrap_key_equal_to_the_master_key() {
        let mut env = base();
        let master = env.get("TOOLHOME_MASTER_KEY").unwrap().clone();
        env.insert("TOOLHOME_BOOTSTRAP_CONTROL_KEY".into(), master);
        let error = RuntimeConfig::from_source(&env).unwrap_err();
        assert!(error.message.contains("must differ"));
    }

    #[test]
    fn parses_compact_mode_and_host_list() {
        let directory = tempfile::tempdir().unwrap();
        let mut env = base();
        env.insert(
            "TOOLHOME_DATA_DIR".into(),
            directory.path().to_string_lossy().into(),
        );
        env.insert("TOOLHOME_MCP_TOOL_MODE".into(), "compact".into());
        env.insert(
            "TOOLHOME_ALLOWED_HOSTS".into(),
            "tool.example.com, localhost".into(),
        );
        let config = RuntimeConfig::from_source(&env).unwrap();
        assert_eq!(config.mcp_tool_mode, McpToolMode::Compact);
        assert_eq!(
            config.allowed_hosts,
            vec!["tool.example.com".to_string(), "localhost".to_string()]
        );
    }
}
