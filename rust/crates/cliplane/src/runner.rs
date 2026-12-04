//! Direct process execution and NDJSON frame streaming.
//!
//! Mirrors the TypeScript runner: the child is spawned without a shell, stdout
//! and stderr are forwarded as separate frames, the whole run is bounded by
//! `timeout_ms` (SIGTERM, then SIGKILL after a grace period), a cancelled
//! downstream aborts the same way, and output stops at `max_output_bytes`.
//! Docker-mode records run `docker run --rm -i …` with their entrypoint,
//! volumes, forwarded environment keys and optional auth bootstrap.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use serde::Serialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::oneshot;

/// Grace period between SIGTERM and SIGKILL, matching the TypeScript runner.
pub const KILL_GRACE_MS: u64 = 1_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ExecutionMode {
    #[default]
    Host,
    Docker,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AuthStrategy {
    #[default]
    None,
    AzureServicePrincipal,
    TailscaleAuthKey,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerVolume {
    pub source: String,
    pub target: String,
    pub read_only: bool,
}

#[derive(Debug, Clone)]
pub struct ExecRequest {
    pub command: String,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub stdin: Option<String>,
    pub timeout_ms: i64,
    pub max_output_bytes: i64,
    pub execution_mode: ExecutionMode,
    /// Environment variable names forwarded into the container (`docker --env`).
    pub container_env_keys: Vec<String>,
    pub container_volumes: Vec<ContainerVolume>,
    pub auth_strategy: AuthStrategy,
    pub entrypoint: Option<String>,
}

impl Default for ExecRequest {
    fn default() -> Self {
        Self {
            command: String::new(),
            args: Vec::new(),
            env: BTreeMap::new(),
            stdin: None,
            timeout_ms: 30_000,
            max_output_bytes: 64 * 1024,
            execution_mode: ExecutionMode::Host,
            container_env_keys: Vec::new(),
            container_volumes: Vec::new(),
            auth_strategy: AuthStrategy::None,
            entrypoint: None,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum ExecFrame {
    Stdout {
        data: String,
    },
    Stderr {
        data: String,
    },
    Exit {
        code: Option<i32>,
        #[serde(rename = "durationMs")]
        duration_ms: i64,
        result: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        truncated: Option<bool>,
    },
}

impl ExecFrame {
    /// One NDJSON line, exactly the TypeScript `encodeFrame` shape.
    pub fn to_ndjson(&self) -> String {
        let mut line = serde_json::to_string(self).unwrap_or_else(|_| "{}".to_string());
        line.push('\n');
        line
    }
}

#[derive(Debug, Clone)]
pub struct ExecOutcome {
    pub frames: Vec<ExecFrame>,
    pub result: String,
    pub code: Option<i32>,
    pub truncated: bool,
}

/// Azure service-principal bootstrap executed inside the container.
const AZURE_BOOTSTRAP: &str = "az login --service-principal --username \"$AZURE_CLIENT_ID\" --password \"$AZURE_CLIENT_SECRET\" --tenant \"$AZURE_TENANT_ID\" --output none && exec az \"$@\"";

/// Tailscale userspace bootstrap executed inside the container.
const TAILSCALE_BOOTSTRAP: &str = "mkdir -p /var/run/tailscale && tailscaled --tun=userspace-networking --statedir=/var/lib/tailscale --socket=/var/run/tailscale/tailscaled.sock >/tmp/tailscaled.log 2>&1 & daemon=$!; attempt=0; while [ \"$attempt\" -lt 50 ] && [ ! -S /var/run/tailscale/tailscaled.sock ]; do attempt=$((attempt + 1)); sleep 0.1; done; tailscale --socket=/var/run/tailscale/tailscaled.sock up --auth-key=\"$TS_AUTHKEY\" --reset >/dev/null 2>&1 && exec tailscale --socket=/var/run/tailscale/tailscaled.sock \"$@\"; status=$?; kill \"$daemon\" >/dev/null 2>&1 || true; wait \"$daemon\" >/dev/null 2>&1 || true; exit \"$status\"";

/// The program and arguments actually spawned. Host records run their binary
/// directly; docker records run `docker run` with the recorded container setup.
pub fn spawn_invocation(request: &ExecRequest) -> (String, Vec<String>) {
    if request.execution_mode == ExecutionMode::Host {
        return (request.command.clone(), request.args.clone());
    }
    let bootstrap = match request.auth_strategy {
        AuthStrategy::None => None,
        AuthStrategy::AzureServicePrincipal => Some(AZURE_BOOTSTRAP),
        AuthStrategy::TailscaleAuthKey => Some(TAILSCALE_BOOTSTRAP),
    };
    let container_argv: Vec<String> = match bootstrap {
        Some(script) => {
            let mut argv = vec!["-c".to_string(), script.to_string(), "--".to_string()];
            argv.extend(request.args.iter().cloned());
            argv
        }
        None => request.args.clone(),
    };

    let mut args = vec!["run".to_string(), "--rm".to_string(), "-i".to_string()];
    match bootstrap {
        // An auth bootstrap always needs a shell to run it.
        Some(_) => {
            args.push("--entrypoint".into());
            args.push("/bin/sh".into());
        }
        None => {
            if let Some(entrypoint) = &request.entrypoint {
                args.push("--entrypoint".into());
                args.push(entrypoint.clone());
            }
        }
    }
    for volume in &request.container_volumes {
        args.push("--volume".into());
        args.push(format!(
            "{}:{}{}",
            volume.source,
            volume.target,
            if volume.read_only { ":ro" } else { "" }
        ));
    }
    if request.auth_strategy == AuthStrategy::TailscaleAuthKey {
        args.push("--env".into());
        args.push("TS_STATE_DIR=/var/lib/tailscale".into());
    }
    for key in &request.container_env_keys {
        args.push("--env".into());
        args.push(key.clone());
    }
    args.push(request.command.clone());
    args.extend(container_argv);
    ("docker".to_string(), args)
}

/// Runs a CLI and collects its frames — the buffered convenience wrapper.
pub async fn exec_cli(request: ExecRequest) -> Result<ExecOutcome, String> {
    let mut frames = Vec::new();
    let mut outcome = exec_cli_stream(request, |frame| frames.push(frame), None).await?;
    outcome.frames = frames;
    Ok(outcome)
}

/// Runs a CLI, forwarding each frame as it is produced.
///
/// The returned outcome never carries frames: they were already emitted. A
/// spawn failure is reported as a `stderr` frame plus an `error` exit frame, the
/// same way the TypeScript runner surfaces it, so the HTTP response is still a
/// successful stream.
pub async fn exec_cli_stream<F>(
    request: ExecRequest,
    mut emit: F,
    cancel: Option<oneshot::Receiver<()>>,
) -> Result<ExecOutcome, String>
where
    F: FnMut(ExecFrame),
{
    let started = Instant::now();
    let (program, spawn_args) = spawn_invocation(&request);
    let mut command = Command::new(&program);
    command.args(&spawn_args);
    command.env_clear();
    for (key, value) in &request.env {
        command.env(key, value);
    }
    command.stdin(std::process::Stdio::piped());
    command.stdout(std::process::Stdio::piped());
    command.stderr(std::process::Stdio::piped());
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            emit(ExecFrame::Stderr {
                data: error.to_string(),
            });
            emit(ExecFrame::Exit {
                code: None,
                duration_ms: 0,
                result: "error".to_string(),
                truncated: None,
            });
            return Ok(ExecOutcome {
                frames: Vec::new(),
                result: "error".to_string(),
                code: None,
                truncated: false,
            });
        }
    };

    if let Some(mut stdin) = child.stdin.take() {
        let payload = request.stdin.clone().unwrap_or_default();
        let _ = stdin.write_all(payload.as_bytes()).await;
        // Closing stdin is what lets tools that read until EOF make progress.
        drop(stdin);
    }

    let mut stdout = child.stdout.take().ok_or("stdout unavailable")?;
    let mut stderr = child.stderr.take().ok_or("stderr unavailable")?;
    let budget = request.max_output_bytes.max(0) as usize;
    let mut used = 0usize;
    let mut truncated = false;
    let mut timed_out = false;
    let mut aborted = false;

    let deadline = Instant::now() + Duration::from_millis(request.timeout_ms.max(0) as u64);
    let cancel_fut = async move {
        match cancel {
            Some(receiver) => {
                let _ = receiver.await;
            }
            None => std::future::pending::<()>().await,
        }
    };
    tokio::pin!(cancel_fut);

    let mut out_buf = vec![0u8; 8_192];
    let mut err_buf = vec![0u8; 8_192];
    let mut stdout_open = true;
    let mut stderr_open = true;
    while stdout_open || stderr_open {
        let sleep = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline));
        tokio::pin!(sleep);
        let read = tokio::select! {
            biased;
            _ = &mut sleep => {
                timed_out = true;
                break;
            }
            _ = &mut cancel_fut => {
                aborted = true;
                break;
            }
            chunk = async {
                if stdout_open {
                    (stdout.read(&mut out_buf).await, true)
                } else {
                    std::future::pending().await
                }
            } => chunk,
            chunk = async {
                if stderr_open {
                    (stderr.read(&mut err_buf).await, false)
                } else {
                    std::future::pending().await
                }
            } => chunk,
        };
        match read {
            (Ok(0), is_stdout) => {
                if is_stdout {
                    stdout_open = false;
                } else {
                    stderr_open = false;
                }
            }
            (Ok(count), is_stdout) => {
                let bytes = if is_stdout {
                    &out_buf[..count]
                } else {
                    &err_buf[..count]
                };
                push_frame(
                    &mut emit,
                    if is_stdout { "stdout" } else { "stderr" },
                    bytes,
                    &mut used,
                    budget,
                    &mut truncated,
                );
            }
            (Err(_), is_stdout) => {
                if is_stdout {
                    stdout_open = false;
                } else {
                    stderr_open = false;
                }
            }
        }
    }

    let mut code = None;
    let result;
    if timed_out || aborted {
        terminate(child.id());
        let _ = tokio::time::timeout(Duration::from_millis(KILL_GRACE_MS), child.wait()).await;
        let _ = child.kill().await;
        let _ = child.wait().await;
        result = if aborted { "error" } else { "timeout" };
    } else {
        // Both streams are closed; the process may still be running.
        match child.try_wait() {
            Ok(Some(status)) => {
                code = status.code();
                result = if code == Some(0) { "ok" } else { "error" };
            }
            _ => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                match tokio::time::timeout(remaining, child.wait()).await {
                    Ok(Ok(status)) => {
                        code = status.code();
                        result = if code == Some(0) { "ok" } else { "error" };
                        let duration_ms = started.elapsed().as_millis() as i64;
                        emit(ExecFrame::Exit {
                            code,
                            duration_ms,
                            result: result.to_string(),
                            truncated: truncated.then_some(true),
                        });
                        return Ok(ExecOutcome {
                            frames: Vec::new(),
                            result: result.to_string(),
                            code,
                            truncated,
                        });
                    }
                    _ => {
                        terminate(child.id());
                        let _ = tokio::time::timeout(
                            Duration::from_millis(KILL_GRACE_MS),
                            child.wait(),
                        )
                        .await;
                        let _ = child.kill().await;
                        let _ = child.wait().await;
                        result = "timeout";
                    }
                }
            }
        }
    }
    let duration_ms = started.elapsed().as_millis() as i64;
    emit(ExecFrame::Exit {
        code,
        duration_ms,
        result: result.to_string(),
        truncated: truncated.then_some(true),
    });
    Ok(ExecOutcome {
        frames: Vec::new(),
        result: result.to_string(),
        code,
        truncated,
    })
}

/// SIGTERM first so the child can clean up, exactly like the TypeScript runner;
/// the caller escalates to SIGKILL after the grace period.
fn terminate(pid: Option<u32>) {
    #[cfg(unix)]
    if let Some(pid) = pid {
        // SAFETY: SIGTERM to a pid we spawned and still own; failure is ignored
        // because the child may already have exited.
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGTERM);
        }
        return;
    }
    // Non-unix: the kill below is the only portable signal available.
    let _ = pid;
}

fn push_frame<F>(
    emit: &mut F,
    stream: &str,
    bytes: &[u8],
    used: &mut usize,
    budget: usize,
    truncated: &mut bool,
) where
    F: FnMut(ExecFrame),
{
    if *used >= budget {
        *truncated = true;
        return;
    }
    let take = bytes.len().min(budget - *used);
    *used += take;
    if take < bytes.len() {
        *truncated = true;
    }
    let text = String::from_utf8_lossy(&bytes[..take]).into_owned();
    emit(if stream == "stdout" {
        ExecFrame::Stdout { data: text }
    } else {
        ExecFrame::Stderr { data: text }
    });
}

/// Non-interactive CLIs must not wait for a terminal or a pager.
pub fn enforcement_env() -> BTreeMap<String, String> {
    [
        ("CI", "true"),
        ("NO_COLOR", "1"),
        ("PAGER", "cat"),
        ("TERM", "dumb"),
    ]
    .into_iter()
    .map(|(key, value)| (key.to_string(), value.to_string()))
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host_request(command: &str, args: &[&str], budget: i64) -> ExecRequest {
        ExecRequest {
            command: command.into(),
            args: args.iter().map(|arg| arg.to_string()).collect(),
            max_output_bytes: budget,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn runs_a_command_without_a_shell_and_collects_frames() {
        let outcome = exec_cli(host_request("printf", &["hello"], 1_024))
            .await
            .unwrap();
        assert_eq!(outcome.result, "ok");
        assert!(
            matches!(outcome.frames.first(), Some(ExecFrame::Stdout { data }) if data == "hello")
        );
    }

    #[tokio::test]
    async fn truncates_output_at_the_budget() {
        let outcome = exec_cli(host_request("printf", &["abcdefghij"], 4))
            .await
            .unwrap();
        assert!(outcome.truncated);
        assert!(
            matches!(outcome.frames.first(), Some(ExecFrame::Stdout { data }) if data == "abcd")
        );
    }

    #[tokio::test]
    async fn streams_frames_before_the_process_exits() {
        let mut seen = Vec::new();
        let request = host_request(
            "sh",
            &["-c", "printf first; sleep 0.3; printf second"],
            1_024,
        );
        let outcome = exec_cli_stream(request, |frame| seen.push(frame), None)
            .await
            .unwrap();
        assert_eq!(outcome.result, "ok");
        let stdout: String = seen
            .iter()
            .filter_map(|frame| match frame {
                ExecFrame::Stdout { data } => Some(data.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(stdout, "firstsecond");
    }

    #[tokio::test]
    async fn a_silent_process_still_times_out() {
        // The TypeScript runner starts the timeout at spawn; a child that never
        // writes must not hang the request.
        let mut request = host_request("sleep", &["30"], 1_024);
        request.timeout_ms = 300;
        let started = Instant::now();
        let outcome = exec_cli(request).await.unwrap();
        assert_eq!(outcome.result, "timeout");
        assert!(outcome.code.is_none());
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn cancellation_kills_the_child() {
        let (sender, receiver) = oneshot::channel();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(150)).await;
            let _ = sender.send(());
        });
        let mut request = host_request("sleep", &["30"], 1_024);
        request.timeout_ms = 30_000;
        let outcome = exec_cli_stream(request, |_| {}, Some(receiver))
            .await
            .unwrap();
        assert_eq!(outcome.result, "error");
        assert!(outcome.code.is_none());
    }

    #[test]
    fn docker_invocation_carries_entrypoint_volumes_and_env_keys() {
        let request = ExecRequest {
            command: "ghcr.io/acme/tool:1".into(),
            args: vec!["status".into()],
            execution_mode: ExecutionMode::Docker,
            entrypoint: Some("/tool".into()),
            container_env_keys: vec!["AZURE_CLIENT_ID".into()],
            container_volumes: vec![ContainerVolume {
                source: "/srv/state".into(),
                target: "/state".into(),
                read_only: true,
            }],
            ..Default::default()
        };
        let (program, args) = spawn_invocation(&request);
        assert_eq!(program, "docker");
        assert_eq!(
            args,
            vec![
                "run",
                "--rm",
                "-i",
                "--entrypoint",
                "/tool",
                "--volume",
                "/srv/state:/state:ro",
                "--env",
                "AZURE_CLIENT_ID",
                "ghcr.io/acme/tool:1",
                "status",
            ]
        );
    }

    #[test]
    fn docker_auth_bootstrap_runs_through_a_shell() {
        let request = ExecRequest {
            command: "ghcr.io/acme/tool:1".into(),
            args: vec!["whoami".into()],
            execution_mode: ExecutionMode::Docker,
            auth_strategy: AuthStrategy::AzureServicePrincipal,
            ..Default::default()
        };
        let (_, args) = spawn_invocation(&request);
        assert_eq!(args[3], "--entrypoint");
        assert_eq!(args[4], "/bin/sh");
        assert_eq!(args[5], "ghcr.io/acme/tool:1");
        assert_eq!(args[6], "-c");
        assert!(args[7].contains("az login --service-principal"));
        assert_eq!(args[8], "--");
        assert_eq!(args[9], "whoami");
    }

    #[test]
    fn frames_encode_as_ndjson() {
        let line = ExecFrame::Stdout { data: "hi".into() }.to_ndjson();
        assert_eq!(line, "{\"type\":\"stdout\",\"data\":\"hi\"}\n");
        let exit = ExecFrame::Exit {
            code: Some(2),
            duration_ms: 5,
            result: "error".into(),
            truncated: Some(true),
        }
        .to_ndjson();
        assert_eq!(
            exit,
            "{\"type\":\"exit\",\"code\":2,\"durationMs\":5,\"result\":\"error\",\"truncated\":true}\n"
        );
    }
}
