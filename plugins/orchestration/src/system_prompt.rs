use nacho_contracts::agent::{SystemPromptPayload, SystemPromptSection};
use serde_json::Value;

use crate::host::{HostError, decode, encode};
use crate::manifest::ID;

pub(crate) const PRIORITY: i32 = 20;

const HINT: &str = "Orchestration: use delegate_task (with role and async/wait mode) to spawn \
                    isolated subagents, task_status/task_cancel to manage them, and launch_thread, \
                    list_threads, read_thread, send_to_thread, and wait_thread to coordinate across \
                    top-level threads.";

pub(crate) fn on_intercept(data: Value) -> Result<Value, HostError> {
    let mut payload: SystemPromptPayload = decode(data)?;
    payload.sections.push(SystemPromptSection {
        plugin_id: ID.to_owned(),
        text: HINT.to_owned(),
    });
    encode(&payload)
}
