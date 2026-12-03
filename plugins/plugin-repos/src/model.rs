use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RepoAuthScope {
    Index,
    #[default]
    Artifacts,
    All,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum RepoAuthMethod {
    OAuthDevice {
        label: String,
        #[serde(default)]
        icon: Option<String>,
        device_authorization_endpoint: String,
        token_endpoint: String,
        client_id: String,
        #[serde(default)]
        scopes: Vec<String>,
    },
    OAuthPkce {
        label: String,
        #[serde(default)]
        icon: Option<String>,
        #[serde(default)]
        issuer: String,
        #[serde(default)]
        authorization_endpoint: String,
        #[serde(default)]
        token_endpoint: String,
        #[serde(default)]
        registration_endpoint: Option<String>,
        #[serde(default)]
        client_id: String,
        #[serde(default)]
        scopes: Vec<String>,
    },
    AccountProvider {
        label: String,
        #[serde(default)]
        icon: Option<String>,
        account_id: String,
        #[serde(default)]
        scopes: Vec<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct RepoAuthConfig {
    pub required_for: RepoAuthScope,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_hosts: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub methods: Vec<RepoAuthMethod>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub(crate) enum RepoAuthState {
    #[default]
    None,
    SignedOut,
    PendingDevice {
        method_label: String,
        user_code: String,
        verification_uri: String,
        #[serde(default)]
        verification_uri_complete: Option<String>,
    },
    SignedIn {
        method_label: String,
        #[serde(default)]
        identity: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct StoredAuthToken {
    pub scheme: String,
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: Option<String>,
    #[serde(default)]
    pub token_endpoint: Option<String>,
    #[serde(default)]
    pub client_id: Option<String>,
    #[serde(default)]
    pub allowed_hosts: Vec<String>,
    pub method_label: String,
    #[serde(default)]
    pub identity: Option<String>,
    #[serde(default)]
    pub account_service: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PendingDeviceAuth {
    pub method_label: String,
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    #[serde(default)]
    pub verification_uri_complete: Option<String>,
    pub token_endpoint: String,
    pub client_id: String,
    #[serde(default)]
    pub allowed_hosts: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RepoMeta {
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub owner: String,
    #[serde(default)]
    pub description: String,
    pub url: String,
    pub public_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<RepoAuthConfig>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RepoPluginEntry {
    pub id: String,
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub category: String,
    #[serde(default)]
    pub provides: Vec<String>,
    #[serde(default)]
    pub requires: Vec<String>,
    #[serde(default)]
    pub min_contracts_version: String,
    pub wasm_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_wasm_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_accept: Option<String>,
    pub sha256: String,
    #[serde(default)]
    pub size_bytes: u64,
    #[serde(default)]
    pub source_url: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RepoBundleEntry {
    pub id: String,
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub category: String,
    #[serde(default)]
    pub plugins: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub source_url: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RepoIndexPayload {
    pub format_version: u32,
    pub repo: RepoMeta,
    pub generated_at: String,
    #[serde(default)]
    pub plugins: Vec<RepoPluginEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RepoBundlesPayload {
    pub format_version: u32,
    pub repo_url: String,
    pub public_key: String,
    pub generated_at: String,
    pub bundles: Vec<RepoBundleEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SignedRepoIndex {
    pub format_version: u32,
    pub repo: RepoMeta,
    pub generated_at: String,
    #[serde(default)]
    pub plugins: Vec<RepoPluginEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bundles: Vec<RepoBundleEntry>,
    pub signature: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundles_signature: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct RepoSource {
    pub id: String,
    pub name: String,
    pub owner: String,
    pub description: String,
    pub url: String,
    pub enabled: bool,
    pub public_key: String,
    pub fingerprint: String,
    pub last_synced_at: Option<String>,
    pub last_error: Option<String>,
    pub plugin_count: usize,
    pub bundle_count: usize,
    pub auth: Option<RepoAuthConfig>,
    pub auth_state: RepoAuthState,
}

impl Default for RepoSource {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            owner: String::new(),
            description: String::new(),
            url: String::new(),
            enabled: true,
            public_key: String::new(),
            fingerprint: String::new(),
            last_synced_at: None,
            last_error: None,
            plugin_count: 0,
            bundle_count: 0,
            auth: None,
            auth_state: RepoAuthState::None,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct RepoSettings {
    pub auto_update: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct InstalledRecord {
    pub plugin_id: String,
    pub version: String,
    pub repo_id: String,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct InstalledBundleRecord {
    pub bundle_id: String,
    pub version: String,
    pub repo_id: String,
    #[serde(default)]
    pub plugins: Vec<String>,
    #[serde(default)]
    pub added_plugins: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CatalogStatus {
    Available,
    Installed,
    UpdateAvailable,
    Incompatible,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CatalogPlugin {
    pub id: String,
    pub name: String,
    pub version: String,
    pub summary: String,
    pub category: String,
    pub provides: Vec<String>,
    pub requires: Vec<String>,
    pub min_contracts_version: String,
    pub wasm_url: String,
    pub sha256: String,
    pub size_bytes: u64,
    pub source_url: String,
    pub repo_id: String,
    pub repo_name: String,
    #[serde(default)]
    pub repo_owner: String,
    pub installed_version: Option<String>,
    pub status: CatalogStatus,
    pub persisted_wasm: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CatalogBundle {
    pub id: String,
    pub name: String,
    pub version: String,
    pub summary: String,
    pub category: String,
    pub plugins: Vec<String>,
    pub total_size_bytes: u64,
    pub source_url: String,
    pub repo_id: String,
    pub repo_name: String,
    #[serde(default)]
    pub repo_owner: String,
    pub installed_version: Option<String>,
    pub installed_count: usize,
    pub status: CatalogStatus,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PluginReposStateRes {
    pub sources: Vec<RepoSource>,
    pub catalog: Vec<CatalogPlugin>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bundles: Vec<CatalogBundle>,
    pub auto_update: bool,
    pub contracts_version: String,
    pub updates_available: usize,
}

#[derive(Debug, Deserialize)]
pub(crate) struct AddRepoReq {
    pub url: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub fingerprint: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct RepoIdReq {
    pub repo_id: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ToggleRepoReq {
    pub repo_id: String,
    pub enabled: bool,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct RefreshReposReq {
    #[serde(default)]
    pub repo_id: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct InstallPluginReq {
    pub plugin_id: String,
    #[serde(default)]
    pub repo_id: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct PluginIdReq {
    pub plugin_id: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct AutoUpdateReq {
    pub enabled: bool,
}

#[derive(Debug, Deserialize)]
pub(crate) struct InstallBundleReq {
    pub bundle_id: String,
    #[serde(default)]
    pub repo_id: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct BundleIdReq {
    pub bundle_id: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct StartAuthReq {
    pub repo_id: String,
    #[serde(default)]
    pub method_index: usize,
}
