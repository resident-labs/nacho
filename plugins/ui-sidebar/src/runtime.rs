use std::collections::BTreeMap;

use nacho_contracts::runtime::{
    ListRuntimesRes, ListThreadRuntimesRes, RuntimeReadiness, RuntimeTarget,
};
use nacho_contracts::services;
use nacho_contracts::tools::{TurnStatusReq, TurnStatusRes};
use nacho_contracts::ui::UiTone;
use serde_json::Value;

use crate::host::{Host, HostError, call_json};

pub(crate) const DEFAULT_ID: &str = "local";
pub(crate) const DEFAULT_LABEL: &str = "This machine";
pub(crate) const DEFAULT_ICON: &str = "laptop";

pub(crate) struct RuntimeView {
    pub list: ListRuntimesRes,
    pub assignments: BTreeMap<String, String>,
}

pub(crate) fn default_target() -> RuntimeTarget {
    RuntimeTarget {
        id: DEFAULT_ID.to_owned(),
        plugin_id: "nacho.runtime.local".to_owned(),
        service: "service.runtime.local".to_owned(),
        label: DEFAULT_LABEL.to_owned(),
        icon: DEFAULT_ICON.to_owned(),
        description: "Run directly on this machine".to_owned(),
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

pub(crate) async fn load<H: Host>(host: &H) -> RuntimeView {
    let list = normalize(list(host).await);
    let assignments = load_assignments(host).await;
    RuntimeView { list, assignments }
}

async fn list<H: Host>(host: &H) -> ListRuntimesRes {
    call_json::<_, _, ListRuntimesRes>(host, services::RUNTIMES, "list", &Value::Null)
        .await
        .unwrap_or_else(|_| fallback_list())
}

async fn load_assignments<H: Host>(host: &H) -> BTreeMap<String, String> {
    call_json::<_, _, ListThreadRuntimesRes>(
        host,
        services::RUNTIMES,
        "list_thread_runtimes",
        &Value::Null,
    )
    .await
    .map_or_else(|_| BTreeMap::new(), |response| response.assignments)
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

fn default_id(list: &ListRuntimesRes) -> String {
    if list.default_runtime_id.is_empty() {
        list.runtimes
            .first()
            .map_or_else(|| DEFAULT_ID.to_owned(), |target| target.id.clone())
    } else {
        list.default_runtime_id.clone()
    }
}

impl RuntimeView {
    pub(crate) fn default_target(&self) -> RuntimeTarget {
        self.target_for_id(&default_id(&self.list))
    }

    pub(crate) fn target_for(&self, session_id: &str) -> RuntimeTarget {
        let assigned = self.assignments.get(session_id).cloned();
        self.target_for_id(&assigned.unwrap_or_else(|| default_id(&self.list)))
    }

    fn target_for_id(&self, runtime_id: &str) -> RuntimeTarget {
        self.list
            .runtimes
            .iter()
            .find(|target| target.id == runtime_id)
            .or_else(|| self.list.runtimes.first())
            .cloned()
            .unwrap_or_else(default_target)
    }
}

pub(crate) fn icon(target: &RuntimeTarget) -> &str {
    if target.icon.is_empty() {
        "message-square"
    } else {
        target.icon.as_str()
    }
}

pub(crate) fn footer_label(target: &RuntimeTarget) -> String {
    if target.readiness == RuntimeReadiness::Ready {
        target.label.clone()
    } else {
        format!("{} · Setup", target.label)
    }
}

pub(crate) fn status_tone(target: &RuntimeTarget) -> UiTone {
    match target.readiness {
        RuntimeReadiness::Ready => UiTone::Success,
        RuntimeReadiness::Error => UiTone::Danger,
        RuntimeReadiness::NeedsAuth | RuntimeReadiness::SettingUp => UiTone::Warning,
    }
}

fn unavailable(error: &HostError) -> bool {
    error.code == "unknown"
        || error.code == "service_not_found"
        || error.message.contains("not found")
}

pub(crate) async fn turn_running<H: Host>(host: &H, session_id: &str) -> bool {
    let request = TurnStatusReq {
        session_id: session_id.to_owned(),
    };
    match call_json::<_, _, TurnStatusRes>(host, services::RUNTIMES, "turn_status", &request).await
    {
        Ok(response) => response.running,
        Err(error) if unavailable(&error) => {
            call_json::<_, _, TurnStatusRes>(host, services::LOOP, "turn_status", &request)
                .await
                .is_ok_and(|response| response.running)
        }
        Err(_) => false,
    }
}
