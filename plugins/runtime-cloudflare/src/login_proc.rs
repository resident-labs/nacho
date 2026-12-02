use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use nacho_contracts::ui::UiActionRes;
use nacho_kernel::Context;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::oneshot;

use crate::api;
use crate::auth;
use crate::host::HostError;
use crate::native::ContextHost;
use crate::provision;

const AUTH_URL_TIMEOUT: Duration = Duration::from_secs(25);
const LOGIN_WAIT_TIMEOUT: Duration = Duration::from_secs(600);
const SHUTDOWN_WAIT_TIMEOUT: Duration = Duration::from_secs(2);
const WRANGLER_LOGIN_CMD: &str = "if command -v wrangler >/dev/null 2>&1; then exec wrangler login --browser=false; else exec npx --yes wrangler login --browser=false; fi";

struct ActiveLogin {
    auth_url: String,
    cancel_tx: Option<oneshot::Sender<()>>,
    done_rx: Option<oneshot::Receiver<()>>,
}

#[derive(Clone, Default)]
pub(crate) struct LoginManager {
    active: Arc<Mutex<Option<ActiveLogin>>>,
}

impl LoginManager {
    pub(crate) fn shutdown(&self) {
        let _ = self.take_and_cancel();
    }

    pub(crate) async fn shutdown_and_wait(&self) {
        if let Some(done_rx) = self.take_and_cancel() {
            let _ = tokio::time::timeout(SHUTDOWN_WAIT_TIMEOUT, done_rx).await;
        }
    }

    fn take_and_cancel(&self) -> Option<oneshot::Receiver<()>> {
        let previous = self
            .active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()?;
        if let Some(tx) = previous.cancel_tx {
            let _ = tx.send(());
        }
        previous.done_rx
    }

    pub(crate) async fn start(&self, ctx: Context) -> Result<UiActionRes, HostError> {
        let host = ContextHost::new(ctx.clone());
        api::mark_signing_in(&host).await?;
        if let Some(account) = provision::whoami(&host).await? {
            return api::provision_and_finish(&host, account).await;
        }
        self.shutdown_and_wait().await;
        let (child, auth_url) = match spawn_and_capture_url().await {
            Ok(pair) => pair,
            Err(err) => return api::fail(&host, err.message).await,
        };
        api::register_auth_prompt(&host, auth_url.clone(), None).await?;
        let (cancel_tx, cancel_rx) = oneshot::channel();
        let (done_tx, done_rx) = oneshot::channel();
        *self.active.lock().unwrap_or_else(|e| e.into_inner()) = Some(ActiveLogin {
            auth_url: auth_url.clone(),
            cancel_tx: Some(cancel_tx),
            done_rx: Some(done_rx),
        });
        let active = Arc::clone(&self.active);
        tokio::spawn(watch_login_process(ctx, active, child, cancel_rx, done_tx));
        Ok(UiActionRes {
            ok: true,
            message: Some("Open the Cloudflare sign-in link to continue.".to_owned()),
            data: json!({ "auth_url": auth_url }),
        })
    }

    pub(crate) async fn submit_callback(
        &self,
        ctx: Context,
        payload: Value,
    ) -> Result<UiActionRes, HostError> {
        let active_url = self
            .active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|login| login.auth_url.clone());
        let host = ContextHost::new(ctx);
        api::submit_auth_callback_with_url(&host, &payload, active_url).await
    }

    pub(crate) async fn cancel(&self, ctx: Context) -> Result<UiActionRes, HostError> {
        self.shutdown_and_wait().await;
        let host = ContextHost::new(ctx);
        api::cancel_auth(&host).await
    }
}

async fn spawn_and_capture_url() -> Result<(Child, String), HostError> {
    let mut cmd = Command::new("sh");
    cmd.arg("-c")
        .arg(WRANGLER_LOGIN_CMD)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = cmd
        .spawn()
        .map_err(|err| HostError::new("cloudflare_auth", format!("Failed to start wrangler: {err}")))?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let captured = tokio::time::timeout(AUTH_URL_TIMEOUT, read_auth_url(stdout, stderr)).await;
    match captured {
        Ok(Ok(url)) => Ok((child, url)),
        Ok(Err(msg)) => {
            let _ = child.kill().await;
            Err(HostError::new("cloudflare_auth", msg))
        }
        Err(_) => {
            let _ = child.kill().await;
            Err(HostError::new(
                "cloudflare_auth",
                "Timed out waiting for wrangler login to print a Cloudflare sign-in URL.",
            ))
        }
    }
}

async fn read_auth_url<O, E>(stdout: Option<O>, stderr: Option<E>) -> Result<String, String>
where
    O: AsyncRead + Unpin + Send + 'static,
    E: AsyncRead + Unpin + Send + 'static,
{
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    if let Some(out) = stdout {
        spawn_line_reader(out, tx.clone());
    }
    if let Some(err) = stderr {
        spawn_line_reader(err, tx.clone());
    }
    drop(tx);
    let mut last_line = String::new();
    while let Some(line) = rx.recv().await {
        if let Some(url) = auth::extract_cloudflare_auth_url(&line) {
            return Ok(url);
        }
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            last_line = trimmed.to_owned();
        }
    }
    if last_line.is_empty() {
        Err("wrangler login exited before printing a Cloudflare sign-in URL.".to_owned())
    } else {
        Err(last_line)
    }
}

fn spawn_line_reader<R: AsyncRead + Unpin + Send + 'static>(
    reader: R,
    tx: tokio::sync::mpsc::UnboundedSender<String>,
) {
    tokio::spawn(async move {
        let mut lines = BufReader::new(reader).lines();
        let mut forward = true;
        while let Ok(Some(line)) = lines.next_line().await {
            if forward && tx.send(line).is_err() {
                forward = false;
            }
        }
    });
}

async fn watch_login_process(
    ctx: Context,
    active: Arc<Mutex<Option<ActiveLogin>>>,
    mut child: Child,
    cancel_rx: oneshot::Receiver<()>,
    done_tx: oneshot::Sender<()>,
) {
    let outcome = tokio::select! {
        res = child.wait() => Some(res),
        _ = cancel_rx => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            None
        }
        _ = tokio::time::sleep(LOGIN_WAIT_TIMEOUT) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            let _ = active.lock().unwrap_or_else(|e| e.into_inner()).take();
            let host = ContextHost::new(ctx);
            let _ = api::cancel_auth(&host).await;
            let _ = done_tx.send(());
            return;
        }
    };
    let _ = active.lock().unwrap_or_else(|e| e.into_inner()).take();
    let _ = done_tx.send(());
    let Some(status) = outcome else {
        return;
    };
    let host = ContextHost::new(ctx);
    match status {
        Ok(exit) if exit.success() => {
            let _ = api::complete_after_login(&host).await;
        }
        Ok(exit) => {
            let msg = format!("Cloudflare sign-in exited with status {exit}.");
            let _ = api::fail(&host, msg).await;
        }
        Err(err) => {
            let _ = api::fail(&host, format!("Cloudflare sign-in failed: {err}")).await;
        }
    }
}
