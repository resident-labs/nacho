#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Mutex;

use nacho_contracts::commands::{CommandDef, RegisterCommandReq, RunCommandReq, RunCommandRes};
use nacho_contracts::services;
use nacho_contracts::storage::{KvDeleteReq, KvEntry, KvListReq, KvListRes, KvPutReq};
use nacho_contracts::topics;
use nacho_kernel::PluginInstance;
use serde_json::{Value, json};

use crate::api;
use crate::host::{Host, HostError, HostFuture, decode, encode};
use crate::manifest::{ID, PROVIDES, REQUIRES};
use crate::native::CommandsNativePlugin;

mod list;

#[derive(Default)]
struct FakeHost {
    storage: Mutex<BTreeMap<(String, String), Value>>,
    emitted: Mutex<Vec<String>>,
    owners: Mutex<BTreeMap<String, Result<Value, HostError>>>,
    owner_calls: Mutex<Vec<(String, String, Value)>>,
}

impl FakeHost {
    fn with_owner(service: &str, reply: Result<Value, HostError>) -> Self {
        let host = Self::default();
        host.owners
            .lock()
            .unwrap()
            .insert(service.to_owned(), reply);
        host
    }

    fn handle(&self, service: &str, method: &str, input: Value) -> Result<Value, HostError> {
        match (service, method) {
            (services::STORAGE, "kv_put") => self.put(input),
            (services::STORAGE, "kv_delete") => self.delete(input),
            (services::STORAGE, "kv_list") => self.list(input),
            _ => self.owner(service, method, input),
        }
    }

    fn put(&self, input: Value) -> Result<Value, HostError> {
        let request: KvPutReq = decode(input)?;
        self.storage
            .lock()
            .unwrap()
            .insert((request.namespace, request.key), request.value);
        Ok(Value::Null)
    }

    fn delete(&self, input: Value) -> Result<Value, HostError> {
        let request: KvDeleteReq = decode(input)?;
        self.storage
            .lock()
            .unwrap()
            .remove(&(request.namespace, request.key));
        Ok(Value::Null)
    }

    fn list(&self, input: Value) -> Result<Value, HostError> {
        let request: KvListReq = decode(input)?;
        let entries = self
            .storage
            .lock()
            .unwrap()
            .iter()
            .filter(|((namespace, key), _)| {
                namespace == &request.namespace && key.starts_with(&request.prefix)
            })
            .map(|((_, key), value)| KvEntry {
                key: key.clone(),
                value: value.clone(),
            })
            .collect();
        encode(&KvListRes { entries })
    }

    fn owner(&self, service: &str, method: &str, input: Value) -> Result<Value, HostError> {
        self.owner_calls
            .lock()
            .unwrap()
            .push((service.to_owned(), method.to_owned(), input));
        self.owners
            .lock()
            .unwrap()
            .get(service)
            .cloned()
            .unwrap_or_else(|| {
                Err(HostError::new(
                    "service_not_found",
                    format!("service '{service}' not found"),
                ))
            })
    }

    fn emitted(&self) -> Vec<String> {
        self.emitted.lock().unwrap().clone()
    }

    fn stored_keys(&self) -> Vec<String> {
        self.storage
            .lock()
            .unwrap()
            .keys()
            .map(|(_, key)| key.clone())
            .collect()
    }
}

impl Host for FakeHost {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        let result = self.handle(service, method, input);
        Box::pin(async move { result })
    }

    fn emit<'a>(&'a self, topic: &'a str, _data: Value) -> HostFuture<'a, Result<(), HostError>> {
        self.emitted.lock().unwrap().push(topic.to_owned());
        Box::pin(async { Ok(()) })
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

fn call(host: &FakeHost, method: &str, input: Value) -> Result<Value, HostError> {
    block_on(api::dispatch(host, services::COMMANDS, method, input))
}

fn register(
    host: &FakeHost,
    plugin_id: &str,
    name: &str,
    service: &str,
) -> Result<Value, HostError> {
    let request = RegisterCommandReq {
        plugin_id: plugin_id.to_owned(),
        service: service.to_owned(),
        def: CommandDef {
            name: name.to_owned(),
            description: "a command".to_owned(),
        },
    };
    call(host, "register_command", encode(&request).unwrap())
}

fn run(host: &FakeHost, name: &str, args: &str) -> RunCommandRes {
    let request = RunCommandReq {
        session_id: "s1".to_owned(),
        name: name.to_owned(),
        args: args.to_owned(),
    };
    decode(call(host, "run", encode(&request).unwrap()).unwrap()).unwrap()
}

#[test]
fn manifest_is_stable() {
    let manifest = CommandsNativePlugin::default().describe();
    assert_eq!(manifest.id, ID);
    assert_eq!(manifest.version, "0.1.0");
    assert_eq!(manifest.provides, PROVIDES.to_vec());
    assert_eq!(manifest.requires, REQUIRES.to_vec());
    assert_eq!(manifest.provides, vec![services::COMMANDS.to_owned()]);
    assert_eq!(manifest.requires, vec![services::STORAGE.to_owned()]);
}

#[test]
fn registered_command_runs_through_its_owner_and_returns_the_prompt() {
    let host = FakeHost::with_owner("service.owner", Ok(json!({ "prompt": "do it" })));
    register(&host, "plugin.owner", "go", "service.owner").unwrap();
    let response = run(&host, "go", "now");
    assert!(response.found);
    assert_eq!(response.prompt.as_deref(), Some("do it"));
    assert_eq!(response.banner, None);
    assert_eq!(response.error, None);
}

#[test]
fn run_forwards_session_id_name_and_args_to_the_owner_service() {
    let host = FakeHost::with_owner("service.owner", Ok(Value::Null));
    register(&host, "plugin.owner", "go", "service.owner").unwrap();
    run(&host, "go", "the goal");
    let calls = host.owner_calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, "service.owner");
    assert_eq!(calls[0].1, "run_command");
    assert_eq!(
        calls[0].2,
        json!({ "session_id": "s1", "name": "go", "args": "the goal" })
    );
}

#[test]
fn handled_outcome_has_no_prompt_and_keeps_the_banner() {
    let host = FakeHost::with_owner("service.owner", Ok(json!({ "banner": "done here" })));
    register(&host, "plugin.owner", "go", "service.owner").unwrap();
    let value = call(
        &host,
        "run",
        json!({ "session_id": "s1", "name": "go", "args": "" }),
    )
    .unwrap();
    assert_eq!(value, json!({ "found": true, "banner": "done here" }));
}

#[test]
fn null_owner_answer_is_handled_without_banner() {
    let host = FakeHost::with_owner("service.owner", Ok(Value::Null));
    register(&host, "plugin.owner", "go", "service.owner").unwrap();
    let response = run(&host, "go", "");
    assert!(response.found);
    assert_eq!(response.prompt, None);
    assert_eq!(response.banner, None);
}

#[test]
fn unknown_name_is_not_found_and_never_calls_an_owner() {
    let host = FakeHost::default();
    register(&host, "plugin.owner", "go", "service.owner").unwrap();
    let response = run(&host, "other", "");
    assert!(!response.found);
    assert!(host.owner_calls.lock().unwrap().is_empty());
}

#[test]
fn stale_owner_is_not_found() {
    let stale = [
        HostError::new("unknown_service", "no such service service.owner"),
        HostError::new("unknown_method", "no run_command"),
        HostError::new("kernel", "service 'service.owner' not found"),
        HostError::new(
            "kernel",
            "plugin error [unknown_method]: unsupported call service.owner.run_command",
        ),
    ];
    for error in stale {
        let host = FakeHost::with_owner("service.owner", Err(error));
        register(&host, "plugin.owner", "go", "service.owner").unwrap();
        let response = run(&host, "go", "");
        assert!(!response.found);
        assert_eq!(response.error, None);
    }
}

#[test]
fn nested_unknown_method_from_a_handler_is_an_error_not_a_missing_owner() {
    let errors = [
        HostError::new(
            "unknown_method",
            "unsupported call service.session.get_events",
        ),
        HostError::new(
            "kernel",
            "plugin error [unknown_method]: unsupported call service.session.get_events",
        ),
    ];
    for error in errors {
        let message = error.message.clone();
        let host = FakeHost::with_owner("service.owner", Err(error));
        register(&host, "plugin.owner", "go", "service.owner").unwrap();
        let response = run(&host, "go", "");
        assert!(response.found);
        assert_eq!(response.error, Some(message));
        assert_eq!(host.stored_keys().len(), 1);
    }
}

#[test]
fn nested_unknown_service_from_a_handler_is_an_error_and_keeps_the_command() {
    let errors = [
        HostError::new("unknown_service", "no such service service.optional"),
        HostError::new(
            "kernel",
            "plugin error [unknown_service]: service.optional is not mounted",
        ),
    ];
    for error in errors {
        let message = error.message.clone();
        let host = FakeHost::with_owner("service.owner", Err(error));
        register(&host, "plugin.owner", "go", "service.owner").unwrap();
        let response = run(&host, "go", "");
        assert!(response.found);
        assert_eq!(response.error, Some(message));
        assert_eq!(host.stored_keys().len(), 1);
    }
}

#[test]
fn a_missing_owner_is_evicted_so_its_name_can_be_registered_again() {
    let host = FakeHost::default();
    register(&host, "plugin.owner", "go", "service.owner").unwrap();
    assert!(!run(&host, "go", "").found);
    assert!(host.stored_keys().is_empty());
    register(&host, "plugin.other", "go", "service.other").unwrap();
    assert_eq!(host.stored_keys().len(), 1);
}

#[test]
fn other_owner_error_is_reported_as_found_with_its_message() {
    let host = FakeHost::with_owner(
        "service.owner",
        Err(HostError::new("invalid_title", "title must not be empty")),
    );
    register(&host, "plugin.owner", "go", "service.owner").unwrap();
    let response = run(&host, "go", "");
    assert!(response.found);
    assert_eq!(response.prompt, None);
    assert_eq!(response.error.as_deref(), Some("title must not be empty"));
}

#[test]
fn invalid_names_are_rejected() {
    let host = FakeHost::default();
    for name in ["", "/", "//go", "a/b", "two words", "tab\tname", "a::b"] {
        let error = register(&host, "plugin.owner", name, "service.owner").unwrap_err();
        assert_eq!(error.code, "invalid_name", "{name:?}");
    }
    assert!(host.stored_keys().is_empty());
}

#[test]
fn another_plugin_cannot_take_a_registered_name() {
    let host = FakeHost::default();
    register(&host, "plugin.one", "go", "service.one").unwrap();
    let error = register(&host, "plugin.two", "go", "service.two").unwrap_err();
    assert_eq!(error.code, "command_taken");
    register(&host, "plugin.two", "other", "service.two").unwrap();
    assert_eq!(
        host.stored_keys(),
        vec!["plugin.one::go".to_owned(), "plugin.two::other".to_owned()]
    );
}

#[test]
fn same_plugin_can_register_its_command_again() {
    let host = FakeHost::with_owner("service.next", Ok(json!({ "prompt": "new" })));
    register(&host, "plugin.one", "go", "service.old").unwrap();
    register(&host, "plugin.one", "go", "service.next").unwrap();
    assert_eq!(host.stored_keys().len(), 1);
    assert_eq!(run(&host, "go", "").prompt.as_deref(), Some("new"));
}

#[test]
fn unregister_removes_every_command_of_that_plugin_only() {
    let host = FakeHost::with_owner("service.two", Ok(Value::Null));
    register(&host, "plugin.one", "a", "service.one").unwrap();
    register(&host, "plugin.one", "b", "service.one").unwrap();
    register(&host, "plugin.two", "c", "service.two").unwrap();
    call(
        &host,
        "unregister_plugin",
        json!({ "plugin_id": "plugin.one" }),
    )
    .unwrap();
    assert!(!run(&host, "a", "").found);
    assert!(!run(&host, "b", "").found);
    assert!(run(&host, "c", "").found);
}

#[test]
fn register_and_unregister_emit_ui_updated() {
    let host = FakeHost::default();
    register(&host, "plugin.one", "a", "service.one").unwrap();
    call(
        &host,
        "unregister_plugin",
        json!({ "plugin_id": "plugin.one" }),
    )
    .unwrap();
    let emitted = host.emitted();
    assert_eq!(
        emitted,
        vec![topics::UI_UPDATED.to_owned(), topics::UI_UPDATED.to_owned()]
    );
}

#[test]
fn unknown_method_and_service_are_rejected() {
    let host = FakeHost::default();
    let error = call(&host, "missing", Value::Null).unwrap_err();
    assert_eq!(error.code, "unknown_method");
    let error = block_on(api::dispatch(&host, "service.other", "run", Value::Null)).unwrap_err();
    assert_eq!(error.code, "unknown_method");
}

#[test]
fn owner_error_mentioning_not_found_is_still_an_error() {
    let host = FakeHost::with_owner(
        "service.owner",
        Err(HostError::new(
            "kernel",
            "plugin error [invalid]: session abc not found",
        )),
    );
    register(&host, "plugin.owner", "go", "service.owner").unwrap();
    let response = run(&host, "go", "");
    assert!(response.found);
    assert_eq!(
        response.error.as_deref(),
        Some("plugin error [invalid]: session abc not found")
    );
}

#[test]
fn owner_service_that_is_gone_is_not_found() {
    let host = FakeHost::default();
    register(&host, "plugin.owner", "go", "service.owner").unwrap();
    let response = run(&host, "go", "");
    assert!(!response.found);
    assert_eq!(response.error, None);
}

#[test]
fn names_are_lowercased_and_lose_one_leading_slash() {
    let host = FakeHost::with_owner("service.owner", Ok(json!({ "prompt": "p" })));
    register(&host, "plugin.owner", "/Go", "service.owner").unwrap();
    assert_eq!(host.stored_keys(), vec!["plugin.owner::go".to_owned()]);
    assert!(run(&host, "GO", "").found);
    assert!(run(&host, "/go", "").found);
    let calls = host.owner_calls.lock().unwrap();
    assert_eq!(calls[0].2["name"], "go");
    drop(calls);
    let error = register(&host, "plugin.owner", "//x", "service.owner").unwrap_err();
    assert_eq!(error.code, "invalid_name");
}

#[test]
fn deactivated_owner_loses_its_commands() {
    let host = FakeHost::with_owner("service.owner", Ok(Value::Null));
    register(&host, "plugin.owner", "go", "service.owner").unwrap();
    register(&host, "plugin.keep", "stay", "service.owner").unwrap();
    block_on(api::on_event(
        &host,
        topics::PLUGIN_DEACTIVATED,
        json!({ "plugin_id": "plugin.owner" }),
    ));
    assert!(!run(&host, "go", "").found);
    assert!(run(&host, "stay", "").found);
}

#[test]
fn other_topics_do_not_remove_commands() {
    let host = FakeHost::with_owner("service.owner", Ok(Value::Null));
    register(&host, "plugin.owner", "go", "service.owner").unwrap();
    block_on(api::on_event(
        &host,
        topics::UI_UPDATED,
        json!({ "plugin_id": "plugin.owner" }),
    ));
    assert!(run(&host, "go", "").found);
}

#[test]
fn undecodable_owner_reply_is_an_error_not_a_missing_command() {
    let host = FakeHost::with_owner("service.owner", Ok(json!({ "prompt": 7 })));
    register(&host, "plugin.owner", "go", "service.owner").unwrap();
    let response = run(&host, "go", "");
    assert!(response.found);
    assert_eq!(response.prompt, None);
    assert_eq!(
        response.error.as_deref(),
        Some("invalid reply from service.owner")
    );
}
