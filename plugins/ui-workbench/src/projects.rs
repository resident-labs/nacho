use std::collections::BTreeMap;

use nacho_contracts::projects::{
    GetSessionProjectReq, GitDiffRes, GitStatusRes, ListProjectsRes, LocalFileEntry,
    LocalFsListRes, LocalFsReadRes, ProjectInfo, SessionProjectRes,
};
use nacho_contracts::services;
use nacho_contracts::workspace::{SnapshotReq, SnapshotRes};
use serde_json::{Value, json};

use crate::host::{Host, call_json};

#[derive(Debug, Clone, Default)]
pub(crate) struct ProjectView {
    pub active: Option<ProjectInfo>,
}

pub(crate) async fn load<H: Host>(host: &H, session_id: Option<&str>) -> ProjectView {
    let active = match session_id {
        Some(session_id) => session_project(host, session_id).await,
        None => list_active(host).await.active,
    };
    ProjectView { active }
}

async fn session_project<H: Host>(host: &H, session_id: &str) -> Option<ProjectInfo> {
    let request = GetSessionProjectReq {
        session_id: session_id.to_owned(),
        explicit_only: false,
    };
    call_json::<_, _, SessionProjectRes>(host, services::PROJECTS, "get_session_project", &request)
        .await
        .ok()
        .and_then(|response| response.project)
}

async fn list_active<H: Host>(host: &H) -> ProjectView {
    let Ok(list) = call_json::<_, _, ListProjectsRes>(
        host,
        services::PROJECTS,
        "list",
        &Value::Null,
    )
    .await
    else {
        return ProjectView::default();
    };
    let active = list
        .active_project_id
        .as_deref()
        .and_then(|id| list.projects.iter().find(|project| project.id == id))
        .or_else(|| list.projects.first())
        .cloned();
    ProjectView { active }
}

pub(crate) async fn git_status<H: Host>(host: &H, project: &ProjectInfo) -> GitStatusRes {
    let request = json!({ "project_id": &project.id });
    call_json::<_, _, GitStatusRes>(host, services::PROJECTS, "git_status", &request)
        .await
        .unwrap_or_default()
}

pub(crate) async fn git_diff<H: Host>(
    host: &H,
    project: &ProjectInfo,
    path: &str,
) -> GitDiffRes {
    let request = json!({ "project_id": &project.id, "path": path });
    call_json::<_, _, GitDiffRes>(host, services::PROJECTS, "git_diff", &request)
        .await
        .unwrap_or_default()
}

pub(crate) async fn list_files<H: Host>(
    host: &H,
    project: &ProjectInfo,
) -> Vec<LocalFileEntry> {
    let request = json!({ "project_id": &project.id });
    call_json::<_, _, LocalFsListRes>(host, services::PROJECTS, "list_files", &request)
        .await
        .map_or_else(|_| Vec::new(), |response| response.entries)
}

pub(crate) async fn read_file<H: Host>(
    host: &H,
    project: &ProjectInfo,
    path: &str,
) -> Option<String> {
    let request = json!({ "project_id": &project.id, "path": path });
    call_json::<_, _, LocalFsReadRes>(host, services::PROJECTS, "read_file", &request)
        .await
        .ok()
        .map(|response| response.content)
}

pub(crate) async fn snapshot<H: Host>(
    host: &H,
    session_id: Option<&str>,
) -> BTreeMap<String, String> {
    let Some(session_id) = session_id else {
        return BTreeMap::new();
    };
    let request = SnapshotReq {
        session_id: session_id.to_owned(),
    };
    call_json::<_, _, SnapshotRes>(host, services::WORKSPACE, "snapshot", &request)
        .await
        .map_or_else(|_| BTreeMap::new(), |response| response.files)
}