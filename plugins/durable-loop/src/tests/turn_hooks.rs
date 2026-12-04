#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeMap;
use std::sync::Mutex;

use nacho_contracts::agent::{
    ExternalTurnReq, ExternalTurnRes, LoopCheckpoint, LoopPhase, PreTurnPayload, ResumeReq,
};
use nacho_contracts::llm::{CompleteReq, CompleteRes};
use nacho_contracts::services;
use nacho_contracts::session::{AppendEventReq, CheckpointSaveReq};
use nacho_contracts::storage::{KvDeleteReq, KvGetReq, KvPutReq};
use nacho_contracts::tools::CancelTurnReq;
use nacho_contracts::topics;
use serde_json::{Value, json};

use super::compact_tests::{compact_request, long_conversation};
use super::{block_on, checkpoint, request, response};
use crate::host::{Host, HostError, HostFuture, decode, encode};
use crate::{api, compact, driver};

const EXT_SERVICE: &str = "service.external_loop";

type PreTurnHook = Box<dyn Fn(&mut PreTurnPayload) + Send>;

#[derive(Default)]
struct HookHost {
    kv: Mutex<BTreeMap<(String, String), Value>>,
    checkpoint: Mutex<Option<Value>>,
    events: Mutex<Vec<(String, Value)>>,
    emitted: Mutex<Vec<(String, Value)>>,
    llm_requests: Mutex<Vec<CompleteReq>>,
    llm_reply: Mutex<Option<Result<CompleteRes, HostError>>>,
    ext_requests: Mutex<Vec<ExternalTurnReq>>,
    ext_reply: Mutex<Option<Result<ExternalTurnRes, HostError>>>,
    ext_cancels: Mutex<Vec<String>>,
    user_append_fails: bool,
    later_pre_turn_interceptor_fails: bool,
    pre_turn_override: Mutex<Option<PreTurnHook>>,
}

impl HookHost {
    fn set_pre_turn(&self, hook: impl Fn(&mut PreTurnPayload) + Send + 'static) {
        *self
            .pre_turn_override
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(Box::new(hook));
    }

    fn handle_call(&self, service: &str, method: &str, input: Value) -> Result<Value, HostError> {
        match service {
            services::STORAGE => self.handle_storage(method, input),
            services::SESSION => self.handle_session(method, input),
            services::LLM => self.handle_llm(method, input),
            EXT_SERVICE => self.handle_external(method, input),
            _ => Err(HostError::new(
                "service_not_found",
                format!("service '{service}' not found"),
            )),
        }
    }

    fn handle_storage(&self, method: &str, input: Value) -> Result<Value, HostError> {
        match method {
            "kv_get" => {
                let req: KvGetReq = decode(input)?;
                let value = self
                    .kv
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&(req.namespace, req.key))
                    .cloned();
                Ok(json!({ "value": value }))
            }
            "kv_put" => {
                let req: KvPutReq = decode(input)?;
                self.kv
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert((req.namespace, req.key), req.value);
                Ok(Value::Null)
            }
            "kv_delete" => {
                let req: KvDeleteReq = decode(input)?;
                self.kv
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&(req.namespace, req.key));
                Ok(Value::Null)
            }
            _ => Err(HostError::new("unknown", format!("storage.{method}"))),
        }
    }

    fn handle_session(&self, method: &str, input: Value) -> Result<Value, HostError> {
        match method {
            "get_checkpoint" => {
                let checkpoint = self
                    .checkpoint
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                Ok(json!({ "checkpoint": checkpoint }))
            }
            "save_checkpoint" => {
                let req: CheckpointSaveReq = decode(input)?;
                *self.checkpoint.lock().unwrap_or_else(|e| e.into_inner()) = Some(req.checkpoint);
                Ok(Value::Null)
            }
            "append_event" => {
                let req: AppendEventReq = decode(input)?;
                if self.user_append_fails && req.kind == "user_message" {
                    return Err(HostError::new(
                        "append_failed",
                        "could not append user event",
                    ));
                }
                self.events
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push((req.kind, req.payload));
                Ok(Value::Null)
            }
            _ => Err(HostError::new("unknown", format!("session.{method}"))),
        }
    }

    fn handle_llm(&self, method: &str, input: Value) -> Result<Value, HostError> {
        if method != "complete" {
            return Err(HostError::new("unknown", format!("llm.{method}")));
        }
        let req: CompleteReq = decode(input)?;
        self.llm_requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(req);
        match self
            .llm_reply
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        {
            Some(Ok(res)) => encode(&res),
            Some(Err(err)) => Err(err),
            None => Err(HostError::new("llm", "no llm reply configured")),
        }
    }

    fn handle_external(&self, method: &str, input: Value) -> Result<Value, HostError> {
        match method {
            "run_external_turn" => {
                let req: ExternalTurnReq = decode(input)?;
                self.ext_requests
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(req);
                match self
                    .ext_reply
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone()
                {
                    Some(Ok(res)) => encode(&res),
                    Some(Err(err)) => Err(err),
                    None => Err(HostError::new("external", "no external reply configured")),
                }
            }
            "cancel_external_turn" => {
                let req: CancelTurnReq = decode(input)?;
                self.ext_cancels
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(req.session_id);
                Ok(Value::Null)
            }
            _ => Err(HostError::new("unknown", format!("external.{method}"))),
        }
    }

    fn handle_emit(&self, topic: &str, payload: Value) -> Result<Value, HostError> {
        self.emitted
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((topic.to_owned(), payload.clone()));
        if topic == topics::AGENT_PRE_TURN {
            let mut pre: PreTurnPayload = decode(payload)?;
            if let Some(hook) = self
                .pre_turn_override
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
            {
                hook(&mut pre);
            }
            if self.later_pre_turn_interceptor_fails {
                return Err(HostError::new("pre_turn_hook", "later interceptor failed"));
            }
            return encode(&pre);
        }
        Ok(payload)
    }

    fn done_events(&self) -> Vec<Value> {
        self.emitted
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|(topic, _)| topic == topics::AGENT_DONE)
            .map(|(_, payload)| payload.clone())
            .collect()
    }

    fn stored_checkpoint(&self) -> LoopCheckpoint {
        let value = self
            .checkpoint
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .expect("checkpoint");
        serde_json::from_value(value).expect("decode checkpoint")
    }
}

impl Host for HookHost {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        let result = self.handle_call(service, method, input);
        Box::pin(async move { result })
    }

    fn emit<'a>(
        &'a self,
        topic: &'a str,
        payload: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        let result = self.handle_emit(topic, payload);
        Box::pin(async move { result })
    }
}

#[test]
fn pre_turn_overrides_model_config_and_reports_error_code_and_account_id() {
    let host = HookHost::default();
    host.set_pre_turn(|pre| {
        pre.model_config.account_id = Some("acct-2".to_owned());
        pre.model_config.api_key = Some("sk-selected".to_owned());
    });
    *host.llm_reply.lock().unwrap() = Some(Err(HostError::new("http_429", "rate limited")));

    let res = block_on(driver::run_turn(&host, request(4, None))).expect("turn");
    assert!(matches!(res.phase, LoopPhase::Failed { .. }));

    let llm_reqs = host.llm_requests.lock().unwrap();
    assert_eq!(llm_reqs.len(), 1);
    assert_eq!(llm_reqs[0].config.api_key.as_deref(), Some("sk-selected"));

    let done = host.done_events();
    assert_eq!(done.len(), 1);
    assert_eq!(done[0]["error_code"], json!("http_429"));
    assert_eq!(done[0]["account_id"], json!("acct-2"));
}

#[test]
fn resume_reports_the_account_from_the_checkpoint() {
    let host = HookHost::default();
    host.set_pre_turn(|pre| pre.model_config.account_id = Some("acct-2".to_owned()));
    let parked = block_on(driver::run_turn(&host, request(4, Some(0)))).unwrap();
    assert_eq!(parked.phase, LoopPhase::PendingModel);
    assert!(host.llm_requests.lock().unwrap().is_empty());
    assert!(host.done_events().is_empty());

    host.set_pre_turn(|_| panic!("resume must not run the pre-turn hook"));
    *host.llm_reply.lock().unwrap() = Some(Err(HostError::new("http_429", "rate limited")));
    let resumed = block_on(driver::resume(
        &host,
        ResumeReq {
            session_id: parked.session_id,
            step_budget: None,
        },
    ))
    .unwrap();
    assert!(matches!(resumed.phase, LoopPhase::Failed { .. }));
    assert_eq!(
        host.llm_requests.lock().unwrap()[0]
            .config
            .account_id
            .as_deref(),
        Some("acct-2")
    );
    let done = host.done_events();
    assert_eq!(done.len(), 1);
    assert_eq!(done[0]["turn_id"], parked.turn_id);
    assert_eq!(done[0]["account_id"], "acct-2");
    assert_eq!(done[0]["error_code"], "http_429");
}

#[test]
fn pre_turn_abort_defers_prompt_until_a_turn_can_run() {
    let host = HookHost::default();
    host.set_pre_turn(|pre| {
        pre.model_config.account_id = Some("acct-1".to_owned());
        pre.abort_reason = Some("all accounts cooling down".to_owned());
    });

    let res = block_on(driver::run_turn(&host, request(4, None))).expect("turn");
    assert_eq!(
        res.phase,
        LoopPhase::Failed {
            error: "all accounts cooling down".to_owned()
        }
    );
    assert_eq!(res.steps_executed, 0);
    assert!(host.llm_requests.lock().unwrap().is_empty());

    let done = host.done_events();
    assert_eq!(done.len(), 1);
    assert_eq!(done[0]["error_code"], json!("turn_aborted"));
    assert!(done[0].get("account_id").is_none());
    assert!(
        !host
            .emitted
            .lock()
            .unwrap()
            .iter()
            .any(|(topic, _)| topic == topics::AGENT_SYSTEM_PROMPT)
    );
    assert!(
        host.events
            .lock()
            .unwrap()
            .iter()
            .any(|(kind, _)| kind == "user_message")
    );

    host.set_pre_turn(|_| {});
    let mut next = request(4, None);
    next.prompt = "try again".to_owned();
    block_on(driver::run_turn(&host, next)).unwrap();
    let requests = host.llm_requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].messages.len(), 2);
    assert_eq!(requests[0].messages[0].role, "system");
    assert_eq!(requests[0].messages[1].content, "try again");
}

#[test]
fn pre_turn_external_loop_service_runs_turn_and_persists_transcript() {
    let host = HookHost::default();
    host.set_pre_turn(|pre| {
        pre.model_config.account_id = Some("cli-acct".to_owned());
        pre.external_loop_service = Some(EXT_SERVICE.to_owned());
    });
    *host.ext_reply.lock().unwrap() = Some(Ok(ExternalTurnRes {
        answer: "done from external loop".to_owned(),
        error: None,
        error_code: None,
    }));

    let res = block_on(driver::run_turn(&host, request(4, None))).expect("turn");
    assert_eq!(
        res.phase,
        LoopPhase::Completed {
            answer: "done from external loop".to_owned()
        }
    );
    assert!(host.llm_requests.lock().unwrap().is_empty());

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

    let checkpoint = host.stored_checkpoint();
    assert_eq!(checkpoint.messages.last().unwrap().role, "assistant");
    assert_eq!(
        checkpoint.messages.last().unwrap().content,
        "done from external loop"
    );

    let events = host.events.lock().unwrap();
    assert!(events.iter().any(|(kind, _)| kind == "user_message"));
    assert!(events.iter().any(|(kind, payload)| {
        kind == "assistant_message" && payload["content"] == json!("done from external loop")
    }));
}

#[test]
fn external_loop_error_marks_failed_and_emits_error_code() {
    let host = HookHost::default();
    host.set_pre_turn(|pre| {
        pre.model_config.account_id = Some("cli-acct".to_owned());
        pre.external_loop_service = Some(EXT_SERVICE.to_owned());
    });
    *host.ext_reply.lock().unwrap() = Some(Ok(ExternalTurnRes {
        answer: String::new(),
        error: Some("token expired".to_owned()),
        error_code: Some("auth_expired".to_owned()),
    }));

    let res = block_on(driver::run_turn(&host, request(4, None))).expect("turn");
    assert_eq!(
        res.phase,
        LoopPhase::Failed {
            error: "token expired".to_owned()
        }
    );
    let done = host.done_events();
    assert_eq!(done.len(), 1);
    assert_eq!(done[0]["error_code"], json!("auth_expired"));
    assert_eq!(done[0]["account_id"], json!("cli-acct"));
}

#[test]
fn cancel_turn_forwards_to_active_external_loop_service() {
    let host = HookHost::default();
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
fn denying_a_pin_leaves_the_admitted_history_and_its_config_for_compaction() {
    let host = HookHost::default();
    let mut previous = checkpoint(4);
    previous.messages = long_conversation();
    previous.model_config.account_id = Some("account-a".to_owned());
    previous.model_config.model = "admitted-model".to_owned();
    *host.checkpoint.lock().unwrap() = Some(encode(&previous).unwrap());
    host.set_pre_turn(|pre| {
        pre.model_config.account_id = Some("account-b".to_owned());
        pre.model_config.model = "denied-model".to_owned();
        pre.abort_reason = Some("account unavailable".to_owned());
    });

    let mut denied = request(4, None);
    denied.prompt = "denied input".to_owned();
    let turn = block_on(driver::run_turn(&host, denied)).unwrap();
    assert!(matches!(turn.phase, LoopPhase::Failed { .. }));
    assert_eq!(turn.turn_id, previous.turn_id + 1);
    let checkpoint = host.stored_checkpoint();
    assert_eq!(checkpoint.messages, previous.messages);
    assert_eq!(
        encode(&checkpoint.model_config).unwrap(),
        encode(&previous.model_config).unwrap()
    );
    assert_eq!(host.done_events()[0]["account_id"], "account-a");
    assert!(host.llm_requests.lock().unwrap().is_empty());

    *host.llm_reply.lock().unwrap() = Some(Ok(response("summary", Vec::new())));
    assert!(
        block_on(compact::compact(&host, compact_request()))
            .unwrap()
            .compacted
    );
    let requests = host.llm_requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].config.account_id.as_deref(), Some("account-a"));
    assert_eq!(requests[0].config.model, "admitted-model");
}

#[test]
fn resume_cannot_run_an_aborted_turn_after_user_event_append_fails() {
    let host = HookHost {
        user_append_fails: true,
        ..Default::default()
    };
    host.set_pre_turn(|pre| {
        pre.abort_reason = Some("no accounts".to_owned());
        pre.external_loop_service = Some(EXT_SERVICE.to_owned());
    });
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
    assert!(host.llm_requests.lock().unwrap().is_empty());
    assert!(host.ext_requests.lock().unwrap().is_empty());
    assert!(block_on(crate::store::active_external_service(&host, "session")).is_none());
}

#[test]
fn an_error_after_an_abort_does_not_admit_the_original_request() {
    let host = HookHost {
        later_pre_turn_interceptor_fails: true,
        ..Default::default()
    };
    host.set_pre_turn(|pre| pre.abort_reason = Some("no accounts".to_owned()));
    let error = block_on(driver::run_turn(&host, request(4, None))).unwrap_err();
    assert_eq!(error.code, "pre_turn_hook");
    assert!(host.checkpoint.lock().unwrap().is_none());
    assert!(host.llm_requests.lock().unwrap().is_empty());
}
