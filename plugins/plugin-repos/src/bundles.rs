use std::collections::{BTreeMap, BTreeSet};

use nacho_contracts::protocol::PluginUnloadReq;
use nacho_contracts::services;

use crate::api::{self, CatalogContext};
use crate::crypto;
use crate::host::{Host, HostError, encode};
use crate::manifest::ID;
use crate::model::{
    BundleIdReq, CatalogBundle, CatalogStatus, InstallBundleReq, InstalledBundleRecord,
    InstalledRecord, PluginReposStateRes, RepoBundleEntry, RepoPluginEntry, RepoSource,
};
use crate::store;

pub(crate) async fn merge_bundles<H: Host>(
    host: &H,
    sources: &[RepoSource],
    ctx: &CatalogContext,
    installed_bundles: &BTreeMap<String, InstalledBundleRecord>,
) -> Result<Vec<CatalogBundle>, HostError> {
    let mut by_id: BTreeMap<String, CatalogBundle> = BTreeMap::new();
    for source in sources.iter().filter(|src| src.enabled) {
        let Some(index) = store::load_index(host, &source.id).await? else {
            continue;
        };
        let repo_plugins: BTreeMap<&str, &RepoPluginEntry> = index
            .plugins
            .iter()
            .map(|entry| (entry.id.as_str(), entry))
            .collect();
        for entry in &index.bundles {
            let candidate =
                build_catalog_bundle(entry, source, &repo_plugins, ctx, installed_bundles);
            let replace = by_id
                .get(&candidate.id)
                .is_none_or(|existing| crypto::is_newer(&candidate.version, &existing.version));
            if replace {
                by_id.insert(candidate.id.clone(), candidate);
            }
        }
    }
    Ok(by_id.into_values().collect())
}

pub(crate) fn count_bundle_only_updates(
    bundles: &[CatalogBundle],
    installed_bundles: &BTreeMap<String, InstalledBundleRecord>,
) -> usize {
    bundles
        .iter()
        .filter(|bundle| {
            bundle.status == CatalogStatus::UpdateAvailable
                && installed_bundles.get(&bundle.id).is_some_and(|rec| {
                    crypto::is_newer(&bundle.version, &rec.version)
                        || bundle.plugins.iter().any(|id| !rec.plugins.contains(id))
                })
        })
        .count()
}

struct MemberEval {
    total_size_bytes: u64,
    installed_count: usize,
    incompatible: bool,
    any_member_update: bool,
}

fn evaluate_members(
    entry: &RepoBundleEntry,
    repo_plugins: &BTreeMap<&str, &RepoPluginEntry>,
    ctx: &CatalogContext,
) -> MemberEval {
    let mut eval = MemberEval {
        total_size_bytes: 0,
        installed_count: 0,
        incompatible: entry.plugins.is_empty(),
        any_member_update: false,
    };
    for plugin_id in &entry.plugins {
        let Some(plugin) = repo_plugins.get(plugin_id.as_str()) else {
            eval.incompatible = true;
            continue;
        };
        eval.total_size_bytes = eval.total_size_bytes.saturating_add(plugin.size_bytes);
        if !crypto::is_compatible(&plugin.min_contracts_version, &ctx.host_version) {
            eval.incompatible = true;
        }
        let installed = api::installed_plugin_version(&plugin.id, ctx);
        if let Some(current) = installed.as_deref() {
            eval.installed_count += 1;
            if api::plugin_has_update(plugin, current, ctx) {
                eval.any_member_update = true;
            }
        }
    }
    eval
}

fn derive_bundle_status(
    entry: &RepoBundleEntry,
    eval: &MemberEval,
    record: Option<&InstalledBundleRecord>,
) -> CatalogStatus {
    if eval.incompatible {
        return CatalogStatus::Incompatible;
    }
    let all_installed = eval.installed_count == entry.plugins.len();
    if let Some(rec) = record {
        let version_bumped = crypto::is_newer(&entry.version, &rec.version);
        let has_new_member = entry.plugins.iter().any(|id| !rec.plugins.contains(id));
        if version_bumped || has_new_member || eval.any_member_update {
            return CatalogStatus::UpdateAvailable;
        }
        return if all_installed {
            CatalogStatus::Installed
        } else {
            CatalogStatus::Available
        };
    }
    if all_installed {
        if eval.any_member_update {
            CatalogStatus::UpdateAvailable
        } else {
            CatalogStatus::Installed
        }
    } else {
        CatalogStatus::Available
    }
}

fn build_catalog_bundle(
    entry: &RepoBundleEntry,
    source: &RepoSource,
    repo_plugins: &BTreeMap<&str, &RepoPluginEntry>,
    ctx: &CatalogContext,
    installed_bundles: &BTreeMap<String, InstalledBundleRecord>,
) -> CatalogBundle {
    let eval = evaluate_members(entry, repo_plugins, ctx);
    let record = installed_bundles.get(&entry.id);
    let status = derive_bundle_status(entry, &eval, record);
    CatalogBundle {
        id: entry.id.clone(),
        name: entry.name.clone(),
        version: entry.version.clone(),
        summary: entry.summary.clone(),
        category: entry.category.clone(),
        plugins: entry.plugins.clone(),
        total_size_bytes: eval.total_size_bytes,
        source_url: entry.source_url.clone(),
        repo_id: source.id.clone(),
        repo_name: source.name.clone(),
        repo_owner: source.owner.clone(),
        installed_version: record.map(|rec| rec.version.clone()),
        installed_count: eval.installed_count,
        status,
    }
}

pub(crate) async fn install_bundle<H: Host>(
    host: &H,
    req: InstallBundleReq,
) -> Result<PluginReposStateRes, HostError> {
    let (source, bundle, members) =
        find_bundle_members(host, &req.bundle_id, req.repo_id.as_deref()).await?;
    let status = api::read_kernel_status(host).await;
    let host_version = if status.contracts_version.trim().is_empty() {
        nacho_contracts::CONTRACTS_VERSION.to_owned()
    } else {
        status.contracts_version
    };
    validate_member_compatibility(&members, &host_version)?;
    let verified = download_all_members(host, &source, &members).await?;
    let pre_existing = collect_existing_plugins(host, &status.plugins).await?;
    load_verified_members(host, &source.id, verified).await?;
    let mut installed_bundles = store::load_installed_bundles(host).await?;
    let added_plugins = compute_added_plugins(
        &bundle.plugins,
        &pre_existing,
        installed_bundles.get(&bundle.id),
    );
    installed_bundles.insert(
        bundle.id.clone(),
        InstalledBundleRecord {
            bundle_id: bundle.id,
            version: bundle.version,
            repo_id: source.id,
            plugins: bundle.plugins,
            added_plugins,
        },
    );
    store::save_installed_bundles(host, &installed_bundles).await?;
    api::emit_updated(host).await?;
    api::build_state(host).await
}

pub(crate) async fn remove_bundle<H: Host>(
    host: &H,
    req: BundleIdReq,
) -> Result<PluginReposStateRes, HostError> {
    let mut installed_bundles = store::load_installed_bundles(host).await?;
    let Some(record) = installed_bundles.get(&req.bundle_id).cloned() else {
        return Err(HostError::new(
            "bundle_not_installed",
            format!("Bundle {} is not installed.", req.bundle_id),
        ));
    };
    let shared = shared_member_ids(&req.bundle_id, &installed_bundles);
    let live_ids: BTreeSet<String> = api::read_kernel_status(host)
        .await
        .plugins
        .into_iter()
        .map(|p| p.id)
        .collect();
    let mut installed = store::load_installed(host).await?;
    for plugin_id in &record.added_plugins {
        if plugin_id == ID || shared.contains(plugin_id) {
            continue;
        }
        if live_ids.contains(plugin_id) {
            let unload = PluginUnloadReq {
                plugin_id: plugin_id.clone(),
            };
            let _ = host
                .call(services::KERNEL_CONTROL, "unload_plugin", encode(&unload)?)
                .await?;
        }
        installed.remove(plugin_id);
        store::save_installed(host, &installed).await?;
    }
    installed_bundles.remove(&req.bundle_id);
    store::save_installed_bundles(host, &installed_bundles).await?;
    api::emit_updated(host).await?;
    api::build_state(host).await
}

pub(crate) async fn apply_bundle_updates<H: Host>(host: &H) -> Result<usize, HostError> {
    let installed_bundles = store::load_installed_bundles(host).await?;
    if installed_bundles.is_empty() {
        return Ok(0);
    }
    let state = api::build_state(host).await?;
    let targets: Vec<(String, String)> = state
        .bundles
        .into_iter()
        .filter(|bundle| {
            bundle.status == CatalogStatus::UpdateAvailable
                && installed_bundles.contains_key(&bundle.id)
        })
        .map(|bundle| (bundle.id, bundle.repo_id))
        .collect();
    let mut count = 0;
    for (bundle_id, repo_id) in targets {
        let req = InstallBundleReq {
            bundle_id,
            repo_id: Some(repo_id),
        };
        if install_bundle(host, req).await.is_ok() {
            count += 1;
        }
    }
    Ok(count)
}

async fn find_bundle_members<H: Host>(
    host: &H,
    bundle_id: &str,
    preferred_repo: Option<&str>,
) -> Result<(RepoSource, RepoBundleEntry, Vec<RepoPluginEntry>), HostError> {
    let sources = store::load_sources(host).await?;
    let mut best: Option<(RepoSource, RepoBundleEntry, Vec<RepoPluginEntry>)> = None;
    for source in sources.into_iter().filter(|src| src.enabled) {
        if let Some(wanted) = preferred_repo
            && source.id != wanted
        {
            continue;
        }
        let Some(index) = store::load_index(host, &source.id).await? else {
            continue;
        };
        let Some(bundle) = index.bundles.into_iter().find(|b| b.id == bundle_id) else {
            continue;
        };
        let replace = best
            .as_ref()
            .is_none_or(|(_, existing, _)| crypto::is_newer(&bundle.version, &existing.version));
        if replace {
            let members = resolve_repo_members(&bundle, &index.plugins)?;
            best = Some((source, bundle, members));
        }
    }
    best.ok_or_else(|| {
        HostError::new(
            "bundle_not_found",
            format!("Bundle {bundle_id} not found in enabled repositories."),
        )
    })
}

fn resolve_repo_members(
    bundle: &RepoBundleEntry,
    repo_plugins: &[RepoPluginEntry],
) -> Result<Vec<RepoPluginEntry>, HostError> {
    if bundle.plugins.is_empty() {
        return Err(HostError::new(
            "empty_bundle",
            format!("Bundle {} lists no plugins.", bundle.id),
        ));
    }
    let mut members = Vec::with_capacity(bundle.plugins.len());
    for plugin_id in &bundle.plugins {
        let Some(entry) = repo_plugins.iter().find(|p| p.id == *plugin_id) else {
            return Err(HostError::new(
                "bundle_member_missing",
                format!(
                    "Bundle {} references missing plugin {plugin_id}.",
                    bundle.id
                ),
            ));
        };
        members.push(entry.clone());
    }
    Ok(members)
}

fn validate_member_compatibility(
    members: &[RepoPluginEntry],
    host_version: &str,
) -> Result<(), HostError> {
    for entry in members {
        if !crypto::is_compatible(&entry.min_contracts_version, host_version) {
            return Err(HostError::new(
                "incompatible_host",
                format!(
                    "{} {} requires host contracts >= {} (current: {host_version}).",
                    entry.name, entry.version, entry.min_contracts_version
                ),
            ));
        }
    }
    Ok(())
}

async fn download_all_members<H: Host>(
    host: &H,
    source: &RepoSource,
    members: &[RepoPluginEntry],
) -> Result<Vec<(RepoPluginEntry, String)>, HostError> {
    let mut verified = Vec::with_capacity(members.len());
    for entry in members {
        let wasm_b64 = api::download_verified_wasm(host, source, entry).await?;
        verified.push((entry.clone(), wasm_b64));
    }
    Ok(verified)
}

async fn collect_existing_plugins<H: Host>(
    host: &H,
    live: &[api::KernelPluginSlim],
) -> Result<BTreeSet<String>, HostError> {
    let mut existing: BTreeSet<String> = live.iter().map(|p| p.id.clone()).collect();
    let installed = store::load_installed(host).await?;
    existing.extend(installed.into_keys());
    Ok(existing)
}

fn compute_added_plugins(
    members: &[String],
    pre_existing: &BTreeSet<String>,
    previous: Option<&InstalledBundleRecord>,
) -> Vec<String> {
    let prev_added: BTreeSet<&str> = previous
        .map(|rec| rec.added_plugins.iter().map(String::as_str).collect())
        .unwrap_or_default();
    members
        .iter()
        .filter(|id| prev_added.contains(id.as_str()) || !pre_existing.contains(id.as_str()))
        .cloned()
        .collect()
}

async fn load_verified_members<H: Host>(
    host: &H,
    repo_id: &str,
    verified: Vec<(RepoPluginEntry, String)>,
) -> Result<(), HostError> {
    let mut deferred_self = None;
    let mut installed = store::load_installed(host).await?;
    for (entry, wasm_b64) in verified {
        if entry.id == ID {
            deferred_self = Some((entry, wasm_b64));
            continue;
        }
        load_and_record_member(host, repo_id, entry, wasm_b64, &mut installed).await?;
    }
    if let Some((entry, wasm_b64)) = deferred_self {
        load_and_record_member(host, repo_id, entry, wasm_b64, &mut installed).await?;
    }
    Ok(())
}

async fn load_and_record_member<H: Host>(
    host: &H,
    repo_id: &str,
    entry: RepoPluginEntry,
    wasm_b64: String,
    installed: &mut BTreeMap<String, InstalledRecord>,
) -> Result<(), HostError> {
    api::load_into_kernel(host, &entry.id, wasm_b64).await?;
    installed.insert(
        entry.id.clone(),
        InstalledRecord {
            plugin_id: entry.id,
            version: entry.version,
            repo_id: repo_id.to_owned(),
            sha256: entry.sha256,
        },
    );
    store::save_installed(host, installed).await
}

fn shared_member_ids(
    removing_id: &str,
    installed_bundles: &BTreeMap<String, InstalledBundleRecord>,
) -> BTreeSet<String> {
    installed_bundles
        .values()
        .filter(|rec| rec.bundle_id != removing_id)
        .flat_map(|rec| rec.plugins.iter().cloned())
        .collect()
}
