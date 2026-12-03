#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::future::Future;
use std::task::{Context, Poll, Waker};

use tokio::sync::Notify;

use super::*;

struct HeldToolLookup {
    fake: FakeHost,
    release: Notify,
}

impl Host for HeldToolLookup {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        Box::pin(async move {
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

#[test]
fn stop_during_tool_lookup_prevents_dispatch() {
    let host = HeldToolLookup {
        fake: FakeHost {
            tools: true,
            ..FakeHost::default()
        },
        release: Notify::new(),
    };
    host.fake.completions.lock().unwrap().push_back(response(
        "",
        vec![named_call(
            "c1",
            "run_command",
            json!({"command": "echo test"}),
        )],
    ));

    let mut turn = std::pin::pin!(driver::run_turn(&host, request(4, None)));
    let mut context = Context::from_waker(Waker::noop());
    assert!(matches!(turn.as_mut().poll(&mut context), Poll::Pending));
    assert!(
        event_kinds(&host.fake)
            .iter()
            .any(|kind| kind == "tool_call")
    );
    assert_eq!(host.fake.list_defs_calls.lock().unwrap().len(), 2);
    assert!(invocations(&host.fake).is_empty());

    block_on(api::dispatch(
        &host,
        services::LOOP,
        "cancel_turn",
        json!({"session_id": "session"}),
    ))
    .expect("Stop is accepted while the tool lookup is pending");
    assert!(block_on(store::is_cancelled(&host, "session")));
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
    assert_eq!(
        invocations(&host.fake),
        Vec::<String>::new(),
        "Stop must prevent tool dispatch"
    );
}
