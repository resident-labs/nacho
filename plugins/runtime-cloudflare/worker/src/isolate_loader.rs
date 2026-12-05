use std::collections::BTreeMap;

use js_sys::{Array, Object, Reflect};
use nacho_contracts::exec::{ExecRequest, ExecResult};
use nacho_kernel::KernelError;
use serde::Serialize;
use wasm_bindgen::JsValue;
use worker::{Env, Headers, Method, Request, RequestInit};

use crate::container_cf::{await_js, call_js, js_message, lookup_binding};

const LOADER_BINDING: &str = "LOADER";
pub const ISOLATE_BACKEND: &str = "cf-isolate";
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

fn parse_result(text: &str) -> Result<ExecResult, KernelError> {
    let mut value: serde_json::Value = serde_json::from_str(text).map_err(json_failure)?;
    if let Some(object) = value.as_object_mut() {
        object.insert(
            "backend_used".to_owned(),
            serde_json::Value::String(ISOLATE_BACKEND.to_owned()),
        );
    }
    serde_json::from_value(value).map_err(json_failure)
}

pub fn error_exec_result(stderr: String) -> ExecResult {
    ExecResult {
        stdout: String::new(),
        stderr,
        exit_code: 1,
        file_changes: BTreeMap::new(),
        deleted_files: Vec::new(),
        backend_used: ISOLATE_BACKEND.to_owned(),
    }
}

pub async fn run_javascript(env: &Env, req: &ExecRequest) -> Result<ExecResult, KernelError> {
    let user = format!(
        "export default async function(fs, files, console) {{\n{}\n}}\n",
        req.code
    );
    let env_js = JsValue::from(env.clone());
    let loader = lookup_binding(&env_js, LOADER_BINDING)
        .map_err(|e| plugin_err("binding_missing", e))?;
    let options = loader_options(&user)?;
    let worker = match await_js(
        call_js(&loader, "load", &Array::of1(&options))
            .map_err(|e| plugin_err("exec_javascript", e))?,
    )
    .await
    {
        Ok(worker) => worker,
        Err(err) => return Ok(error_exec_result(err)),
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
        Err(err) => return Ok(error_exec_result(err)),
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
    parse_result(&text)
}
