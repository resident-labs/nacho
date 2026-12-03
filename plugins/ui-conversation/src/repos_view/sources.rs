use nacho_contracts::ui::{
    Align, Axis, BorderSide, ButtonVariant, Justify, NodeStyle, SurfaceBg, TextSize, UiNode, UiTone,
};
use serde_json::json;

use crate::manifest::{ID, SERVICE};
use crate::nodes::{self, Action};

use super::{
    RepoAuthStateView, RepoAuthView, RepoSourceView, ReposState, color_pill, colored_icon_tile,
    empty_box, group_style, row_style,
};

pub(super) fn auto_update_card(repos: &ReposState) -> UiNode {
    let copy = nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(2),
            flex_grow: Some(1),
            ..NodeStyle::default()
        },
        vec![
            nodes::bold("Auto-update plugins on sync", TextSize::Sm, UiTone::Default),
            nodes::text(
                "Verify Ed25519 signatures and SHA-256 hashes, then hot-swap compatible updates without restarting.",
                TextSize::Xs,
                UiTone::Muted,
            ),
        ],
    );
    let toggle = UiNode::ToggleSwitch {
        id: "repos-auto-update-toggle".to_owned(),
        label: None,
        checked: repos.auto_update,
        service: SERVICE.to_owned(),
        plugin_id: ID.to_owned(),
        action_id: "set_plugin_auto_update".to_owned(),
        payload: json!({}),
    };
    nodes::boxed(
        group_style(),
        vec![nodes::boxed(
            NodeStyle {
                axis: Axis::Horizontal,
                align: Some(Align::Center),
                justify: Some(Justify::Between),
                padding_x: Some(16),
                padding_y: Some(14),
                gap: Some(12),
                ..NodeStyle::default()
            },
            vec![copy, toggle],
        )],
    )
}

fn repo_input(field_id: &str, placeholder: &str, icon: &str, submit: Option<&str>) -> UiNode {
    nodes::boxed(
        NodeStyle {
            flex_grow: Some(1),
            ..NodeStyle::default()
        },
        vec![UiNode::TextInput {
            field_id: field_id.to_owned(),
            placeholder: placeholder.to_owned(),
            value: String::new(),
            icon: Some(icon.to_owned()),
            shortcut_hint: None,
            masked: false,
            service: SERVICE.to_owned(),
            plugin_id: ID.to_owned(),
            submit_action: submit.map(str::to_owned),
        }],
    )
}

pub(super) fn add_repo_card() -> UiNode {
    let url_input = repo_input(
        "repo_add_url",
        "https://plugins.example.com",
        "globe",
        Some("add_plugin_repo"),
    );
    let fp_input = repo_input(
        "repo_add_fingerprint",
        "Optional Ed25519 fingerprint (TOFU if blank)",
        "shield-check",
        None,
    );
    let add = Action::new("repo-add-submit", SERVICE, "add_plugin_repo")
        .icon("plus")
        .label("Add repository")
        .variant(ButtonVariant::Primary)
        .fields(&["repo_add_url", "repo_add_fingerprint"])
        .build();
    nodes::boxed(
        group_style(),
        vec![nodes::boxed(
            NodeStyle {
                axis: Axis::Vertical,
                gap: Some(10),
                padding_x: Some(16),
                padding_y: Some(14),
                ..NodeStyle::default()
            },
            vec![
                nodes::bold("Add repository source", TextSize::Sm, UiTone::Default),
                nodes::text(
                    "Add any F-Droid-style Nacho repository URL. Indexes are verified with Ed25519, binaries download directly from release URLs, and private repos advertise browser or account sign-in automatically.",
                    TextSize::Xs,
                    UiTone::Muted,
                ),
                nodes::row(8, vec![url_input, add]),
                fp_input,
            ],
        )],
    )
}

pub(super) fn sources_card(sources: &[RepoSourceView]) -> UiNode {
    if sources.is_empty() {
        return empty_box("No repository sources configured.");
    }
    let mut rows = Vec::new();
    for (idx, src) in sources.iter().enumerate() {
        if idx > 0 {
            rows.push(UiNode::Divider);
        }
        rows.push(source_row(src));
    }
    nodes::boxed(group_style(), rows)
}

fn source_controls(src: &RepoSourceView) -> UiNode {
    nodes::row(
        8,
        vec![
            Action::new(&format!("repo-sync-{}", src.id), SERVICE, "refresh_plugin_repos")
                .icon("refresh-cw")
                .tooltip("Sync this repository")
                .variant(ButtonVariant::Icon)
                .payload(json!({ "repo_id": &src.id }))
                .build(),
            UiNode::ToggleSwitch {
                id: format!("repo-toggle-{}", src.id),
                label: None,
                checked: src.enabled,
                service: SERVICE.to_owned(),
                plugin_id: ID.to_owned(),
                action_id: "toggle_plugin_repo".to_owned(),
                payload: json!({ "repo_id": &src.id }),
            },
            Action::new(&format!("repo-remove-{}", src.id), SERVICE, "remove_plugin_repo")
                .icon("trash")
                .tooltip("Remove repository")
                .variant(ButtonVariant::Icon)
                .payload(json!({ "repo_id": &src.id }))
                .build(),
        ],
    )
}

fn source_auth_badge(src: &RepoSourceView) -> Option<UiNode> {
    match &src.auth_state {
        RepoAuthStateView::SignedIn { identity, .. } => {
            let label = match identity.as_deref().filter(|s| !s.is_empty()) {
                Some(id) => format!("Signed in · {id}"),
                None => "Signed in".to_owned(),
            };
            Some(nodes::badge(label, UiTone::Success))
        }
        RepoAuthStateView::PendingDevice { .. } => {
            Some(nodes::badge("Waiting for approval", UiTone::Warning))
        }
        RepoAuthStateView::SignedOut
            if src.auth.as_ref().is_some_and(|a| !a.methods.is_empty()) =>
        {
            Some(nodes::badge("Sign in required", UiTone::Accent))
        }
        _ => None,
    }
}

fn source_auth_section(src: &RepoSourceView) -> Option<UiNode> {
    match &src.auth_state {
        RepoAuthStateView::SignedIn { method_label, .. } => {
            let detail = if method_label.is_empty() {
                "Authenticated session active".to_owned()
            } else {
                format!("Authenticated via {method_label}")
            };
            Some(nodes::row(
                8,
                vec![
                    nodes::text(detail, TextSize::Xs, UiTone::Muted),
                    Action::new(
                        &format!("repo-sign-out-{}", src.id),
                        SERVICE,
                        "sign_out_plugin_repo",
                    )
                    .icon("log-out")
                    .label("Sign out")
                    .variant(ButtonVariant::Ghost)
                    .payload(json!({ "repo_id": &src.id }))
                    .build(),
                ],
            ))
        }
        RepoAuthStateView::PendingDevice {
            user_code,
            verification_uri,
            verification_uri_complete,
        } => Some(pending_device_box(
            &src.id,
            user_code,
            verification_uri_complete.as_deref().unwrap_or(verification_uri),
        )),
        RepoAuthStateView::SignedOut => src.auth.as_ref().and_then(|cfg| sign_in_methods_box(&src.id, cfg)),
        RepoAuthStateView::None => None,
    }
}

fn pending_device_box(repo_id: &str, user_code: &str, open_url: &str) -> UiNode {
    let actions = nodes::row(
        8,
        vec![
            Action::new(&format!("repo-poll-auth-{repo_id}"), SERVICE, "poll_plugin_repo_auth")
                .icon("check")
                .label("Complete sign-in")
                .variant(ButtonVariant::Primary)
                .payload(json!({ "repo_id": repo_id }))
                .build(),
            Action::new(&format!("repo-open-auth-{repo_id}"), SERVICE, "open_repo_auth_url")
                .icon("external-link")
                .label("Open browser")
                .variant(ButtonVariant::Secondary)
                .payload(json!({ "url": open_url }))
                .build(),
            Action::new(&format!("repo-cancel-auth-{repo_id}"), SERVICE, "cancel_plugin_repo_auth")
                .label("Cancel")
                .variant(ButtonVariant::Ghost)
                .payload(json!({ "repo_id": repo_id }))
                .build(),
        ],
    );
    nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(8),
            padding_x: Some(12),
            padding_y: Some(10),
            radius: Some(8),
            bg: Some(SurfaceBg::Hover),
            border: Some(BorderSide::All),
            ..NodeStyle::default()
        },
        vec![
            nodes::text(
                "Enter this verification code in your browser, then click Complete sign-in:",
                TextSize::Xs,
                UiTone::Muted,
            ),
            UiNode::RichText {
                value: user_code.to_owned(),
                size: TextSize::Lg,
                tone: UiTone::Default,
                bold: true,
                mono: true,
                color: None,
                size_px: None,
                weight: None,
            },
            actions,
        ],
    )
}

fn sign_in_methods_box(repo_id: &str, cfg: &RepoAuthView) -> Option<UiNode> {
    if cfg.methods.is_empty() {
        return None;
    }
    let buttons: Vec<UiNode> = cfg
        .methods
        .iter()
        .enumerate()
        .map(|(idx, method)| {
            let variant = if idx == 0 {
                ButtonVariant::Primary
            } else {
                ButtonVariant::Secondary
            };
            Action::new(
                &format!("repo-auth-{repo_id}-{idx}"),
                SERVICE,
                "start_plugin_repo_auth",
            )
            .icon(method.icon.as_deref().unwrap_or("log-in"))
            .label(&method.label)
            .variant(variant)
            .payload(json!({ "repo_id": repo_id, "method_index": idx }))
            .build()
        })
        .collect();
    let mut children = vec![nodes::row(8, buttons)];
    if let Some(consent) = auth_consent_summary(cfg) {
        children.push(nodes::text(consent, TextSize::Xs, UiTone::Muted));
    }
    Some(nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(6),
            ..NodeStyle::default()
        },
        children,
    ))
}

fn auth_consent_summary(cfg: &RepoAuthView) -> Option<String> {
    let mut parts = Vec::new();
    if !cfg.allowed_hosts.is_empty() {
        parts.push(format!("Hosts: {}", cfg.allowed_hosts.join(", ")));
    }
    let scopes: Vec<&str> = cfg
        .methods
        .iter()
        .flat_map(|m| m.scopes.iter().map(String::as_str))
        .collect();
    if !scopes.is_empty() {
        parts.push(format!("Scopes: {}", scopes.join(", ")));
    }
    (!parts.is_empty()).then(|| parts.join(" · "))
}

fn source_row_title(src: &RepoSourceView) -> UiNode {
    let dot_tone = if src.last_error.is_some() {
        UiTone::Danger
    } else if src.enabled {
        UiTone::Success
    } else {
        UiTone::Muted
    };
    let mut items = vec![
        UiNode::StatusDot {
            tone: dot_tone,
            size: Some(6),
        },
        nodes::bold(&src.name, TextSize::Sm, UiTone::Default),
    ];
    if !src.owner.trim().is_empty() {
        items.push(color_pill(
            &format!("by {}", src.owner.trim()),
            "#8b5cf624",
            "#a78bfa55",
            "#c4b5fd",
        ));
    }
    let count_label = if src.bundle_count > 0 {
        format!("{} plugins · {} bundles", src.plugin_count, src.bundle_count)
    } else {
        format!("{} plugins", src.plugin_count)
    };
    items.push(nodes::badge(count_label, UiTone::Muted));
    if let Some(badge) = source_auth_badge(src) {
        items.push(badge);
    }
    nodes::row(6, items)
}

fn source_row(src: &RepoSourceView) -> UiNode {
    let mut lines = vec![
        source_row_title(src),
        nodes::text(&src.url, TextSize::Xs, UiTone::Muted),
    ];
    if !src.fingerprint.is_empty() {
        lines.push(UiNode::RichText {
            value: format!("Ed25519 · {}", src.fingerprint),
            size: TextSize::Xs,
            tone: UiTone::Muted,
            bold: false,
            mono: true,
            color: None,
            size_px: None,
            weight: None,
        });
    }
    if let Some(err) = src.last_error.as_deref() {
        lines.push(nodes::text(format!("Sync error: {err}"), TextSize::Xs, UiTone::Danger));
    }
    if let Some(auth_ui) = source_auth_section(src) {
        lines.push(auth_ui);
    }
    let info = nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(5),
            flex_grow: Some(1),
            ..NodeStyle::default()
        },
        lines,
    );
    nodes::boxed(
        row_style(16, 13),
        vec![
            colored_icon_tile("globe", "#06b6d424", "#22d3ee55", "#67e8f9", 36),
            info,
            source_controls(src),
        ],
    )
}

