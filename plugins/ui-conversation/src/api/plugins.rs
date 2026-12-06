use nacho_contracts::protocol::{PluginLoadFileReq, PluginToggleReq, PluginUnloadReq};
use nacho_contracts::services;
use nacho_contracts::ui::{UiActionReq, UiActionRes};
use serde_json::{Value, json};

use crate::host::{Host, HostError, call_json};
use crate::state;

use super::{done, failed, failure, field, update};

pub(super) async fn plugin_action<H: Host>(
    host: &H,
    request: &UiActionReq,
) -> Result<UiActionRes, HostError> {
    match request.action_id.as_str() {
        "set_plugin_search" => set_plugin_search(host, &request.payload).await,
        "set_plugin_filter" => set_plugin_filter(host, &request.payload).await,
        "set_plugin_tab" => set_plugin_tab(host, &request.payload).await,
        "set_plugin_category" => set_plugin_category(host, &request.payload).await,
        "toggle_plugin" => toggle_plugin(host, &request.payload).await,
        "load_plugin_file" => load_plugin_file(host, &request.payload).await,
        "unload_plugin" => unload_plugin(host, &request.payload).await,
        _ => plugin_repo_action(host, request).await,
    }
}

pub(super) async fn plugin_repo_action<H: Host>(
    host: &H,
    request: &UiActionReq,
) -> Result<UiActionRes, HostError> {
    match request.action_id.as_str() {
        "refresh_plugin_repos" => refresh_plugin_repos(host, &request.payload).await,
        "add_plugin_repo" => add_plugin_repo(host, &request.payload).await,
        "remove_plugin_repo" => remove_plugin_repo(host, &request.payload).await,
        "toggle_plugin_repo" => toggle_plugin_repo(host, &request.payload).await,
        "set_plugin_auto_update" => set_plugin_auto_update(host, &request.payload).await,
        "install_repo_plugin" => install_repo_plugin(host, &request.payload).await,
        "install_repo_bundle" => install_repo_bundle(host, &request.payload).await,
        "remove_repo_bundle" => remove_repo_bundle(host, &request.payload).await,
        "update_all_plugins" => update_all_plugins(host).await,
        "revert_plugin" => revert_plugin(host, &request.payload).await,
        _ => plugin_repo_auth_action(host, request).await,
    }
}

pub(super) async fn plugin_repo_auth_action<H: Host>(
    host: &H,
    request: &UiActionReq,
) -> Result<UiActionRes, HostError> {
    match request.action_id.as_str() {
        "start_plugin_repo_auth" => start_plugin_repo_auth(host, &request.payload).await,
        "poll_plugin_repo_auth" => poll_plugin_repo_auth(host, &request.payload).await,
        "cancel_plugin_repo_auth" => cancel_plugin_repo_auth(host, &request.payload).await,
        "sign_out_plugin_repo" => sign_out_plugin_repo(host, &request.payload).await,
        _ => open_repo_auth_url(host, &request.payload).await,
    }
}


async fn set_plugin_search<H: Host>(host: &H, payload: &Value) -> Result<UiActionRes, HostError> {
    let mut view = state::load_plugins_view(host).await;
    view.query = state::payload_text(payload, "query").unwrap_or_default();
    state::save_plugins_view(host, &view).await?;
    state::emit_updated(host).await?;
    Ok(done(json!({ "query": view.query })))
}

async fn set_plugin_filter<H: Host>(host: &H, payload: &Value) -> Result<UiActionRes, HostError> {
    let Some(filter) = state::payload_string(payload, "filter") else {
        return Ok(failed("missing filter".to_owned()));
    };
    let normalized = match filter.as_str() {
        "active" => "active",
        "inactive" => "inactive",
        _ => "all",
    };
    let mut view = state::load_plugins_view(host).await;
    view.filter = normalized.to_owned();
    state::save_plugins_view(host, &view).await?;
    state::emit_updated(host).await?;
    Ok(done(json!({ "filter": normalized })))
}

async fn set_plugin_tab<H: Host>(host: &H, payload: &Value) -> Result<UiActionRes, HostError> {
    let tab = match state::payload_string(payload, "tab").as_deref() {
        Some("browse") => "browse",
        Some("repos") => "repos",
        _ => "installed",
    };
    let mut view = state::load_plugins_view(host).await;
    view.tab = tab.to_owned();
    state::save_plugins_view(host, &view).await?;
    state::emit_updated(host).await?;
    Ok(done(json!({ "tab": tab })))
}

async fn set_plugin_category<H: Host>(
    host: &H,
    payload: &Value,
) -> Result<UiActionRes, HostError> {
    let cat = state::payload_string(payload, "category").unwrap_or_else(|| "all".to_owned());
    let mut view = state::load_plugins_view(host).await;
    view.category = cat.clone();
    state::save_plugins_view(host, &view).await?;
    state::emit_updated(host).await?;
    Ok(done(json!({ "category": cat })))
}

async fn call_plugin_repos<H: Host>(
    host: &H,
    method: &str,
    input: Value,
    ok_banner: &str,
) -> Result<UiActionRes, HostError> {
    match host.call(services::PLUGIN_REPOS, method, input).await {
        Ok(data) => {
            let msg = ok_banner.to_owned();
            let _ = update(host, |studio| studio.status_banner = Some(msg)).await;
            Ok(done(data))
        }
        Err(error) => {
            let res = failure(error);
            let msg = res.message.clone();
            let _ = update(host, |studio| studio.status_banner = msg).await;
            Ok(res)
        }
    }
}

async fn refresh_plugin_repos<H: Host>(
    host: &H,
    payload: &Value,
) -> Result<UiActionRes, HostError> {
    let repo_id = state::payload_string(payload, "repo_id");
    call_plugin_repos(
        host,
        "refresh_repos",
        json!({ "repo_id": repo_id }),
        "Synced plugin repositories.",
    )
    .await
}

async fn add_plugin_repo<H: Host>(host: &H, payload: &Value) -> Result<UiActionRes, HostError> {
    let url = field(payload, "repo_add_url")
        .or_else(|| state::payload_text(payload, "url"))
        .unwrap_or_default();
    if url.trim().is_empty() {
        let _ = update(host, |studio| {
            studio.status_banner = Some("Enter a repository URL to add.".to_owned());
        })
        .await;
        return Ok(failed("missing url".to_owned()));
    }
    let fingerprint = field(payload, "repo_add_fingerprint")
        .or_else(|| state::payload_string(payload, "fingerprint"));
    call_plugin_repos(
        host,
        "add_repo",
        json!({ "url": url, "fingerprint": fingerprint }),
        "Connected repository and verified Ed25519 signature.",
    )
    .await
}

async fn remove_plugin_repo<H: Host>(
    host: &H,
    payload: &Value,
) -> Result<UiActionRes, HostError> {
    let Some(repo_id) = state::payload_string(payload, "repo_id") else {
        return Ok(failed("missing repo_id".to_owned()));
    };
    call_plugin_repos(
        host,
        "remove_repo",
        json!({ "repo_id": repo_id }),
        "Removed repository.",
    )
    .await
}

async fn toggle_plugin_repo<H: Host>(
    host: &H,
    payload: &Value,
) -> Result<UiActionRes, HostError> {
    let Some(repo_id) = state::payload_string(payload, "repo_id") else {
        return Ok(failed("missing repo_id".to_owned()));
    };
    let enabled = payload
        .get("checked")
        .or_else(|| payload.get("enabled"))
        .and_then(Value::as_bool)
        .unwrap_or(true);
    call_plugin_repos(
        host,
        "toggle_repo",
        json!({ "repo_id": repo_id, "enabled": enabled }),
        "Updated repository.",
    )
    .await
}

async fn set_plugin_auto_update<H: Host>(
    host: &H,
    payload: &Value,
) -> Result<UiActionRes, HostError> {
    let enabled = payload
        .get("checked")
        .or_else(|| payload.get("enabled"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    call_plugin_repos(
        host,
        "set_auto_update",
        json!({ "enabled": enabled }),
        "Saved auto-update preference.",
    )
    .await
}

async fn install_repo_plugin<H: Host>(
    host: &H,
    payload: &Value,
) -> Result<UiActionRes, HostError> {
    let Some(plugin_id) = state::payload_string(payload, "plugin_id") else {
        return Ok(failed("missing plugin_id".to_owned()));
    };
    let repo_id = state::payload_string(payload, "repo_id");
    call_plugin_repos(
        host,
        "install_plugin",
        json!({ "plugin_id": plugin_id, "repo_id": repo_id }),
        "Verified SHA-256 and loaded plugin live.",
    )
    .await
}

async fn install_repo_bundle<H: Host>(
    host: &H,
    payload: &Value,
) -> Result<UiActionRes, HostError> {
    let Some(bundle_id) = state::payload_string(payload, "bundle_id") else {
        return Ok(failed("missing bundle_id".to_owned()));
    };
    let repo_id = state::payload_string(payload, "repo_id");
    call_plugin_repos(
        host,
        "install_bundle",
        json!({ "bundle_id": bundle_id, "repo_id": repo_id }),
        "Verified SHA-256 and installed bundle live.",
    )
    .await
}

async fn remove_repo_bundle<H: Host>(
    host: &H,
    payload: &Value,
) -> Result<UiActionRes, HostError> {
    let Some(bundle_id) = state::payload_string(payload, "bundle_id") else {
        return Ok(failed("missing bundle_id".to_owned()));
    };
    call_plugin_repos(
        host,
        "remove_bundle",
        json!({ "bundle_id": bundle_id }),
        "Removed bundle plugins.",
    )
    .await
}

async fn update_all_plugins<H: Host>(host: &H) -> Result<UiActionRes, HostError> {
    call_plugin_repos(
        host,
        "update_all",
        Value::Null,
        "Updated plugins live.",
    )
    .await
}

async fn revert_plugin<H: Host>(host: &H, payload: &Value) -> Result<UiActionRes, HostError> {
    let Some(plugin_id) = state::payload_string(payload, "plugin_id") else {
        return Ok(failed("missing plugin_id".to_owned()));
    };
    call_plugin_repos(
        host,
        "revert_plugin",
        json!({ "plugin_id": plugin_id }),
        "Cleared persisted WASM override.",
    )
    .await
}

async fn start_plugin_repo_auth<H: Host>(
    host: &H,
    payload: &Value,
) -> Result<UiActionRes, HostError> {
    let Some(repo_id) = state::payload_string(payload, "repo_id") else {
        return Ok(failed("missing repo_id".to_owned()));
    };
    let method_index = payload
        .get("method_index")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    call_plugin_repos(
        host,
        "start_auth",
        json!({ "repo_id": repo_id, "method_index": method_index }),
        "Repository authentication updated.",
    )
    .await
}

async fn poll_plugin_repo_auth<H: Host>(
    host: &H,
    payload: &Value,
) -> Result<UiActionRes, HostError> {
    let Some(repo_id) = state::payload_string(payload, "repo_id") else {
        return Ok(failed("missing repo_id".to_owned()));
    };
    call_plugin_repos(
        host,
        "poll_auth",
        json!({ "repo_id": repo_id }),
        "Signed in and synced repository.",
    )
    .await
}

async fn cancel_plugin_repo_auth<H: Host>(
    host: &H,
    payload: &Value,
) -> Result<UiActionRes, HostError> {
    let Some(repo_id) = state::payload_string(payload, "repo_id") else {
        return Ok(failed("missing repo_id".to_owned()));
    };
    call_plugin_repos(
        host,
        "cancel_auth",
        json!({ "repo_id": repo_id }),
        "Cancelled repository sign-in.",
    )
    .await
}

async fn sign_out_plugin_repo<H: Host>(
    host: &H,
    payload: &Value,
) -> Result<UiActionRes, HostError> {
    let Some(repo_id) = state::payload_string(payload, "repo_id") else {
        return Ok(failed("missing repo_id".to_owned()));
    };
    call_plugin_repos(
        host,
        "sign_out_repo",
        json!({ "repo_id": repo_id }),
        "Signed out of repository.",
    )
    .await
}

async fn open_repo_auth_url<H: Host>(
    host: &H,
    payload: &Value,
) -> Result<UiActionRes, HostError> {
    let Some(url) = state::payload_string(payload, "url") else {
        return Ok(failed("missing url".to_owned()));
    };
    match host
        .call(services::BROWSER_AUTH, "open_url", json!({ "url": url }))
        .await
    {
        Ok(data) => Ok(done(data)),
        Err(error) => {
            let res = failure(error);
            let msg = res.message.clone();
            let _ = update(host, |studio| studio.status_banner = msg).await;
            Ok(res)
        }
    }
}


async fn toggle_plugin<H: Host>(host: &H, payload: &Value) -> Result<UiActionRes, HostError> {
    let Some(plugin_id) = state::payload_string(payload, "plugin_id") else {
        return Ok(failed("missing plugin_id".to_owned()));
    };
    let checked = payload
        .get("checked")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let method = if checked {
        "enable_plugin"
    } else {
        "disable_plugin"
    };
    let request = PluginToggleReq {
        plugin_id: plugin_id.clone(),
    };
    match call_json::<_, _, Value>(host, services::KERNEL_CONTROL, method, &request).await {
        Ok(_) => {
            let _ = state::emit_updated(host).await;
            Ok(done(json!({ "plugin_id": plugin_id, "checked": checked })))
        }
        Err(error) => {
            let res = failure(error);
            let msg = res.message.clone();
            let _ = update(host, |studio| studio.status_banner = msg).await;
            Ok(res)
        }
    }
}

async fn load_plugin_file<H: Host>(host: &H, payload: &Value) -> Result<UiActionRes, HostError> {
    let Some(path) = field(payload, "plugin_wasm_path")
        .or_else(|| state::payload_text(payload, "path"))
    else {
        return Ok(failed("plugin .wasm path is required".to_owned()));
    };
    let request = PluginLoadFileReq { path };
    match call_json::<_, _, Value>(host, services::KERNEL_CONTROL, "load_plugin_file", &request)
        .await
    {
        Ok(value) => {
            let id = value
                .get("plugin_id")
                .and_then(Value::as_str)
                .unwrap_or("plugin")
                .to_owned();
            let verb = if value.get("reloaded").and_then(Value::as_bool) == Some(true) {
                "Hot-reloaded"
            } else {
                "Loaded"
            };
            let _ = update(host, |studio| {
                studio.status_banner = Some(format!("{verb} {id}."));
            })
            .await;
            Ok(done(value))
        }
        Err(error) => {
            let res = failure(error);
            let msg = res.message.clone();
            let _ = update(host, |studio| studio.status_banner = msg).await;
            Ok(res)
        }
    }
}

async fn unload_plugin<H: Host>(host: &H, payload: &Value) -> Result<UiActionRes, HostError> {
    let Some(plugin_id) = state::payload_string(payload, "plugin_id") else {
        return Ok(failed("missing plugin_id".to_owned()));
    };
    let request = PluginUnloadReq {
        plugin_id: plugin_id.clone(),
    };
    match call_json::<_, _, Value>(host, services::KERNEL_CONTROL, "unload_plugin", &request).await
    {
        Ok(_) => {
            let _ = state::emit_updated(host).await;
            Ok(done(json!({ "plugin_id": plugin_id, "unloaded": true })))
        }
        Err(error) => {
            let res = failure(error);
            let msg = res.message.clone();
            let _ = update(host, |studio| studio.status_banner = msg).await;
            Ok(res)
        }
    }
}

