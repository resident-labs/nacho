use nacho_contracts::commands::{
    CommandOutcome, ListCommandsRes, RegisterCommandReq, RunCommandReq, RunCommandRes,
};
use nacho_contracts::services;
use nacho_contracts::topics;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::host::{Host, HostError, decode, encode};
use crate::store::{self, StoredCommand};

pub(crate) async fn dispatch<H: Host>(
    host: &H,
    service: &str,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    if service != services::COMMANDS {
        return Err(unknown(service, method));
    }
    match method {
        "register_command" => register_command(host, decode(input)?).await,
        "unregister_plugin" => unregister_plugin(host, decode(input)?).await,
        "run" => run(host, decode(input)?).await,
        "list" => list(host).await,
        _ => Err(unknown(service, method)),
    }
}

async fn register_command<H: Host>(
    host: &H,
    mut request: RegisterCommandReq,
) -> Result<Value, HostError> {
    request.def.name = normalize_name(&request.def.name);
    validate_name(&request.def.name)?;
    let taken = store::list_commands(host)
        .await?
        .into_iter()
        .any(|stored| stored.def.name == request.def.name && stored.plugin_id != request.plugin_id);
    if taken {
        return Err(HostError::new(
            "command_taken",
            format!("command /{} is already registered", request.def.name),
        ));
    }
    let stored = StoredCommand {
        plugin_id: request.plugin_id.clone(),
        service: request.service,
        def: request.def,
    };
    store::put_command(host, &stored).await?;
    emit_ui(host, "register_command", &request.plugin_id).await;
    Ok(Value::Null)
}

fn normalize_name(name: &str) -> String {
    name.strip_prefix('/').unwrap_or(name).to_lowercase()
}

fn validate_name(name: &str) -> Result<(), HostError> {
    let valid = !name.is_empty()
        && !name.contains('/')
        && !name.contains("::")
        && !name.chars().any(char::is_whitespace);
    if valid {
        Ok(())
    } else {
        Err(HostError::new(
            "invalid_name",
            format!("invalid command name '{name}'"),
        ))
    }
}

#[derive(Debug, Deserialize)]
struct UnregisterReq {
    plugin_id: String,
}

pub(crate) async fn on_event<H: Host>(host: &H, topic: &str, data: Value) {
    if topic != topics::PLUGIN_DEACTIVATED {
        return;
    }
    if let Ok(request) = decode::<UnregisterReq>(data) {
        let _ = unregister_plugin(host, request).await;
    }
}

async fn unregister_plugin<H: Host>(host: &H, request: UnregisterReq) -> Result<Value, HostError> {
    store::delete_plugin(host, &request.plugin_id).await?;
    emit_ui(host, "unregister_plugin", &request.plugin_id).await;
    Ok(Value::Null)
}

async fn run<H: Host>(host: &H, request: RunCommandReq) -> Result<Value, HostError> {
    let request = RunCommandReq {
        name: normalize_name(&request.name),
        ..request
    };
    let stored = store::list_commands(host).await?;
    let Some(command) = stored.iter().find(|stored| stored.def.name == request.name) else {
        return encode(&RunCommandRes::default());
    };
    let response = match host
        .call(&command.service, "run_command", encode(&request)?)
        .await
    {
        Ok(value) => answered(value, &command.service),
        Err(error) if owner_missing(&error, &command.service) => {
            let _ = store::delete_plugin(host, &command.plugin_id).await;
            RunCommandRes::default()
        }
        Err(error) => RunCommandRes {
            found: true,
            error: Some(error.message),
            ..RunCommandRes::default()
        },
    };
    encode(&response)
}

async fn list<H: Host>(host: &H) -> Result<Value, HostError> {
    let mut commands: Vec<_> = store::list_commands(host)
        .await?
        .into_iter()
        .map(|stored| stored.def)
        .collect();
    commands.sort_by(|a, b| a.name.cmp(&b.name));
    commands.dedup_by(|later, first| later.name == first.name);
    encode(&ListCommandsRes { commands })
}

fn answered(value: Value, service: &str) -> RunCommandRes {
    let decoded = if value.is_null() {
        Ok(CommandOutcome::default())
    } else {
        decode::<CommandOutcome>(value)
    };
    match decoded {
        Ok(outcome) => RunCommandRes {
            found: true,
            prompt: outcome.prompt,
            banner: outcome.banner,
            error: None,
        },
        Err(_) => RunCommandRes {
            found: true,
            error: Some(format!("invalid reply from {service}")),
            ..RunCommandRes::default()
        },
    }
}

fn owner_missing(error: &HostError, service: &str) -> bool {
    let names_owner = error.message.contains(service);
    let service_missing = (error.code == "unknown_service"
        || error.message.contains("[unknown_service]"))
        && names_owner;
    let method_missing = (error.code == "unknown_method"
        || error.message.contains("[unknown_method]"))
        && error.message.contains("run_command");
    service_missing
        || method_missing
        || error
            .message
            .contains(&format!("service '{service}' not found"))
}

async fn emit_ui<H: Host>(host: &H, action: &str, plugin_id: &str) {
    let payload = json!({
        "area": "commands",
        "action": action,
        "plugin_id": plugin_id
    });
    let _ = host.emit(topics::UI_UPDATED, payload).await;
}

fn unknown(service: &str, method: &str) -> HostError {
    HostError::new(
        "unknown_method",
        format!("unsupported call {service}.{method}"),
    )
}
