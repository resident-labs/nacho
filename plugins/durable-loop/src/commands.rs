use nacho_contracts::agent::{ClearReq, CompactReq};
use nacho_contracts::commands::{CommandDef, CommandOutcome, RegisterCommandReq, RunCommandReq};
use nacho_contracts::services;
use serde_json::json;

use crate::clear;
use crate::compact;
use crate::host::{Host, HostError, call_void};
use crate::manifest::ID;

const COMPACT: &str = "compact";
const CLEAR: &str = "clear";
const COMMANDS: [(&str, &str); 2] = [
    (COMPACT, "Summarize older messages to free up context"),
    (CLEAR, "Start a new conversation in this session"),
];

pub(crate) async fn register_commands<H: Host>(host: &H) {
    for (name, description) in COMMANDS {
        let req = RegisterCommandReq {
            plugin_id: ID.to_owned(),
            service: services::LOOP.to_owned(),
            def: CommandDef {
                name: name.to_owned(),
                description: description.to_owned(),
            },
        };
        let _ = call_void(host, services::COMMANDS, "register_command", &req).await;
    }
}

pub(crate) async fn unregister_commands<H: Host>(host: &H) {
    let _ = host
        .call(
            services::COMMANDS,
            "unregister_plugin",
            json!({ "plugin_id": ID }),
        )
        .await;
}

pub(crate) async fn run_command<H: Host>(
    host: &H,
    request: RunCommandReq,
) -> Result<CommandOutcome, HostError> {
    let banner = match request.name.as_str() {
        COMPACT => compact_banner(host, request.session_id).await?,
        CLEAR => clear_banner(host, request.session_id).await?,
        other => {
            return Err(HostError::new(
                "unknown_command",
                format!("unknown command: {other}"),
            ));
        }
    };
    Ok(CommandOutcome {
        prompt: None,
        banner: Some(banner),
    })
}

async fn compact_banner<H: Host>(host: &H, session_id: String) -> Result<String, HostError> {
    let result = compact::compact(host, CompactReq { session_id }).await?;
    Ok(if result.compacted {
        format!(
            "Compacted: {} → {} messages",
            result.messages_before, result.messages_after
        )
    } else {
        "Nothing to compact yet".to_owned()
    })
}

async fn clear_banner<H: Host>(host: &H, session_id: String) -> Result<String, HostError> {
    let result = clear::clear(host, ClearReq { session_id }).await?;
    Ok(if result.cleared {
        "Started a new conversation".to_owned()
    } else {
        "Nothing to clear yet".to_owned()
    })
}
