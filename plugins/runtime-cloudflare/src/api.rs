use std::collections::BTreeMap;

use nacho_contracts::accounts::{AccountProvider, AccountStatus, RegisterAccountReq};
use nacho_contracts::agent::{ResumeReq, RunTurnReq, TurnRes};
use nacho_contracts::compute::{
    ComputeSessionReq, RemoteGitDiffReq, SessionComputeReq, SessionComputeRes,
};
use nacho_contracts::http::{HttpRequest, HttpResponse, HttpStreamReq};
use nacho_contracts::runtime::{
    METHOD_UNPIN_COMPUTE, RegisterRuntimeReq, RuntimeAuthPrompt, RuntimeDeployPlan,
    RuntimeDeploymentInventory, RuntimeReadiness, RuntimeTarget, SetDefaultRuntimeReq,
    UnregisterRuntimeReq,
};
use nacho_contracts::services;
use nacho_contracts::session::{AppendEventReq, GetEventsReq, GetEventsRes};
use nacho_contracts::storage::KvDeleteReq;
use nacho_contracts::topics;
use nacho_contracts::ui::{UiActionReq, UiActionRes};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::auth;
use crate::cancel;
use crate::compute_proxy;
use crate::host::{Host, HostError, call_json, call_void, decode, encode};
use crate::inventory;
use crate::manifest::{
    COMPUTE_SERVICE, CONFIG_KEY, DEPLOYMENT_KEY, ID, INVENTORY_KEY, LOCAL, NAMESPACE, RUNTIME_ID,
    SERVICE,
};
use crate::provision;
use crate::store;
use crate::sync;

#[derive(Debug, Clone, Serialize, serde::Deserialize)]
pub(crate) struct CloudflareConfig {
    pub account: String,
    pub worker_url: String,
    #[serde(default)]
    pub api_token: Option<String>,
}

#[derive(Debug, Clone, Serialize, serde::Deserialize)]
pub(crate) struct ObservedDeployment {
    pub worker_url: String,
    pub container_supported: bool,
}

async fn load_observed_container_supported<H: Host>(host: &H, worker_url: &str) -> bool {
    store::get::<ObservedDeployment, _>(host, NAMESPACE, DEPLOYMENT_KEY)
        .await
        .ok()
        .flatten()
        .is_some_and(|obs| obs.worker_url == worker_url && obs.container_supported)
}

pub(crate) async fn mount<H: Host>(host: &H) -> Result<(), HostError> {
    match store::get::<CloudflareConfig, _>(host, NAMESPACE, CONFIG_KEY).await? {
        Some(config) => mount_connected(host, config).await,
        None => {
            register_target(host, RuntimeReadiness::NeedsAuth, None).await?;
            register_account(host, AccountStatus::SignedOut, None, None).await;
            Ok(())
        }
    }
}

pub(crate) async fn unmount<H: Host>(host: &H) -> Result<(), HostError> {
    compute_proxy::unregister_providers(host).await;
    let request = UnregisterRuntimeReq {
        id: RUNTIME_ID.to_owned(),
    };
    let _ = call_void(host, services::RUNTIMES, "unregister", &request).await;
    Ok(())
}

async fn mount_connected<H: Host>(host: &H, config: CloudflareConfig) -> Result<(), HostError> {
    let cached = store::get::<RuntimeDeploymentInventory, _>(host, NAMESPACE, INVENTORY_KEY)
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| inventory::baseline_inventory(&config));
    let container_supported = load_observed_container_supported(host, &config.worker_url).await;
    compute_proxy::register_providers(host, &config, container_supported).await?;
    register_target_full(
        host,
        RuntimeReadiness::Ready,
        Some(format!("Connected ({})", config.account)),
        None,
        Some(cached),
    )
    .await?;
    register_account(
        host,
        AccountStatus::SignedIn,
        Some(config.account),
        Some("Cloudflare Workers".to_owned()),
    )
    .await;
    Ok(())
}

pub(crate) async fn dispatch<H: Host>(
    host: &H,
    service: &str,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    if service == COMPUTE_SERVICE {
        return compute_proxy::dispatch(host, service, method, input).await;
    }
    if service != SERVICE {
        return Err(unknown(service, method));
    }
    if method == "ui_action" {
        return ui_action(host, decode(input)?).await;
    }
    if let Some(res) = dispatch_lifecycle(host, method, &input).await? {
        return encode(&res);
    }
    dispatch_runtime(host, method, input).await
}

async fn dispatch_lifecycle<H: Host>(
    host: &H,
    method: &str,
    payload: &Value,
) -> Result<Option<UiActionRes>, HostError> {
    let res = match method {
        "preview_deploy" => preview_deploy(host).await?,
        "confirm_deploy" => confirm_deploy(host).await?,
        "cancel_deploy" => cancel_deploy(host).await?,
        "submit_auth_callback" => submit_auth_callback_with_url(host, payload, None).await?,
        "cancel_auth" => cancel_auth(host).await?,
        "refresh_deployments" => refresh_deployments(host).await?,
        "sleep_all" => sleep_all(host).await?,
        "sign_in" => sign_in(host).await?,
        "sign_out" => sign_out(host).await?,
        "skip" => skip(host).await?,
        "reset_onboarding" => reset_onboarding(host).await?,
        _ => return Ok(None),
    };
    Ok(Some(res))
}

async fn dispatch_runtime<H: Host>(
    host: &H,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    match method {
        "run_turn" => run_turn(host, decode(input)?).await,
        "resume" => resume(host, decode(input)?).await,
        "cancel_turn" => cancel::cancel_turn(host, decode(input)?).await,
        "get_session_compute" => get_session_compute(host, decode(input)?).await,
        "compute_status" => compute_status(host, decode(input)?).await,
        "sleep_compute" => sleep_compute(host, decode(input)?).await,
        "pull_changes" => pull_changes(host, decode(input)?).await,
        "remote_git_status" => remote_git_status(host, decode(input)?).await,
        "remote_git_diff" => remote_git_diff(host, decode(input)?).await,
        METHOD_UNPIN_COMPUTE => unpin_compute(host, decode(input)?).await,
        _ => Err(unknown(SERVICE, method)),
    }
}

async fn post_do_compute<H, Req, Res>(
    host: &H,
    session_id: &str,
    method: &str,
    req: &Req,
) -> Result<Value, HostError>
where
    H: Host,
    Req: Serialize,
    Res: DeserializeOwned + Serialize,
{
    let config = load_config(host).await?;
    let action = format!("service/{}/{method}", services::COMPUTE);
    let url = worker_endpoint(&config, session_id, &action);
    let res: Res = post_json(host, &config, &url, req).await?;
    encode(&res)
}

async fn get_session_compute<H: Host>(
    host: &H,
    req: SessionComputeReq,
) -> Result<Value, HostError> {
    post_do_compute::<_, _, SessionComputeRes>(host, &req.session_id, "get_session_compute", &req)
        .await
}

fn validate_session_segment(session_id: &str) -> Result<(), HostError> {
    if session_id.is_empty()
        || session_id == "."
        || session_id == ".."
        || !session_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~'))
    {
        return Err(HostError::new(
            "invalid_session_id",
            "session_id must be a single ASCII unreserved path segment",
        ));
    }
    Ok(())
}

async fn unpin_compute<H: Host>(host: &H, req: ComputeSessionReq) -> Result<Value, HostError> {
    validate_session_segment(&req.session_id)?;
    let config = load_config(host).await?;
    let url = compute_proxy::compute_endpoint(&config, &req.session_id, "unpin_session");
    let payload = encode(&req)?;
    compute_proxy::post_compute_json(host, &config, &url, &payload).await
}

async fn compute_status<H: Host>(host: &H, req: ComputeSessionReq) -> Result<Value, HostError> {
    let config = load_config(host).await?;
    encode(&sync::compute_status(host, &config, &req.session_id).await)
}

async fn sleep_compute<H: Host>(host: &H, req: ComputeSessionReq) -> Result<Value, HostError> {
    let config = load_config(host).await?;
    let status = sync::sleep_compute(host, &config, &req.session_id).await?;
    emit_updated(host).await?;
    encode(&status)
}

async fn pull_changes<H: Host>(host: &H, req: ComputeSessionReq) -> Result<Value, HostError> {
    let config = load_config(host).await?;
    let res = sync::pull_changes_from_session(host, &config, &req.session_id).await?;
    emit_updated(host).await?;
    encode(&res)
}

async fn remote_git_status<H: Host>(host: &H, req: ComputeSessionReq) -> Result<Value, HostError> {
    let config = load_config(host).await?;
    encode(&sync::remote_git_status(host, &config, &req.session_id).await)
}

async fn remote_git_diff<H: Host>(host: &H, req: RemoteGitDiffReq) -> Result<Value, HostError> {
    let config = load_config(host).await?;
    encode(
        &sync::remote_git_diff(host, &config, &req.session_id, req.path.as_deref()).await,
    )
}

async fn ui_action<H: Host>(host: &H, request: UiActionReq) -> Result<Value, HostError> {
    let response = match dispatch_lifecycle(host, &request.action_id, &request.payload).await? {
        Some(res) => res,
        None => failed(format!("unsupported action {}", request.action_id)),
    };
    encode(&response)
}

async fn preview_deploy<H: Host>(host: &H) -> Result<UiActionRes, HostError> {
    register_target_full(
        host,
        RuntimeReadiness::NeedsAuth,
        Some("Review resources and estimated costs before deploying".to_owned()),
        Some(inventory::deploy_plan()),
        None,
    )
    .await?;
    emit_updated(host).await?;
    Ok(done(json!({ "reviewing_deploy": true })))
}

async fn cancel_deploy<H: Host>(host: &H) -> Result<UiActionRes, HostError> {
    register_target(host, RuntimeReadiness::NeedsAuth, None).await?;
    emit_updated(host).await?;
    Ok(done(json!({ "cancelled": true })))
}

async fn confirm_deploy<H: Host>(host: &H) -> Result<UiActionRes, HostError> {
    sign_in(host).await
}

async fn refresh_deployments<H: Host>(host: &H) -> Result<UiActionRes, HostError> {
    let Ok(config) = load_config(host).await else {
        return Ok(failed(
            "Connect Cloudflare first to inspect deployments.".to_owned(),
        ));
    };
    let container_supported = compute_proxy::probe_container_supported(host, &config).await;
    let inv = inventory::fetch_inventory(host, &config).await;
    let Ok(current) = load_config(host).await else {
        return Ok(done(json!({ "refreshed": false })));
    };
    if current.worker_url != config.worker_url {
        return Ok(done(json!({ "refreshed": false })));
    }
    let observed = ObservedDeployment {
        worker_url: current.worker_url.clone(),
        container_supported,
    };
    let _ = store::put(host, NAMESPACE, DEPLOYMENT_KEY, &observed).await;
    let _ = store::put(host, NAMESPACE, INVENTORY_KEY, &inv).await;
    compute_proxy::register_providers(host, &current, container_supported).await?;
    register_target_full(
        host,
        RuntimeReadiness::Ready,
        Some(format!("Connected ({})", current.account)),
        None,
        Some(inv.clone()),
    )
    .await?;
    emit_updated(host).await?;
    Ok(UiActionRes {
        ok: true,
        message: Some(format!(
            "Refreshed Nacho deployments ({} active, {} standby)",
            inv.active_instances, inv.standby_instances
        )),
        data: json!({ "inventory": inv }),
    })
}

async fn sleep_all<H: Host>(host: &H) -> Result<UiActionRes, HostError> {
    let Ok(config) = load_config(host).await else {
        return Ok(failed("Connect Cloudflare first.".to_owned()));
    };
    let current = inventory::fetch_inventory(host, &config).await;
    let active_names = inventory::active_sandbox_names(&current);
    let mut slept = 0_usize;
    for name in &active_names {
        if sync::sleep_compute(host, &config, name).await.is_ok() {
            slept += 1;
        }
    }
    let updated = inventory::fetch_inventory(host, &config).await;
    let _ = store::put(host, NAMESPACE, INVENTORY_KEY, &updated).await;
    register_target_full(
        host,
        RuntimeReadiness::Ready,
        Some(format!("Connected ({})", config.account)),
        None,
        Some(updated.clone()),
    )
    .await?;
    emit_updated(host).await?;
    Ok(UiActionRes {
        ok: true,
        message: Some(format!("Put {slept} active sandbox(es) to sleep")),
        data: json!({ "slept": slept, "inventory": updated }),
    })
}

pub(crate) async fn mark_signing_in<H: Host>(host: &H) -> Result<(), HostError> {
    register_target(
        host,
        RuntimeReadiness::SettingUp,
        Some("Signing in to Cloudflare...".to_owned()),
    )
    .await?;
    register_account(
        host,
        AccountStatus::SigningIn,
        None,
        Some("Opening Cloudflare login...".to_owned()),
    )
    .await;
    Ok(())
}

pub(crate) async fn register_auth_prompt<H: Host>(
    host: &H,
    auth_url: String,
    error: Option<String>,
) -> Result<(), HostError> {
    register_target_state(
        host,
        TargetState {
            readiness: RuntimeReadiness::SettingUp,
            status_detail: Some("Complete sign-in in your browser".to_owned()),
            deploy_plan: None,
            auth_prompt: Some(auth::auth_prompt(auth_url, error)),
            inventory: None,
        },
    )
    .await?;
    emit_updated(host).await
}

pub(crate) async fn submit_auth_callback_with_url<H: Host>(
    host: &H,
    payload: &Value,
    active_url: Option<String>,
) -> Result<UiActionRes, HostError> {
    let Some(raw) = auth::extract_callback_input(payload) else {
        let msg = "Paste the localhost redirect URL from your browser.".to_owned();
        if let Some(url) = active_url {
            register_auth_prompt(host, url, Some(msg.clone())).await?;
        }
        return Ok(failed(msg));
    };
    if let Err(err) = auth::forward_callback(host, &raw).await {
        if let Some(url) = active_url {
            register_auth_prompt(host, url, Some(err.message.clone())).await?;
        }
        return Ok(failed(err.message));
    }
    register_target(
        host,
        RuntimeReadiness::SettingUp,
        Some("Completing Cloudflare sign-in...".to_owned()),
    )
    .await?;
    emit_updated(host).await?;
    Ok(UiActionRes {
        ok: true,
        message: Some("Completing Cloudflare sign-in and deployment...".to_owned()),
        data: json!({ "callback_forwarded": true }),
    })
}

pub(crate) async fn cancel_auth<H: Host>(host: &H) -> Result<UiActionRes, HostError> {
    register_target(host, RuntimeReadiness::NeedsAuth, None).await?;
    register_account(host, AccountStatus::SignedOut, None, None).await;
    emit_updated(host).await?;
    Ok(done(json!({ "cancelled": true })))
}

pub(crate) async fn provision_and_finish<H: Host>(
    host: &H,
    account: String,
) -> Result<UiActionRes, HostError> {
    register_target(
        host,
        RuntimeReadiness::SettingUp,
        Some("Deploying Cloudflare Worker...".to_owned()),
    )
    .await?;
    let provisioned = match provision::provision(host, account).await {
        Ok(provisioned) => provisioned,
        Err(error) => return fail(host, error.message).await,
    };
    finish_sign_in(
        host,
        CloudflareConfig {
            account: provisioned.account,
            worker_url: provisioned.worker_url,
            api_token: Some(provisioned.api_token),
        },
    )
    .await
}

pub(crate) async fn complete_after_login<H: Host>(host: &H) -> Result<UiActionRes, HostError> {
    let account = match provision::whoami(host).await {
        Ok(Some(account)) => account,
        Ok(None) => return fail(host, "Cloudflare sign-in was not completed.".to_owned()).await,
        Err(error) => return fail(host, error.message).await,
    };
    provision_and_finish(host, account).await
}

async fn sign_in<H: Host>(host: &H) -> Result<UiActionRes, HostError> {
    mark_signing_in(host).await?;
    let account = match provision::login(host).await {
        Ok(account) => account,
        Err(error) => return fail(host, error.message).await,
    };
    provision_and_finish(host, account).await
}

async fn finish_sign_in<H: Host>(
    host: &H,
    config: CloudflareConfig,
) -> Result<UiActionRes, HostError> {
    store::put(host, NAMESPACE, CONFIG_KEY, &config).await?;
    let container_supported = compute_proxy::probe_container_supported(host, &config).await;
    let observed = ObservedDeployment {
        worker_url: config.worker_url.clone(),
        container_supported,
    };
    let _ = store::put(host, NAMESPACE, DEPLOYMENT_KEY, &observed).await;
    let inv = inventory::baseline_inventory(&config);
    let _ = store::put(host, NAMESPACE, INVENTORY_KEY, &inv).await;
    compute_proxy::register_providers(host, &config, container_supported).await?;
    register_target_full(
        host,
        RuntimeReadiness::Ready,
        Some(format!("Connected ({})", config.account)),
        None,
        Some(inv),
    )
    .await?;
    register_account(
        host,
        AccountStatus::SignedIn,
        Some(config.account.clone()),
        Some("Cloudflare Workers".to_owned()),
    )
    .await;
    emit_updated(host).await?;
    Ok(UiActionRes {
        ok: true,
        message: Some("Connected to Cloudflare".to_owned()),
        data: json!({ "account": config.account, "worker_url": config.worker_url }),
    })
}

async fn sign_out<H: Host>(host: &H) -> Result<UiActionRes, HostError> {
    for key in [CONFIG_KEY, DEPLOYMENT_KEY, INVENTORY_KEY] {
        let del = KvDeleteReq {
            namespace: NAMESPACE.to_owned(),
            key: key.to_owned(),
        };
        let _ = call_void(host, services::STORAGE, "kv_delete", &del).await;
    }
    compute_proxy::unregister_providers(host).await;
    register_target(host, RuntimeReadiness::NeedsAuth, None).await?;
    register_account(host, AccountStatus::SignedOut, None, None).await;
    set_default(host, LOCAL).await?;
    emit_updated(host).await?;
    Ok(done(json!({ "signed_out": true })))
}

async fn register_account<H: Host>(
    host: &H,
    status: AccountStatus,
    identity: Option<String>,
    detail: Option<String>,
) {
    let req = RegisterAccountReq {
        provider: AccountProvider {
            id: RUNTIME_ID.to_owned(),
            plugin_id: ID.to_owned(),
            service: SERVICE.to_owned(),
            label: "Cloudflare".to_owned(),
            icon: "cloud".to_owned(),
            status,
            identity,
            detail,
            sign_in_action: Some("sign_in".to_owned()),
            sign_out_action: Some("sign_out".to_owned()),
        },
    };
    let _ = call_void(host, services::ACCOUNTS, "register", &req).await;
}

pub(crate) async fn fail<H: Host>(host: &H, message: String) -> Result<UiActionRes, HostError> {
    register_target(host, RuntimeReadiness::Error, Some(message.clone())).await?;
    register_account(host, AccountStatus::Error, None, Some(message.clone())).await;
    emit_updated(host).await?;
    Ok(failed(message))
}

async fn skip<H: Host>(host: &H) -> Result<UiActionRes, HostError> {
    set_default(host, LOCAL).await?;
    emit_updated(host).await?;
    Ok(done(Value::Null))
}

async fn reset_onboarding<H: Host>(host: &H) -> Result<UiActionRes, HostError> {
    register_target(host, RuntimeReadiness::NeedsAuth, None).await?;
    emit_updated(host).await?;
    Ok(done(Value::Null))
}

const MAX_DO_RESET_RETRIES: usize = 2;

async fn ensure_compatible_compute_pin<H: Host>(
    host: &H,
    session_id: &str,
) -> Result<(), HostError> {
    let req = SessionComputeReq {
        session_id: session_id.to_owned(),
    };
    let res: SessionComputeRes =
        call_json(host, services::COMPUTE, "get_session_compute", &req)
            .await
            .map_err(|error| {
                HostError::new(
                    "incompatible_compute_pin",
                    format!(
                        "failed to verify session compute pin before Cloudflare turn: {}",
                        error.message
                    ),
                )
            })?;
    if let Some(pin) = res.pin {
        return Err(HostError::new(
            "incompatible_compute_pin",
            format!(
                "session {session_id} holds a live native compute pin ({}); clear or unpin compute before running turns on Cloudflare",
                pin.provider_id
            ),
        ));
    }
    Ok(())
}

async fn run_turn<H: Host>(host: &H, request: RunTurnReq) -> Result<Value, HostError> {
    let config = load_config(host).await?;
    ensure_compatible_compute_pin(host, &request.session_id).await?;
    begin_turn_local(host, &request).await?;
    sync::sync_project_workspace(host, &config, &request.session_id).await;
    let result = execute_turn_with_recovery(host, &config, &request).await;
    finish_turn_local(host, &request.session_id).await;
    sync_remote_events(host, &config, &request.session_id).await;
    match result {
        Ok(response) => {
            emit_updated(host).await?;
            encode(&response)
        }
        Err(error) => {
            record_turn_error(host, &request.session_id, &error).await?;
            Err(error)
        }
    }
}

async fn begin_turn_local<H: Host>(host: &H, request: &RunTurnReq) -> Result<(), HostError> {
    let payload = if request.images.is_empty() {
        json!({ "role": "user", "content": request.prompt })
    } else {
        json!({ "role": "user", "content": request.prompt, "images": request.images })
    };
    let user_event = AppendEventReq {
        session_id: request.session_id.clone(),
        kind: "user_message".to_owned(),
        payload,
    };
    let _ = call_void(host, services::SESSION, "append_event", &user_event).await;
    set_loop_running(host, &request.session_id, true).await;
    emit_updated(host).await
}

async fn finish_turn_local<H: Host>(host: &H, session_id: &str) {
    clear_loop_stream(host, session_id).await;
    clear_exec_stream(host, session_id).await;
    set_loop_running(host, session_id, false).await;
}

async fn record_turn_error<H: Host>(
    host: &H,
    session_id: &str,
    error: &HostError,
) -> Result<(), HostError> {
    let err_event = AppendEventReq {
        session_id: session_id.to_owned(),
        kind: "error".to_owned(),
        payload: json!({ "role": "system", "content": error.message }),
    };
    let _ = call_void(host, services::SESSION, "append_event", &err_event).await;
    emit_updated(host).await
}

async fn execute_turn_with_recovery<H: Host>(
    host: &H,
    config: &CloudflareConfig,
    request: &RunTurnReq,
) -> Result<TurnRes, HostError> {
    let mut result = post_stream(host, config, &request.session_id, "turn", request).await;
    let resume_req = ResumeReq {
        session_id: request.session_id.clone(),
        step_budget: request.step_budget,
        expected_runtime_id: None,
    };
    let mut attempt = 0;
    while let Err(ref error) = result {
        if attempt >= MAX_DO_RESET_RETRIES || !is_transient_do_reset(error) {
            break;
        }
        attempt += 1;
        sync_remote_events(host, config, &request.session_id).await;
        result = post_stream(host, config, &request.session_id, "resume", &resume_req).await;
    }
    result
}

pub(crate) fn is_transient_do_reset(error: &HostError) -> bool {
    let lower = error.message.to_ascii_lowercase();
    lower.contains("durable object reset")
        || lower.contains("code was updated")
        || lower.contains("durable object is overloaded")
        || lower.contains("unexpected eof")
        || lower.contains("connection reset")
        || lower.contains("stream closed before completion")
}

async fn clear_loop_stream<H: Host>(host: &H, session_id: &str) {
    let req = KvDeleteReq {
        namespace: "loop_stream".to_owned(),
        key: session_id.to_owned(),
    };
    let _ = call_void(host, services::STORAGE, "kv_delete", &req).await;
}

async fn clear_exec_stream<H: Host>(host: &H, session_id: &str) {
    let req = KvDeleteReq {
        namespace: "exec_stream".to_owned(),
        key: session_id.to_owned(),
    };
    let _ = call_void(host, services::STORAGE, "kv_delete", &req).await;
}

async fn post_stream<H, Req>(
    host: &H,
    config: &CloudflareConfig,
    session_id: &str,
    action: &str,
    request: &Req,
) -> Result<TurnRes, HostError>
where
    H: Host,
    Req: Serialize,
{
    let stream_url = worker_endpoint(config, session_id, &format!("{action}/stream"));
    let fallback_url = worker_endpoint(config, session_id, action);
    let body = serde_json::to_string(request)
        .map_err(|error| HostError::new("serialize", error.to_string()))?;
    let mut headers = auth_headers(config);
    headers.insert("content-type".to_owned(), "application/json".to_owned());
    let stream_req = HttpStreamReq {
        method: "POST".to_owned(),
        url: stream_url.clone(),
        headers,
        body: Some(body),
        session_id: session_id.to_owned(),
        protocol: "nacho-turn".to_owned(),
        delta_extractor: None,
    };
    match call_json::<_, _, HttpResponse>(host, services::HTTP, "request_stream", &stream_req).await
    {
        Ok(resp) if resp.status < 400 => parse_stream_turn(&resp.body),
        Ok(resp) if resp.status == 404 => post_json(host, config, &fallback_url, request).await,
        Ok(resp) => Err(http_status_error(&stream_url, resp.status, &resp.body)),
        Err(err) if err.code == "unknown_method" || err.code == "unknown" => {
            post_json(host, config, &fallback_url, request).await
        }
        Err(err) => Err(err),
    }
}

pub(crate) fn http_status_error(url: &str, status: u16, body: &str) -> HostError {
    if let Ok(parsed) = serde_json::from_str::<Value>(body)
        && let Some(code) = parsed.get("code").and_then(Value::as_str)
    {
        let message = parsed
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("Cloudflare request failed");
        return HostError::new(code, message);
    }
    let snippet: String = body.trim().chars().take(240).collect();
    let msg = if snippet.is_empty() {
        format!("POST {url} returned status {status}")
    } else {
        format!("POST {url} returned status {status}: {snippet}")
    };
    HostError::new("cloudflare_http", msg)
}

fn parse_stream_turn(body: &str) -> Result<TurnRes, HostError> {
    for line in body.lines() {
        let Some(data) = line.trim().strip_prefix("data:") else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<Value>(data.trim()) else {
            continue;
        };
        match value.get("type").and_then(Value::as_str) {
            Some("done") => {
                let turn = value.get("turn").cloned().unwrap_or(Value::Null);
                return serde_json::from_value(turn)
                    .map_err(|error| HostError::new("cloudflare_decode", error.to_string()));
            }
            Some("error") => {
                let msg = value
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("Cloudflare turn failed");
                return Err(HostError::new("cloudflare_turn", msg));
            }
            _ => {}
        }
    }
    serde_json::from_str(body)
        .map_err(|error| HostError::new("cloudflare_decode", error.to_string()))
}

async fn set_loop_running<H: Host>(host: &H, session_id: &str, running: bool) {
    let status = json!({
        "running": running,
        "step": 0,
        "detail": if running { Some("Cloudflare") } else { None }
    });
    let _ = store::put(host, "loop_status", session_id, &status).await;
}

async fn resume<H: Host>(host: &H, request: ResumeReq) -> Result<Value, HostError> {
    let config = load_config(host).await?;
    ensure_compatible_compute_pin(host, &request.session_id).await?;
    let url = worker_endpoint(&config, &request.session_id, "resume");
    let response: TurnRes = post_json(host, &config, &url, &request).await?;
    sync_remote_events(host, &config, &request.session_id).await;
    emit_updated(host).await?;
    encode(&response)
}

async fn sync_remote_events<H: Host>(host: &H, config: &CloudflareConfig, session_id: &str) {
    let url = worker_endpoint(config, session_id, "events");
    let local_req = GetEventsReq {
        session_id: session_id.to_owned(),
        after_seq: 0,
        limit: None,
    };
    let existing = call_json::<_, _, GetEventsRes>(host, services::SESSION, "get_events", &local_req)
        .await
        .map_or(0, |res| res.events.len());
    let http_req = HttpRequest {
        method: "GET".to_owned(),
        url,
        headers: auth_headers(config),
        body: None,
    };
    let Ok(resp) = call_json::<_, _, HttpResponse>(host, services::HTTP, "request", &http_req).await
    else {
        return;
    };
    if resp.status >= 400 {
        return;
    }
    let Ok(remote) = serde_json::from_str::<GetEventsRes>(&resp.body) else {
        return;
    };
    for event in remote.events.into_iter().skip(existing) {
        let append = AppendEventReq {
            session_id: session_id.to_owned(),
            kind: event.kind,
            payload: event.payload,
        };
        let _ = call_void(host, services::SESSION, "append_event", &append).await;
    }
}

pub(crate) async fn load_config<H: Host>(host: &H) -> Result<CloudflareConfig, HostError> {
    let config = store::get::<CloudflareConfig, _>(host, NAMESPACE, CONFIG_KEY).await?;
    config.ok_or_else(unconfigured)
}

pub(crate) fn worker_endpoint(config: &CloudflareConfig, session_id: &str, action: &str) -> String {
    format!(
        "{}/sessions/{session_id}/{action}",
        config.worker_url.trim_end_matches('/')
    )
}

pub(crate) fn auth_headers(config: &CloudflareConfig) -> BTreeMap<String, String> {
    let mut headers = BTreeMap::new();
    if let Some(token) = config
        .api_token
        .as_deref()
        .filter(|value| !value.trim().is_empty())
    {
        headers.insert("authorization".to_owned(), format!("Bearer {token}"));
    }
    headers
}

pub(crate) async fn post_json<H, Req, Res>(
    host: &H,
    config: &CloudflareConfig,
    url: &str,
    request: &Req,
) -> Result<Res, HostError>
where
    H: Host,
    Req: Serialize,
    Res: DeserializeOwned,
{
    let body = serde_json::to_string(request)
        .map_err(|error| HostError::new("serialize", error.to_string()))?;
    let mut headers = auth_headers(config);
    headers.insert("content-type".to_owned(), "application/json".to_owned());
    let http_request = HttpRequest {
        method: "POST".to_owned(),
        url: url.to_owned(),
        headers,
        body: Some(body),
    };
    let response: HttpResponse = call_json(host, services::HTTP, "request", &http_request).await?;
    if response.status >= 400 {
        return Err(http_status_error(url, response.status, &response.body));
    }
    serde_json::from_str(&response.body)
        .map_err(|error| HostError::new("cloudflare_decode", error.to_string()))
}

struct TargetState {
    readiness: RuntimeReadiness,
    status_detail: Option<String>,
    deploy_plan: Option<RuntimeDeployPlan>,
    auth_prompt: Option<RuntimeAuthPrompt>,
    inventory: Option<RuntimeDeploymentInventory>,
}

async fn register_target<H: Host>(
    host: &H,
    readiness: RuntimeReadiness,
    status_detail: Option<String>,
) -> Result<(), HostError> {
    register_target_state(
        host,
        TargetState {
            readiness,
            status_detail,
            deploy_plan: None,
            auth_prompt: None,
            inventory: None,
        },
    )
    .await
}

async fn register_target_full<H: Host>(
    host: &H,
    readiness: RuntimeReadiness,
    status_detail: Option<String>,
    deploy_plan: Option<RuntimeDeployPlan>,
    inventory: Option<RuntimeDeploymentInventory>,
) -> Result<(), HostError> {
    register_target_state(
        host,
        TargetState {
            readiness,
            status_detail,
            deploy_plan,
            auth_prompt: None,
            inventory,
        },
    )
    .await
}

async fn register_target_state<H: Host>(host: &H, state: TargetState) -> Result<(), HostError> {
    let target = target(state);
    let request = RegisterRuntimeReq { target };
    call_void(host, services::RUNTIMES, "register", &request).await
}

async fn set_default<H: Host>(host: &H, runtime_id: &str) -> Result<(), HostError> {
    let request = SetDefaultRuntimeReq {
        runtime_id: runtime_id.to_owned(),
    };
    call_void(host, services::RUNTIMES, "set_default", &request).await
}

async fn emit_updated<H: Host>(host: &H) -> Result<(), HostError> {
    let data = json!({ "kind": "runtime", "id": RUNTIME_ID });
    host.emit(topics::UI_UPDATED, data).await
}

fn target(state: TargetState) -> RuntimeTarget {
    RuntimeTarget {
        id: RUNTIME_ID.to_owned(),
        plugin_id: ID.to_owned(),
        service: SERVICE.to_owned(),
        label: "Cloudflare".to_owned(),
        icon: "cloud".to_owned(),
        description: "Remote durable threads on Cloudflare Workers with isolated code execution"
            .to_owned(),
        priority: 100,
        readiness: state.readiness,
        status_detail: state.status_detail,
        connect_action: Some("preview_deploy".to_owned()),
        connect_label: Some("Review & deploy".to_owned()),
        disconnect_action: Some("sign_out".to_owned()),
        deploy_plan: state.deploy_plan,
        auth_prompt: state.auth_prompt,
        inventory: state.inventory,
    }
}

fn done(data: Value) -> UiActionRes {
    UiActionRes {
        ok: true,
        message: None,
        data,
    }
}

fn failed(message: String) -> UiActionRes {
    UiActionRes {
        ok: false,
        message: Some(message),
        data: Value::Null,
    }
}

fn unconfigured() -> HostError {
    HostError::new(
        "cloudflare_unconfigured",
        "Sign in with Cloudflare or switch this thread to This machine",
    )
}

fn unknown(service: &str, method: &str) -> HostError {
    HostError::new(
        "unknown_method",
        format!("unsupported call {service}.{method}"),
    )
}