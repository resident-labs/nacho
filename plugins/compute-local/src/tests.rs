#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Mutex;

use nacho_contracts::compute::{
    ComputeCapability, ComputeCapacityRes, ComputeEnsureReq, ComputeEnsureRes, ComputeSessionReq,
    ComputeState, ComputeStatus, ComputeTier, ProviderAdmission, RegisterComputeProviderReq,
    UnregisterComputeProviderReq,
};
use nacho_contracts::exec::{CodeModeRunReq, ExecBackendHint};
use nacho_contracts::projects::{
    LocalFileEntry, LocalFsListRes, LocalFsReadRes, LocalFsSearchRes, ProjectInfo, SearchHit,
    SessionProjectRes, ShellRunReq, ShellRunRes,
};
use nacho_contracts::services;
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes};
use nacho_contracts::workspace::{ListFilesRes, ReadFileRes, SnapshotRes, WriteFileReq};
use serde_json::{Value, json};

use crate::api;
use crate::host::{Host, HostError, HostFuture, encode};
use crate::manifest::{PROVIDER_ID, SERVICE};

#[derive(Default)]
struct FakeHost {
    project: Mutex<Option<ProjectInfo>>,
    workspace: Mutex<BTreeMap<String, String>>,
    active_services: Mutex<Vec<String>>,
    calls: Mutex<Vec<String>>,
    registered: Mutex<Option<RegisterComputeProviderReq>>,
    unregistered: Mutex<Option<UnregisterComputeProviderReq>>,
    last_shell_req: Mutex<Option<ShellRunReq>>,
    last_codemode_req: Mutex<Option<CodeModeRunReq>>,
}

impl FakeHost {
    fn with_codemode() -> Self {
        let host = Self::default();
        *host.active_services.lock().unwrap() = vec![services::CODEMODE.to_owned()];
        host
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }

    fn handle(&self, service: &str, method: &str, input: Value) -> Result<Value, HostError> {
        match (service, method) {
            (services::KERNEL_CONTROL, "status") => Ok(json!({
                "plugins": [],
                "active_services": self.active_services.lock().unwrap().clone()
            })),
            (services::COMPUTE, "register") => {
                *self.registered.lock().unwrap() = Some(serde_json::from_value(input).unwrap());
                Ok(Value::Null)
            }
            (services::COMPUTE, "unregister") => {
                *self.unregistered.lock().unwrap() = Some(serde_json::from_value(input).unwrap());
                Ok(Value::Null)
            }
            (services::PROJECTS, "get_session_project") => encode(&SessionProjectRes {
                session_id: input["session_id"].as_str().unwrap_or_default().to_owned(),
                project: self.project.lock().unwrap().clone(),
            }),
            (services::FS_LOCAL, _) => handle_fs_local(method),
            (services::SHELL_LOCAL, "run") => {
                *self.last_shell_req.lock().unwrap() = serde_json::from_value(input).ok();
                encode(&ShellRunRes {
                    exit_code: 0,
                    stdout: "local-shell-ok".to_owned(),
                    stderr: String::new(),
                })
            }
            (services::WORKSPACE, _) => self.handle_workspace(method, input),
            (services::CODEMODE, "run") => {
                *self.last_codemode_req.lock().unwrap() =
                    serde_json::from_value(input.clone()).ok();
                Ok(json!({
                    "exit_code": 0,
                    "stdout": format!("codemode:{}", input["language"].as_str().unwrap_or_default()),
                    "stderr": "",
                    "files_modified": [],
                    "files_deleted": [],
                    "backend_used": "local_wasm"
                }))
            }
            _ => Err(HostError::new("service_not_found", format!("{service}.{method}"))),
        }
    }

    fn handle_workspace(&self, method: &str, input: Value) -> Result<Value, HostError> {
        let mut files = self.workspace.lock().unwrap();
        match method {
            "write_file" => {
                let req: WriteFileReq = serde_json::from_value(input).unwrap();
                files.insert(req.path, req.content);
                Ok(Value::Null)
            }
            "read_file" => {
                let path = input["path"].as_str().unwrap_or_default();
                encode(&ReadFileRes {
                    content: files.get(path).cloned(),
                })
            }
            "list_files" => encode(&ListFilesRes {
                files: files.keys().cloned().collect(),
            }),
            "snapshot" => encode(&SnapshotRes {
                files: files.clone(),
            }),
            _ => Err(HostError::new("unknown_method", method)),
        }
    }
}

fn handle_fs_local(method: &str) -> Result<Value, HostError> {
    match method {
        "read" => encode(&LocalFsReadRes {
            content: "hello from local fs".to_owned(),
            total_lines: 1,
        }),
        "write" | "edit" => Ok(Value::Null),
        "list" => encode(&LocalFsListRes {
            entries: vec![LocalFileEntry {
                path: "README.md".to_owned(),
                is_dir: false,
                size_bytes: 12,
            }],
        }),
        "search" => encode(&LocalFsSearchRes {
            hits: vec![SearchHit {
                path: "README.md".to_owned(),
                line_no: 1,
                line: "match".to_owned(),
            }],
        }),
        _ => Err(HostError::new("unknown_method", method)),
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
            .unwrap()
            .push(format!("{service}.{method}"));
        let result = self.handle(service, method, input);
        Box::pin(async move { result })
    }
}

fn run<F: Future>(future: F) -> F::Output {
    let mut future = std::pin::pin!(future);
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    loop {
        if let std::task::Poll::Ready(value) = future.as_mut().poll(&mut context) {
            return value;
        }
    }
}

fn invoke(host: &FakeHost, tool_name: &str, arguments: Value) -> InvokeToolRes {
    let req = InvokeToolReq {
        session_id: "s1".to_owned(),
        tool_name: tool_name.to_owned(),
        arguments,
        parent_call_id: None,
    };
    let val = run(api::dispatch(
        host,
        SERVICE,
        "invoke_tool",
        encode(&req).unwrap(),
    ))
    .unwrap();
    serde_json::from_value(val).unwrap()
}

#[test]
fn mount_registers_and_unmount_unregisters() {
    let host = FakeHost::with_codemode();
    run(api::mount(&host)).unwrap();
    let reg = host.registered.lock().unwrap().clone().unwrap();
    assert_eq!(reg.provider.id, PROVIDER_ID);
    assert_eq!(reg.provider.tier, ComputeTier::Container);
    assert_eq!(reg.provider.priority, 100);
    assert_eq!(reg.provider.admission, ProviderAdmission::Open);
    assert_eq!(
        reg.provider.capabilities,
        vec![
            ComputeCapability::WorkspaceFiles,
            ComputeCapability::Shell,
            ComputeCapability::CodeExec,
            ComputeCapability::CodeExecJs,
        ]
    );

    run(api::unmount(&host)).unwrap();
    assert_eq!(
        host.unregistered.lock().unwrap().as_ref().unwrap().id,
        PROVIDER_ID
    );
}

#[test]
fn registers_priority_100_and_all_builtin_capabilities_regardless_of_mount_order() {
    let host = FakeHost::default();
    run(api::mount(&host)).unwrap();
    let reg = host.registered.lock().unwrap().clone().unwrap();
    assert_eq!(reg.provider.priority, 100);
    assert_eq!(
        reg.provider.capabilities,
        vec![
            ComputeCapability::WorkspaceFiles,
            ComputeCapability::Shell,
            ComputeCapability::CodeExec,
            ComputeCapability::CodeExecJs,
        ]
    );
}

#[test]
fn lifecycle_methods_report_open_container() {
    let host = FakeHost::default();
    let cap: ComputeCapacityRes = serde_json::from_value(
        run(api::dispatch(&host, SERVICE, "capacity", Value::Null)).unwrap(),
    )
    .unwrap();
    assert_eq!(cap.admission, ProviderAdmission::Open);

    let ensured: ComputeEnsureRes = serde_json::from_value(
        run(api::dispatch(
            &host,
            SERVICE,
            "ensure",
            encode(&ComputeEnsureReq {
                session_id: "s1".to_owned(),
                min_tier: None,
                required_capabilities: vec![],
            })
            .unwrap(),
        ))
        .unwrap(),
    )
    .unwrap();
    assert_eq!(ensured.provider_id, PROVIDER_ID);

    let session_req = encode(&ComputeSessionReq {
        session_id: "s1".to_owned(),
    })
    .unwrap();
    let status: ComputeStatus = serde_json::from_value(
        run(api::dispatch(&host, SERVICE, "status", session_req.clone())).unwrap(),
    )
    .unwrap();
    assert_eq!(status.state, ComputeState::None);
    run(api::dispatch(&host, SERVICE, "clear", session_req)).unwrap();
}

#[test]
fn active_project_routes_to_fs_local_and_shell_local() {
    let host = FakeHost::default();
    *host.project.lock().unwrap() = Some(ProjectInfo {
        id: "p1".to_owned(),
        name: "demo".to_owned(),
        root_path: "/tmp/demo".to_owned(),
        git_branch: None,
        changed_count: 0,
    });

    let read = invoke(&host, "read_file", json!({ "path": "README.md" }));
    assert_eq!(read.output, "hello from local fs");

    let write = invoke(&host, "write_file", json!({ "path": "a.txt", "content": "hi" }));
    assert!(write.ok);

    let edit = invoke(
        &host,
        "edit_file",
        json!({ "path": "a.txt", "old_text": "hi", "new_text": "bye" }),
    );
    assert!(edit.ok);

    let list = invoke(&host, "list_files", json!({}));
    assert!(list.output.contains("README.md"));

    let search = invoke(&host, "search_files", json!({ "query": "match" }));
    assert!(search.output.contains("README.md:1"));

    let cmd = invoke(&host, "run_command", json!({ "command": "echo hi" }));
    assert_eq!(cmd.output, "local-shell-ok");
    assert_eq!(cmd.backend_used.as_deref(), Some("local"));

    assert!(host.calls().iter().any(|call| call == "service.fs_local.read"));
    assert!(host.calls().iter().any(|call| call == "service.shell_local.run"));
    assert!(!host.calls().iter().any(|call| call.starts_with("service.workspace.")));
}

#[test]
fn no_project_routes_to_workspace_and_codemode() {
    let host = FakeHost::default();

    let write = invoke(
        &host,
        "write_file",
        json!({ "path": "notes.txt", "content": "alpha\nbeta" }),
    );
    assert!(write.ok);

    let read = invoke(&host, "read_file", json!({ "path": "notes.txt" }));
    assert_eq!(read.output, "alpha\nbeta");

    let edit = invoke(
        &host,
        "edit_file",
        json!({ "path": "notes.txt", "old_text": "alpha", "new_text": "gamma" }),
    );
    assert!(edit.ok);

    let list = invoke(&host, "list_files", json!({}));
    assert_eq!(list.output, "notes.txt");

    let search = invoke(&host, "search_files", json!({ "query": "gamma" }));
    assert!(search.output.contains("notes.txt:1: gamma"));

    let shell = invoke(&host, "run_command", json!({ "command": "ls" }));
    assert_eq!(shell.output, "codemode:shell");

    let code = invoke(&host, "code_exec", json!({ "code": "1+1", "language": "js" }));
    assert_eq!(code.output, "codemode:js");
    assert!(!host.calls().iter().any(|call| call.starts_with("service.fs_local.")));
    assert!(!host.calls().iter().any(|call| call.starts_with("service.shell_local.")));
}

#[test]
fn edit_file_rejects_empty_old_text_and_preserves_bytes() {
    let host = FakeHost::default();
    let write = invoke(
        &host,
        "write_file",
        json!({ "path": "guard.txt", "content": "original" }),
    );
    assert!(write.ok);

    let req = InvokeToolReq {
        session_id: "s1".to_owned(),
        tool_name: "edit_file".to_owned(),
        arguments: json!({ "path": "guard.txt", "old_text": "", "new_text": "x" }),
        parent_call_id: None,
    };
    let err = run(api::dispatch(
        &host,
        SERVICE,
        "invoke_tool",
        encode(&req).unwrap(),
    ))
    .unwrap_err();
    assert_eq!(err.code, "invalid_arguments");
    assert_eq!(
        host.workspace.lock().unwrap().get("guard.txt").map(String::as_str),
        Some("original")
    );
}

#[test]
fn run_command_forwards_cwd_and_requested_backend_tier() {
    let host = FakeHost::with_codemode();
    let res = invoke(
        &host,
        "run_command",
        json!({ "command": "pwd", "cwd": "packages/app", "backend": "container" }),
    );
    assert!(res.ok);
    let sent = host.last_codemode_req.lock().unwrap().clone().unwrap();
    assert_eq!(sent.language, "shell");
    assert_eq!(sent.cwd.as_deref(), Some("packages/app"));
    assert_eq!(sent.backend, ExecBackendHint::Container);

    let iso = invoke(
        &host,
        "run_command",
        json!({ "command": "ls", "cwd": "  ", "backend": "isolate" }),
    );
    assert!(iso.ok);
    let sent_iso = host.last_codemode_req.lock().unwrap().clone().unwrap();
    assert_eq!(sent_iso.cwd, None);
    assert_eq!(sent_iso.backend, ExecBackendHint::Isolate);

    *host.project.lock().unwrap() = Some(ProjectInfo {
        id: "p1".to_owned(),
        name: "demo".to_owned(),
        root_path: "/repo".to_owned(),
        git_branch: None,
        changed_count: 0,
    });
    let local_rel = invoke(
        &host,
        "run_command",
        json!({ "command": "pwd", "cwd": "sub/dir" }),
    );
    assert!(local_rel.ok);
    assert_eq!(
        host.last_shell_req.lock().unwrap().as_ref().unwrap().cwd,
        "/repo/sub/dir"
    );

    let local_abs = invoke(
        &host,
        "run_command",
        json!({ "command": "pwd", "cwd": "/tmp/work" }),
    );
    assert!(local_abs.ok);
    assert_eq!(
        host.last_shell_req.lock().unwrap().as_ref().unwrap().cwd,
        "/tmp/work"
    );
}
