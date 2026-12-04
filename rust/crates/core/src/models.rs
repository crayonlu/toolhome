//! Domain models. Field names and JSON shapes match the TypeScript records
//! exactly, because config export/import and the control API are a public
//! contract.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use rmcp::model::{Prompt, Resource, ResourceTemplate, Tool};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::error::{AppError, ErrorCode};

pub type Timestamp = DateTime<Utc>;

pub fn now() -> Timestamp {
    Utc::now()
}

pub fn new_id() -> String {
    Uuid::new_v4().to_string()
}

// ── Placement ─────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ServerKind {
    Remote,
    Home,
    Node,
}

impl ServerKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Remote => "remote",
            Self::Home => "home",
            Self::Node => "node",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ProtocolMode {
    #[default]
    Auto,
    Legacy,
    Modern,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProtocolEra {
    Modern,
    Legacy,
}

// ── Transports ────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum Transport {
    #[serde(rename = "streamable-http")]
    StreamableHttp {
        url: String,
        #[serde(rename = "protocolMode", default)]
        protocol_mode: ProtocolMode,
        #[serde(rename = "allowSseFallback", default)]
        allow_sse_fallback: bool,
        #[serde(default)]
        headers: BTreeMap<String, String>,
    },
    #[serde(rename = "stdio")]
    Stdio {
        command: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
        #[serde(default)]
        env: BTreeMap<String, String>,
        #[serde(rename = "protocolMode", default)]
        protocol_mode: ProtocolMode,
    },
}

impl Transport {
    pub fn matches_kind(&self, kind: ServerKind) -> bool {
        match kind {
            ServerKind::Remote => matches!(self, Self::StreamableHttp { .. }),
            ServerKind::Home | ServerKind::Node => matches!(self, Self::Stdio { .. }),
        }
    }
}

// ── Server settings ───────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RestartPolicy {
    Never,
    OnFailure,
    Always,
}

impl Default for RestartPolicy {
    fn default() -> Self {
        Self::OnFailure
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ServerSettings {
    #[serde(default = "default_connect_timeout")]
    pub connect_timeout_ms: u64,
    #[serde(default = "default_request_timeout")]
    pub request_timeout_ms: u64,
    #[serde(default = "default_total_timeout")]
    pub max_total_timeout_ms: u64,
    #[serde(default = "default_concurrency")]
    pub max_concurrency: u32,
    #[serde(default)]
    pub restart: RestartPolicy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url_client_id: Option<bool>,
}

fn default_connect_timeout() -> u64 {
    15_000
}
fn default_request_timeout() -> u64 {
    60_000
}
fn default_total_timeout() -> u64 {
    600_000
}
fn default_concurrency() -> u32 {
    1
}

impl Default for ServerSettings {
    fn default() -> Self {
        Self {
            connect_timeout_ms: default_connect_timeout(),
            request_timeout_ms: default_request_timeout(),
            max_total_timeout_ms: default_total_timeout(),
            max_concurrency: default_concurrency(),
            restart: RestartPolicy::default(),
            url_client_id: None,
        }
    }
}

impl ServerSettings {
    /// The same refinement the TypeScript schema applies.
    pub fn validate(&self) -> Result<(), AppError> {
        if !(100..=120_000).contains(&self.connect_timeout_ms) {
            return Err(invalid("connectTimeoutMs must be between 100 and 120000"));
        }
        if !(100..=3_600_000).contains(&self.request_timeout_ms) {
            return Err(invalid("requestTimeoutMs must be between 100 and 3600000"));
        }
        if !(100..=86_400_000).contains(&self.max_total_timeout_ms) {
            return Err(invalid(
                "maxTotalTimeoutMs must be between 100 and 86400000",
            ));
        }
        if self.request_timeout_ms > self.max_total_timeout_ms {
            return Err(invalid("requestTimeoutMs cannot exceed maxTotalTimeoutMs"));
        }
        if !(1..=32).contains(&self.max_concurrency) {
            return Err(invalid("maxConcurrency must be between 1 and 32"));
        }
        Ok(())
    }
}

// ── Server record ─────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ServerRecord {
    pub id: String,
    pub slug: String,
    pub name: String,
    pub kind: ServerKind,
    pub node_id: Option<String>,
    pub transport: Transport,
    pub credential_id: Option<String>,
    pub enabled: bool,
    pub settings: ServerSettings,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

impl ServerRecord {
    /// Placement rules shared by every write path.
    pub fn validate_placement(&self) -> Result<(), AppError> {
        if !self.transport.matches_kind(self.kind) {
            return Err(invalid("Transport does not match server kind"));
        }
        match (self.kind, &self.node_id) {
            (ServerKind::Node, None) => Err(invalid("Node servers require a nodeId")),
            (ServerKind::Node, Some(_)) => Ok(()),
            (_, Some(_)) => Err(invalid("nodeId is only allowed for node servers")),
            (_, None) => Ok(()),
        }
    }

    /// A host process owns remote and home servers, never node servers.
    pub fn is_host_hosted(&self) -> bool {
        self.kind != ServerKind::Node
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateServerInput {
    pub slug: String,
    pub name: String,
    pub kind: ServerKind,
    #[serde(default)]
    pub node_id: Option<String>,
    pub transport: Transport,
    #[serde(default)]
    pub credential_id: Option<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub settings: ServerSettings,
}

fn default_true() -> bool {
    true
}

impl CreateServerInput {
    pub fn validate(&self) -> Result<(), AppError> {
        validate_slug(&self.slug)?;
        if self.name.trim().is_empty() || self.name.chars().count() > 120 {
            return Err(invalid("name must be between 1 and 120 characters"));
        }
        if let Some(node) = &self.node_id {
            validate_node_id(node)?;
        }
        self.settings.validate()?;
        if !self.transport.matches_kind(self.kind) {
            return Err(invalid("Transport does not match server kind"));
        }
        match (self.kind, &self.node_id) {
            (ServerKind::Node, None) => Err(invalid("Node servers require a nodeId")),
            (ServerKind::Node, Some(_)) => Ok(()),
            (_, Some(_)) => Err(invalid("nodeId is only allowed for node servers")),
            (_, None) => Ok(()),
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateServerInput {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub node_id: Option<Option<String>>,
    #[serde(default)]
    pub transport: Option<Transport>,
    #[serde(default)]
    pub credential_id: Option<Option<String>>,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub settings: Option<PartialServerSettings>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PartialServerSettings {
    #[serde(default)]
    pub connect_timeout_ms: Option<u64>,
    #[serde(default)]
    pub request_timeout_ms: Option<u64>,
    #[serde(default)]
    pub max_total_timeout_ms: Option<u64>,
    #[serde(default)]
    pub max_concurrency: Option<u32>,
    #[serde(default)]
    pub restart: Option<RestartPolicy>,
    #[serde(default)]
    pub url_client_id: Option<bool>,
}

// ── Credentials ───────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CredentialType {
    Bearer,
    ApiKey,
    Headers,
    Env,
    Oauth,
}

impl CredentialType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Bearer => "bearer",
            Self::ApiKey => "api-key",
            Self::Headers => "headers",
            Self::Env => "env",
            Self::Oauth => "oauth",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "bearer" => Self::Bearer,
            "api-key" => Self::ApiKey,
            "headers" => Self::Headers,
            "env" => Self::Env,
            "oauth" => Self::Oauth,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CredentialStatus {
    Ready,
    Expired,
    Invalid,
    Pending,
}

impl CredentialStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Expired => "expired",
            Self::Invalid => "invalid",
            Self::Pending => "pending",
        }
    }
}

/// Encrypted-at-rest credential material. Tagged by `type`, like the original.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum CredentialPayload {
    #[serde(rename = "bearer")]
    Bearer { token: String },
    #[serde(rename = "api-key")]
    ApiKey {
        #[serde(rename = "headerName")]
        header_name: String,
        value: String,
    },
    #[serde(rename = "headers")]
    Headers { headers: BTreeMap<String, String> },
    #[serde(rename = "env")]
    Env { variables: BTreeMap<String, String> },
    #[serde(rename = "oauth")]
    OAuth(OAuthCredentialPayload),
}

impl CredentialPayload {
    pub fn kind(&self) -> CredentialType {
        match self {
            Self::Bearer { .. } => CredentialType::Bearer,
            Self::ApiKey { .. } => CredentialType::ApiKey,
            Self::Headers { .. } => CredentialType::Headers,
            Self::Env { .. } => CredentialType::Env,
            Self::OAuth(_) => CredentialType::Oauth,
        }
    }

    pub fn validate(&self) -> Result<(), AppError> {
        match self {
            Self::Bearer { token } if token.is_empty() => Err(invalid("token must not be empty")),
            Self::ApiKey { header_name, value } => {
                validate_header_name(header_name)?;
                if value.is_empty() {
                    return Err(invalid("value must not be empty"));
                }
                Ok(())
            }
            Self::Headers { headers } => {
                if headers.len() > 128 {
                    return Err(invalid("Too many headers"));
                }
                for (name, value) in headers {
                    validate_header_name(name)?;
                    if value.contains('\0') || value.contains('\r') || value.contains('\n') {
                        return Err(invalid("Header value contains invalid characters"));
                    }
                    if value.len() > 16_384 {
                        return Err(invalid("Header value is too long"));
                    }
                }
                Ok(())
            }
            Self::Env { .. } => Ok(()),
            Self::OAuth(_) => Ok(()),
            Self::Bearer { .. } => Ok(()),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct OAuthCredentialPayload {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id_token: Option<String>,
    #[serde(default = "default_token_type")]
    pub token_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<Timestamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub granted_scope: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issuer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authorization_server_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_in: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authorization_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_expires_at: Option<Timestamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code_verifier: Option<String>,
    /// The registered client (DCR) or URL client id, with its issuer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_information: Option<serde_json::Value>,
    /// Discovered protected-resource and authorization-server metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub discovery_state: Option<serde_json::Value>,
}

fn default_token_type() -> String {
    "Bearer".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CredentialRecord {
    pub id: String,
    pub name: String,
    #[serde(rename = "type")]
    pub credential_type: CredentialType,
    pub status: CredentialStatus,
    pub expires_at: Option<Timestamp>,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateCredentialInput {
    pub name: String,
    pub payload: CredentialPayload,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateCredentialInput {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub payload: Option<CredentialPayload>,
}

// ── API keys ──────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ApiKeyKind {
    Control,
    Access,
}

impl ApiKeyKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Control => "control",
            Self::Access => "access",
        }
    }

    pub fn prefix(self) -> &'static str {
        match self {
            Self::Control => "tch_ctl_",
            Self::Access => "tch_mcp_",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ControlScope {
    Admin,
    Agent,
}

impl ControlScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Admin => "admin",
            Self::Agent => "agent",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApiKeyRecord {
    pub id: String,
    pub kind: ApiKeyKind,
    pub name: String,
    pub prefix: String,
    pub scope: Option<ControlScope>,
    pub created_at: Timestamp,
    pub last_used_at: Option<Timestamp>,
    pub revoked_at: Option<Timestamp>,
}

#[derive(Debug, Clone)]
pub struct StoredApiKey {
    pub record: ApiKeyRecord,
    pub digest: String,
}

// ── Runtime state ─────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RuntimeStatus {
    Disabled,
    Unknown,
    Connecting,
    Ready,
    Degraded,
    Unreachable,
    AuthRequired,
    StartFailed,
}

impl RuntimeStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::Unknown => "unknown",
            Self::Connecting => "connecting",
            Self::Ready => "ready",
            Self::Degraded => "degraded",
            Self::Unreachable => "unreachable",
            Self::AuthRequired => "auth-required",
            Self::StartFailed => "start-failed",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "disabled" => Self::Disabled,
            "unknown" => Self::Unknown,
            "connecting" => Self::Connecting,
            "ready" => Self::Ready,
            "degraded" => Self::Degraded,
            "unreachable" => Self::Unreachable,
            "auth-required" => Self::AuthRequired,
            "start-failed" => Self::StartFailed,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeState {
    pub server_id: String,
    pub status: RuntimeStatus,
    pub protocol_version: Option<String>,
    pub protocol_era: Option<ProtocolEra>,
    pub process_id: Option<i64>,
    pub restart_count: i64,
    pub last_success_at: Option<Timestamp>,
    pub last_error: Option<String>,
    pub updated_at: Timestamp,
}

impl RuntimeState {
    pub fn unknown(server_id: impl Into<String>) -> Self {
        Self {
            server_id: server_id.into(),
            status: RuntimeStatus::Unknown,
            protocol_version: None,
            protocol_era: None,
            process_id: None,
            restart_count: 0,
            last_success_at: None,
            last_error: None,
            updated_at: now(),
        }
    }
}

// ── Capability snapshot ───────────────────────────────────────────────────

/// What a machine running node-hosted servers reports about each of them.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeReport {
    pub server_id: String,
    pub node_id: String,
    pub status: RuntimeStatus,
    pub last_error: Option<String>,
    pub probe_ok: Option<bool>,
    pub probe_detail: Option<String>,
    pub tools: Option<i64>,
    pub reported_at: Timestamp,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CapabilitySnapshot {
    pub server_id: String,
    pub version: i64,
    pub protocol_version: String,
    pub protocol_era: ProtocolEra,
    pub server_info: Option<Value>,
    pub capabilities: Value,
    pub instructions: Option<String>,
    pub tools: Vec<Tool>,
    pub resources: Vec<Resource>,
    pub resource_templates: Vec<ResourceTemplate>,
    pub prompts: Vec<Prompt>,
    pub list_results: ListResults,
    pub fingerprint: String,
    pub refreshed_at: Timestamp,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListResults {
    pub tools: Value,
    pub resources: Value,
    pub resource_templates: Value,
    pub prompts: Value,
}

impl CapabilitySnapshot {
    pub fn has_tools(&self) -> bool {
        self.capabilities.get("tools").is_some()
    }

    pub fn has_prompts(&self) -> bool {
        self.capabilities.get("prompts").is_some()
    }

    pub fn has_resources(&self) -> bool {
        self.capabilities.get("resources").is_some()
    }
}

// ── Events ────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EventLevel {
    Debug,
    Info,
    Warn,
    Error,
}

impl EventLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Debug => "debug",
            Self::Info => "info",
            Self::Warn => "warn",
            Self::Error => "error",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "debug" => Self::Debug,
            "info" => Self::Info,
            "warn" => Self::Warn,
            "error" => Self::Error,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EventRecord {
    pub id: String,
    pub level: EventLevel,
    #[serde(rename = "type")]
    pub event_type: String,
    pub server_id: Option<String>,
    pub message: String,
    pub detail: Value,
    pub created_at: Timestamp,
}

#[derive(Debug, Clone)]
pub struct NewEvent {
    pub level: EventLevel,
    pub event_type: String,
    pub server_id: Option<String>,
    pub message: String,
    pub detail: Value,
}

// ── Tool visibility ───────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Visibility {
    Visible,
    Hidden,
}

impl Visibility {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Visible => "visible",
            Self::Hidden => "hidden",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "visible" => Some(Self::Visible),
            "hidden" => Some(Self::Hidden),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OverrideVisibility {
    Inherit,
    Visible,
    Hidden,
}

impl OverrideVisibility {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Inherit => "inherit",
            Self::Visible => "visible",
            Self::Hidden => "hidden",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "inherit" => Some(Self::Inherit),
            "visible" => Some(Self::Visible),
            "hidden" => Some(Self::Hidden),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct ProjectionEntry {
    pub default_visibility: Option<Visibility>,
    pub overrides: BTreeMap<String, Visibility>,
}

/// Effective visibility lookup, one map for every server.
#[derive(Debug, Clone, Default)]
pub struct ProjectionIndex {
    entries: BTreeMap<String, ProjectionEntry>,
}

impl ProjectionIndex {
    pub fn insert(&mut self, server_id: impl Into<String>, entry: ProjectionEntry) {
        self.entries.insert(server_id.into(), entry);
    }

    pub fn entry(&self, server_id: &str) -> Option<&ProjectionEntry> {
        self.entries.get(server_id)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&String, &ProjectionEntry)> {
        self.entries.iter()
    }

    pub fn is_visible(&self, server_id: &str, tool: &str) -> bool {
        match self.entries.get(server_id) {
            None => true,
            Some(entry) => match entry.overrides.get(tool) {
                Some(visibility) => *visibility == Visibility::Visible,
                None => {
                    entry.default_visibility.unwrap_or(Visibility::Visible) == Visibility::Visible
                }
            },
        }
    }

    pub fn apply<'a>(&self, server_id: &str, tools: &'a [Tool]) -> Vec<&'a Tool> {
        tools
            .iter()
            .filter(|tool| self.is_visible(server_id, &tool.name))
            .collect()
    }
}

// ── Tool call observability ───────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolCallStatus {
    Success,
    ToolError,
    ProtocolError,
    Timeout,
    Cancelled,
    Rejected,
}

impl ToolCallStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::ToolError => "tool_error",
            Self::ProtocolError => "protocol_error",
            Self::Timeout => "timeout",
            Self::Cancelled => "cancelled",
            Self::Rejected => "rejected",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "success" => Self::Success,
            "tool_error" => Self::ToolError,
            "protocol_error" => Self::ProtocolError,
            "timeout" => Self::Timeout,
            "cancelled" => Self::Cancelled,
            "rejected" => Self::Rejected,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EndpointType {
    Aggregate,
    Individual,
    Management,
    Cli,
}

impl EndpointType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Aggregate => "aggregate",
            Self::Individual => "individual",
            Self::Management => "management",
            Self::Cli => "cli",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrincipalKind {
    AccessKey,
    ControlKey,
    #[serde(rename = "oauth_client")]
    OAuthClient,
    Cli,
}

impl PrincipalKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AccessKey => "access_key",
            Self::ControlKey => "control_key",
            Self::OAuthClient => "oauth_client",
            Self::Cli => "cli",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolCallRecord {
    pub id: String,
    pub endpoint_type: EndpointType,
    pub principal_kind: PrincipalKind,
    pub principal_id: String,
    pub server_id: Option<String>,
    pub exposed_tool_name: String,
    pub upstream_tool_name: String,
    pub status: ToolCallStatus,
    pub error_type: Option<String>,
    pub started_at: Timestamp,
    pub completed_at: Timestamp,
    pub duration_ms: i64,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolCallFilter {
    #[serde(default = "default_limit")]
    pub limit: i64,
    #[serde(default)]
    pub offset: i64,
    #[serde(default)]
    pub server_id: Option<String>,
    #[serde(default)]
    pub tool: Option<String>,
    #[serde(default)]
    pub endpoint_type: Option<EndpointType>,
    #[serde(default)]
    pub status: Option<ToolCallStatus>,
    #[serde(default)]
    pub from: Option<Timestamp>,
    #[serde(default)]
    pub to: Option<Timestamp>,
}

fn default_limit() -> i64 {
    50
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolCallStats {
    pub total: i64,
    pub by_status: BTreeMap<String, i64>,
    pub success: i64,
    pub error: i64,
    pub success_rate: f64,
    pub avg_duration_ms: f64,
    pub p50_ms: i64,
    pub p95_ms: i64,
    pub top_tools: Vec<ToolCount>,
    pub top_failing: Vec<FailingToolCount>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolCount {
    pub tool: String,
    pub count: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FailingToolCount {
    pub tool: String,
    pub error_type: Option<String>,
    pub count: i64,
}

// ── Validation helpers ────────────────────────────────────────────────────

fn invalid(message: impl Into<String>) -> AppError {
    AppError::new(ErrorCode::InvalidInput, message)
}

/// Parses a dashboard bucket like `30m`, `1h`, `6h`, `1d`; defaults to 1h.
pub fn parse_bucket_seconds(value: &str) -> u64 {
    if value.len() < 2 {
        return 3_600;
    }
    let (digits, unit) = value.split_at(value.len() - 1);
    let Ok(amount) = digits.parse::<u64>() else {
        return 3_600;
    };
    let multiplier = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3_600,
        "d" => 86_400,
        _ => return 3_600,
    };
    amount * multiplier
}

/// `^[a-z0-9]+(?:-[a-z0-9]+)*$`, 1..=64 characters.
pub fn validate_slug(slug: &str) -> Result<(), AppError> {
    if slug.is_empty() || slug.len() > 64 {
        return Err(invalid("slug must be between 1 and 64 characters"));
    }
    let mut previous_dash = true;
    for byte in slug.bytes() {
        match byte {
            b'a'..=b'z' | b'0'..=b'9' => previous_dash = false,
            b'-' if !previous_dash => previous_dash = true,
            _ => {
                return Err(invalid(
                    "slug must be lowercase letters, digits and single dashes",
                ));
            }
        }
    }
    if previous_dash {
        return Err(invalid("slug must not end with a dash"));
    }
    Ok(())
}

/// `^[A-Za-z0-9][A-Za-z0-9._-]*$`, 1..=64 characters.
pub fn validate_node_id(node: &str) -> Result<(), AppError> {
    if node.is_empty() || node.len() > 64 {
        return Err(invalid("Node id must be a short label such as \"laptop\""));
    }
    let mut chars = node.chars();
    let first = chars.next().expect("non-empty");
    if !first.is_ascii_alphanumeric() {
        return Err(invalid("Node id must be a short label such as \"laptop\""));
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')) {
        return Err(invalid("Node id must be a short label such as \"laptop\""));
    }
    Ok(())
}

/// RFC 7230 token characters, 1..=128 bytes.
pub fn validate_header_name(name: &str) -> Result<(), AppError> {
    if name.is_empty() || name.len() > 128 {
        return Err(invalid("Header name must be between 1 and 128 characters"));
    }
    let ok = name.bytes().all(|byte| {
        matches!(
            byte,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        ) || byte.is_ascii_alphanumeric()
    });
    if !ok {
        return Err(invalid("Header name contains invalid characters"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bucket_parsing_matches_the_original() {
        assert_eq!(parse_bucket_seconds("30m"), 1_800);
        assert_eq!(parse_bucket_seconds("1h"), 3_600);
        assert_eq!(parse_bucket_seconds("1d"), 86_400);
        assert_eq!(parse_bucket_seconds("garbage"), 3_600);
    }

    #[test]
    fn slug_rules_match_the_original() {
        for good in ["github", "gh-cli", "a1-b2"] {
            validate_slug(good).unwrap();
        }
        for bad in ["", "-a", "a-", "A", "a--b", "a_b", "a b"] {
            assert!(validate_slug(bad).is_err(), "{bad} should be rejected");
        }
    }

    #[test]
    fn node_id_rules_match_the_original() {
        for good in ["laptop", "R9000P", "crayons-air", "a.b_c"] {
            validate_node_id(good).unwrap();
        }
        for bad in ["", "-x", "a b", "café"] {
            assert!(validate_node_id(bad).is_err(), "{bad} should be rejected");
        }
    }

    #[test]
    fn header_names_follow_rfc7230_tokens() {
        validate_header_name("X-Api-Key").unwrap();
        validate_header_name("authorization").unwrap();
        for bad in ["", "a b", "a:b", "a\nb"] {
            assert!(validate_header_name(bad).is_err());
        }
    }

    #[test]
    fn settings_refinement_matches_the_original() {
        let mut settings = ServerSettings::default();
        settings.request_timeout_ms = 900_000;
        settings.max_total_timeout_ms = 600_000;
        assert!(settings.validate().is_err());

        let mut settings = ServerSettings::default();
        settings.max_concurrency = 33;
        assert!(settings.validate().is_err());
    }

    #[test]
    fn transport_must_match_kind() {
        let input = CreateServerInput {
            slug: "x".into(),
            name: "X".into(),
            kind: ServerKind::Remote,
            node_id: None,
            transport: Transport::Stdio {
                command: "node".into(),
                args: vec![],
                cwd: None,
                env: BTreeMap::new(),
                protocol_mode: ProtocolMode::Auto,
            },
            credential_id: None,
            enabled: true,
            settings: ServerSettings::default(),
        };
        assert!(input.validate().is_err());
    }

    #[test]
    fn transport_serializes_with_the_original_field_names() {
        let transport = Transport::StreamableHttp {
            url: "https://example.test/mcp".into(),
            protocol_mode: ProtocolMode::Modern,
            allow_sse_fallback: false,
            headers: BTreeMap::new(),
        };
        let value = serde_json::to_value(&transport).unwrap();
        assert_eq!(value["type"], "streamable-http");
        assert_eq!(value["protocolMode"], "modern");
        assert_eq!(value["allowSseFallback"], false);
    }

    #[test]
    fn projection_index_defaults_to_visible() {
        let index = ProjectionIndex::default();
        assert!(index.is_visible("any", "tool"));
    }
}
