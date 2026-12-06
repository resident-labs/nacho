#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::PathBuf;

use crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use nacho_contracts::ui::{
    Axis, ButtonVariant, DropdownItem, DropdownSidePanel, KeybindingScope, MenuDivider,
    MenuPlacement, NodeStyle, ScrollMode, ThemePatch, UiActionTarget, UiKeybinding, UiNode,
    UiSnapshot, UiTone,
};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use serde_json::json;
use tokio::sync::mpsc;

use crate::client::{EndpointKind, ws_url_for_local};
use crate::events::{EventOutcome, handle_key, handle_mouse};
use crate::input::InputBuffer;
use crate::keybindings::match_keybinding;
use crate::markdown;
use crate::render::render_snapshot;
use crate::state::TuiState;
use crate::theme::{Palette, parse_hex_color};
use crate::transport::{LaunchMode, boot_in_process, parse_launch_args};

fn render_to_string(snapshot: &UiSnapshot, state: &mut TuiState, w: u16, h: u16) -> String {
    let backend = TestBackend::new(w, h);
    let mut terminal = Terminal::new(backend).expect("terminal");
    terminal
        .draw(|frame| {
            let area = frame.area();
            render_snapshot(snapshot, area, frame.buffer_mut(), state);
        })
        .expect("draw");
    let buf = terminal.backend().buffer();
    let mut lines = Vec::with_capacity(usize::from(h));
    for y in 0..h {
        let mut line = String::with_capacity(usize::from(w));
        for x in 0..w {
            line.push_str(buf[(x, y)].symbol());
        }
        lines.push(line);
    }
    lines.join("\n")
}

fn press(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
    KeyEvent::new(code, modifiers)
}

fn click(col: u16, row: u16) -> MouseEvent {
    MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: col,
        row,
        modifiers: KeyModifiers::NONE,
    }
}

fn wheel(col: u16, row: u16, up: bool) -> MouseEvent {
    MouseEvent {
        kind: if up {
            MouseEventKind::ScrollUp
        } else {
            MouseEventKind::ScrollDown
        },
        column: col,
        row,
        modifiers: KeyModifiers::NONE,
    }
}

#[test]
fn launch_args_and_ws_urls_parse_cleanly() {
    assert_eq!(
        parse_launch_args(["--memory".to_owned()]),
        LaunchMode::InProcess {
            db_path: None,
            safe_mode: false,
        }
    );
    assert_eq!(
        parse_launch_args([
            "--db".to_owned(),
            "/tmp/nacho.sqlite".to_owned(),
            "--safe-mode".to_owned(),
        ]),
        LaunchMode::InProcess {
            db_path: Some(PathBuf::from("/tmp/nacho.sqlite")),
            safe_mode: true,
        }
    );
    assert_eq!(
        parse_launch_args([
            "--remote".to_owned(),
            "http://127.0.0.1:7420/rpc".to_owned(),
        ]),
        LaunchMode::Remote(EndpointKind::Local(
            "http://127.0.0.1:7420/rpc".to_owned()
        ))
    );
    assert_eq!(
        ws_url_for_local("http://127.0.0.1:7420/rpc").as_deref(),
        Some("ws://127.0.0.1:7420/ws")
    );
}

#[test]
fn theme_and_markdown_render_cleanly() {
    let palette = Palette::from_patch(&ThemePatch {
        mode: Some("light".to_owned()),
        accent: Some("#ff6b2c".to_owned()),
        ..ThemePatch::default()
    });
    assert!(palette.is_light);
    assert_eq!(palette.accent, parse_hex_color("#ff6b2c").unwrap());
    let lines = markdown::render_lines(
        "# Title\n\n- **Bold** and `code`\n```rust\nfn main() {}\n```",
        40,
        &palette,
    );
    assert!(lines.len() >= 4);
}

#[test]
fn input_buffer_and_keybinding_scoping_work() {
    let mut buf = InputBuffer::default();
    buf.insert_str("hello world");
    buf.delete_word_back();
    assert_eq!(buf.text(), "hello ");
    buf.insert_char('\n');
    buf.insert_str("next");
    assert_eq!(buf.cursor_line_col(), (1, 4));
    assert_eq!(buf.masked_text().chars().count(), buf.text().chars().count());

    let bindings = vec![
        UiKeybinding {
            id: "next".to_owned(),
            plugin_id: "p".to_owned(),
            chord: "j".to_owned(),
            scope: KeybindingScope::OutsideInputs,
            service: "svc".to_owned(),
            action_id: "next".to_owned(),
            payload: json!({}),
            priority: 10,
        },
        UiKeybinding {
            id: "palette".to_owned(),
            plugin_id: "p".to_owned(),
            chord: "cmd+k".to_owned(),
            scope: KeybindingScope::Global,
            service: "svc".to_owned(),
            action_id: "palette".to_owned(),
            payload: json!({}),
            priority: 20,
        },
    ];
    assert!(match_keybinding(&bindings, press(KeyCode::Char('j'), KeyModifiers::NONE), false).is_some());
    assert!(match_keybinding(&bindings, press(KeyCode::Char('j'), KeyModifiers::NONE), true).is_none());
    assert!(match_keybinding(&bindings, press(KeyCode::Char('k'), KeyModifiers::CONTROL), true).is_some());
}

#[test]
fn composer_typing_and_enter_dispatches_fields_and_clears() {
    let snapshot = UiSnapshot {
        root: Some(UiNode::Composer {
            field_id: "prompt".to_owned(),
            placeholder: "Type here".to_owned(),
            service: "svc.chat".to_owned(),
            plugin_id: "demo.chat".to_owned(),
            action_id: "send_prompt".to_owned(),
            supports_attachments: false,
            attachment_scope: None,
            attachment_hint: None,
            bottom_left: Vec::new(),
            bottom_right: vec![UiNode::ActionButton {
                id: "send-btn".to_owned(),
                label: Some("Send".to_owned()),
                icon: Some("arrow-up".to_owned()),
                tooltip: None,
                variant: ButtonVariant::CircleSend,
                service: "svc.chat".to_owned(),
                plugin_id: "demo.chat".to_owned(),
                action_id: "send_prompt".to_owned(),
                payload: json!({}),
                field_ids: vec!["prompt".to_owned()],
                disabled: false,
            }],
            suggest: Vec::new(),
        }),
        ..UiSnapshot::default()
    };
    let mut state = TuiState::default();
    let screen = render_to_string(&snapshot, &mut state, 60, 8);
    assert!(screen.contains("Type here"));
    assert!(state.is_input_focused());

    for ch in "hello".chars() {
        let out = handle_key(press(KeyCode::Char(ch), KeyModifiers::NONE), &snapshot, &mut state);
        assert!(matches!(out, EventOutcome::Redraw));
    }
    let submitted = handle_key(press(KeyCode::Enter, KeyModifiers::NONE), &snapshot, &mut state);
    match submitted {
        EventOutcome::Dispatch(req) => {
            assert_eq!(req.service, "svc.chat");
            assert_eq!(req.action_id, "send_prompt");
            assert_eq!(req.payload["fields"]["prompt"], "hello");
        }
        other => panic!("expected dispatch, got {other:?}"),
    }
    assert!(state.input_text("prompt").is_empty());
}

fn sample_dropdown_snapshot() -> UiSnapshot {
    UiSnapshot {
        root: Some(UiNode::Dropdown {
            id: "model-dd".to_owned(),
            label: "Model".to_owned(),
            subtitle: None,
            icon: Some("sparkles".to_owned()),
            avatar: None,
            status_tone: None,
            variant: ButtonVariant::Secondary,
            trigger_style: Default::default(),
            placement: MenuPlacement::Bottom,
            menu_animation: None,
            search: Default::default(),
            custom_action: None,
            items: vec![DropdownItem {
                id: "m1".to_owned(),
                label: "Model A".to_owned(),
                value: None,
                subtitle: None,
                icon: None,
                badge: None,
                group: Some("Providers".to_owned()),
                group_icon: None,
                divider: MenuDivider::None,
                active: true,
                disabled: false,
                tone: UiTone::Default,
                service: "svc.m".to_owned(),
                plugin_id: "p.m".to_owned(),
                action_id: "set_model".to_owned(),
                payload: json!({ "model": "a" }),
                pin: None,
            }],
            side_panel: Some(DropdownSidePanel {
                title: "Reasoning".to_owned(),
                subtitle: None,
                items: vec![DropdownItem {
                    id: "r-high".to_owned(),
                    label: "High".to_owned(),
                    value: None,
                    subtitle: None,
                    icon: None,
                    badge: None,
                    group: None,
                    group_icon: None,
                    divider: MenuDivider::None,
                    active: false,
                    disabled: false,
                    tone: UiTone::Default,
                    service: "svc.m".to_owned(),
                    plugin_id: "p.m".to_owned(),
                    action_id: "set_reasoning".to_owned(),
                    payload: json!({ "level": "high" }),
                    pin: None,
                }],
            }),
        }),
        ..UiSnapshot::default()
    }
}

#[test]
fn dropdown_opens_navigates_side_panel_and_dispatches() {
    let snapshot = sample_dropdown_snapshot();
    let mut state = TuiState::default();
    let _ = render_to_string(&snapshot, &mut state, 80, 20);
    let open = handle_mouse(click(2, 0), &mut state);
    assert!(matches!(open, EventOutcome::Redraw));
    let popup_screen = render_to_string(&snapshot, &mut state, 80, 20);
    assert!(popup_screen.contains("Model A"));
    assert!(popup_screen.contains("Reasoning"));

    let _ = handle_key(press(KeyCode::Right, KeyModifiers::NONE), &snapshot, &mut state);
    let selected = handle_key(press(KeyCode::Enter, KeyModifiers::NONE), &snapshot, &mut state);
    match selected {
        EventOutcome::Dispatch(req) => {
            assert_eq!(req.action_id, "set_reasoning");
            assert_eq!(req.payload["level"], "high");
        }
        other => panic!("expected dispatch, got {other:?}"),
    }
    assert!(state.open_dropdown.is_none());
}

#[test]
fn virtualized_scroll_pins_tail_scrolls_and_translates_hits() {
    let children: Vec<UiNode> = (0..30)
        .map(|idx| UiNode::ActionButton {
            id: format!("row-{idx}"),
            label: Some(format!("Row {idx}")),
            icon: None,
            tooltip: None,
            variant: ButtonVariant::Ghost,
            service: "svc.list".to_owned(),
            plugin_id: "p.list".to_owned(),
            action_id: format!("pick_{idx}"),
            payload: json!({ "idx": idx }),
            field_ids: Vec::new(),
            disabled: false,
        })
        .collect();
    let snapshot = UiSnapshot {
        root: Some(UiNode::Scroll {
            id: "feed".to_owned(),
            style: NodeStyle {
                axis: Axis::Vertical,
                flex_grow: Some(1),
                ..NodeStyle::default()
            },
            mode: ScrollMode::VirtualizedTail,
            on_near_start: None,
            on_near_end: None,
            children,
        }),
        ..UiSnapshot::default()
    };
    let mut state = TuiState::default();
    let bottom_view = render_to_string(&snapshot, &mut state, 40, 6);
    assert!(bottom_view.contains("Row 29"));
    assert!(!bottom_view.contains("Row 0"));

    let clicked = handle_mouse(click(2, 5), &mut state);
    match clicked {
        EventOutcome::Dispatch(req) => assert_eq!(req.action_id, "pick_29"),
        other => panic!("expected pick_29, got {other:?}"),
    }

    let scrolled = handle_mouse(wheel(5, 2, true), &mut state);
    assert!(matches!(scrolled, EventOutcome::Redraw));
    let moved_view = render_to_string(&snapshot, &mut state, 40, 6);
    assert!(moved_view.contains("Row 26"));
}

#[test]
fn overlay_dismisses_on_escape() {
    let snapshot = UiSnapshot {
        root: Some(UiNode::Box {
            style: NodeStyle::default(),
            children: vec![
                UiNode::Text {
                    value: "Behind".to_owned(),
                    tone: UiTone::Default,
                    bold: false,
                },
                UiNode::Overlay {
                    id: "modal".to_owned(),
                    dim_backdrop: true,
                    dismiss: Some(UiActionTarget {
                        service: "svc.modal".to_owned(),
                        plugin_id: "p.modal".to_owned(),
                        action_id: "close".to_owned(),
                        payload: json!({}),
                    }),
                    children: vec![UiNode::Text {
                        value: "Modal Body".to_owned(),
                        tone: UiTone::Accent,
                        bold: true,
                    }],
                },
            ],
        }),
        ..UiSnapshot::default()
    };
    let mut state = TuiState::default();
    let screen = render_to_string(&snapshot, &mut state, 60, 16);
    assert!(screen.contains("Modal Body"));
    assert!(state.has_overlay);
    let out = handle_key(press(KeyCode::Esc, KeyModifiers::NONE), &snapshot, &mut state);
    match out {
        EventOutcome::Dispatch(req) => assert_eq!(req.action_id, "close"),
        other => panic!("expected close dispatch, got {other:?}"),
    }
}

#[tokio::test]
async fn renders_live_in_process_kernel_snapshot_at_desktop_and_tiny_sizes() {
    let (tx, _rx) = mpsc::unbounded_channel();
    let transport = boot_in_process(None, false, tx).await.expect("boot");
    let snapshot = transport.get_ui_snapshot().await.expect("snapshot");
    assert!(snapshot.root.is_some());

    let mut state = TuiState::default();
    let full = render_to_string(&snapshot, &mut state, 140, 40);
    assert!(full.contains("What should we build"));
    assert!(full.contains("Ask anything"));
    assert!(state.is_input_focused());

    let tiny = render_to_string(&snapshot, &mut state, 24, 8);
    assert!(!tiny.is_empty());
}

#[tokio::test]
async fn navigates_live_views_and_renders_chat_settings_and_plugins() {
    let (tx, _rx) = mpsc::unbounded_channel();
    let transport = boot_in_process(None, false, tx).await.expect("boot");
    let mut state = TuiState::default();

    let hero = transport.get_ui_snapshot().await.expect("hero");
    let hero_frame = render_to_string(&hero, &mut state, 120, 30);
    assert!(hero_frame.contains("What should we build"));

    let to_settings = nacho_contracts::ui::UiActionReq {
        surface_id: "test".to_owned(),
        plugin_id: "nacho.ui.shell".to_owned(),
        service: "service.ui.shell".to_owned(),
        action_id: "set_view".to_owned(),
        payload: json!({ "view": "settings" }),
    };
    let _ = transport.dispatch_ui_action(&to_settings).await.expect("settings");
    let settings = transport.get_ui_snapshot().await.expect("settings snap");
    let settings_frame = render_to_string(&settings, &mut state, 120, 30);
    assert!(settings_frame.contains("Models"));

    let to_plugins = nacho_contracts::ui::UiActionReq {
        surface_id: "test".to_owned(),
        plugin_id: "nacho.ui.shell".to_owned(),
        service: "service.ui.shell".to_owned(),
        action_id: "set_view".to_owned(),
        payload: json!({ "view": "plugins" }),
    };
    let _ = transport.dispatch_ui_action(&to_plugins).await.expect("plugins");
    let plugins = transport.get_ui_snapshot().await.expect("plugins snap");
    let plugins_frame = render_to_string(&plugins, &mut state, 120, 30);
    assert!(plugins_frame.contains("Plugins"));
    if std::env::var_os("NACHO_TUI_DUMP").is_some() {
        eprintln!("=== HERO ===\n{hero_frame}\n=== SETTINGS ===\n{settings_frame}\n=== PLUGINS ===\n{plugins_frame}");
    }
}

#[tokio::test]
async fn default_wss_tls_connector_does_not_panic_under_unified_workspace_graph() {
    let (client_io, server_io) = tokio::io::duplex(64);
    drop(server_io);
    let res = tokio_tungstenite::client_async_tls("wss://localhost/ws", client_io).await;
    assert!(res.is_err());
}
