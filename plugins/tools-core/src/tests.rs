#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Mutex;

use nacho_contracts::llm::ToolDef;
use nacho_contracts::projects::{
    GetSessionProjectReq, LocalFileEntry, LocalFsEditReq, LocalFsListReq, LocalFsListRes,
    LocalFsReadReq, LocalFsReadRes, LocalFsSearchReq, LocalFsSearchRes, LocalFsWriteReq,
    ProjectInfo, SearchHit, SessionProjectRes, ShellRunReq, ShellRunRes,
};
use nacho_contracts::services;
use nacho_contracts::storage::{
    KvDeleteReq, KvEntry, KvGetReq, KvGetRes, KvListReq, KvListRes, KvPutReq,
};
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes, ListToolsRes, RegisterToolReq};
use nacho_contracts::topics;
use nacho_contracts::workspace::{
    ListFilesReq, ListFilesRes, ReadFileReq, ReadFileRes, SnapshotRes, WriteFileReq,
};
use nacho_kernel::PluginInstance;
use serde_json::{Value, json};

use crate::api;
use crate::builtin::slice_lines;
use crate::host::{Host, HostError, HostFuture, decode, encode};
use crate::manifest::{ID, PROVIDES, REQUIRES};
use crate::native::ToolsCoreNativePlugin;

enum SandboxMode {
    Local,
    Ready(String),
    Failing(String),
}

struct FakeHost {
    storage: Mutex<BTreeMap<(String, String), Value>>,
    files: Mutex<BTreeMap<String, String>>,
    emitted: Mutex<Vec<String>>,
    project: Option<ProjectInfo>,
    fs: bool,
    shell: bool,
    sandbox: SandboxMode,
}

impl FakeHost {
    fn new() -> Self {
        let mut files = BTreeMap::new();
        files.insert("src/lib.rs".to_owned(), "alpha\nbeta".to_owned());
        files.insert("docs/readme.md".to_owned(), "beta docs".to_owned());
        Self {
            storage: Mutex::new(BTreeMap::new()),
            files: Mutex::new(files),
            emitted: Mutex::new(Vec::new()),
            project: Some(project()),
            fs: true,
            shell: true,
            sandbox: SandboxMode::Local,
        }
    }

    fn with_sandbox(runtime_id: &str, fail: bool) -> Self {
        let mut host = Self::new();
        host.sandbox = if fail {
            SandboxMode::Failing(runtime_id.to_owned())
        } else {
            SandboxMode::Ready(runtime_id.to_owned())
        };
        host
    }

    fn without_project() -> Self {
        let mut host = Self::new();
        host.project = None;
        host
    }

    fn without_fs() -> Self {
        let mut host = Self::new();
        host.fs = false;
        host
    }

    fn without_shell() -> Self {
        let mut host = Self::new();
        host.shell = false;
        host
    }

    fn handle(&self, service: &str, method: &str, input: Value) -> Result<Value, HostError> {
        match (service, method) {
            (services::STORAGE, "kv_get") => self.get(input),
            (services::STORAGE, "kv_put") => self.put(input),
            (services::STORAGE, "kv_delete") => self.delete(input),
            (services::STORAGE, "kv_list") => self.list(input),
            (services::PROJECTS, "get_session_project") => self.session_project(input),
            (services::FS_LOCAL, "read") => self.fs_read(input),
            (services::FS_LOCAL, "write") => self.fs_write(input),
            (services::FS_LOCAL, "edit") => self.fs_edit(input),
            (services::FS_LOCAL, "list") => self.fs_list(input),
            (services::FS_LOCAL, "search") => self.fs_search(input),
            (services::SHELL_LOCAL, "run") => self.shell_run(input),
            (services::WORKSPACE, "read_file") => self.vfs_read(input),
            (services::WORKSPACE, "write_file") => self.vfs_write(input),
            (services::WORKSPACE, "list_files") => self.vfs_list(input),
            (services::WORKSPACE, "snapshot") => self.vfs_snapshot(input),
            (services::CODEMODE, "run") => Ok(code_result()),
            (services::RUNTIMES, "get_thread_sandbox") => self.get_thread_sandbox(input),
            (services::RUNTIMES, "sandbox_list_tools") => self.sandbox_list_tools(),
            (services::RUNTIMES, "sandbox_invoke_tool") => self.sandbox_invoke_tool(input),
            ("service.custom", "invoke_tool") => Ok(external_result()),
            ("service.jobs", "invoke_tool") => Ok(json!({
                "ok": true,
                "summary": "local job",
                "output": "local /home/pip",
                "backend_used": "local"
            })),
            _ => Err(HostError::new("unknown", "unknown call")),
        }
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

    fn session_project(&self, input: Value) -> Result<Value, HostError> {
        let request: GetSessionProjectReq = decode(input)?;
        encode(&SessionProjectRes {
            session_id: request.session_id,
            project: self.project.clone(),
        })
    }

    fn fs_ready(&self) -> Result<(), HostError> {
        if self.fs {
            Ok(())
        } else {
            Err(HostError::new(
                "service_not_found",
                "service 'service.fs_local' not found",
            ))
        }
    }

    fn fs_read(&self, input: Value) -> Result<Value, HostError> {
        self.fs_ready()?;
        let request: LocalFsReadReq = decode(input)?;
        let content = self.content(&request.path)?;
        let total_lines = content.lines().count() as u32;
        encode(&LocalFsReadRes {
            content: slice_lines(&content, request.start_line, request.end_line),
            total_lines,
        })
    }

    fn fs_write(&self, input: Value) -> Result<Value, HostError> {
        self.fs_ready()?;
        let request: LocalFsWriteReq = decode(input)?;
        self.files
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(request.path, request.content);
        Ok(Value::Null)
    }

    fn fs_edit(&self, input: Value) -> Result<Value, HostError> {
        self.fs_ready()?;
        let request: LocalFsEditReq = decode(input)?;
        let content = self.content(&request.path)?;
        let updated = content.replace(&request.old_text, &request.new_text);
        self.files
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(request.path, updated);
        Ok(Value::Null)
    }

    fn fs_list(&self, input: Value) -> Result<Value, HostError> {
        self.fs_ready()?;
        let request: LocalFsListReq = decode(input)?;
        let entries = self
            .files
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .iter()
            .filter(|(path, _)| path.starts_with(&request.path))
            .map(|(path, content)| LocalFileEntry {
                path: path.clone(),
                size_bytes: content.len() as u64,
                is_dir: false,
            })
            .collect();
        encode(&LocalFsListRes { entries })
    }

    fn fs_search(&self, input: Value) -> Result<Value, HostError> {
        self.fs_ready()?;
        let request: LocalFsSearchReq = decode(input)?;
        let needle = request.query.to_lowercase();
        let mut hits = Vec::new();
        for (path, content) in self
            .files
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .iter()
        {
            if !request.path.is_empty() && !path.starts_with(&request.path) {
                continue;
            }
            for (index, line) in content.lines().enumerate() {
                if line.to_lowercase().contains(&needle) {
                    hits.push(SearchHit {
                        path: path.clone(),
                        line_no: index as u32 + 1,
                        line: line.to_owned(),
                    });
                }
            }
        }
        encode(&LocalFsSearchRes { hits })
    }

    fn shell_run(&self, input: Value) -> Result<Value, HostError> {
        if !self.shell {
            return Err(HostError::new(
                "service_not_found",
                "service 'service.shell_local' not found",
            ));
        }
        let request: ShellRunReq = decode(input)?;
        encode(&ShellRunRes {
            stdout: format!("ran: {}", request.command),
            stderr: String::new(),
            exit_code: 0,
        })
    }

    fn get_thread_sandbox(&self, input: Value) -> Result<Value, HostError> {
        let session_id = input
            .get("session_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let runtime_id = match &self.sandbox {
            SandboxMode::Local => None,
            SandboxMode::Ready(id) | SandboxMode::Failing(id) => Some(id.clone()),
        };
        Ok(json!({
            "session_id": session_id,
            "runtime_id": runtime_id,
        }))
    }

    fn sandbox_list_tools(&self) -> Result<Value, HostError> {
        if matches!(self.sandbox, SandboxMode::Failing(_)) {
            return Err(HostError::new("sandbox_down", "sandbox unreachable"));
        }
        Ok(json!({
            "tools": [
                {
                    "name": "run_command",
                    "description": "sandbox run_command",
                    "parameters": { "type": "object" }
                },
                {
                    "name": "read_file",
                    "description": "sandbox read_file",
                    "parameters": { "type": "object" }
                },
                {
                    "name": "custom_tool",
                    "description": "sandbox colliding custom_tool",
                    "parameters": { "type": "object" }
                }
            ]
        }))
    }

    fn sandbox_invoke_tool(&self, input: Value) -> Result<Value, HostError> {
        let runtime_id = match &self.sandbox {
            SandboxMode::Failing(_) => {
                return Err(HostError::new("sandbox_down", "sandbox unreachable"));
            }
            SandboxMode::Ready(id) => Some(id.clone()),
            SandboxMode::Local => None,
        };
        let req: InvokeToolReq = decode(input)?;
        Ok(json!({
            "ok": true,
            "summary": format!("sandbox {}", req.tool_name),
            "output": format!("sandbox ran {}", req.tool_name),
            "backend_used": runtime_id,
            "exit_code": 0
        }))
    }

    fn vfs_read(&self, input: Value) -> Result<Value, HostError> {
        let request: ReadFileReq = decode(input)?;
        encode(&ReadFileRes {
            content: self
                .files
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .get(&request.path)
                .cloned(),
        })
    }

    fn vfs_write(&self, input: Value) -> Result<Value, HostError> {
        let request: WriteFileReq = decode(input)?;
        self.files
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(request.path, request.content);
        Ok(Value::Null)
    }

    fn vfs_list(&self, input: Value) -> Result<Value, HostError> {
        let request: ListFilesReq = decode(input)?;
        let files = self
            .files
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .keys()
            .filter(|path| path.starts_with(&request.prefix))
            .cloned()
            .collect();
        encode(&ListFilesRes { files })
    }

    fn vfs_snapshot(&self, _input: Value) -> Result<Value, HostError> {
        let files = self
            .files
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        encode(&SnapshotRes { files })
    }

    fn content(&self, path: &str) -> Result<String, HostError> {
        self.files
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(path)
            .cloned()
            .ok_or_else(|| HostError::new("file_not_found", format!("missing {path}")))
    }

    fn file(&self, path: &str) -> Option<String> {
        self.files
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(path)
            .cloned()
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

fn project() -> ProjectInfo {
    ProjectInfo {
        id: "p1".to_owned(),
        name: "demo".to_owned(),
        root_path: "/proj".to_owned(),
        git_branch: Some("main".to_owned()),
        changed_count: 0,
    }
}

fn code_result() -> Value {
    json!({
        "stdout": "code-ok",
        "stderr": "",
        "exit_code": 0,
        "files_modified": [],
        "files_deleted": [],
        "backend_used": "isolate"
    })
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
mod sandbox_disabled;
mod tool_mode;

fn call(host: &FakeHost, method: &str, input: Value) -> Result<Value, HostError> {
    block_on(api::dispatch(host, services::TOOLS, method, input))
}

fn invoke(host: &FakeHost, name: &str, arguments: Value) -> InvokeToolRes {
    let request = InvokeToolReq {
        session_id: "s1".to_owned(),
        tool_name: name.to_owned(),
        arguments,
        host_only: false,
    };
    decode(call(host, "invoke", encode(&request).unwrap()).unwrap()).unwrap()
}

fn list_defs(host: &FakeHost) -> ListToolsRes {
    decode(call(host, "list_defs", Value::Null).unwrap()).unwrap()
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
fn list_defs_exposes_builtin_coding_tools() {
    let host = FakeHost::new();
    let response = list_defs(&host);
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
}

#[test]
fn read_file_prefers_local_project() {
    let host = FakeHost::new();
    let response = invoke(&host, "read_file", json!({"path": "src/lib.rs"}));
    assert!(response.ok);
    assert_eq!(response.output, "alpha\nbeta");
    assert_eq!(response.file_path.as_deref(), Some("src/lib.rs"));
}

#[test]
fn read_file_supports_line_ranges() {
    let host = FakeHost::new();
    let response = invoke(
        &host,
        "read_file",
        json!({"path": "src/lib.rs", "start_line": 2, "end_line": 2}),
    );
    assert_eq!(response.output, "beta");
}

#[test]
fn read_file_falls_back_to_workspace() {
    let host = FakeHost::without_project();
    let response = invoke(&host, "read_file", json!({"path": "docs/readme.md"}));
    assert!(response.ok);
    assert_eq!(response.output, "beta docs");
}

#[test]
fn read_file_falls_back_when_local_fs_is_absent() {
    let host = FakeHost::without_fs();
    let response = invoke(&host, "read_file", json!({"path": "src/lib.rs"}));
    assert!(response.ok);
    assert_eq!(response.output, "alpha\nbeta");
}

#[test]
fn write_file_updates_local_project() {
    let host = FakeHost::new();
    let response = invoke(
        &host,
        "write_file",
        json!({"path": "src/new.rs", "content": "fn main() {}"}),
    );
    assert!(response.ok);
    assert_eq!(host.file("src/new.rs").as_deref(), Some("fn main() {}"));
}

#[test]
fn edit_file_returns_diff_counts() {
    let host = FakeHost::new();
    let response = invoke(
        &host,
        "edit_file",
        json!({"path": "src/lib.rs", "old_text": "alpha", "new_text": "gamma"}),
    );
    assert!(response.ok);
    assert_eq!(response.additions, 1);
    assert_eq!(response.deletions, 1);
}

#[test]
fn edit_file_edits_workspace_when_project_is_absent() {
    let host = FakeHost::without_project();
    let response = invoke(
        &host,
        "edit_file",
        json!({"path": "docs/readme.md", "old_text": "docs", "new_text": "notes"}),
    );
    assert!(response.ok);
    assert_eq!(host.file("docs/readme.md").as_deref(), Some("beta notes"));
}

#[test]
fn edit_file_reports_missing_snippet() {
    let host = FakeHost::without_project();
    let response = invoke(
        &host,
        "edit_file",
        json!({"path": "docs/readme.md", "old_text": "absent", "new_text": "x"}),
    );
    assert!(!response.ok);
    assert!(response.output.contains("not found"));
}

#[test]
fn list_and_search_use_local_project() {
    let host = FakeHost::new();
    let listing = invoke(&host, "list_files", json!({"path": "src"}));
    assert!(listing.ok);
    assert!(listing.output.contains("src/lib.rs"));
    let search = invoke(&host, "search_files", json!({"query": "BETA"}));
    assert!(search.ok);
    assert!(search.output.contains("docs/readme.md:1"));
}

#[test]
fn search_scans_workspace_snapshot() {
    let host = FakeHost::without_project();
    let response = invoke(
        &host,
        "search_files",
        json!({"query": "alpha", "path": "src"}),
    );
    assert!(response.ok);
    assert!(response.output.contains("src/lib.rs:1"));
}

#[test]
fn run_command_uses_local_shell() {
    let host = FakeHost::new();
    let response = invoke(&host, "run_command", json!({"command": "cargo test"}));
    assert!(response.ok);
    assert_eq!(response.output, "ran: cargo test");
}

#[test]
fn run_command_falls_back_to_codemode() {
    let host = FakeHost::without_shell();
    let response = invoke(
        &host,
        "run_command",
        json!({"command": "cargo test", "backend": "container", "timeout_ms": 240_000}),
    );
    assert!(response.ok);
    assert_eq!(response.output, "code-ok");
    assert_eq!(response.backend_used.as_deref(), Some("isolate"));
}

#[test]
fn code_exec_delegates_to_codemode() {
    let host = FakeHost::without_project();
    let response = invoke(&host, "code_exec", json!({"code": "print(1)"}));
    assert!(response.ok);
    assert_eq!(response.output, "code-ok");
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
fn invalid_arguments_return_failure() {
    let host = FakeHost::new();
    let response = invoke(&host, "read_file", json!({"wrong": true}));
    assert!(!response.ok);
    assert!(response.output.contains("invalid tool arguments"));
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

#[test]
fn sandbox_bound_session_merges_sandbox_and_host_tools_without_duplicate_run_command() {
    let host = FakeHost::with_sandbox("sandbox-router", false);
    register(&host, "dyna.jobs", "run_command", "service.jobs");
    register(&host, "plugin.custom", "custom_tool", "service.custom");
    let listed: ListToolsRes = decode(
        call(
            &host,
            "list_defs",
            json!({ "session_id": "s1", "host_only": false }),
        )
        .unwrap(),
    )
    .unwrap();
    let names: Vec<&str> = listed.tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(
        names.iter().filter(|&&name| name == "run_command").count(),
        1
    );
    let run_def = listed
        .tools
        .iter()
        .find(|t| t.name == "run_command")
        .unwrap();
    assert_eq!(run_def.description, "sandbox run_command");
    assert!(names.contains(&"read_file"));
    assert!(names.contains(&"custom_tool"));
    let custom_def = listed
        .tools
        .iter()
        .find(|t| t.name == "custom_tool")
        .unwrap();
    assert_eq!(custom_def.description, "external");
    assert!(!names.contains(&"write_file"));
    let host_only: ListToolsRes = decode(
        call(
            &host,
            "list_defs",
            json!({ "session_id": "s1", "host_only": true }),
        )
        .unwrap(),
    )
    .unwrap();
    assert!(host_only.tools.iter().any(|t| t.name == "write_file"));
    let run_res = invoke(&host, "run_command", json!({ "command": "pwd" }));
    assert!(run_res.ok);
    assert_eq!(run_res.output, "sandbox ran run_command");
    assert_eq!(run_res.backend_used.as_deref(), Some("sandbox-router"));
    let custom_res = invoke(&host, "custom_tool", json!({}));
    assert!(custom_res.ok);
    assert_eq!(custom_res.output, "external output");
}

#[test]
fn sandbox_error_never_falls_back_to_local_shell_or_fs() {
    let host = FakeHost::with_sandbox("incus", true);
    let list_err = call(&host, "list_defs", json!({ "session_id": "s1" }))
        .expect_err("sandbox list error must propagate");
    assert_eq!(list_err.code, "sandbox_down");
    let run_res = invoke(&host, "run_command", json!({ "command": "pwd" }));
    assert!(!run_res.ok);
    assert!(run_res.output.contains("sandbox unreachable"));
    assert!(!run_res.output.contains("ran: pwd"));
}

#[test]
fn host_only_invoke_bypasses_sandbox_routing() {
    let host = FakeHost::with_sandbox("sandbox-router", true);
    let request = InvokeToolReq {
        session_id: "s1".to_owned(),
        tool_name: "run_command".to_owned(),
        arguments: json!({ "command": "pwd" }),
        host_only: true,
    };
    let response: InvokeToolRes =
        decode(call(&host, "invoke", encode(&request).unwrap()).unwrap()).unwrap();
    assert!(response.ok);
    assert_eq!(response.output, "ran: pwd");
}
