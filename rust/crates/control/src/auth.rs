//! Control-plane authentication middleware.

use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use toolhome_core::error::{AppError, ErrorCode};
use toolhome_core::models::{ApiKeyKind, ControlScope};
use toolhome_crypto::SessionService;

use crate::AppState;

#[derive(Debug, Clone)]
pub struct AuthPrincipal {
    pub id: String,
    pub name: String,
    pub scope: ControlScope,
}

/// True on first boot, when the bootstrap key is written into an empty table.
pub async fn ensure_bootstrap_control_key(
    state: &AppState,
    bootstrap: Option<&str>,
) -> Result<(), AppError> {
    let Some(bootstrap) = bootstrap else {
        return Ok(());
    };
    if state.store.count_api_keys(ApiKeyKind::Control).await? > 0 {
        return Ok(());
    }
    // The configured bootstrap key is used verbatim: its digest is what the
    // middleware looks up, and its prefix is what the console displays.
    let prefix = bootstrap
        .chars()
        .take(ApiKeyKind::Control.prefix().len() + 8)
        .collect::<String>();
    state
        .store
        .create_api_key(toolhome_store::CreateKeyInput {
            kind: ApiKeyKind::Control,
            name: "bootstrap".to_string(),
            prefix,
            // The bootstrap secret is the configured key, not the generated one.
            digest: state.hasher.digest(bootstrap),
            scope: Some(ControlScope::Admin),
        })
        .await?;
    Ok(())
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
    headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
}

fn cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get("cookie")?
        .to_str()
        .ok()?
        .split(';')
        .find_map(|part| {
            let (key, value) = part.trim().split_once('=')?;
            (key == name).then_some(value)
        })
}

pub async fn control_middleware(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Response {
    let path = request.uri().path().to_string();
    if path == "/api/v1/session" {
        return next.run(request).await;
    }
    let authenticated = match bearer(request.headers()) {
        Some(secret) => auth_with_key(&state, secret).await,
        None => match cookie(request.headers(), "mcp_home_session") {
            Some(token) => auth_with_session(&state, token).await,
            None => Err(AppError::unauthorized("Control credential required")),
        },
    };
    let principal = match authenticated {
        Ok(principal) => principal,
        Err(error) => return crate::error_response(&error),
    };

    // Write routes require admin scope; agent-scoped keys are read-only.
    let method = request.method().clone();
    if method != axum::http::Method::GET && principal.scope != ControlScope::Admin {
        return crate::error_response(&AppError::new(
            ErrorCode::Forbidden,
            "This operation requires an admin control key",
        ));
    }
    // Handlers that must distinguish admin from agent scope (the CLI plane) read
    // the principal from the request extensions.
    let mut request = request;
    request.extensions_mut().insert(principal);
    next.run(request).await
}

async fn auth_with_key(state: &AppState, secret: &str) -> Result<AuthPrincipal, AppError> {
    if state.hasher.kind_for(secret) != Some(ApiKeyKind::Control) {
        return Err(AppError::unauthorized("Control credential required"));
    }
    let digest = state.hasher.digest(secret);
    let stored = state
        .store
        .get_api_key_by_digest(ApiKeyKind::Control, &digest)
        .await?
        .ok_or_else(|| AppError::unauthorized("Control credential required"))?;
    if stored.record.revoked_at.is_some() {
        return Err(AppError::unauthorized("Control key was revoked"));
    }
    let _ = state.store.touch_api_key(&stored.record.id).await;
    Ok(AuthPrincipal {
        id: stored.record.id,
        name: stored.record.name,
        scope: stored.record.scope.unwrap_or(ControlScope::Admin),
    })
}

async fn auth_with_session(state: &AppState, token: &str) -> Result<AuthPrincipal, AppError> {
    let claims = SessionService::verify(&state.sessions, token)?;
    let key = state
        .store
        .get_api_key(&claims.sub, ApiKeyKind::Control)
        .await?
        .ok_or_else(|| AppError::unauthorized("Control session credential was revoked"))?;
    if key.revoked_at.is_some() {
        return Err(AppError::unauthorized(
            "Control session credential was revoked",
        ));
    }
    Ok(AuthPrincipal {
        id: key.id,
        name: key.name,
        scope: key.scope.unwrap_or(ControlScope::Admin),
    })
}
