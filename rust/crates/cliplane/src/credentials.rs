//! Credential projection for CLI execution and probe-output parsing.
//!
//! Mirrors `src/security/credential-materializer.ts` and
//! `src/cli-plane/status.ts`: bindings map an environment variable name to a
//! payload source (`env:<name>`, `token`, `value`, `header:<name>`,
//! `accessToken`), and a probe's stdout is `key=value` lines.

use std::collections::BTreeMap;

use toolhome_core::error::{AppError, ErrorCode};
use toolhome_core::models::CredentialPayload;

use crate::runner::ExecFrame;

/// Maps a stored credential payload and a CLI record's bindings to the
/// environment the platform CLI expects.
pub fn materialize_cli_credential(
    payload: &CredentialPayload,
    bindings: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>, AppError> {
    validate_cli_credential_bindings(payload, bindings)?;
    if let CredentialPayload::Env { variables } = payload {
        if bindings.is_empty() {
            return Ok(variables.clone());
        }
    }
    let mut env = BTreeMap::new();
    for (name, source) in bindings {
        env.insert(name.clone(), resolve_binding(payload, source)?);
    }
    Ok(env)
}

pub fn validate_cli_credential_bindings(
    payload: &CredentialPayload,
    bindings: &BTreeMap<String, String>,
) -> Result<(), AppError> {
    if matches!(payload, CredentialPayload::Env { .. }) && bindings.is_empty() {
        return Ok(());
    }
    if bindings.is_empty() {
        return Err(AppError::new(
            ErrorCode::CredentialBindingInvalid,
            "CLI credentials require at least one environment binding",
        ));
    }
    for source in bindings.values() {
        assert_binding_source(payload, source, true)?;
    }
    Ok(())
}

fn resolve_binding(payload: &CredentialPayload, source: &str) -> Result<String, AppError> {
    assert_binding_source(payload, source, false)?;
    match payload {
        CredentialPayload::Env { variables } => source
            .strip_prefix("env:")
            .and_then(|name| variables.get(name).cloned())
            .ok_or_else(|| binding_unavailable(source)),
        CredentialPayload::Bearer { token } if source == "token" => Ok(token.clone()),
        CredentialPayload::ApiKey { value, .. } if source == "value" => Ok(value.clone()),
        CredentialPayload::Headers { headers } => source
            .strip_prefix("header:")
            .and_then(|name| headers.get(name).cloned())
            .ok_or_else(|| binding_unavailable(source)),
        CredentialPayload::OAuth(oauth) if source == "accessToken" => oauth
            .access_token
            .clone()
            .ok_or_else(|| binding_unavailable(source)),
        _ => Err(binding_unavailable(source)),
    }
}

fn assert_binding_source(
    payload: &CredentialPayload,
    source: &str,
    allow_pending_oauth: bool,
) -> Result<(), AppError> {
    match payload {
        CredentialPayload::Env { variables } => {
            if source
                .strip_prefix("env:")
                .is_some_and(|name| variables.contains_key(name))
            {
                return Ok(());
            }
        }
        CredentialPayload::Bearer { .. } if source == "token" => return Ok(()),
        CredentialPayload::ApiKey { .. } if source == "value" => return Ok(()),
        CredentialPayload::Headers { headers } => {
            if source
                .strip_prefix("header:")
                .is_some_and(|name| headers.contains_key(name))
            {
                return Ok(());
            }
        }
        CredentialPayload::OAuth(oauth) if source == "accessToken" => {
            if oauth.access_token.is_some() || allow_pending_oauth {
                return Ok(());
            }
            return Err(AppError::new(
                ErrorCode::CredentialAuthorizationRequired,
                "OAuth credential requires authorization before CLI execution",
            ));
        }
        _ => {}
    }
    Err(binding_unavailable(source))
}

fn binding_unavailable(source: &str) -> AppError {
    AppError::new(
        ErrorCode::CredentialBindingInvalid,
        format!("Credential binding source \"{source}\" is not available"),
    )
}

/// A probe's stdout, parsed for `version` and `loggedIn`/`logged_in`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ProbeOutput {
    pub version: Option<String>,
    pub logged_in: bool,
}

pub fn parse_probe_output(frames: &[ExecFrame]) -> ProbeOutput {
    let stdout: String = frames
        .iter()
        .filter_map(|frame| match frame {
            ExecFrame::Stdout { data } => Some(data.as_str()),
            _ => None,
        })
        .collect();
    parse_probe_text(&stdout)
}

pub fn parse_probe_text(stdout: &str) -> ProbeOutput {
    let mut parsed = ProbeOutput::default();
    for line in stdout.split('\n') {
        let trimmed = line.trim();
        if let Some(value) = trimmed.strip_prefix("version=") {
            if !value.is_empty() {
                parsed.version = Some(value.to_string());
            }
        }
        let lower = trimmed.to_ascii_lowercase();
        if let Some(value) = lower
            .strip_prefix("loggedin=")
            .or_else(|| lower.strip_prefix("logged_in="))
        {
            if value == "true" || value == "false" {
                parsed.logged_in = value == "true";
            }
        }
    }
    parsed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bindings(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect()
    }

    #[test]
    fn env_payloads_project_wholesale_without_bindings() {
        let payload = CredentialPayload::Env {
            variables: bindings(&[("AZURE_CLIENT_ID", "abc")]),
        };
        let env = materialize_cli_credential(&payload, &BTreeMap::new()).unwrap();
        assert_eq!(env.get("AZURE_CLIENT_ID").map(String::as_str), Some("abc"));
    }

    #[test]
    fn bindings_rename_sources_to_their_target_names() {
        let payload = CredentialPayload::Bearer {
            token: "tok".into(),
        };
        let env =
            materialize_cli_credential(&payload, &bindings(&[("GITHUB_TOKEN", "token")])).unwrap();
        assert_eq!(env.get("GITHUB_TOKEN").map(String::as_str), Some("tok"));
    }

    #[test]
    fn header_bindings_pick_a_single_header() {
        let payload = CredentialPayload::Headers {
            headers: bindings(&[("Authorization", "Bearer x")]),
        };
        let env =
            materialize_cli_credential(&payload, &bindings(&[("TOKEN", "header:Authorization")]))
                .unwrap();
        assert_eq!(env.get("TOKEN").map(String::as_str), Some("Bearer x"));
    }

    #[test]
    fn unusable_sources_are_rejected_before_spawning() {
        let payload = CredentialPayload::Bearer {
            token: "tok".into(),
        };
        let error =
            materialize_cli_credential(&payload, &bindings(&[("TOKEN", "env:NOPE")])).unwrap_err();
        assert_eq!(error.code, ErrorCode::CredentialBindingInvalid);
    }

    #[test]
    fn a_credential_without_bindings_cannot_be_projected() {
        let payload = CredentialPayload::Bearer {
            token: "tok".into(),
        };
        let error = materialize_cli_credential(&payload, &BTreeMap::new()).unwrap_err();
        assert_eq!(
            error.message,
            "CLI credentials require at least one environment binding"
        );
    }

    #[test]
    fn probe_output_parses_version_and_login_state() {
        let parsed = parse_probe_text("version=1.2.3\nloggedIn=TRUE\n");
        assert_eq!(parsed.version.as_deref(), Some("1.2.3"));
        assert!(parsed.logged_in);
        let parsed = parse_probe_text("logged_in=false\nversion=\n");
        assert!(parsed.version.is_none());
        assert!(!parsed.logged_in);
    }
}
