use std::error::Error;
use std::fs;
use std::process::Command;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{StatusCode, header};
use axum::response::Response;
use axum::routing::{get, post};
use futures_util::stream;
use nacho_contracts::agent::{LoopPhase, RunTurnReq, TurnRes};
use nacho_contracts::llm::ModelConfig;
use nacho_contracts::projects::{AddProjectReq, GitDiffReq, GitStatusRes, ProjectInfo};
use nacho_contracts::protocol::{PluginToggleReq, PluginUnloadReq};
use nacho_contracts::providers::{KeySource, ProviderStateRes, SaveProviderReq};
use nacho_contracts::runtime::ListRuntimesRes;
use nacho_contracts::services;
use nacho_contracts::session::{CreateSessionReq, GetEventsReq, GetEventsRes};
use nacho_contracts::storage::{KvGetReq, KvGetRes};
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes};
use nacho_contracts::ui::{UiActionReq, UiActionRes, UiNode, UiSnapshot};
use nacho_host_local::boot_full_kernel;
use nacho_kernel::{Kernel, Payload};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

async fn call_json<T: DeserializeOwned>(
    kernel: &Kernel,
    service: &str,
    method: &str,
    body: &Value,
) -> Result<T, Box<dyn Error>> {
    let payload = if body.is_null() {
        Payload::empty()
    } else {
        Payload::json(body)?
    };
    let out = kernel.call_service(service, method, payload).await?;
    Ok(out.parse_json()?)
}

async fn ui_action(
    kernel: &Kernel,
    service: &str,
    action_id: &str,
    payload: Value,
) -> Result<UiActionRes, Box<dyn Error>> {
    let req = UiActionReq {
        surface_id: "e2e".to_owned(),
        plugin_id: String::new(),
        service: service.to_owned(),
        action_id: action_id.to_owned(),
        payload,
    };
    call_json(kernel, services::UI, "dispatch_action", &serde_json::to_value(req)?).await
}

fn find_dropdown<'a>(node: &'a UiNode, target_id: &str) -> Option<&'a UiNode> {
    match node {
        UiNode::Dropdown { id, .. } if id == target_id => Some(node),
        UiNode::Box { children, .. }
        | UiNode::Clickable { children, .. }
        | UiNode::Scroll { children, .. }
        | UiNode::Column { children, .. }
        | UiNode::Row { children, .. }
        | UiNode::Grid { children, .. }
        | UiNode::Card { children, .. }
        | UiNode::Collapsible { children, .. } => {
            children.iter().find_map(|child| find_dropdown(child, target_id))
        }
        UiNode::Composer {
            bottom_left,
            bottom_right,
            ..
        } => bottom_left
            .iter()
            .chain(bottom_right.iter())
            .find_map(|child| find_dropdown(child, target_id)),
        _ => None,
    }
}

async fn verify_providers_are_pluggable(kernel: &Kernel) -> Result<(), Box<dyn Error>> {
    let state: ProviderStateRes =
        call_json(kernel, services::PROVIDERS, "get_state", &Value::Null).await?;
    assert_eq!(state.providers.len(), 8);
    for id in [
        "alibaba-token-plan",
        "anthropic",
        "deepseek",
        "openai",
        "opencode-go",
        "openrouter",
        "gemini",
    ] {
        let preset = state
            .providers
            .iter()
            .find(|p| p.id == id)
            .ok_or("missing provider preset")?;
        assert_eq!(preset.key_source, KeySource::Missing);
    }
    let save = SaveProviderReq {
        provider_id: "anthropic".to_owned(),
        model: Some("claude-sonnet-4-5".to_owned()),
        api_key: Some("sk-ant-test-1234567890".to_owned()),
        base_url: None,
        account_id: None,
    };
    let saved: ProviderStateRes = call_json(
        kernel,
        services::PROVIDERS,
        "save_provider",
        &serde_json::to_value(save)?,
    )
    .await?;
    assert!(saved.ready);
    assert_eq!(saved.active_provider_id, "anthropic");

    let unload = PluginUnloadReq {
        plugin_id: "nacho.provider.openai".to_owned(),
    };
    let _: Value = call_json(
        kernel,
        services::KERNEL_CONTROL,
        "unload_plugin",
        &serde_json::to_value(unload)?,
    )
    .await?;
    let after: ProviderStateRes =
        call_json(kernel, services::PROVIDERS, "get_state", &Value::Null).await?;
    assert_eq!(after.providers.len(), 7);
    assert!(!after.providers.iter().any(|p| p.id == "openai"));
    Ok(())
}

async fn verify_dropdowns(kernel: &Kernel) -> Result<(), Box<dyn Error>> {
    let snap: UiSnapshot = call_json(kernel, services::UI, "get_snapshot", &Value::Null).await?;
    let root = snap.root.as_ref().ok_or("missing root")?;
    assert!(!serde_json::to_string(&snap)?.contains("mock-v1"));
    let rt_dd = find_dropdown(root, "composer-runtime-dd").ok_or("missing runtime dropdown")?;
    assert!(matches!(rt_dd, UiNode::Dropdown { menu_animation: Some(_), items, .. } if items.len() >= 2));
    let model_dd = find_dropdown(root, "composer-model-dd").ok_or("missing model dropdown")?;
    assert!(matches!(model_dd, UiNode::Dropdown { menu_animation: Some(_), .. }));
    Ok(())
}

async fn verify_plugins_uniform_toggle(kernel: &Kernel) -> Result<(), Box<dyn Error>> {
    let _ = ui_action(kernel, "service.ui.shell", "set_view", json!({ "view": "plugins" })).await?;
    let snap: UiSnapshot = call_json(kernel, services::UI, "get_snapshot", &Value::Null).await?;
    let tree = serde_json::to_string(&snap)?;
    assert!(tree.contains("plugin-toggle-nacho.provider.deepseek"));
    assert!(tree.contains("plugin-toggle-nacho.runtime.cloudflare"));
    assert!(tree.contains("plugin-toggle-nacho.ui.workbench"));
    assert!(!tree.contains("Protected core runtime"));

    let disable_rt = PluginToggleReq {
        plugin_id: "nacho.runtime.cloudflare".to_owned(),
    };
    let _: Value = call_json(
        kernel,
        services::KERNEL_CONTROL,
        "disable_plugin",
        &serde_json::to_value(&disable_rt)?,
    )
    .await?;
    let runtimes: ListRuntimesRes =
        call_json(kernel, services::RUNTIMES, "list", &Value::Null).await?;
    assert!(!runtimes.runtimes.iter().any(|r| r.id == "cloudflare"));

    let _: Value = call_json(
        kernel,
        services::KERNEL_CONTROL,
        "enable_plugin",
        &serde_json::to_value(&disable_rt)?,
    )
    .await?;
    let restored: ListRuntimesRes =
        call_json(kernel, services::RUNTIMES, "list", &Value::Null).await?;
    assert!(restored.runtimes.iter().any(|r| r.id == "cloudflare"));
    Ok(())
}

async fn invoke_tool(
    kernel: &Kernel,
    session_id: &str,
    tool_name: &str,
    arguments: Value,
) -> Result<InvokeToolRes, Box<dyn Error>> {
    let req = InvokeToolReq {
        session_id: session_id.to_owned(),
        tool_name: tool_name.to_owned(),
        arguments,
        parent_call_id: None,
    };
    call_json(kernel, services::TOOLS, "invoke", &serde_json::to_value(req)?).await
}

async fn verify_real_workspace_tools_and_git(kernel: &Kernel) -> Result<(), Box<dyn Error>> {
    let temp = std::env::temp_dir().join(format!("nacho-e2e-repo-{}", std::process::id()));
    let _ = fs::remove_dir_all(&temp);
    fs::create_dir_all(&temp)?;
    assert!(Command::new("git").args(["init"]).current_dir(&temp).output()?.status.success());

    let root_str = temp.to_string_lossy().into_owned();
    let add = AddProjectReq {
        path: root_str.clone(),
        name: Some("e2e-repo".to_owned()),
    };
    let project: ProjectInfo =
        call_json(kernel, services::PROJECTS, "add", &serde_json::to_value(add)?).await?;
    let _: Value = call_json(
        kernel,
        services::PROJECTS,
        "bind_session",
        &json!({ "session_id": "s-real", "project_id": project.id }),
    )
    .await?;

    let w = invoke_tool(
        kernel,
        "s-real",
        "write_file",
        json!({ "path": "hello.rs", "content": "fn main() {\n    println!(\"hi\");\n}\n" }),
    )
    .await?;
    assert!(w.ok);
    let e = invoke_tool(
        kernel,
        "s-real",
        "edit_file",
        json!({ "path": "hello.rs", "old_text": "hi", "new_text": "nacho" }),
    )
    .await?;
    assert!(e.ok);
    let c = invoke_tool(kernel, "s-real", "run_command", json!({ "command": "cat hello.rs" })).await?;
    assert!(c.ok && c.output.contains("nacho"));

    let git_status: GitStatusRes = call_json(
        kernel,
        services::PROJECTS,
        "git_status",
        &json!({ "project_id": project.id }),
    )
    .await?;
    assert!(git_status.is_repo && git_status.files.iter().any(|f| f.path == "hello.rs"));

    let diff: nacho_contracts::projects::GitDiffRes = call_json(
        kernel,
        services::GIT_LOCAL,
        "diff",
        &serde_json::to_value(GitDiffReq {
            root: root_str,
            path: Some("hello.rs".to_owned()),
        })?,
    )
    .await?;
    assert!(diff.additions >= 3);
    let _ = fs::remove_dir_all(&temp);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn full_harness_providers_plugins_dropdowns_and_real_tools() -> Result<(), Box<dyn Error>> {
    let (kernel, _rpc) = boot_full_kernel(None).await?;
    verify_providers_are_pluggable(&kernel).await?;
    verify_dropdowns(&kernel).await?;
    verify_plugins_uniform_toggle(&kernel).await?;
    verify_real_workspace_tools_and_git(&kernel).await?;
    Ok(())
}

async fn sse_mock_handler() -> Response<Body> {
    let chunks = vec![
        "data: {\"choices\":[{\"delta\":{\"content\":\"Hello \"}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"content\":\"from \"}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"content\":\"Nacho SSE!\"}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n",
    ];
    let body_stream = stream::unfold(chunks.into_iter(), |mut iter| async move {
        let next = iter.next()?;
        tokio::time::sleep(Duration::from_millis(60)).await;
        Some((Ok::<_, std::io::Error>(next.as_bytes().to_vec()), iter))
    });
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .body(Body::from_stream(body_stream))
        .unwrap_or_else(|_| Response::new(Body::empty()))
}

async fn spawn_sse_server() -> Result<(std::net::SocketAddr, tokio::task::JoinHandle<()>), Box<dyn Error>> {
    let app = Router::new().route("/v1/chat/completions", post(sse_mock_handler));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Ok((addr, handle))
}

async fn assert_sse_reply_and_cleared_draft(kernel: &Kernel, session_id: &str) -> Result<(), Box<dyn Error>> {
    let events: GetEventsRes = call_json(
        kernel,
        services::SESSION,
        "get_events",
        &serde_json::to_value(GetEventsReq {
            session_id: session_id.to_owned(),
            after_seq: 0,
            limit: None,
        })?,
    )
    .await?;
    let reply = events
        .events
        .iter()
        .rev()
        .find(|e| e.kind == "assistant_message")
        .and_then(|e| e.payload.get("content").and_then(Value::as_str))
        .unwrap_or_default();
    assert_eq!(reply, "Hello from Nacho SSE!");
    let draft: KvGetRes = call_json(
        kernel,
        services::STORAGE,
        "kv_get",
        &serde_json::to_value(KvGetReq {
            namespace: "loop_stream".to_owned(),
            key: session_id.to_owned(),
        })?,
    )
    .await?;
    assert!(draft.value.is_none());
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn token_by_token_sse_streaming_emits_live_deltas_and_clears_draft()
-> Result<(), Box<dyn Error>> {
    let (addr, server) = spawn_sse_server().await?;
    let (kernel, rpc) = boot_full_kernel(None).await?;
    let mut rx = rpc.subscribe_notifications();
    let _: Value = call_json(
        &kernel,
        services::SESSION,
        "create_session",
        &serde_json::to_value(CreateSessionReq {
            id: "s-sse".to_owned(),
            title: "SSE Test".to_owned(),
        })?,
    )
    .await?;
    let turn_req = RunTurnReq {
        session_id: "s-sse".to_owned(),
        prompt: "say hello".to_owned(),
        images: Vec::new(),
        attachments: Vec::new(),
        model_config: ModelConfig {
            provider: "openai-compatible".to_owned(),
            model: "test-stream-model".to_owned(),
            base_url: Some(format!("http://{addr}/v1")),
            api_key: Some("test-key".to_owned()),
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
    let turn: TurnRes = call_json(
        &kernel,
        services::LOOP,
        "run_turn",
        &serde_json::to_value(turn_req)?,
    )
    .await?;
    assert!(matches!(turn.phase, LoopPhase::Completed { .. }));
    let mut delta_events = 0_usize;
    while let Ok(note) = rx.try_recv() {
        if serde_json::to_string(&note)?.contains("agent.delta") {
            delta_events += 1;
        }
    }
    assert!(delta_events >= 2, "expected >=2 agent.delta events, got {delta_events}");
    assert_sse_reply_and_cleared_draft(&kernel, "s-sse").await?;
    server.abort();
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn provider_refresh_models_fetches_live_openrouter_catalog() -> Result<(), Box<dyn Error>> {
    let app = Router::new().route(
        "/models",
        get(|| async {
            let body = json!({
                "data": [
                    { "id": "z-org/small-model" },
                    { "id": "anthropic/claude-opus-4" },
                    { "id": "deepseek/deepseek-r1" },
                    { "id": "google/gemini-2.5-pro" },
                    { "id": "openai/gpt-4.1" }
                ]
            })
            .to_string();
            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body))
                .unwrap_or_else(|_| Response::new(Body::empty()))
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let (kernel, _rpc) = boot_full_kernel(None).await?;
    let save = SaveProviderReq {
        provider_id: "openrouter".to_owned(),
        model: None,
        api_key: Some("sk-or-test-1234567890".to_owned()),
        base_url: Some(format!("http://{addr}")),
        account_id: None,
    };
    let saved: ProviderStateRes = call_json(
        &kernel,
        services::PROVIDERS,
        "save_provider",
        &serde_json::to_value(save)?,
    )
    .await?;
    let openrouter = saved
        .providers
        .iter()
        .find(|p| p.id == "openrouter")
        .ok_or("missing openrouter")?;
    assert_eq!(openrouter.models.len(), 5);
    assert_eq!(openrouter.models[0], "anthropic/claude-opus-4");
    assert_eq!(openrouter.models[4], "z-org/small-model");

    server.abort();
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn plugin_repos_and_wasm_persistence_survive_kernel_restart() -> Result<(), Box<dyn Error>> {
    let db_path = std::env::temp_dir().join(format!("nacho-wasm-persist-{}.sqlite", std::process::id()));
    let _ = fs::remove_file(&db_path);
    let (kernel, _rpc) = boot_full_kernel(Some(&db_path)).await?;

    let status: Value = call_json(&kernel, services::KERNEL_CONTROL, "status", &Value::Null).await?;
    assert_eq!(
        status["contracts_version"].as_str(),
        Some(nacho_contracts::CONTRACTS_VERSION)
    );
    let repos_state: Value =
        call_json(&kernel, services::PLUGIN_REPOS, "get_state", &Value::Null).await?;
    assert_eq!(repos_state["sources"][0]["id"].as_str(), Some("nacho-official"));

    let wasm_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/wasm-plugins/nacho_accounts.wasm");
    if wasm_path.is_file() {
        use base64::Engine as _;
        let bytes = fs::read(&wasm_path)?;
        let req = json!({
            "wasm_base64": base64::engine::general_purpose::STANDARD.encode(&bytes)
        });
        let loaded: Value =
            call_json(&kernel, services::KERNEL_CONTROL, "load_plugin", &req).await?;
        assert_eq!(loaded["plugin_id"].as_str(), Some("nacho.accounts"));
        assert_eq!(loaded["reloaded"].as_bool(), Some(true));

        let persisted: nacho_contracts::protocol::PersistedPluginsRes = call_json(
            &kernel,
            services::KERNEL_CONTROL,
            "list_persisted",
            &Value::Null,
        )
        .await?;
        assert!(persisted.plugins.iter().any(|p| p.plugin_id == "nacho.accounts"));
        drop(kernel);

        let (rebooted, _rpc2) = boot_full_kernel(Some(&db_path)).await?;
        let after: nacho_contracts::protocol::PersistedPluginsRes = call_json(
            &rebooted,
            services::KERNEL_CONTROL,
            "list_persisted",
            &Value::Null,
        )
        .await?;
        assert!(after.plugins.iter().any(|p| p.plugin_id == "nacho.accounts"));
    }
    let _ = fs::remove_file(&db_path);
    Ok(())
}
