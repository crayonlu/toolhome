//! Domain errors, mirroring the TypeScript `AppError` contract.
//!
//! Every error that reaches an HTTP boundary carries a stable machine-readable
//! `code` and the status the original implementation returned, so clients that
//! branched on `error.code` keep working unchanged.

use serde::Serialize;

/// Stable error codes used by the control API and the MCP data plane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorCode {
    Unauthorized,
    InvalidToken,
    ServerHasNoLocalRuntime,
    Forbidden,
    NotFound,
    Conflict,
    InvalidInput,
    ValidationError,
    Internal,
    ServerNotFound,
    ServerDisabled,
    ServerNotHostedHere,
    SnapshotUnavailable,
    CredentialNotFound,
    CredentialInUse,
    CliNotFound,
    CliPlaneDisabled,
    CliDisabled,
    CliDenied,
    CredentialBindingInvalid,
    CredentialAuthorizationRequired,
    OAuthNotSupported,
    OAuthRedirectMissing,
    OAuthExchangeIncomplete,
    OAuthServerRequired,
    OAuthRemoteOnly,
    OAuthCredentialInvalid,
    UpstreamFailure,
    UnknownServer,
    UnknownTool,
    InvalidArguments,
    DefinitionChanged,
    DefinitionTooLarge,
    IndividualEndpointRequired,
    CatalogUnavailable,
}

impl ErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unauthorized => "unauthorized",
            Self::InvalidToken => "invalid_token",
            Self::ServerHasNoLocalRuntime => "server_has_no_local_runtime",
            Self::Forbidden => "forbidden",
            Self::NotFound => "not_found",
            Self::Conflict => "conflict",
            Self::InvalidInput => "invalid_input",
            Self::ValidationError => "validation_error",
            Self::Internal => "internal_error",
            Self::ServerNotFound => "server_not_found",
            Self::ServerDisabled => "server_disabled",
            Self::ServerNotHostedHere => "server_not_hosted_here",
            Self::SnapshotUnavailable => "snapshot_unavailable",
            Self::CredentialNotFound => "credential_not_found",
            Self::CredentialInUse => "credential_in_use",
            Self::CliNotFound => "cli_not_found",
            Self::CliPlaneDisabled => "cli_plane_disabled",
            Self::CliDisabled => "cli_disabled",
            Self::CliDenied => "cli_denied",
            Self::CredentialBindingInvalid => "credential_binding_invalid",
            Self::CredentialAuthorizationRequired => "credential_authorization_required",
            Self::OAuthNotSupported => "oauth_not_supported",
            Self::OAuthRedirectMissing => "oauth_redirect_missing",
            Self::OAuthExchangeIncomplete => "oauth_exchange_incomplete",
            Self::OAuthServerRequired => "oauth_server_required",
            Self::OAuthRemoteOnly => "oauth_remote_only",
            Self::OAuthCredentialInvalid => "oauth_credential_invalid",
            Self::UpstreamFailure => "upstream_failure",
            Self::UnknownServer => "unknown_server",
            Self::UnknownTool => "unknown_tool",
            Self::InvalidArguments => "invalid_arguments",
            Self::DefinitionChanged => "definition_changed",
            Self::DefinitionTooLarge => "definition_too_large",
            Self::IndividualEndpointRequired => "individual_endpoint_required",
            Self::CatalogUnavailable => "catalog_unavailable",
        }
    }

    pub fn status(self) -> u16 {
        match self {
            Self::Unauthorized | Self::InvalidToken => 401,
            Self::Forbidden | Self::CliDisabled | Self::CliDenied => 403,
            Self::NotFound
            | Self::ServerNotFound
            | Self::CredentialNotFound
            | Self::CliNotFound => 404,
            Self::Conflict | Self::CredentialInUse => 409,
            Self::InvalidInput
            | Self::ValidationError
            | Self::InvalidArguments
            | Self::ServerHasNoLocalRuntime
            | Self::CredentialBindingInvalid
            | Self::CredentialAuthorizationRequired
            | Self::OAuthNotSupported
            | Self::OAuthServerRequired
            | Self::OAuthRemoteOnly
            | Self::OAuthCredentialInvalid => 400,
            Self::OAuthRedirectMissing | Self::OAuthExchangeIncomplete => 502,
            Self::ServerDisabled
            | Self::SnapshotUnavailable
            | Self::CliPlaneDisabled
            | Self::UpstreamFailure => 503,
            Self::ServerNotHostedHere => 409,
            _ => 500,
        }
    }
}

/// An error with a stable code, an HTTP status and optional structured detail.
#[derive(Debug, Clone)]
pub struct AppError {
    pub code: ErrorCode,
    pub message: String,
    pub status: u16,
    pub detail: Option<serde_json::Value>,
}

impl AppError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            status: code.status(),
            detail: None,
        }
    }

    pub fn with_status(mut self, status: u16) -> Self {
        self.status = status;
        self
    }

    pub fn with_detail(mut self, detail: serde_json::Value) -> Self {
        self.detail = Some(detail);
        self
    }

    pub fn unauthorized(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Unauthorized, message)
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::NotFound, message)
    }

    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::InvalidInput, message)
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Internal, message)
    }
}

impl std::fmt::Display for AppError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}: {}", self.code.as_str(), self.message)
    }
}

impl std::error::Error for AppError {}

/// The JSON body the control API returns for any failure.
#[derive(Debug, Serialize)]
pub struct ErrorBody {
    pub error: ErrorDetail,
}

#[derive(Debug, Serialize)]
pub struct ErrorDetail {
    pub code: &'static str,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<serde_json::Value>,
}

impl From<&AppError> for ErrorBody {
    fn from(error: &AppError) -> Self {
        Self {
            error: ErrorDetail {
                code: error.code.as_str(),
                message: error.message.clone(),
                detail: error.detail.clone(),
            },
        }
    }
}

pub type AppResult<T> = Result<T, AppError>;
