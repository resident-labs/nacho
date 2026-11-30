use nacho_contracts::agent::{SystemPromptPayload, SystemPromptSection};
use nacho_contracts::projects::ProjectInfo;
use serde_json::Value;

use crate::api;
use crate::host::{Host, HostError, decode, encode};
use crate::manifest::ID;

pub(crate) const PRIORITY: i32 = 10;

pub(crate) async fn on_intercept<H: Host>(host: &H, data: Value) -> Result<Value, HostError> {
    let mut payload: SystemPromptPayload = decode(data)?;
    let Some(project) = api::session_project_info(host, &payload.session_id).await? else {
        return encode(&payload);
    };
    payload.sections.push(SystemPromptSection {
        plugin_id: ID.to_owned(),
        text: format_project(&project),
    });
    encode(&payload)
}

fn format_project(project: &ProjectInfo) -> String {
    let mut text = format!("Active project: {} at {}.", project.name, project.root_path);
    if let Some(branch) = &project.git_branch {
        text.push_str(&format!(" Git branch: {branch}."));
    }
    if project.changed_count > 0 {
        text.push_str(&format!(" {} files changed.", project.changed_count));
    }
    text
}
