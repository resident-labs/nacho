use std::collections::BTreeMap;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeReadiness {
    #[default]
    Ready,
    NeedsAuth,
    SettingUp,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeDeployResource {
    pub kind: String,
    pub name: String,
    pub spec: String,
    pub cost_estimate: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeDeployPlan {
    pub title: String,
    pub summary: String,
    #[serde(default)]
    pub resources: Vec<RuntimeDeployResource>,
    #[serde(default)]
    pub cost_notes: Vec<String>,
    pub confirm_label: String,
    pub confirm_action: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancel_action: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeDeployedResource {
    pub kind: String,
    pub name: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default)]
    pub tone: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RuntimeDeploymentInventory {
    pub runtime_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    #[serde(default)]
    pub active_instances: u32,
    #[serde(default)]
    pub standby_instances: u32,
    #[serde(default)]
    pub total_instances: u32,
    #[serde(default)]
    pub resources: Vec<RuntimeDeployedResource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_action: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sleep_all_action: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeAuthPrompt {
    pub title: String,
    pub instructions: String,
    pub auth_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub callback_placeholder: Option<String>,
    pub submit_action: String,
    pub submit_label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancel_action: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeTarget {
    pub id: String,
    pub plugin_id: String,
    pub service: String,
    pub label: String,
    pub icon: String,
    pub description: String,
    #[serde(default)]
    pub priority: i32,
    #[serde(default)]
    pub readiness: RuntimeReadiness,
    #[serde(default)]
    pub status_detail: Option<String>,
    #[serde(default)]
    pub connect_action: Option<String>,
    #[serde(default)]
    pub connect_label: Option<String>,
    #[serde(default)]
    pub disconnect_action: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deploy_plan: Option<RuntimeDeployPlan>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_prompt: Option<RuntimeAuthPrompt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inventory: Option<RuntimeDeploymentInventory>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegisterRuntimeReq {
    pub target: RuntimeTarget,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnregisterRuntimeReq {
    pub id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ListRuntimesRes {
    #[serde(default)]
    pub runtimes: Vec<RuntimeTarget>,
    #[serde(default)]
    pub default_runtime_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetThreadRuntimeReq {
    pub session_id: String,
    pub runtime_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetThreadRuntimeReq {
    pub session_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadRuntimeRes {
    pub session_id: String,
    pub runtime_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetThreadSandboxReq {
    pub session_id: String,
    pub runtime_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetThreadSandboxReq {
    pub session_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadSandboxRes {
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetDefaultRuntimeReq {
    pub runtime_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ListThreadRuntimesRes {
    #[serde(default)]
    pub assignments: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ComputeState {
    #[default]
    None,
    IsolateOnly,
    Sleeping,
    Waking,
    Awake,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ComputeStatus {
    pub session_id: String,
    #[serde(default)]
    pub runtime_id: String,
    #[serde(default)]
    pub state: ComputeState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance_size: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default)]
    pub can_sleep: bool,
    #[serde(default)]
    pub can_pull_changes: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComputeSessionReq {
    pub session_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteGitDiffReq {
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PullChangesRes {
    #[serde(default)]
    pub applied_files: Vec<String>,
    #[serde(default)]
    pub deleted_files: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

pub const METHOD_SANDBOX_ENSURE: &str = "sandbox_ensure";
pub const METHOD_SANDBOX_LIST_TOOLS: &str = "sandbox_list_tools";
pub const METHOD_SANDBOX_INVOKE_TOOL: &str = "sandbox_invoke_tool";
pub const METHOD_SANDBOX_CAPACITY: &str = "sandbox_capacity";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxEnsureReq {
    pub session_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxEnsureRes {
    pub session_id: String,
    pub runtime_id: String,
    pub ready: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxListToolsReq {
    pub session_id: String,
}

pub type SandboxListToolsRes = crate::tools::ListToolsRes;
pub type SandboxInvokeToolReq = crate::tools::InvokeToolReq;
pub type SandboxInvokeToolRes = crate::tools::InvokeToolRes;

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SandboxCapacityRes {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub available_slots: Option<u32>,
    #[serde(default)]
    pub active_sessions: u32,
    #[serde(default)]
    pub healthy: bool,
}
