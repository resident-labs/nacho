#![allow(clippy::unwrap_used)]

use std::sync::Arc;
use std::task::{Context as TaskContext, Poll, Waker};

use nacho_contracts::commands::CommandOutcome;
use nacho_kernel::{BoxFuture, Context, Kernel, KernelError, Manifest, Payload, PluginInstance};
use tokio::sync::Notify;

use super::compact_tests::stored_checkpoint;
use super::*;
use crate::DurableLoopNativePlugin;

const SERVICES: [&str; 4] = [
    services::SESSION,
    services::LLM,
    services::TOOLS,
    services::STORAGE,
];

struct Dependencies {
    persisted: Arc<FakeHost>,
    release_pending_exec: Option<Arc<Notify>>,
}

impl PluginInstance for Dependencies {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.dependencies".to_owned(),
            version: "0.0.0".to_owned(),
            provides: SERVICES.map(str::to_owned).to_vec(),
            requires: Vec::new(),
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            for service in SERVICES {
                let _ = ctx.provide_service(service)?;
            }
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
            let value = if input.body.is_empty() {
                Value::Null
            } else {
                input.parse_json()?
            };
            let pending_exec_saved = (service, method) == (services::SESSION, "save_checkpoint")
                && value["checkpoint"]["phase"]["phase"] == "pending_exec";
            let result = self
                .persisted
                .handle(service, method, value)
                .map_err(|error| KernelError::plugin(error.code, error.message))?;
            if let Some(release) = &self.release_pending_exec
                && pending_exec_saved
            {
                release.notified().await;
            }
            Payload::json(&result)
        })
    }
}

fn start_kernel(persisted: &Arc<FakeHost>, release_pending_exec: Option<Arc<Notify>>) -> Kernel {
    let kernel = Kernel::new();
    block_on(kernel.register_plugin(
        Arc::new(Dependencies {
            persisted: Arc::clone(persisted),
            release_pending_exec,
        }),
        Payload::empty(),
    ))
    .unwrap();
    block_on(kernel.register_plugin(Arc::new(DurableLoopNativePlugin::new()), Payload::empty()))
        .unwrap();
    kernel
}

async fn run(
    kernel: &Kernel,
    session_id: &str,
    prompt: &str,
    step_budget: Option<u32>,
) -> Result<Payload, KernelError> {
    let mut request = request(4, step_budget);
    request.session_id = session_id.to_owned();
    request.model_config.provider = "mock".to_owned();
    request.prompt = prompt.to_owned();
    kernel
        .call_service(services::LOOP, "run_turn", Payload::json(&request).unwrap())
        .await
}

fn call(kernel: &Kernel, method: &str, input: &Value) -> Result<Payload, KernelError> {
    block_on(kernel.call_service(services::LOOP, method, Payload::json(input).unwrap()))
}

fn status(kernel: &Kernel, session_id: &str) -> TurnStatusRes {
    call(kernel, "turn_status", &json!({"session_id": session_id}))
        .unwrap()
        .parse_json()
        .unwrap()
}

fn interrupt_pending_exec(persisted: &Arc<FakeHost>, session_id: &str) -> LoopCheckpoint {
    let kernel = start_kernel(persisted, Some(Arc::new(Notify::new())));
    let mut turn = std::pin::pin!(run(&kernel, session_id, "old prompt", None));
    let mut cx = TaskContext::from_waker(Waker::noop());
    assert!(turn.as_mut().poll(&mut cx).is_pending());
    assert!(status(&kernel, session_id).running);
    call(
        &kernel,
        "steer",
        &json!({"session_id": session_id, "content": "queued"}),
    )
    .unwrap();
    let checkpoint = stored_checkpoint(persisted);
    assert!(matches!(checkpoint.phase, LoopPhase::PendingExec { .. }));
    assert_eq!(checkpoint.step, 1);
    checkpoint
}

fn clear_via_command(kernel: &Kernel, session_id: &str) {
    let outcome: CommandOutcome = call(
        kernel,
        "run_command",
        &json!({"session_id": session_id, "name": "clear", "args": ""}),
    )
    .unwrap()
    .parse_json()
    .unwrap();
    assert_eq!(
        outcome.banner.as_deref(),
        Some("Started a new conversation")
    );
    assert_eq!(outcome.prompt, None);
}

#[test]
fn clear_after_restart_discards_pending_exec_but_keeps_log_and_steers() {
    let session_id = "interrupted-clear";
    let persisted = Arc::new(scripted_host());
    let before = interrupt_pending_exec(&persisted, session_id);
    let log = persisted.events.lock().unwrap().clone();
    assert!(!log.is_empty());

    let kernel = start_kernel(&persisted, None);
    assert!(!status(&kernel, session_id).running);
    clear_via_command(&kernel, session_id);
    assert_eq!(*persisted.events.lock().unwrap(), log);
    let cleared = stored_checkpoint(&persisted);
    assert_eq!(cleared.phase, LoopPhase::Idle);
    assert_eq!(cleared.step, 0);
    assert_eq!(cleared.turn_id, before.turn_id);
    assert!(cleared.messages.is_empty());

    let next: TurnRes = block_on(run(&kernel, session_id, "new prompt", None))
        .unwrap()
        .parse_json()
        .unwrap();
    assert_eq!(next.turn_id, before.turn_id + 1);
    assert!(matches!(next.phase, LoopPhase::Completed { .. }));
    let sent = requests(&persisted);
    assert_eq!(sent.len(), 2);
    assert_eq!(
        serde_json::to_value(&sent[1].messages).unwrap(),
        json!([
            json_message("user", "new prompt"),
            json_message("user", "queued")
        ])
    );
    assert!(persisted.invocations.lock().unwrap().is_empty());
}

#[test]
fn clear_during_a_live_turn_returns_busy_without_changing_the_checkpoint() {
    let session_id = "interrupted-live";
    let persisted = Arc::new(scripted_host());
    let release = Arc::new(Notify::new());
    let kernel = start_kernel(&persisted, Some(Arc::clone(&release)));
    let mut turn = std::pin::pin!(run(&kernel, session_id, "still running", None));
    let mut cx = TaskContext::from_waker(Waker::noop());
    assert!(matches!(turn.as_mut().poll(&mut cx), Poll::Pending));
    assert!(status(&kernel, session_id).running);
    let before = stored_checkpoint(&persisted);
    assert!(matches!(before.phase, LoopPhase::PendingExec { .. }));
    let error = call(&kernel, "clear", &json!({"session_id": session_id})).unwrap_err();
    assert!(matches!(error, KernelError::Plugin { code, .. } if code == "session_busy"));
    assert_eq!(
        serde_json::to_value(stored_checkpoint(&persisted)).unwrap(),
        serde_json::to_value(before).unwrap()
    );
    release.notify_one();
    let finished: TurnRes = block_on(turn).unwrap().parse_json().unwrap();
    assert!(matches!(finished.phase, LoopPhase::Completed { .. }));
}

#[test]
fn a_parked_turn_can_still_resume_without_clearing() {
    let session_id = "interrupted-parked";
    let persisted = Arc::new(scripted_host());
    let kernel = start_kernel(&persisted, None);
    let parked: TurnRes = block_on(run(&kernel, session_id, "park this", Some(1)))
        .unwrap()
        .parse_json()
        .unwrap();
    assert!(matches!(parked.phase, LoopPhase::PendingExec { .. }));
    assert!(!status(&kernel, session_id).running);
    let finished: TurnRes = call(&kernel, "resume", &json!({"session_id": session_id}))
        .unwrap()
        .parse_json()
        .unwrap();
    assert_eq!(
        finished.phase,
        LoopPhase::Completed {
            answer: "finished".to_owned()
        }
    );
    assert_eq!(finished.turn_id, parked.turn_id);
    assert_eq!(finished.steps_executed, 2);
    assert_eq!(persisted.invocations.lock().unwrap().len(), 1);
}

#[test]
fn mount_resets_only_stale_local_running_status() {
    let persisted = Arc::new(FakeHost::default());
    let status_key = |session: &str| ("loop_status".to_owned(), session.to_owned());
    let stale = status_key("stale");
    let remote = status_key("remote");
    let parked = status_key("parked");
    let invalid = status_key("invalid");
    let original = std::collections::BTreeMap::from([
        (
            stale.clone(),
            json!({"running": true, "step": 8, "detail": null}),
        ),
        (
            remote.clone(),
            json!({"running": true, "step": 2, "detail": "remote runtime"}),
        ),
        (parked.clone(), json!({"running": false, "step": 6})),
        (invalid.clone(), json!({"running": "invalid"})),
    ]);
    *persisted.storage.lock().unwrap() = original.clone();
    let _kernel = start_kernel(&persisted, None);
    let rows = persisted.storage.lock().unwrap();
    assert_eq!(
        rows[&stale],
        json!({"running": false, "step": 8, "detail": null})
    );
    for key in [remote, parked, invalid] {
        assert_eq!(rows[&key], original[&key]);
    }
}
