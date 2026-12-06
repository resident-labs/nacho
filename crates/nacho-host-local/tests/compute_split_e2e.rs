use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use nacho_contracts::agent::{LoopPhase, TurnRes};
use nacho_contracts::compute::{
    ComputeCapability, ComputeCapacityRes, ComputeEnsureReq, ComputeEnsureRes, ComputeProvider,
    ComputeSessionReq, ComputeState, ComputeStatus, ComputeTier, ProviderAdmission,
    RegisterComputeProviderReq, SessionComputeRes, SetSessionComputeReq,
};
use nacho_contracts::projects::{AddProjectReq, ListProjectsRes, ProjectInfo, SelectProjectReq};
use nacho_contracts::protocol::PluginUnloadReq;
use nacho_contracts::runtime::{
    GetThreadRuntimeReq, RegisterRuntimeReq, RuntimeReadiness, RuntimeTarget,
    SetDefaultRuntimeReq, SetThreadRuntimeReq, ThreadRuntimeRes,
};
use nacho_contracts::services;
use nacho_contracts::session::CreateSessionReq;
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes, ListToolsReq, ListToolsRes};
use nacho_host_local::boot_full_kernel;
use nacho_kernel::{
    BoxFuture, Context, Kernel, KernelError, Manifest, Payload, PluginInstance, PluginState,
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

async fn call_json<T: DeserializeOwned>(
    kernel: &Kernel,
    service: &str,
    method: &str,
    body: &Value,
) -> Result<T, Box<dyn Error>> {
    let payload = if body.is_null() {
        Payload::empty()
    } else {
        Payload::json(body)?
    };
    let out = kernel.call_service(service, method, payload).await?;
    Ok(out.parse_json()?)
}

async fn call_void(
    kernel: &Kernel,
    service: &str,
    method: &str,
    body: &Value,
) -> Result<(), Box<dyn Error>> {
    let payload = if body.is_null() {
        Payload::empty()
    } else {
        Payload::json(body)?
    };
    let _ = kernel.call_service(service, method, payload).await?;
    Ok(())
}

async fn invoke_tool(
    kernel: &Kernel,
    session_id: &str,
    tool_name: &str,
    arguments: Value,
) -> Result<InvokeToolRes, Box<dyn Error>> {
    let req = InvokeToolReq {
        session_id: session_id.to_owned(),
        tool_name: tool_name.to_owned(),
        arguments,
        parent_call_id: None,
    };
    call_json(
        kernel,
        services::TOOLS,
        "invoke",
        &serde_json::to_value(req)?,
    )
    .await
}

fn temp_dir(label: &str) -> Result<PathBuf, Box<dyn Error>> {
    let dir = std::env::temp_dir().join(format!("nacho-compute-e2e-{label}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

async fn clear_all_projects(kernel: &Kernel) -> Result<(), Box<dyn Error>> {
    let listed: ListProjectsRes = call_json(kernel, services::PROJECTS, "list", &Value::Null).await?;
    for project in listed.projects {
        call_void(
            kernel,
            services::PROJECTS,
            "remove",
            &serde_json::to_value(SelectProjectReq {
                project_id: project.id,
            })?,
        )
        .await?;
    }
    Ok(())
}

async fn bind_project(
    kernel: &Kernel,
    session_id: &str,
    dir: &Path,
    name: &str,
) -> Result<(), Box<dyn Error>> {
    let add = AddProjectReq {
        path: dir.to_string_lossy().into_owned(),
        name: Some(name.to_owned()),
    };
    let project: ProjectInfo =
        call_json(kernel, services::PROJECTS, "add", &serde_json::to_value(add)?).await?;
    call_void(
        kernel,
        services::PROJECTS,
        "bind_session",
        &json!({ "session_id": session_id, "project_id": project.id }),
    )
    .await
}

fn remote_compute_caps() -> Vec<ComputeCapability> {
    vec![
        ComputeCapability::WorkspaceFiles,
        ComputeCapability::Shell,
        ComputeCapability::CodeExec,
        ComputeCapability::CodeExecJs,
    ]
}

struct MockRemoteCompute {
    invocations: Arc<Mutex<Vec<String>>>,
}

impl MockRemoteCompute {
    fn handle_call(&self, method: &str, input: Payload) -> Result<Payload, KernelError> {
        match method {
            "capacity" => Payload::json(&ComputeCapacityRes {
                admission: ProviderAdmission::Open,
                available_slots: None,
                active_sessions: 0,
            }),
            "ensure" => {
                let req: ComputeEnsureReq = input.parse_json()?;
                Payload::json(&ComputeEnsureRes {
                    session_id: req.session_id,
                    provider_id: "remote-mock".to_owned(),
                    service: "service.compute.remote-mock".to_owned(),
                    tier: ComputeTier::Container,
                    generation: Some("remote-gen-1".to_owned()),
                    workspace_id: None,
                    capabilities: remote_compute_caps(),
                    detail: None,
                })
            }
            "invoke_tool" => self.handle_invoke(input),
            "status" => {
                let req: ComputeSessionReq = input.parse_json()?;
                Payload::json(&ComputeStatus {
                    session_id: req.session_id,
                    runtime_id: "remote-mock".to_owned(),
                    state: ComputeState::Awake,
                    ..ComputeStatus::default()
                })
            }
            "clear" => Ok(Payload::empty()),
            _ => Err(KernelError::plugin("unknown_method", method)),
        }
    }

    fn handle_invoke(&self, input: Payload) -> Result<Payload, KernelError> {
        let req: InvokeToolReq = input.parse_json()?;
        self.invocations
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(req.tool_name.clone());
        Payload::json(&InvokeToolRes {
            ok: true,
            summary: format!("remote {}", req.tool_name),
            output: "remote-mock-output".to_owned(),
            file_path: None,
            additions: 0,
            deletions: 0,
            backend_used: Some("remote-mock".to_owned()),
            exit_code: Some(0),
            run_id: None,
            images: Vec::new(),
        })
    }
}

impl PluginInstance for MockRemoteCompute {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.compute.remote-mock".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec!["service.compute.remote-mock".to_owned()],
            requires: vec![services::COMPUTE.to_owned()],
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let _ = ctx.provide_service("service.compute.remote-mock")?;
            let req = RegisterComputeProviderReq {
                provider: ComputeProvider {
                    id: "remote-mock".to_owned(),
                    plugin_id: "test.compute.remote-mock".to_owned(),
                    service: "service.compute.remote-mock".to_owned(),
                    label: "Remote Mock".to_owned(),
                    description: "Mock remote compute provider".to_owned(),
                    tier: ComputeTier::Container,
                    priority: 100,
                    admission: ProviderAdmission::Open,
                    capabilities: remote_compute_caps(),
                    container_capabilities: None,
                    status_detail: None,
                },
            };
            let _ = ctx
                .call_service(services::COMPUTE, "register", Payload::json(&req)?)
                .await?;
            Ok(())
        })
    }

    fn invoke_service<'a>(
        &'a self,
        _service: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async move { self.handle_call(method, input) })
    }
}

struct MockRemoteRuntime {
    turn_calls: Arc<AtomicUsize>,
}

impl PluginInstance for MockRemoteRuntime {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.runtime.remote-mock".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec!["service.runtime.remote-mock".to_owned()],
            requires: vec![services::RUNTIMES.to_owned()],
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let _ = ctx.provide_service("service.runtime.remote-mock")?;
            let req = RegisterRuntimeReq {
                target: RuntimeTarget {
                    id: "remote-mock".to_owned(),
                    plugin_id: "test.runtime.remote-mock".to_owned(),
                    service: "service.runtime.remote-mock".to_owned(),
                    label: "Remote Mock".to_owned(),
                    icon: "cloud".to_owned(),
                    description: "Mock remote loop runtime".to_owned(),
                    priority: 90,
                    readiness: RuntimeReadiness::Ready,
                    status_detail: None,
                    connect_action: None,
                    connect_label: None,
                    disconnect_action: None,
                    deploy_plan: None,
                    auth_prompt: None,
                    inventory: None,
                },
            };
            let _ = ctx
                .call_service(services::RUNTIMES, "register", Payload::json(&req)?)
                .await?;
            Ok(())
        })
    }

    fn invoke_service<'a>(
        &'a self,
        _service: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async move {
            match method {
                "run_turn" | "resume" => {
                    self.turn_calls.fetch_add(1, Ordering::SeqCst);
                    Payload::json(&json!({
                        "session_id": "s-pinned",
                        "turn_id": 1,
                        "step": 1,
                        "phase": { "phase": "completed", "answer": "remote" },
                        "steps_executed": 1
                    }))
                }
                "status" => {
                    let req: ComputeSessionReq = input.parse_json()?;
                    Payload::json(&ComputeStatus {
                        session_id: req.session_id,
                        runtime_id: "remote-mock".to_owned(),
                        state: ComputeState::None,
                        ..ComputeStatus::default()
                    })
                }
                _ => Err(KernelError::plugin("unknown_method", method)),
            }
        })
    }
}

async fn verify_active_project_parity(kernel: &Kernel) -> Result<(), Box<dyn Error>> {
    let temp = temp_dir("parity")?;
    bind_project(kernel, "s-project", &temp, "parity-proj").await?;
    let wrote = invoke_tool(
        kernel,
        "s-project",
        "write_file",
        json!({ "path": "note.txt", "content": "hello world" }),
    )
    .await?;
    assert!(wrote.ok);
    let edited = invoke_tool(
        kernel,
        "s-project",
        "edit_file",
        json!({ "path": "note.txt", "old_text": "world", "new_text": "compute" }),
    )
    .await?;
    assert!(edited.ok);
    let read = invoke_tool(kernel, "s-project", "read_file", json!({ "path": "note.txt" })).await?;
    assert!(read.ok && read.output == "hello compute");
    let ran = invoke_tool(
        kernel,
        "s-project",
        "run_command",
        json!({ "command": "cat note.txt", "description": "Read note" }),
    )
    .await?;
    assert!(ran.ok && ran.output.contains("hello compute"));
    let _ = fs::remove_dir_all(&temp);
    Ok(())
}

async fn verify_no_project_parity(kernel: &Kernel) -> Result<(), Box<dyn Error>> {
    clear_all_projects(kernel).await?;
    let wrote = invoke_tool(
        kernel,
        "s-vfs",
        "write_file",
        json!({ "path": "mem.txt", "content": "alpha\nbeta" }),
    )
    .await?;
    assert!(wrote.ok);
    let read = invoke_tool(kernel, "s-vfs", "read_file", json!({ "path": "mem.txt" })).await?;
    assert!(read.ok && read.output == "alpha\nbeta");
    let search = invoke_tool(kernel, "s-vfs", "search_files", json!({ "query": "beta" })).await?;
    assert!(search.ok && search.output.contains("mem.txt:2"));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn local_active_project_and_no_project_parity() -> Result<(), Box<dyn Error>> {
    let (kernel, _rpc) = boot_full_kernel(None).await?;
    let status = kernel.status();
    assert!(
        status
            .plugins
            .iter()
            .any(|p| p.id == "nacho.compute.registry" && p.state == PluginState::Active)
    );
    assert!(
        status
            .plugins
            .iter()
            .any(|p| p.id == "nacho.compute.local" && p.state == PluginState::Active)
    );
    verify_no_project_parity(&kernel).await?;
    verify_active_project_parity(&kernel).await?;
    Ok(())
}

async fn unload_local_exec_plugins(kernel: &Kernel) -> Result<(), Box<dyn Error>> {
    for plugin_id in [
        "nacho.compute.local",
        "nacho.codemode",
        "nacho.host.exec-local-wasm",
    ] {
        let req = PluginUnloadReq {
            plugin_id: plugin_id.to_owned(),
        };
        call_void(
            kernel,
            services::KERNEL_CONTROL,
            "unload_plugin",
            &serde_json::to_value(&req)?,
        )
        .await?;
    }
    Ok(())
}

async fn verify_unbound_tools_fail_closed(
    kernel: &Kernel,
    session_id: &str,
) -> Result<(), Box<dyn Error>> {
    let temp = temp_dir("fail-closed")?;
    fs::write(temp.join("secret.txt"), "HOST_SECRET")?;
    bind_project(kernel, session_id, &temp, "secret-proj").await?;

    let defs: ListToolsRes = call_json(
        kernel,
        services::TOOLS,
        "list_defs",
        &serde_json::to_value(ListToolsReq {
            session_id: Some(session_id.to_owned()),
            parent_call_id: None,
        })?,
    )
    .await?;
    for builtin in [
        "read_file",
        "write_file",
        "edit_file",
        "list_files",
        "search_files",
        "run_command",
        "code_exec",
    ] {
        assert!(!defs.tools.iter().any(|t| t.name == builtin));
    }
    let read = invoke_tool(kernel, session_id, "read_file", json!({ "path": "secret.txt" })).await?;
    assert!(!read.ok && read.output.contains("compute_unavailable"));
    assert!(!read.output.contains("HOST_SECRET"));
    let shell = invoke_tool(
        kernel,
        session_id,
        "run_command",
        json!({ "command": "touch leaked.txt", "description": "Attempt shell" }),
    )
    .await?;
    assert!(!shell.ok && shell.output.contains("compute_unavailable"));
    assert!(!temp.join("leaked.txt").exists());
    let _ = fs::remove_dir_all(&temp);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn unloading_local_compute_and_codemode_keeps_loop_active_and_fails_tools_closed()
-> Result<(), Box<dyn Error>> {
    let (kernel, _rpc) = boot_full_kernel(None).await?;
    unload_local_exec_plugins(&kernel).await?;
    assert!(
        kernel
            .status()
            .plugins
            .iter()
            .any(|p| p.id == "nacho.durable-loop" && p.state == PluginState::Active)
    );
    let create = CreateSessionReq {
        id: "s-no-compute".to_owned(),
        title: "No Compute".to_owned(),
    };
    call_void(
        &kernel,
        services::SESSION,
        "create_session",
        &serde_json::to_value(create)?,
    )
    .await?;
    let turn: TurnRes = call_json(
        &kernel,
        services::LOOP,
        "run_turn",
        &json!({
            "session_id": "s-no-compute",
            "prompt": "hello",
            "model_config": { "provider": "mock", "model": "mock-default" }
        }),
    )
    .await?;
    assert!(matches!(turn.phase, LoopPhase::Completed { .. }));
    verify_unbound_tools_fail_closed(&kernel, "s-no-compute").await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn session_with_remote_compute_binding_never_hits_compute_local()
-> Result<(), Box<dyn Error>> {
    let (kernel, _rpc) = boot_full_kernel(None).await?;
    let invocations = Arc::new(Mutex::new(Vec::new()));
    kernel
        .register_plugin(
            Arc::new(MockRemoteCompute {
                invocations: Arc::clone(&invocations),
            }),
            Payload::empty(),
        )
        .await?;
    let temp = temp_dir("remote-bind")?;
    fs::write(temp.join("local.txt"), "LOCAL_ONLY_CONTENT")?;
    bind_project(&kernel, "s-remote", &temp, "local-proj").await?;
    let bind = SetSessionComputeReq {
        session_id: "s-remote".to_owned(),
        provider_id: Some("remote-mock".to_owned()),
    };
    call_void(
        &kernel,
        services::COMPUTE,
        "set_session_compute",
        &serde_json::to_value(bind)?,
    )
    .await?;
    let read = invoke_tool(&kernel, "s-remote", "read_file", json!({ "path": "local.txt" })).await?;
    assert!(read.ok && read.output == "remote-mock-output");
    let run = invoke_tool(
        &kernel,
        "s-remote",
        "run_command",
        json!({ "command": "touch local-side-effect.txt", "description": "Remote shell" }),
    )
    .await?;
    assert!(run.ok && run.output == "remote-mock-output");
    assert!(!temp.join("local-side-effect.txt").exists());
    assert_eq!(
        *invocations.lock().unwrap_or_else(|e| e.into_inner()),
        vec!["read_file".to_owned(), "run_command".to_owned()]
    );
    let _ = fs::remove_dir_all(&temp);
    Ok(())
}

async fn verify_pinned_switch_rejected(
    kernel: &Kernel,
    remote_turns: &AtomicUsize,
) -> Result<(), Box<dyn Error>> {
    let switch_req = SetThreadRuntimeReq {
        session_id: "s-pinned".to_owned(),
        runtime_id: "remote-mock".to_owned(),
    };
    let Err(switch_err) = kernel
        .call_service(
            services::RUNTIMES,
            "set_thread_runtime",
            Payload::json(&switch_req)?,
        )
        .await
    else {
        return Err("switch must be rejected when compute pin exists".into());
    };
    assert!(switch_err.to_string().contains("incompatible_compute_pin"));
    let current: ThreadRuntimeRes = call_json(
        kernel,
        services::RUNTIMES,
        "get_thread_runtime",
        &serde_json::to_value(GetThreadRuntimeReq {
            session_id: "s-pinned".to_owned(),
        })?,
    )
    .await?;
    assert_eq!(current.runtime_id, "local");
    call_void(
        kernel,
        services::RUNTIMES,
        "set_default",
        &serde_json::to_value(SetDefaultRuntimeReq {
            runtime_id: "remote-mock".to_owned(),
        })?,
    )
    .await?;
    let Err(turn_err) = kernel
        .call_service(
            services::RUNTIMES,
            "run_turn",
            Payload::json(&json!({
                "session_id": "s-pinned",
                "prompt": "hi",
                "model_config": { "provider": "mock", "model": "mock-default" }
            }))?,
        )
        .await
    else {
        return Err("run_turn must reject incompatible compute pin".into());
    };
    assert!(turn_err.to_string().contains("incompatible_compute_pin"));
    assert_eq!(remote_turns.load(Ordering::SeqCst), 0);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn loop_runtime_switch_with_incompatible_compute_pin_is_rejected_before_allocation()
-> Result<(), Box<dyn Error>> {
    let (kernel, _rpc) = boot_full_kernel(None).await?;
    clear_all_projects(&kernel).await?;
    let remote_turns = Arc::new(AtomicUsize::new(0));
    kernel
        .register_plugin(
            Arc::new(MockRemoteRuntime {
                turn_calls: Arc::clone(&remote_turns),
            }),
            Payload::empty(),
        )
        .await?;
    let wrote = invoke_tool(
        &kernel,
        "s-pinned",
        "write_file",
        json!({ "path": "pin.txt", "content": "pinned" }),
    )
    .await?;
    assert!(wrote.ok);
    let bound: SessionComputeRes = call_json(
        &kernel,
        services::COMPUTE,
        "get_session_compute",
        &json!({ "session_id": "s-pinned" }),
    )
    .await?;
    assert!(bound.pin.is_some());
    verify_pinned_switch_rejected(&kernel, &remote_turns).await?;
    Ok(())
}
