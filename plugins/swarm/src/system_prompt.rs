use nacho_contracts::agent::{SystemPromptPayload, SystemPromptSection};
use serde_json::Value;

use crate::host::{HostError, decode, encode};
use crate::manifest::ID;

pub(crate) const PRIORITY: i32 = 30;

const HINT: &str = "Swarm: when coordinating a multi-agent swarm, use swarm_title to name the goal, \
                    swarm_add to spawn named workers (or n copies / sharded tasks), swarm_post with \
                    @mentions or @all to communicate on the shared board, swarm_read and swarm_status \
                    to check progress, and swarm_kill to retire finished workers.";

pub(crate) fn on_intercept(data: Value) -> Result<Value, HostError> {
    let mut payload: SystemPromptPayload = decode(data)?;
    payload.sections.push(SystemPromptSection {
        plugin_id: ID.to_owned(),
        text: HINT.to_owned(),
    });
    encode(&payload)
}
