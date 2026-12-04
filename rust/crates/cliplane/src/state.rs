//! Hosted CLI state volumes: move login state between machines as tar archives.
//!
//! Login state lives in a Docker named volume on the host, not in ToolHome, so
//! it moves as an archive: a helper container mounts the volume and streams a
//! tar. Contents are secrets — every entry point that calls this is admin-only
//! and audited (the control layer appends the audit events).

use std::process::Stdio;

use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use toolhome_core::error::AppError;
use toolhome_store::{CliRecord, ExecutionMode};

/// Ceiling for one volume archive; state is small configuration and token files.
pub const STATE_ARCHIVE_MAX_BYTES: usize = 64 * 1024 * 1024;

const HELPER_IMAGE: &str = "alpine:3.20";

/// Errors carry the same codes the TypeScript CLI plane returns; the TS code
/// travels in `detail` because the Rust error type uses an enum for codes.
pub fn state_error(code: &str, message: impl Into<String>) -> AppError {
    AppError::new(
        toolhome_core::error::ErrorCode::InvalidInput,
        message.into(),
    )
    .with_detail(serde_json::json!({ "tsCode": code }))
}

/// Resolves the declared Docker volume for a state transfer.
///
/// Anything not backed by a writable Docker volume is refused rather than
/// guessed at, exactly like the TypeScript `#stateVolume`.
pub fn declared_state_volume(record: &CliRecord, volume: &str) -> Result<String, AppError> {
    if record.execution_mode != ExecutionMode::Docker {
        return Err(state_error(
            "cli_state_unavailable",
            format!(
                "CLI \"{}\" runs on the host and keeps no container volume state",
                record.slug
            ),
        ));
    }
    let declared = record
        .container_volumes
        .iter()
        .find(|item| item.source == volume)
        .ok_or_else(|| {
            state_error(
                "cli_state_volume_unknown",
                format!("CLI \"{}\" declares no volume \"{}\"", record.slug, volume),
            )
        })?;
    Ok(declared.source.clone())
}

/// Archives one named volume. Resolution is capped at [`STATE_ARCHIVE_MAX_BYTES`].
pub async fn export_volume_archive(volume: &str) -> Result<Vec<u8>, AppError> {
    run_volume_helper(
        volume,
        &["tar", "-cf", "-", "-C", "/data", "."],
        VolumeMode::ReadOnly,
        None,
        Some(STATE_ARCHIVE_MAX_BYTES),
    )
    .await
    .map(|bytes| bytes.unwrap_or_default())
}

/// Replaces the contents of one named volume with `archive`.
pub async fn import_volume_archive(volume: &str, archive: &[u8]) -> Result<usize, AppError> {
    if archive.len() > STATE_ARCHIVE_MAX_BYTES {
        return Err(state_error(
            "state_archive_too_large",
            format!(
                "archive exceeds the {} byte transfer limit",
                STATE_ARCHIVE_MAX_BYTES
            ),
        ));
    }
    // The volume starts empty on a fresh target; the helper drains it first.
    const RESTORE_SCRIPT: &str =
        "rm -rf /data/..?* /data/.[!.]* /data/* 2>/dev/null; tar -xf - -C /data";
    let bytes = run_volume_helper(
        volume,
        &["sh", "-c", RESTORE_SCRIPT],
        VolumeMode::ReadWrite,
        Some(archive),
        None,
    )
    .await?
    .unwrap_or_default();
    if bytes.len() < archive.len() {
        return Err(state_error(
            "state_transfer_failed",
            "the helper closed its stdout before consuming the whole archive",
        ));
    }
    Ok(bytes.len())
}

enum VolumeMode {
    ReadOnly,
    ReadWrite,
}

/// Spawns the helper container and collects stdout. `input` is written to
/// stdin when present; `stdout_limit` kills the child past the cap.
async fn run_volume_helper(
    volume: &str,
    container_argv: &[&str],
    mode: VolumeMode,
    input: Option<&[u8]>,
    stdout_limit: Option<usize>,
) -> Result<Option<Vec<u8>>, AppError> {
    let mut command = Command::new("docker");
    command.arg("run").arg("--rm");
    if input.is_some() {
        command.arg("--interactive");
    }
    match mode {
        VolumeMode::ReadOnly => {
            command.arg("--volume").arg(format!("{volume}:/data:ro"));
        }
        VolumeMode::ReadWrite => {
            command.arg("--volume").arg(format!("{volume}:/data"));
        }
    }
    command.arg(HELPER_IMAGE);
    command.args(container_argv);
    command.stdin(Stdio::piped());
    command.stdout(Stdio::piped());
    command.stderr(Stdio::piped());
    let mut child = command
        .spawn()
        .map_err(|error| state_error("state_transfer_failed", error.to_string()))?;

    // Drain stderr concurrently so a chatty helper never blocks the pipe.
    let mut stderr_pipe = child
        .stderr
        .take()
        .ok_or_else(|| state_error("state_transfer_failed", "helper stderr unavailable"))?;
    let stderr_task = tokio::spawn(async move {
        let mut failed = String::new();
        let mut buffer = vec![0u8; 4096];
        loop {
            match tokio::io::AsyncReadExt::read(&mut stderr_pipe, &mut buffer).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let chunk = String::from_utf8_lossy(&buffer[..n]);
                    if failed.is_empty() {
                        failed = chunk.to_string();
                    }
                    if failed.len() < 8192 {
                        failed.push_str(&chunk);
                    }
                }
            }
        }
        failed
    });

    if let Some(archive) = input {
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(archive).await.ok();
            stdin.flush().await.ok();
            drop(stdin);
        }
    } else if let Some(mut stdin) = child.stdin.take() {
        // Nothing is written to the helper; closing stdin lets it exit.
        stdin.shutdown().await.ok();
        drop(stdin);
    }

    let stdout_pipe = child
        .stdout
        .take()
        .ok_or_else(|| state_error("state_transfer_failed", "helper stdout unavailable"))?;
    let mut collected: Option<Vec<u8>> = if input.is_none() {
        Some(Vec::new())
    } else {
        None
    };
    let mut reader = stdout_pipe;
    let mut buffer = vec![0u8; 65_536];
    loop {
        match tokio::io::AsyncReadExt::read(&mut reader, &mut buffer).await {
            Ok(0) => break,
            Ok(n) => {
                if let Some(bytes) = collected.as_mut() {
                    bytes.extend_from_slice(&buffer[..n]);
                    if let Some(limit) = stdout_limit {
                        if bytes.len() > limit {
                            let _ = child.kill().await;
                            return Err(state_error(
                                "state_transfer_failed",
                                format!(
                                    "volume \"{volume}\" exceeds the {limit} byte transfer limit"
                                ),
                            ));
                        }
                    }
                }
            }
            Err(_) => break,
        }
    }

    let status = child
        .wait()
        .await
        .map_err(|error| state_error("state_transfer_failed", error.to_string()))?;
    let failed = stderr_task.await.unwrap_or_default();
    if !status.success() || !failed.trim().is_empty() {
        let message = if failed.trim().is_empty() {
            format!("tar helper exited with {}", status.code().unwrap_or(-1))
        } else {
            failed
                .trim()
                .lines()
                .last()
                .unwrap_or("tar helper failed")
                .to_string()
        };
        return Err(state_error("state_transfer_failed", message));
    }
    Ok(collected)
}

#[cfg(test)]
mod tests {
    use super::*;
    use toolhome_store::{AuthStrategy, ContainerVolume};

    fn record(execution_mode: ExecutionMode, volumes: Vec<ContainerVolume>) -> CliRecord {
        CliRecord {
            id: "cli-1".into(),
            slug: "codex".into(),
            name: "Codex".into(),
            command: "codex".into(),
            execution_mode,
            entrypoint: None,
            auth_strategy: AuthStrategy::None,
            container_volumes: volumes,
            platform: None,
            allow_list: Default::default(),
            credential_bindings: Default::default(),
            interactive: false,
            credential_id: None,
            probe: None,
            enabled: true,
            timeout_ms: 30_000,
            max_output_bytes: 1_048_576,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        }
    }

    #[test]
    fn host_execution_refuses_state_transfer() {
        let record = record(ExecutionMode::Host, vec![]);
        let error = declared_state_volume(&record, "state").unwrap_err();
        assert!(error.message.contains("runs on the host"));
    }

    #[test]
    fn undeclared_volume_is_refused() {
        let record = record(
            ExecutionMode::Docker,
            vec![ContainerVolume {
                source: "codex-home".into(),
                target: "/home/codex".into(),
                read_only: false,
            }],
        );
        let error = declared_state_volume(&record, "other").unwrap_err();
        assert!(error.message.contains("declares no volume"));
        let resolved = declared_state_volume(&record, "codex-home").unwrap();
        assert_eq!(resolved, "codex-home");
    }

    #[test]
    fn import_rejects_oversized_archives_without_spawning_docker() {
        let oversized = vec![0u8; STATE_ARCHIVE_MAX_BYTES + 1];
        let result = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(import_volume_archive("codex-home", &oversized));
        let error = result.err().expect("oversized archive must be refused");
        assert!(error.message.contains("transfer limit"));
    }
}
