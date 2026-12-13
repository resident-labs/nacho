use std::sync::Mutex;

use nacho_contracts::compute::{ComputeSessionReq, RemoteGitDiffReq};
use nacho_contracts::ui::UiActionReq;
use nacho_kernel::{BoxFuture, Context, KernelError, Manifest, Payload, PluginInstance};
use serde_json::Value;

use crate::api;
use crate::cache::RemoteCache;
use crate::host::{Host, HostError, HostFuture};
use crate::login_proc::LoginManager;
use crate::manifest::{ID, PROVIDES, REQUIRES, SERVICE, VERSION};
#[cfg(not(target_arch = "wasm32"))]
use crate::export_changes::{
    self, ExportChangesReq, ExportChangesRes, MarkPublishedReq, MarkPublishedRes,
};
#[cfg(not(target_arch = "wasm32"))]
use crate::hydrate_repo::{self, HydrateRepoReq, HydrateRepoRes, ProbeRepoReq, ProbeRepoRes};
#[cfg(not(target_arch = "wasm32"))]
use crate::import_file::{self, ImportFileReq, ImportFileRes};
#[cfg(not(target_arch = "wasm32"))]
use crate::stream_exec::{
    self, ExportFileReq, ExportFileRes, SandboxExecStream, SandboxIdentity, StreamExecOpenReq,
};

pub struct RuntimeCloudflareNativePlugin {
    ctx: Mutex<Option<Context>>,
    login: LoginManager,
    cache: RemoteCache,
}

impl RuntimeCloudflareNativePlugin {
    pub fn new() -> Self {
        Self {
            ctx: Mutex::new(None),
            login: LoginManager::default(),
            cache: RemoteCache::default(),
        }
    }

    fn context(&self) -> Result<Context, KernelError> {
        self.ctx
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
            .ok_or_else(|| {
                KernelError::plugin("not_mounted", "runtime-cloudflare plugin is not mounted")
            })
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub async fn session_identity(&self, session_id: &str) -> Result<SandboxIdentity, KernelError> {
        let ctx = self.context()?;
        let host = ContextHost::new(ctx);
        let config = api::load_config(&host).await.map_err(kernel_error)?;
        stream_exec::session_identity_via_host(&host, &config, session_id)
            .await
            .map_err(|err| KernelError::plugin(err.code, err.message))
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub async fn open_exec_stream(
        &self,
        req: StreamExecOpenReq,
    ) -> Result<SandboxExecStream, KernelError> {
        let ctx = self.context()?;
        let host = ContextHost::new(ctx);
        let config = api::load_config(&host).await.map_err(kernel_error)?;
        let ws_url = stream_exec::ws_exec_url(&config.worker_url, &req.session_id)
            .map_err(|err| KernelError::plugin(err.code, err.message))?;
        stream_exec::open_stream_direct(&ws_url, config.api_token.as_deref(), req)
            .await
            .map_err(|err| KernelError::plugin(err.code, err.message))
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub async fn export_workspace_file(
        &self,
        req: &ExportFileReq,
    ) -> Result<ExportFileRes, KernelError> {
        let ctx = self.context()?;
        let host = ContextHost::new(ctx);
        let config = api::load_config(&host).await.map_err(kernel_error)?;
        stream_exec::export_file_via_host(&host, &config, req)
            .await
            .map_err(|err| KernelError::plugin(err.code, err.message))
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub async fn import_workspace_file(
        &self,
        req: &ImportFileReq,
    ) -> Result<ImportFileRes, KernelError> {
        let host = ContextHost::new(self.context()?);
        let config = api::load_config(&host).await.map_err(kernel_error)?;
        import_file::import_file_direct(&config, req)
            .await
            .map_err(|err| KernelError::plugin(err.code, err.message))
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub async fn export_workspace_changes(
        &self,
        req: &ExportChangesReq,
    ) -> Result<ExportChangesRes, KernelError> {
        let ctx = self.context()?;
        let host = ContextHost::new(ctx);
        let config = api::load_config(&host).await.map_err(kernel_error)?;
        export_changes::export_changes_direct(&config, req)
            .await
            .map_err(|err| KernelError::plugin(err.code, err.message))
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub async fn mark_workspace_published(
        &self,
        req: &MarkPublishedReq,
    ) -> Result<MarkPublishedRes, KernelError> {
        let ctx = self.context()?;
        let host = ContextHost::new(ctx);
        let config = api::load_config(&host).await.map_err(kernel_error)?;
        export_changes::mark_published_direct(&config, req)
            .await
            .map_err(|err| KernelError::plugin(err.code, err.message))
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub async fn hydrate_workspace_repo<R>(
        &self,
        req: &HydrateRepoReq,
        archive: R,
    ) -> Result<HydrateRepoRes, KernelError>
    where
        R: tokio::io::AsyncRead + Send + Unpin + 'static,
    {
        let ctx = self.context()?;
        let host = ContextHost::new(ctx);
        let config = api::load_config(&host).await.map_err(kernel_error)?;
        hydrate_repo::hydrate_repo_direct(&config, req, archive)
            .await
            .map_err(|err| KernelError::plugin(err.code, err.message))
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub async fn probe_workspace_repo(
        &self,
        req: &ProbeRepoReq,
    ) -> Result<ProbeRepoRes, KernelError> {
        let ctx = self.context()?;
        let host = ContextHost::new(ctx);
        let config = api::load_config(&host).await.map_err(kernel_error)?;
        hydrate_repo::probe_repo_direct(&config, req)
            .await
            .map_err(|err| KernelError::plugin(err.code, err.message))
    }
}

impl Default for RuntimeCloudflareNativePlugin {
    fn default() -> Self {
        Self::new()
    }
}

pub(crate) struct ContextHost {
    ctx: Context,
}

impl ContextHost {
    pub(crate) fn new(ctx: Context) -> Self {
        Self { ctx }
    }
}

impl Host for ContextHost {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        let ctx = self.ctx.clone();
        Box::pin(async move {
            let payload = Payload::json(&input).map_err(host_error)?;
            let response = ctx
                .call_service(service, method, payload)
                .await
                .map_err(host_error)?;
            response_json(&response)
        })
    }

    fn emit<'a>(&'a self, topic: &'a str, data: Value) -> HostFuture<'a, Result<(), HostError>> {
        let ctx = self.ctx.clone();
        Box::pin(async move {
            let payload = Payload::json(&data).map_err(host_error)?;
            let _ = ctx.emit(topic, payload).await.map_err(host_error)?;
            Ok(())
        })
    }
}

impl PluginInstance for RuntimeCloudflareNativePlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: ID.to_owned(),
            version: VERSION.to_owned(),
            provides: PROVIDES.map(str::to_owned).to_vec(),
            requires: REQUIRES.map(str::to_owned).to_vec(),
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            for service in PROVIDES {
                let _ = ctx.provide_service(service)?;
            }
            let host = ContextHost::new(ctx.clone());
            api::mount(&host).await.map_err(kernel_error)?;
            *self.ctx.lock().unwrap_or_else(|error| error.into_inner()) = Some(ctx);
            Ok(())
        })
    }

    fn unmount<'a>(&'a self) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            self.login.shutdown();
            let ctx = self
                .ctx
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .take();
            if let Some(ctx) = ctx {
                let host = ContextHost::new(ctx);
                let _ = api::unmount(&host).await;
            }
            Ok(())
        })
    }

    fn invoke_service<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async move {
            let ctx = self.context()?;
            let value = request_json(&input)?;
            if service == SERVICE
                && let Some(cached) = self.try_cached(ctx.clone(), method, &value).await?
            {
                return Ok(cached);
            }
            if service == SERVICE
                && let Some(login_out) = self.try_login_action(ctx.clone(), method, &value).await?
            {
                return Ok(login_out);
            }
            let session_to_clear = session_for_invalidation(method, &value);
            let clear_all = method == "sign_out" || method == "sleep_all";
            let host = ContextHost::new(ctx);
            let output = api::dispatch(&host, service, method, value)
                .await
                .map_err(kernel_error)?;
            if clear_all {
                self.cache.clear();
            } else if let Some(sid) = session_to_clear {
                self.cache.invalidate(&sid);
            }
            Payload::json(&output)
        })
    }
}

impl RuntimeCloudflareNativePlugin {
    async fn try_login_action(
        &self,
        ctx: Context,
        method: &str,
        value: &Value,
    ) -> Result<Option<Payload>, KernelError> {
        let (action, payload) = if method == "ui_action" {
            let req: UiActionReq = serde_json::from_value(value.clone())
                .map_err(|e| KernelError::Serialization(e.to_string()))?;
            (req.action_id, req.payload)
        } else {
            (method.to_owned(), value.clone())
        };
        if action == "sign_out" {
            self.login.shutdown_and_wait().await;
            return Ok(None);
        }
        let res = match action.as_str() {
            "sign_in" | "confirm_deploy" => self.login.start(ctx).await,
            "submit_auth_callback" => self.login.submit_callback(ctx, payload).await,
            "cancel_auth" => self.login.cancel(ctx).await,
            _ => return Ok(None),
        };
        let out = res.map_err(kernel_error)?;
        Ok(Some(Payload::json(&out)?))
    }

    async fn try_cached(
        &self,
        ctx: Context,
        method: &str,
        value: &Value,
    ) -> Result<Option<Payload>, KernelError> {
        match method {
            "compute_status" => {
                let req: ComputeSessionReq = serde_json::from_value(value.clone())
                    .map_err(|e| KernelError::Serialization(e.to_string()))?;
                let res = self
                    .cache
                    .compute_status(ctx, &req.session_id)
                    .await
                    .map_err(|msg| KernelError::plugin("cloudflare_cache", msg))?;
                Ok(Some(Payload::json(&res)?))
            }
            "remote_git_status" => {
                let req: ComputeSessionReq = serde_json::from_value(value.clone())
                    .map_err(|e| KernelError::Serialization(e.to_string()))?;
                let res = self
                    .cache
                    .remote_git_status(ctx, &req.session_id)
                    .await
                    .map_err(|msg| KernelError::plugin("cloudflare_cache", msg))?;
                Ok(Some(Payload::json(&res)?))
            }
            "remote_git_diff" => {
                let req: RemoteGitDiffReq = serde_json::from_value(value.clone())
                    .map_err(|e| KernelError::Serialization(e.to_string()))?;
                let res = self
                    .cache
                    .remote_git_diff(ctx, &req.session_id, req.path.as_deref())
                    .await
                    .map_err(|msg| KernelError::plugin("cloudflare_cache", msg))?;
                Ok(Some(Payload::json(&res)?))
            }
            _ => Ok(None),
        }
    }
}

fn session_for_invalidation(method: &str, value: &Value) -> Option<String> {
    if !matches!(
        method,
        "run_turn" | "resume" | "sleep_compute" | "pull_changes"
    ) {
        return None;
    }
    value
        .get("session_id")
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn request_json(payload: &Payload) -> Result<Value, KernelError> {
    if payload.body.is_empty() {
        return Ok(Value::Null);
    }
    payload.parse_json()
}

fn response_json(payload: &Payload) -> Result<Value, HostError> {
    if payload.body.is_empty() {
        return Ok(Value::Null);
    }
    payload.parse_json().map_err(host_error)
}

fn host_error(error: KernelError) -> HostError {
    match error {
        KernelError::Plugin { code, message } => HostError::new(code, message),
        other => HostError::new("kernel", other.to_string()),
    }
}

fn kernel_error(error: HostError) -> KernelError {
    KernelError::plugin(error.code, error.message)
}
