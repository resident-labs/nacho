use nacho_contracts::runtime::{
    GetThreadRuntimeReq, ListRuntimesRes, RuntimeReadiness, RuntimeTarget, ThreadRuntimeRes,
};
use nacho_contracts::services;
use serde_json::Value;

use crate::host::{Host, HostError, call_json};

pub(crate) const DEFAULT_ID: &str = "local";
pub(crate) const DEFAULT_LABEL: &str = "This machine";
pub(crate) const DEFAULT_ICON: &str = "laptop";

pub(crate) struct RuntimeView {
    pub list: ListRuntimesRes,
    pub active: RuntimeTarget,
}

pub(crate) fn default_target() -> RuntimeTarget {
    RuntimeTarget {
        id: DEFAULT_ID.to_owned(),
        plugin_id: "nacho.runtime.local".to_owned(),
        service: "service.runtime.local".to_owned(),
        label: DEFAULT_LABEL.to_owned(),
        icon: DEFAULT_ICON.to_owned(),
        description: "Run directly on this machine with direct files, shell, and Git".to_owned(),
        priority: 0,
        readiness: RuntimeReadiness::Ready,
        status_detail: None,
        connect_action: None,
        connect_label: None,
        disconnect_action: None,
        deploy_plan: None,
        auth_prompt: None,
        inventory: None,
    }
}

pub(crate) fn fallback_list() -> ListRuntimesRes {
    ListRuntimesRes {
        runtimes: vec![default_target()],
        default_runtime_id: DEFAULT_ID.to_owned(),
    }
}

pub(crate) fn unavailable(error: &HostError) -> bool {
    error.code == "unknown"
        || error.code == "service_not_found"
        || error.message.contains("not found")
}

pub(crate) async fn list<H: Host>(host: &H) -> ListRuntimesRes {
    match call_json::<_, _, ListRuntimesRes>(host, services::RUNTIMES, "list", &Value::Null).await {
        Ok(list) => normalize(list),
        Err(_) => fallback_list(),
    }
}

fn normalize(mut list: ListRuntimesRes) -> ListRuntimesRes {
    if list.runtimes.is_empty() {
        list.runtimes.push(default_target());
    }
    if list.default_runtime_id.is_empty() {
        list.default_runtime_id = default_id(&list);
    }
    list
}

pub(crate) async fn view<H: Host>(host: &H, session_id: Option<&str>) -> RuntimeView {
    let list = list(host).await;
    let active_id = active_id(host, session_id, &list).await;
    let active = resolve(&list, &active_id);
    RuntimeView { list, active }
}

pub(crate) async fn active_id<H: Host>(
    host: &H,
    session_id: Option<&str>,
    list: &ListRuntimesRes,
) -> String {
    let Some(session_id) = session_id else {
        return default_id(list);
    };
    let request = GetThreadRuntimeReq {
        session_id: session_id.to_owned(),
    };
    match call_json::<_, _, ThreadRuntimeRes>(
        host,
        services::RUNTIMES,
        "get_thread_runtime",
        &request,
    )
    .await
    {
        Ok(response) => response.runtime_id,
        Err(_) => default_id(list),
    }
}

pub(crate) fn default_id(list: &ListRuntimesRes) -> String {
    if list.default_runtime_id.is_empty() {
        list.runtimes
            .first()
            .map_or_else(|| DEFAULT_ID.to_owned(), |target| target.id.clone())
    } else {
        list.default_runtime_id.clone()
    }
}

pub(crate) fn resolve(list: &ListRuntimesRes, runtime_id: &str) -> RuntimeTarget {
    list.runtimes
        .iter()
        .find(|target| target.id == runtime_id)
        .or_else(|| list.runtimes.first())
        .cloned()
        .unwrap_or_else(default_target)
}

pub(crate) fn icon(target: &RuntimeTarget) -> &str {
    if target.icon.is_empty() {
        DEFAULT_ICON
    } else {
        target.icon.as_str()
    }
}