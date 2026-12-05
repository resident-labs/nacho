#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Mutex;

use nacho_contracts::compute::{
    ComputeCapability, ComputePin, ComputePoolPolicy, ComputeProvider, ComputeTier,
    ListComputeProvidersRes, PinState, ProviderAdmission, SessionComputeReq, SessionComputeRes,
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

struct FakeHost {
    storage: Mutex<BTreeMap<(String, String), Value>>,
    emitted: Mutex<Vec<String>>,
    calls: Mutex<Vec<String>>,
    providers: Mutex<Vec<ComputeProvider>>,
    policy: Mutex<ComputePoolPolicy>,
    session_compute: Mutex<BTreeMap<String, SessionComputeRes>>,
    compute_mode: ComputeMode,
}

impl FakeHost {
    fn new() -> Self {
        Self {
            storage: Mutex::new(BTreeMap::new()),
            emitted: Mutex::new(Vec::new()),
            calls: Mutex::new(Vec::new()),
            providers: Mutex::new(vec![provider(
                "local",
                ComputeTier::Container,
                ProviderAdmission::Open,
                vec![
                    ComputeCapability::WorkspaceFiles,
                    ComputeCapability::Shell,
                    ComputeCapability::CodeExec,
                ],
            )]),
            policy: Mutex::new(ComputePoolPolicy::default()),
            session_compute: Mutex::new(BTreeMap::new()),
            compute_mode: ComputeMode::Ready,
        }
    }

    fn with_compute_mode(mode: ComputeMode) -> Self {
        let mut host = Self::new();
        host.compute_mode = mode;
        host
    }

    fn set_providers(&self, providers: Vec<ComputeProvider>) {
        *self
            .providers
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = providers;
    }

    fn set_session_compute(&self, session_id: &str, response: SessionComputeRes) {
        self.session_compute
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(session_id.to_owned(), response);
    }

    fn handle(&self, service: &str, method: &str, input: Value) -> Result<Value, HostError> {
        match (service, method) {
            (services::STORAGE, "kv_get") => self.get(input),
            (services::STORAGE, "kv_put") => self.put(input),
            (services::STORAGE, "kv_delete") => self.delete(input),
            (services::STORAGE, "kv_list") => self.list(input),
            (services::COMPUTE, "list") => self.compute_list(),
            (services::COMPUTE, "get_session_compute") => self.get_session_compute(input),
            (services::COMPUTE, "invoke_tool") => self.compute_invoke(input),
            ("service.custom", "invoke_tool") => Ok(external_result()),
            _ => Err(HostError::new("unknown", "unknown call")),
        }
    }

    fn compute_list(&self) -> Result<Value, HostError> {
        match self.compute_mode {
            ComputeMode::Ready => encode(&ListComputeProvidersRes {
                providers: self
                    .providers
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .clone(),
                policy: self
                    .policy
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .clone(),
            }),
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

    fn get_session_compute(&self, input: Value) -> Result<Value, HostError> {
        match self.compute_mode {
            ComputeMode::Ready => {
                let req: SessionComputeReq = decode(input)?;
                let response = self
                    .session_compute
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .get(&req.session_id)
                    .cloned()
                    .unwrap_or_else(|| SessionComputeRes {
                        session_id: req.session_id,
                        override_provider_id: None,
                        pin: None,
                    });
                encode(&response)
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
        let req: InvokeToolReq = decode(input)?;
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

    fn emit<'a>(&'a self, topic: &'a str, _data: Value) -> HostFuture<'a, Result<(), HostError>> {
        self.emitted
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(topic.to_owned());
        Box::pin(async { Ok(()) })
    }
}

fn provider(
    id: &str,
    tier: ComputeTier,
    admission: ProviderAdmission,
    capabilities: Vec<ComputeCapability>,
) -> ComputeProvider {
    ComputeProvider {
        id: id.to_owned(),
        plugin_id: format!("plugin.{id}"),
        service: format!("service.compute.{id}"),
        label: id.to_owned(),
        description: id.to_owned(),
        tier,
        priority: 10,
        admission,
        capabilities,
        compatible_targets: Vec::new(),
        status_detail: None,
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
mod tool_mode;

fn call(host: &FakeHost, method: &str, input: Value) -> Result<Value, HostError> {
    block_on(api::dispatch(host, services::TOOLS, method, input))
}

fn invoke(host: &FakeHost, name: &str, arguments: Value) -> InvokeToolRes {
    let request = InvokeToolReq {
        session_id: "s1".to_owned(),
        tool_name: name.to_owned(),
        arguments,
    };
    decode(call(host, "invoke", encode(&request).unwrap()).unwrap()).unwrap()
}

fn list_defs(host: &FakeHost) -> ListToolsRes {
    decode(call(host, "list_defs", Value::Null).unwrap()).unwrap()
}

fn list_defs_for(host: &FakeHost, session_id: &str) -> ListToolsRes {
    let req = ListToolsReq {
        session_id: Some(session_id.to_owned()),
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
    assert!(calls.contains(&"service.compute.list".to_owned()));
    assert!(calls.contains(&"service.compute.get_session_compute".to_owned()));
}

#[test]
fn list_defs_uses_only_session_bound_provider_capabilities() {
    let host = FakeHost::new();
    host.set_providers(vec![
        provider(
            "files-only",
            ComputeTier::Isolate,
            ProviderAdmission::Open,
            vec![ComputeCapability::WorkspaceFiles],
        ),
        provider(
            "full-container",
            ComputeTier::Container,
            ProviderAdmission::Open,
            vec![
                ComputeCapability::WorkspaceFiles,
                ComputeCapability::Shell,
                ComputeCapability::CodeExec,
            ],
        ),
    ]);
    host.set_session_compute(
        "s-pinned",
        SessionComputeRes {
            session_id: "s-pinned".to_owned(),
            override_provider_id: None,
            pin: Some(ComputePin {
                session_id: "s-pinned".to_owned(),
                state: PinState::Active {
                    provider_id: "files-only".to_owned(),
                    service: "service.compute.files-only".to_owned(),
                    tier: ComputeTier::Isolate,
                    generation: Some("g1".to_owned()),
                },
                pinned_at_ms: 1,
            }),
        },
    );
    let names: Vec<String> = list_defs_for(&host, "s-pinned")
        .tools
        .into_iter()
        .map(|tool| tool.name)
        .collect();
    assert!(names.contains(&"read_file".to_owned()));
    assert!(!names.contains(&"run_command".to_owned()));
    assert!(!names.contains(&"code_exec".to_owned()));
}

#[test]
fn list_defs_respects_session_override_without_unioning_other_providers() {
    let host = FakeHost::new();
    host.set_providers(vec![
        provider(
            "shell-only",
            ComputeTier::Container,
            ProviderAdmission::Open,
            vec![ComputeCapability::Shell],
        ),
        provider(
            "files-only",
            ComputeTier::Container,
            ProviderAdmission::Open,
            vec![ComputeCapability::WorkspaceFiles],
        ),
    ]);
    host.set_session_compute(
        "s-override",
        SessionComputeRes {
            session_id: "s-override".to_owned(),
            override_provider_id: Some("shell-only".to_owned()),
            pin: None,
        },
    );
    let names: Vec<String> = list_defs_for(&host, "s-override")
        .tools
        .into_iter()
        .map(|tool| tool.name)
        .collect();
    assert_eq!(names, vec!["run_command".to_owned()]);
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

#[test]
fn unknown_method_is_rejected() {
    let host = FakeHost::new();
    let error = call(&host, "missing", Value::Null).expect_err("error");
    assert_eq!(error.code, "unknown_method");
}
