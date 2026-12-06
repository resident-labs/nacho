use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ComputeTier {
    Isolate,
    Container,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ComputeCapability {
    WorkspaceFiles,
    Shell,
    CodeExec,
    Hydrate,
    Changes,
    Sleep,
    ExecStream,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderAdmission {
    Open,
    Draining,
    #[default]
    Unavailable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComputeProvider {
    pub id: String,
    pub plugin_id: String,
    pub service: String,
    pub label: String,
    pub description: String,
    pub tier: ComputeTier,
    #[serde(default)]
    pub priority: i32,
    #[serde(default)]
    pub admission: ProviderAdmission,
    #[serde(default)]
    pub capabilities: Vec<ComputeCapability>,
    #[serde(default)]
    pub compatible_targets: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegisterComputeProviderReq {
    pub provider: ComputeProvider,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnregisterComputeProviderReq {
    pub id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComputePoolTier {
    pub provider_id: String,
    #[serde(default)]
    pub priority: i32,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrent: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ComputePoolPolicy {
    #[serde(default)]
    pub isolate_first: bool,
    #[serde(default)]
    pub tiers: Vec<ComputePoolTier>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ListComputeProvidersRes {
    #[serde(default)]
    pub providers: Vec<ComputeProvider>,
    #[serde(default)]
    pub policy: ComputePoolPolicy,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComputeCapacityRes {
    pub admission: ProviderAdmission,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub available_slots: Option<u32>,
    #[serde(default)]
    pub active_sessions: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComputeEnsureReq {
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_tier: Option<ComputeTier>,
    #[serde(default)]
    pub required_capabilities: Vec<ComputeCapability>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComputeEnsureRes {
    pub session_id: String,
    pub provider_id: String,
    pub service: String,
    pub tier: ComputeTier,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<String>,
    #[serde(default)]
    pub capabilities: Vec<ComputeCapability>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PinState {
    Active {
        provider_id: String,
        service: String,
        tier: ComputeTier,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        generation: Option<String>,
    },
    Promoting {
        source_provider_id: String,
        source_service: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source_generation: Option<String>,
        dest_provider_id: String,
        dest_service: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dest_generation: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetiredComputeSource {
    pub provider_id: String,
    pub service: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComputePin {
    pub session_id: String,
    pub state: PinState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retired_source: Option<RetiredComputeSource>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionComputeReq {
    pub session_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SessionCapabilitiesRes {
    pub session_id: String,
    #[serde(default)]
    pub capabilities: Vec<ComputeCapability>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ComputeInvokeReq {
    pub request: crate::tools::InvokeToolReq,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_tier: Option<ComputeTier>,
    #[serde(default)]
    pub required_capabilities: Vec<ComputeCapability>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SessionComputeRes {
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub override_provider_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pin: Option<ComputePin>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetSessionComputeReq {
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnpinSessionReq {
    pub session_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct WorkspaceExportRes {
    #[serde(default)]
    pub files: BTreeMap<String, String>,
    #[serde(default)]
    pub deleted_files: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hydration: Option<crate::exec::RepoHydration>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct WorkspaceImportReq {
    pub session_id: String,
    #[serde(default)]
    pub files: BTreeMap<String, String>,
    #[serde(default)]
    pub deleted_files: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hydration: Option<crate::exec::RepoHydration>,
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
