#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::future::Future;
use std::sync::Mutex;

use nacho_contracts::agent::TurnRes;
use nacho_contracts::runtime::{RegisterRuntimeReq, RuntimeReadiness};
use nacho_contracts::services;
use serde_json::{Value, json};

use crate::api;
use crate::host::{Host, HostError, HostFuture};
use crate::manifest::{ID, RUNTIME_ID, SERVICE};
use crate::native::RuntimeLocalNativePlugin;

#[derive(Default)]
struct FakeHost {
    calls: Mutex<Vec<String>>,
    registered: Mutex<Vec<Value>>,
    fail_unpin: Mutex<bool>,
}

impl FakeHost {
    fn handle(&self, service: &str, method: &str, input: Value) -> Result<Value, HostError> {
        match (service, method) {
            (services::RUNTIMES, "register") => {
                self.registered
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .push(input);
                Ok(Value::Null)
            }
            (services::COMPUTE, "unpin_session") => {
                if *self
                    .fail_unpin
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                {
                    return Err(HostError::new("clear_failed", "provider clear failed"));
                }
                Ok(Value::Null)
            }
            (services::LOOP, "run_turn" | "resume") => Ok(turn_response(input)),
            (services::LOOP, "steer") => Ok(json!({ "queued": 1 })),
            (services::LOOP, "cancel_turn") => Ok(Value::Null),
            (services::LOOP, "turn_status") => Ok(json!({
                "session_id": input["session_id"],
                "running": true,
                "step": 2
            })),
            _ => Err(HostError::new("unknown", "unknown call")),
        }
    }

    fn calls(&self) -> Vec<String> {
        self.calls
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    fn registered(&self) -> Vec<Value> {
        self.registered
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

fn decode<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, HostError> {
    serde_json::from_value(value).map_err(|error| HostError::new("decode", error.to_string()))
}

fn call(host: &FakeHost, method: &str, input: Value) -> Result<Value, HostError> {
    block_on(api::dispatch(host, SERVICE, method, input))
}

fn turn_response(input: Value) -> Value {
    let session_id = input
        .get("session_id")
        .and_then(Value::as_str)
        .unwrap_or("session")
        .to_owned();
    json!({
        "session_id": session_id,
        "turn_id": 3,
        "step": 0,
        "phase": { "phase": "completed", "answer": "ok" },
        "steps_executed": 1
    })
}

#[test]
fn mount_registers_ready_local_target() {
    let host = FakeHost::default();
    block_on(api::mount(&host)).expect("mount");
    let registered = host.registered();
    assert_eq!(registered.len(), 1);
    let request: RegisterRuntimeReq = decode(registered[0].clone()).expect("request");
    assert_eq!(request.target.id, RUNTIME_ID);
    assert_eq!(request.target.plugin_id, ID);
    assert_eq!(request.target.service, SERVICE);
    assert_eq!(request.target.label, "This machine");
    assert_eq!(request.target.icon, "laptop");
    assert_eq!(request.target.priority, 50);
    assert_eq!(request.target.readiness, RuntimeReadiness::Ready);
    assert_eq!(request.target.status_detail, None);
}

#[test]
fn run_turn_forwards_to_loop_service() {
    let host = FakeHost::default();
    let input = json!({
        "session_id": "s1",
        "prompt": "hi",
        "model_config": { "provider": "p", "model": "m" }
    });
    let response: TurnRes = decode(call(&host, "run_turn", input).expect("turn")).expect("turn");
    assert_eq!(response.turn_id, 3);
    assert_eq!(host.calls(), vec!["service.loop.run_turn".to_owned()]);
}

#[test]
fn resume_forwards_to_loop_service() {
    let host = FakeHost::default();
    let input = json!({ "session_id": "s2", "step_budget": 4 });
    let response: TurnRes = decode(call(&host, "resume", input).expect("turn")).expect("turn");
    assert_eq!(response.session_id, "s2");
    assert_eq!(host.calls(), vec!["service.loop.resume".to_owned()]);
}

#[test]
fn steer_forwards_to_loop_service() {
    let host = FakeHost::default();
    let res = call(
        &host,
        "steer",
        json!({ "session_id": "s2", "content": "focus" }),
    )
    .expect("steer");
    assert_eq!(res["queued"], json!(1));
    assert_eq!(host.calls(), vec!["service.loop.steer".to_owned()]);
}

#[test]
fn cancel_turn_forwards_to_loop_service() {
    let host = FakeHost::default();
    call(&host, "cancel_turn", json!({ "session_id": "s3" })).expect("cancel");
    assert_eq!(host.calls(), vec!["service.loop.cancel_turn".to_owned()]);
}

#[test]
fn turn_status_forwards_to_loop_service() {
    let host = FakeHost::default();
    let status = call(&host, "turn_status", json!({ "session_id": "s4" })).expect("status");
    assert_eq!(status["running"], json!(true));
    assert_eq!(status["step"], json!(2));
    assert_eq!(host.calls(), vec!["service.loop.turn_status".to_owned()]);
}

#[test]
fn unpin_compute_forwards_to_compute_unpin_session_and_propagates_errors() {
    let host = FakeHost::default();
    let res = call(&host, "unpin_compute", json!({ "session_id": "s-unpin" })).expect("unpin");
    assert_eq!(res, Value::Null);
    assert_eq!(host.calls(), vec!["service.compute.unpin_session".to_owned()]);

    *host
        .fail_unpin
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = true;
    let err =
        call(&host, "unpin_compute", json!({ "session_id": "s-unpin" })).expect_err("clear fail");
    assert_eq!(err.code, "clear_failed");
}

#[test]
fn unknown_method_is_rejected() {
    let host = FakeHost::default();
    let error = call(&host, "missing", Value::Null).expect_err("error");
    assert_eq!(error.code, "unknown_method");
}

#[test]
fn native_manifest_matches_local_contract() {
    use nacho_kernel::PluginInstance;
    let plugin = RuntimeLocalNativePlugin::default();
    let manifest = plugin.describe();
    assert_eq!(manifest.id, ID);
    assert_eq!(manifest.provides, vec![SERVICE.to_owned()]);
    assert_eq!(
        manifest.requires,
        vec![
            services::RUNTIMES.to_owned(),
            services::LOOP.to_owned(),
            services::COMPUTE.to_owned(),
        ]
    );
}