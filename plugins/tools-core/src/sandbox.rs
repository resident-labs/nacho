use std::collections::BTreeSet;

use nacho_contracts::runtime::{
    GetThreadSandboxReq, METHOD_SANDBOX_INVOKE_TOOL, METHOD_SANDBOX_LIST_TOOLS,
    SandboxListToolsReq, ThreadSandboxRes,
};
use nacho_contracts::services;
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes, ListToolsRes};

use crate::builtin;
use crate::host::{Host, HostError, call_json};
use crate::store::{self, StoredTool};

const LOCAL_RUNTIME_ID: &str = "local";

pub(crate) async fn session_sandbox<H: Host>(
    host: &H,
    session_id: &str,
) -> Result<Option<String>, HostError> {
    if session_id.trim().is_empty() {
        return Ok(None);
    }
    let req = GetThreadSandboxReq {
        session_id: session_id.to_owned(),
    };
    let res: ThreadSandboxRes =
        match call_json(host, services::RUNTIMES, "get_thread_sandbox", &req).await {
            Ok(res) => res,
            Err(error) if runtimes_unavailable(&error) => {
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
    Ok(res.runtime_id.and_then(|id| {
        let trimmed = id.trim();
        if trimmed.is_empty() || trimmed == LOCAL_RUNTIME_ID {
            None
        } else {
            Some(trimmed.to_owned())
        }
    }))
}

pub(crate) async fn host_tools_for_sandbox<H: Host>(host: &H) -> Vec<StoredTool> {
    let disabled = store::disabled_builtins(host).await;
    store::list_tools(host)
        .await
        .into_iter()
        .filter(|stored| {
            !builtin::is_workspace_builtin(&stored.def.name) || disabled.contains(&stored.def.name)
        })
        .collect()
}

pub(crate) async fn list_merged_defs<H: Host>(
    host: &H,
    session_id: &str,
) -> Result<ListToolsRes, HostError> {
    let req = SandboxListToolsReq {
        session_id: session_id.to_owned(),
    };
    let sandbox_listed: ListToolsRes =
        call_json(host, services::RUNTIMES, METHOD_SANDBOX_LIST_TOOLS, &req).await?;
    let mut merged = Vec::new();
    let mut seen = BTreeSet::new();
    let host_tools = host_tools_for_sandbox(host).await;
    let host_names: BTreeSet<String> = host_tools
        .iter()
        .map(|stored| stored.def.name.clone())
        .collect();
    for def in sandbox_listed.tools {
        if !host_names.contains(&def.name) && seen.insert(def.name.clone()) {
            merged.push(def);
        }
    }
    for stored in host_tools {
        if seen.insert(stored.def.name.clone()) {
            merged.push(stored.def);
        }
    }
    Ok(ListToolsRes { tools: merged })
}

pub(crate) async fn invoke_tool<H: Host>(
    host: &H,
    request: &InvokeToolReq,
) -> Result<InvokeToolRes, HostError> {
    call_json(
        host,
        services::RUNTIMES,
        METHOD_SANDBOX_INVOKE_TOOL,
        request,
    )
    .await
}

fn runtimes_unavailable(error: &HostError) -> bool {
    matches!(
        error.code.as_str(),
        "service_not_found" | "unknown_service" | "unknown_method"
    ) || (error.message.contains("not found") && error.message.contains(services::RUNTIMES))
        || error.message.contains("unsupported call")
}
