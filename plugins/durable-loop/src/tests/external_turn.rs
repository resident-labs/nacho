#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::future::Future;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::task::{Context, Poll, Waker};

use nacho_contracts::agent::{
    ClearRes, CompactRes, ExternalTurnReq, ExternalTurnRes, LoopPhase, PreTurnPayload, ResumeReq,
};
use nacho_contracts::{services, topics};
use serde_json::{Value, json};
use tokio::sync::Notify;

use super::compact_tests::stored_checkpoint;
use super::{FakeHost, block_on, event_kinds, model_config, request, requests, response};
use crate::host::{Host, HostError, HostFuture, decode, encode};
use crate::{api, driver, store};

const EXT_SERVICE: &str = "service.external_loop";
const EXT_SERVICE_B: &str = "service.external_loop_b";

struct ExternalHost {
    fake: FakeHost,
    route_external: AtomicBool,
    ext_service: Mutex<&'static str>,
    ext_requests: Mutex<Vec<ExternalTurnReq>>,
    ext_reply: Mutex<Option<Result<ExternalTurnRes, HostError>>>,
    cancel_events: Mutex<Vec<Value>>,
    hold_external: AtomicBool,
    hold_call: Mutex<Option<(&'static str, &'static str)>>,
    hold_topic: Mutex<Option<&'static str>>,
    paused: AtomicUsize,
    release: Notify,
}

impl Default for ExternalHost {
    fn default() -> Self {
        Self {
            fake: FakeHost::default(),
            route_external: AtomicBool::new(true),
            ext_service: Mutex::new(EXT_SERVICE),
            ext_requests: Mutex::default(),
            ext_reply: Mutex::default(),
            cancel_events: Mutex::default(),
            hold_external: AtomicBool::new(false),
            hold_call: Mutex::default(),
            hold_topic: Mutex::default(),
            paused: AtomicUsize::new(0),
            release: Notify::new(),
        }
    }
}

impl ExternalHost {
    fn set_answer(&self, answer: &str) {
        *self.ext_reply.lock().unwrap() = Some(Ok(ExternalTurnRes {
            answer: answer.to_owned(),
        }));
    }

    fn set_error(&self, code: &str, message: &str) {
        *self.ext_reply.lock().unwrap() = Some(Err(HostError::new(code, message)));
    }
}

impl Host for ExternalHost {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        Box::pin(async move {
            let target = *self
                .ext_service
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if (service, method) == (target, "run_external_turn") {
                self.ext_requests
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .push(decode(input)?);
                if self.hold_external.load(Ordering::Relaxed) {
                    self.paused.fetch_add(1, Ordering::Relaxed);
                    self.release.notified().await;
                }
                let reply = self
                    .ext_reply
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .clone()
                    .unwrap_or_else(|| Ok(ExternalTurnRes::default()))?;
                return encode(&reply);
            }
            let held = *self
                .hold_call
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if held == Some((service, method)) && self.paused.fetch_add(1, Ordering::Relaxed) == 0 {
                self.release.notified().await;
            }
            self.fake.call(service, method, input).await
        })
    }

    fn emit<'a>(&'a self, topic: &'a str, data: Value) -> HostFuture<'a, Result<Value, HostError>> {
        Box::pin(async move {
            if topic == topics::AGENT_CANCEL_REQUESTED {
                self.cancel_events
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .push(data.clone());
            }
            let value = self.fake.emit(topic, data).await?;
            let held = *self
                .hold_topic
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if held == Some(topic) && self.paused.fetch_add(1, Ordering::Relaxed) == 0 {
                self.release.notified().await;
            }
            if topic != topics::AGENT_PRE_TURN || !self.route_external.load(Ordering::Relaxed) {
                return Ok(value);
            }
            let mut payload: PreTurnPayload = decode(value)?;
            let target = *self
                .ext_service
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if payload.model_config.account_id.is_none() {
                payload.model_config.account_id = Some("cli-acct".to_owned());
            }
            payload.external_loop_service = Some(target.to_owned());
            encode(&payload)
        })
    }
}

#[test]
fn pre_turn_external_loop_service_runs_turn_and_persists_transcript() {
    let host = ExternalHost::default();
    host.set_answer("done from external loop");

    let res = block_on(driver::run_turn(&host, request(4, None))).expect("turn");
    assert_eq!(
        res.phase,
        LoopPhase::Completed {
            answer: "done from external loop".to_owned()
        }
    );
    assert!(requests(&host.fake).is_empty());

    let ext_reqs = host.ext_requests.lock().unwrap();
    assert_eq!(ext_reqs.len(), 1);
    assert_eq!(ext_reqs[0].prompt, "hello");
    assert!(ext_reqs[0].fresh);
    assert_eq!(
        ext_reqs[0].model_config.account_id.as_deref(),
        Some("cli-acct")
    );
    assert!(
        ext_reqs[0]
            .system_prompt
            .as_deref()
            .is_some_and(|text| text.starts_with("You are Nacho"))
    );

    let checkpoint = stored_checkpoint(&host.fake);
    assert_eq!(checkpoint.messages.last().unwrap().role, "assistant");
    assert_eq!(
        checkpoint.messages.last().unwrap().content,
        "done from external loop"
    );

    let events = host.fake.events.lock().unwrap();
    assert!(events.iter().any(|(kind, _)| kind == "user_message"));
    assert!(events.iter().any(|(kind, payload)| {
        kind == "assistant_message" && payload["content"] == json!("done from external loop")
    }));
}

fn dispatch_clear(host: &ExternalHost) -> ClearRes {
    decode(
        block_on(api::dispatch(
            host,
            services::LOOP,
            "clear",
            json!({ "session_id": "session" }),
        ))
        .expect("clear"),
    )
    .expect("clear res")
}

#[test]
fn external_turn_sets_fresh_flag_across_turns_and_clear() {
    let host = ExternalHost::default();
    host.set_answer("reply");

    block_on(driver::run_turn(&host, request(4, None))).expect("turn 1");
    block_on(driver::run_turn(&host, request(4, None))).expect("turn 2");
    assert!(dispatch_clear(&host).cleared);
    block_on(driver::run_turn(&host, request(4, None))).expect("turn 3");

    let reqs = host.ext_requests.lock().unwrap();
    let flags: Vec<bool> = reqs.iter().map(|req| req.fresh).collect();
    let has_system: Vec<bool> = reqs.iter().map(|req| req.system_prompt.is_some()).collect();
    assert_eq!(flags, vec![true, false, true]);
    assert_eq!(has_system, vec![true, false, true]);
}

#[test]
fn external_turn_rejects_zero_step_budget() {
    let host = ExternalHost::default();
    host.set_answer("should not run");

    let error = block_on(driver::run_turn(&host, request(4, Some(0)))).unwrap_err();
    assert_eq!(error.code, "unsupported_step_budget");
    assert!(host.ext_requests.lock().unwrap().is_empty());
    assert!(host.fake.checkpoint.lock().unwrap().is_none());
}

#[test]
fn external_loop_error_marks_failed_and_emits_error_code() {
    let host = ExternalHost::default();
    host.set_error("auth_expired", "token expired");

    let res = block_on(driver::run_turn(&host, request(4, None))).expect("turn");
    assert_eq!(
        res.phase,
        LoopPhase::Failed {
            error: "token expired".to_owned()
        }
    );
    let done = host.fake.done_events.lock().unwrap();
    assert_eq!(done.len(), 1);
    assert_eq!(done[0]["error_code"], json!("auth_expired"));
    assert_eq!(done[0]["account_id"], json!("cli-acct"));
}

#[test]
fn cancel_turn_mid_turn_emits_cancel_requested_and_stops_external_turn() {
    let host = ExternalHost {
        hold_external: AtomicBool::new(true),
        ..Default::default()
    };
    host.set_answer("late answer");

    let mut turn = std::pin::pin!(driver::run_turn(&host, request(4, None)));
    let mut context = Context::from_waker(Waker::noop());
    assert!(matches!(turn.as_mut().poll(&mut context), Poll::Pending));
    assert_eq!(host.paused.load(Ordering::Relaxed), 1);

    let _ = block_on(api::dispatch(
        &host,
        services::LOOP,
        "cancel_turn",
        json!({ "session_id": "session" }),
    ))
    .expect("cancel");
    assert_eq!(
        host.cancel_events.lock().unwrap().as_slice(),
        &[json!({ "session_id": "session" })]
    );
    host.release.notify_one();

    let res = block_on(turn).expect("turn ends");
    assert_eq!(
        res.phase,
        LoopPhase::Completed {
            answer: "Stopped.".to_owned()
        }
    );
    assert_eq!(res.steps_executed, 1);
    assert_eq!(
        event_kinds(&host.fake)
            .iter()
            .filter(|kind| *kind == "cancelled")
            .count(),
        1
    );
}

#[test]
fn cancel_before_external_dispatch_skips_service_and_stops() {
    let host = ExternalHost::default();
    *host.hold_topic.lock().unwrap() = Some(topics::AGENT_THINKING);
    host.set_answer("should not run");

    let mut turn = std::pin::pin!(driver::run_turn(&host, request(4, None)));
    let mut context = Context::from_waker(Waker::noop());
    assert!(matches!(turn.as_mut().poll(&mut context), Poll::Pending));
    assert_eq!(host.paused.load(Ordering::Relaxed), 1);

    let _ = block_on(api::dispatch(
        &host,
        services::LOOP,
        "cancel_turn",
        json!({ "session_id": "session" }),
    ))
    .expect("cancel");
    host.release.notify_one();

    let res = block_on(turn).expect("turn ends");
    assert_eq!(
        res.phase,
        LoopPhase::Completed {
            answer: "Stopped.".to_owned()
        }
    );
    assert_eq!(res.steps_executed, 0);
    assert!(host.ext_requests.lock().unwrap().is_empty());
    assert_eq!(
        event_kinds(&host.fake)
            .iter()
            .filter(|kind| *kind == "cancelled")
            .count(),
        1
    );
}

#[test]
fn resume_after_interrupted_external_turn_fails_without_dispatch_and_clear_recovers() {
    let host = ExternalHost {
        hold_external: AtomicBool::new(true),
        ..Default::default()
    };
    host.set_answer("fresh answer");

    {
        let mut turn = std::pin::pin!(driver::run_turn(&host, request(4, None)));
        let mut context = Context::from_waker(Waker::noop());
        assert!(matches!(turn.as_mut().poll(&mut context), Poll::Pending));
        let busy = block_on(driver::resume(
            &host,
            ResumeReq {
                session_id: "session".to_owned(),
                step_budget: None,
                expected_runtime_id: None,
            },
        ))
        .unwrap_err();
        assert_eq!(busy.code, "session_busy");
    }

    host.hold_external.store(false, Ordering::Relaxed);
    host.ext_requests.lock().unwrap().clear();
    block_on(store::reset_stale_running(&host));

    let resumed = block_on(driver::resume(
        &host,
        ResumeReq {
            session_id: "session".to_owned(),
            step_budget: None,
            expected_runtime_id: None,
        },
    ))
    .expect("resume");
    assert_eq!(
        resumed.phase,
        LoopPhase::Failed {
            error: "external turn interrupted and cannot be resumed".to_owned()
        }
    );
    assert_eq!(resumed.steps_executed, 0);
    assert!(requests(&host.fake).is_empty());
    assert!(host.ext_requests.lock().unwrap().is_empty());
    assert_eq!(
        host.fake.done_events.lock().unwrap()[0]["error_code"],
        json!("external_turn_interrupted")
    );

    assert!(dispatch_clear(&host).cleared);
    assert_eq!(stored_checkpoint(&host.fake).phase, LoopPhase::Idle);

    let fresh = block_on(driver::run_turn(&host, request(4, None))).expect("fresh turn");
    assert_eq!(
        fresh.phase,
        LoopPhase::Completed {
            answer: "fresh answer".to_owned()
        }
    );
}

#[test]
fn steer_rejected_while_external_turn_running_and_does_not_leak_to_native() {
    let host = ExternalHost {
        hold_external: AtomicBool::new(true),
        ..Default::default()
    };
    host.set_answer("external done");

    let mut turn = std::pin::pin!(driver::run_turn(&host, request(4, None)));
    let mut context = Context::from_waker(Waker::noop());
    assert!(matches!(turn.as_mut().poll(&mut context), Poll::Pending));

    let steer_err = block_on(api::dispatch(
        &host,
        services::LOOP,
        "steer",
        json!({ "session_id": "session", "content": "leaked steer" }),
    ))
    .unwrap_err();
    assert_eq!(steer_err.code, "steer_unsupported");

    host.release.notify_one();
    let ext_res = block_on(turn).expect("external turn");
    assert_eq!(
        ext_res.phase,
        LoopPhase::Completed {
            answer: "external done".to_owned()
        }
    );

    host.route_external.store(false, Ordering::Relaxed);
    host.fake
        .completions
        .lock()
        .unwrap()
        .push_back(response("native done", Vec::new()));
    let native_res = block_on(driver::run_turn(&host, request(4, None))).expect("native turn");
    assert_eq!(
        native_res.phase,
        LoopPhase::Completed {
            answer: "native done".to_owned()
        }
    );
    let sent = requests(&host.fake);
    assert_eq!(sent.len(), 1);
    assert!(
        sent[0]
            .messages
            .iter()
            .all(|msg| !msg.content.contains("leaked steer"))
    );
}

#[test]
fn denied_turn_neither_persists_nor_dispatches_external_service() {
    let host = ExternalHost {
        fake: FakeHost {
            user_append_fails: true.into(),
            ..Default::default()
        },
        ..Default::default()
    };
    *host.fake.pre_turn_override.lock().unwrap() =
        Some((model_config(), Some("no accounts".to_owned())));
    let error = block_on(driver::run_turn(&host, request(4, None))).unwrap_err();
    assert_eq!(error.code, "append_failed");
    let resumed = block_on(driver::resume(
        &host,
        ResumeReq {
            session_id: "session".to_owned(),
            step_budget: None,
            expected_runtime_id: None,
        },
    ))
    .unwrap();
    assert_eq!(
        resumed.phase,
        LoopPhase::Failed {
            error: "no accounts".to_owned()
        }
    );
    assert_eq!(resumed.steps_executed, 0);
    assert!(requests(&host.fake).is_empty());
    assert!(host.ext_requests.lock().unwrap().is_empty());
}

#[test]
fn clear_and_compact_work_after_external_turns() {
    let host = ExternalHost::default();
    host.set_answer("external reply");

    let res = block_on(driver::run_turn(&host, request(4, None))).expect("turn");
    assert_eq!(
        res.phase,
        LoopPhase::Completed {
            answer: "external reply".to_owned()
        }
    );

    let compacted: CompactRes = decode(
        block_on(api::dispatch(
            &host,
            services::LOOP,
            "compact",
            json!({ "session_id": "session" }),
        ))
        .expect("compact"),
    )
    .expect("compact res");
    assert!(!compacted.compacted);
    assert_eq!(compacted.messages_before, 3);
    assert_eq!(compacted.messages_after, 3);

    assert!(dispatch_clear(&host).cleared);
    let checkpoint = stored_checkpoint(&host.fake);
    assert_eq!(checkpoint.phase, LoopPhase::Idle);
    assert!(checkpoint.messages.is_empty());
}

#[test]
fn admitted_native_turn_append_failure_recovers_via_resume() {
    let host = ExternalHost::default();
    host.route_external.store(false, Ordering::Relaxed);
    *host.fake.user_append_fails.lock().unwrap() = true;
    host.fake
        .completions
        .lock()
        .unwrap()
        .push_back(response("recovered native", Vec::new()));

    let error = block_on(driver::run_turn(&host, request(4, None))).unwrap_err();
    assert_eq!(error.code, "append_failed");
    assert!(!block_on(store::status(&host, "session")).unwrap().running);

    *host.fake.user_append_fails.lock().unwrap() = false;
    let resumed = block_on(driver::resume(
        &host,
        ResumeReq {
            session_id: "session".to_owned(),
            step_budget: None,
            expected_runtime_id: None,
        },
    ))
    .expect("resume");
    assert_eq!(
        resumed.phase,
        LoopPhase::Completed {
            answer: "recovered native".to_owned()
        }
    );
}

fn request_with_account(account_id: &str) -> nacho_contracts::agent::RunTurnReq {
    let mut req = request(4, None);
    req.model_config.account_id = Some(account_id.to_owned());
    req
}

#[test]
fn external_turn_sets_fresh_after_clear_and_intervening_native_turn() {
    let host = ExternalHost::default();
    host.set_answer("external reply");

    block_on(driver::run_turn(&host, request_with_account("cli-acct"))).expect("external 1");
    assert!(dispatch_clear(&host).cleared);

    host.route_external.store(false, Ordering::Relaxed);
    host.fake
        .completions
        .lock()
        .unwrap()
        .push_back(response("native reply", Vec::new()));
    let native =
        block_on(driver::run_turn(&host, request_with_account("cli-acct"))).expect("native turn");
    assert_eq!(
        native.phase,
        LoopPhase::Completed {
            answer: "native reply".to_owned()
        }
    );

    host.route_external.store(true, Ordering::Relaxed);
    block_on(driver::run_turn(&host, request_with_account("cli-acct"))).expect("external 2");

    let reqs = host.ext_requests.lock().unwrap();
    let flags: Vec<bool> = reqs.iter().map(|req| req.fresh).collect();
    let has_system: Vec<bool> = reqs.iter().map(|req| req.system_prompt.is_some()).collect();
    assert_eq!(flags, vec![true, true]);
    assert_eq!(has_system, vec![true, true]);
}

#[test]
fn external_turn_switches_service_with_same_config_as_fresh() {
    let host = ExternalHost::default();
    host.set_answer("reply");

    block_on(driver::run_turn(&host, request_with_account("cli-acct"))).expect("service a");
    *host.ext_service.lock().unwrap() = EXT_SERVICE_B;
    block_on(driver::run_turn(&host, request_with_account("cli-acct"))).expect("service b 1");
    block_on(driver::run_turn(&host, request_with_account("cli-acct"))).expect("service b 2");

    let reqs = host.ext_requests.lock().unwrap();
    let flags: Vec<bool> = reqs.iter().map(|req| req.fresh).collect();
    let has_system: Vec<bool> = reqs.iter().map(|req| req.system_prompt.is_some()).collect();
    assert_eq!(flags, vec![true, true, false]);
    assert_eq!(has_system, vec![true, true, false]);
}

#[test]
fn stop_during_append_user_turn_prevents_external_dispatch() {
    let host = ExternalHost::default();
    *host.hold_call.lock().unwrap() = Some((services::SESSION, "append_event"));
    host.set_answer("should not run");

    let mut turn = std::pin::pin!(driver::run_turn(&host, request(4, None)));
    let mut context = Context::from_waker(Waker::noop());
    assert!(matches!(turn.as_mut().poll(&mut context), Poll::Pending));
    assert_eq!(host.paused.load(Ordering::Relaxed), 1);
    assert!(block_on(store::status(&host, "session")).unwrap().running);

    let steer_err = block_on(api::dispatch(
        &host,
        services::LOOP,
        "steer",
        json!({ "session_id": "session", "content": "nope" }),
    ))
    .unwrap_err();
    assert_eq!(steer_err.code, "steer_unsupported");

    let _ = block_on(api::dispatch(
        &host,
        services::LOOP,
        "cancel_turn",
        json!({ "session_id": "session" }),
    ))
    .expect("cancel");
    host.release.notify_one();

    let res = block_on(turn).expect("turn ends");
    assert_eq!(
        res.phase,
        LoopPhase::Completed {
            answer: "Stopped.".to_owned()
        }
    );
    assert_eq!(res.steps_executed, 0);
    assert!(host.ext_requests.lock().unwrap().is_empty());
    assert!(!block_on(store::status(&host, "session")).unwrap().running);
}

#[test]
fn external_turn_sets_fresh_after_clear_and_pre_dispatch_stop() {
    let host = ExternalHost::default();
    host.set_answer("external reply");

    block_on(driver::run_turn(&host, request(4, None))).expect("external 1");
    assert!(dispatch_clear(&host).cleared);

    *host.hold_topic.lock().unwrap() = Some(topics::AGENT_THINKING);
    let mut stopped_turn = std::pin::pin!(driver::run_turn(&host, request(4, None)));
    let mut context = Context::from_waker(Waker::noop());
    assert!(matches!(
        stopped_turn.as_mut().poll(&mut context),
        Poll::Pending
    ));
    let _ = block_on(api::dispatch(
        &host,
        services::LOOP,
        "cancel_turn",
        json!({ "session_id": "session" }),
    ))
    .expect("cancel");
    host.release.notify_one();
    let stopped = block_on(stopped_turn).expect("stopped turn");
    assert_eq!(
        stopped.phase,
        LoopPhase::Completed {
            answer: "Stopped.".to_owned()
        }
    );

    *host.hold_topic.lock().unwrap() = None;
    block_on(driver::run_turn(&host, request(4, None))).expect("external 2");

    let flags: Vec<bool> = host
        .ext_requests
        .lock()
        .unwrap()
        .iter()
        .map(|req| req.fresh)
        .collect();
    assert_eq!(flags, vec![true, true]);
}

fn assert_no_leaked_steer_on_native_turn(host: &ExternalHost) {
    host.route_external.store(false, Ordering::Relaxed);
    host.fake
        .completions
        .lock()
        .unwrap()
        .push_back(response("native done", Vec::new()));
    let native = block_on(driver::run_turn(host, request(4, None))).expect("native turn");
    assert_eq!(
        native.phase,
        LoopPhase::Completed {
            answer: "native done".to_owned()
        }
    );
    let sent = requests(&host.fake);
    assert_eq!(sent.len(), 1);
    assert!(
        sent[0]
            .messages
            .iter()
            .all(|msg| !msg.content.contains("leaked steer"))
    );
}

#[test]
fn steer_rejected_during_external_completion_finalization() {
    let host = ExternalHost::default();
    host.set_answer("external done");
    *host.hold_topic.lock().unwrap() = Some(topics::AGENT_DONE);

    let mut turn = std::pin::pin!(driver::run_turn(&host, request(4, None)));
    let mut context = Context::from_waker(Waker::noop());
    assert!(matches!(turn.as_mut().poll(&mut context), Poll::Pending));
    assert!(block_on(store::status(&host, "session")).unwrap().running);

    let steer_err = block_on(api::dispatch(
        &host,
        services::LOOP,
        "steer",
        json!({ "session_id": "session", "content": "leaked steer" }),
    ))
    .unwrap_err();
    assert_eq!(steer_err.code, "steer_unsupported");

    *host.hold_topic.lock().unwrap() = None;
    host.release.notify_one();
    let res = block_on(turn).expect("completed turn");
    assert_eq!(
        res.phase,
        LoopPhase::Completed {
            answer: "external done".to_owned()
        }
    );
    assert_no_leaked_steer_on_native_turn(&host);
}

#[test]
fn steer_rejected_during_external_failure_finalization() {
    let host = ExternalHost::default();
    host.set_error("auth_expired", "token expired");
    *host.hold_topic.lock().unwrap() = Some(topics::AGENT_DONE);

    let mut turn = std::pin::pin!(driver::run_turn(&host, request(4, None)));
    let mut context = Context::from_waker(Waker::noop());
    assert!(matches!(turn.as_mut().poll(&mut context), Poll::Pending));
    assert!(block_on(store::status(&host, "session")).unwrap().running);

    let steer_err = block_on(api::dispatch(
        &host,
        services::LOOP,
        "steer",
        json!({ "session_id": "session", "content": "leaked steer" }),
    ))
    .unwrap_err();
    assert_eq!(steer_err.code, "steer_unsupported");

    *host.hold_topic.lock().unwrap() = None;
    host.release.notify_one();
    let res = block_on(turn).expect("failed turn");
    assert_eq!(
        res.phase,
        LoopPhase::Failed {
            error: "token expired".to_owned()
        }
    );
    assert_no_leaked_steer_on_native_turn(&host);
}

#[test]
fn steer_rejected_during_external_cancel_finalization() {
    let host = ExternalHost::default();
    host.set_answer("should not run");
    *host.hold_topic.lock().unwrap() = Some(topics::AGENT_THINKING);

    let mut turn = std::pin::pin!(driver::run_turn(&host, request(4, None)));
    let mut context = Context::from_waker(Waker::noop());
    assert!(matches!(turn.as_mut().poll(&mut context), Poll::Pending));

    let _ = block_on(api::dispatch(
        &host,
        services::LOOP,
        "cancel_turn",
        json!({ "session_id": "session" }),
    ))
    .expect("cancel");
    host.paused.store(0, Ordering::Relaxed);
    *host.hold_topic.lock().unwrap() = Some(topics::AGENT_DONE);
    host.release.notify_one();
    assert!(matches!(turn.as_mut().poll(&mut context), Poll::Pending));
    assert!(block_on(store::status(&host, "session")).unwrap().running);

    let steer_err = block_on(api::dispatch(
        &host,
        services::LOOP,
        "steer",
        json!({ "session_id": "session", "content": "leaked steer" }),
    ))
    .unwrap_err();
    assert_eq!(steer_err.code, "steer_unsupported");

    *host.hold_topic.lock().unwrap() = None;
    host.release.notify_one();
    let res = block_on(turn).expect("cancelled turn");
    assert_eq!(
        res.phase,
        LoopPhase::Completed {
            answer: "Stopped.".to_owned()
        }
    );
    assert_no_leaked_steer_on_native_turn(&host);
}

#[test]
fn compact_returns_busy_for_pending_external_checkpoint() {
    let host = ExternalHost {
        hold_external: AtomicBool::new(true),
        ..Default::default()
    };
    {
        let mut turn = std::pin::pin!(driver::run_turn(&host, request(4, None)));
        let mut context = Context::from_waker(Waker::noop());
        assert!(matches!(turn.as_mut().poll(&mut context), Poll::Pending));
    }
    block_on(store::reset_stale_running(&host));
    assert_eq!(
        stored_checkpoint(&host.fake).phase,
        LoopPhase::PendingExternal {
            service: EXT_SERVICE.to_owned(),
        }
    );
    let compact_err = block_on(api::dispatch(
        &host,
        services::LOOP,
        "compact",
        json!({ "session_id": "session" }),
    ))
    .unwrap_err();
    assert_eq!(compact_err.code, "session_busy");
}

#[test]
fn empty_external_answer_skips_assistant_message_in_checkpoint_and_log() {
    let host = ExternalHost::default();
    host.set_answer("   ");

    let res = block_on(driver::run_turn(&host, request(4, None))).expect("turn");
    assert_eq!(
        res.phase,
        LoopPhase::Completed {
            answer: "   ".to_owned()
        }
    );
    let checkpoint = stored_checkpoint(&host.fake);
    assert!(checkpoint.messages.iter().all(|msg| msg.role != "assistant"));
    let events = host.fake.events.lock().unwrap();
    assert!(events.iter().all(|(kind, _)| kind != "assistant_message"));
}

fn request_with_config(
    provider: &str,
    model: &str,
    account_id: &str,
) -> nacho_contracts::agent::RunTurnReq {
    let mut req = request(4, None);
    req.model_config.provider = provider.to_owned();
    req.model_config.model = model.to_owned();
    req.model_config.account_id = Some(account_id.to_owned());
    req
}

#[test]
fn external_turn_same_service_config_changes_force_fresh() {
    let host = ExternalHost::default();
    host.set_answer("reply");

    let turns = [
        ("provider-a", "model-1", "acct-1"),
        ("provider-a", "model-1", "acct-1"),
        ("provider-a", "model-1", "acct-2"),
        ("provider-a", "model-1", "acct-2"),
        ("provider-b", "model-1", "acct-2"),
        ("provider-b", "model-1", "acct-2"),
        ("provider-b", "model-2", "acct-2"),
        ("provider-b", "model-2", "acct-2"),
    ];
    for (provider, model, account_id) in turns {
        block_on(driver::run_turn(
            &host,
            request_with_config(provider, model, account_id),
        ))
        .expect("external turn");
    }

    let reqs = host.ext_requests.lock().unwrap();
    let expected = vec![true, false, true, false, true, false, true, false];
    let flags: Vec<bool> = reqs.iter().map(|req| req.fresh).collect();
    let has_system: Vec<bool> = reqs.iter().map(|req| req.system_prompt.is_some()).collect();
    assert_eq!(flags, expected);
    assert_eq!(has_system, expected);
    for (req, is_fresh) in reqs.iter().zip(expected) {
        if is_fresh {
            assert!(
                req.system_prompt
                    .as_deref()
                    .is_some_and(|text| text.starts_with("You are Nacho"))
            );
        }
    }
}
