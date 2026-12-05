use std::collections::BTreeMap;

use nacho_contracts::accounts::{
    AccountCredentialReq, AccountCredentialRes, AccountProvider, AccountStatus, RegisterAccountReq,
};
use nacho_contracts::github::{GithubAuthMode, GithubConfig, GithubConfigureReq, GithubStatusRes};
use nacho_contracts::http::{HttpRequest, HttpResponse};
use nacho_contracts::projects::{ShellRunReq, ShellRunRes};
use nacho_contracts::{services, topics};
use serde_json::{Value, json};

use crate::host::{Host, HostError, call_json, call_void};
use crate::manifest::{DEFAULT_API_BASE, ID};
use crate::store;

const USER_AGENT: &str = "nacho-github-plugin/0.1";
const ACCEPT_HEADER: &str = "application/vnd.github+json";
const API_VERSION: &str = "2022-11-28";

pub(crate) async fn sync_account<H: Host>(host: &H) -> Result<GithubStatusRes, HostError> {
    let config = match store::load_config(host).await? {
        Some(cfg) => Some(cfg),
        None => try_gh_cli_discover(host).await,
    };
    let status = status_from_config(config.as_ref());
    register_account(host, &status).await;
    Ok(status)
}

pub(crate) async fn configure<H: Host>(
    host: &H,
    req: GithubConfigureReq,
) -> Result<GithubStatusRes, HostError> {
    let token = req.token.trim().to_owned();
    if token.is_empty() {
        return Err(HostError::new("invalid_token", "GitHub token must not be empty"));
    }
    let api_base = req
        .api_base
        .map(|base| base.trim().trim_end_matches('/').to_owned())
        .filter(|base| !base.is_empty());
    let mut cfg = GithubConfig {
        token,
        auth_mode: req.auth_mode,
        account: None,
        app_id: req.app_id,
        installation_id: req.installation_id,
        api_base,
    };
    cfg.account = fetch_identity(host, &cfg).await;
    store::save_config(host, &cfg).await?;
    let status = status_from_config(Some(&cfg));
    register_account(host, &status).await;
    emit_updated(host, &status).await;
    Ok(status)
}

pub(crate) async fn sign_in_gh_cli<H: Host>(host: &H) -> Result<GithubStatusRes, HostError> {
    let Some(cfg) = try_gh_cli_discover(host).await else {
        return Err(HostError::new(
            "github_auth_unavailable",
            "Could not obtain a token from `gh auth token`. Configure a GitHub token or GitHub App installation token instead.",
        ));
    };
    let status = status_from_config(Some(&cfg));
    register_account(host, &status).await;
    emit_updated(host, &status).await;
    Ok(status)
}

pub(crate) async fn sign_out<H: Host>(host: &H) -> Result<GithubStatusRes, HostError> {
    store::clear_config(host).await?;
    let status = status_from_config(None);
    register_account(host, &status).await;
    emit_updated(host, &status).await;
    Ok(status)
}

pub(crate) async fn get_credential<H: Host>(
    host: &H,
    req: AccountCredentialReq,
) -> Result<AccountCredentialRes, HostError> {
    let cfg = require_config(host).await?;
    let allowed = allowed_hosts_for(&cfg);
    let wanted = req.host.trim().to_ascii_lowercase();
    if wanted.is_empty() || !allowed.iter().any(|h| h == &wanted) {
        return Err(HostError::new(
            "host_not_allowed",
            format!("GitHub credentials cannot be sent to host `{wanted}`."),
        ));
    }
    Ok(AccountCredentialRes {
        scheme: "Bearer".to_owned(),
        token: cfg.token,
        allowed_hosts: allowed,
        identity: cfg.account,
    })
}

fn allowed_hosts_for(cfg: &GithubConfig) -> Vec<String> {
    let mut hosts = vec!["api.github.com".to_owned(), "github.com".to_owned()];
    if let Some(base) = cfg.api_base.as_deref()
        && let Some(host) = extract_url_host(base)
        && !hosts.iter().any(|known| known == &host)
    {
        hosts.push(host);
    }
    hosts
}

fn extract_url_host(url: &str) -> Option<String> {
    let without_scheme = url
        .trim()
        .strip_prefix("https://")
        .or_else(|| url.trim().strip_prefix("http://"))?;
    let authority = without_scheme.split('/').next()?;
    let host = authority.split(':').next()?.trim().to_ascii_lowercase();
    if host.is_empty() { None } else { Some(host) }
}

pub(crate) async fn require_config<H: Host>(host: &H) -> Result<GithubConfig, HostError> {
    if let Some(cfg) = store::load_config(host).await? {
        return Ok(cfg);
    }
    if let Some(cfg) = try_gh_cli_discover(host).await {
        return Ok(cfg);
    }
    Err(HostError::new(
        "github_unconfigured",
        "GitHub is not connected. Sign in with gh CLI or configure a GitHub App / token.",
    ))
}

async fn send_request<H: Host>(
    host: &H,
    cfg: &GithubConfig,
    method: &str,
    path: &str,
    body: Option<&Value>,
) -> Result<(String, HttpResponse), HostError> {
    let base = cfg
        .api_base
        .as_deref()
        .filter(|value| !value.is_empty())
        .unwrap_or(DEFAULT_API_BASE)
        .trim_end_matches('/');
    let url = if path.starts_with("http://") || path.starts_with("https://") {
        path.to_owned()
    } else {
        format!("{base}/{}", path.trim_start_matches('/'))
    };
    let mut headers = BTreeMap::new();
    headers.insert("authorization".to_owned(), format!("Bearer {}", cfg.token));
    headers.insert("accept".to_owned(), ACCEPT_HEADER.to_owned());
    headers.insert("x-github-api-version".to_owned(), API_VERSION.to_owned());
    headers.insert("user-agent".to_owned(), USER_AGENT.to_owned());
    let serialized = match body {
        Some(value) => {
            headers.insert("content-type".to_owned(), "application/json".to_owned());
            Some(
                serde_json::to_string(value)
                    .map_err(|error| HostError::new("serialize", error.to_string()))?,
            )
        }
        None => None,
    };
    let req = HttpRequest {
        method: method.to_owned(),
        url: url.clone(),
        headers,
        body: serialized,
    };
    let resp: HttpResponse = call_json(host, services::HTTP, "request", &req).await?;
    Ok((url, resp))
}

pub(crate) async fn request_json<H: Host>(
    host: &H,
    cfg: &GithubConfig,
    method: &str,
    path: &str,
    body: Option<&Value>,
) -> Result<Value, HostError> {
    let (url, resp) = send_request(host, cfg, method, path, body).await?;
    parse_github_response(&url, &resp)
}

pub(crate) async fn request_json_opt<H: Host>(
    host: &H,
    cfg: &GithubConfig,
    method: &str,
    path: &str,
    body: Option<&Value>,
) -> Result<Option<Value>, HostError> {
    let (url, resp) = send_request(host, cfg, method, path, body).await?;
    if resp.status == 404 {
        return Ok(None);
    }
    parse_github_response(&url, &resp).map(Some)
}

fn parse_github_response(url: &str, resp: &HttpResponse) -> Result<Value, HostError> {
    if resp.status >= 400 {
        let detail = serde_json::from_str::<Value>(&resp.body)
            .ok()
            .and_then(|val| {
                val.get("message")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| resp.body.chars().take(240).collect());
        return Err(HostError::new(
            "github_http_error",
            format!("GitHub API {url} returned {}: {detail}", resp.status),
        ));
    }
    if resp.body.trim().is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_str(&resp.body)
        .map_err(|error| HostError::new("github_decode", error.to_string()))
}

async fn try_gh_cli_discover<H: Host>(host: &H) -> Option<GithubConfig> {
    let req = ShellRunReq {
        cwd: ".".to_owned(),
        command: "gh auth token".to_owned(),
        timeout_ms: Some(4_000),
        session_id: None,
        stdin: None,
    };
    let res: ShellRunRes = call_json(host, services::SHELL_LOCAL, "run", &req)
        .await
        .ok()?;
    if res.exit_code != 0 {
        return None;
    }
    let token = res.stdout.trim().to_owned();
    if token.is_empty() {
        return None;
    }
    let mut cfg = GithubConfig {
        token,
        auth_mode: GithubAuthMode::GhCli,
        account: None,
        app_id: None,
        installation_id: None,
        api_base: None,
    };
    cfg.account = fetch_identity(host, &cfg).await;
    let _ = store::save_config(host, &cfg).await;
    Some(cfg)
}

async fn fetch_identity<H: Host>(host: &H, cfg: &GithubConfig) -> Option<String> {
    if let Ok(user) = request_json(host, cfg, "GET", "/user", None).await
        && let Some(login) = user.get("login").and_then(Value::as_str)
    {
        return Some(login.to_owned());
    }
    cfg.app_id
        .as_deref()
        .map(|id| format!("github-app:{id}"))
}

pub(crate) fn status_from_config(cfg: Option<&GithubConfig>) -> GithubStatusRes {
    match cfg {
        Some(config) => GithubStatusRes {
            connected: true,
            account: config.account.clone(),
            auth_mode: Some(config.auth_mode),
            app_id: config.app_id.clone(),
            installation_id: config.installation_id.clone(),
            api_base: config
                .api_base
                .clone()
                .unwrap_or_else(|| DEFAULT_API_BASE.to_owned()),
        },
        None => GithubStatusRes {
            connected: false,
            account: None,
            auth_mode: None,
            app_id: None,
            installation_id: None,
            api_base: DEFAULT_API_BASE.to_owned(),
        },
    }
}

async fn register_account<H: Host>(host: &H, status: &GithubStatusRes) {
    let detail = match status.auth_mode {
        Some(GithubAuthMode::AppInstallation) => Some("GitHub App".to_owned()),
        Some(GithubAuthMode::GhCli) => Some("GitHub CLI".to_owned()),
        Some(GithubAuthMode::Token) => Some("GitHub Token".to_owned()),
        None => None,
    };
    let req = RegisterAccountReq {
        provider: AccountProvider {
            id: "github".to_owned(),
            plugin_id: ID.to_owned(),
            service: services::GITHUB.to_owned(),
            label: "GitHub".to_owned(),
            icon: "git-branch".to_owned(),
            status: if status.connected {
                AccountStatus::SignedIn
            } else {
                AccountStatus::SignedOut
            },
            identity: status.account.clone(),
            detail,
            sign_in_action: Some("sign_in".to_owned()),
            sign_out_action: Some("sign_out".to_owned()),
        },
    };
    let _ = call_void(host, services::ACCOUNTS, "register", &req).await;
}

async fn emit_updated<H: Host>(host: &H, status: &GithubStatusRes) {
    let payload = json!({
        "connected": status.connected,
        "account": &status.account,
    });
    let _ = host.emit(topics::GITHUB_UPDATED, payload.clone()).await;
    let _ = host.emit(topics::UI_UPDATED, payload).await;
}
