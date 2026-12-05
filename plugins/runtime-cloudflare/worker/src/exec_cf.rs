use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;

use js_sys::{Array, Object, Reflect};
use nacho_contracts::exec::{ExecBackendHint, ExecRequest, ExecResult};
use nacho_contracts::services;
use nacho_kernel::{BoxFuture, Context, KernelError, Manifest, Payload, PluginInstance};
use serde::Serialize;
use wasm_bindgen::JsValue;
use worker::{Env, Headers, Method, Request, RequestInit};

use crate::container_cf::{
    self, CONTAINER_BACKEND, ExecContext, await_js, call_js, is_available, js_message,
    lookup_binding,
};
use crate::shell;
use crate::stream_cf::StreamHub;

const PLUGIN_ID: &str = "nacho.cf.exec";
const VERSION: &str = "0.2.0";
const LOADER_BINDING: &str = "LOADER";
const ISOLATE_BACKEND: &str = "cf-isolate";
const COMPATIBILITY_DATE: &str = "2026-11-01";
const MAIN_MODULE: &str = "nacho-exec.js";
const USER_MODULE: &str = "user-code.js";
const EXEC_URL: &str = "https://nacho.internal/exec";

const ISOLATE_MAIN_JS: &str = r#"import runUser from "./user-code.js";
export default {
  async fetch(request) {
    const body = await request.json();
    const files = Object.assign({}, body.files || {});
    const stdout = [];
    const stderr = [];
    const fileChanges = {};
    const deletedFiles = [];
    const capture = (sink) => (...items) => sink.push(items.map((item) => String(item)).join(" "));
    const outConsole = { log: capture(stdout), info: capture(stdout), error: capture(stderr), warn: capture(stderr) };
    const fs = {
      read: (path) => files[path] ?? "",
      exists: (path) => Object.prototype.hasOwnProperty.call(files, path),
      write: (path, content) => {
        const text = String(content);
        files[path] = text;
        fileChanges[path] = text;
      },
      remove: (path) => {
        delete files[path];
        delete fileChanges[path];
        deletedFiles.push(path);
      },
      list: (prefix = "") => Object.keys(files).filter((k) => !prefix || k.startsWith(prefix)).sort(),
    };
    let exitCode = 0;
    try {
      const value = await runUser(fs, files, outConsole);
      if (value !== undefined) stdout.push(String(value));
    } catch (error) {
      exitCode = 1;
      stderr.push(String(error && error.stack ? error.stack : error));
    }
    return Response.json({
      stdout: stdout.join("\n"),
      stderr: stderr.join("\n"),
      exit_code: exitCode,
      file_changes: fileChanges,
      deleted_files: deletedFiles,
      backend_used: "cf-isolate",
    });
  },
};
"#;

#[derive(Default)]
struct SessionShellCtx {
    cwd: String,
    env: BTreeMap<String, String>,
    pending_deletes: BTreeSet<String>,
    synced_hashes: BTreeMap<String, u64>,
}

pub struct CfExecRouterPlugin {
    env: Env,
    hub: StreamHub,
    sessions: Mutex<BTreeMap<String, SessionShellCtx>>,
}

#[derive(Serialize)]
struct IsolateBody<'a> {
    files: &'a BTreeMap<String, String>,
}

fn json_failure(error: serde_json::Error) -> KernelError {
    KernelError::Serialization(error.to_string())
}

fn plugin_err(code: &str, message: impl Into<String>) -> KernelError {
    KernelError::plugin(code, message.into())
}

fn set(target: &Object, name: &str, value: &JsValue) -> Result<(), KernelError> {
    Reflect::set(target, &JsValue::from_str(name), value)
        .map_err(|e| plugin_err("exec_javascript", js_message(&e)))?;
    Ok(())
}

fn loader_options(user: &str) -> Result<JsValue, KernelError> {
    let modules = Object::new();
    set(&modules, MAIN_MODULE, &JsValue::from_str(ISOLATE_MAIN_JS))?;
    set(&modules, USER_MODULE, &JsValue::from_str(user))?;
    let options = Object::new();
    set(
        &options,
        "compatibilityDate",
        &JsValue::from_str(COMPATIBILITY_DATE),
    )?;
    set(&options, "mainModule", &JsValue::from_str(MAIN_MODULE))?;
    set(&options, "modules", &modules)?;
    Ok(options.into())
}

fn isolate_post_request(files: &BTreeMap<String, String>) -> Result<Request, KernelError> {
    let body = serde_json::to_string(&IsolateBody { files }).map_err(json_failure)?;
    let headers = Headers::new();
    headers
        .set("content-type", "application/json")
        .map_err(|e| plugin_err("exec_worker", e.to_string()))?;
    let mut init = RequestInit::new();
    init.with_method(Method::Post);
    init.with_headers(headers);
    init.with_body(Some(JsValue::from_str(&body)));
    Request::new_with_init(EXEC_URL, &init).map_err(|e| plugin_err("exec_worker", e.to_string()))
}

fn parse_result(text: &str, backend: &str) -> Result<ExecResult, KernelError> {
    let mut value: serde_json::Value = serde_json::from_str(text).map_err(json_failure)?;
    if let Some(object) = value.as_object_mut() {
        object.insert(
            "backend_used".to_owned(),
            serde_json::Value::String(backend.to_owned()),
        );
    }
    serde_json::from_value(value).map_err(json_failure)
}

fn is_shell(language: &str) -> bool {
    matches!(
        language.trim().to_ascii_lowercase().as_str(),
        "shell" | "sh" | "bash" | "zsh"
    )
}

fn is_javascript(language: &str) -> bool {
    matches!(
        language.trim().to_ascii_lowercase().as_str(),
        "" | "js" | "javascript" | "ts" | "typescript" | "nacho-script"
    )
}

fn error_exec_result(stderr: String, backend: &str) -> ExecResult {
    ExecResult {
        stdout: String::new(),
        stderr,
        exit_code: 1,
        file_changes: BTreeMap::new(),
        deleted_files: Vec::new(),
        backend_used: backend.to_owned(),
    }
}

impl CfExecRouterPlugin {
    pub fn new(env: Env, hub: StreamHub) -> Self {
        Self {
            env,
            hub,
            sessions: Mutex::new(BTreeMap::new()),
        }
    }

    pub fn reset_session(&self, session_id: &str) {
        self.sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(session_id);
    }

    fn session_ctx(
        &self,
        session_id: &str,
    ) -> (
        String,
        BTreeMap<String, String>,
        Vec<String>,
        BTreeMap<String, u64>,
    ) {
        let guard = self
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard
            .get(session_id)
            .map(|ctx| {
                (
                    ctx.cwd.clone(),
                    ctx.env.clone(),
                    ctx.pending_deletes.iter().cloned().collect(),
                    ctx.synced_hashes.clone(),
                )
            })
            .unwrap_or_default()
    }

    fn save_session_ctx(&self, session_id: &str, outcome: &shell::ShellRunOutcome) {
        let mut guard = self
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let entry = guard.entry(session_id.to_owned()).or_default();
        entry.cwd = outcome.cwd.clone();
        entry.env = outcome.env.clone();
        for path in outcome.result.file_changes.keys() {
            entry.pending_deletes.remove(path);
        }
        for path in &outcome.result.deleted_files {
            entry.pending_deletes.insert(path.clone());
        }
    }

    fn record_container_sync(
        &self,
        session_id: &str,
        workspace_files: &BTreeMap<String, String>,
        res: &ExecResult,
    ) {
        let mut guard = self
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let entry = guard.entry(session_id.to_owned()).or_default();
        entry.pending_deletes.clear();
        entry.synced_hashes = workspace_files
            .iter()
            .map(|(k, v)| (k.clone(), container_cf::content_hash(v)))
            .collect();
        for (path, content) in &res.file_changes {
            entry
                .synced_hashes
                .insert(path.clone(), container_cf::content_hash(content));
        }
        for path in &res.deleted_files {
            entry.synced_hashes.remove(path);
        }
    }

    pub async fn sync_to_container(
        &self,
        session_id: &str,
        workspace_files: &BTreeMap<String, String>,
    ) -> Result<bool, String> {
        let (_, _, pending_deletes, synced_hashes) = self.session_ctx(session_id);
        let delta = container_cf::dirty_workspace_delta(workspace_files, &synced_hashes);
        let awake =
            container_cf::sync_if_awake(&self.env, session_id, &delta, &pending_deletes).await?;
        if awake && (!delta.is_empty() || !pending_deletes.is_empty()) {
            let mut guard = self
                .sessions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let entry = guard.entry(session_id.to_owned()).or_default();
            for path in &pending_deletes {
                entry.pending_deletes.remove(path);
                entry.synced_hashes.remove(path);
            }
            for (path, content) in &delta {
                entry
                    .synced_hashes
                    .insert(path.clone(), container_cf::content_hash(content));
            }
        }
        Ok(awake)
    }

    async fn run_isolate(&self, req: ExecRequest) -> Result<ExecResult, KernelError> {
        let user = format!(
            "export default async function(fs, files, console) {{\n{}\n}}\n",
            req.code
        );
        let env = JsValue::from(self.env.clone());
        let loader = lookup_binding(&env, LOADER_BINDING)
            .map_err(|e| plugin_err("binding_missing", e))?;
        let options = loader_options(&user)?;
        let worker = match await_js(
            call_js(&loader, "load", &Array::of1(&options))
                .map_err(|e| plugin_err("exec_javascript", e))?,
        )
        .await
        {
            Ok(worker) => worker,
            Err(err) => return Ok(error_exec_result(err, ISOLATE_BACKEND)),
        };
        let entry = await_js(
            call_js(&worker, "getEntrypoint", &Array::new())
                .map_err(|e| plugin_err("exec_javascript", e))?,
        )
        .await
        .map_err(|e| plugin_err("exec_javascript", e))?;
        let request = isolate_post_request(&req.workspace_files)?;
        let request_js = JsValue::from(request.inner().to_owned());
        let response = match await_js(
            call_js(&entry, "fetch", &Array::of1(&request_js))
                .map_err(|e| plugin_err("exec_javascript", e))?,
        )
        .await
        {
            Ok(resp) => resp,
            Err(err) => return Ok(error_exec_result(err, ISOLATE_BACKEND)),
        };
        let text_js = await_js(
            call_js(&response, "text", &Array::new())
                .map_err(|e| plugin_err("exec_response", e))?,
        )
        .await
        .map_err(|e| plugin_err("exec_response", e))?;
        let text = text_js
            .as_string()
            .ok_or_else(|| plugin_err("exec_response", "isolate returned non-text response"))?;
        parse_result(&text, ISOLATE_BACKEND)
    }

    async fn run_container(&self, req: &ExecRequest) -> Result<ExecResult, KernelError> {
        if !is_available(&self.env, &req.session_id).await {
            return Ok(error_exec_result(
                "Linux build container is not enabled on this Cloudflare Worker. Start Docker and run `wrangler deploy` in plugins/runtime-cloudflare/worker (with [[containers]]) to enable on-demand Linux containers, or use Tier 1 POSIX/JS isolate tools.".to_owned(),
                CONTAINER_BACKEND,
            ));
        }
        let (cwd, env_vars, pending_deletes, synced_hashes) = self.session_ctx(&req.session_id);
        let exec_ctx = ExecContext {
            cwd: &cwd,
            env_vars: &env_vars,
            pending_deletes: &pending_deletes,
            synced_hashes: &synced_hashes,
        };
        match container_cf::exec_streaming(&self.env, &self.hub, req, &exec_ctx).await {
            Ok(res) => {
                self.record_container_sync(&req.session_id, &req.workspace_files, &res);
                Ok(res)
            }
            Err(err) => Ok(error_exec_result(err, CONTAINER_BACKEND)),
        }
    }

    async fn run_shell_tiered(&self, req: ExecRequest) -> Result<ExecResult, KernelError> {
        if req.backend == ExecBackendHint::Container {
            return self.run_container(&req).await;
        }
        if req.backend == ExecBackendHint::Auto
            && let Some(missing) = shell::command_needs_container(&req.code)
        {
            if is_available(&self.env, &req.session_id).await {
                return self.run_container(&req).await;
            }
            return Ok(ExecResult {
                stdout: String::new(),
                stderr: format!(
                    "cf-shell: {missing}: requires full Linux container (not yet attached to this Worker). Available in zero-container isolate: ls, cd, pwd, find, cat, head, tail, wc, grep, sed, awk, jq, sort, uniq, cut, tr, diff, xargs, test, printf, basename, dirname, realpath, stat, touch, rm, cp, mv, mkdir, echo, tee, seq, export, env, curl; or use code_exec with JavaScript."
                ),
                exit_code: 127,
                file_changes: BTreeMap::new(),
                deleted_files: Vec::new(),
                backend_used: "cf-shell".to_owned(),
            });
        }
        let (cwd, env_vars, _, _) = self.session_ctx(&req.session_id);
        let abort_on_missing = req.backend == ExecBackendHint::Auto;
        let outcome = shell::run_stateful(&req, cwd, env_vars, abort_on_missing).await;
        if outcome.missing_command.is_some()
            && req.backend == ExecBackendHint::Auto
            && is_available(&self.env, &req.session_id).await
        {
            return self.run_container(&req).await;
        }
        self.save_session_ctx(&req.session_id, &outcome);
        Ok(outcome.result)
    }
}

async fn dispatch(
    plugin: &CfExecRouterPlugin,
    method: &str,
    input: Payload,
) -> Result<Payload, KernelError> {
    match method {
        "exec" => {
            let req: ExecRequest = input.parse_json()?;
            let result = if req.backend == ExecBackendHint::Container {
                plugin.run_container(&req).await?
            } else if is_shell(&req.language) {
                plugin.run_shell_tiered(req).await?
            } else if is_javascript(&req.language) {
                plugin.run_isolate(req).await?
            } else {
                let lang = req.language;
                error_exec_result(
                    format!(
                        "Cloudflare sandbox runs JavaScript (language: \"js\") via code_exec or POSIX shell commands via run_command. Unsupported language: {lang}"
                    ),
                    ISOLATE_BACKEND,
                )
            };
            Payload::json(&result)
        }
        other => Err(KernelError::plugin("unknown_method", other)),
    }
}

impl PluginInstance for CfExecRouterPlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: PLUGIN_ID.to_owned(),
            version: VERSION.to_owned(),
            provides: vec![services::EXEC.to_owned()],
            requires: Vec::new(),
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            ctx.provide_service(services::EXEC)?;
            tracing::debug!(plugin = PLUGIN_ID, "mounted");
            Ok(())
        })
    }

    fn invoke_service<'a>(
        &'a self,
        _service: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(dispatch(self, method, input))
    }
}
