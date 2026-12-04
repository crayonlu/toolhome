//! The CLI data plane: `POST /cli/{slug}/exec` (NDJSON stream) and
//! `GET /cli/{slug}/status`.
//!
//! Port of `src/cli-plane/routes.ts`: both routes require an admin Control Key,
//! every validation and the allow-list verdict happen before the response
//! stream starts, and the stream is `application/x-ndjson` with `no-store`.
//! A disconnected client aborts the child process.

use std::collections::{BTreeMap, HashSet};
use std::pin::Pin;
use std::task::{Context, Poll};

use axum::Extension;
use axum::body::{Body, Bytes};
use axum::extract::{Path, State};
use axum::http::header;
use axum::response::{IntoResponse, Response};
use futures::{Stream, StreamExt as _};
use serde::Deserialize;
use tokio::sync::{mpsc, oneshot};

use toolhome_cliplane::{
    AuthStrategy, ContainerVolume, ExecRequest, ExecutionMode, enforcement_env, exec_cli,
    exec_cli_stream, materialize_cli_credential, parse_probe_output,
};
use toolhome_core::error::{AppError, ErrorCode};
use toolhome_core::models::{
    ControlScope, EndpointType, EventLevel, NewEvent, PrincipalKind, ToolCallRecord, ToolCallStatus,
};
use toolhome_store::CliRecord;

use crate::auth::AuthPrincipal;
use crate::{AppState, error_response};

const NDJSON: &str = "application/x-ndjson";
/// The status probe is bounded to 30 s and 64 KiB, like the TypeScript service.
const PROBE_TIMEOUT_MS: i64 = 30_000;
const PROBE_MAX_OUTPUT_BYTES: i64 = 64 * 1024;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExecBody {
    #[serde(default)]
    argv: Vec<String>,
    #[serde(default)]
    stdin: Option<String>,
    #[serde(default)]
    timeout_ms: Option<i64>,
    #[serde(default)]
    max_output_bytes: Option<i64>,
}

/// `GET /cli/{slug}/status` — run the record's probe and report the result.
pub async fn cli_status(
    State(state): State<AppState>,
    Path(slug): Path<String>,
    Extension(principal): Extension<AuthPrincipal>,
) -> Response {
    if let Err(error) = require_admin(&principal) {
        return error_response(&error);
    }
    let record = match find_by_slug(&state, &slug).await {
        Ok(record) => record,
        Err(error) => return error_response(&error),
    };
    let last_checked_at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let Some(probe) = record.probe.clone() else {
        return (
            [
                (header::CONTENT_TYPE, "application/json"),
                (header::CACHE_CONTROL, "no-store"),
            ],
            serde_json::json!({
                "installed": serde_json::Value::Null,
                "version": serde_json::Value::Null,
                "loggedIn": false,
                "lastCheckedAt": last_checked_at,
            })
            .to_string(),
        )
            .into_response();
    };
    let (env, credential_keys) = match launch_env(&state, &record).await {
        Ok(env) => env,
        Err(error) => return error_response(&error),
    };
    let is_docker = record.execution_mode == toolhome_store::ExecutionMode::Docker;
    let request = ExecRequest {
        command: if is_docker {
            record.command.clone()
        } else {
            resolve_host_probe(&record, &probe.command)
        },
        args: probe.args.clone(),
        env: env.clone(),
        stdin: None,
        timeout_ms: record.timeout_ms.min(PROBE_TIMEOUT_MS),
        max_output_bytes: PROBE_MAX_OUTPUT_BYTES,
        execution_mode: execution_mode(&record),
        container_env_keys: if is_docker {
            container_env_keys(&record, &credential_keys)
        } else {
            Vec::new()
        },
        container_volumes: container_volumes(&record),
        auth_strategy: auth_strategy(&record),
        entrypoint: if is_docker {
            Some(probe.command.clone())
        } else {
            record.entrypoint.clone()
        },
    };
    let outcome = match exec_cli(request).await {
        Ok(outcome) => outcome,
        Err(error) => return error_response(&AppError::internal(error)),
    };
    let parsed = parse_probe_output(&outcome.frames);
    let body = serde_json::json!({
        "installed": outcome.code == Some(0),
        "version": parsed.version,
        "loggedIn": parsed.logged_in,
        "lastCheckedAt": last_checked_at,
    });
    (
        [
            (header::CONTENT_TYPE, "application/json"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        body.to_string(),
    )
        .into_response()
}

/// `POST /cli/{slug}/exec` — validate, then stream NDJSON frames.
pub async fn cli_exec(
    State(state): State<AppState>,
    Path(slug): Path<String>,
    Extension(principal): Extension<AuthPrincipal>,
    body: Bytes,
) -> Response {
    if let Err(error) = require_admin(&principal) {
        return error_response(&error);
    }
    let record = match find_by_slug(&state, &slug).await {
        Ok(record) => record,
        Err(error) => return error_response(&error),
    };
    if !record.enabled {
        return error_response(&AppError::new(
            ErrorCode::CliDisabled,
            format!("CLI \"{slug}\" is disabled"),
        ));
    }
    let input: ExecBody = match serde_json::from_slice(&body) {
        Ok(input) => input,
        Err(_) => {
            return error_response(&AppError::new(
                ErrorCode::ValidationError,
                "Request body must be JSON",
            ));
        }
    };
    if input.argv.is_empty() {
        return error_response(&AppError::new(
            ErrorCode::ValidationError,
            "argv must contain at least one entry",
        ));
    }
    match toolhome_cliplane::evaluate_allow_list(&input.argv, &record.allow_list) {
        toolhome_cliplane::AllowVerdict::Allow => {}
        toolhome_cliplane::AllowVerdict::Deny(reason) => {
            return error_response(&AppError::new(
                ErrorCode::CliDenied,
                format!("argv denied by allow-list: {reason}"),
            ));
        }
    }
    // Credentials resolve before the stream starts so authorization and binding
    // problems stay structured HTTP errors instead of frames.
    let request = match build_exec_request(
        &state,
        &record,
        input.argv.clone(),
        input.stdin.clone(),
        input.timeout_ms.unwrap_or(record.timeout_ms),
        input.max_output_bytes.unwrap_or(record.max_output_bytes),
    )
    .await
    {
        Ok(request) => request,
        Err(error) => return error_response(&error),
    };

    let (sender, receiver) = mpsc::channel::<Result<Bytes, std::convert::Infallible>>(32);
    let (cancel_sender, cancel_receiver) = oneshot::channel::<()>();
    let started_at = chrono::Utc::now();
    let audit_state = state.clone();
    let audit_record = record.clone();
    let redacted = redact_argv(&input.argv);
    tokio::spawn(async move {
        let frame_sender = sender.clone();
        let outcome = exec_cli_stream(
            request,
            |frame| {
                let _ = frame_sender.try_send(Ok(Bytes::from(frame.to_ndjson())));
            },
            Some(cancel_receiver),
        )
        .await;
        let duration_ms = chrono::Utc::now()
            .signed_duration_since(started_at)
            .num_milliseconds()
            .max(0);
        drop(sender);
        let (result, code, truncated) = match outcome {
            Ok(outcome) => (outcome.result, outcome.code, outcome.truncated),
            Err(error) => {
                // The child could not be inspected; report it in the audit trail
                // but do not emit a second exit frame (the runner already did).
                tracing::warn!("cli exec failed: {error}");
                ("error".to_string(), None, false)
            }
        };
        record_audit(
            &audit_state,
            &audit_record,
            &redacted,
            &result,
            code,
            duration_ms,
            truncated,
            started_at,
        )
        .await;
    });

    let stream = CancelOnDrop {
        inner: ReceiverStream::new(receiver),
        cancel: Some(cancel_sender),
    };
    (
        [
            (header::CONTENT_TYPE, NDJSON),
            (header::CACHE_CONTROL, "no-store"),
        ],
        Body::from_stream(stream),
    )
        .into_response()
}

fn require_admin(principal: &AuthPrincipal) -> Result<(), AppError> {
    if principal.scope == ControlScope::Admin {
        return Ok(());
    }
    Err(AppError::new(
        ErrorCode::Forbidden,
        "This operation requires an admin control key",
    ))
}

async fn find_by_slug(state: &AppState, slug: &str) -> Result<CliRecord, AppError> {
    match state.store.get_cli_by_slug(slug).await? {
        Some(record) => Ok(record),
        None => Err(AppError::new(
            ErrorCode::CliNotFound,
            format!("CLI \"{slug}\" not found"),
        )),
    }
}

/// The child environment: process env + non-interactive enforcement vars +
/// the record's credential projected through its bindings.
async fn launch_env(
    state: &AppState,
    record: &CliRecord,
) -> Result<(BTreeMap<String, String>, Vec<String>), AppError> {
    let mut env: BTreeMap<String, String> = std::env::vars().collect();
    let mut keys: Vec<String> = Vec::new();
    if !record.interactive {
        env.extend(enforcement_env());
    }
    if let Some(credential_id) = &record.credential_id {
        let stored = state
            .store
            .get_credential_payload(credential_id)
            .await?
            .ok_or_else(|| {
                AppError::new(ErrorCode::CredentialNotFound, "Credential not found")
                    .with_status(400)
            })?;
        let projected = materialize_cli_credential(&stored.payload, &record.credential_bindings)?;
        keys = projected.keys().cloned().collect();
        env.extend(projected);
    }
    Ok((env, keys))
}

/// Builds the process request for an allow-listed run. Credentials, enforcement
/// vars and container forwarding are resolved here so both exec entry points
/// (the CLI plane and the control API) behave identically.
pub(crate) async fn build_exec_request(
    state: &AppState,
    record: &CliRecord,
    argv: Vec<String>,
    stdin: Option<String>,
    timeout_ms: i64,
    max_output_bytes: i64,
) -> Result<ExecRequest, AppError> {
    let (env, credential_keys) = launch_env(state, record).await?;
    let is_docker = record.execution_mode == toolhome_store::ExecutionMode::Docker;
    Ok(ExecRequest {
        command: record.command.clone(),
        args: argv,
        env,
        stdin,
        timeout_ms: timeout_ms.min(record.timeout_ms),
        max_output_bytes: max_output_bytes.min(record.max_output_bytes),
        execution_mode: execution_mode(record),
        container_env_keys: if is_docker {
            container_env_keys(record, &credential_keys)
        } else {
            Vec::new()
        },
        container_volumes: container_volumes(record),
        auth_strategy: auth_strategy(record),
        entrypoint: record.entrypoint.clone(),
    })
}

fn execution_mode(record: &CliRecord) -> ExecutionMode {
    match record.execution_mode {
        toolhome_store::ExecutionMode::Host => ExecutionMode::Host,
        toolhome_store::ExecutionMode::Docker => ExecutionMode::Docker,
    }
}

fn auth_strategy(record: &CliRecord) -> AuthStrategy {
    match record.auth_strategy {
        toolhome_store::AuthStrategy::None => AuthStrategy::None,
        toolhome_store::AuthStrategy::AzureServicePrincipal => AuthStrategy::AzureServicePrincipal,
        toolhome_store::AuthStrategy::TailscaleAuthKey => AuthStrategy::TailscaleAuthKey,
    }
}

fn container_volumes(record: &CliRecord) -> Vec<ContainerVolume> {
    if record.execution_mode != toolhome_store::ExecutionMode::Docker {
        return Vec::new();
    }
    record
        .container_volumes
        .iter()
        .map(|volume| ContainerVolume {
            source: volume.source.clone(),
            target: volume.target.clone(),
            read_only: volume.read_only,
        })
        .collect()
}

/// Only the names are forwarded into the container; the values stay in this
/// process's environment, exactly like the TypeScript `#containerEnvKeys`.
fn container_env_keys(record: &CliRecord, credential_keys: &[String]) -> Vec<String> {
    if record.execution_mode != toolhome_store::ExecutionMode::Docker {
        return Vec::new();
    }
    let mut keys: HashSet<String> = HashSet::new();
    if !record.interactive {
        keys.extend(enforcement_env().into_keys());
    }
    keys.extend(credential_keys.iter().cloned());
    let mut ordered: Vec<String> = keys.into_iter().collect();
    ordered.sort();
    ordered
}

/// Bare probe names resolve next to the installed host binary.
fn resolve_host_probe(record: &CliRecord, probe_command: &str) -> String {
    if probe_command.contains('/') || !record.command.contains('/') {
        return probe_command.to_string();
    }
    use std::path::Path;
    match Path::new(&record.command).parent() {
        Some(parent) => parent.join(probe_command).display().to_string(),
        None => probe_command.to_string(),
    }
}

/// Argument redaction for the audit trail: values of secret-looking flags.
fn redact_argv(argv: &[String]) -> Vec<String> {
    fn is_secret(name: &str) -> bool {
        let lowered = name.to_ascii_lowercase().replace(['_', '-'], "");
        lowered.contains("token")
            || lowered.contains("secret")
            || lowered.contains("password")
            || lowered.contains("passwd")
            || lowered.contains("apikey")
            || lowered.contains("credential")
    }
    let mut redacted = Vec::with_capacity(argv.len());
    let mut index = 0;
    while index < argv.len() {
        let argument = &argv[index];
        if let Some((name, _)) = argument.split_once('=') {
            if !name.is_empty() && is_secret(name) {
                redacted.push(format!("{name}=[REDACTED]"));
                index += 1;
                continue;
            }
        }
        if argument.starts_with('-') && is_secret(argument.trim_start_matches('-')) {
            redacted.push(argument.clone());
            if index + 1 < argv.len() {
                redacted.push("[REDACTED]".to_string());
                index += 2;
                continue;
            }
        }
        redacted.push(argument.clone());
        index += 1;
    }
    redacted
}

/// Appends the `cli.exec` event and mirrors the run into the calls panel.
#[allow(clippy::too_many_arguments)]
async fn record_audit(
    state: &AppState,
    record: &CliRecord,
    argv: &[String],
    result: &str,
    code: Option<i32>,
    duration_ms: i64,
    truncated: bool,
    started_at: chrono::DateTime<chrono::Utc>,
) {
    let _ = state
        .store
        .append_event(NewEvent {
            level: EventLevel::Info,
            event_type: "cli.exec".into(),
            server_id: None,
            message: format!("{} {}", record.slug, argv.join(" ")),
            detail: serde_json::json!({
                "slug": record.slug,
                "argv": argv,
                "exitCode": code,
                "durationMs": duration_ms,
                "result": result,
                "truncated": truncated,
            }),
        })
        .await;
    let status = match result {
        "ok" => ToolCallStatus::Success,
        "timeout" => ToolCallStatus::Timeout,
        _ if code.is_none() => ToolCallStatus::Rejected,
        _ => ToolCallStatus::ToolError,
    };
    let completed_at = chrono::Utc::now();
    let call = ToolCallRecord {
        id: uuid::Uuid::new_v4().to_string(),
        endpoint_type: EndpointType::Cli,
        principal_kind: PrincipalKind::Cli,
        principal_id: record.id.clone(),
        server_id: None,
        exposed_tool_name: record.slug.clone(),
        upstream_tool_name: argv.join(" "),
        status,
        error_type: (status != ToolCallStatus::Success).then(|| result.to_string()),
        started_at,
        completed_at,
        duration_ms,
    };
    let _ = state.store.insert_tool_calls(&[call]).await;
}

/// A `Stream` that aborts the child when the response body is dropped —
/// axum drops it when the client disconnects.
struct CancelOnDrop {
    inner: ReceiverStream,
    cancel: Option<oneshot::Sender<()>>,
}

impl Stream for CancelOnDrop {
    type Item = Result<Bytes, std::convert::Infallible>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        this.inner.poll_next_unpin(cx)
    }
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if let Some(sender) = self.cancel.take() {
            let _ = sender.send(());
        }
    }
}

/// Minimal stream over the frame channel; avoids pulling in tokio-stream.
struct ReceiverStream {
    receiver: mpsc::Receiver<Result<Bytes, std::convert::Infallible>>,
}

impl ReceiverStream {
    fn new(receiver: mpsc::Receiver<Result<Bytes, std::convert::Infallible>>) -> Self {
        Self { receiver }
    }
}

impl Stream for ReceiverStream {
    type Item = Result<Bytes, std::convert::Infallible>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.receiver.poll_recv(cx)
    }
}
