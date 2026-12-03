#[cfg(unix)]
mod discover;
#[cfg(unix)]
mod header;
#[cfg(all(test, unix))]
mod tests;

use std::sync::Mutex;

use nacho_contracts::agent::{SystemPromptPayload, SystemPromptSection};
#[cfg(unix)]
use nacho_contracts::projects::{GetSessionProjectReq, ListSessionProjectsRes, SessionProjectRes};
use nacho_contracts::{services, topics};
use nacho_kernel::{
    BoxFuture, Context, InterceptOutcome, KernelError, Manifest, Payload, PluginInstance,
};

const ID: &str = "nacho.skills";
const PRIORITY: i32 = 25;

#[derive(Default)]
pub struct SkillsNativePlugin {
    context: Mutex<Option<Context>>,
}

impl PluginInstance for SkillsNativePlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: ID.to_owned(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            provides: Vec::new(),
            requires: vec![services::PROJECTS.to_owned()],
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            ctx.intercept(topics::AGENT_SYSTEM_PROMPT, PRIORITY)?;
            *self.context.lock().unwrap_or_else(|e| e.into_inner()) = Some(ctx);
            Ok(())
        })
    }

    fn unmount<'a>(&'a self) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            self.context
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            Ok(())
        })
    }

    fn on_intercept<'a>(
        &'a self,
        topic: &'a str,
        data: Payload,
    ) -> BoxFuture<'a, Result<InterceptOutcome, KernelError>> {
        Box::pin(async move {
            if topic != topics::AGENT_SYSTEM_PROMPT {
                return Ok(InterceptOutcome::Pass(data));
            }
            let mut prompt: SystemPromptPayload = data.parse_json()?;
            let ctx = self
                .context
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            if let Some(ctx) = ctx
                && let Some(content) = project_skills(ctx, prompt.session_id.clone()).await
            {
                prompt.sections.push(SystemPromptSection {
                    id: ID.to_owned(),
                    priority: PRIORITY,
                    content,
                });
                return Ok(InterceptOutcome::Pass(Payload::json(&prompt)?));
            }
            Ok(InterceptOutcome::Pass(data))
        })
    }
}

#[cfg(unix)]
async fn project_skills(ctx: Context, session_id: String) -> Option<String> {
    let assignments: ListSessionProjectsRes = ctx
        .call_service(
            services::PROJECTS,
            "list_session_projects",
            Payload::empty(),
        )
        .await
        .ok()?
        .parse_json()
        .ok()?;
    let bound = assignments.assignments.get(&session_id)?;
    let request = Payload::json(&GetSessionProjectReq { session_id }).ok()?;
    let response: SessionProjectRes = ctx
        .call_service(services::PROJECTS, "get_session_project", request)
        .await
        .ok()?
        .parse_json()
        .ok()?;
    let project = response.project.filter(|project| &project.id == bound)?;
    discover::section(&project.root_path)
}

#[cfg(not(unix))]
async fn project_skills(_ctx: Context, _session_id: String) -> Option<String> {
    None
}
