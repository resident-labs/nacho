use std::collections::BTreeMap;

use nacho_contracts::compute::ComputeStatus;
use nacho_contracts::projects::{
    GitChangedFile, GitDiffRes, GitStatusRes, LocalFileEntry, ProjectInfo,
};
use nacho_contracts::ui::{
    Axis, ButtonVariant, DiffLine, DiffLineKind, NodeStyle, TextSize, UiNode, UiSurface, UiTone,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::agents::{self, AgentsView};
use crate::api::PRIORITY;
use crate::compute;
use crate::host::{Host, HostError, call_json, encode};
use crate::lineage;
use crate::manifest::{ID, SERVICE};
use crate::nodes::{self, Action, ListEntry};
use crate::projects::{self, ProjectView};
use crate::state::{self, StudioState};

pub(crate) const SURFACE_ID: &str = "nacho.ui.workbench.right-drawer";

struct DrawerContext {
    view: ProjectView,
    status: Option<GitStatusRes>,
    compute: ComputeStatus,
    remote_dirty: usize,
    use_remote_diff: bool,
    agents_view: AgentsView,
}

#[derive(Debug, Clone, Deserialize)]
struct DrawerTabExt {
    id: String,
    label: String,
    icon: String,
    slot: String,
}

#[derive(Debug, Default, Deserialize)]
struct ShellExtRes {
    #[serde(default)]
    drawer_tabs: Vec<DrawerTabExt>,
}

#[derive(Debug, Default, Deserialize)]
struct RenderSlotRes {
    #[serde(default)]
    nodes: Vec<UiNode>,
}

pub(crate) async fn render<H: Host>(host: &H) -> Result<Value, HostError> {
    let mut studio = state::load(host).await?;
    studio.changes_expanded = state::load_changes_expanded(host).await;
    let ctx = load_drawer_context(host, &studio).await;
    let extra_tabs = load_extra_tabs(host).await;
    let dirty = ctx.status.as_ref().map_or(0, |git| git.files.len());
    let body = body(host, &studio, &ctx, &extra_tabs).await;
    let frame_children = vec![
        header(&studio, dirty, ctx.agents_view.active_count, &extra_tabs),
        body,
    ];
    encode(&UiSurface {
        id: SURFACE_ID.to_owned(),
        plugin_id: ID.to_owned(),
        service: SERVICE.to_owned(),
        priority: PRIORITY,
        root: nodes::frame(frame_children),
    })
}

async fn load_extra_tabs<H: Host>(host: &H) -> Vec<DrawerTabExt> {
    call_json::<_, _, ShellExtRes>(host, "service.ui.shell", "list_extensions", &Value::Null)
        .await
        .map_or_else(|_| Vec::new(), |ext| ext.drawer_tabs)
        .into_iter()
        .filter(|t| !matches!(t.id.as_str(), "changes" | "files" | "agents"))
        .collect()
}

async fn load_drawer_context<H: Host>(host: &H, studio: &StudioState) -> DrawerContext {
    let view = projects::load(host, studio.selected_session_id.as_deref()).await;
    let compute_status = compute::load_status(host, studio.selected_session_id.as_deref()).await;
    let local_status = match &view.active {
        Some(project) => Some(projects::git_status(host, project).await),
        None => None,
    };
    let mut remote_dirty = 0;
    let mut use_remote_diff = false;
    let status = if compute::is_visible(&compute_status)
        && let Some(sid) = studio.selected_session_id.as_deref()
    {
        let remote = compute::remote_git_status(host, sid).await;
        remote_dirty = remote.files.len();
        if !remote.files.is_empty() {
            use_remote_diff = true;
            Some(remote)
        } else {
            local_status
        }
    } else {
        local_status
    };
    let agents_view = agents::load(host, studio).await;
    DrawerContext {
        view,
        status,
        compute: compute_status,
        remote_dirty,
        use_remote_diff,
        agents_view,
    }
}

fn header(
    studio: &StudioState,
    dirty: usize,
    active_agents: usize,
    extra_tabs: &[DrawerTabExt],
) -> UiNode {
    let changes_label = if dirty > 0 {
        format!("Changes {dirty}")
    } else {
        "Changes".to_owned()
    };
    let agents_label = if active_agents > 0 {
        format!("Agents {active_agents}")
    } else {
        "Agents".to_owned()
    };
    let mut buttons = vec![
        tab(studio, "changes", "git-branch", changes_label.as_str()),
        tab(studio, "files", "file-code", "Files"),
        tab(studio, "agents", "bot", agents_label.as_str()),
    ];
    for extra in extra_tabs {
        buttons.push(tab(studio, &extra.id, &extra.icon, &extra.label));
    }
    let tabs = nodes::row(4, buttons);
    nodes::boxed(nodes::header_style(), vec![tabs])
}

fn tab(studio: &StudioState, name: &str, icon: &str, label: &str) -> UiNode {
    let active = studio.drawer_is(name);
    Action::new(&format!("drawer-tab-{name}"), SERVICE, "set_drawer")
        .icon(icon)
        .label(label)
        .variant(if active {
            ButtonVariant::Secondary
        } else {
            ButtonVariant::Ghost
        })
        .payload(json!({ "drawer": name }))
        .build()
}

async fn body<H: Host>(
    host: &H,
    studio: &StudioState,
    ctx: &DrawerContext,
    extra_tabs: &[DrawerTabExt],
) -> UiNode {
    let custom_tab = extra_tabs.iter().find(|t| studio.drawer_is(&t.id));
    let mut children = if let Some(extra) = custom_tab {
        call_json::<_, _, RenderSlotRes>(
            host,
            "service.ui.shell",
            "render_slot",
            &json!({ "slot": extra.slot }),
        )
        .await
        .map_or_else(|_| Vec::new(), |res| res.nodes)
    } else if studio.drawer_is("files") {
        files_panel(host, studio, &ctx.view).await
    } else if studio.drawer_is("agents") {
        agents::panel(&ctx.agents_view, studio)
    } else {
        changes_panel(host, studio, ctx).await
    };
    if custom_tab.is_none() && compute::is_visible(&ctx.compute) && !studio.drawer_is("agents") {
        children.push(UiNode::Divider);
        children.push(compute::section(&ctx.compute, ctx.remote_dirty));
    }
    if custom_tab.is_none() && !studio.drawer_is("agents") {
        let lineage_view = lineage::load(host, studio).await;
        if lineage_view.has_any() {
            let prev_open = state::load_prev_agents_expanded(host).await;
            let show_all = state::load_prev_agents_all(host).await;
            children.push(UiNode::Divider);
            children.push(lineage::section(&lineage_view, prev_open, show_all));
        }
    }
    UiNode::Scroll {
        id: "drawer-scroll".to_owned(),
        style: NodeStyle {
            axis: Axis::Vertical,
            padding_x: Some(12),
            padding_y: Some(10),
            gap: Some(6),
            ..NodeStyle::default()
        },
        mode: nacho_contracts::ui::ScrollMode::Standard,
        on_near_start: None,
        on_near_end: None,
        children,
    }
}

async fn changes_panel<H: Host>(
    host: &H,
    studio: &StudioState,
    ctx: &DrawerContext,
) -> Vec<UiNode> {
    let Some(project) = &ctx.view.active else {
        return vec![hint("No workspace selected.")];
    };
    let owned_status;
    let status = match ctx.status.as_ref() {
        Some(existing) => existing,
        None => {
            owned_status = projects::git_status(host, project).await;
            &owned_status
        }
    };
    let mut children = vec![changes_toggle_header(studio, project, status)];
    let expanded = studio.changes_expanded || studio.selected_file.is_some();
    if status.files.is_empty() {
        if expanded {
            children.push(hint("Working tree clean."));
        }
        return children;
    }
    if expanded {
        children.extend(status.files.iter().map(|file| change_item(studio, file)));
        if let Some(path) = &studio.selected_file {
            let diff = if ctx.use_remote_diff
                && let Some(sid) = studio.selected_session_id.as_deref()
            {
                compute::remote_git_diff(host, sid, path).await
            } else {
                projects::git_diff(host, project, path).await
            };
            children.push(diff_node(&diff));
        }
    }
    children
}

fn changes_toggle_header(
    studio: &StudioState,
    project: &ProjectInfo,
    status: &GitStatusRes,
) -> UiNode {
    let expanded = studio.changes_expanded || studio.selected_file.is_some();
    let chevron = if expanded { "chevron-down" } else { "chevron-right" };
    let branch_label = status
        .branch
        .as_deref()
        .map_or_else(|| project.name.clone(), |branch| format!("vs {branch}"));
    let left = nodes::row(
        6,
        vec![
            nodes::icon(chevron, 12, UiTone::Muted),
            nodes::bold("Changes", TextSize::Xs, UiTone::Default),
            nodes::mono(branch_label, TextSize::Xs, UiTone::Muted),
        ],
    );
    let add_tone = if status.total_additions > 0 {
        UiTone::Success
    } else {
        UiTone::Muted
    };
    let del_tone = if status.total_deletions > 0 {
        UiTone::Danger
    } else {
        UiTone::Muted
    };
    let right = nodes::row(
        6,
        vec![
            nodes::mono(format!("+{}", status.total_additions), TextSize::Xs, add_tone),
            nodes::mono(format!("-{}", status.total_deletions), TextSize::Xs, del_tone),
        ],
    );
    UiNode::Clickable {
        id: "changes-collapse-toggle".to_owned(),
        style: NodeStyle {
            axis: Axis::Horizontal,
            align: Some(nacho_contracts::ui::Align::Center),
            justify: Some(nacho_contracts::ui::Justify::Between),
            padding_x: Some(8),
            padding_y: Some(6),
            radius: Some(7),
            gap: Some(6),
            ..NodeStyle::default()
        },
        active: false,
        service: SERVICE.to_owned(),
        plugin_id: ID.to_owned(),
        action_id: "toggle_changes".to_owned(),
        payload: json!({}),
        children: vec![left, right],
        context_menu: Vec::new(),
    }
}

fn change_item(studio: &StudioState, file: &GitChangedFile) -> UiNode {
    let selected = studio.selected_file.as_deref() == Some(file.path.as_str());
    let metric = format!("+{} -{}", file.additions, file.deletions);
    ListEntry::new(&format!("change-{}", file.path), &file.path)
        .icon("file-code")
        .badge(Some(file.status.as_str()))
        .trailing(Some(metric.as_str()))
        .active(selected)
        .action(SERVICE, "select_file")
        .payload(json!({ "path": &file.path }))
        .build()
}

fn diff_node(diff: &GitDiffRes) -> UiNode {
    if diff.lines.is_empty() {
        return UiNode::Card {
            title: Some("No diff available".to_owned()),
            tone: UiTone::Muted,
            children: vec![nodes::text(
                "This file has no tracked changes.",
                TextSize::Xs,
                UiTone::Muted,
            )],
        };
    }
    UiNode::DiffView {
        path: diff.path.clone(),
        additions: diff.additions,
        deletions: diff.deletions,
        lines: diff.lines.clone(),
    }
}

async fn files_panel<H: Host>(
    host: &H,
    studio: &StudioState,
    view: &ProjectView,
) -> Vec<UiNode> {
    if let Some(project) = &view.active {
        let entries = projects::list_files(host, project).await;
        if !entries.is_empty() {
            return project_files(host, studio, project, &entries).await;
        }
    }
    snapshot_files(host, studio).await
}

async fn project_files<H: Host>(
    host: &H,
    studio: &StudioState,
    project: &ProjectInfo,
    entries: &[LocalFileEntry],
) -> Vec<UiNode> {
    let files: Vec<&LocalFileEntry> = entries.iter().filter(|entry| !entry.is_dir).collect();
    let mut children = vec![nodes::text(
        format!("{} · {} files", project.name, files.len()),
        TextSize::Xs,
        UiTone::Muted,
    )];
    children.extend(files.iter().map(|entry| local_item(studio, entry)));
    if let Some(path) = &studio.selected_file {
        let content = projects::read_file(host, project, path).await;
        children.push(file_content(
            path,
            content.as_deref().unwrap_or("Unable to read file."),
        ));
    }
    children
}

fn local_item(studio: &StudioState, entry: &LocalFileEntry) -> UiNode {
    let selected = studio.selected_file.as_deref() == Some(entry.path.as_str());
    let size = format!("{}B", entry.size_bytes);
    ListEntry::new(&format!("file-{}", entry.path), &entry.path)
        .icon("file-code")
        .trailing(Some(size.as_str()))
        .active(selected)
        .action(SERVICE, "select_file")
        .payload(json!({ "path": &entry.path }))
        .build()
}

async fn snapshot_files<H: Host>(host: &H, studio: &StudioState) -> Vec<UiNode> {
    let files = projects::snapshot(host, studio.selected_session_id.as_deref()).await;
    snapshot_rows(studio, &files)
}

fn snapshot_rows(studio: &StudioState, files: &BTreeMap<String, String>) -> Vec<UiNode> {
    if files.is_empty() {
        return vec![hint("No files in this thread yet.")];
    }
    let mut children = vec![nodes::text(
        format!("{} cloud files", files.len()),
        TextSize::Xs,
        UiTone::Muted,
    )];
    for (path, content) in files {
        let selected = studio.selected_file.as_deref() == Some(path.as_str());
        let size = format!("{}B", content.len());
        children.push(
            ListEntry::new(&format!("file-{path}"), path)
                .icon("file-code")
                .trailing(Some(size.as_str()))
                .active(selected)
                .action(SERVICE, "select_file")
                .payload(json!({ "path": path }))
                .build(),
        );
    }
    if let Some(path) = &studio.selected_file
        && let Some(content) = files.get(path)
    {
        children.push(file_content(path, content));
    }
    children
}

fn file_content(path: &str, content: &str) -> UiNode {
    let lines: Vec<DiffLine> = content
        .lines()
        .enumerate()
        .map(|(index, text)| DiffLine {
            kind: DiffLineKind::Context,
            line_no: Some(index as u32 + 1),
            text: text.to_owned(),
        })
        .collect();
    UiNode::DiffView {
        path: path.to_owned(),
        additions: lines.len() as u32,
        deletions: 0,
        lines,
    }
}

fn hint(message: &str) -> UiNode {
    nodes::text(message, TextSize::Sm, UiTone::Muted)
}