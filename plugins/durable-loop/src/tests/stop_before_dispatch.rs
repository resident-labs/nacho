#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::future::Future;
use std::task::{Context, Poll, Waker};

use tokio::sync::Notify;

use super::*;

struct HeldToolLookup {
    fake: FakeHost,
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
                && event_kinds(&self.fake)
                    .iter()
                    .any(|kind| kind == "tool_call")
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

fn assert_stop_prevents_dispatch(call: ToolCall, tools: bool) {
    let sid = format!("stop-before-dispatch-{}", call.name);
    let host = HeldToolLookup {
        fake: FakeHost {
            tools,
            ..FakeHost::default()
        },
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
    assert_eq!(
        turn.phase,
        LoopPhase::Completed {
            answer: "Stopped.".into()
        }
    );
    assert_eq!(
        event_kinds(&host.fake)
            .iter()
            .filter(|kind| *kind == "cancelled")
            .count(),
        1
    );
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
