#![allow(clippy::expect_used)]

use std::sync::Mutex;

use nacho_contracts::services;
use nacho_contracts::ui::{UiNode, UiSurface};
use serde_json::{Value, json};

use super::{FakeHost, action, block_on, projects, provider_state, runtimes};
use crate::api;
use crate::api::attachments::encode_base64;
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
fn send_prompt_appends_attachment_paths_and_loads_vision_images() {
    let temp = std::env::temp_dir().join("nacho-ui-conv-att-test.png");
    std::fs::write(&temp, b"\x89PNG\r\n\x1a\n").expect("write png");

    let mut providers = provider_state(true);
    providers["active_supports_vision"] = json!(true);
    let host = FakeHost {
        providers: Mutex::new(providers),
        runtimes: Mutex::new(runtimes(true)),
        projects: Mutex::new(projects()),
        ..FakeHost::default()
    };
    {
        let mut files = host.resolved_files.lock().expect("files");
        files.insert(
            "att_1".to_owned(),
            json!({
                "session_path": "/files/report.pdf",
                "host_path": "/files/report.pdf",
                "name": "report.pdf",
                "mime_type": "application/pdf",
                "size_bytes": 2048
            }),
        );
        files.insert(
            "att_2".to_owned(),
            json!({
                "session_path": temp.to_string_lossy(),
                "host_path": temp.to_string_lossy(),
                "name": "shot.png",
                "mime_type": "image/png",
                "size_bytes": 8
            }),
        );
    }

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
    let _ = std::fs::remove_file(&temp);
    assert!(res.ok);

    let turns = host.runtime_turns.lock().expect("turns");
    assert_eq!(turns.len(), 1);
    assert!(turns[0].prompt.starts_with("review these\n\n[Attachments: "));
    assert!(turns[0].prompt.contains("/files/report.pdf (2 KB, application/pdf)"));
    assert!(turns[0].prompt.contains("(8 B, image/png)"));
    assert_eq!(turns[0].images.len(), 1);
    assert_eq!(turns[0].images[0].id, "att_2");
    assert_eq!(turns[0].images[0].data_base64, encode_base64(b"\x89PNG\r\n\x1a\n"));
}

#[test]
fn base64_encoder_matches_rfc4648_vectors() {
    assert_eq!(encode_base64(b""), "");
    assert_eq!(encode_base64(b"f"), "Zg==");
    assert_eq!(encode_base64(b"fo"), "Zm8=");
    assert_eq!(encode_base64(b"foo"), "Zm9v");
    assert_eq!(encode_base64(b"foobar"), "Zm9vYmFy");
}
