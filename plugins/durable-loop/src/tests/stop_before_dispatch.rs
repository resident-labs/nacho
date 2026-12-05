#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll, Waker};

use tokio::sync::Notify;

use super::*;

struct HeldToolLookup {
    fake: FakeHost,
    lookups: AtomicUsize,
    pause_at_lookup: usize,
    release: Notify,
    dispatches: Mutex<Vec<&'static str>>,
}

impl Host for HeldToolLookup {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        Box::pin(async move {
            let dispatch = match (service, method) {
                (services::TOOLS, "invoke") => Some("service.tools/invoke"),
                (services::CODEMODE, "run") => Some("service.codemode/run"),
                _ => None,
            };
            if let Some(dispatch) = dispatch {
                self.dispatches.lock().unwrap().push(dispatch);
            }
            let result = self.fake.call(service, method, input).await;
            if (service, method) == (services::TOOLS, "list_defs")
                && self.lookups.fetch_add(1, Ordering::Relaxed) == self.pause_at_lookup
            {
                self.release.notified().await;
            }
            result
        })
    }

    fn emit<'a>(&'a self, topic: &'a str, data: Value) -> HostFuture<'a, Result<Value, HostError>> {
        self.fake.emit(topic, data)
    }
}

fn assert_stopped(turn: &TurnRes, fake: &FakeHost) {
    assert_eq!(
        turn.phase,
        LoopPhase::Completed {
            answer: "Stopped.".into()
        }
    );
    assert_eq!(
        event_kinds(fake)
            .iter()
            .filter(|kind| *kind == "cancelled")
            .count(),
        1
    );
}

fn assert_stop_prevents_dispatch(call: ToolCall, tools: bool) {
    let sid = format!("stop-before-dispatch-{}", call.name);
    let host = HeldToolLookup {
        fake: FakeHost {
            tools,
            ..FakeHost::default()
        },
        lookups: AtomicUsize::new(0),
        pause_at_lookup: 1,
        release: Notify::new(),
        dispatches: Mutex::default(),
    };
    host.fake
        .completions
        .lock()
        .unwrap()
        .push_back(response("", vec![call]));
    host.fake.execs.lock().unwrap().push_back(exec_result());

    let mut req = request(4, None);
    req.session_id.clone_from(&sid);
    let mut turn = std::pin::pin!(driver::run_turn(&host, req));
    let mut context = Context::from_waker(Waker::noop());
    assert!(matches!(turn.as_mut().poll(&mut context), Poll::Pending));
    assert!(
        event_kinds(&host.fake)
            .iter()
            .any(|kind| kind == "tool_call")
    );
    assert_eq!(host.fake.list_defs_calls.lock().unwrap().len(), 2);
    assert!(host.dispatches.lock().unwrap().is_empty());

    block_on(api::dispatch(
        &host,
        services::LOOP,
        "cancel_turn",
        json!({"session_id": sid}),
    ))
    .expect("Stop is accepted while the tool lookup is pending");
    assert!(block_on(store::is_cancelled(&host, &sid)));
    host.release.notify_one();

    let turn = block_on(turn).expect("turn ends");
    assert_stopped(&turn, &host.fake);
    let dispatches = host.dispatches.lock().unwrap();
    assert!(
        dispatches.is_empty(),
        "Stop must prevent tool dispatch: {dispatches:?}"
    );
}

#[test]
fn stop_during_tool_lookup_prevents_dispatch() {
    assert_stop_prevents_dispatch(
        named_call("c1", "run_command", json!({"command": "echo test"})),
        true,
    );
}

#[test]
fn stop_during_tool_lookup_prevents_codemode_fallback() {
    assert_stop_prevents_dispatch(tool_call("c1", r#"{"code":"1+1"}"#), false);
}

#[test]
fn stop_during_model_tool_lookup_prevents_llm_dispatch() {
    let sid = "stop-before-model-dispatch";
    let host = HeldToolLookup {
        fake: FakeHost {
            tools: true,
            ..FakeHost::default()
        },
        lookups: AtomicUsize::new(0),
        pause_at_lookup: 0,
        release: Notify::new(),
        dispatches: Mutex::default(),
    };
    host.fake
        .completions
        .lock()
        .unwrap()
        .push_back(response("should not run", Vec::new()));

    let mut req = request(4, None);
    req.session_id = sid.to_owned();
    let mut turn = std::pin::pin!(driver::run_turn(&host, req));
    let mut context = Context::from_waker(Waker::noop());
    assert!(matches!(turn.as_mut().poll(&mut context), Poll::Pending));
    assert_eq!(host.lookups.load(Ordering::Relaxed), 1);
    assert!(requests(&host.fake).is_empty());

    block_on(api::dispatch(
        &host,
        services::LOOP,
        "cancel_turn",
        json!({"session_id": sid}),
    ))
    .expect("Stop is accepted while model tool lookup is pending");
    assert!(block_on(store::is_cancelled(&host, sid)));
    host.release.notify_one();

    let turn = block_on(turn).expect("turn ends");
    assert_stopped(&turn, &host.fake);
    assert!(requests(&host.fake).is_empty());
}
