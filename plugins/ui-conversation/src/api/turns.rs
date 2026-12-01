use nacho_contracts::agent::{ResumeReq, RunTurnReq, SteerReq, SteerRes, TurnRes};
use nacho_contracts::file_store::AttachmentRef;
use nacho_contracts::llm::ImageAttachment;
use nacho_contracts::runtime::SetThreadRuntimeReq;
use nacho_contracts::services;
use nacho_contracts::session::{CreateSessionReq, ForkSessionReq, ListSessionsRes, SessionMeta};
use nacho_contracts::tools::{CancelTurnReq, TurnStatusReq, TurnStatusRes};
use nacho_contracts::ui::UiActionRes;
use serde_json::{Value, json};

use crate::host::{Host, HostError, call_json, encode};
use crate::nodes::hash_id;
use crate::projects;
use crate::providers;
use crate::runtime;
use crate::state::{self, StudioState};

use super::attachments;
use super::commands::{self, SlashOutcome};
use super::{done, failed, failure, field, update};

pub(super) async fn send_prompt<H: Host>(host: &H, payload: &Value) -> Result<UiActionRes, HostError> {
    let prompt = prompt_text(payload).unwrap_or_default();
    let images = prompt_images(payload);
    let files = attachments::prompt_attachments(payload);
    if prompt.is_empty() && images.is_empty() && files.is_empty() {
        return Ok(failed("empty prompt".to_owned()));
    }
    run_prompt(host, &prompt, images, files).await
}

pub(super) async fn quick_prompt<H: Host>(host: &H, payload: &Value) -> Result<UiActionRes, HostError> {
    let Some(prompt) = state::payload_string(payload, "prompt") else {
        return Ok(failed("missing prompt".to_owned()));
    };
    run_prompt(host, &prompt, Vec::new(), Vec::new()).await
}

fn prompt_images(payload: &Value) -> Vec<ImageAttachment> {
    payload
        .get("images")
        .and_then(|value| serde_json::from_value::<Vec<ImageAttachment>>(value.clone()).ok())
        .unwrap_or_default()
}

fn prompt_text(payload: &Value) -> Option<String> {
    let text = field(payload, "prompt")
        .or_else(|| state::payload_string(payload, "text"))
        .or_else(|| state::payload_string(payload, "prompt"))?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

async fn run_prompt<H: Host>(
    host: &H,
    prompt: &str,
    mut images: Vec<ImageAttachment>,
    files: Vec<AttachmentRef>,
) -> Result<UiActionRes, HostError> {
    let resolved = providers::resolve(host).await;
    if !resolved.ready {
        return needs_provider(host).await;
    }
    let mut studio = state::load(host).await?;
    if !images.is_empty() && !resolved.supports_vision {
        let model = providers::split_model_display(&resolved.config.model).0;
        let msg = format!(
            "Model {model} does not support image attachments. Switch to a vision-capable model or remove the images."
        );
        return report_prompt_error(host, &mut studio, msg).await;
    }
    if let Some(session_id) = studio.selected_session_id.clone()
        && is_turn_running(host, &session_id).await
    {
        let (suffix, extra_images) =
            attachments::prepare(host, &session_id, &files, resolved.supports_vision).await;
        images.extend(extra_images);
        let combined = attachments::append_suffix(prompt, &suffix);
        return steer_running_turn(host, &mut studio, session_id, &combined, images).await;
    }
    let seed = title_seed(prompt, &images, &files);
    let session_id = prepare_session(host, &mut studio, &seed).await?;
    let effective_prompt = match commands::run(host, &session_id, prompt).await {
        SlashOutcome::Send(text) => text,
        SlashOutcome::Failed(message) => {
            return report_prompt_error(host, &mut studio, message).await;
        }
        SlashOutcome::Handled(banner) => {
            return finish_handled_command(host, &mut studio, session_id, banner).await;
        }
    };
    let (suffix, extra_images) =
        attachments::prepare(host, &session_id, &files, resolved.supports_vision).await;
    images.extend(extra_images);
    let final_prompt = attachments::append_suffix(&effective_prompt, &suffix);
    studio.status_banner = None;
    state::save(host, &studio).await?;
    state::emit_updated(host).await?;
    let request = RunTurnReq {
        session_id,
        prompt: final_prompt,
        images,
        model_config: resolved.config,
        max_steps: 200,
        step_budget: None,
        supports_vision: Some(resolved.supports_vision),
        context_window: resolved.context_window,
    };
    finish_turn_dispatch(host, &mut studio, &request).await
}

fn title_seed(prompt: &str, images: &[ImageAttachment], files: &[AttachmentRef]) -> String {
    if !prompt.is_empty() {
        return prompt.to_owned();
    }
    if let Some(img) = images.first() {
        return format!("Image: {}", img.name);
    }
    files
        .first()
        .map(|file| format!("File: {}", file.name))
        .unwrap_or_else(|| "Image".to_owned())
}

async fn finish_turn_dispatch<H: Host>(
    host: &H,
    studio: &mut StudioState,
    request: &RunTurnReq,
) -> Result<UiActionRes, HostError> {
    let response = dispatch_turn(host, request).await?;
    if !response.ok {
        studio.status_banner = response.message.clone();
        state::save(host, studio).await?;
    }
    state::emit_updated(host).await?;
    Ok(response)
}

async fn is_turn_running<H: Host>(host: &H, session_id: &str) -> bool {
    let req = TurnStatusReq {
        session_id: session_id.to_owned(),
    };
    let status = match call_json::<_, _, TurnStatusRes>(host, services::RUNTIMES, "turn_status", &req).await {
        Err(error) if runtime::unavailable(&error) => {
            call_json::<_, _, TurnStatusRes>(host, services::LOOP, "turn_status", &req).await
        }
        other => other,
    };
    status.is_ok_and(|status| status.running)
}

async fn steer_running_turn<H: Host>(
    host: &H,
    studio: &mut StudioState,
    session_id: String,
    prompt: &str,
    images: Vec<ImageAttachment>,
) -> Result<UiActionRes, HostError> {
    let req = SteerReq {
        session_id: session_id.clone(),
        content: prompt.to_owned(),
        images,
        visible: true,
    };
    let result = match call_json::<_, _, SteerRes>(host, services::RUNTIMES, "steer", &req).await {
        Err(error) if runtime::unavailable(&error) => {
            call_json::<_, _, SteerRes>(host, services::LOOP, "steer", &req).await
        }
        other => other,
    };
    let response = match result {
        Ok(res) => done(json!({ "session_id": session_id, "queued": res.queued })),
        Err(error) => failure(error),
    };
    studio.status_banner = if response.ok {
        None
    } else {
        response.message.clone()
    };
    state::save(host, studio).await?;
    state::emit_updated(host).await?;
    Ok(response)
}

async fn prepare_session<H: Host>(
    host: &H,
    studio: &mut StudioState,
    prompt: &str,
) -> Result<String, HostError> {
    let created = studio.selected_session_id.is_none();
    let session_id = ensure_session(host, studio, prompt).await?;
    if created {
        bind_project(host, &session_id).await;
        bind_runtime(host, &session_id).await;
    }
    Ok(session_id)
}

async fn report_prompt_error<H: Host>(
    host: &H,
    studio: &mut StudioState,
    message: String,
) -> Result<UiActionRes, HostError> {
    studio.status_banner = Some(message.clone());
    state::save(host, studio).await?;
    state::emit_updated(host).await?;
    Ok(failed(message))
}

async fn finish_handled_command<H: Host>(
    host: &H,
    studio: &mut StudioState,
    session_id: String,
    banner: Option<String>,
) -> Result<UiActionRes, HostError> {
    studio.status_banner = banner;
    state::save(host, studio).await?;
    state::emit_updated(host).await?;
    Ok(done(json!({ "session_id": session_id })))
}

async fn needs_provider<H: Host>(host: &H) -> Result<UiActionRes, HostError> {
    update(host, |studio| {
        studio.status_banner = Some("Connect a model provider first to run threads.".to_owned());
        studio.active_view = "settings".to_owned();
    })
    .await?;
    Ok(failed("connect a model provider first".to_owned()))
}

async fn dispatch_turn<H: Host>(host: &H, request: &RunTurnReq) -> Result<UiActionRes, HostError> {
    match call_json::<_, _, TurnRes>(host, services::RUNTIMES, "run_turn", request).await {
        Ok(turn) => Ok(done(encode(&turn)?)),
        Err(error) if runtime::unavailable(&error) => {
            let turn: TurnRes = call_json(host, services::LOOP, "run_turn", request).await?;
            Ok(done(encode(&turn)?))
        }
        Err(error) => Ok(failure(error)),
    }
}

pub(super) async fn resume<H: Host>(host: &H) -> Result<UiActionRes, HostError> {
    let studio = state::load(host).await?;
    let Some(session_id) = studio.selected_session_id.clone() else {
        return Ok(failed("no session selected".to_owned()));
    };
    let request = ResumeReq {
        session_id,
        step_budget: None,
    };
    let response = dispatch_resume(host, &request).await?;
    state::emit_updated(host).await?;
    Ok(response)
}

async fn dispatch_resume<H: Host>(host: &H, request: &ResumeReq) -> Result<UiActionRes, HostError> {
    match call_json::<_, _, TurnRes>(host, services::RUNTIMES, "resume", request).await {
        Ok(turn) => Ok(done(encode(&turn)?)),
        Err(error) if runtime::unavailable(&error) => {
            let turn: TurnRes = call_json(host, services::LOOP, "resume", request).await?;
            Ok(done(encode(&turn)?))
        }
        Err(error) => Ok(failure(error)),
    }
}

pub(super) async fn stop_turn<H: Host>(host: &H) -> Result<UiActionRes, HostError> {
    let studio = state::load(host).await?;
    let Some(session_id) = studio.selected_session_id.clone() else {
        return Ok(failed("no session selected".to_owned()));
    };
    let request = CancelTurnReq { session_id };
    if let Err(error) =
        call_json::<_, _, Value>(host, services::RUNTIMES, "cancel_turn", &request).await
        && runtime::unavailable(&error)
    {
        let _ = call_json::<_, _, Value>(host, services::LOOP, "cancel_turn", &request).await;
    }
    state::emit_updated(host).await?;
    Ok(done(Value::Null))
}

pub(super) async fn fork_session<H: Host>(host: &H, payload: &Value) -> Result<UiActionRes, HostError> {
    let mut studio = state::load(host).await?;
    let Some(source) = studio.selected_session_id.clone() else {
        return Ok(failed("no session selected".to_owned()));
    };
    let sessions = sessions(host).await;
    let title = sessions
        .iter()
        .find(|session| session.id == source)
        .map_or_else(|| "Thread".to_owned(), |session| session.title.clone());
    let up_to_seq = payload.get("up_to_seq").and_then(Value::as_u64);
    let id = hash_id("fork", &format!("{source}:{}:{up_to_seq:?}", sessions.len()));
    let request = ForkSessionReq {
        source_session_id: source,
        new_session_id: id.clone(),
        title: format!("Fork of {title}"),
        up_to_seq,
    };
    let _: SessionMeta = call_json(host, services::SESSION, "fork_session", &request).await?;
    studio.selected_session_id = Some(id.clone());
    studio.active_view = state::CHAT.to_owned();
    state::save(host, &studio).await?;
    state::emit_updated(host).await?;
    Ok(done(json!({ "session_id": id })))
}

pub(super) async fn open_file<H: Host>(host: &H, payload: &Value) -> Result<UiActionRes, HostError> {
    let Some(path) = state::payload_string(payload, "path") else {
        return Ok(failed("missing path".to_owned()));
    };
    update(host, |studio| {
        studio.selected_file = Some(path.clone());
        studio.drawer = "files".to_owned();
        studio.active_view = state::CHAT.to_owned();
    })
    .await?;
    Ok(done(json!({ "path": path })))
}


async fn ensure_session<H: Host>(
    host: &H,
    studio: &mut StudioState,
    prompt: &str,
) -> Result<String, HostError> {
    if let Some(id) = studio.selected_session_id.clone() {
        return Ok(id);
    }
    let sessions = sessions(host).await;
    let id = hash_id("thread", &format!("turn:{}:{prompt}", sessions.len()));
    let request = CreateSessionReq {
        id: id.clone(),
        title: title_from(prompt),
    };
    let _: SessionMeta = call_json(host, services::SESSION, "create_session", &request).await?;
    studio.selected_session_id = Some(id.clone());
    Ok(id)
}

fn title_from(prompt: &str) -> String {
    let single: String = prompt.split_whitespace().collect::<Vec<&str>>().join(" ");
    let title: String = single.chars().take(40).collect();
    if title.is_empty() {
        "New Thread".to_owned()
    } else {
        title
    }
}

async fn sessions<H: Host>(host: &H) -> Vec<SessionMeta> {
    call_json::<_, _, ListSessionsRes>(host, services::SESSION, "list_sessions", &Value::Null)
        .await
        .map_or_else(|_| Vec::new(), |response| response.sessions)
}

async fn bind_project<H: Host>(host: &H, session_id: &str) {
    let Some(project) = projects::load(host).await.active else {
        return;
    };
    let request = json!({ "session_id": session_id, "project_id": project.id });
    let _ = call_json::<_, _, Value>(host, services::PROJECTS, "bind_session", &request).await;
}

async fn bind_runtime<H: Host>(host: &H, session_id: &str) {
    let target = runtime::list(host).await.default_runtime_id;
    if target.is_empty() {
        return;
    }
    let request = SetThreadRuntimeReq {
        session_id: session_id.to_owned(),
        runtime_id: target,
    };
    let _ = call_json::<_, _, Value>(host, services::RUNTIMES, "set_thread_runtime", &request).await;
}

