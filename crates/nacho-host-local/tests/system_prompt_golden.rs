#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::{Arc, Mutex};

use nacho_contracts::agent::{LoopPhase, RunTurnReq, TurnRes};
use nacho_contracts::llm::{CompleteReq, CompleteRes, ModelConfig, ToolDef};
use nacho_contracts::projects::{
    AddProjectReq, GitChangedFile, GitStatusRes, ProjectInfo, ProjectSessionReq,
};
use nacho_contracts::services;
use nacho_contracts::session::{CreateSessionReq, SessionMeta};
use nacho_host_local::{LocalWasmExecPlugin, SqliteStoragePlugin};
use nacho_kernel::{BoxFuture, Context, Kernel, KernelError, Manifest, Payload, PluginInstance};
use serde::Serialize;
use serde::de::DeserializeOwned;

struct CapturingLlmPlugin {
    requests: Arc<Mutex<Vec<CompleteReq>>>,
}

impl PluginInstance for CapturingLlmPlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.capturing-llm".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![services::LLM.to_owned()],
            requires: Vec::new(),
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let _ = ctx.provide_service(services::LLM)?;
            Ok(())
        })
    }

    fn invoke_service<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async move {
            if service != services::LLM || method != "complete" {
                return Err(KernelError::plugin("unknown", "unsupported llm method"));
            }
            let req: CompleteReq = input.parse_json()?;
            self.requests
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .push(req);
            Payload::json(&CompleteRes {
                content: "ok".to_owned(),
                tool_calls: Vec::new(),
                finish_reason: "stop".to_owned(),
                usage: None,
            })
        })
    }
}

struct StubGitLocalPlugin {
    status: GitStatusRes,
}

impl PluginInstance for StubGitLocalPlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.stub-git".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![services::GIT_LOCAL.to_owned()],
            requires: Vec::new(),
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let _ = ctx.provide_service(services::GIT_LOCAL)?;
            Ok(())
        })
    }

    fn invoke_service<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        _input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        let status = self.status.clone();
        Box::pin(async move {
            if service != services::GIT_LOCAL || method != "status" {
                return Err(KernelError::plugin("unknown", "unsupported git method"));
            }
            Payload::json(&status)
        })
    }
}

async fn boot_golden_kernel() -> (Kernel, Arc<Mutex<Vec<CompleteReq>>>) {
    let kernel = Kernel::new();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let git_status = GitStatusRes {
        is_repo: true,
        branch: Some("feat/hooks".to_owned()),
        files: vec![
            GitChangedFile {
                path: "src/lib.rs".to_owned(),
                status: "M".to_owned(),
                additions: 4,
                deletions: 1,
            },
            GitChangedFile {
                path: "src/main.rs".to_owned(),
                status: "M".to_owned(),
                additions: 6,
                deletions: 1,
            },
        ],
        total_additions: 10,
        total_deletions: 2,
    };
    let plugins: Vec<Arc<dyn PluginInstance>> = vec![
        Arc::new(SqliteStoragePlugin::in_memory().unwrap()),
        Arc::new(LocalWasmExecPlugin::new()),
        Arc::new(StubGitLocalPlugin { status: git_status }),
        Arc::new(CapturingLlmPlugin {
            requests: Arc::clone(&requests),
        }),
        Arc::new(session_log::SessionLogNativePlugin::new()),
        Arc::new(nacho_codemode::CodeModeNativePlugin::new()),
        Arc::new(nacho_projects::ProjectsNativePlugin::new()),
        Arc::new(nacho_tools_core::ToolsCoreNativePlugin::new()),
        Arc::new(nacho_orchestration::OrchestrationNativePlugin::new()),
        Arc::new(nacho_swarm::SwarmNativePlugin::new()),
        Arc::new(nacho_plugin_devtools::PluginDevtoolsNativePlugin::new()),
        Arc::new(nacho_durable_loop::DurableLoopNativePlugin::new()),
    ];
    for plugin in plugins {
        kernel
            .register_plugin(plugin, Payload::empty())
            .await
            .unwrap();
    }
    (kernel, requests)
}

async fn call_json<Req: Serialize, Res: DeserializeOwned>(
    kernel: &Kernel,
    service: &str,
    method: &str,
    req: &Req,
) -> Res {
    let out = kernel
        .call_service(service, method, Payload::json(req).unwrap())
        .await
        .unwrap();
    out.parse_json().unwrap()
}

fn capturing_model() -> ModelConfig {
    ModelConfig {
        provider: "capturing-test".to_owned(),
        model: "test-model".to_owned(),
        base_url: None,
        api_key: None,
        max_tokens: None,
        reasoning_effort: None,
    }
}

fn legacy_system_prompt(project: Option<&ProjectInfo>, tools: &[ToolDef]) -> String {
    let names: Vec<&str> = tools.iter().map(|tool| tool.name.as_str()).collect();
    let has_shell = names.contains(&"run_command");
    let verify = if has_shell {
        "and use run_command to verify your work."
    } else {
        "and use code_exec when you need to run code."
    };
    let tool_list = if names.is_empty() {
        "read_file, write_file, edit_file, list_files, search_files, code_exec".to_owned()
    } else {
        names.join(", ")
    };
    let mut prompt = format!(
        "You are Nacho, an autonomous coding agent. Inspect the project before changing it, \
         prefer edit_file for surgical changes, {verify} Available tools: {tool_list}. \
         On remote runtimes, fast file and POSIX shell commands run instantly in a lightweight \
         isolate; compilers, test suites, and native toolchains (cargo, npm, pytest, git) \
         escalate automatically to an on-demand Linux container (or pass backend: \"container\" \
         with an optional timeout_ms)."
    );
    if let Some(project) = project {
        prompt.push_str(&format!(
            "\nActive project: {} at {}.",
            project.name, project.root_path
        ));
        if let Some(branch) = &project.git_branch {
            prompt.push_str(&format!(" Git branch: {branch}."));
        }
        if project.changed_count > 0 {
            prompt.push_str(&format!(" {} files changed.", project.changed_count));
        }
    }
    legacy_append_orchestration_hints(&mut prompt, &names);
    prompt
}

fn legacy_append_orchestration_hints(prompt: &mut String, names: &[&str]) {
    if names.contains(&"delegate_task") {
        prompt.push_str(
            "\nOrchestration: use delegate_task (with role and async/wait mode) to spawn \
             isolated subagents, task_status/task_cancel to manage them, and launch_thread, \
             list_threads, read_thread, send_to_thread, and wait_thread to coordinate across \
             top-level threads.",
        );
    }
    if names.contains(&"swarm_add") {
        prompt.push_str(
            "\nSwarm: when coordinating a multi-agent swarm, use swarm_title to name the goal, \
             swarm_add to spawn named workers (or n copies / sharded tasks), swarm_post with \
             @mentions or @all to communicate on the shared board, swarm_read and swarm_status \
             to check progress, and swarm_kill to retire finished workers.",
        );
    }
    if names.contains(&"nacho_docs")
        || names.contains(&"plugin_list")
        || names.contains(&"ui_set_theme")
    {
        prompt.push_str(
            "\nSelf-extensibility: you are running inside Nacho, a live hot-swappable Cordis \
             microkernel where UI surfaces, themes, layouts, tools, and integrations are equal \
             plugins (docs: https://github.com/OlaHulleberg/nacho/tree/main/docs). When asked \
             to customize Nacho, live-edit the UI/theme, or build/load/toggle/install plugins, \
             call nacho_docs first for exact contracts and recipes, use ui_* tools for instant \
             live edits, or plugin_scaffold + wasm32-wasip2 build + plugin_load_file/wasm for \
             stateful WASM plugins.",
        );
    }
}

async fn run_capturing_turn(kernel: &Kernel, session_id: &str) {
    let _: SessionMeta = call_json(
        kernel,
        services::SESSION,
        "create_session",
        &CreateSessionReq {
            id: session_id.to_owned(),
            title: session_id.to_owned(),
        },
    )
    .await;
    let res: TurnRes = call_json(
        kernel,
        services::LOOP,
        "run_turn",
        &RunTurnReq {
            session_id: session_id.to_owned(),
            prompt: "hello".to_owned(),
            images: Vec::new(),
            model_config: capturing_model(),
            max_steps: 4,
            step_budget: None,
        },
    )
    .await;
    assert_eq!(
        res.phase,
        LoopPhase::Completed {
            answer: "ok".to_owned()
        }
    );
}

#[tokio::test]
async fn assembled_system_prompt_matches_legacy_verbatim_with_and_without_project() {
    let (kernel, requests) = boot_golden_kernel().await;

    run_capturing_turn(&kernel, "sess-no-project").await;

    let project: ProjectInfo = call_json(
        &kernel,
        services::PROJECTS,
        "add",
        &AddProjectReq {
            path: "/work/demo".to_owned(),
            name: Some("demo".to_owned()),
        },
    )
    .await;
    let _ = kernel
        .call_service(
            services::PROJECTS,
            "bind_session",
            Payload::json(&ProjectSessionReq {
                session_id: "sess-with-project".to_owned(),
                project_id: project.id.clone(),
            })
            .unwrap(),
        )
        .await
        .unwrap();

    run_capturing_turn(&kernel, "sess-with-project").await;

    let captured = requests.lock().unwrap().clone();
    assert_eq!(captured.len(), 2);

    assert_eq!(captured[0].messages[0].role, "system");
    assert_eq!(
        captured[0].messages[0].content,
        legacy_system_prompt(None, &captured[0].tools)
    );
    assert!(!captured[0].messages[0].content.contains("Active project:"));

    assert_eq!(captured[1].messages[0].role, "system");
    assert_eq!(
        captured[1].messages[0].content,
        legacy_system_prompt(Some(&project), &captured[1].tools)
    );
    assert!(
        captured[1].messages[0]
            .content
            .contains("Active project: demo at /work/demo. Git branch: feat/hooks. 2 files changed.")
    );
}
