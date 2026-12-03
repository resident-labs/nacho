#![cfg(unix)]

use std::fs;
use std::sync::Arc;

use nacho_contracts::services;
use nacho_host_local::boot_full_kernel;
use nacho_kernel::{Kernel, KernelError, Payload};
use nacho_skills::SkillsNativePlugin;
use serde_json::{Value, json};

const FILE: &str = ".agents/skills/nacho-pr-review/SKILL.md";
const FIXTURE: &str = include_str!("../../../.agents/skills/nacho-pr-review/SKILL.md");
const BODY: &str = "# Nacho PR & Issue Review Guide";

async fn call(k: &Kernel, service: &str, method: &str, args: Value) -> Result<Value, KernelError> {
    k.call_service(service, method, Payload::json(&args)?)
        .await?
        .parse_json()
}

async fn first_prompt(k: &Kernel, session: &str) -> Result<String, Box<dyn std::error::Error>> {
    call(
        k,
        services::SESSION,
        "create_session",
        json!({"id": session, "title": session}),
    )
    .await?;
    call(
        k,
        services::LOOP,
        "run_turn",
        json!({
            "session_id": session, "prompt": "Prepare the conversation.", "step_budget": 0,
            "model_config": {"provider":"not-invoked","model":"not-invoked"}
        }),
    )
    .await?;
    let reply = call(k, services::LOOP, "run_turn", json!({
        "session_id":session, "prompt":"Hello", "model_config":{"provider":"mock","model":"mock-v1"}
    })).await?;
    assert_eq!(reply["phase"]["answer"], "Mock reply: Hello");
    let result = call(
        k,
        services::SESSION,
        "get_checkpoint",
        json!({"session_id":session}),
    )
    .await?;
    let first = &result["checkpoint"]["messages"][0];
    assert_eq!(first["role"], "system");
    Ok(first["content"]
        .as_str()
        .ok_or("missing system message content")?
        .to_owned())
}

#[tokio::test]
async fn bound_project_advertises_its_procedures_without_inlining_them()
-> Result<(), Box<dyn std::error::Error>> {
    let (k, _rpc) = boot_full_kernel(None).await?;
    k.register_plugin(Arc::new(SkillsNativePlugin::default()), Payload::empty())
        .await?;
    let dir = tempfile::tempdir()?;
    let file = dir.path().join(FILE);
    fs::create_dir_all(file.parent().unwrap())?;
    fs::write(file, FIXTURE)?;
    let project = call(&k, services::PROJECTS, "add", json!({"path":dir.path()})).await?;
    call(
        &k,
        services::PROJECTS,
        "bind_session",
        json!({"session_id":"bound","project_id":project["id"]}),
    )
    .await?;
    call(
        &k,
        services::TOOLS,
        "set_disabled_builtins",
        json!({"names":["code_exec"]}),
    )
    .await?;
    let prompt = first_prompt(&k, "bound").await?;
    assert!(prompt.contains(FILE));
    assert!(prompt.contains("Review and triage pull requests"));
    assert!(!prompt.contains(BODY));
    assert!(!first_prompt(&k, "unbound").await?.contains(FILE));
    let read = call(
        &k,
        services::TOOLS,
        "invoke",
        json!({
            "session_id":"bound", "tool_name":"read_file", "arguments":{"path":FILE}
        }),
    )
    .await?;
    assert_eq!(read["ok"], true);
    assert!(read["output"].as_str().unwrap().contains(BODY));
    Ok(())
}
