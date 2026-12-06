use nacho_contracts::compute::{
    ComputeSessionReq, ComputeState, ComputeStatus, PullChangesRes, RemoteGitDiffReq,
};
use nacho_contracts::projects::{GitDiffRes, GitStatusRes};
use nacho_contracts::runtime::{GetThreadRuntimeReq, ListRuntimesRes, ThreadRuntimeRes};
use nacho_contracts::services;
use nacho_contracts::ui::{Align, Axis, ButtonVariant, Justify, NodeStyle, TextSize, UiNode, UiTone};
use serde_json::{Value, json};

use crate::host::{Host, HostError, call_json};
use crate::manifest::SERVICE;
use crate::nodes::{self, Action};

enum ComputeAuthority {
    Local,
    Remote(String),
}

async fn resolve_authority<H: Host>(
    host: &H,
    session_id: &str,
) -> Result<ComputeAuthority, HostError> {
    let req = GetThreadRuntimeReq {
        session_id: session_id.to_owned(),
    };
    let runtime = match call_json::<_, _, ThreadRuntimeRes>(
        host,
        services::RUNTIMES,
        "get_thread_runtime",
        &req,
    )
    .await
    {
        Ok(res) => res,
        Err(error) if is_runtimes_unavailable(&error) => return Ok(ComputeAuthority::Local),
        Err(error) => return Err(error),
    };
    if runtime.runtime_id.is_empty() || runtime.runtime_id == "local" {
        return Ok(ComputeAuthority::Local);
    }
    let listed: ListRuntimesRes =
        call_json(host, services::RUNTIMES, "list", &Value::Null).await?;
    let Some(target) = listed
        .runtimes
        .into_iter()
        .find(|target| target.id == runtime.runtime_id)
    else {
        return Err(HostError::new(
            "runtime_unavailable",
            format!("runtime '{}' is not active", runtime.runtime_id),
        ));
    };
    Ok(ComputeAuthority::Remote(target.service))
}

fn is_runtimes_unavailable(error: &HostError) -> bool {
    error.code == "service_not_found"
        || error.code == "unknown_service"
        || (error.message.contains("not found") && error.message.contains(services::RUNTIMES))
}

pub(crate) async fn load_status<H: Host>(host: &H, session_id: Option<&str>) -> ComputeStatus {
    let Some(session_id) = session_id else {
        return ComputeStatus::default();
    };
    let Ok(authority) = resolve_authority(host, session_id).await else {
        return ComputeStatus::default();
    };
    let req = ComputeSessionReq {
        session_id: session_id.to_owned(),
    };
    match authority {
        ComputeAuthority::Local => {
            call_json::<_, _, ComputeStatus>(host, services::COMPUTE, "status", &req).await
        }
        ComputeAuthority::Remote(service) => {
            call_json::<_, _, ComputeStatus>(host, &service, "compute_status", &req).await
        }
    }
    .unwrap_or_default()
}

pub(crate) async fn sleep<H: Host>(host: &H, session_id: &str) -> Result<ComputeStatus, HostError> {
    let authority = resolve_authority(host, session_id).await?;
    let req = ComputeSessionReq {
        session_id: session_id.to_owned(),
    };
    match authority {
        ComputeAuthority::Local => call_json(host, services::COMPUTE, "sleep", &req).await,
        ComputeAuthority::Remote(service) => {
            call_json(host, &service, "sleep_compute", &req).await
        }
    }
}

pub(crate) async fn pull_changes<H: Host>(
    host: &H,
    session_id: &str,
) -> Result<PullChangesRes, HostError> {
    let authority = resolve_authority(host, session_id).await?;
    let req = ComputeSessionReq {
        session_id: session_id.to_owned(),
    };
    match authority {
        ComputeAuthority::Local => call_json(host, services::COMPUTE, "pull_changes", &req).await,
        ComputeAuthority::Remote(service) => call_json(host, &service, "pull_changes", &req).await,
    }
}

pub(crate) async fn remote_git_status<H: Host>(host: &H, session_id: &str) -> GitStatusRes {
    let Ok(authority) = resolve_authority(host, session_id).await else {
        return GitStatusRes::default();
    };
    let req = ComputeSessionReq {
        session_id: session_id.to_owned(),
    };
    match authority {
        ComputeAuthority::Local => {
            call_json::<_, _, GitStatusRes>(host, services::COMPUTE, "git_status", &req).await
        }
        ComputeAuthority::Remote(service) => {
            call_json::<_, _, GitStatusRes>(host, &service, "remote_git_status", &req).await
        }
    }
    .unwrap_or_default()
}

pub(crate) async fn remote_git_diff<H: Host>(
    host: &H,
    session_id: &str,
    path: &str,
) -> GitDiffRes {
    let Ok(authority) = resolve_authority(host, session_id).await else {
        return GitDiffRes::default();
    };
    let req = RemoteGitDiffReq {
        session_id: session_id.to_owned(),
        path: Some(path.to_owned()),
    };
    match authority {
        ComputeAuthority::Local => {
            call_json::<_, _, GitDiffRes>(host, services::COMPUTE, "git_diff", &req).await
        }
        ComputeAuthority::Remote(service) => {
            call_json::<_, _, GitDiffRes>(host, &service, "remote_git_diff", &req).await
        }
    }
    .unwrap_or_default()
}

pub(crate) fn is_visible(status: &ComputeStatus) -> bool {
    status.state != ComputeState::None
}

pub(crate) fn section(status: &ComputeStatus, remote_dirty: usize) -> UiNode {
    let (label, tone, icon) = state_meta(status);
    let mut left_items = vec![
        nodes::icon(icon, 13, tone),
        nodes::text(label, TextSize::Xs, tone),
    ];
    if let Some(size) = &status.instance_size {
        left_items.push(nodes::mono(size, TextSize::Xs, UiTone::Muted));
    }
    let mut actions = Vec::new();
    if status.can_pull_changes && remote_dirty > 0 {
        actions.push(
            Action::new("compute-pull-changes", SERVICE, "pull_changes")
                .icon("download")
                .label("Pull")
                .tooltip("Pull remote changes to local workspace")
                .variant(ButtonVariant::Ghost)
                .payload(json!({ "session_id": &status.session_id }))
                .build(),
        );
    }
    if status.can_sleep {
        actions.push(
            Action::new("compute-sleep", SERVICE, "sleep_compute")
                .icon("moon")
                .label("Sleep")
                .tooltip("Sleep remote build container")
                .variant(ButtonVariant::Ghost)
                .payload(json!({ "session_id": &status.session_id }))
                .build(),
        );
    }
    let mut row_items = vec![nodes::row(6, left_items)];
    if !actions.is_empty() {
        row_items.push(nodes::row(4, actions));
    }
    nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            align: Some(Align::Center),
            justify: Some(Justify::Between),
            padding_x: Some(8),
            padding_y: Some(4),
            gap: Some(6),
            ..NodeStyle::default()
        },
        row_items,
    )
}

fn state_meta(status: &ComputeStatus) -> (&'static str, UiTone, &'static str) {
    match status.state {
        ComputeState::Awake => ("Container · Awake", UiTone::Success, "cpu"),
        ComputeState::Waking => ("Container · Waking", UiTone::Accent, "cpu"),
        ComputeState::Sleeping => ("Container · Sleeping", UiTone::Muted, "cpu"),
        ComputeState::IsolateOnly => ("Isolate", UiTone::Muted, "zap"),
        ComputeState::None => ("Local", UiTone::Muted, "laptop"),
    }
}
