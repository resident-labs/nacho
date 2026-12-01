use std::collections::{BTreeMap, BTreeSet};

use nacho_contracts::accounts::{AccountProvider, AccountStatus, ListAccountsRes};
use nacho_contracts::providers::ProviderStateRes;
use nacho_contracts::services;
use nacho_contracts::session::{ListSessionsRes, SessionMeta};
use nacho_contracts::storage::{KvListReq, KvListRes};
use nacho_contracts::ui::{
    Align, AnimationEasing, AnimationKind, AnimationSpec, Axis, BorderSide, ButtonVariant,
    DropdownItem, DropdownSearch, DropdownTriggerStyle, Justify, MenuDivider, MenuPlacement,
    NodeStyle, SurfaceBg, TextSize, UiNode, UiSurface, UiTone, WindowRegion,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::api::PRIORITY;
use crate::host::{Host, HostError, call_json, encode, join2};
use crate::manifest::{ID, SERVICE};
use crate::nodes::{self, Action};
use crate::projects::{self, ProjectView};
use crate::runtime::{self, RuntimeView};
use crate::state::{self, StudioState};

pub(crate) const SURFACE_ID: &str = "nacho.ui.sidebar.left-rail";

struct ThreadMeta<'a> {
    studio: &'a StudioState,
    runtimes: &'a RuntimeView,
    project_name: &'a str,
    provider_icon: Option<&'a str>,
    child_counts: &'a BTreeMap<String, usize>,
    running_ids: &'a BTreeSet<String>,
    active_root_id: Option<&'a str>,
}

struct ThreadListInput<'a> {
    studio: &'a StudioState,
    sessions: &'a [SessionMeta],
    runtimes: &'a RuntimeView,
    projects: &'a ProjectView,
    provider_icon: Option<&'a str>,
    running_ids: &'a BTreeSet<String>,
}

pub(crate) async fn render<H: Host>(host: &H) -> Result<Value, HostError> {
    encode(&surface(host).await?)
}

#[derive(Debug, Clone, Default, Deserialize)]
struct ShellViewExt {
    id: String,
    title: String,
    #[serde(default)]
    subtitle: Option<String>,
    icon: String,
}

#[derive(Debug, Default, Deserialize)]
struct ShellExtRes {
    #[serde(default)]
    views: Vec<ShellViewExt>,
}

#[derive(Debug, Default, Deserialize)]
struct RenderSlotRes {
    #[serde(default)]
    nodes: Vec<UiNode>,
}

pub(crate) async fn surface<H: Host>(host: &H) -> Result<UiSurface, HostError> {
    let (studio, (runtimes, accounts)) =
        join2(state::load(host), join2(runtime::load(host), load_accounts(host))).await;
    let studio = studio?;
    let views = load_shell_views(host).await;
    let root = if studio.sidebar_open {
        let ((sessions, projects), provider_icon) = join2(
            join2(load_sessions(host), projects::load(host)),
            load_provider_icon(host),
        )
        .await;
        let running_ids = load_running_sessions(host, &sessions).await;
        let list_input = ThreadListInput {
            studio: &studio,
            sessions: &sessions,
            runtimes: &runtimes,
            projects: &projects,
            provider_icon: provider_icon.as_deref(),
            running_ids: &running_ids,
        };
        let (top_ext, footer_ext) = join2(
            load_shell_slot(host, "sidebar_top"),
            load_shell_slot(host, "sidebar_footer"),
        )
        .await;
        let mut children = vec![top_bar()];
        children.extend(top_ext);
        children.push(search(&studio));
        children.push(project_shelf(&projects));
        children.push(threads(&list_input));
        children.extend(footer_ext);
        children.push(profile_dock(&studio, &runtimes, &accounts, &views));
        nodes::panel(children)
    } else {
        compact_rail(&studio, &runtimes, &accounts, &views)
    };
    Ok(UiSurface {
        id: SURFACE_ID.to_owned(),
        plugin_id: ID.to_owned(),
        service: SERVICE.to_owned(),
        priority: PRIORITY,
        root,
    })
}

async fn load_shell_slot<H: Host>(host: &H, slot: &str) -> Vec<UiNode> {
    call_json::<_, _, RenderSlotRes>(host, "service.ui.shell", "render_slot", &json!({ "slot": slot }))
        .await
        .map_or_else(|_| Vec::new(), |res| res.nodes)
}

async fn load_shell_views<H: Host>(host: &H) -> Vec<ShellViewExt> {
    call_json::<_, _, ShellExtRes>(host, "service.ui.shell", "list_extensions", &Value::Null)
        .await
        .map_or_else(|_| Vec::new(), |res| res.views)
}

async fn load_accounts<H: Host>(host: &H) -> ListAccountsRes {
    call_json::<_, _, ListAccountsRes>(host, services::ACCOUNTS, "list", &Value::Null)
        .await
        .unwrap_or_default()
}

fn compact_rail(
    studio: &StudioState,
    runtimes: &RuntimeView,
    accounts: &ListAccountsRes,
    views: &[ShellViewExt],
) -> UiNode {
    let expand_bar = nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            height: Some(46),
            align: Some(Align::Center),
            justify: Some(Justify::Center),
            border: Some(BorderSide::Bottom),
            window_region: WindowRegion::Drag,
            ..NodeStyle::default()
        },
        vec![
            Action::new("rail-toggle", "service.ui.shell", "toggle_sidebar")
                .icon("panel-left")
                .tooltip("Expand sidebar")
                .variant(ButtonVariant::Icon)
                .build(),
        ],
    );
    let top_actions = nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            padding_y: Some(10),
            gap: Some(6),
            align: Some(Align::Center),
            ..NodeStyle::default()
        },
        vec![
            Action::new("rail-new-thread", SERVICE, "new_thread")
                .icon("square-pen")
                .tooltip("New thread")
                .variant(ButtonVariant::Icon)
                .build(),
        ],
    );
    let bottom = nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            padding_y: Some(8),
            align: Some(Align::Center),
            border: Some(BorderSide::Top),
            ..NodeStyle::default()
        },
        vec![profile_menu(studio, runtimes, accounts, views, true)],
    );
    nodes::compact_panel(vec![expand_bar, top_actions, UiNode::Spacer, bottom])
}

async fn load_sessions<H: Host>(host: &H) -> Vec<SessionMeta> {
    call_json::<_, _, ListSessionsRes>(host, services::SESSION, "list_sessions", &Value::Null)
        .await
        .map_or_else(|_| Vec::new(), |response| response.sessions)
}

async fn load_provider_icon<H: Host>(host: &H) -> Option<String> {
    let state: ProviderStateRes =
        call_json(host, services::PROVIDERS, "get_state", &Value::Null)
            .await
            .ok()?;
    state
        .providers
        .iter()
        .find(|preset| preset.id == state.active_provider_id)
        .and_then(|preset| preset.icon.clone())
}

async fn load_running_sessions<H: Host>(host: &H, sessions: &[SessionMeta]) -> BTreeSet<String> {
    let list_req = KvListReq {
        namespace: "loop_status".to_owned(),
        prefix: String::new(),
    };
    if let Ok(res) = call_json::<_, _, KvListRes>(host, services::STORAGE, "kv_list", &list_req).await {
        return res
            .entries
            .into_iter()
            .filter(|entry| entry.value.get("running").and_then(Value::as_bool) == Some(true))
            .map(|entry| entry.key)
            .collect();
    }
    let mut running = BTreeSet::new();
    for session in sessions.iter().take(64) {
        if runtime::turn_running(host, &session.id).await {
            running.insert(session.id.clone());
        }
    }
    running
}

fn top_bar() -> UiNode {
    let brand = nodes::row(
        8,
        vec![
            UiNode::WindowControls,
            UiNode::Avatar {
                asset: "nacho-logo".to_owned(),
                size: Some(18),
                rounded: Some(5),
            },
            nodes::label("Nacho", TextSize::Sm, UiTone::Default, true),
        ],
    );
    let new_btn = Action::new("rail-new-thread", SERVICE, "new_thread")
        .icon("square-pen")
        .tooltip("New thread")
        .variant(ButtonVariant::Icon)
        .build();
    let toggle = Action::new("rail-toggle", "service.ui.shell", "toggle_sidebar")
        .icon("panel-left")
        .tooltip("Collapse sidebar")
        .variant(ButtonVariant::Icon)
        .build();
    let mut style = nodes::bar_style(46);
    style.padding_x = Some(12);
    style.border = Some(BorderSide::Bottom);
    style.window_region = WindowRegion::Drag;
    nodes::boxed(style, vec![brand, nodes::row(2, vec![new_btn, toggle])])
}

fn search(studio: &StudioState) -> UiNode {
    let input = UiNode::TextInput {
        field_id: "sidebar_search".to_owned(),
        placeholder: "Search threads".to_owned(),
        value: studio.search_query.clone(),
        icon: Some("search".to_owned()),
        shortcut_hint: Some("Ctrl+K".to_owned()),
        masked: false,
        service: SERVICE.to_owned(),
        plugin_id: ID.to_owned(),
        submit_action: Some("set_search".to_owned()),
    };
    nodes::boxed(
        NodeStyle {
            padding_x: Some(10),
            padding_y: Some(8),
            ..NodeStyle::default()
        },
        vec![input],
    )
}

fn project_shelf(projects: &ProjectView) -> UiNode {
    let Some(project) = &projects.active else {
        return nodes::boxed(
            NodeStyle {
                padding_x: Some(12),
                padding_y: Some(6),
                ..NodeStyle::default()
            },
            vec![nodes::label(
                "No workspace yet",
                TextSize::Xs,
                UiTone::Muted,
                false,
            )],
        );
    };
    let items = vec![
        nodes::icon("folder", 13, UiTone::Muted),
        nodes::label(project.name.as_str(), TextSize::Sm, UiTone::Default, true),
    ];
    let right = match &project.git_branch {
        Some(branch) => vec![UiNode::Badge {
            label: branch.clone(),
            tone: UiTone::Muted,
        }],
        None => Vec::new(),
    };
    let row = UiNode::Clickable {
        id: "rail-project-switch".to_owned(),
        style: NodeStyle {
            axis: Axis::Horizontal,
            padding_x: Some(8),
            padding_y: Some(5),
            radius: Some(7),
            align: Some(Align::Center),
            justify: Some(Justify::Between),
            gap: Some(6),
            ..NodeStyle::default()
        },
        active: false,
        service: "service.ui.conversation".to_owned(),
        plugin_id: ID.to_owned(),
        action_id: "set_settings_tab".to_owned(),
        payload: json!({ "tab": "workspaces" }),
        children: vec![nodes::row(6, items), nodes::row(4, right)],
        context_menu: Vec::new(),
    };
    nodes::boxed(
        NodeStyle {
            padding_x: Some(8),
            padding_y: Some(2),
            ..NodeStyle::default()
        },
        vec![row],
    )
}

fn root_ancestor<'a>(session_id: &'a str, sessions: &'a [SessionMeta]) -> &'a str {
    let mut current = session_id;
    for _ in 0..8 {
        let Some(meta) = sessions.iter().find(|item| item.id == current) else {
            break;
        };
        if !meta.is_subagent() {
            return &meta.id;
        }
        let Some(parent) = meta.parent_session_id.as_deref() else {
            break;
        };
        current = parent;
    }
    current
}

fn count_running_subagents(
    sessions: &[SessionMeta],
    running_ids: &BTreeSet<String>,
) -> BTreeMap<String, usize> {
    let mut counts = BTreeMap::new();
    for session in sessions {
        if !session.is_subagent() || !running_ids.contains(&session.id) {
            continue;
        }
        let target = root_ancestor(&session.id, sessions);
        if target != session.id {
            *counts.entry(target.to_owned()).or_insert(0) += 1;
        }
    }
    counts
}

fn expand_running_to_roots(
    sessions: &[SessionMeta],
    running_ids: &BTreeSet<String>,
) -> BTreeSet<String> {
    let mut active = running_ids.clone();
    for id in running_ids {
        let root = root_ancestor(id, sessions);
        active.insert(root.to_owned());
    }
    active
}

fn threads(input: &ThreadListInput<'_>) -> UiNode {
    let query = input.studio.search_query.to_lowercase();
    let matched: Vec<&SessionMeta> = input
        .sessions
        .iter()
        .filter(|session| !session.is_subagent() && matches(session, &query))
        .collect();
    let child_counts = count_running_subagents(input.sessions, input.running_ids);
    let effective_running = expand_running_to_roots(input.sessions, input.running_ids);
    let active_root = input
        .studio
        .selected_session_id
        .as_deref()
        .map(|id| root_ancestor(id, input.sessions));
    let project_name = input
        .projects
        .active
        .as_ref()
        .map_or("No project", |project| project.name.as_str());
    let meta = ThreadMeta {
        studio: input.studio,
        runtimes: input.runtimes,
        project_name,
        provider_icon: input.provider_icon,
        child_counts: &child_counts,
        running_ids: &effective_running,
        active_root_id: active_root,
    };
    let children = if matched.is_empty() {
        empty_threads(&query)
    } else {
        matched
            .into_iter()
            .map(|session| thread_card(&meta, session))
            .collect()
    };
    UiNode::Scroll {
        id: "sidebar-threads".to_owned(),
        style: NodeStyle {
            axis: Axis::Vertical,
            flex_grow: Some(1),
            padding_x: Some(8),
            padding_y: Some(6),
            gap: Some(6),
            ..NodeStyle::default()
        },
        mode: nacho_contracts::ui::ScrollMode::Standard,
        on_near_start: None,
        on_near_end: None,
        children,
    }
}

fn empty_threads(query: &str) -> Vec<UiNode> {
    let copy = if query.is_empty() {
        "No threads yet"
    } else {
        "No matching threads"
    };
    vec![nodes::boxed(
        NodeStyle {
            padding_x: Some(10),
            padding_y: Some(8),
            ..NodeStyle::default()
        },
        vec![nodes::label(copy, TextSize::Xs, UiTone::Muted, false)],
    )]
}

fn matches(session: &SessionMeta, query: &str) -> bool {
    query.is_empty()
        || session.title.to_lowercase().contains(query)
        || session.id.to_lowercase().contains(query)
}

fn project_monogram(name: &str) -> String {
    let words: Vec<&str> = name
        .split(|c: char| !c.is_alphanumeric())
        .filter(|part| !part.is_empty())
        .collect();
    if words.len() >= 2 {
        let a = words[0].chars().next().unwrap_or('N');
        let b = words[1].chars().next().unwrap_or('O');
        return format!("{a}{b}").to_uppercase();
    }
    let chars: Vec<char> = words
        .first()
        .copied()
        .unwrap_or("NO")
        .chars()
        .collect();
    match chars.as_slice() {
        [] => "NO".to_owned(),
        [only] => only.to_uppercase().to_string(),
        [first, .., last] => format!("{first}{last}").to_uppercase(),
    }
}

fn project_badge(project_name: &str, highlighted: bool) -> UiNode {
    if project_name == "No project" {
        return nodes::icon("folder", 13, UiTone::Muted);
    }
    let (bg, tone) = if highlighted {
        (SurfaceBg::AccentSoft, UiTone::Accent)
    } else {
        (SurfaceBg::Hover, UiTone::Muted)
    };
    nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            height: Some(18),
            padding_x: Some(4),
            radius: Some(5),
            bg: Some(bg),
            align: Some(Align::Center),
            justify: Some(Justify::Center),
            ..NodeStyle::default()
        },
        vec![nodes::label(
            project_monogram(project_name),
            TextSize::Xs,
            tone,
            true,
        )],
    )
}

fn thread_card(meta: &ThreadMeta<'_>, session: &SessionMeta) -> UiNode {
    let selected = meta.studio.active_view == "chat"
        && (meta.studio.selected_session_id.as_deref() == Some(session.id.as_str())
            || meta.active_root_id == Some(session.id.as_str()));
    let group_id = format!("thread-row-{}", session.id);
    let top_row = thread_card_top(meta, session, &group_id, selected);
    let title = nodes::label(
        truncate_label(&session.title, 32),
        TextSize::Sm,
        UiTone::Default,
        selected,
    );
    let bottom_row = thread_card_bottom(meta, session);
    UiNode::Clickable {
        id: format!("thread-{}", session.id),
        style: NodeStyle {
            axis: Axis::Vertical,
            padding_x: Some(10),
            padding_y: Some(9),
            gap: Some(5),
            radius: Some(9),
            hover_group: Some(group_id),
            ..NodeStyle::default()
        },
        active: selected,
        service: "service.ui.shell".to_owned(),
        plugin_id: ID.to_owned(),
        action_id: "select_session".to_owned(),
        payload: json!({ "session_id": &session.id }),
        children: vec![top_row, title, bottom_row],
        context_menu: thread_context_menu(session),
    }
}

fn thread_context_menu(session: &SessionMeta) -> Vec<DropdownItem> {
    vec![
        DropdownItem {
            id: format!("ctx-copy-id-{}", session.id),
            label: "Copy thread ID".to_owned(),
            value: None,
            subtitle: Some(session.id.clone()),
            icon: Some("copy".to_owned()),
            badge: None,
            group: None,
            group_icon: None,
            divider: MenuDivider::None,
            active: false,
            disabled: false,
            tone: UiTone::Default,
            service: "client.clipboard".to_owned(),
            plugin_id: ID.to_owned(),
            action_id: "copy".to_owned(),
            payload: json!({ "text": &session.id }),
            pin: None,
        },
        DropdownItem {
            id: format!("ctx-del-thread-{}", session.id),
            label: "Delete thread".to_owned(),
            value: None,
            subtitle: None,
            icon: Some("x".to_owned()),
            badge: None,
            group: None,
            group_icon: None,
            divider: MenuDivider::Before,
            active: false,
            disabled: false,
            tone: UiTone::Danger,
            service: SERVICE.to_owned(),
            plugin_id: ID.to_owned(),
            action_id: "delete_session".to_owned(),
            payload: json!({ "session_id": &session.id }),
            pin: None,
        },
    ]
}

fn thread_card_top(
    meta: &ThreadMeta<'_>,
    session: &SessionMeta,
    group_id: &str,
    selected: bool,
) -> UiNode {
    let running = meta.running_ids.contains(&session.id);
    let left = nodes::row(
        6,
        vec![
            project_badge(meta.project_name, selected || running),
            nodes::label(
                truncate_label(meta.project_name, 16),
                TextSize::Xs,
                UiTone::Muted,
                false,
            ),
        ],
    );
    let mut right_items = Vec::new();
    if running {
        right_items.push(UiNode::Spinner {
            label: None,
            size: Some(12),
        });
        right_items.push(nodes::label("Working", TextSize::Xs, UiTone::Accent, true));
    } else if session.parent_session_id.is_some() {
        let (icon_name, kind_label) = child_badge(&session.title);
        right_items.push(nodes::icon(icon_name, 11, UiTone::Muted));
        right_items.push(nodes::label(kind_label, TextSize::Xs, UiTone::Muted, false));
    }
    right_items.push(delete_trigger(session, group_id));
    nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            height: Some(18),
            align: Some(Align::Center),
            justify: Some(Justify::Between),
            gap: Some(6),
            ..NodeStyle::default()
        },
        vec![left, nodes::row(5, right_items)],
    )
}

fn child_badge(title: &str) -> (&'static str, &'static str) {
    if title.starts_with('@') {
        ("users", "Swarm")
    } else if title.starts_with('[') {
        ("bot", "Subagent")
    } else {
        ("git-branch", "Fork")
    }
}

fn delete_trigger(session: &SessionMeta, group_id: &str) -> UiNode {
    let button = Action::new(
        &format!("thread-del-{}", session.id),
        SERVICE,
        "delete_session",
    )
    .icon("x")
    .tooltip("Delete thread")
    .variant(ButtonVariant::CompactIcon)
    .payload(json!({ "session_id": &session.id }))
    .build();
    nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            reveal_on_hover_group: Some(group_id.to_owned()),
            ..NodeStyle::default()
        },
        vec![button],
    )
}

fn thread_card_bottom(meta: &ThreadMeta<'_>, session: &SessionMeta) -> UiNode {
    let target = meta.runtimes.target_for(&session.id);
    let left = nodes::row(
        6,
        vec![
            nodes::icon(runtime::icon(&target), 13, UiTone::Muted),
            nodes::label(
                truncate_label(&target.label, 16),
                TextSize::Xs,
                UiTone::Muted,
                false,
            ),
        ],
    );
    let mut right_items = Vec::new();
    let child_count = meta.child_counts.get(&session.id).copied().unwrap_or(0);
    if child_count > 0 {
        right_items.push(nodes::icon("bot", 12, UiTone::Warning));
        right_items.push(nodes::label(
            format!("+{child_count}"),
            TextSize::Xs,
            UiTone::Warning,
            true,
        ));
    }
    if let Some(icon) = meta.provider_icon {
        right_items.push(nodes::icon(icon, 15, UiTone::Default));
    }
    nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            height: Some(18),
            align: Some(Align::Center),
            justify: Some(Justify::Between),
            gap: Some(6),
            ..NodeStyle::default()
        },
        vec![left, nodes::row(5, right_items)],
    )
}

fn truncate_label(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_owned();
    }
    let prefix: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    format!("{prefix}…")
}

fn profile_dock(
    studio: &StudioState,
    runtimes: &RuntimeView,
    accounts: &ListAccountsRes,
    views: &[ShellViewExt],
) -> UiNode {
    nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            padding_x: Some(8),
            padding_y: Some(8),
            border: Some(BorderSide::Top),
            ..NodeStyle::default()
        },
        vec![profile_menu(studio, runtimes, accounts, views, false)],
    )
}

fn primary_account(accounts: &ListAccountsRes) -> Option<&AccountProvider> {
    accounts
        .primary_id
        .as_deref()
        .and_then(|id| accounts.accounts.iter().find(|acc| acc.id == id))
        .or_else(|| {
            accounts
                .accounts
                .iter()
                .find(|acc| acc.status == AccountStatus::SignedIn)
        })
        .or_else(|| accounts.accounts.first())
}

fn profile_summary(
    runtimes: &RuntimeView,
    accounts: &ListAccountsRes,
) -> (String, String, UiTone) {
    let target = runtimes.default_target();
    let fallback_sub = runtime::footer_label(&target);
    let fallback_tone = runtime::status_tone(&target);
    let Some(account) = primary_account(accounts) else {
        return ("Nacho Studio".to_owned(), fallback_sub, fallback_tone);
    };
    match account.status {
        AccountStatus::SignedIn => {
            let title = account
                .identity
                .clone()
                .filter(|id| !id.trim().is_empty())
                .unwrap_or_else(|| account.label.clone());
            let sub = format!("{} · Signed in", account.label);
            (title, sub, UiTone::Success)
        }
        AccountStatus::SigningIn => (
            account.label.clone(),
            "Signing in...".to_owned(),
            UiTone::Warning,
        ),
        AccountStatus::Error => (
            account.label.clone(),
            account
                .detail
                .clone()
                .unwrap_or_else(|| "Account error".to_owned()),
            UiTone::Danger,
        ),
        AccountStatus::SignedOut => (
            "Local Workspace".to_owned(),
            "Not signed in".to_owned(),
            UiTone::Muted,
        ),
    }
}

fn profile_menu(
    studio: &StudioState,
    runtimes: &RuntimeView,
    accounts: &ListAccountsRes,
    views: &[ShellViewExt],
    compact: bool,
) -> UiNode {
    let target = runtimes.default_target();
    let runtime_label = runtime::footer_label(&target);
    let (title, subtitle, tone) = profile_summary(runtimes, accounts);
    let label = if compact { String::new() } else { title };
    UiNode::Dropdown {
        id: "sidebar-profile-menu".to_owned(),
        label,
        subtitle: (!compact).then_some(subtitle),
        icon: None,
        avatar: Some("nacho-logo".to_owned()),
        status_tone: Some(tone),
        variant: ButtonVariant::Ghost,
        trigger_style: DropdownTriggerStyle::Profile,
        placement: MenuPlacement::Top,
        menu_animation: Some(AnimationSpec {
            kind: AnimationKind::SlideUp,
            duration_ms: 140,
            easing: AnimationEasing::EaseOut,
            repeat: false,
            live: false,
        }),
        search: DropdownSearch::Auto,
        allow_custom: false,
        custom_action: None,
        items: profile_menu_items(
            studio,
            accounts,
            views,
            &runtime_label,
            runtime::icon(&target),
        ),
        side_panel: None,
    }
}

fn profile_menu_items(
    studio: &StudioState,
    accounts: &ListAccountsRes,
    views: &[ShellViewExt],
    runtime_label: &str,
    runtime_icon: &str,
) -> Vec<DropdownItem> {
    let mut items = studio_menu_items(studio, views);
    items.extend(preference_menu_items(studio, runtime_label, runtime_icon));
    items.extend(account_menu_items(accounts));
    items
}

fn account_menu_items(accounts: &ListAccountsRes) -> Vec<DropdownItem> {
    accounts
        .accounts
        .iter()
        .enumerate()
        .filter_map(|(idx, provider)| {
            let divider = if idx == 0 {
                MenuDivider::Before
            } else {
                MenuDivider::None
            };
            account_menu_item(provider, divider)
        })
        .collect()
}

fn account_menu_item(provider: &AccountProvider, divider: MenuDivider) -> Option<DropdownItem> {
    match provider.status {
        AccountStatus::SignedIn => {
            let action = provider.sign_out_action.as_deref()?;
            let sub = provider
                .identity
                .as_deref()
                .unwrap_or("Disconnect account");
            Some(DropdownItem {
                id: format!("account-signout-{}", provider.id),
                label: format!("Sign out of {}", provider.label),
                value: None,
                subtitle: Some(sub.to_owned()),
                icon: Some("log-out".to_owned()),
                badge: None,
                group: Some("Account".to_owned()),
                group_icon: None,
                divider,
                active: false,
                disabled: false,
                tone: UiTone::Danger,
                service: provider.service.clone(),
                plugin_id: provider.plugin_id.clone(),
                action_id: action.to_owned(),
                payload: Value::Null,
                pin: None,
            })
        }
        AccountStatus::SignedOut | AccountStatus::Error | AccountStatus::SigningIn => {
            let action = provider.sign_in_action.as_deref()?;
            Some(DropdownItem {
                id: format!("account-signin-{}", provider.id),
                label: format!("Sign in to {}", provider.label),
                value: None,
                subtitle: provider
                    .detail
                    .clone()
                    .or_else(|| Some("Connect account".to_owned())),
                icon: Some("log-in".to_owned()),
                badge: None,
                group: Some("Account".to_owned()),
                group_icon: None,
                divider,
                active: false,
                disabled: provider.status == AccountStatus::SigningIn,
                tone: UiTone::Accent,
                service: provider.service.clone(),
                plugin_id: provider.plugin_id.clone(),
                action_id: action.to_owned(),
                payload: Value::Null,
                pin: None,
            })
        }
    }
}

fn studio_menu_items(studio: &StudioState, views: &[ShellViewExt]) -> Vec<DropdownItem> {
    let mut items: Vec<DropdownItem> = [
        (
            "nav-settings",
            "Settings",
            "Models, runtimes & appearance",
            "sliders-horizontal",
            "settings",
        ),
        (
            "nav-plugins",
            "Plugins",
            "Manage & hot-load plugins",
            "puzzle",
            "plugins",
        ),
    ]
    .into_iter()
    .map(|(id, label, subtitle, icon, view)| {
        MenuItemSpec {
            id,
            label,
            subtitle: Some(subtitle),
            icon,
            badge: None,
            group: Some("Workspace"),
            separator_before: false,
            active: studio.active_view == view,
            service: "service.ui.shell",
            action_id: "set_view",
            payload: json!({ "view": view }),
        }
        .build()
    })
    .collect();
    for view in views {
        if matches!(view.id.as_str(), "chat" | "settings" | "plugins") {
            continue;
        }
        let item_id = format!("nav-{}", view.id);
        items.push(
            MenuItemSpec {
                id: &item_id,
                label: &view.title,
                subtitle: view.subtitle.as_deref(),
                icon: &view.icon,
                badge: None,
                group: Some("Workspace"),
                separator_before: false,
                active: studio.active_view == view.id,
                service: "service.ui.shell",
                action_id: "set_view",
                payload: json!({ "view": view.id }),
            }
            .build(),
        );
    }
    items
}

fn preference_menu_items(
    studio: &StudioState,
    runtime_label: &str,
    runtime_icon: &str,
) -> Vec<DropdownItem> {
    let (theme_label, theme_icon) = if studio.is_dark() {
        ("Light mode", "sun")
    } else {
        ("Dark mode", "moon")
    };
    vec![
        MenuItemSpec {
            id: "rail-theme",
            label: theme_label,
            subtitle: None,
            icon: theme_icon,
            badge: None,
            group: Some("Preferences"),
            separator_before: true,
            active: false,
            service: "service.ui.theme",
            action_id: "toggle_mode",
            payload: Value::Null,
        }
        .build(),
        MenuItemSpec {
            id: "rail-runtime-settings",
            label: "Execution runtime",
            subtitle: None,
            icon: runtime_icon,
            badge: Some(runtime_label),
            group: Some("Preferences"),
            separator_before: false,
            active: false,
            service: "service.ui.conversation",
            action_id: "set_settings_tab",
            payload: json!({ "tab": "runtimes" }),
        }
        .build(),
    ]
}

struct MenuItemSpec<'a> {
    id: &'a str,
    label: &'a str,
    subtitle: Option<&'a str>,
    icon: &'a str,
    badge: Option<&'a str>,
    group: Option<&'a str>,
    separator_before: bool,
    active: bool,
    service: &'a str,
    action_id: &'a str,
    payload: Value,
}

impl MenuItemSpec<'_> {
    fn build(self) -> DropdownItem {
        DropdownItem {
            id: self.id.to_owned(),
            label: self.label.to_owned(),
            value: None,
            subtitle: self.subtitle.map(str::to_owned),
            icon: Some(self.icon.to_owned()),
            badge: self.badge.map(str::to_owned),
            group: self.group.map(str::to_owned),
            group_icon: None,
            divider: if self.separator_before {
                MenuDivider::Before
            } else {
                MenuDivider::None
            },
            active: self.active,
            disabled: false,
            tone: UiTone::Default,
            service: self.service.to_owned(),
            plugin_id: ID.to_owned(),
            action_id: self.action_id.to_owned(),
            payload: self.payload,
            pin: None,
        }
    }
}
