#![cfg(unix)]

use std::error::Error;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use nacho_contracts::agent::{CancelRequestedPayload, LoopCheckpoint, LoopPhase, TurnRes};
use nacho_contracts::projects::ProjectInfo;
use nacho_contracts::session::CheckpointGetRes;
use nacho_contracts::{services, topics};
use nacho_host_local::boot_full_kernel_with_options;
use nacho_kernel::{BoxFuture, Context, Kernel, KernelError, Manifest, Payload, PluginInstance};
use serde_json::{Value, json};

const SESSION_ID: &str = "foreground-stop";
const LLM_ID: &str = "nacho.llm";

#[derive(Default)]
struct ShellMockModel(Mutex<Vec<CancelRequestedPayload>>);

impl PluginInstance for ShellMockModel {
    fn describe(&self) -> Manifest {
        Manifest {
            id: LLM_ID.to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![services::LLM.to_owned()],
            requires: Vec::new(),
        }
    }

    fn mount<'a>(&'a self, ctx: Context, _: Payload) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            ctx.provide_service(services::LLM)?;
            ctx.subscribe(topics::AGENT_CANCEL_REQUESTED)?;
            Ok(())
        })
    }

    fn invoke_service<'a>(
        &'a self,
        _: &'a str,
        method: &'a str,
        _: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async move {
            assert_eq!(method, "complete");
            Payload::json(&json!({
                "content": "",
                "tool_calls": [{
                    "id": "shell-call",
                    "name": "run_command",
                    "arguments": json!({
                        "command": "printf started > started; sleep 12; printf finished > finished",
                        "timeout_ms": 20_000,
                    }).to_string(),
                }],
                "finish_reason": "tool_calls",
            }))
        })
    }

    fn on_event<'a>(&'a self, _: &'a str, data: Payload) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let request = data.parse_json()?;
            self.0
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .push(request);
            Ok(())
        })
    }
}

async fn call(
    kernel: &Kernel,
    svc: &str,
    method: &str,
    body: Value,
) -> Result<Payload, KernelError> {
    kernel
        .call_service(svc, method, Payload::json(&body)?)
        .await
}

async fn setup_project(kernel: &Kernel, path: &Path) -> Result<(), KernelError> {
    call(
        kernel,
        services::SESSION,
        "create_session",
        json!({ "id": SESSION_ID, "title": "Stop" }),
    )
    .await?;
    let project: ProjectInfo = call(kernel, services::PROJECTS, "add", json!({ "path": path }))
        .await?
        .parse_json()?;
    call(
        kernel,
        services::PROJECTS,
        "bind_session",
        json!({ "session_id": SESSION_ID, "project_id": project.id }),
    )
    .await?;
    Ok(())
}

async fn stop_started_tool(kernel: &Kernel, project: &Path) -> Result<(), Box<dyn Error>> {
    let started = project.join("started");
    tokio::time::timeout(Duration::from_secs(5), async {
        while !started.is_file() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    call(
        kernel,
        services::RUNTIMES,
        "cancel_turn",
        json!({ "session_id": SESSION_ID }),
    )
    .await?;
    Ok(())
}

async fn stop_idle_checkpoint(kernel: &Kernel) -> Result<(), Box<dyn Error>> {
    let saved: CheckpointGetRes = call(
        kernel,
        services::SESSION,
        "get_checkpoint",
        json!({ "session_id": SESSION_ID }),
    )
    .await?
    .parse_json()?;
    let mut checkpoint: LoopCheckpoint =
        serde_json::from_value(saved.checkpoint.ok_or("expected a saved Stop checkpoint")?)?;
    checkpoint.phase = LoopPhase::Idle;
    call(
        kernel,
        services::SESSION,
        "save_checkpoint",
        json!({ "session_id": SESSION_ID, "checkpoint": checkpoint }),
    )
    .await?;
    call(
        kernel,
        services::RUNTIMES,
        "cancel_turn",
        json!({ "session_id": SESSION_ID }),
    )
    .await?;
    Ok(())
}

async fn stop_foreground_shell(project: &Path) -> Result<(), Box<dyn Error>> {
    let (kernel, _) = boot_full_kernel_with_options(None, true).await?;
    let mock = Arc::new(ShellMockModel::default());
    kernel.reload_plugin(LLM_ID, mock.clone(), None).await?;
    setup_project(&kernel, project).await?;
    let turn = call(
        &kernel,
        services::RUNTIMES,
        "run_turn",
        json!({
            "session_id": SESSION_ID,
            "prompt": "Run the foreground shell fixture",
            "model_config": { "provider": "mock", "model": "mock" },
            "max_steps": 2,
        }),
    );
    let (turn, stopped) = tokio::join!(turn, stop_started_tool(&kernel, project));
    stopped?;
    let turn: TurnRes = turn?.parse_json()?;
    assert_eq!(
        turn.phase,
        LoopPhase::Completed {
            answer: "Stopped.".to_owned()
        }
    );
    assert!(!project.join("finished").exists());
    stop_idle_checkpoint(&kernel).await?;
    assert_eq!(
        mock.0
            .lock()
            .map_err(|_| "cancel request recorder poisoned")?
            .as_slice(),
        [
            CancelRequestedPayload {
                session_id: SESSION_ID.to_owned(),
                turn_id: Some(turn.turn_id)
            },
            CancelRequestedPayload {
                session_id: SESSION_ID.to_owned(),
                turn_id: None
            },
        ]
    );
    Ok(())
}

#[tokio::test]
async fn stopping_a_turn_cancels_the_running_stock_shell() -> Result<(), Box<dyn Error>> {
    let path = std::env::temp_dir().join(format!("nacho-foreground-stop-{}", std::process::id()));
    std::fs::create_dir(&path)?;
    let result = stop_foreground_shell(&path).await;
    std::fs::remove_dir_all(path)?;
    result
}
