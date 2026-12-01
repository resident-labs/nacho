use nacho_contracts::commands::{CommandDef, ListCommandsRes};
use serde_json::{Value, json};

use super::{FakeHost, call, register, run};
use crate::host::decode;
use crate::store::COMMANDS_NS;

fn list(host: &FakeHost) -> Vec<CommandDef> {
    let response: ListCommandsRes = decode(call(host, "list", json!({})).unwrap()).unwrap();
    response.commands
}

fn names(commands: &[CommandDef]) -> Vec<&str> {
    commands
        .iter()
        .map(|command| command.name.as_str())
        .collect()
}

#[test]
fn list_is_empty_without_commands() {
    assert!(list(&FakeHost::default()).is_empty());
}

#[test]
fn list_returns_registered_commands_sorted_by_name() {
    let host = FakeHost::default();
    register(&host, "plugin.b", "zeta", "service.b").unwrap();
    register(&host, "plugin.a", "alpha", "service.a").unwrap();
    register(&host, "plugin.b", "mid", "service.b").unwrap();
    let commands = list(&host);
    assert_eq!(names(&commands), vec!["alpha", "mid", "zeta"]);
    assert_eq!(commands[0].description, "a command");
}

#[test]
fn list_keeps_one_entry_per_name_the_one_run_picks() {
    let host = FakeHost::with_owner("service.first", Ok(json!({ "prompt": "first" })));
    register(&host, "plugin.first", "go", "service.first").unwrap();
    let shadow = json!({
        "plugin_id": "plugin.second",
        "service": "service.second",
        "def": { "name": "go", "description": "shadowed" }
    });
    host.storage.lock().unwrap().insert(
        (COMMANDS_NS.to_owned(), "plugin.second::go".to_owned()),
        shadow,
    );
    let commands = list(&host);
    assert_eq!(names(&commands), vec!["go"]);
    assert_eq!(commands[0].description, "a command");
    assert_eq!(run(&host, "go", "").prompt.as_deref(), Some("first"));
}

#[test]
fn list_ignores_its_input_and_emits_nothing() {
    let host = FakeHost::default();
    register(&host, "plugin.a", "go", "service.a").unwrap();
    let emitted = host.emitted().len();
    let response = call(&host, "list", Value::Null).unwrap();
    assert_eq!(response["commands"][0]["name"], "go");
    assert_eq!(host.emitted().len(), emitted);
}
