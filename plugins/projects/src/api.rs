use std::collections::BTreeMap;

use nacho_contracts::agent::{SystemPromptPayload, SystemPromptSection};
use nacho_contracts::projects::{
    AddProjectReq, GetSessionProjectReq, GitDiffReq, GitDiffRes, GitStatusReq, GitStatusRes,
    ListProjectsRes, ListSessionProjectsRes, LocalFsListReq, LocalFsListRes, LocalFsReadReq,
    LocalFsReadRes, ProjectInfo, ProjectSessionReq, SelectProjectReq, SessionProjectRes,
    SetSessionRootReq,
};
use nacho_contracts::providers::DetectEnvRes;
use nacho_contracts::runtime::{GetThreadSandboxReq, ThreadSandboxRes};
use nacho_contracts::services;
use nacho_contracts::topics;
use nacho_contracts::ui::{UiActionReq, UiActionRes};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::host::{Host, HostError, call_json, decode, encode};
use crate::paths;
use crate::store::{self, StoredProject};

pub(crate) async fn mount<H: Host>(host: &H) -> Result<(), HostError> {
    let _ = ensure_initial(host).await;
    Ok(())
}

pub(crate) async fn intercept_system_prompt<H: Host>(
    host: &H,
    input: Value,
) -> Result<Value, HostError> {
    let Ok(mut payload) = decode::<SystemPromptPayload>(input.clone()) else {
        return Ok(input);
    };
    let Some(project) = resolve_session_project_raw(host, &payload.session_id).await? else {
        return Ok(input);
    };
    let content = match session_remote_sandbox(host, &payload.session_id).await {
        Some(sandbox_id) => format!(
            "Active project: {} (remote sandbox `{sandbox_id}`, workspace at /workspace; use relative paths or /workspace).",
            project.name
        ),
        None => format!("Active project: {} at {}.", project.name, project.root_path),
    };
    payload.sections.push(SystemPromptSection {
        id: "nacho.projects".to_owned(),
        priority: 10,
        content,
    });
    encode(&payload)
}

async fn session_remote_sandbox<H: Host>(host: &H, session_id: &str) -> Option<String> {
    if session_id.trim().is_empty() {
        return None;
    }
    let req = GetThreadSandboxReq {
        session_id: session_id.to_owned(),
    };
    let res: ThreadSandboxRes =
        call_json(host, services::RUNTIMES, "get_thread_sandbox", &req)
            .await
            .ok()?;
    res.runtime_id.and_then(|id| {
        let trimmed = id.trim();
        if trimmed.is_empty() || trimmed == "local" {
            None
        } else {
            Some(trimmed.to_owned())
        }
    })
}

async fn resolve_session_project_raw<H: Host>(
    host: &H,
    session_id: &str,
) -> Result<Option<StoredProject>, HostError> {
    let mut project = resolve_project(host, None, Some(session_id)).await?;
    if let Some(root_override) = store::session_root(host, session_id).await? {
        if let Some(ref mut item) = project {
            item.root_path = root_override;
        } else {
            project = Some(StoredProject {
                id: format!("wt-{session_id}"),
                name: paths::project_name(&root_override),
                root_path: root_override,
            });
        }
    }
    Ok(project)
}

pub(crate) async fn dispatch<H: Host>(
    host: &H,
    service: &str,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    if service != services::PROJECTS {
        return Err(unknown(service, method));
    }
    match method {
        "list" => list_projects(host).await,
        "add" => add_project(host, decode(input)?).await,
        "select" => select_project(host, decode(input)?).await,
        "remove" => remove_project(host, decode(input)?).await,
        "bind_session" => bind_session(host, decode(input)?).await,
        "set_session_root" => set_session_root(host, decode(input)?).await,
        "get_session_project" => get_session_project(host, decode(input)?).await,
        "list_session_projects" => list_session_projects(host).await,
        "git_status" => git_status(host, decode(input)?).await,
        "git_diff" => git_diff(host, decode(input)?).await,
        "list_files" => list_files(host, decode(input)?).await,
        "read_file" => read_file(host, decode(input)?).await,
        "ui_action" => ui_action(host, decode(input)?).await,
        _ => Err(unknown(service, method)),
    }
}

#[derive(Debug, Deserialize, Default)]
struct ProjectTarget {
    #[serde(default)]
    project_id: Option<String>,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    path: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ReadFileInput {
    #[serde(default)]
    project_id: Option<String>,
    #[serde(default)]
    session_id: Option<String>,
    path: String,
}

#[derive(Debug, Deserialize, Default)]
struct SelectPayload {
    #[serde(default, alias = "id")]
    project_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct AddPayload {
    path: String,
    #[serde(default)]
    name: Option<String>,
}

async fn list_projects<H: Host>(host: &H) -> Result<Value, HostError> {
    let mut projects = store::load_projects(host).await?;
    if projects.is_empty() {
        let _ = ensure_initial(host).await;
        projects = store::load_projects(host).await?;
    }
    let mut infos = Vec::with_capacity(projects.len());
    for project in &projects {
        infos.push(enrich(host, project).await);
    }
    encode(&ListProjectsRes {
        projects: infos,
        active_project_id: store::active_id(host).await?,
    })
}

async fn add_project<H: Host>(host: &H, request: AddProjectReq) -> Result<Value, HostError> {
    let root = paths::normalize_path(&request.path);
    if root.is_empty() {
        return Err(HostError::new("invalid_path", "project path is empty"));
    }
    let mut projects = store::load_projects(host).await?;
    let project = match projects.iter().find(|item| item.root_path == root) {
        Some(existing) => existing.clone(),
        None => {
            let created = StoredProject {
                id: paths::unique_id(&projects, &root),
                name: request
                    .name
                    .filter(|name| !name.trim().is_empty())
                    .unwrap_or_else(|| paths::project_name(&root)),
                root_path: root,
            };
            projects.push(created.clone());
            store::save_projects(host, &projects).await?;
            created
        }
    };
    store::set_active(host, Some(&project.id)).await?;
    emit_ui(host, "add_project", Some(&project.id)).await;
    encode(&enrich(host, &project).await)
}

async fn select_project<H: Host>(host: &H, request: SelectProjectReq) -> Result<Value, HostError> {
    let projects = store::load_projects(host).await?;
    let Some(project) = find_project(&projects, &request.project_id) else {
        return Err(not_found(&request.project_id));
    };
    store::set_active(host, Some(&project.id)).await?;
    emit_ui(host, "select_project", Some(&project.id)).await;
    Ok(Value::Null)
}

async fn remove_project<H: Host>(host: &H, request: SelectProjectReq) -> Result<Value, HostError> {
    let mut projects = store::load_projects(host).await?;
    let before = projects.len();
    projects.retain(|project| project.id != request.project_id);
    if projects.len() == before {
        return Err(not_found(&request.project_id));
    }
    store::save_projects(host, &projects).await?;
    if store::active_id(host).await?.as_deref() == Some(request.project_id.as_str()) {
        store::set_active(host, None).await?;
    }
    remove_project_bindings(host, &request.project_id).await?;
    emit_ui(host, "remove_project", Some(&request.project_id)).await;
    Ok(Value::Null)
}

async fn remove_project_bindings<H: Host>(host: &H, project_id: &str) -> Result<(), HostError> {
    for (session_id, assigned) in store::bindings(host).await? {
        if assigned == project_id {
            store::remove_binding(host, &session_id).await?;
        }
    }
    Ok(())
}

async fn bind_session<H: Host>(host: &H, request: ProjectSessionReq) -> Result<Value, HostError> {
    let projects = store::load_projects(host).await?;
    if find_project(&projects, &request.project_id).is_none() {
        return Err(not_found(&request.project_id));
    }
    store::bind_session(host, &request.session_id, &request.project_id).await?;
    emit_ui(host, "bind_session", Some(&request.project_id)).await;
    Ok(Value::Null)
}

async fn set_session_root<H: Host>(
    host: &H,
    request: SetSessionRootReq,
) -> Result<Value, HostError> {
    store::set_session_root(host, &request.session_id, request.root_path.as_deref()).await?;
    emit_ui(host, "set_session_root", Some(&request.session_id)).await;
    Ok(Value::Null)
}

async fn get_session_project<H: Host>(
    host: &H,
    request: GetSessionProjectReq,
) -> Result<Value, HostError> {
    let mut project = resolve_project(host, None, Some(&request.session_id)).await?;
    if let Some(root_override) = store::session_root(host, &request.session_id).await? {
        if let Some(ref mut item) = project {
            item.root_path = root_override;
        } else {
            project = Some(StoredProject {
                id: format!("wt-{}", request.session_id),
                name: paths::project_name(&root_override),
                root_path: root_override,
            });
        }
    }
    let info = match project {
        Some(value) => Some(enrich(host, &value).await),
        None => None,
    };
    encode(&SessionProjectRes {
        session_id: request.session_id,
        project: info,
    })
}

async fn list_session_projects<H: Host>(host: &H) -> Result<Value, HostError> {
    let projects = store::load_projects(host).await?;
    let mut assignments = BTreeMap::new();
    for (session_id, project_id) in store::bindings(host).await? {
        if find_project(&projects, &project_id).is_some() {
            assignments.insert(session_id, project_id);
        }
    }
    encode(&ListSessionProjectsRes { assignments })
}

async fn git_status<H: Host>(host: &H, input: ProjectTarget) -> Result<Value, HostError> {
    let project = resolve_project(
        host,
        input.project_id.as_deref(),
        input.session_id.as_deref(),
    )
    .await?;
    let Some(project) = project else {
        return encode(&GitStatusRes::default());
    };
    let request = GitStatusReq {
        root: project.root_path,
    };
    match call_json::<_, _, GitStatusRes>(host, services::GIT_LOCAL, "status", &request).await {
        Ok(status) => encode(&status),
        Err(_) => encode(&GitStatusRes::default()),
    }
}

async fn git_diff<H: Host>(host: &H, input: ProjectTarget) -> Result<Value, HostError> {
    let project = resolve_project(
        host,
        input.project_id.as_deref(),
        input.session_id.as_deref(),
    )
    .await?;
    let Some(project) = project else {
        return encode(&GitDiffRes::default());
    };
    let request = GitDiffReq {
        root: project.root_path,
        path: input.path,
    };
    match call_json::<_, _, GitDiffRes>(host, services::GIT_LOCAL, "diff", &request).await {
        Ok(diff) => encode(&diff),
        Err(_) => encode(&GitDiffRes::default()),
    }
}

async fn list_files<H: Host>(host: &H, input: ProjectTarget) -> Result<Value, HostError> {
    let project = resolve_project(
        host,
        input.project_id.as_deref(),
        input.session_id.as_deref(),
    )
    .await?
    .ok_or_else(|| HostError::new("no_project", "no project is available"))?;
    let request = LocalFsListReq {
        root: project.root_path,
        path: input.path.unwrap_or_default(),
        limit: None,
    };
    let response: LocalFsListRes = call_json(host, services::FS_LOCAL, "list", &request).await?;
    encode(&response)
}

async fn read_file<H: Host>(host: &H, input: ReadFileInput) -> Result<Value, HostError> {
    let project = resolve_project(
        host,
        input.project_id.as_deref(),
        input.session_id.as_deref(),
    )
    .await?
    .ok_or_else(|| HostError::new("no_project", "no project is available"))?;
    let request = LocalFsReadReq {
        root: project.root_path,
        path: input.path,
        start_line: None,
        end_line: None,
        full: false,
    };
    let response: LocalFsReadRes = call_json(host, services::FS_LOCAL, "read", &request).await?;
    encode(&response)
}

async fn ui_action<H: Host>(host: &H, request: UiActionReq) -> Result<Value, HostError> {
    let result = match request.action_id.as_str() {
        "select_project" => ui_select(host, request.payload).await?,
        "add_project" => ui_add(host, request.payload).await?,
        "remove_project" => ui_remove(host, request.payload).await?,
        other => ui_failure(format!("unsupported project action {other}")),
    };
    encode(&result)
}

async fn ui_select<H: Host>(host: &H, payload: Value) -> Result<UiActionRes, HostError> {
    let request: SelectPayload = match decode(payload) {
        Ok(value) => value,
        Err(_) => return Ok(ui_failure("invalid select_project payload")),
    };
    let Some(project_id) = request.project_id else {
        return Ok(ui_failure("select_project requires project_id"));
    };
    match select_project(
        host,
        SelectProjectReq {
            project_id: project_id.clone(),
        },
    )
    .await
    {
        Ok(_) => Ok(ui_success(
            "Project selected",
            json!({"project_id": project_id}),
        )),
        Err(error) => Ok(ui_failure(error.message)),
    }
}

async fn ui_add<H: Host>(host: &H, payload: Value) -> Result<UiActionRes, HostError> {
    let request: AddPayload = match decode(payload) {
        Ok(value) => value,
        Err(_) => return Ok(ui_failure("add_project requires a path")),
    };
    match add_project(
        host,
        AddProjectReq {
            path: request.path,
            name: request.name,
        },
    )
    .await
    {
        Ok(info) => Ok(ui_success("Project added", info)),
        Err(error) => Ok(ui_failure(error.message)),
    }
}

async fn ui_remove<H: Host>(host: &H, payload: Value) -> Result<UiActionRes, HostError> {
    let request: SelectPayload = match decode(payload) {
        Ok(value) => value,
        Err(_) => return Ok(ui_failure("invalid remove_project payload")),
    };
    let Some(project_id) = request.project_id else {
        return Ok(ui_failure("remove_project requires project_id"));
    };
    match remove_project(
        host,
        SelectProjectReq {
            project_id: project_id.clone(),
        },
    )
    .await
    {
        Ok(_) => Ok(ui_success(
            "Project removed",
            json!({"project_id": project_id}),
        )),
        Err(error) => Ok(ui_failure(error.message)),
    }
}

fn ui_success(message: impl Into<String>, data: Value) -> UiActionRes {
    UiActionRes {
        ok: true,
        message: Some(message.into()),
        data,
    }
}

fn ui_failure(message: impl Into<String>) -> UiActionRes {
    UiActionRes {
        ok: false,
        message: Some(message.into()),
        data: Value::Null,
    }
}

async fn ensure_initial<H: Host>(host: &H) -> Result<(), HostError> {
    let projects = store::load_projects(host).await?;
    if !projects.is_empty() {
        return Ok(());
    }
    let Some(cwd) = detect_cwd(host).await else {
        return Ok(());
    };
    let root = paths::normalize_path(&cwd);
    if root.is_empty() {
        return Ok(());
    }
    let project = StoredProject {
        id: paths::unique_id(&projects, &root),
        name: paths::project_name(&root),
        root_path: root,
    };
    store::save_projects(host, std::slice::from_ref(&project)).await?;
    store::set_active(host, Some(&project.id)).await?;
    emit_ui(host, "initial_project", Some(&project.id)).await;
    Ok(())
}

async fn detect_cwd<H: Host>(host: &H) -> Option<String> {
    let response: DetectEnvRes = call_json(host, services::ENV, "detect_providers", &Value::Null)
        .await
        .ok()?;
    response.cwd.filter(|value| !value.trim().is_empty())
}

async fn enrich<H: Host>(host: &H, project: &StoredProject) -> ProjectInfo {
    let request = GitStatusReq {
        root: project.root_path.clone(),
    };
    let status: Option<GitStatusRes> = call_json(host, services::GIT_LOCAL, "status", &request)
        .await
        .ok();
    let git_branch = status.as_ref().and_then(|value| value.branch.clone());
    let changed_count = status.map(|value| value.files.len() as u32).unwrap_or(0);
    ProjectInfo {
        id: project.id.clone(),
        name: project.name.clone(),
        root_path: project.root_path.clone(),
        git_branch,
        changed_count,
    }
}

async fn resolve_project<H: Host>(
    host: &H,
    project_id: Option<&str>,
    session_id: Option<&str>,
) -> Result<Option<StoredProject>, HostError> {
    let projects = store::load_projects(host).await?;
    if let Some(id) = project_id {
        return Ok(find_project(&projects, id));
    }
    if let Some(session_id) = session_id
        && let Some(bound) = store::session_binding(host, session_id).await?
        && let Some(project) = find_project(&projects, &bound)
    {
        return Ok(Some(project));
    }
    let active = store::active_id(host).await?;
    Ok(active.and_then(|id| find_project(&projects, &id)))
}

fn find_project(projects: &[StoredProject], project_id: &str) -> Option<StoredProject> {
    projects
        .iter()
        .find(|project| project.id == project_id)
        .cloned()
}

fn not_found(project_id: &str) -> HostError {
    HostError::new(
        "project_not_found",
        format!("no project registered for {project_id}"),
    )
}

async fn emit_ui<H: Host>(host: &H, action: &str, project_id: Option<&str>) {
    let payload = json!({
        "area": "projects",
        "action": action,
        "project_id": project_id
    });
    let _ = host.emit(topics::UI_UPDATED, payload).await;
}

fn unknown(service: &str, method: &str) -> HostError {
    HostError::new(
        "unknown_method",
        format!("unsupported call {service}.{method}"),
    )
}
