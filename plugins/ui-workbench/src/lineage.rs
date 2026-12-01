use std::collections::{BTreeSet, VecDeque};

use nacho_contracts::providers::ProviderStateRes;
use nacho_contracts::services;
use nacho_contracts::session::{ListSessionsRes, SessionMeta};
use nacho_contracts::storage::{KvListReq, KvListRes};
use nacho_contracts::tools::{TurnStatusReq, TurnStatusRes};
use nacho_contracts::ui::{
    Align, Axis, DropdownItem, Justify, MenuDivider, NodeStyle, TextSize, UiNode, UiTone,
};
use serde_json::{Value, json};

use crate::host::{Host, call_json, service_unavailable};
use crate::manifest::{ID, SERVICE};
use crate::nodes;
use crate::state::StudioState;

const INITIAL_PREVIOUS_LIMIT: usize = 6;

pub(crate) struct LineageView {
    pub running: Vec<LineageEntry>,
    pub previous: Vec<LineageEntry>,
    pub provider_icon: Option<String>,
}

impl LineageView {
    pub(crate) fn has_any(&self) -> bool {
        !self.running.is_empty() || !self.previous.is_empty()
    }
}

pub(crate) struct LineageEntry {
    pub session: SessionMeta,
    pub tag: Option<&'static str>,
    pub running: bool,
    pub selected: bool,
}

pub(crate) async fn load<H: Host>(host: &H, studio: &StudioState) -> LineageView {
    let sessions = load_sessions(host).await;
    let provider_icon = load_provider_icon(host).await;
    let running_ids = load_running(host, &sessions).await;
    partition(
        studio.selected_session_id.as_deref(),
        &sessions,
        &running_ids,
        provider_icon,
    )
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

async fn load_running<H: Host>(host: &H, sessions: &[SessionMeta]) -> BTreeSet<String> {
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
    for session in sessions.iter().take(24) {
        if turn_running(host, &session.id).await {
            running.insert(session.id.clone());
        }
    }
    running
}

pub(crate) async fn turn_running<H: Host>(host: &H, session_id: &str) -> bool {
    let request = TurnStatusReq {
        session_id: session_id.to_owned(),
    };
    match call_json::<_, _, TurnStatusRes>(host, services::RUNTIMES, "turn_status", &request).await
    {
        Ok(response) => response.running,
        Err(error) if service_unavailable(&error) => {
            call_json::<_, _, TurnStatusRes>(host, services::LOOP, "turn_status", &request)
                .await
                .is_ok_and(|response| response.running)
        }
        Err(_) => false,
    }
}

fn root_of<'a>(selected_id: &'a str, sessions: &'a [SessionMeta]) -> &'a str {
    let mut current = selected_id;
    for _ in 0..8 {
        let Some(meta) = sessions.iter().find(|s| s.id == current) else {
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

fn descendants_of(root_id: &str, sessions: &[SessionMeta]) -> Vec<SessionMeta> {
    let mut seen = BTreeSet::new();
    let mut queue = VecDeque::new();
    let mut out = Vec::new();
    queue.push_back(root_id.to_owned());
    while let Some(parent_id) = queue.pop_front() {
        for session in sessions {
            if session.parent_session_id.as_deref() == Some(parent_id.as_str())
                && seen.insert(session.id.clone())
            {
                queue.push_back(session.id.clone());
                out.push(session.clone());
            }
        }
    }
    out
}

fn partition(
    selected_id: Option<&str>,
    sessions: &[SessionMeta],
    running_ids: &BTreeSet<String>,
    provider_icon: Option<String>,
) -> LineageView {
    let Some(selected) = selected_id else {
        return LineageView {
            running: Vec::new(),
            previous: Vec::new(),
            provider_icon,
        };
    };
    let root_id = root_of(selected, sessions);
    let child_metas = descendants_of(root_id, sessions);
    let mut running = Vec::new();
    let mut previous = Vec::new();
    for session in child_metas {
        let is_running = running_ids.contains(&session.id);
        let is_sel = session.id == selected;
        let entry = LineageEntry {
            tag: child_tag(is_running, is_sel),
            running: is_running,
            selected: is_sel,
            session,
        };
        if is_running {
            running.push(entry);
        } else {
            previous.push(entry);
        }
    }
    LineageView {
        running,
        previous,
        provider_icon,
    }
}

fn child_tag(running: bool, selected: bool) -> Option<&'static str> {
    if running {
        Some("Running")
    } else if selected {
        Some("Viewing")
    } else {
        None
    }
}

pub(crate) fn section(
    view: &LineageView,
    previous_expanded: bool,
    show_all: bool,
) -> UiNode {
    let mut items = Vec::new();
    if !view.running.is_empty() {
        items.push(section_header(view));
        for entry in &view.running {
            items.push(agent_row(entry, view.provider_icon.as_deref()));
        }
    }
    if !view.previous.is_empty() {
        let open = previous_expanded || view.previous.iter().any(|entry| entry.selected);
        items.push(previous_toggle_row(view.previous.len(), open));
        if open {
            append_previous_rows(&mut items, &view.previous, view.provider_icon.as_deref(), show_all);
        }
    }
    nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            padding_y: Some(2),
            gap: Some(2),
            ..NodeStyle::default()
        },
        items,
    )
}

fn append_previous_rows(
    items: &mut Vec<UiNode>,
    previous: &[LineageEntry],
    provider_icon: Option<&str>,
    show_all: bool,
) {
    let visible = if show_all {
        previous.len()
    } else {
        previous.len().min(INITIAL_PREVIOUS_LIMIT)
    };
    for entry in &previous[..visible] {
        items.push(agent_row(entry, provider_icon));
    }
    let remaining = previous.len().saturating_sub(visible);
    if remaining > 0 {
        items.push(show_more_row(remaining));
    }
}

fn section_header(view: &LineageView) -> UiNode {
    let title = format!("Subagents · {} running", view.running.len());
    nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            align: Some(Align::Center),
            justify: Some(Justify::Between),
            padding_x: Some(8),
            padding_y: Some(2),
            ..NodeStyle::default()
        },
        vec![nodes::text(title, TextSize::Xs, UiTone::Muted)],
    )
}

fn previous_toggle_row(count: usize, expanded: bool) -> UiNode {
    let chevron = if expanded {
        "chevron-down"
    } else {
        "chevron-right"
    };
    let left = nodes::text("Previous agents", TextSize::Xs, UiTone::Muted);
    let right_items = vec![
        nodes::mono(count.to_string(), TextSize::Xs, UiTone::Muted),
        nodes::icon(chevron, 12, UiTone::Muted),
    ];
    UiNode::Clickable {
        id: "previous-agents-toggle".to_owned(),
        style: NodeStyle {
            axis: Axis::Horizontal,
            align: Some(Align::Center),
            justify: Some(Justify::Between),
            padding_x: Some(8),
            padding_y: Some(5),
            radius: Some(7),
            gap: Some(8),
            ..NodeStyle::default()
        },
        active: false,
        service: SERVICE.to_owned(),
        plugin_id: ID.to_owned(),
        action_id: "toggle_previous_agents".to_owned(),
        payload: json!({}),
        children: vec![left, nodes::row(6, right_items)],
        context_menu: Vec::new(),
    }
}

fn show_more_row(remaining: usize) -> UiNode {
    let label = format!("Show {remaining} more");
    UiNode::Clickable {
        id: "previous-agents-show-more".to_owned(),
        style: NodeStyle {
            axis: Axis::Horizontal,
            align: Some(Align::Center),
            padding_x: Some(6),
            padding_y: Some(5),
            radius: Some(7),
            gap: Some(8),
            ..NodeStyle::default()
        },
        active: false,
        service: SERVICE.to_owned(),
        plugin_id: ID.to_owned(),
        action_id: "show_all_previous_agents".to_owned(),
        payload: json!({}),
        children: vec![
            nodes::icon("plus", 12, UiTone::Muted),
            nodes::text(label, TextSize::Xs, UiTone::Muted),
        ],
        context_menu: Vec::new(),
    }
}

fn row_icon_name<'a>(entry: &LineageEntry, provider_icon: Option<&'a str>) -> &'a str {
    if entry.session.is_subagent() || entry.session.title.starts_with('@') {
        provider_icon.unwrap_or("bot")
    } else {
        "git-branch"
    }
}

fn agent_lead(entry: &LineageEntry, provider_icon: Option<&str>) -> UiNode {
    if entry.running {
        return UiNode::Spinner {
            label: None,
            size: Some(12),
        };
    }
    let icon_tone = if entry.selected {
        UiTone::Accent
    } else {
        UiTone::Muted
    };
    nodes::icon(row_icon_name(entry, provider_icon), 13, icon_tone)
}

fn agent_row(entry: &LineageEntry, provider_icon: Option<&str>) -> UiNode {
    let lead = agent_lead(entry, provider_icon);
    let label = nodes::text(
        truncate_title(&entry.session.title, 30),
        TextSize::Xs,
        if entry.running || entry.selected {
            UiTone::Default
        } else {
            UiTone::Muted
        },
    );
    let mut children = vec![nodes::row(8, vec![lead, label])];
    if let Some(tag) = entry.tag {
        children.push(nodes::text(tag, TextSize::Xs, UiTone::Accent));
    }
    UiNode::Clickable {
        id: format!("lineage-{}", entry.session.id),
        style: NodeStyle {
            axis: Axis::Horizontal,
            align: Some(Align::Center),
            justify: Some(Justify::Between),
            padding_x: Some(8),
            padding_y: Some(5),
            radius: Some(7),
            gap: Some(8),
            ..NodeStyle::default()
        },
        active: entry.selected,
        service: "service.ui.shell".to_owned(),
        plugin_id: ID.to_owned(),
        action_id: "select_session".to_owned(),
        payload: json!({ "session_id": &entry.session.id }),
        children,
        context_menu: vec![copy_id_item(&entry.session.id)],
    }
}

fn copy_id_item(session_id: &str) -> DropdownItem {
    DropdownItem {
        id: format!("ctx-lineage-copy-{session_id}"),
        label: "Copy thread ID".to_owned(),
        value: None,
        subtitle: Some(session_id.to_owned()),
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
        payload: json!({ "text": session_id }),
        pin: None,
    }
}

fn truncate_title(text: &str, max_chars: usize) -> String {
    let single: String = text.split_whitespace().collect::<Vec<&str>>().join(" ");
    let count = single.chars().count();
    if count <= max_chars {
        return single;
    }
    let prefix: String = single.chars().take(max_chars.saturating_sub(1)).collect();
    format!("{prefix}…")
}
