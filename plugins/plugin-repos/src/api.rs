use std::collections::{BTreeMap, BTreeSet};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use nacho_contracts::http::{HttpRequest, HttpResponse};
use nacho_contracts::protocol::{
    PersistedPluginsRes, PluginLoadReq, PluginReloadReq, PluginRevertReq,
};
use nacho_contracts::ui::{UiActionReq, UiActionRes};
use nacho_contracts::{CONTRACTS_VERSION, services, topics};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::auth::{self, PollOutcome};
use crate::bundles;
use crate::crypto;
use crate::host::{Host, HostError, call_json, decode, encode};
use crate::manifest::{ID, SERVICE};
use crate::model::{
    AddRepoReq, AutoUpdateReq, CatalogPlugin, CatalogStatus, InstallPluginReq, InstalledRecord,
    PluginIdReq, PluginReposStateRes, RefreshReposReq, RepoAuthState, RepoIdReq, RepoPluginEntry,
    RepoSource, SignedRepoIndex, StartAuthReq, ToggleRepoReq,
};
use crate::store;

const USER_AGENT: &str = "nacho-plugin-repos/0.1.0";

#[derive(Debug, Default, Deserialize)]
pub(crate) struct KernelStatusSlim {
    #[serde(default)]
    pub(crate) contracts_version: String,
    #[serde(default)]
    pub(crate) plugins: Vec<KernelPluginSlim>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct KernelPluginSlim {
    pub(crate) id: String,
    pub(crate) version: String,
}

pub(crate) async fn dispatch<H: Host>(
    host: &H,
    service: &str,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    if service != SERVICE {
        return Err(HostError::new(
            "unknown_service",
            format!("unsupported call {service}.{method}"),
        ));
    }
    match method {
        "get_state" => encode(&build_state(host).await?),
        "add_repo" => encode(&add_repo(host, decode(input)?).await?),
        "remove_repo" => encode(&remove_repo(host, decode(input)?).await?),
        "toggle_repo" => encode(&toggle_repo(host, decode(input)?).await?),
        "set_auto_update" => encode(&set_auto_update(host, decode(input)?).await?),
        "refresh_repos" => encode(&refresh_repos(host, decode_or_default(input)).await?),
        "install_plugin" | "update_plugin" => encode(&install_plugin(host, decode(input)?).await?),
        "install_bundle" | "update_bundle" => {
            encode(&bundles::install_bundle(host, decode(input)?).await?)
        }
        "remove_bundle" => encode(&bundles::remove_bundle(host, decode(input)?).await?),
        "update_all" => encode(&update_all(host).await?),
        "revert_plugin" => encode(&revert_plugin(host, decode(input)?).await?),
        "ui_action" => encode(&ui_action(host, decode(input)?).await?),
        _ => dispatch_auth(host, service, method, input).await,
    }
}

async fn dispatch_auth<H: Host>(
    host: &H,
    service: &str,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    match method {
        "start_auth" => encode(&start_auth(host, decode(input)?).await?),
        "poll_auth" => encode(&poll_auth(host, decode(input)?).await?),
        "cancel_auth" => encode(&cancel_auth(host, decode(input)?).await?),
        "sign_out_repo" => encode(&sign_out_repo(host, decode(input)?).await?),
        _ => Err(HostError::new(
            "unknown_method",
            format!("unsupported call {service}.{method}"),
        )),
    }
}

async fn ui_action<H: Host>(host: &H, req: UiActionReq) -> Result<UiActionRes, HostError> {
    match req.action_id.as_str() {
        "add_repo" => run_action(add_repo(host, decode(req.payload)?).await, "Repository added."),
        "remove_repo" => {
            run_action(remove_repo(host, decode(req.payload)?).await, "Repository removed.")
        }
        "toggle_repo" => {
            run_action(toggle_repo(host, decode(req.payload)?).await, "Repository updated.")
        }
        "set_auto_update" => run_action(
            set_auto_update(host, decode(req.payload)?).await,
            "Auto-update setting saved.",
        ),
        "refresh_repos" => run_action(
            refresh_repos(host, decode_or_default(req.payload)).await,
            "Repositories synced.",
        ),
        "install_plugin" | "update_plugin" => run_action(
            install_plugin(host, decode(req.payload)?).await,
            "Plugin installed live.",
        ),
        "install_bundle" | "update_bundle" => run_action(
            bundles::install_bundle(host, decode(req.payload)?).await,
            "Bundle installed live.",
        ),
        "remove_bundle" => run_action(
            bundles::remove_bundle(host, decode(req.payload)?).await,
            "Bundle removed.",
        ),
        "update_all" => run_action(update_all(host).await, "Plugins updated live."),
        "revert_plugin" => {
            run_action(revert_plugin(host, decode(req.payload)?).await, "Plugin override cleared.")
        }
        _ => ui_action_auth(host, req).await,
    }
}

async fn ui_action_auth<H: Host>(host: &H, req: UiActionReq) -> Result<UiActionRes, HostError> {
    match req.action_id.as_str() {
        "start_auth" => run_action(
            start_auth(host, decode(req.payload)?).await,
            "Authentication started.",
        ),
        "poll_auth" => run_action(
            poll_auth(host, decode(req.payload)?).await,
            "Checked authentication status.",
        ),
        "cancel_auth" => run_action(
            cancel_auth(host, decode(req.payload)?).await,
            "Authentication cancelled.",
        ),
        "sign_out_repo" => run_action(
            sign_out_repo(host, decode(req.payload)?).await,
            "Signed out of repository.",
        ),
        other => Ok(UiActionRes {
            ok: false,
            message: Some(format!("unsupported action {other}")),
            data: Value::Null,
        }),
    }
}

fn run_action<T: serde::Serialize>(
    result: Result<T, HostError>,
    ok_message: &str,
) -> Result<UiActionRes, HostError> {
    match result {
        Ok(value) => Ok(UiActionRes {
            ok: true,
            message: Some(ok_message.to_owned()),
            data: encode(&value)?,
        }),
        Err(err) => Ok(UiActionRes {
            ok: false,
            message: Some(err.message),
            data: Value::Null,
        }),
    }
}

async fn add_repo<H: Host>(host: &H, req: AddRepoReq) -> Result<PluginReposStateRes, HostError> {
    let url = normalize_repo_url(&req.url)?;
    let mut sources = store::load_sources(host).await?;
    if sources.iter().any(|src| src.url.eq_ignore_ascii_case(&url)) {
        return Err(HostError::new(
            "duplicate_repo",
            format!("Repository {url} is already added."),
        ));
    }
    let repo_id = derive_repo_id(&url, &sources);
    let expected_fp = req.fingerprint.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let custom_name = req
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let outcome = fetch_index_outcome(host, None, &url, None, expected_fp).await?;
    let meta = NewRepoMeta {
        repo_id,
        url,
        custom_name,
        expected_fp: expected_fp.map(str::to_owned),
    };
    let source = build_added_source(host, meta, outcome).await?;
    sources.push(source);
    store::save_sources(host, &sources).await?;
    emit_updated(host).await?;
    build_state(host).await
}

struct NewRepoMeta {
    repo_id: String,
    url: String,
    custom_name: Option<String>,
    expected_fp: Option<String>,
}

async fn build_added_source<H: Host>(
    host: &H,
    meta: NewRepoMeta,
    outcome: IndexFetch,
) -> Result<RepoSource, HostError> {
    match outcome {
        IndexFetch::Verified { index, pub_hex, fp } => {
            let auth_cfg = index.repo.auth.clone();
            let auth_state = if auth_cfg.as_ref().is_some_and(|c| !c.methods.is_empty()) {
                RepoAuthState::SignedOut
            } else {
                RepoAuthState::None
            };
            let src = RepoSource {
                id: meta.repo_id.clone(),
                name: meta.custom_name.unwrap_or_else(|| index.repo.name.clone()),
                owner: index.repo.owner.clone(),
                description: index.repo.description.clone(),
                url: meta.url,
                enabled: true,
                public_key: pub_hex,
                fingerprint: fp,
                last_synced_at: Some(index.generated_at.clone()),
                last_error: None,
                plugin_count: index.plugins.len(),
                bundle_count: index.bundles.len(),
                auth: auth_cfg,
                auth_state,
            };
            store::save_index(host, &meta.repo_id, &index).await?;
            Ok(src)
        }
        IndexFetch::AuthRequired(auth_cfg) => Ok(RepoSource {
            id: meta.repo_id.clone(),
            name: meta
                .custom_name
                .or_else(|| auth::extract_url_host(&meta.url))
                .unwrap_or(meta.repo_id),
            owner: String::new(),
            description: "Sign in to load signed plugin catalog.".to_owned(),
            url: meta.url,
            enabled: true,
            public_key: String::new(),
            fingerprint: meta.expected_fp.unwrap_or_default(),
            last_synced_at: None,
            last_error: None,
            plugin_count: 0,
            bundle_count: 0,
            auth: Some(auth_cfg),
            auth_state: RepoAuthState::SignedOut,
        }),
    }
}

async fn remove_repo<H: Host>(host: &H, req: RepoIdReq) -> Result<PluginReposStateRes, HostError> {
    let mut sources = store::load_sources(host).await?;
    let before = sources.len();
    sources.retain(|src| src.id != req.repo_id);
    if sources.len() == before {
        return Err(HostError::new(
            "unknown_repo",
            format!("Unknown repository {}", req.repo_id),
        ));
    }
    store::save_sources(host, &sources).await?;
    let _ = store::delete_index(host, &req.repo_id).await;
    let _ = auth::sign_out(host, &req.repo_id).await;
    emit_updated(host).await?;
    build_state(host).await
}

async fn toggle_repo<H: Host>(
    host: &H,
    req: ToggleRepoReq,
) -> Result<PluginReposStateRes, HostError> {
    let mut sources = store::load_sources(host).await?;
    let Some(target) = sources.iter_mut().find(|src| src.id == req.repo_id) else {
        return Err(HostError::new(
            "unknown_repo",
            format!("Unknown repository {}", req.repo_id),
        ));
    };
    target.enabled = req.enabled;
    store::save_sources(host, &sources).await?;
    emit_updated(host).await?;
    build_state(host).await
}

async fn set_auto_update<H: Host>(
    host: &H,
    req: AutoUpdateReq,
) -> Result<PluginReposStateRes, HostError> {
    let mut settings = store::load_settings(host).await?;
    settings.auto_update = req.enabled;
    store::save_settings(host, &settings).await?;
    emit_updated(host).await?;
    build_state(host).await
}

async fn start_auth<H: Host>(
    host: &H,
    req: StartAuthReq,
) -> Result<PluginReposStateRes, HostError> {
    let sources = store::load_sources(host).await?;
    let source = sources
        .iter()
        .find(|src| src.id == req.repo_id)
        .cloned()
        .ok_or_else(|| HostError::new("unknown_repo", format!("Unknown repository {}", req.repo_id)))?;
    let state = auth::start_auth(host, &source, req.method_index).await?;
    if matches!(state, RepoAuthState::SignedIn { .. }) {
        let _ = sync_single_source(host, &req.repo_id).await;
    }
    emit_updated(host).await?;
    build_state(host).await
}

async fn poll_auth<H: Host>(host: &H, req: RepoIdReq) -> Result<PluginReposStateRes, HostError> {
    match auth::poll_device_auth(host, &req.repo_id).await? {
        PollOutcome::StillPending => {
            return Err(HostError::new(
                "authorization_pending",
                "Still waiting for browser approval — approve in your browser, then click Complete sign-in again.",
            ));
        }
        PollOutcome::SignedIn => {
            let _ = sync_single_source(host, &req.repo_id).await;
        }
    }
    emit_updated(host).await?;
    build_state(host).await
}

async fn cancel_auth<H: Host>(host: &H, req: RepoIdReq) -> Result<PluginReposStateRes, HostError> {
    let _ = store::delete_pending_device(host, &req.repo_id).await;
    emit_updated(host).await?;
    build_state(host).await
}

async fn sign_out_repo<H: Host>(
    host: &H,
    req: RepoIdReq,
) -> Result<PluginReposStateRes, HostError> {
    auth::sign_out(host, &req.repo_id).await?;
    emit_updated(host).await?;
    build_state(host).await
}

async fn sync_single_source<H: Host>(host: &H, repo_id: &str) -> Result<(), HostError> {
    let mut sources = store::load_sources(host).await?;
    if let Some(source) = sources.iter_mut().find(|src| src.id == repo_id) {
        sync_source_in_place(host, source).await?;
        store::save_sources(host, &sources).await?;
    }
    Ok(())
}

async fn refresh_repos<H: Host>(
    host: &H,
    req: RefreshReposReq,
) -> Result<PluginReposStateRes, HostError> {
    let mut sources = store::load_sources(host).await?;
    for source in &mut sources {
        let wanted = req.repo_id.as_deref().is_none_or(|id| id == source.id);
        if !wanted || !source.enabled {
            continue;
        }
        sync_source_in_place(host, source).await?;
    }
    store::save_sources(host, &sources).await?;
    let settings = store::load_settings(host).await?;
    if settings.auto_update {
        let _ = apply_available_updates(host).await;
    }
    emit_updated(host).await?;
    build_state(host).await
}

async fn sync_source_in_place<H: Host>(host: &H, source: &mut RepoSource) -> Result<(), HostError> {
    let pinned = (!source.public_key.is_empty()).then_some(source.public_key.as_str());
    let expected_fp = (source.public_key.is_empty() && !source.fingerprint.is_empty())
        .then_some(source.fingerprint.as_str());
    match fetch_index_outcome(host, Some(&source.id), &source.url, pinned, expected_fp).await {
        Ok(IndexFetch::Verified { index, pub_hex, fp }) => {
            source.name = index.repo.name.clone();
            source.owner = index.repo.owner.clone();
            source.description = index.repo.description.clone();
            source.public_key = pub_hex;
            source.fingerprint = fp;
            source.last_synced_at = Some(index.generated_at.clone());
            source.last_error = None;
            source.plugin_count = index.plugins.len();
            source.bundle_count = index.bundles.len();
            if index.repo.auth.is_some() {
                source.auth = index.repo.auth.clone();
            }
            store::save_index(host, &source.id, &index).await?;
        }
        Ok(IndexFetch::AuthRequired(cfg)) => {
            source.auth = Some(cfg);
            source.last_error = Some("Authentication required — sign in to sync.".to_owned());
        }
        Err(err) => {
            source.last_error = Some(err.message);
        }
    }
    Ok(())
}

async fn install_plugin<H: Host>(
    host: &H,
    req: InstallPluginReq,
) -> Result<PluginReposStateRes, HostError> {
    let (source, entry) = find_catalog_entry(host, &req.plugin_id, req.repo_id.as_deref()).await?;
    let host_version = read_contracts_version(host).await;
    if !crypto::is_compatible(&entry.min_contracts_version, &host_version) {
        return Err(HostError::new(
            "incompatible_host",
            format!(
                "{} {} requires host contracts >= {} (current: {host_version}).",
                entry.name, entry.version, entry.min_contracts_version
            ),
        ));
    }
    let wasm_b64 = download_verified_wasm(host, &source, &entry).await?;
    load_into_kernel(host, &entry.id, wasm_b64).await?;
    let mut installed = store::load_installed(host).await?;
    installed.insert(
        entry.id.clone(),
        InstalledRecord {
            plugin_id: entry.id,
            version: entry.version,
            repo_id: source.id,
            sha256: entry.sha256,
        },
    );
    store::save_installed(host, &installed).await?;
    emit_updated(host).await?;
    build_state(host).await
}

async fn update_all<H: Host>(host: &H) -> Result<PluginReposStateRes, HostError> {
    let updated = apply_available_updates(host).await?;
    if updated > 0 {
        emit_updated(host).await?;
    }
    build_state(host).await
}

async fn apply_available_updates<H: Host>(host: &H) -> Result<usize, HostError> {
    let state = build_state(host).await?;
    let targets: Vec<(String, String)> = state
        .catalog
        .into_iter()
        .filter(|item| item.status == CatalogStatus::UpdateAvailable)
        .map(|item| (item.id, item.repo_id))
        .collect();
    let mut count = 0;
    for (plugin_id, repo_id) in targets {
        let req = InstallPluginReq {
            plugin_id,
            repo_id: Some(repo_id),
        };
        if install_plugin(host, req).await.is_ok() {
            count += 1;
        }
    }
    count += bundles::apply_bundle_updates(host).await?;
    Ok(count)
}

async fn revert_plugin<H: Host>(
    host: &H,
    req: PluginIdReq,
) -> Result<PluginReposStateRes, HostError> {
    let revert = PluginRevertReq {
        plugin_id: req.plugin_id.clone(),
    };
    let _ = host
        .call(services::KERNEL_CONTROL, "revert_plugin", encode(&revert)?)
        .await?;
    let mut installed = store::load_installed(host).await?;
    installed.remove(&req.plugin_id);
    store::save_installed(host, &installed).await?;
    emit_updated(host).await?;
    build_state(host).await
}

pub(crate) async fn load_into_kernel<H: Host>(
    host: &H,
    plugin_id: &str,
    wasm_base64: String,
) -> Result<(), HostError> {
    if plugin_id == ID {
        let req = PluginReloadReq {
            plugin_id: plugin_id.to_owned(),
            wasm_base64,
        };
        let _ = host
            .call(
                services::KERNEL_CONTROL,
                "schedule_reload_plugin",
                encode(&req)?,
            )
            .await?;
        return Ok(());
    }
    let req = PluginLoadReq { wasm_base64 };
    let _ = host
        .call(services::KERNEL_CONTROL, "load_plugin", encode(&req)?)
        .await?;
    Ok(())
}

pub(crate) async fn download_verified_wasm<H: Host>(
    host: &H,
    source: &RepoSource,
    entry: &RepoPluginEntry,
) -> Result<String, HostError> {
    let signed_in = matches!(
        auth::compute_auth_state(host, source).await,
        RepoAuthState::SignedIn { .. }
    );
    let (url, accept) = match entry.auth_wasm_url.as_deref().filter(|_| signed_in) {
        Some(auth_url) => (auth_url.trim(), entry.auth_accept.as_deref()),
        None => (entry.wasm_url.trim(), None),
    };
    if !url.starts_with("https://") && !url.starts_with("http://") {
        return Err(HostError::new("invalid_url", format!("invalid wasm url: {url}")));
    }
    let resp = http_get_with_auth(host, Some(&source.id), url, accept).await?;
    if !(200..300).contains(&resp.status) {
        if matches!(resp.status, 401 | 403 | 404)
            && !signed_in
            && source.auth.as_ref().is_some_and(|c| !c.methods.is_empty())
        {
            return Err(HostError::new(
                "auth_required",
                format!(
                    "Sign in to {} in the Repositories tab to download {}.",
                    source.name, entry.name
                ),
            ));
        }
        return Err(HostError::new(
            "http_status",
            format!("HTTP {} fetching {url}", resp.status),
        ));
    }
    let bytes = STANDARD
        .decode(resp.body.trim())
        .map_err(|err| HostError::new("invalid_wasm_body", err.to_string()))?;
    crypto::verify_sha256(&bytes, &entry.sha256)?;
    Ok(STANDARD.encode(&bytes))
}

enum IndexFetch {
    Verified {
        index: Box<SignedRepoIndex>,
        pub_hex: String,
        fp: String,
    },
    AuthRequired(crate::model::RepoAuthConfig),
}

async fn fetch_index_outcome<H: Host>(
    host: &H,
    repo_id: Option<&str>,
    repo_url: &str,
    pinned_key: Option<&str>,
    expected_fp: Option<&str>,
) -> Result<IndexFetch, HostError> {
    let index_url = format!("{}/index.json", repo_url.trim_end_matches('/'));
    let resp = http_get_with_auth(host, repo_id, &index_url, Some("application/json")).await?;
    if resp.status == 401 {
        if let Some(cfg) = auth::discover_from_401(host, repo_url, &resp.headers).await {
            return Ok(IndexFetch::AuthRequired(cfg));
        }
        return Err(HostError::new(
            "auth_required",
            format!("HTTP 401 fetching {index_url} (no RFC 9728 auth metadata found)."),
        ));
    }
    if !(200..300).contains(&resp.status) {
        return Err(HostError::new(
            "http_status",
            format!("HTTP {} fetching {index_url}", resp.status),
        ));
    }
    let index: SignedRepoIndex = serde_json::from_str(&resp.body)
        .map_err(|err| HostError::new("invalid_index", format!("invalid index.json: {err}")))?;
    let (pub_hex, fp) = crypto::verify_index(&index, pinned_key, expected_fp)?;
    Ok(IndexFetch::Verified {
        index: Box::new(index),
        pub_hex,
        fp,
    })
}

async fn http_get_with_auth<H: Host>(
    host: &H,
    repo_id: Option<&str>,
    url: &str,
    accept: Option<&str>,
) -> Result<HttpResponse, HostError> {
    let auth_header = match repo_id {
        Some(id) => auth::resolve_auth_header(host, id, url).await?,
        None => None,
    };
    let resp = send_get(host, url, accept, auth_header.as_deref()).await?;
    if resp.status == 401
        && let Some(id) = repo_id
        && auth::try_refresh_token(host, id).await
    {
        let refreshed = auth::resolve_auth_header(host, id, url).await?;
        return send_get(host, url, accept, refreshed.as_deref()).await;
    }
    Ok(resp)
}

async fn send_get<H: Host>(
    host: &H,
    url: &str,
    accept: Option<&str>,
    auth_header: Option<&str>,
) -> Result<HttpResponse, HostError> {
    let mut headers = BTreeMap::new();
    headers.insert("user-agent".to_owned(), USER_AGENT.to_owned());
    if let Some(acc) = accept.filter(|s| !s.trim().is_empty()) {
        headers.insert("accept".to_owned(), acc.to_owned());
    }
    if let Some(auth) = auth_header {
        headers.insert("authorization".to_owned(), auth.to_owned());
    }
    let req = HttpRequest {
        method: "GET".to_owned(),
        url: url.to_owned(),
        headers,
        body: None,
    };
    call_json(host, services::HTTP, "request", &req).await
}

async fn find_catalog_entry<H: Host>(
    host: &H,
    plugin_id: &str,
    preferred_repo: Option<&str>,
) -> Result<(RepoSource, RepoPluginEntry), HostError> {
    let sources = store::load_sources(host).await?;
    for source in sources.into_iter().filter(|src| src.enabled) {
        if let Some(wanted) = preferred_repo
            && source.id != wanted
        {
            continue;
        }
        if let Some(index) = store::load_index(host, &source.id).await?
            && let Some(entry) = index.plugins.into_iter().find(|p| p.id == plugin_id)
        {
            return Ok((source, entry));
        }
    }
    Err(HostError::new(
        "plugin_not_found",
        format!("Plugin {plugin_id} not found in enabled repositories."),
    ))
}

pub(crate) async fn build_state<H: Host>(host: &H) -> Result<PluginReposStateRes, HostError> {
    let mut sources = store::load_sources(host).await?;
    for source in &mut sources {
        source.auth_state = auth::compute_auth_state(host, source).await;
    }
    let settings = store::load_settings(host).await?;
    let installed_records = store::load_installed(host).await?;
    let installed_bundles = store::load_installed_bundles(host).await?;
    let status = read_kernel_status(host).await;
    let persisted = read_persisted_ids(host).await;
    let host_version = if status.contracts_version.trim().is_empty() {
        CONTRACTS_VERSION.to_owned()
    } else {
        status.contracts_version
    };
    let ctx = CatalogContext {
        live_versions: status
            .plugins
            .into_iter()
            .map(|p| (p.id, p.version))
            .collect(),
        installed_records,
        persisted,
        host_version: host_version.clone(),
    };
    let catalog = merge_catalog(host, &sources, &ctx).await?;
    let bundles = bundles::merge_bundles(host, &sources, &ctx, &installed_bundles).await?;
    let updates_available = catalog
        .iter()
        .filter(|item| item.status == CatalogStatus::UpdateAvailable)
        .count()
        + bundles::count_bundle_only_updates(&bundles, &installed_bundles);
    Ok(PluginReposStateRes {
        sources,
        catalog,
        bundles,
        auto_update: settings.auto_update,
        contracts_version: host_version,
        updates_available,
    })
}

pub(crate) struct CatalogContext {
    pub(crate) live_versions: BTreeMap<String, String>,
    pub(crate) installed_records: BTreeMap<String, InstalledRecord>,
    pub(crate) persisted: BTreeSet<String>,
    pub(crate) host_version: String,
}

async fn merge_catalog<H: Host>(
    host: &H,
    sources: &[RepoSource],
    ctx: &CatalogContext,
) -> Result<Vec<CatalogPlugin>, HostError> {
    let mut by_id: BTreeMap<String, CatalogPlugin> = BTreeMap::new();
    for source in sources.iter().filter(|src| src.enabled) {
        let Some(index) = store::load_index(host, &source.id).await? else {
            continue;
        };
        for entry in index.plugins {
            let candidate = build_catalog_item(entry, source, ctx);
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

pub(crate) fn installed_plugin_version(plugin_id: &str, ctx: &CatalogContext) -> Option<String> {
    ctx.installed_records
        .get(plugin_id)
        .map(|rec| rec.version.clone())
        .or_else(|| ctx.live_versions.get(plugin_id).cloned())
}

pub(crate) fn plugin_has_update(
    entry: &RepoPluginEntry,
    current: &str,
    ctx: &CatalogContext,
) -> bool {
    let sha_changed = ctx
        .installed_records
        .get(&entry.id)
        .is_some_and(|rec| !rec.sha256.eq_ignore_ascii_case(&entry.sha256));
    crypto::is_newer(&entry.version, current) || sha_changed
}

fn build_catalog_item(
    entry: RepoPluginEntry,
    source: &RepoSource,
    ctx: &CatalogContext,
) -> CatalogPlugin {
    let installed_version = installed_plugin_version(&entry.id, ctx);
    let compatible = crypto::is_compatible(&entry.min_contracts_version, &ctx.host_version);
    let status = if !compatible {
        CatalogStatus::Incompatible
    } else if let Some(current) = installed_version.as_deref() {
        if plugin_has_update(&entry, current, ctx) {
            CatalogStatus::UpdateAvailable
        } else {
            CatalogStatus::Installed
        }
    } else {
        CatalogStatus::Available
    };
    let persisted_wasm = ctx.persisted.contains(&entry.id);
    CatalogPlugin {
        id: entry.id,
        name: entry.name,
        version: entry.version,
        summary: entry.summary,
        category: entry.category,
        provides: entry.provides,
        requires: entry.requires,
        min_contracts_version: entry.min_contracts_version,
        wasm_url: entry.wasm_url,
        sha256: entry.sha256,
        size_bytes: entry.size_bytes,
        source_url: entry.source_url,
        repo_id: source.id.clone(),
        repo_name: source.name.clone(),
        repo_owner: source.owner.clone(),
        installed_version,
        status,
        persisted_wasm,
    }
}

pub(crate) async fn read_kernel_status<H: Host>(host: &H) -> KernelStatusSlim {
    host.call(services::KERNEL_CONTROL, "status", Value::Null)
        .await
        .ok()
        .and_then(|val| serde_json::from_value(val).ok())
        .unwrap_or_default()
}

pub(crate) async fn read_contracts_version<H: Host>(host: &H) -> String {
    let status = read_kernel_status(host).await;
    if status.contracts_version.trim().is_empty() {
        CONTRACTS_VERSION.to_owned()
    } else {
        status.contracts_version
    }
}

async fn read_persisted_ids<H: Host>(host: &H) -> BTreeSet<String> {
    host.call(services::KERNEL_CONTROL, "list_persisted", Value::Null)
        .await
        .ok()
        .and_then(|val| serde_json::from_value::<PersistedPluginsRes>(val).ok())
        .map(|res| res.plugins.into_iter().map(|p| p.plugin_id).collect())
        .unwrap_or_default()
}

fn normalize_repo_url(raw: &str) -> Result<String, HostError> {
    let trimmed = raw.trim().trim_end_matches('/');
    let stripped = trimmed.strip_suffix("/index.json").unwrap_or(trimmed);
    if !stripped.starts_with("https://") && !stripped.starts_with("http://") {
        return Err(HostError::new(
            "invalid_url",
            "Repository URL must start with https:// or http://",
        ));
    }
    Ok(stripped.to_owned())
}

fn derive_repo_id(url: &str, existing: &[RepoSource]) -> String {
    let host_part = url
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .split('/')
        .next()
        .unwrap_or("repo");
    let base: String = host_part
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch.to_ascii_lowercase() } else { '-' })
        .collect();
    let clean = base.trim_matches('-').to_owned();
    let base_id = if clean.is_empty() {
        "repo".to_owned()
    } else {
        clean
    };
    if !existing.iter().any(|src| src.id == base_id) {
        return base_id;
    }
    let hash = crypto::sha256_hex(url.as_bytes());
    format!("{base_id}-{}", &hash[..6])
}

fn decode_or_default<T: serde::de::DeserializeOwned + Default>(value: Value) -> T {
    serde_json::from_value(value).unwrap_or_default()
}

pub(crate) async fn emit_updated<H: Host>(host: &H) -> Result<(), HostError> {
    host.emit(topics::UI_UPDATED, json!({ "kind": "plugin_repos" }))
        .await
}
