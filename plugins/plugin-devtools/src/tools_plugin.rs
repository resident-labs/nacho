use nacho_contracts::protocol::{
    PluginLoadFileReq, PluginLoadReq, PluginRevertReq, PluginToggleReq, PluginUnloadReq,
};
use nacho_contracts::services;
use nacho_contracts::tools::InvokeToolRes;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::host::{Host, HostError, decode};

pub(crate) async fn plugin_list<H: Host>(host: &H) -> Result<InvokeToolRes, HostError> {
    let status = host
        .call(services::KERNEL_CONTROL, "status", Value::Null)
        .await?;
    let persisted = host
        .call(services::KERNEL_CONTROL, "list_persisted", Value::Null)
        .await
        .unwrap_or_else(|_| json!({ "plugins": [] }));
    let count = status
        .get("plugins")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    Ok(ok_res(
        format!("Listed {count} plugins"),
        json!({ "kernel": status, "persisted": persisted }),
    ))
}

pub(crate) async fn plugin_load_file<H: Host>(
    host: &H,
    arguments: Value,
) -> Result<InvokeToolRes, HostError> {
    let req: PluginLoadFileReq = decode(arguments)?;
    let out = host
        .call(
            services::KERNEL_CONTROL,
            "load_plugin_file",
            serde_json::to_value(&req).unwrap_or(Value::Null),
        )
        .await?;
    let id = out
        .get("plugin_id")
        .and_then(Value::as_str)
        .unwrap_or("plugin");
    Ok(ok_res(format!("Loaded {id} from {}", req.path), out))
}

pub(crate) async fn plugin_load_wasm<H: Host>(
    host: &H,
    arguments: Value,
) -> Result<InvokeToolRes, HostError> {
    let req: PluginLoadReq = decode(arguments)?;
    let out = host
        .call(
            services::KERNEL_CONTROL,
            "load_plugin",
            serde_json::to_value(&req).unwrap_or(Value::Null),
        )
        .await?;
    let id = out
        .get("plugin_id")
        .and_then(Value::as_str)
        .unwrap_or("plugin");
    Ok(ok_res(format!("Loaded WASM plugin {id}"), out))
}

pub(crate) async fn plugin_toggle<H: Host>(
    host: &H,
    enable: bool,
    arguments: Value,
) -> Result<InvokeToolRes, HostError> {
    let req: PluginToggleReq = decode(arguments)?;
    let method = if enable {
        "enable_plugin"
    } else {
        "disable_plugin"
    };
    let out = host
        .call(
            services::KERNEL_CONTROL,
            method,
            serde_json::to_value(&req).unwrap_or(Value::Null),
        )
        .await?;
    let verb = if enable { "Enabled" } else { "Disabled" };
    Ok(ok_res(format!("{verb} {}", req.plugin_id), out))
}

pub(crate) async fn plugin_unload<H: Host>(
    host: &H,
    arguments: Value,
) -> Result<InvokeToolRes, HostError> {
    let req: PluginUnloadReq = decode(arguments)?;
    let out = host
        .call(
            services::KERNEL_CONTROL,
            "unload_plugin",
            serde_json::to_value(&req).unwrap_or(Value::Null),
        )
        .await?;
    Ok(ok_res(format!("Unloaded {}", req.plugin_id), out))
}

pub(crate) async fn plugin_revert<H: Host>(
    host: &H,
    arguments: Value,
) -> Result<InvokeToolRes, HostError> {
    let req: PluginRevertReq = decode(arguments)?;
    let out = host
        .call(
            services::KERNEL_CONTROL,
            "revert_plugin",
            serde_json::to_value(&req).unwrap_or(Value::Null),
        )
        .await?;
    Ok(ok_res(
        format!("Reverted persisted override for {}", req.plugin_id),
        out,
    ))
}

pub(crate) async fn plugin_repo_list<H: Host>(host: &H) -> Result<InvokeToolRes, HostError> {
    let out = host
        .call(services::PLUGIN_REPOS, "get_state", Value::Null)
        .await?;
    Ok(ok_res("Loaded plugin repositories".to_owned(), out))
}

#[derive(Debug, Deserialize)]
struct AddRepoArgs {
    url: String,
    #[serde(default)]
    name: Option<String>,
}

pub(crate) async fn plugin_repo_add<H: Host>(
    host: &H,
    arguments: Value,
) -> Result<InvokeToolRes, HostError> {
    let args: AddRepoArgs = decode(arguments)?;
    let out = host
        .call(
            services::PLUGIN_REPOS,
            "add_repo",
            json!({ "url": args.url, "name": args.name }),
        )
        .await?;
    Ok(ok_res(format!("Added plugin repo {}", args.url), out))
}

pub(crate) async fn plugin_repo_refresh<H: Host>(
    host: &H,
    arguments: Value,
) -> Result<InvokeToolRes, HostError> {
    let out = host
        .call(services::PLUGIN_REPOS, "refresh_repos", arguments)
        .await?;
    Ok(ok_res("Refreshed plugin repositories".to_owned(), out))
}

#[derive(Debug, Deserialize)]
struct InstallArgs {
    plugin_id: String,
    #[serde(default)]
    repo_id: Option<String>,
}

pub(crate) async fn plugin_install<H: Host>(
    host: &H,
    arguments: Value,
) -> Result<InvokeToolRes, HostError> {
    let args: InstallArgs = decode(arguments)?;
    let out = host
        .call(
            services::PLUGIN_REPOS,
            "install_plugin",
            json!({ "plugin_id": args.plugin_id, "repo_id": args.repo_id }),
        )
        .await?;
    Ok(ok_res(format!("Installed {}", args.plugin_id), out))
}

pub(crate) fn ok_res(summary: String, data: Value) -> InvokeToolRes {
    let output = serde_json::to_string_pretty(&data).unwrap_or_default();
    InvokeToolRes {
        ok: true,
        summary,
        output,
        file_path: None,
        additions: 0,
        deletions: 0,
        backend_used: None,
        exit_code: None,
        run_id: None,
        images: Vec::new(),
    }
}
