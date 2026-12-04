#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context as TaskContext, Poll, Waker};

use nacho_contracts::services;
use nacho_kernel::{BoxFuture, Context, Kernel, KernelError, Manifest, Payload, PluginInstance};
use serde_json::json;

use super::DurableLoopNativePlugin;
use crate::tests::block_on;

const STUBBED: [&str; 4] = [
    services::SESSION,
    services::LLM,
    services::CODEMODE,
    services::STORAGE,
];

struct Stub {
    calls: Arc<AtomicUsize>,
}

impl PluginInstance for Stub {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.stub".to_owned(),
            version: "0.0.0".to_owned(),
            provides: STUBBED.map(str::to_owned).to_vec(),
            requires: Vec::new(),
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            for service in STUBBED {
                let _ = ctx.provide_service(service)?;
            }
            Ok(())
        })
    }

    fn invoke_service<'a>(
        &'a self,
        _service: &'a str,
        method: &'a str,
        _input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async move {
            if method == "kv_list" {
                return Err(KernelError::plugin("unknown_method", method));
            }
            self.calls.fetch_add(1, Ordering::SeqCst);
            Payload::json(&json!({ "value": null, "checkpoint": null }))
        })
    }
}

fn mounted() -> (Kernel, Arc<DurableLoopNativePlugin>, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let kernel = Kernel::new();
    block_on(kernel.register_plugin(
        Arc::new(Stub {
            calls: Arc::clone(&calls),
        }),
        Payload::empty(),
    ))
    .unwrap();
    let plugin = Arc::new(DurableLoopNativePlugin::new());
    block_on(kernel.register_plugin(plugin.clone(), Payload::empty())).unwrap();
    (kernel, plugin, calls)
}

fn session_request(session_id: &str) -> Payload {
    Payload::json(&json!({ "session_id": session_id })).unwrap()
}

fn call(kernel: &Kernel, method: &str, session_id: &str) -> Result<Payload, KernelError> {
    block_on(kernel.call_service(services::LOOP, method, session_request(session_id)))
}

#[test]
fn compact_on_a_locked_session_answers_busy_at_once() {
    let (kernel, plugin, calls) = mounted();
    let _guard = block_on(plugin.session_lock("busy").lock_owned());
    let error = call(&kernel, "compact", "busy").unwrap_err();
    assert!(error.to_string().contains("session_busy"), "{error}");
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[test]
fn clear_on_a_locked_session_answers_busy_at_once() {
    let (kernel, plugin, calls) = mounted();
    let _guard = block_on(plugin.session_lock("busy").lock_owned());
    let error = call(&kernel, "clear", "busy").unwrap_err();
    assert!(error.to_string().contains("session_busy"), "{error}");
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[test]
fn compact_on_a_free_session_reaches_the_services() {
    let (kernel, _plugin, calls) = mounted();
    let error = call(&kernel, "compact", "free").unwrap_err();
    assert!(error.to_string().contains("no_checkpoint"), "{error}");
    assert!(calls.load(Ordering::SeqCst) > 0);
}

#[test]
fn compact_on_another_session_is_not_blocked() {
    let (kernel, plugin, calls) = mounted();
    let _guard = block_on(plugin.session_lock("busy").lock_owned());
    let error = call(&kernel, "compact", "other").unwrap_err();
    assert!(error.to_string().contains("no_checkpoint"), "{error}");
    assert!(calls.load(Ordering::SeqCst) > 0);
}

#[test]
fn a_turn_waits_while_compaction_holds_the_session() {
    let (kernel, plugin, calls) = mounted();
    let guard = block_on(plugin.session_lock("busy").lock_owned());
    let mut turn = Box::pin(kernel.call_service(services::LOOP, "resume", session_request("busy")));
    let mut context = TaskContext::from_waker(Waker::noop());
    assert!(matches!(turn.as_mut().poll(&mut context), Poll::Pending));
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    drop(guard);
    assert!(block_on(turn).is_err());
    assert!(calls.load(Ordering::SeqCst) > 0);
}
