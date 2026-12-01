#![allow(clippy::expect_used)]

use std::sync::Mutex;

use nacho_contracts::services;
use nacho_contracts::ui::{UiNode, UiSurface};
use serde_json::{Value, json};

use super::{FakeHost, action, block_on, projects, provider_state, runtimes};
use crate::api;
use crate::manifest::SERVICE;

fn file_store_kernel_status(active: bool) -> Value {
    let state = if active { "Active" } else { "Disabled" };
    json!({
        "plugins": [
            {
                "id": "nacho.file-store-local",
                "version": "0.1.0",
                "provides": [services::FILE_STORE],
                "requires": [services::STORAGE],
                "state": state
            }
        ]
    })
}

fn find_composer_scope(node: &UiNode) -> Option<Option<String>> {
    match node {
        UiNode::Composer {
            attachment_scope, ..
        } => Some(attachment_scope.clone()),
        UiNode::Box { children, .. }
        | UiNode::Clickable { children, .. }
        | UiNode::Scroll { children, .. }
        | UiNode::Column { children, .. }
        | UiNode::Row { children, .. }
        | UiNode::Card { children, .. } => children.iter().find_map(find_composer_scope),
        UiNode::SplitPane { first, second, .. } => {
            find_composer_scope(first).or_else(|| find_composer_scope(second))
        }
        _ => None,
    }
}

fn composer_scope(host: &FakeHost) -> Option<String> {
    let value = block_on(api::dispatch(host, SERVICE, "render_ui", Value::Null)).expect("render");
    let surface: UiSurface = serde_json::from_value(value).expect("surface");
    find_composer_scope(&surface.root).expect("composer")
}

#[test]
fn composer_sets_attachment_scope_only_when_file_store_is_active() {
    let inactive = FakeHost {
        providers: Mutex::new(provider_state(true)),
        runtimes: Mutex::new(runtimes(true)),
        projects: Mutex::new(projects()),
        kernel: Mutex::new(file_store_kernel_status(false)),
        ..FakeHost::default()
    };
    assert_eq!(composer_scope(&inactive), None);

    let active = FakeHost {
        providers: Mutex::new(provider_state(true)),
        runtimes: Mutex::new(runtimes(true)),
        projects: Mutex::new(projects()),
        kernel: Mutex::new(file_store_kernel_status(true)),
        ..FakeHost::default()
    };
    assert_eq!(composer_scope(&active).as_deref(), Some("default"));

    active.seed_studio(json!({ "selected_session_id": "sess-42" }));
    assert_eq!(composer_scope(&active).as_deref(), Some("sess-42"));
}

#[test]
fn send_prompt_forwards_attachments_on_run_turn_without_resolving() {
    let mut providers = provider_state(true);
    providers["active_supports_vision"] = json!(true);
    let host = FakeHost {
        providers: Mutex::new(providers),
        runtimes: Mutex::new(runtimes(true)),
        projects: Mutex::new(projects()),
        ..FakeHost::default()
    };

    let res = action(
        &host,
        "send_prompt",
        json!({
            "fields": { "prompt": "review these" },
            "attachments": [
                { "id": "att_1", "name": "report.pdf", "mime_type": "application/pdf", "size_bytes": 2048 },
                { "id": "att_2", "name": "shot.png", "mime_type": "image/png", "size_bytes": 8 }
            ]
        }),
    );
    assert!(res.ok);

    let turns = host.runtime_turns.lock().expect("turns");
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].prompt, "review these");
    assert!(turns[0].images.is_empty());
    assert_eq!(turns[0].attachments.len(), 2);
    assert_eq!(turns[0].attachments[0].id, "att_1");
    assert_eq!(turns[0].attachments[1].id, "att_2");
    let calls = host.calls.lock().expect("calls");
    assert!(!calls.iter().any(|c| c.starts_with(services::FILE_STORE)));
}

#[test]
fn send_prompt_during_running_turn_forwards_attachments_on_steer() {
    let host = FakeHost {
        providers: Mutex::new(provider_state(true)),
        runtimes: Mutex::new(runtimes(false)),
        projects: Mutex::new(projects()),
        running: Mutex::new(true),
        ..FakeHost::default()
    };
    host.seed_studio(json!({ "selected_session_id": "sess-run" }));

    let res = action(
        &host,
        "send_prompt",
        json!({
            "fields": { "prompt": "also check this" },
            "attachments": [
                { "id": "att_9", "name": "notes.md", "mime_type": "text/markdown", "size_bytes": 128 }
            ]
        }),
    );
    assert!(res.ok);

    let steers = host.steers.lock().expect("steers");
    assert_eq!(steers.len(), 1);
    assert_eq!(steers[0]["content"], "also check this");
    assert_eq!(steers[0]["attachments"][0]["id"], "att_9");
    let calls = host.calls.lock().expect("calls");
    assert!(!calls.iter().any(|c| c.starts_with(services::FILE_STORE)));
}
