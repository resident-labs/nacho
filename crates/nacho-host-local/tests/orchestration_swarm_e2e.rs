#![allow(clippy::expect_used, clippy::unwrap_used)]

use nacho_contracts::orchestration::{
    DelegateTaskRes, LaunchThreadRes, ReadThreadRes, SendThreadRes, TaskStatusRes, WaitThreadRes,
    WorkState,
};
use nacho_contracts::services;
use nacho_contracts::swarm::{
    SwarmAddRes, SwarmBoard, SwarmKillRes, SwarmMemberState, SwarmPostRes, SwarmReadRes,
    SwarmStatusRes,
};
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes, ListToolsRes};
use nacho_host_local::server::boot_full_kernel;
use nacho_kernel::{Kernel, KernelError, Payload};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

async fn call_json<T: DeserializeOwned>(
    kernel: &Kernel,
    service: &str,
    method: &str,
    body: Value,
) -> T {
    let output = kernel
        .call_service(service, method, Payload::json(&body).unwrap())
        .await
        .unwrap();
    output.parse_json().unwrap()
}

async fn invoke_tool(
    kernel: &Kernel,
    session_id: &str,
    tool_name: &str,
    args: Value,
) -> InvokeToolRes {
    call_json(
        kernel,
        services::TOOLS,
        "invoke",
        serde_json::to_value(InvokeToolReq {
            session_id: session_id.to_owned(),
            tool_name: tool_name.to_owned(),
            arguments: args,
            parent_call_id: None,
        })
        .unwrap(),
    )
    .await
}

async fn tool_names(kernel: &Kernel) -> Vec<String> {
    let tools: ListToolsRes = call_json(kernel, services::TOOLS, "list_defs", Value::Null).await;
    tools.tools.into_iter().map(|t| t.name).collect()
}

async fn verify_orchestration(kernel: &Kernel) {
    let delegated_tool = invoke_tool(
        kernel,
        "root-e2e",
        "delegate_task",
        json!({
            "task": "Verify orchestration pipeline",
            "role": "research",
            "mode": "wait",
            "provider_id": "mock",
            "model": "mock-model"
        }),
    )
    .await;
    assert!(delegated_tool.ok);
    let delegated: DelegateTaskRes = serde_json::from_str(&delegated_tool.output).unwrap();
    assert_eq!(delegated.task.work_state, WorkState::ResultAvailable);
    let status_tool = invoke_tool(
        kernel,
        "root-e2e",
        "task_status",
        json!({ "task_id": &delegated.task.task_id }),
    )
    .await;
    let status: TaskStatusRes = serde_json::from_str(&status_tool.output).unwrap();
    assert_eq!(status.task.work_state, WorkState::ResultAvailable);
    verify_threads(kernel).await;
}

async fn verify_threads(kernel: &Kernel) {
    let launched_tool = invoke_tool(
        kernel,
        "root-e2e",
        "launch_thread",
        json!({
            "title": "Independent thread",
            "message": "Hello from coordinator",
            "mode": "wait",
            "provider_id": "mock",
            "model": "mock-model"
        }),
    )
    .await;
    let launched: LaunchThreadRes = serde_json::from_str(&launched_tool.output).unwrap();
    assert!(launched.started);
    let sent_tool = invoke_tool(
        kernel,
        "root-e2e",
        "send_to_thread",
        json!({
            "thread_id": &launched.session.id,
            "message": "Follow-up question",
            "mode": "auto",
            "wait": true
        }),
    )
    .await;
    let sent: SendThreadRes = serde_json::from_str(&sent_tool.output).unwrap();
    assert!(sent.dispatched);
    let read_tool = invoke_tool(
        kernel,
        "root-e2e",
        "read_thread",
        json!({ "thread_id": &launched.session.id }),
    )
    .await;
    let read: ReadThreadRes = serde_json::from_str(&read_tool.output).unwrap();
    assert!(read.events.len() >= 2);
    let wait_tool = invoke_tool(
        kernel,
        "root-e2e",
        "wait_thread",
        json!({ "thread_id": &launched.session.id, "until_delegated_work_settled": true }),
    )
    .await;
    let waited: WaitThreadRes = serde_json::from_str(&wait_tool.output).unwrap();
    assert!(waited.settled);
}

async fn verify_swarm(kernel: &Kernel) {
    let title_tool = invoke_tool(
        kernel,
        "root-e2e",
        "swarm_title",
        json!({ "title": "Release Audit" }),
    )
    .await;
    let board: SwarmBoard = serde_json::from_str(&title_tool.output).unwrap();
    assert_eq!(board.title, "Release Audit");
    let add_tool = invoke_tool(
        kernel,
        "root-e2e",
        "swarm_add",
        json!({
            "name": "worker",
            "brief": "Audit component",
            "tasks": ["kernel", "ui"],
            "provider_id": "mock",
            "model": "mock-model"
        }),
    )
    .await;
    let added: SwarmAddRes = serde_json::from_str(&add_tool.output).unwrap();
    assert_eq!(added.spawned.len(), 2);
    tokio::time::sleep(std::time::Duration::from_millis(120)).await;
    let post_tool = invoke_tool(
        kernel,
        "root-e2e",
        "swarm_post",
        json!({ "body": "@worker-1 share status with @worker-2" }),
    )
    .await;
    let posted: SwarmPostRes = serde_json::from_str(&post_tool.output).unwrap();
    assert_eq!(posted.message.mentions, vec!["worker-1", "worker-2"]);
    let read_swarm = invoke_tool(kernel, "root-e2e", "swarm_read", json!({})).await;
    let swarm_feed: SwarmReadRes = serde_json::from_str(&read_swarm.output).unwrap();
    assert!(swarm_feed.messages.len() >= 3);
    let kill_tool = invoke_tool(kernel, "root-e2e", "swarm_kill", json!({ "name": "worker-2" })).await;
    let killed: SwarmKillRes = serde_json::from_str(&kill_tool.output).unwrap();
    assert!(killed.killed);
    let swarm_status = invoke_tool(kernel, "root-e2e", "swarm_status", json!({})).await;
    let status_res: SwarmStatusRes = serde_json::from_str(&swarm_status.output).unwrap();
    let w2 = status_res
        .board
        .unwrap()
        .members
        .into_iter()
        .find(|m| m.name == "worker-2")
        .unwrap();
    assert_eq!(w2.state, SwarmMemberState::Killed);
}

#[tokio::test]
async fn orchestration_and_swarm_work_end_to_end_and_unload_independently() {
    let (kernel, _rpc) = boot_full_kernel(None).await.unwrap();
    let names = tool_names(&kernel).await;
    assert!(names.contains(&"delegate_task".to_owned()));
    assert!(names.contains(&"swarm_add".to_owned()));
    let _ = kernel
        .call_service(
            services::SESSION,
            "create_session",
            Payload::json(&json!({ "id": "root-e2e", "title": "Root E2E" })).unwrap(),
        )
        .await
        .unwrap();
    verify_orchestration(&kernel).await;
    verify_swarm(&kernel).await;
    assert!(
        kernel
            .call_service(services::UI, "get_snapshot", Payload::empty())
            .await
            .is_ok()
    );
    let _ = kernel
        .call_service(
            services::KERNEL_CONTROL,
            "unload_plugin",
            Payload::json(&json!({ "plugin_id": "nacho.swarm" })).unwrap(),
        )
        .await
        .unwrap();
    let after_swarm = tool_names(&kernel).await;
    assert!(!after_swarm.contains(&"swarm_add".to_owned()));
    assert!(after_swarm.contains(&"delegate_task".to_owned()));
    assert!(
        kernel
            .call_service(services::UI, "get_snapshot", Payload::empty())
            .await
            .is_ok()
    );
    let _ = kernel
        .call_service(
            services::KERNEL_CONTROL,
            "unload_plugin",
            Payload::json(&json!({ "plugin_id": "nacho.orchestration" })).unwrap(),
        )
        .await
        .unwrap();
    let after_both = tool_names(&kernel).await;
    assert!(!after_both.contains(&"delegate_task".to_owned()));
    assert!(after_both.contains(&"read_file".to_owned()));
}

async fn seed_remote_checkpoint(kernel: &Kernel, session_id: &str, model: &str) {
    let _ = kernel
        .call_service(
            services::SESSION,
            "create_session",
            Payload::json(&json!({ "id": session_id, "title": "Cloudflare Root" })).unwrap(),
        )
        .await
        .unwrap();
    let turn_req = nacho_contracts::agent::RunTurnReq {
        session_id: session_id.to_owned(),
        prompt: "Bootstrap checkpoint".to_owned(),
        images: Vec::new(),
        attachments: Vec::new(),
        model_config: nacho_contracts::llm::ModelConfig {
            provider: "mock".to_owned(),
            model: model.to_owned(),
            base_url: None,
            api_key: Some("cf-turn-key".to_owned()),
            max_tokens: None,
            reasoning_effort: None,
            account_id: None,
        },
        max_steps: 4,
        step_budget: None,
        supports_vision: None,
        context_window: None,
        expected_runtime_id: None,
    };
    let _ = kernel
        .call_service(services::LOOP, "run_turn", Payload::json(&turn_req).unwrap())
        .await
        .unwrap();
}

#[tokio::test]
async fn remote_session_without_provider_keys_inherits_checkpoint_model_for_spawns() {
    let (kernel, _rpc) = boot_full_kernel(None).await.unwrap();
    seed_remote_checkpoint(&kernel, "cf-root", "cf-inherited-model").await;
    let delegated = invoke_tool(
        &kernel,
        "cf-root",
        "delegate_task",
        json!({ "task": "Run without explicit provider_id", "mode": "wait" }),
    )
    .await;
    assert!(delegated.ok, "delegate failed: {}", delegated.output);
    let del_res: DelegateTaskRes = serde_json::from_str(&delegated.output).unwrap();
    assert_eq!(del_res.task.model.as_deref(), Some("cf-inherited-model"));
    let launched = invoke_tool(
        &kernel,
        "cf-root",
        "launch_thread",
        json!({ "title": "Inherited thread", "message": "Hello", "mode": "wait" }),
    )
    .await;
    assert!(launched.ok, "launch_thread failed: {}", launched.output);
    let _ = invoke_tool(&kernel, "cf-root", "swarm_title", json!({ "title": "CF Swarm" })).await;
    let added = invoke_tool(
        &kernel,
        "cf-root",
        "swarm_add",
        json!({ "name": "alpha", "brief": "Say hello", "model": "cf-override-model" }),
    )
    .await;
    assert!(added.ok, "swarm_add failed: {}", added.output);
    let add_res: SwarmAddRes = serde_json::from_str(&added.output).unwrap();
    assert_eq!(add_res.spawned[0].model.as_deref(), Some("cf-override-model"));
    let status = invoke_tool(&kernel, "cf-root", "swarm_status", json!({})).await;
    let status_res: SwarmStatusRes = serde_json::from_str(&status.output).unwrap();
    let coord = status_res
        .board
        .unwrap()
        .members
        .into_iter()
        .find(|m| m.is_coordinator)
        .unwrap();
    assert_eq!(coord.model.as_deref(), Some("cf-inherited-model"));
}

#[tokio::test]
async fn missing_thread_read_returns_none_and_send_returns_thread_not_found() {
    let (kernel, _rpc) = boot_full_kernel(None).await.unwrap();
    let read: ReadThreadRes = call_json(
        &kernel,
        services::ORCHESTRATION,
        "read_thread",
        json!({ "thread_id": "missing-thread" }),
    )
    .await;
    assert!(read.session.is_none());
    assert!(read.events.is_empty());
    let error = kernel
        .call_service(
            services::ORCHESTRATION,
            "send_to_thread",
            Payload::json(&json!({
                "thread_id": "missing-thread",
                "message": "Hello",
                "mode": "auto",
                "wait": true
            }))
            .unwrap(),
        )
        .await
        .expect_err("send_to_thread on missing thread must fail");
    assert!(
        matches!(error, KernelError::Plugin { ref code, .. } if code == "thread_not_found"),
        "expected thread_not_found plugin error, got {error:?}"
    );
}
