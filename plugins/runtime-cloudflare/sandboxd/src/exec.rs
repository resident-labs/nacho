use std::collections::BTreeMap;
use std::convert::Infallible;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

use crate::changes::collect_delta;
use crate::state::{AppState, resolve_workspace_cwd};

const DEFAULT_TIMEOUT_MS: u64 = 300_000;
const MAX_TIMEOUT_MS: u64 = 600_000;
const BACKEND_NAME: &str = "cf-container";

#[derive(Debug, Deserialize)]
pub struct ExecReq {
    #[serde(default)]
    pub command: String,
    #[serde(default)]
    pub cwd: String,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecRes {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: i32,
    pub file_changes: BTreeMap<String, String>,
    pub deleted_files: Vec<String>,
    pub backend_used: String,
}

fn busy_response() -> Response {
    (
        StatusCode::CONFLICT,
        Json(json!({ "ok": false, "error": "container_busy" })),
    )
        .into_response()
}

fn uninitialized_response() -> Response {
    (
        StatusCode::CONFLICT,
        Json(json!({
            "ok": false,
            "code": "checkout_uninitialized",
            "error": "checkout_uninitialized",
            "message": "Workspace checkout is not initialized; call /hydrate first"
        })),
    )
        .into_response()
}

pub async fn exec_sync(State(state): State<AppState>, Json(req): Json<ExecReq>) -> Response {
    let Some(_writer_guard) = state.try_enter_writer() else {
        return busy_response();
    };
    if !state.is_hydrated().await {
        return uninitialized_response();
    }
    let res = run_command(&state, &req, None).await;
    Json(res).into_response()
}

pub async fn exec_stream(State(state): State<AppState>, Json(req): Json<ExecReq>) -> Response {
    let Some(writer_guard) = state.try_enter_writer() else {
        return busy_response();
    };
    if !state.is_hydrated().await {
        return uninitialized_response();
    }
    let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(128);
    tokio::spawn(async move {
        let _guard = writer_guard;
        let res = run_command(&state, &req, Some(tx.clone())).await;
        let frame = json!({ "type": "done", "result": res });
        let _ = tx.send(Ok(Event::default().data(frame.to_string()))).await;
    });
    Sse::new(ReceiverStream::new(rx))
        .keep_alive(
            KeepAlive::new()
                .interval(Duration::from_secs(10))
                .text("keepalive"),
        )
        .into_response()
}

fn build_shell_command(state: &AppState, req: &ExecReq) -> Result<Command, String> {
    let work_dir = resolve_workspace_cwd(&state.workspace_dir, &req.cwd)?;
    let path_env = build_path_env(&state.cargo_home);
    let mut cmd = Command::new("/bin/bash");
    cmd.arg("-c")
        .arg(&req.command)
        .current_dir(&work_dir)
        .env("CARGO_HOME", &state.cargo_home)
        .env("PATH", path_env)
        .env("TERM", "dumb")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    cmd.process_group(0);
    for (k, v) in &req.env {
        cmd.env(k, v);
    }
    Ok(cmd)
}

#[cfg(unix)]
fn kill_process_group(pgid: i32) {
    if pgid > 0 {
        unsafe {
            libc::kill(-pgid, libc::SIGKILL);
        }
    }
}

#[cfg(not(unix))]
fn kill_process_group(_pgid: i32) {}

async fn run_command(
    state: &AppState,
    req: &ExecReq,
    sse: Option<mpsc::Sender<Result<Event, Infallible>>>,
) -> ExecRes {
    let timeout = Duration::from_millis(
        req.timeout_ms
            .unwrap_or(DEFAULT_TIMEOUT_MS)
            .clamp(1_000, MAX_TIMEOUT_MS),
    );
    let mut cmd = match build_shell_command(state, req) {
        Ok(cmd) => cmd,
        Err(err) => return failed_exec(err),
    };
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) => return failed_exec(format!("failed to spawn shell: {err}")),
    };
    let pgid = child.id().and_then(|id| i32::try_from(id).ok());
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let out_task = tokio::spawn(pump_stream(stdout_pipe, "stdout", sse.clone()));
    let err_task = tokio::spawn(pump_stream(stderr_pipe, "stderr", sse));
    let status = tokio::time::timeout(timeout, child.wait()).await;
    let (exit_code, timed_out, signal_note) = match status {
        Ok(Ok(exit)) => interpret_exit(exit),
        Ok(Err(err)) => (1, false, Some(format!("process wait failed: {err}"))),
        Err(_) => {
            if let Some(id) = pgid {
                kill_process_group(id);
            }
            let _ = child.kill().await;
            (124, true, None)
        }
    };
    let stdout = out_task.await.unwrap_or_default();
    let mut stderr = err_task.await.unwrap_or_default();
    if let Some(note) = signal_note {
        append_stderr(&mut stderr, &note);
    }
    if timed_out {
        append_stderr(
            &mut stderr,
            &format!("command timed out after {}ms", timeout.as_millis()),
        );
    }
    let (file_changes, deleted_files) = collect_delta(state).await;
    if !state.workspace_dir.join(".git").exists() {
        state.refresh_baseline().await;
    }
    ExecRes {
        stdout,
        stderr,
        exit_code,
        file_changes,
        deleted_files,
        backend_used: BACKEND_NAME.to_owned(),
    }
}

async fn pump_stream<R: AsyncRead + Unpin>(
    pipe: Option<R>,
    stream_name: &'static str,
    sse: Option<mpsc::Sender<Result<Event, Infallible>>>,
) -> String {
    let Some(mut reader) = pipe else {
        return String::new();
    };
    let mut acc = String::new();
    let mut buf = [0_u8; 4096];
    while let Ok(n) = reader.read(&mut buf).await {
        if n == 0 {
            break;
        }
        let chunk = String::from_utf8_lossy(&buf[..n]).into_owned();
        acc.push_str(&chunk);
        if let Some(ref tx) = sse {
            let payload = json!({
                "type": "chunk",
                "stream": stream_name,
                "chunk": chunk,
            });
            let _ = tx
                .send(Ok(Event::default().data(payload.to_string())))
                .await;
        }
    }
    acc
}

pub(crate) fn build_path_env(cargo_home: &Path) -> String {
    let base = std::env::var("PATH").unwrap_or_else(|_| {
        "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".to_owned()
    });
    let cargo_bin = cargo_home.join("bin");
    format!(
        "{}:/usr/local/cargo/bin:{base}",
        cargo_bin.to_string_lossy()
    )
}

fn append_stderr(stderr: &mut String, line: &str) {
    if !stderr.is_empty() {
        stderr.push('\n');
    }
    stderr.push_str(line);
}

#[cfg(unix)]
fn interpret_exit(exit: std::process::ExitStatus) -> (i32, bool, Option<String>) {
    use std::os::unix::process::ExitStatusExt;
    if let Some(code) = exit.code() {
        return (code, false, None);
    }
    if let Some(sig) = exit.signal() {
        let hint = if sig == 9 { " (SIGKILL / possible OOM)" } else { "" };
        return (
            128 + sig,
            false,
            Some(format!("process terminated by signal {sig}{hint}")),
        );
    }
    (1, false, Some("process terminated unexpectedly".to_owned()))
}

#[cfg(not(unix))]
fn interpret_exit(exit: std::process::ExitStatus) -> (i32, bool, Option<String>) {
    (exit.code().unwrap_or(1), false, None)
}

fn failed_exec(stderr: String) -> ExecRes {
    ExecRes {
        stdout: String::new(),
        stderr,
        exit_code: 1,
        file_changes: BTreeMap::new(),
        deleted_files: Vec::new(),
        backend_used: BACKEND_NAME.to_owned(),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use std::fs;

    #[tokio::test]
    async fn resolve_workspace_cwd_accepts_relative_and_abs_inside_workspace_and_rejects_invalid() {
        let base = std::env::temp_dir().join(format!("nacho-sandboxd-cwd-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let sub = base.join("packages/app");
        let spaced = base.join(" spaced ");
        fs::create_dir_all(&sub).unwrap();
        fs::create_dir_all(&spaced).unwrap();
        fs::write(base.join("README.md"), "hi").unwrap();
        let canon_base = fs::canonicalize(&base).unwrap();
        let canon_sub = fs::canonicalize(&sub).unwrap();
        let canon_spaced = fs::canonicalize(&spaced).unwrap();

        for root in ["", "   ", ".", "./", &base.to_string_lossy(), &format!("{}/.", base.display())] {
            assert_eq!(resolve_workspace_cwd(&base, root).unwrap(), canon_base);
        }
        assert_eq!(resolve_workspace_cwd(&base, "packages/app").unwrap(), canon_sub);
        assert_eq!(resolve_workspace_cwd(&base, "./packages/app").unwrap(), canon_sub);
        assert_eq!(resolve_workspace_cwd(&base, &sub.to_string_lossy()).unwrap(), canon_sub);
        assert_eq!(resolve_workspace_cwd(&base, " spaced ").unwrap(), canon_spaced);

        for bad in [
            "../outside".to_owned(),
            format!("{}/../outside", base.display()),
            "/etc".to_owned(),
            "does/not/exist".to_owned(),
            "README.md".to_owned(),
        ] {
            assert!(resolve_workspace_cwd(&base, &bad).is_err());
        }

        let state = AppState::new(base.clone(), base.join("cargo"), base.join("persist"));
        let res = run_command(
            &state,
            &ExecReq {
                command: "echo should-not-run".to_owned(),
                cwd: "does/not/exist".to_owned(),
                timeout_ms: Some(5_000),
                env: BTreeMap::new(),
            },
            None,
        )
        .await;
        assert_eq!(res.exit_code, 1);
        assert!(res.stdout.is_empty());
        assert!(res.stderr.contains("does not exist"));

        let _ = fs::remove_dir_all(&base);
    }
}
