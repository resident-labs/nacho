use nacho_contracts::orchestration::{
    DelegatedTask, ListTasksReq, ListTasksRes, TaskRole, WorkState,
};
use nacho_contracts::services;
use nacho_contracts::session::{ListSessionsRes, SessionMeta};
use nacho_contracts::swarm::{
    ListSwarmsRes, SwarmBoard, SwarmMember, SwarmMemberState, SwarmMessage, SwarmReadReq,
    SwarmReadRes,
};
use nacho_contracts::ui::{
    Align, Axis, BorderSide, ButtonVariant, DropdownItem, Justify, MenuDivider, NodeStyle,
    SurfaceBg, TextSize, UiNode, UiTone,
};
use serde_json::{Value, json};

use crate::host::{Host, call_json};
use crate::manifest::ID;
use crate::nodes::{self, Action};
use crate::state::StudioState;

pub(crate) struct AgentsView {
    pub tasks: Vec<DelegatedTask>,
    pub board: Option<SwarmBoard>,
    pub messages: Vec<SwarmMessage>,
    pub active_count: usize,
}

pub(crate) async fn load<H: Host>(host: &H, studio: &StudioState) -> AgentsView {
    let root_sid = resolve_root_session(host, studio.selected_session_id.as_deref()).await;
    let scope = root_sid.as_deref().or(studio.selected_session_id.as_deref());
    let tasks = load_tasks(host, scope).await;
    let (board, messages) = load_swarm(host, studio.selected_session_id.as_deref(), scope).await;
    let running_tasks = tasks
        .iter()
        .filter(|task| matches!(task.work_state, WorkState::Working | WorkState::WaitingForChildren))
        .count();
    let active_workers = board.as_ref().map_or(0, |item| {
        item.members
            .iter()
            .filter(|m| !m.is_coordinator && m.state != SwarmMemberState::Killed)
            .count()
    });
    AgentsView {
        tasks,
        board,
        messages,
        active_count: running_tasks + active_workers,
    }
}

async fn resolve_root_session<H: Host>(host: &H, selected: Option<&str>) -> Option<String> {
    let mut current = selected?.to_owned();
    let list: ListSessionsRes =
        call_json(host, services::SESSION, "list_sessions", &Value::Null)
            .await
            .ok()?;
    for _ in 0..8 {
        let Some(meta) = list.sessions.iter().find(|s: &&SessionMeta| s.id == current) else {
            break;
        };
        if !meta.is_subagent() {
            return Some(meta.id.clone());
        }
        let Some(parent) = meta.parent_session_id.clone() else {
            break;
        };
        current = parent;
    }
    Some(current)
}

async fn load_tasks<H: Host>(host: &H, session_id: Option<&str>) -> Vec<DelegatedTask> {
    let req = ListTasksReq {
        parent_session_id: None,
    };
    let Ok(res) =
        call_json::<_, _, ListTasksRes>(host, services::ORCHESTRATION, "list_tasks", &req).await
    else {
        return Vec::new();
    };
    let Some(selected) = session_id else {
        return res.tasks;
    };
    res.tasks
        .into_iter()
        .filter(|task| task.parent_session_id == selected || task.child_session_id == selected)
        .collect()
}

async fn load_swarm<H: Host>(
    host: &H,
    session_id: Option<&str>,
    root_session_id: Option<&str>,
) -> (Option<SwarmBoard>, Vec<SwarmMessage>) {
    for sid in [session_id, root_session_id].into_iter().flatten() {
        let req = SwarmReadReq {
            session_id: Some(sid.to_owned()),
            board_id: None,
            after_seq: 0,
            limit: Some(40),
            advance_cursor: false,
        };
        if let Ok(res) = call_json::<_, _, SwarmReadRes>(host, services::SWARM, "read", &req).await
            && res.board.is_some()
        {
            return (res.board, res.messages);
        }
    }
    if session_id.is_some() {
        return (None, Vec::new());
    }
    let Ok(list) =
        call_json::<_, _, ListSwarmsRes>(host, services::SWARM, "list_boards", &Value::Null).await
    else {
        return (None, Vec::new());
    };
    let Some(first) = list.boards.into_iter().next() else {
        return (None, Vec::new());
    };
    let read_req = SwarmReadReq {
        session_id: None,
        board_id: Some(first.board_id.clone()),
        after_seq: 0,
        limit: Some(40),
        advance_cursor: false,
    };
    match call_json::<_, _, SwarmReadRes>(host, services::SWARM, "read", &read_req).await {
        Ok(res) => (res.board.or(Some(first)), res.messages),
        Err(_) => (Some(first), Vec::new()),
    }
}

pub(crate) fn panel(view: &AgentsView, studio: &StudioState) -> Vec<UiNode> {
    let mut children = Vec::new();
    children.push(section_header("Subagents", view.tasks.len()));
    if view.tasks.is_empty() {
        children.push(nodes::text(
            "No delegated subagents yet. Ask Nacho to delegate parallel research, coding, or review.",
            TextSize::Xs,
            UiTone::Muted,
        ));
    } else {
        for task in view.tasks.iter().take(12) {
            children.push(task_card(task, studio.selected_session_id.as_deref()));
        }
    }
    children.push(UiNode::Divider);
    children.extend(swarm_section(view));
    children
}

fn section_header(label: &str, count: usize) -> UiNode {
    let title = if count > 0 {
        format!("{label} · {count}")
    } else {
        label.to_owned()
    };
    nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            align: Some(Align::Center),
            justify: Some(Justify::Between),
            padding_y: Some(2),
            ..NodeStyle::default()
        },
        vec![nodes::bold(title, TextSize::Xs, UiTone::Muted)],
    )
}

fn task_card(task: &DelegatedTask, selected_session: Option<&str>) -> UiNode {
    let active = selected_session == Some(task.child_session_id.as_str());
    let header = task_card_header(task);
    let meta = nodes::row(
        6,
        vec![
            nodes::badge(role_name(task.role), UiTone::Muted),
            nodes::mono(&task.task_id, TextSize::Xs, UiTone::Muted),
        ],
    );
    let mut card_children = vec![header, meta];
    if let Some(summary) = task.summary.as_deref().or(task.error.as_deref()) {
        card_children.push(nodes::text(truncate(summary, 96), TextSize::Xs, UiTone::Muted));
    }
    UiNode::Clickable {
        id: format!("agent-task-{}", task.task_id),
        style: NodeStyle {
            axis: Axis::Vertical,
            padding_x: Some(10),
            padding_y: Some(8),
            gap: Some(4),
            radius: Some(8),
            bg: Some(SurfaceBg::Card),
            border: Some(BorderSide::All),
            ..NodeStyle::default()
        },
        active,
        service: "service.ui.shell".to_owned(),
        plugin_id: ID.to_owned(),
        action_id: "select_session".to_owned(),
        payload: json!({ "session_id": &task.child_session_id }),
        children: card_children,
        context_menu: vec![copy_thread_id_item(&task.child_session_id)],
    }
}

fn task_card_header(task: &DelegatedTask) -> UiNode {
    let (state_label, state_tone) = work_state_badge(task.work_state);
    let mut right = vec![nodes::badge(state_label, state_tone)];
    if matches!(
        task.work_state,
        WorkState::Working | WorkState::WaitingForChildren
    ) {
        right.push(
            Action::new(
                &format!("cancel-{}", task.task_id),
                services::ORCHESTRATION,
                "cancel_task",
            )
            .icon("x")
            .tooltip("Cancel subagent")
            .variant(ButtonVariant::CompactIcon)
            .payload(json!({ "task_id": &task.task_id }))
            .build(),
        );
    }
    nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            align: Some(Align::Center),
            justify: Some(Justify::Between),
            gap: Some(6),
            ..NodeStyle::default()
        },
        vec![
            nodes::row(
                6,
                vec![
                    nodes::icon("bot", 13, state_tone),
                    nodes::bold(truncate(&task.title, 22), TextSize::Xs, UiTone::Default),
                ],
            ),
            nodes::row(4, right),
        ],
    )
}

fn swarm_section(view: &AgentsView) -> Vec<UiNode> {
    let Some(board) = &view.board else {
        return vec![
            section_header("Swarm Board", 0),
            nodes::text(
                "Type /swarm <goal> in chat to launch a shared message board with multiple agents.",
                TextSize::Xs,
                UiTone::Muted,
            ),
        ];
    };
    let mut children = vec![
        section_header("Swarm Board", board.members.len()),
        nodes::row(
            6,
            vec![
                nodes::icon("users", 13, UiTone::Accent),
                nodes::bold(&board.title, TextSize::Sm, UiTone::Default),
            ],
        ),
    ];
    for member in &board.members {
        children.push(member_row(board, member));
    }
    children.push(nodes::bold("Messages", TextSize::Xs, UiTone::Muted));
    if view.messages.is_empty() {
        children.push(nodes::text(
            "No board messages yet.",
            TextSize::Xs,
            UiTone::Muted,
        ));
    } else {
        let start = view.messages.len().saturating_sub(14);
        for msg in &view.messages[start..] {
            children.push(message_row(msg));
        }
    }
    children.push(swarm_composer(board));
    children
}

fn member_row(board: &SwarmBoard, member: &SwarmMember) -> UiNode {
    let (label, tone) = member_state_badge(member.state);
    let mut right = vec![nodes::badge(label, tone)];
    if !member.is_coordinator && member.state != SwarmMemberState::Killed {
        right.push(
            Action::new(
                &format!("swarm-kill-{}", member.name),
                services::SWARM,
                "kill_member",
            )
            .icon("x")
            .tooltip("Stop worker")
            .variant(ButtonVariant::CompactIcon)
            .payload(json!({
                "session_id": &board.coordinator_session_id,
                "name": &member.name
            }))
            .build(),
        );
    }
    let mut left = vec![
        UiNode::StatusDot {
            tone,
            size: Some(6),
        },
        nodes::mono(format!("@{}", member.name), TextSize::Xs, UiTone::Default),
    ];
    if let Some(seq) = member.last_post_seq {
        left.push(nodes::mono(format!("#{seq}"), TextSize::Xs, UiTone::Muted));
    }
    UiNode::Clickable {
        id: format!("swarm-member-{}", member.name),
        style: NodeStyle {
            axis: Axis::Horizontal,
            align: Some(Align::Center),
            justify: Some(Justify::Between),
            padding_x: Some(8),
            padding_y: Some(5),
            radius: Some(7),
            gap: Some(6),
            ..NodeStyle::default()
        },
        active: false,
        service: "service.ui.shell".to_owned(),
        plugin_id: ID.to_owned(),
        action_id: "select_session".to_owned(),
        payload: json!({ "session_id": &member.session_id }),
        children: vec![nodes::row(6, left), nodes::row(4, right)],
        context_menu: vec![copy_thread_id_item(&member.session_id)],
    }
}

fn copy_thread_id_item(session_id: &str) -> DropdownItem {
    DropdownItem {
        id: format!("ctx-agent-copy-{session_id}"),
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

fn message_row(msg: &SwarmMessage) -> UiNode {
    let header = nodes::row(
        6,
        vec![
            nodes::mono(format!("#{}", msg.seq), TextSize::Xs, UiTone::Muted),
            nodes::bold(format!("@{}", msg.author), TextSize::Xs, UiTone::Accent),
        ],
    );
    nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            padding_x: Some(8),
            padding_y: Some(6),
            gap: Some(3),
            radius: Some(7),
            bg: Some(SurfaceBg::Card),
            ..NodeStyle::default()
        },
        vec![
            header,
            nodes::text(truncate(&msg.body, 220), TextSize::Xs, UiTone::Default),
        ],
    )
}

fn swarm_composer(board: &SwarmBoard) -> UiNode {
    let input = UiNode::TextInput {
        field_id: "swarm_post_input".to_owned(),
        placeholder: "Post to board (@worker or @all)...".to_owned(),
        value: String::new(),
        icon: Some("send".to_owned()),
        shortcut_hint: None,
        masked: false,
        service: services::SWARM.to_owned(),
        plugin_id: ID.to_owned(),
        submit_action: Some("post_message".to_owned()),
    };
    let send = Action::new("swarm-post-send", services::SWARM, "post_message")
        .icon("send")
        .label("Post")
        .variant(ButtonVariant::Secondary)
        .payload(json!({ "board_id": &board.board_id }))
        .build();
    nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(6),
            padding_y: Some(4),
            ..NodeStyle::default()
        },
        vec![input, send],
    )
}

fn work_state_badge(state: WorkState) -> (&'static str, UiTone) {
    match state {
        WorkState::Working => ("Working", UiTone::Accent),
        WorkState::WaitingForChildren => ("Waiting", UiTone::Warning),
        WorkState::ResultAvailable => ("Done", UiTone::Success),
        WorkState::Cancelled => ("Cancelled", UiTone::Muted),
        WorkState::Failed => ("Failed", UiTone::Danger),
    }
}

fn member_state_badge(state: SwarmMemberState) -> (&'static str, UiTone) {
    match state {
        SwarmMemberState::Working => ("Working", UiTone::Accent),
        SwarmMemberState::Waiting => ("Waiting", UiTone::Success),
        SwarmMemberState::Stopped => ("Stopped", UiTone::Muted),
        SwarmMemberState::Killed => ("Killed", UiTone::Danger),
    }
}

fn role_name(role: TaskRole) -> &'static str {
    match role {
        TaskRole::Implementation => "impl",
        TaskRole::Research => "research",
        TaskRole::Review => "review",
        TaskRole::Design => "design",
        TaskRole::Test => "test",
        TaskRole::General => "general",
    }
}

fn truncate(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_owned();
    }
    let prefix: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    format!("{prefix}…")
}
