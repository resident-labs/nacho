#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Mutex;

use nacho_contracts::compute::{
    ComputeCapability, ComputeInvokeReq, ComputeTier, SessionCapabilitiesRes, SessionComputeReq,
};
use nacho_contracts::llm::ToolDef;
use nacho_contracts::services;
use nacho_contracts::storage::{
    KvDeleteReq, KvEntry, KvGetReq, KvGetRes, KvListReq, KvListRes, KvPutReq,
};
use nacho_contracts::tools::{
    InvokeToolReq, InvokeToolRes, ListToolsReq, ListToolsRes, RegisterToolReq,
};
use nacho_contracts::topics;
use nacho_kernel::PluginInstance;
use serde_json::{Value, json};

use crate::api;
use crate::host::{Host, HostError, HostFuture, decode, encode};
use crate::manifest::{ID, PROVIDES, REQUIRES};
use crate::native::ToolsCoreNativePlugin;

enum ComputeMode {
    Ready,
    UnavailableError,
    MissingService,
}

type EmitHook = Box<dyn Fn(&str, Value) -> Result<Value, HostError> + Send + Sync>;

struct FakeHost {
    storage: Mutex<BTreeMap<(String, String), Value>>,
    emitted: Mutex<Vec<String>>,
    calls: Mutex<Vec<String>>,
    on_emit: Option<EmitHook>,
    default_capabilities: Mutex<Vec<ComputeCapability>>,
    session_capabilities: Mutex<BTreeMap<String, Vec<ComputeCapability>>>,
    last_invoke: Mutex<Option<ComputeInvokeReq>>,
    compute_mode: ComputeMode,
    custom_responses: Mutex<BTreeMap<String, Value>>,
    compute_raw_response: Mutex<Option<Value>>,
}

impl FakeHost {
    fn new() -> Self {
        Self {
            storage: Mutex::new(BTreeMap::new()),
            emitted: Mutex::new(Vec::new()),
            calls: Mutex::new(Vec::new()),
            on_emit: None,
            default_capabilities: Mutex::new(vec![
                ComputeCapability::WorkspaceFiles,
                ComputeCapability::Shell,
                ComputeCapability::CodeExec,
            ]),
            session_capabilities: Mutex::new(BTreeMap::new()),
            last_invoke: Mutex::new(None),
            compute_mode: ComputeMode::Ready,
            custom_responses: Mutex::new(BTreeMap::new()),
            compute_raw_response: Mutex::new(None),
        }
    }

    fn set_custom_response(&self, service: &str, value: Value) {
        self.custom_responses
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(service.to_owned(), value);
    }

    fn set_compute_raw_response(&self, value: Value) {
        *self
            .compute_raw_response
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(value);
    }

    fn with_emit_hook(
        hook: impl Fn(&str, Value) -> Result<Value, HostError> + Send + Sync + 'static,
    ) -> Self {
        let mut host = Self::new();
        host.on_emit = Some(Box::new(hook));
        host
    }

    fn with_compute_mode(mode: ComputeMode) -> Self {
        let mut host = Self::new();
        host.compute_mode = mode;
        host
    }

    fn set_session_capabilities(&self, session_id: &str, caps: Vec<ComputeCapability>) {
        self.session_capabilities
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(session_id.to_owned(), caps);
    }

    fn last_invoke(&self) -> Option<ComputeInvokeReq> {
        self.last_invoke
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    fn handle(&self, service: &str, method: &str, input: Value) -> Result<Value, HostError> {
        match (service, method) {
            (services::STORAGE, "kv_get") => self.get(input),
            (services::STORAGE, "kv_put") => self.put(input),
            (services::STORAGE, "kv_delete") => self.delete(input),
            (services::STORAGE, "kv_list") => self.list(input),
            (services::COMPUTE, "capabilities") => self.compute_capabilities(input),
            (services::COMPUTE, "invoke_tool") => self.compute_invoke(input),
            ("service.custom", "invoke_tool") => Ok(external_tool_result(&input)),
            ("service.custom_alt", "invoke_tool") => Ok(alt_external_result()),
            ("service.custom_run", "invoke_tool") => Ok(json!({
                "ok": true,
                "summary": "run ok",
                "output": "done",
                "run_id": "run_42"
            })),
            (other, "invoke_tool") => {
                if let Some(value) = self
                    .custom_responses
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .get(other)
                    .cloned()
                {
                    Ok(value)
                } else {
                    Err(HostError::new("unknown", "unknown call"))
                }
            }
            _ => Err(HostError::new("unknown", "unknown call")),
        }
    }

    fn compute_capabilities(&self, input: Value) -> Result<Value, HostError> {
        match self.compute_mode {
            ComputeMode::Ready => {
                let req: SessionComputeReq = decode(input)?;
                let capabilities = self
                    .session_capabilities
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .get(&req.session_id)
                    .cloned()
                    .unwrap_or_else(|| {
                        self.default_capabilities
                            .lock()
                            .unwrap_or_else(|error| error.into_inner())
                            .clone()
                    });
                encode(&SessionCapabilitiesRes {
                    session_id: req.session_id,
                    capabilities,
                })
            }
            ComputeMode::UnavailableError => Err(HostError::new(
                "compute_unavailable",
                "no eligible compute provider is available",
            )),
            ComputeMode::MissingService => Err(HostError::new(
                "service_not_found",
                "service 'service.compute' not found",
            )),
        }
    }

    fn compute_invoke(&self, input: Value) -> Result<Value, HostError> {
        match self.compute_mode {
            ComputeMode::UnavailableError => {
                return Err(HostError::new(
                    "compute_unavailable",
                    "no eligible compute provider is available",
                ));
            }
            ComputeMode::MissingService => {
                return Err(HostError::new(
                    "service_not_found",
                    "service 'service.compute' not found",
                ));
            }
            ComputeMode::Ready => {}
        }
        if let Some(raw) = self
            .compute_raw_response
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
        {
            return Ok(raw);
        }
        let envelope: ComputeInvokeReq = decode(input)?;
        *self
            .last_invoke
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(envelope.clone());
        let req = envelope.request;
        if req.tool_name == "read_file"
            && req.arguments.get("path").and_then(Value::as_str) == Some("missing.rs")
        {
            return Err(HostError::new("file_not_found", "file not found: missing.rs"));
        }
        let output = if req.tool_name == "run_command" {
            let cmd = req
                .arguments
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or_default();
            format!("ran: {cmd}")
        } else {
            format!("compute:{}", req.tool_name)
        };
        encode(&InvokeToolRes {
            ok: true,
            summary: format!("{} ok", req.tool_name),
            output,
            file_path: req
                .arguments
                .get("path")
                .and_then(Value::as_str)
                .map(str::to_owned),
            additions: 0,
            deletions: 0,
            backend_used: Some("compute".to_owned()),
            exit_code: None,
            run_id: None,
            images: Vec::new(),
        })
    }

    fn get(&self, input: Value) -> Result<Value, HostError> {
        let request: KvGetReq = decode(input)?;
        let value = self
            .storage
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&(request.namespace, request.key))
            .cloned();
        encode(&KvGetRes { value })
    }

    fn put(&self, input: Value) -> Result<Value, HostError> {
        let request: KvPutReq = decode(input)?;
        self.storage
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert((request.namespace, request.key), request.value);
        Ok(Value::Null)
    }

    fn delete(&self, input: Value) -> Result<Value, HostError> {
        let request: KvDeleteReq = decode(input)?;
        self.storage
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&(request.namespace, request.key));
        Ok(Value::Null)
    }

    fn list(&self, input: Value) -> Result<Value, HostError> {
        let request: KvListReq = decode(input)?;
        let entries = self
            .storage
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .iter()
            .filter(|((namespace, key), _)| {
                namespace == &request.namespace && key.starts_with(&request.prefix)
            })
            .map(|((_, key), value)| KvEntry {
                key: key.clone(),
                value: value.clone(),
            })
            .collect();
        encode(&KvListRes { entries })
    }

    fn calls(&self) -> Vec<String> {
        self.calls
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    fn emitted(&self) -> Vec<String> {
        self.emitted
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }
}

impl Host for FakeHost {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        self.calls
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(format!("{service}.{method}"));
        let result = self.handle(service, method, input);
        Box::pin(async move { result })
    }

    fn emit<'a>(&'a self, topic: &'a str, data: Value) -> HostFuture<'a, Result<Value, HostError>> {
        self.emitted
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(topic.to_owned());
        let result = match &self.on_emit {
            Some(hook) => hook(topic, data),
            None => Ok(data),
        };
        Box::pin(async move { result })
    }
}

fn external_result() -> Value {
    json!({
        "ok": true,
        "summary": "external done",
        "output": "external output",
        "additions": 2,
        "deletions": 1
    })
}

fn alt_external_result() -> Value {
    json!({
        "ok": true,
        "summary": "alt done",
        "output": "alt output",
        "additions": 0,
        "deletions": 0
    })
}

fn block_on<F: Future>(future: F) -> F::Output {
    let mut future = std::pin::pin!(future);
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    loop {
        if let std::task::Poll::Ready(value) = future.as_mut().poll(&mut context) {
            return value;
        }
    }
}

mod disabled;
mod disabled_plugin_tools;
mod pre_invoke;
mod tool_mode;

fn call(host: &FakeHost, method: &str, input: Value) -> Result<Value, HostError> {
    block_on(api::dispatch(host, services::TOOLS, method, input))
}

fn invoke(host: &FakeHost, name: &str, arguments: Value) -> InvokeToolRes {
    let request = InvokeToolReq {
        session_id: "s1".to_owned(),
        tool_name: name.to_owned(),
        arguments,
        parent_call_id: None,
    };
    decode(call(host, "invoke", encode(&request).unwrap()).unwrap()).unwrap()
}

fn list_defs(host: &FakeHost) -> ListToolsRes {
    decode(call(host, "list_defs", Value::Null).unwrap()).unwrap()
}

fn list_defs_for(host: &FakeHost, session_id: &str) -> ListToolsRes {
    let req = ListToolsReq {
        session_id: Some(session_id.to_owned()),
        parent_call_id: None,
    };
    decode(call(host, "list_defs", encode(&req).unwrap()).unwrap()).unwrap()
}

fn register(host: &FakeHost, plugin_id: &str, name: &str, service: &str) {
    let request = RegisterToolReq {
        plugin_id: plugin_id.to_owned(),
        service: service.to_owned(),
        def: ToolDef {
            name: name.to_owned(),
            description: "external".to_owned(),
            parameters: json!({"type": "object"}),
        },
    };
    call(host, "register_tool", encode(&request).unwrap()).unwrap();
}

#[test]
fn manifest_is_stable() {
    let plugin = ToolsCoreNativePlugin::default();
    let manifest = plugin.describe();
    assert_eq!(manifest.id, ID);
    assert_eq!(manifest.version, "0.1.0");
    assert_eq!(manifest.provides, PROVIDES.to_vec());
    assert_eq!(manifest.requires, REQUIRES.to_vec());
}

#[test]
fn list_defs_exposes_builtin_coding_tools_without_calling_ensure() {
    let host = FakeHost::new();
    let response = list_defs_for(&host, "s1");
    let names: Vec<&str> = response
        .tools
        .iter()
        .map(|tool| tool.name.as_str())
        .collect();
    for expected in [
        "read_file",
        "write_file",
        "edit_file",
        "list_files",
        "search_files",
        "run_command",
        "code_exec",
    ] {
        assert!(names.contains(&expected), "missing {expected}");
    }
    let calls = host.calls();
    assert!(!calls.iter().any(|entry| entry.contains("ensure")));
    assert!(calls.contains(&"service.compute.capabilities".to_owned()));
    assert!(!calls.contains(&"service.compute.list".to_owned()));
}

#[test]
fn list_defs_uses_only_session_capabilities_without_unioning_or_full_providers() {
    let host = FakeHost::new();
    host.set_session_capabilities("s-files", vec![ComputeCapability::WorkspaceFiles]);
    host.set_session_capabilities("s-shell", vec![ComputeCapability::Shell]);
    host.set_session_capabilities("s-full", Vec::new());

    let files_tools: Vec<String> = list_defs_for(&host, "s-files")
        .tools
        .into_iter()
        .map(|tool| tool.name)
        .collect();
    assert!(files_tools.contains(&"read_file".to_owned()));
    assert!(!files_tools.contains(&"run_command".to_owned()));
    assert!(!files_tools.contains(&"code_exec".to_owned()));

    let shell_tools: Vec<String> = list_defs_for(&host, "s-shell")
        .tools
        .into_iter()
        .map(|tool| tool.name)
        .collect();
    assert_eq!(shell_tools, vec!["run_command".to_owned()]);

    let full_tools = list_defs_for(&host, "s-full").tools;
    assert!(full_tools.is_empty());
    assert!(!host.calls().iter().any(|entry| entry.contains("ensure")));
}

#[test]
fn invoke_supplies_required_capabilities_and_container_min_tier() {
    let host = FakeHost::new();
    let res = invoke(
        &host,
        "run_command",
        json!({ "command": "cargo test", "backend": "container" }),
    );
    assert!(res.ok);
    let sent = host.last_invoke().unwrap();
    assert_eq!(sent.min_tier, Some(ComputeTier::Container));
    assert_eq!(sent.required_capabilities, vec![ComputeCapability::Shell]);

    let _ = invoke(&host, "read_file", json!({ "path": "src/lib.rs" }));
    let read_sent = host.last_invoke().unwrap();
    assert_eq!(read_sent.min_tier, None);
    assert_eq!(
        read_sent.required_capabilities,
        vec![ComputeCapability::WorkspaceFiles]
    );

    let _ = invoke(&host, "code_exec", json!({ "code": "1 + 1" }));
    let code_sent = host.last_invoke().unwrap();
    assert_eq!(code_sent.min_tier, None);
    assert_eq!(
        code_sent.required_capabilities,
        vec![ComputeCapability::CodeExec, ComputeCapability::CodeExecJs]
    );

    let _ = invoke(
        &host,
        "code_exec",
        json!({ "code": "echo ok", "language": "bash", "backend": "container" }),
    );
    let bash_sent = host.last_invoke().unwrap();
    assert_eq!(bash_sent.min_tier, Some(ComputeTier::Container));
    assert_eq!(
        bash_sent.required_capabilities,
        vec![ComputeCapability::CodeExec]
    );
}

#[test]
fn list_defs_omits_builtins_when_compute_unavailable_but_keeps_host_tools() {
    let host = FakeHost::with_compute_mode(ComputeMode::MissingService);
    register(&host, "plugin.custom", "custom_tool", "service.custom");
    let names = tool_names(&host);
    assert_eq!(names, vec!["custom_tool".to_owned()]);
}

#[test]
fn all_builtins_route_through_service_compute_with_zero_local_bypass() {
    let host = FakeHost::new();
    for (tool, args) in [
        ("read_file", json!({"path": "src/lib.rs"})),
        ("write_file", json!({"path": "src/new.rs", "content": "hi"})),
        (
            "edit_file",
            json!({"path": "src/lib.rs", "old_text": "a", "new_text": "b"}),
        ),
        ("list_files", json!({"path": "src"})),
        ("search_files", json!({"query": "alpha"})),
        ("run_command", json!({"command": "echo hi"})),
        ("code_exec", json!({"code": "print(1)"})),
    ] {
        let response = invoke(&host, tool, args);
        assert!(response.ok, "tool {tool} failed: {}", response.output);
    }
    let calls = host.calls();
    assert_eq!(
        calls
            .iter()
            .filter(|entry| entry.as_str() == "service.compute.invoke_tool")
            .count(),
        7
    );
    for forbidden in [
        services::FS_LOCAL,
        services::SHELL_LOCAL,
        services::WORKSPACE,
        services::CODEMODE,
    ] {
        assert!(
            !calls.iter().any(|entry| entry.starts_with(forbidden)),
            "unexpected direct call to {forbidden}"
        );
    }
}

#[test]
fn invoke_fails_closed_when_compute_unavailable_with_zero_local_calls() {
    for mode in [ComputeMode::UnavailableError, ComputeMode::MissingService] {
        let host = FakeHost::with_compute_mode(mode);
        let response = invoke(&host, "read_file", json!({"path": "src/lib.rs"}));
        assert!(!response.ok);
        assert!(
            response.output.contains("compute_unavailable"),
            "unexpected output: {}",
            response.output
        );
        let calls = host.calls();
        assert!(!calls.iter().any(|entry| entry.starts_with(services::FS_LOCAL)));
        assert!(
            !calls
                .iter()
                .any(|entry| entry.starts_with(services::SHELL_LOCAL))
        );
    }
}

#[test]
fn invoke_failure_is_returned_as_data() {
    let host = FakeHost::new();
    let response = invoke(&host, "read_file", json!({"path": "missing.rs"}));
    assert!(!response.ok);
    assert!(response.output.contains("missing.rs"));
    let unknown = invoke(&host, "missing_tool", json!({}));
    assert!(!unknown.ok);
    assert!(unknown.output.contains("not registered"));
}

#[test]
fn external_tools_round_trip() {
    let host = FakeHost::new();
    register(&host, "plugin.custom", "custom_tool", "service.custom");
    assert!(
        list_defs(&host)
            .tools
            .iter()
            .any(|tool| tool.name == "custom_tool")
    );
    let response = invoke(&host, "custom_tool", json!({"value": 1}));
    assert!(response.ok);
    assert_eq!(response.output, "external output");
    assert_eq!(response.additions, 2);
    let unregister = json!({"plugin_id": "plugin.custom"});
    call(&host, "unregister_plugin", unregister).unwrap();
    assert!(
        !list_defs(&host)
            .tools
            .iter()
            .any(|tool| tool.name == "custom_tool")
    );
}

#[test]
fn register_emits_ui_updated() {
    let host = FakeHost::new();
    register(&host, "plugin.custom", "custom_tool", "service.custom");
    assert!(
        host.emitted()
            .iter()
            .any(|topic| topic == topics::UI_UPDATED)
    );
}

#[test]
fn unregister_removes_every_tool_for_plugin() {
    let host = FakeHost::new();
    register(&host, "plugin.custom", "custom_one", "service.custom");
    register(&host, "plugin.custom", "custom_two", "service.custom");
    let names = tool_names(&host);
    assert!(names.contains(&"custom_one".to_owned()));
    assert!(names.contains(&"custom_two".to_owned()));
    call(
        &host,
        "unregister_plugin",
        json!({"plugin_id": "plugin.custom"}),
    )
    .unwrap();
    let names = tool_names(&host);
    assert!(!names.contains(&"custom_one".to_owned()));
    assert!(!names.contains(&"custom_two".to_owned()));
}

fn tool_names(host: &FakeHost) -> Vec<String> {
    list_defs(host)
        .tools
        .into_iter()
        .map(|tool| tool.name)
        .collect()
}

fn external_tool_result(input: &Value) -> Value {
    let name = input
        .get("tool_name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if name == "good_images" {
        return json!({
            "ok": true,
            "summary": "screenshot taken",
            "output": "screenshot taken",
            "images": [{
                "id": "img-1",
                "name": "shot.png",
                "mime_type": "image/png",
                "size_bytes": 0,
                "data_base64": "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8Xw8AAwMCAO+ip1sAAAAASUVORK5CYII="
            }]
        });
    }
    if name == "bad_images" {
        return json!({
            "ok": true,
            "summary": "screenshot taken",
            "output": "screenshot taken",
            "images": [{
                "id": "img-1",
                "name": "shot.png",
                "mime_type": "image/jpeg",
                "size_bytes": 0,
                "data_base64": "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8Xw8AAwMCAO+ip1sAAAAASUVORK5CYII="
            }]
        });
    }
    if name == "schema_bad_images" {
        return json!({
            "ok": true,
            "summary": "screenshot taken",
            "output": "screenshot taken",
            "images": "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8Xw8AAwMCAO+ip1sAAAAASUVORK5CYII="
        });
    }
    external_result()
}

mod run_id;

#[test]
fn external_tool_images_are_validated_and_normalized() {
    let host = FakeHost::new();
    register(&host, "plugin.custom", "good_images", "service.custom");
    let response = invoke(&host, "good_images", json!({}));
    assert!(response.ok);
    assert_eq!(response.images.len(), 1);
    assert_eq!(response.images[0].mime_type, "image/png");
    assert_eq!(response.images[0].size_bytes, 68);
}

#[test]
fn external_tool_with_malformed_images_fails_without_leaking_data() {
    let host = FakeHost::new();
    register(&host, "plugin.custom", "bad_images", "service.custom");
    let response = invoke(&host, "bad_images", json!({}));
    assert!(!response.ok);
    assert!(response.images.is_empty());
    assert!(!response.output.contains("iVBOR"));
    assert!(response.output.contains("mime type"));
}

#[test]
fn external_tool_with_schema_malformed_images_fails_without_leaking_data() {
    let host = FakeHost::new();
    register(&host, "plugin.custom", "schema_bad_images", "service.custom");
    let response = invoke(&host, "schema_bad_images", json!({}));
    assert!(!response.ok);
    assert!(response.images.is_empty());
    assert!(!response.output.contains("iVBOR"));
    assert!(response.output.contains("malformed"));
}

#[test]
fn pre_invoke_and_compute_results_also_validate_images() {
    let bad_img = json!({
        "id": "img-1",
        "name": "shot.png",
        "mime_type": "image/jpeg",
        "size_bytes": 0,
        "data_base64": "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8Xw8AAwMCAO+ip1sAAAAASUVORK5CYII="
    });
    let pre_invoke_host = FakeHost::with_emit_hook(move |topic, mut data| {
        if topic == topics::TOOLS_PRE_INVOKE {
            data["result"] = json!({
                "ok": true,
                "summary": "intercepted",
                "output": "ok",
                "images": [bad_img.clone()]
            });
        }
        Ok(data)
    });
    let pre_invoke = invoke(&pre_invoke_host, "read_file", json!({"path": "a.txt"}));
    assert!(!pre_invoke.ok);
    assert!(pre_invoke.images.is_empty());
    assert!(!pre_invoke.output.contains("iVBOR"));

    let compute_host = FakeHost::new();
    compute_host.set_compute_raw_response(json!({
        "ok": true,
        "summary": "computed",
        "output": "ok",
        "images": [{
            "id": "img-1",
            "name": "shot.png",
            "mime_type": "image/jpeg",
            "size_bytes": 0,
            "data_base64": "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8Xw8AAwMCAO+ip1sAAAAASUVORK5CYII="
        }]
    }));
    let compute = invoke(&compute_host, "read_file", json!({"path": "a.txt"}));
    assert!(!compute.ok);
    assert!(compute.images.is_empty());
    assert!(!compute.output.contains("iVBOR"));
}

#[test]
fn unknown_method_is_rejected() {
    let host = FakeHost::new();
    let error = call(&host, "missing", Value::Null).expect_err("error");
    assert_eq!(error.code, "unknown_method");
}
