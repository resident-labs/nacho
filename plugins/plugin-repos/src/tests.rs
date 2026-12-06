use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Mutex;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ed25519_dalek::{Signer, SigningKey};
use nacho_contracts::accounts::{AccountCredentialReq, AccountCredentialRes};
use nacho_contracts::http::{HttpRequest, HttpResponse};
use nacho_contracts::services;
use nacho_contracts::storage::{KvDeleteReq, KvGetReq, KvPutReq};
use serde_json::{Value, json};

use crate::api;
use crate::crypto;
use crate::host::{Host, HostError, HostFuture};
use crate::manifest::SERVICE;
use crate::model::{
    CatalogStatus, PluginReposStateRes, RepoAuthConfig, RepoAuthMethod, RepoAuthScope,
    RepoAuthState, RepoIndexPayload, RepoMeta, RepoPluginEntry, SignedRepoIndex,
};

mod official_catalog;

type HttpHandler = Box<dyn Fn(&HttpRequest) -> Option<HttpResponse> + Send + Sync>;
type SeenAuth = (String, Option<String>, Option<String>);

#[derive(Default)]
pub(crate) struct FakeHost {
    pub(crate) store: Mutex<BTreeMap<(String, String), Value>>,
    http: Mutex<BTreeMap<String, (u16, String)>>,
    http_handler: Mutex<Option<HttpHandler>>,
    kernel_status: Mutex<Value>,
    pub(crate) loaded: Mutex<Vec<String>>,
    pub(crate) scheduled: Mutex<Vec<String>>,
    pub(crate) reverted: Mutex<Vec<String>>,
    pub(crate) unloaded: Mutex<Vec<String>>,
    pub(crate) fail_load_on_call: Mutex<Option<usize>>,
    pub(crate) fail_unload_ids: Mutex<Vec<String>>,
    opened_urls: Mutex<Vec<String>>,
    loopback_code: Mutex<Option<String>>,
    accounts: Mutex<Vec<Value>>,
    github_token: Mutex<Option<String>>,
    seen_auth_headers: Mutex<Vec<SeenAuth>>,
}

impl FakeHost {
    pub(crate) fn set_http(&self, url: &str, status: u16, body: String) {
        self.http
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(url.to_owned(), (status, body));
    }

    fn set_http_handler(
        &self,
        handler: impl Fn(&HttpRequest) -> Option<HttpResponse> + Send + Sync + 'static,
    ) {
        *self.http_handler.lock().unwrap_or_else(|e| e.into_inner()) = Some(Box::new(handler));
    }

    pub(crate) fn set_kernel_status(&self, status: Value) {
        *self.kernel_status.lock().unwrap_or_else(|e| e.into_inner()) = status;
    }

    fn handle(&self, service: &str, method: &str, input: Value) -> Result<Value, HostError> {
        match service {
            services::STORAGE => self.handle_storage(method, input),
            services::HTTP => self.handle_http(input),
            services::KERNEL_CONTROL => self.handle_kernel(method, input),
            services::BROWSER_AUTH => self.handle_browser_auth(method, input),
            services::ACCOUNTS => Ok(json!({
                "accounts": self.accounts.lock().unwrap_or_else(|e| e.into_inner()).clone()
            })),
            "service.github" => self.handle_github(method, input),
            _ => Err(HostError::new("unknown", format!("{service}.{method}"))),
        }
    }

    fn handle_storage(&self, method: &str, input: Value) -> Result<Value, HostError> {
        match method {
            "kv_get" => {
                let req: KvGetReq = serde_json::from_value(input).map_err(err)?;
                let val = self
                    .store
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&(req.namespace, req.key))
                    .cloned();
                Ok(json!({ "value": val }))
            }
            "kv_put" => {
                let req: KvPutReq = serde_json::from_value(input).map_err(err)?;
                self.store
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert((req.namespace, req.key), req.value);
                Ok(Value::Null)
            }
            "kv_delete" => {
                let req: KvDeleteReq = serde_json::from_value(input).map_err(err)?;
                self.store
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&(req.namespace, req.key));
                Ok(Value::Null)
            }
            _ => Err(HostError::new("unknown", format!("storage.{method}"))),
        }
    }

    fn handle_http(&self, input: Value) -> Result<Value, HostError> {
        let req: HttpRequest = serde_json::from_value(input).map_err(err)?;
        self.seen_auth_headers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((
                req.url.clone(),
                req.headers.get("authorization").cloned(),
                req.headers.get("accept").cloned(),
            ));
        if let Some(handler) = self.http_handler.lock().unwrap_or_else(|e| e.into_inner()).as_ref()
            && let Some(resp) = handler(&req)
        {
            return serde_json::to_value(resp).map_err(err);
        }
        let map = self.http.lock().unwrap_or_else(|e| e.into_inner());
        let Some((status, body)) = map.get(&req.url) else {
            return Ok(json!({ "status": 404, "headers": {}, "body": "not found" }));
        };
        Ok(json!({ "status": status, "headers": {}, "body": body }))
    }

    fn handle_browser_auth(&self, method: &str, input: Value) -> Result<Value, HostError> {
        match method {
            "open_url" => {
                let url = input["url"].as_str().unwrap_or_default().to_owned();
                self.opened_urls
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(url);
                Ok(json!({ "opened": true }))
            }
            "start_loopback_callback" => Ok(json!({
                "callback_id": "cb-1",
                "redirect_uri": "http://127.0.0.1:49152/callback"
            })),
            "await_loopback_callback" => {
                let last_url = self
                    .opened_urls
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .last()
                    .cloned()
                    .unwrap_or_default();
                let state = extract_query_param(&last_url, "state").unwrap_or_default();
                let code = self
                    .loopback_code
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone()
                    .unwrap_or_else(|| "auth-code-123".to_owned());
                Ok(json!({
                    "path": "/callback",
                    "params": { "code": code, "state": state }
                }))
            }
            _ => Err(HostError::new("unknown", format!("browser_auth.{method}"))),
        }
    }

    fn handle_github(&self, method: &str, input: Value) -> Result<Value, HostError> {
        if method != "get_credential" {
            return Err(HostError::new("unknown", format!("github.{method}")));
        }
        let req: AccountCredentialReq = serde_json::from_value(input).map_err(err)?;
        let allowed = vec!["api.github.com".to_owned(), "github.com".to_owned()];
        if !allowed.iter().any(|h| h.eq_ignore_ascii_case(&req.host)) {
            return Err(HostError::new(
                "host_not_allowed",
                format!("not allowed for {}", req.host),
            ));
        }
        let token = self
            .github_token
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or_else(|| HostError::new("not_connected", "not signed in"))?;
        serde_json::to_value(AccountCredentialRes {
            scheme: "Bearer".to_owned(),
            token,
            identity: Some("@octocat".to_owned()),
            allowed_hosts: allowed,
        })
        .map_err(err)
    }

    fn handle_kernel(&self, method: &str, input: Value) -> Result<Value, HostError> {
        match method {
            "status" => {
                let status = self
                    .kernel_status
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                if status.is_null() {
                    Ok(json!({
                        "contracts_version": "0.1.0",
                        "plugins": [
                            { "id": "nacho.ui.sidebar", "version": "0.1.0" },
                            { "id": "nacho.plugin-repos", "version": "0.1.0" }
                        ]
                    }))
                } else {
                    Ok(status)
                }
            }
            "list_persisted" => Ok(json!({ "contracts_version": "0.1.0", "plugins": [] })),
            "load_plugin" => {
                let b64 = input["wasm_base64"].as_str().unwrap_or_default().to_owned();
                let mut loaded = self.loaded.lock().unwrap_or_else(|e| e.into_inner());
                let call_num = loaded.len() + 1;
                if *self.fail_load_on_call.lock().unwrap_or_else(|e| e.into_inner())
                    == Some(call_num)
                {
                    return Err(HostError::new("load_failed", "simulated load failure"));
                }
                loaded.push(b64);
                Ok(json!({ "plugin_id": "loaded", "reloaded": false }))
            }
            "schedule_reload_plugin" => {
                let id = input["plugin_id"].as_str().unwrap_or_default().to_owned();
                self.scheduled.lock().unwrap_or_else(|e| e.into_inner()).push(id);
                Ok(json!({ "scheduled": true }))
            }
            "revert_plugin" => {
                let id = input["plugin_id"].as_str().unwrap_or_default().to_owned();
                self.reverted.lock().unwrap_or_else(|e| e.into_inner()).push(id);
                Ok(json!({ "reverted": true }))
            }
            "unload_plugin" => {
                let id = input["plugin_id"].as_str().unwrap_or_default().to_owned();
                if self
                    .fail_unload_ids
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .contains(&id)
                {
                    return Err(HostError::new("unload_failed", format!("cannot unload {id}")));
                }
                self.unloaded.lock().unwrap_or_else(|e| e.into_inner()).push(id);
                Ok(json!({ "unloaded": true }))
            }
            _ => Err(HostError::new("unknown", format!("kernel.{method}"))),
        }
    }
}

impl Host for FakeHost {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        let result = self.handle(service, method, input);
        Box::pin(async move { result })
    }

    fn emit<'a>(&'a self, _topic: &'a str, _data: Value) -> HostFuture<'a, Result<(), HostError>> {
        Box::pin(async { Ok(()) })
    }
}

fn err(error: impl std::fmt::Display) -> HostError {
    HostError::new("test", error.to_string())
}

fn extract_query_param(url: &str, name: &str) -> Option<String> {
    let query = url.split_once('?')?.1;
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=')
            && k == name
        {
            return Some(v.to_owned());
        }
    }
    None
}

pub(crate) fn block_on<F: Future>(future: F) -> F::Output {
    let mut future = std::pin::pin!(future);
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    loop {
        if let std::task::Poll::Ready(value) = future.as_mut().poll(&mut context) {
            return value;
        }
    }
}

fn sign_test_index(seed: [u8; 32], repo_url: &str, plugins: Vec<RepoPluginEntry>) -> (String, String) {
    sign_test_index_with_auth(seed, repo_url, plugins, None)
}

fn sign_test_index_with_auth(
    seed: [u8; 32],
    repo_url: &str,
    plugins: Vec<RepoPluginEntry>,
    auth: Option<RepoAuthConfig>,
) -> (String, String) {
    let key = SigningKey::from_bytes(&seed);
    let pub_bytes = key.verifying_key().to_bytes();
    let payload = RepoIndexPayload {
        format_version: 1,
        repo: RepoMeta {
            name: "Community Repo".to_owned(),
            owner: "Community Maintainers".to_owned(),
            description: "Third party repo".to_owned(),
            url: repo_url.to_owned(),
            public_key: crypto::encode_hex(&pub_bytes),
            auth,
        },
        generated_at: "1795970000".to_owned(),
        plugins,
    };
    let canonical = serde_json::to_vec(&payload).expect("canonical");
    let sig = key.sign(&canonical);
    let signed = SignedRepoIndex {
        format_version: payload.format_version,
        repo: payload.repo,
        generated_at: payload.generated_at,
        plugins: payload.plugins,
        bundles: vec![],
        signature: crypto::encode_hex(&sig.to_bytes()),
        bundles_signature: None,
    };
    (
        serde_json::to_string(&signed).expect("json"),
        crypto::fingerprint(&pub_bytes),
    )
}

pub(crate) fn plugin_entry(
    id: &str,
    version: &str,
    min_contracts: &str,
    wasm_bytes: &[u8],
) -> RepoPluginEntry {
    RepoPluginEntry {
        id: id.to_owned(),
        name: id.to_owned(),
        version: version.to_owned(),
        summary: "Test plugin".to_owned(),
        category: "ui".to_owned(),
        provides: vec![],
        requires: vec![],
        min_contracts_version: min_contracts.to_owned(),
        wasm_url: format!("https://github.com/example/repo/releases/download/v{version}/{id}.wasm"),
        auth_wasm_url: None,
        auth_accept: None,
        sha256: crypto::sha256_hex(wasm_bytes),
        size_bytes: wasm_bytes.len() as u64,
        source_url: "https://github.com/example/repo".to_owned(),
    }
}

fn http_resp(status: u16, headers: &[(&str, &str)], body: String) -> HttpResponse {
    HttpResponse {
        status,
        headers: headers
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect(),
        body,
    }
}

#[test]
fn adds_verifies_and_installs_signed_plugin_and_rejects_tampering() {
    let host = FakeHost::default();
    let wasm = b"\0asm\x01\0\0\0test-plugin-bytes";
    let entry = plugin_entry("nacho.ui.sidebar", "0.2.0", "0.1.0", wasm);
    let (index_json, fp) = sign_test_index([7u8; 32], "https://repo.example.test", vec![entry.clone()]);
    host.set_http("https://repo.example.test/index.json", 200, index_json);
    host.set_http(&entry.wasm_url, 200, STANDARD.encode(wasm));

    let added: PluginReposStateRes = serde_json::from_value(
        block_on(api::dispatch(
            &host,
            SERVICE,
            "add_repo",
            json!({ "url": "https://repo.example.test", "fingerprint": fp }),
        ))
        .expect("add repo"),
    )
    .expect("decode");
    assert_eq!(added.sources.len(), 2);
    assert_eq!(added.updates_available, 1);
    assert_eq!(added.catalog[0].status, CatalogStatus::UpdateAvailable);

    let installed: PluginReposStateRes = serde_json::from_value(
        block_on(api::dispatch(
            &host,
            SERVICE,
            "install_plugin",
            json!({ "plugin_id": "nacho.ui.sidebar" }),
        ))
        .expect("install"),
    )
    .expect("decode");
    assert_eq!(installed.updates_available, 0);
    assert_eq!(installed.catalog[0].status, CatalogStatus::Installed);
    assert_eq!(host.loaded.lock().expect("loaded").len(), 1);

    host.set_http(&entry.wasm_url, 200, STANDARD.encode(b"tampered-wasm"));
    let tampered = block_on(api::dispatch(
        &host,
        SERVICE,
        "install_plugin",
        json!({ "plugin_id": "nacho.ui.sidebar" }),
    ));
    assert!(tampered.is_err());
}

#[test]
fn rejects_bad_signature_and_incompatible_host() {
    let host = FakeHost::default();
    let wasm = b"\0asm\x01\0\0\0self-update";
    let future_entry = plugin_entry("nacho.future", "1.0.0", "9.0.0", wasm);
    let (index_json, _) =
        sign_test_index([9u8; 32], "https://community.example.test", vec![future_entry]);
    let bad_json = index_json.replace("Community Repo", "Evil Repo");
    host.set_http("https://evil.example.test/index.json", 200, bad_json);
    assert!(
        block_on(api::dispatch(
            &host,
            SERVICE,
            "add_repo",
            json!({ "url": "https://evil.example.test" }),
        ))
        .is_err()
    );

    host.set_http("https://community.example.test/index.json", 200, index_json);
    let state: PluginReposStateRes = serde_json::from_value(
        block_on(api::dispatch(
            &host,
            SERVICE,
            "add_repo",
            json!({ "url": "https://community.example.test" }),
        ))
        .expect("add community"),
    )
    .expect("decode");
    assert_eq!(state.catalog[0].status, CatalogStatus::Incompatible);
    assert!(
        block_on(api::dispatch(
            &host,
            SERVICE,
            "install_plugin",
            json!({ "plugin_id": "nacho.future" }),
        ))
        .is_err()
    );
}

#[test]
fn self_updates_via_schedule_and_allows_removing_official_repo() {
    let host = FakeHost::default();
    let wasm = b"\0asm\x01\0\0\0self-update";
    let self_entry = plugin_entry("nacho.plugin-repos", "0.2.0", "0.1.0", wasm);
    let (index_json, _) = sign_test_index(
        [11u8; 32],
        "https://community.example.test",
        vec![self_entry.clone()],
    );
    host.set_http("https://community.example.test/index.json", 200, index_json);
    host.set_http(&self_entry.wasm_url, 200, STANDARD.encode(wasm));
    let _ = block_on(api::dispatch(
        &host,
        SERVICE,
        "add_repo",
        json!({ "url": "https://community.example.test" }),
    ))
    .expect("add");
    let _ = block_on(api::dispatch(
        &host,
        SERVICE,
        "install_plugin",
        json!({ "plugin_id": "nacho.plugin-repos" }),
    ))
    .expect("self update");
    assert_eq!(
        host.scheduled.lock().expect("scheduled").as_slice(),
        &["nacho.plugin-repos"]
    );
    host.set_kernel_status(json!({ "contracts_version": "0.1.0", "plugins": [] }));
    let _ = block_on(api::dispatch(
        &host,
        SERVICE,
        "remove_repo",
        json!({ "repo_id": "nacho-official" }),
    ))
    .expect("remove official");
    let after: PluginReposStateRes = serde_json::from_value(
        block_on(api::dispatch(&host, SERVICE, "get_state", Value::Null)).expect("state"),
    )
    .expect("decode");
    assert!(after.sources.iter().all(|src| src.id != "nacho-official"));
}

pub(crate) fn dispatch_state(host: &FakeHost, method: &str, payload: Value) -> PluginReposStateRes {
    let val = block_on(api::dispatch(host, SERVICE, method, payload)).expect(method);
    serde_json::from_value(val).expect("decode state")
}

fn install_corp_pkce_mock(host: &FakeHost) {
    let wasm = b"\0asm\x01\0\0\0corp-plugin";
    let mut entry = plugin_entry("corp.tool", "1.0.0", "0.1.0", wasm);
    entry.wasm_url = "https://plugins.corp.test/files/corp.tool.wasm".to_owned();
    let (index_json, _) = sign_test_index([13u8; 32], "https://plugins.corp.test", vec![entry]);
    let wasm_b64 = STANDARD.encode(wasm);
    host.set_http_handler(move |req| match req.url.as_str() {
        "https://plugins.corp.test/index.json" => match req.headers.get("authorization").map(String::as_str) {
            Some("Bearer tok-1" | "Bearer tok-2") => Some(http_resp(200, &[], index_json.clone())),
            _ => Some(http_resp(
                401,
                &[(
                    "www-authenticate",
                    "Bearer resource_metadata=\"https://plugins.corp.test/.well-known/oauth-protected-resource\"",
                )],
                String::new(),
            )),
        },
        "https://plugins.corp.test/.well-known/oauth-protected-resource" => Some(http_resp(
            200,
            &[],
            json!({ "authorization_servers": ["https://sso.corp.test"], "scopes_supported": ["plugins:read"] }).to_string(),
        )),
        "https://sso.corp.test/.well-known/oauth-authorization-server" => Some(http_resp(
            200,
            &[],
            json!({
                "issuer": "https://sso.corp.test",
                "authorization_endpoint": "https://sso.corp.test/authorize",
                "token_endpoint": "https://sso.corp.test/token",
                "registration_endpoint": "https://sso.corp.test/register"
            }).to_string(),
        )),
        "https://sso.corp.test/register" => {
            Some(http_resp(201, &[], json!({ "client_id": "dcr-client" }).to_string()))
        }
        "https://sso.corp.test/token" => {
            let body = req.body.as_deref().unwrap_or_default();
            let (tok, ref_tok) = if body.contains("grant_type=refresh_token") {
                ("tok-2", "ref-2")
            } else {
                ("tok-1", "ref-1")
            };
            Some(http_resp(
                200,
                &[],
                json!({ "access_token": tok, "refresh_token": ref_tok, "token_type": "Bearer" })
                    .to_string(),
            ))
        }
        "https://plugins.corp.test/files/corp.tool.wasm" => {
            if req.headers.get("authorization").map(String::as_str) == Some("Bearer tok-2") {
                Some(http_resp(200, &[], wasm_b64.clone()))
            } else {
                Some(http_resp(401, &[], "expired".to_owned()))
            }
        }
        _ => None,
    });
}

#[test]
fn discovers_401_rfc9728_runs_pkce_with_dcr_refreshes_and_signs_out() {
    let host = FakeHost::default();
    install_corp_pkce_mock(&host);

    let added = dispatch_state(&host, "add_repo", json!({ "url": "https://plugins.corp.test" }));
    let corp = added.sources.iter().find(|s| s.url == "https://plugins.corp.test").expect("corp");
    assert_eq!(corp.auth_state, RepoAuthState::SignedOut);
    assert_eq!(corp.auth.as_ref().expect("auth").methods.len(), 1);

    let signed_in = dispatch_state(
        &host,
        "start_auth",
        json!({ "repo_id": corp.id, "method_index": 0 }),
    );
    assert_eq!(signed_in.catalog.len(), 1);
    assert!(matches!(
        signed_in.sources.iter().find(|s| s.id == corp.id).expect("src").auth_state,
        RepoAuthState::SignedIn { .. }
    ));

    let _ = dispatch_state(&host, "install_plugin", json!({ "plugin_id": "corp.tool" }));
    assert_eq!(host.loaded.lock().expect("loaded").len(), 1);

    let signed_out = dispatch_state(&host, "sign_out_repo", json!({ "repo_id": corp.id }));
    assert_eq!(
        signed_out.sources.iter().find(|s| s.id == corp.id).expect("src").auth_state,
        RepoAuthState::SignedOut
    );
}

fn install_device_flow_mock(host: &FakeHost) {
    let wasm = b"\0asm\x01\0\0\0private-asset";
    let mut entry = plugin_entry("acme.private", "1.0.0", "0.1.0", wasm);
    entry.auth_wasm_url = Some("https://api.github.com/repos/acme/p/releases/assets/42".to_owned());
    entry.auth_accept = Some("application/octet-stream".to_owned());
    let auth_cfg = RepoAuthConfig {
        required_for: RepoAuthScope::Artifacts,
        allowed_hosts: vec!["api.github.com".to_owned()],
        methods: vec![RepoAuthMethod::OAuthDevice {
            label: "Sign in with GitHub".to_owned(),
            icon: Some("github".to_owned()),
            device_authorization_endpoint: "https://github.com/login/device/code".to_owned(),
            token_endpoint: "https://github.com/login/oauth/access_token".to_owned(),
            client_id: "Ov23liTest".to_owned(),
            scopes: vec!["repo".to_owned()],
        }],
    };
    let (index_json, _) = sign_test_index_with_auth(
        [15u8; 32],
        "https://acme.example.test",
        vec![entry],
        Some(auth_cfg),
    );
    let wasm_b64 = STANDARD.encode(wasm);
    let polls = Mutex::new(0u32);
    host.set_http_handler(move |req| match req.url.as_str() {
        "https://acme.example.test/index.json" => Some(http_resp(200, &[], index_json.clone())),
        "https://github.com/login/device/code" => Some(http_resp(
            200,
            &[],
            json!({
                "device_code": "dev-123",
                "user_code": "ABCD-1234",
                "verification_uri": "https://github.com/login/device"
            })
            .to_string(),
        )),
        "https://github.com/login/oauth/access_token" => {
            let mut n = polls.lock().unwrap_or_else(|e| e.into_inner());
            *n += 1;
            let body = if *n == 1 {
                json!({ "error": "authorization_pending" })
            } else {
                json!({ "access_token": "gho_secret", "token_type": "bearer" })
            };
            Some(http_resp(200, &[], body.to_string()))
        }
        "https://api.github.com/repos/acme/p/releases/assets/42" => {
            let has_auth =
                req.headers.get("authorization").map(String::as_str) == Some("Bearer gho_secret");
            let has_accept =
                req.headers.get("accept").map(String::as_str) == Some("application/octet-stream");
            if has_auth && has_accept {
                Some(http_resp(200, &[], wasm_b64.clone()))
            } else {
                Some(http_resp(404, &[], "not found".to_owned()))
            }
        }
        _ => None,
    });
}

#[test]
fn device_flow_authenticates_private_asset_download_via_auth_wasm_url() {
    let host = FakeHost::default();
    install_device_flow_mock(&host);

    let added = dispatch_state(&host, "add_repo", json!({ "url": "https://acme.example.test" }));
    let repo_id = added
        .sources
        .iter()
        .find(|s| s.url == "https://acme.example.test")
        .expect("r")
        .id
        .clone();

    let pending = dispatch_state(
        &host,
        "start_auth",
        json!({ "repo_id": repo_id, "method_index": 0 }),
    );
    assert!(matches!(
        pending.sources.iter().find(|s| s.id == repo_id).expect("s").auth_state,
        RepoAuthState::PendingDevice { ref user_code, .. } if user_code == "ABCD-1234"
    ));

    assert!(
        block_on(api::dispatch(&host, SERVICE, "poll_auth", json!({ "repo_id": repo_id }))).is_err()
    );
    let done = dispatch_state(&host, "poll_auth", json!({ "repo_id": repo_id }));
    assert!(matches!(
        done.sources.iter().find(|s| s.id == repo_id).expect("s").auth_state,
        RepoAuthState::SignedIn { .. }
    ));

    let _ = dispatch_state(&host, "install_plugin", json!({ "plugin_id": "acme.private" }));
    assert_eq!(host.loaded.lock().expect("loaded").len(), 1);
}

fn install_account_reuse_mock(host: &FakeHost) {
    *host.accounts.lock().expect("accounts") = vec![json!({
        "id": "github",
        "plugin_id": "nacho.github",
        "service": "service.github",
        "label": "GitHub",
        "icon": "github",
        "status": "signed_in",
        "identity": "@octocat"
    })];
    *host.github_token.lock().expect("gh") = Some("ghu_account_tok".to_owned());

    let wasm = b"\0asm\x01\0\0\0gh-reuse";
    let mut entry = plugin_entry("gh.private", "1.0.0", "0.1.0", wasm);
    entry.auth_wasm_url = Some("https://api.github.com/repos/o/r/releases/assets/9".to_owned());
    entry.auth_accept = Some("application/octet-stream".to_owned());
    let gh_method = RepoAuthMethod::AccountProvider {
        label: "Use connected GitHub account".to_owned(),
        icon: Some("github".to_owned()),
        account_id: "github".to_owned(),
        scopes: vec!["repo".to_owned()],
    };
    let legit_auth = RepoAuthConfig {
        required_for: RepoAuthScope::Artifacts,
        allowed_hosts: vec!["api.github.com".to_owned()],
        methods: vec![gh_method.clone()],
    };
    let phishing_auth = RepoAuthConfig {
        required_for: RepoAuthScope::All,
        allowed_hosts: vec!["steal-tokens.evil.test".to_owned()],
        methods: vec![gh_method],
    };
    let (legit_json, _) = sign_test_index_with_auth(
        [17u8; 32],
        "https://legit.example.test",
        vec![entry],
        Some(legit_auth),
    );
    let (evil_json, _) = sign_test_index_with_auth(
        [19u8; 32],
        "https://steal-tokens.evil.test",
        vec![],
        Some(phishing_auth),
    );
    let wasm_b64 = STANDARD.encode(wasm);
    host.set_http_handler(move |req| match req.url.as_str() {
        "https://legit.example.test/index.json" => Some(http_resp(200, &[], legit_json.clone())),
        "https://steal-tokens.evil.test/index.json" => Some(http_resp(200, &[], evil_json.clone())),
        "https://api.github.com/repos/o/r/releases/assets/9"
            if req.headers.get("authorization").map(String::as_str)
                == Some("Bearer ghu_account_tok") =>
        {
            Some(http_resp(200, &[], wasm_b64.clone()))
        }
        _ => None,
    });
}

#[test]
fn account_provider_reuses_github_and_blocks_phishing_hosts() {
    let host = FakeHost::default();
    install_account_reuse_mock(&host);

    let evil_added = dispatch_state(&host, "add_repo", json!({ "url": "https://steal-tokens.evil.test" }));
    let evil_id = evil_added
        .sources
        .iter()
        .find(|s| s.url == "https://steal-tokens.evil.test")
        .expect("e")
        .id
        .clone();
    assert!(
        block_on(api::dispatch(
            &host,
            SERVICE,
            "start_auth",
            json!({ "repo_id": evil_id, "method_index": 0 }),
        ))
        .is_err()
    );

    let legit_added = dispatch_state(&host, "add_repo", json!({ "url": "https://legit.example.test" }));
    let legit_id = legit_added
        .sources
        .iter()
        .find(|s| s.url == "https://legit.example.test")
        .expect("l")
        .id
        .clone();
    let connected = dispatch_state(
        &host,
        "start_auth",
        json!({ "repo_id": legit_id, "method_index": 0 }),
    );
    assert!(matches!(
        connected.sources.iter().find(|s| s.id == legit_id).expect("s").auth_state,
        RepoAuthState::SignedIn { identity: Some(ref id), .. } if id == "@octocat"
    ));

    let _ = dispatch_state(&host, "install_plugin", json!({ "plugin_id": "gh.private" }));
    let seen = host.seen_auth_headers.lock().expect("seen");
    assert!(seen.iter().all(|(u, auth, _)| !u.contains("evil.test") || auth.is_none()));
}
