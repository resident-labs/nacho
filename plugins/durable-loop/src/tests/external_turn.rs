use std::sync::Mutex;

use nacho_contracts::agent::{
    ExternalTurnReq, ExternalTurnRes, LoopPhase, PreTurnPayload, ResumeReq,
};
use nacho_contracts::tools::CancelTurnReq;
use nacho_contracts::{services, topics};
use serde_json::{Value, json};

use super::compact_tests::stored_checkpoint;
use super::{FakeHost, block_on, model_config, request, requests};
use crate::host::{Host, HostError, HostFuture, decode, encode};
use crate::{api, driver};

const EXT_SERVICE: &str = "service.external_loop";

#[derive(Default)]
struct ExternalHost {
    fake: FakeHost,
    ext_requests: Mutex<Vec<ExternalTurnReq>>,
    ext_reply: Mutex<ExternalTurnRes>,
    ext_cancels: Mutex<Vec<String>>,
}

impl Host for ExternalHost {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        Box::pin(async move {
            match (service, method) {
                (EXT_SERVICE, "run_external_turn") => {
                    self.ext_requests
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .push(decode(input)?);
                    encode(
                        &*self
                            .ext_reply
                            .lock()
                            .unwrap_or_else(|error| error.into_inner()),
                    )
                }
                (EXT_SERVICE, "cancel_external_turn") => {
                    let req: CancelTurnReq = decode(input)?;
                    self.ext_cancels
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .push(req.session_id);
                    Ok(Value::Null)
                }
                _ => self.fake.call(service, method, input).await,
            }
        })
    }

    fn emit<'a>(&'a self, topic: &'a str, data: Value) -> HostFuture<'a, Result<Value, HostError>> {
        Box::pin(async move {
            let value = self.fake.emit(topic, data).await?;
            if topic != topics::AGENT_PRE_TURN {
                return Ok(value);
            }
            let mut payload: PreTurnPayload = decode(value)?;
            payload.model_config.account_id = Some("cli-acct".to_owned());
            payload.external_loop_service = Some(EXT_SERVICE.to_owned());
            encode(&payload)
        })
    }
}

#[test]
fn pre_turn_external_loop_service_runs_turn_and_persists_transcript() {
    let host = ExternalHost::default();
    *host.ext_reply.lock().unwrap() = ExternalTurnRes {
        answer: "done from external loop".to_owned(),
        error: None,
        error_code: None,
    };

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

#[test]
fn external_loop_error_marks_failed_and_emits_error_code() {
    let host = ExternalHost::default();
    *host.ext_reply.lock().unwrap() = ExternalTurnRes {
        answer: String::new(),
        error: Some("token expired".to_owned()),
        error_code: Some("auth_expired".to_owned()),
    };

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
fn cancel_turn_forwards_to_active_external_loop_service() {
    let host = ExternalHost::default();
    block_on(crate::store::start_turn_with(
        &host,
        "session",
        Some(EXT_SERVICE.to_owned()),
    ));
    let _ = block_on(api::dispatch(
        &host,
        services::LOOP,
        "cancel_turn",
        json!({ "session_id": "session" }),
    ))
    .expect("cancel");
    let cancels = host.ext_cancels.lock().unwrap();
    assert_eq!(cancels.as_slice(), &["session".to_owned()]);
}

#[test]
fn denied_turn_neither_registers_nor_dispatches_external_service() {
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
    assert!(block_on(crate::store::active_external_service(&host, "session")).is_none());
}
