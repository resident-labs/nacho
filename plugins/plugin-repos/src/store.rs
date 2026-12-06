use std::collections::BTreeMap;

use nacho_contracts::services;
use nacho_contracts::storage::{KvDeleteReq, KvGetReq, KvGetRes, KvPutReq};
use serde_json::Value;

use crate::crypto;
use crate::host::{Host, HostError, call_json, call_void, decode, encode};
use crate::manifest::{
    LEGACY_OFFICIAL_REPO_URLS, OFFICIAL_PUBLIC_KEY, OFFICIAL_REPO_ID, OFFICIAL_REPO_NAME,
    OFFICIAL_REPO_OWNER, OFFICIAL_REPO_URL,
};
use crate::model::{
    InstalledBundleRecord, InstalledRecord, PendingDeviceAuth, RepoAuthState, RepoSettings,
    RepoSource, SignedRepoIndex, StoredAuthToken,
};

const NAMESPACE: &str = "plugin_repos";
const AUTH_NAMESPACE: &str = "plugin_repos_auth";
const SOURCES_KEY: &str = "sources";
const SETTINGS_KEY: &str = "settings";
const INSTALLED_KEY: &str = "installed";
const INSTALLED_BUNDLES_KEY: &str = "installed_bundles";

pub(crate) async fn load_sources<H: Host>(host: &H) -> Result<Vec<RepoSource>, HostError> {
    match kv_get(host, SOURCES_KEY).await? {
        Some(value) => {
            let mut sources: Vec<RepoSource> = decode(value)?;
            if migrate_official_url(&mut sources) {
                save_sources(host, &sources).await?;
            }
            Ok(sources)
        }
        None => {
            let defaults = vec![default_official_source()];
            save_sources(host, &defaults).await?;
            Ok(defaults)
        }
    }
}

fn migrate_official_url(sources: &mut [RepoSource]) -> bool {
    let mut changed = false;
    for source in sources {
        if source.id == OFFICIAL_REPO_ID {
            if LEGACY_OFFICIAL_REPO_URLS.contains(&source.url.trim_end_matches('/')) {
                source.url = OFFICIAL_REPO_URL.to_owned();
                changed = true;
            }
            if source.owner.trim().is_empty() {
                source.owner = OFFICIAL_REPO_OWNER.to_owned();
                changed = true;
            }
        }
    }
    changed
}

pub(crate) async fn save_sources<H: Host>(
    host: &H,
    sources: &[RepoSource],
) -> Result<(), HostError> {
    kv_put(host, SOURCES_KEY, encode(&sources)?).await
}

pub(crate) async fn load_settings<H: Host>(host: &H) -> Result<RepoSettings, HostError> {
    match kv_get(host, SETTINGS_KEY).await? {
        Some(value) => decode(value),
        None => Ok(RepoSettings::default()),
    }
}

pub(crate) async fn save_settings<H: Host>(
    host: &H,
    settings: &RepoSettings,
) -> Result<(), HostError> {
    kv_put(host, SETTINGS_KEY, encode(settings)?).await
}

pub(crate) async fn load_index<H: Host>(
    host: &H,
    repo_id: &str,
) -> Result<Option<SignedRepoIndex>, HostError> {
    match kv_get(host, &index_key(repo_id)).await? {
        Some(value) => decode(value).map(Some),
        None => Ok(None),
    }
}

pub(crate) async fn save_index<H: Host>(
    host: &H,
    repo_id: &str,
    index: &SignedRepoIndex,
) -> Result<(), HostError> {
    kv_put(host, &index_key(repo_id), encode(index)?).await
}

pub(crate) async fn delete_index<H: Host>(host: &H, repo_id: &str) -> Result<(), HostError> {
    let req = KvDeleteReq {
        namespace: NAMESPACE.to_owned(),
        key: index_key(repo_id),
    };
    call_void(host, services::STORAGE, "kv_delete", &req).await
}

pub(crate) async fn load_installed<H: Host>(
    host: &H,
) -> Result<BTreeMap<String, InstalledRecord>, HostError> {
    match kv_get(host, INSTALLED_KEY).await? {
        Some(value) => decode(value),
        None => Ok(BTreeMap::new()),
    }
}

pub(crate) async fn save_installed<H: Host>(
    host: &H,
    installed: &BTreeMap<String, InstalledRecord>,
) -> Result<(), HostError> {
    kv_put(host, INSTALLED_KEY, encode(installed)?).await
}

pub(crate) async fn load_installed_bundles<H: Host>(
    host: &H,
) -> Result<BTreeMap<String, InstalledBundleRecord>, HostError> {
    match kv_get(host, INSTALLED_BUNDLES_KEY).await? {
        Some(value) => decode(value),
        None => Ok(BTreeMap::new()),
    }
}

pub(crate) async fn save_installed_bundles<H: Host>(
    host: &H,
    bundles: &BTreeMap<String, InstalledBundleRecord>,
) -> Result<(), HostError> {
    kv_put(host, INSTALLED_BUNDLES_KEY, encode(bundles)?).await
}

pub(crate) async fn load_token<H: Host>(
    host: &H,
    repo_id: &str,
) -> Result<Option<StoredAuthToken>, HostError> {
    match kv_get_ns(host, AUTH_NAMESPACE, &token_key(repo_id)).await? {
        Some(value) => decode(value).map(Some),
        None => Ok(None),
    }
}

pub(crate) async fn save_token<H: Host>(
    host: &H,
    repo_id: &str,
    token: &StoredAuthToken,
) -> Result<(), HostError> {
    kv_put_ns(host, AUTH_NAMESPACE, &token_key(repo_id), encode(token)?).await
}

pub(crate) async fn delete_token<H: Host>(host: &H, repo_id: &str) -> Result<(), HostError> {
    kv_delete_ns(host, AUTH_NAMESPACE, &token_key(repo_id)).await
}

pub(crate) async fn load_pending_device<H: Host>(
    host: &H,
    repo_id: &str,
) -> Result<Option<PendingDeviceAuth>, HostError> {
    match kv_get_ns(host, AUTH_NAMESPACE, &device_key(repo_id)).await? {
        Some(value) => decode(value).map(Some),
        None => Ok(None),
    }
}

pub(crate) async fn save_pending_device<H: Host>(
    host: &H,
    repo_id: &str,
    pending: &PendingDeviceAuth,
) -> Result<(), HostError> {
    kv_put_ns(host, AUTH_NAMESPACE, &device_key(repo_id), encode(pending)?).await
}

pub(crate) async fn delete_pending_device<H: Host>(
    host: &H,
    repo_id: &str,
) -> Result<(), HostError> {
    kv_delete_ns(host, AUTH_NAMESPACE, &device_key(repo_id)).await
}

fn default_official_source() -> RepoSource {
    RepoSource {
        id: OFFICIAL_REPO_ID.to_owned(),
        name: OFFICIAL_REPO_NAME.to_owned(),
        owner: OFFICIAL_REPO_OWNER.to_owned(),
        description: "Official signed WASM plugin repository for Nacho.".to_owned(),
        url: OFFICIAL_REPO_URL.to_owned(),
        enabled: true,
        public_key: OFFICIAL_PUBLIC_KEY.to_owned(),
        fingerprint: crypto::fingerprint_from_hex(OFFICIAL_PUBLIC_KEY),
        last_synced_at: None,
        last_error: None,
        plugin_count: 0,
        bundle_count: 0,
        auth: None,
        auth_state: RepoAuthState::None,
    }
}

fn index_key(repo_id: &str) -> String {
    format!("idx:{repo_id}")
}

fn token_key(repo_id: &str) -> String {
    format!("tok:{repo_id}")
}

fn device_key(repo_id: &str) -> String {
    format!("dev:{repo_id}")
}

async fn kv_get<H: Host>(host: &H, key: &str) -> Result<Option<Value>, HostError> {
    kv_get_ns(host, NAMESPACE, key).await
}

async fn kv_put<H: Host>(host: &H, key: &str, value: Value) -> Result<(), HostError> {
    kv_put_ns(host, NAMESPACE, key, value).await
}

async fn kv_get_ns<H: Host>(
    host: &H,
    namespace: &str,
    key: &str,
) -> Result<Option<Value>, HostError> {
    let req = KvGetReq {
        namespace: namespace.to_owned(),
        key: key.to_owned(),
    };
    let res: KvGetRes = call_json(host, services::STORAGE, "kv_get", &req).await?;
    Ok(res.value)
}

async fn kv_put_ns<H: Host>(
    host: &H,
    namespace: &str,
    key: &str,
    value: Value,
) -> Result<(), HostError> {
    let req = KvPutReq {
        namespace: namespace.to_owned(),
        key: key.to_owned(),
        value,
    };
    call_void(host, services::STORAGE, "kv_put", &req).await
}

async fn kv_delete_ns<H: Host>(host: &H, namespace: &str, key: &str) -> Result<(), HostError> {
    let req = KvDeleteReq {
        namespace: namespace.to_owned(),
        key: key.to_owned(),
    };
    call_void(host, services::STORAGE, "kv_delete", &req).await
}
