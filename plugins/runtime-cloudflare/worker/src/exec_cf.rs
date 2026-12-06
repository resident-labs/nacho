use std::collections::BTreeMap;
use std::sync::Mutex;

use js_sys::{Array, Object, Reflect};
use nacho_contracts::exec::{ExecRequest, ExecResult, RepoHydration};
use nacho_kernel::{BoxFuture, KernelError};
use serde::Serialize;
use serde_json::{Value, json};
use wasm_bindgen::JsValue;
use worker::{Env, Headers, Method, Request, RequestInit};

use crate::compute_ops;
use crate::container_cf::{
    self, CONTAINER_BACKEND, ExecContext, await_js, call_js, is_available, js_message,
    lookup_binding,
};
use crate::shell::ShellRunOutcome;
use crate::stream_cf::StreamHub;
use crate::workspace_router::SandboxBackend;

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
}

pub struct CfSandboxBackend {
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

impl CfSandboxBackend {
    pub fn new(env: Env, hub: StreamHub) -> Self {
        Self {
            env,
            hub,
            sessions: Mutex::new(BTreeMap::new()),
        }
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
        let (session_cwd, env_vars) = self.session_shell_ctx(&req.session_id);
        let cwd = match compute_ops::resolve_container_cwd(&session_cwd, req.cwd.as_deref()) {
            Ok(cwd) => cwd,
            Err(err) => return Ok(error_exec_result(err, CONTAINER_BACKEND)),
        };
        let exec_ctx = ExecContext {
            cwd: &cwd,
            env_vars: &env_vars,
        };
        match container_cf::exec_streaming(&self.env, &self.hub, req, &exec_ctx).await {
            Ok(res) => Ok(res),
            Err(err) => Ok(error_exec_result(err, CONTAINER_BACKEND)),
        }
    }
}

impl SandboxBackend for CfSandboxBackend {
    fn read_file<'a>(
        &'a self,
        session_id: &'a str,
        path: &'a str,
    ) -> BoxFuture<'a, Result<Option<String>, KernelError>> {
        Box::pin(async move {
            let (status, text) = container_cf::post_container_json(
                &self.env,
                session_id,
                "/files/read",
                &json!({ "path": path }),
            )
            .await?;
            if status == 404 {
                return Ok(None);
            }
            let val = container_cf::parse_container_ok_json(status, &text)?;
            Ok(val
                .get("content")
                .and_then(Value::as_str)
                .map(str::to_owned))
        })
    }

    fn write_file<'a>(
        &'a self,
        session_id: &'a str,
        path: &'a str,
        content: &'a str,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let (status, text) = container_cf::post_container_json(
                &self.env,
                session_id,
                "/files/write",
                &json!({ "path": path, "content": content }),
            )
            .await?;
            let _ = container_cf::parse_container_ok_json(status, &text)?;
            Ok(())
        })
    }

    fn delete_file<'a>(
        &'a self,
        session_id: &'a str,
        path: &'a str,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let (status, text) = container_cf::post_container_json(
                &self.env,
                session_id,
                "/files/delete",
                &json!({ "path": path }),
            )
            .await?;
            let _ = container_cf::parse_container_ok_json(status, &text)?;
            Ok(())
        })
    }

    fn list_files<'a>(
        &'a self,
        session_id: &'a str,
        prefix: &'a str,
    ) -> BoxFuture<'a, Result<Vec<String>, KernelError>> {
        Box::pin(async move {
            let (status, text) = container_cf::post_container_json(
                &self.env,
                session_id,
                "/files/list",
                &json!({ "path": prefix }),
            )
            .await?;
            let val = container_cf::parse_container_ok_json(status, &text)?;
            Ok(val
                .get("files")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default())
        })
    }

    fn snapshot<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFuture<'a, Result<BTreeMap<String, String>, KernelError>> {
        Box::pin(async move {
            let (status, text) = container_cf::post_container_json(
                &self.env,
                session_id,
                "/files/snapshot",
                &json!({}),
            )
            .await?;
            let val = container_cf::parse_container_ok_json(status, &text)?;
            let mut out = BTreeMap::new();
            if let Some(map) = val.get("files").and_then(Value::as_object) {
                for (k, v) in map {
                    if let Some(s) = v.as_str() {
                        out.insert(k.clone(), s.to_owned());
                    }
                }
            }
            Ok(out)
        })
    }

    fn promote_checkout<'a>(
        &'a self,
        session_id: &'a str,
        files: BTreeMap<String, String>,
        hydration: Option<RepoHydration>,
        reset_gen: u64,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            if container_cf::needs_ensure_hydration(&self.env, session_id)
                .await
                .map_err(|err| KernelError::plugin(&err.code, err.message))?
            {
                container_cf::hydrate_for_ensure(&self.env, session_id, files, hydration, reset_gen)
                    .await
                    .map_err(|err| KernelError::plugin(&err.code, err.message))?;
            }
            Ok(())
        })
    }

    fn has_container_binding(&self) -> bool {
        container_cf::has_container_binding(&self.env)
    }

    fn is_container_available<'a>(&'a self, session_id: &'a str) -> BoxFuture<'a, bool> {
        Box::pin(is_available(&self.env, session_id))
    }

    fn exec_container<'a>(
        &'a self,
        req: &'a ExecRequest,
    ) -> BoxFuture<'a, Result<ExecResult, KernelError>> {
        Box::pin(self.run_container(req))
    }

    fn exec_isolate_js<'a>(
        &'a self,
        req: ExecRequest,
    ) -> BoxFuture<'a, Result<ExecResult, KernelError>> {
        Box::pin(self.run_isolate(req))
    }

    fn session_shell_ctx(&self, session_id: &str) -> (String, BTreeMap<String, String>) {
        let guard = self
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard
            .get(session_id)
            .map(|ctx| (ctx.cwd.clone(), ctx.env.clone()))
            .unwrap_or_default()
    }

    fn save_session_shell_ctx(
        &self,
        session_id: &str,
        requested_cwd: Option<&str>,
        outcome: &ShellRunOutcome,
    ) {
        let mut guard = self
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let entry = guard.entry(session_id.to_owned()).or_default();
        entry.cwd = compute_ops::next_session_cwd(&entry.cwd, requested_cwd, &outcome.cwd);
        entry.env = outcome.env.clone();
    }
}
