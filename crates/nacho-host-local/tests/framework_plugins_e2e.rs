use std::error::Error;
use std::sync::Arc;
use std::sync::Mutex;

use nacho_contracts::agent::{
    LoopPhase, PreModelContinuation, PreModelMessage, PreModelPayload, RunTurnReq, SteerReq,
    SteerRes, SystemPromptPayload, SystemPromptSection, TurnRes,
};
use nacho_contracts::llm::ModelConfig;
use nacho_contracts::protocol::PluginToggleReq;
use nacho_contracts::session::{CreateSessionReq, GetEventsReq, GetEventsRes};
use nacho_contracts::ui::{UiActionReq, UiSnapshot};
use nacho_contracts::{services, topics};
use nacho_host_local::boot_full_kernel;
use nacho_kernel::{
    BoxFuture, Context, InterceptOutcome, Kernel, KernelError, Manifest, Payload, PluginInstance,
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const EXT_PLUGIN_ID: &str = "test.shell-ext";
const EXT_SERVICE: &str = "service.test.shell_ext";
const HOOK_PLUGIN_ID: &str = "test.loop-hooks";
const UI_SHELL: &str = "service.ui.shell";

struct ShellExtensionPlugin;

impl PluginInstance for ShellExtensionPlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: EXT_PLUGIN_ID.to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![EXT_SERVICE.to_owned()],
            requires: vec![UI_SHELL.to_owned()],
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            ctx.provide_service(EXT_SERVICE)?;
            register_shell_extensions(&ctx).await
        })
    }
}

async fn register_shell_extensions(ctx: &Context) -> Result<(), KernelError> {
    ctx.call_service(
        UI_SHELL,
        "register_view",
        Payload::json(&json!({
            "id": "rooms",
            "plugin_id": EXT_PLUGIN_ID,
            "title": "Rooms",
            "icon": "message-square",
            "slot": "view:rooms",
            "order": 50
        }))?,
    )
    .await?;
    ctx.call_service(
        UI_SHELL,
        "register_slot_surface",
        Payload::json(&json!({
            "id": "rooms-body",
            "plugin_id": EXT_PLUGIN_ID,
            "slot": "view:rooms",
            "priority": 10,
            "root": { "type": "text", "value": "Rooms Board Active" }
        }))?,
    )
    .await?;
    ctx.call_service(
        UI_SHELL,
        "register_settings_section",
        Payload::json(&json!({
            "id": "pool",
            "plugin_id": EXT_PLUGIN_ID,
            "label": "Model Pool",
            "icon": "layers",
            "slot": "settings:pool",
            "order": 60
        }))?,
    )
    .await?;
    ctx.call_service(
        UI_SHELL,
        "register_drawer_tab",
        Payload::json(&json!({
            "id": "logs",
            "plugin_id": EXT_PLUGIN_ID,
            "label": "Logs",
            "icon": "terminal",
            "slot": "drawer:logs",
            "order": 40
        }))?,
    )
    .await?;
    Ok(())
}

struct LoopHooksPlugin;

impl PluginInstance for LoopHooksPlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: HOOK_PLUGIN_ID.to_owned(),
            version: "0.1.0".to_owned(),
            provides: Vec::new(),
            requires: vec![services::LOOP.to_owned()],
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            ctx.intercept(topics::AGENT_SYSTEM_PROMPT, 20)?;
            ctx.intercept(topics::AGENT_PRE_MODEL, 10)?;
            Ok(())
        })
    }

    fn on_intercept<'a>(
        &'a self,
        topic: &'a str,
        data: Payload,
    ) -> BoxFuture<'a, Result<InterceptOutcome, KernelError>> {
        Box::pin(async move {
            if topic == topics::AGENT_SYSTEM_PROMPT
                && let Ok(mut payload) = data.parse_json::<SystemPromptPayload>()
            {
                payload.sections.push(SystemPromptSection {
                    id: HOOK_PLUGIN_ID.to_owned(),
                    priority: 20,
                    content: "Custom persona rules.".to_owned(),
                });
                return Ok(InterceptOutcome::Pass(Payload::json(&payload)?));
            }
            if topic == topics::AGENT_PRE_MODEL
                && let Ok(mut payload) = data.parse_json::<PreModelPayload>()
                && payload.step <= 1
            {
                payload.messages.push(PreModelMessage {
                    content: match payload.step {
                        0 => "Runtime reminder.",
                        _ => "Updated reminder.",
                    }
                    .to_owned(),
                    images: Vec::new(),
                    attachments: Vec::new(),
                    visible: false,
                    expire_on_compact: false,
                    continuation: PreModelContinuation::ContextOnly,
                });
                return Ok(InterceptOutcome::Pass(Payload::json(&payload)?));
            }
            Ok(InterceptOutcome::Pass(data))
        })
    }
}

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

async fn spawn_mock_llm_server(captured: Arc<Mutex<Vec<Value>>>) -> Result<String, Box<dyn Error>> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    tokio::spawn(async move {
        for content in ["ack", ""] {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let body = read_http_body(&mut stream).await;
            if let Ok(parsed) = serde_json::from_str::<Value>(&body) {
                captured
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(parsed);
            }
            let reply = json!({
                "choices": [{ "message": { "content": content }, "finish_reason": "stop" }],
                "usage": { "prompt_tokens": 50, "completion_tokens": 5 }
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                reply.len()
            );
            let _ = stream.write_all(resp.as_bytes()).await;
        }
    });
    Ok(format!("http://{addr}/v1"))
}

async fn read_http_body(stream: &mut tokio::net::TcpStream) -> String {
    let mut buf = Vec::new();
    let mut chunk = [0_u8; 4096];
    let mut content_len: Option<usize> = None;
    let mut header_end: Option<usize> = None;
    while let Ok(read) = stream.read(&mut chunk).await {
        if read == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..read]);
        if header_end.is_none()
            && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
        {
            header_end = Some(pos + 4);
            let headers = String::from_utf8_lossy(&buf[..pos]);
            content_len = parse_content_length(&headers);
        }
        if let (Some(end), Some(len)) = (header_end, content_len)
            && buf.len() >= end + len
        {
            break;
        }
    }
    let start = header_end.unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[start..]).into_owned()
}

fn parse_content_length(headers: &str) -> Option<usize> {
    headers.lines().find_map(|line| {
        let (k, v) = line.split_once(':')?;
        k.eq_ignore_ascii_case("content-length")
            .then(|| v.trim().parse().ok())
            .flatten()
    })
}

#[tokio::test]
async fn ui_shell_framework_extensions_render_and_clean_up_on_disable()
-> Result<(), Box<dyn Error>> {
    let (kernel, _rpc) = boot_full_kernel(None).await?;
    kernel
        .register_plugin(Arc::new(ShellExtensionPlugin), Payload::empty())
        .await?;

    let ext: Value = call_json(&kernel, UI_SHELL, "list_extensions", &Value::Null).await?;
    assert_eq!(ext["views"].as_array().map(Vec::len), Some(1));
    assert_eq!(ext["settings_sections"].as_array().map(Vec::len), Some(1));
    assert_eq!(ext["drawer_tabs"].as_array().map(Vec::len), Some(1));

    let switch = UiActionReq {
        surface_id: "shell".to_owned(),
        plugin_id: "nacho.ui.shell".to_owned(),
        service: UI_SHELL.to_owned(),
        action_id: "set_view".to_owned(),
        payload: json!({ "view": "rooms" }),
    };
    let _: Value = call_json(
        &kernel,
        services::UI,
        "dispatch_action",
        &serde_json::to_value(&switch)?,
    )
    .await?;

    let snap: UiSnapshot = call_json(&kernel, services::UI, "get_snapshot", &Value::Null).await?;
    let rendered = serde_json::to_string(&snap)?;
    assert!(rendered.contains("Rooms Board Active"));

    let disable = PluginToggleReq {
        plugin_id: EXT_PLUGIN_ID.to_owned(),
    };
    let _: Value = call_json(
        &kernel,
        services::KERNEL_CONTROL,
        "disable_plugin",
        &serde_json::to_value(&disable)?,
    )
    .await?;

    let after_ext: Value = call_json(&kernel, UI_SHELL, "list_extensions", &Value::Null).await?;
    assert_eq!(after_ext["views"].as_array().map(Vec::len), Some(0));
    assert_eq!(
        after_ext["settings_sections"].as_array().map(Vec::len),
        Some(0)
    );
    assert_eq!(after_ext["drawer_tabs"].as_array().map(Vec::len), Some(0));
    let after_snap: UiSnapshot =
        call_json(&kernel, services::UI, "get_snapshot", &Value::Null).await?;
    assert!(!serde_json::to_string(&after_snap)?.contains("Rooms Board Active"));
    Ok(())
}

#[tokio::test]
async fn durable_loop_hooks_and_steer_work_end_to_end() -> Result<(), Box<dyn Error>> {
    let (kernel, _rpc) = boot_full_kernel(None).await?;
    kernel
        .register_plugin(Arc::new(LoopHooksPlugin), Payload::empty())
        .await?;

    let captured = Arc::new(Mutex::new(Vec::new()));
    let base_url = spawn_mock_llm_server(Arc::clone(&captured)).await?;

    let _: Value = call_json(
        &kernel,
        services::SESSION,
        "create_session",
        &serde_json::to_value(&CreateSessionReq {
            id: "sess-hooks".to_owned(),
            title: "Hooks E2E".to_owned(),
        })?,
    )
    .await?;

    let steer: SteerRes = call_json(
        &kernel,
        services::LOOP,
        "steer",
        &serde_json::to_value(&SteerReq {
            session_id: "sess-hooks".to_owned(),
            content: "Focus on tests.".to_owned(),
            images: Vec::new(),
            attachments: Vec::new(),
            visible: true,
        })?,
    )
    .await?;
    assert_eq!(steer.queued, 1);

    let turn: TurnRes = call_json(
        &kernel,
        services::LOOP,
        "run_turn",
        &serde_json::to_value(test_turn_req(base_url))?,
    )
    .await?;
    assert!(matches!(turn.phase, LoopPhase::Completed { answer } if answer == "ack"));
    assert_eq!(turn.step, 1);

    assert_captured_hook_messages(&captured)?;

    let events: GetEventsRes = call_json(
        &kernel,
        services::SESSION,
        "get_events",
        &serde_json::to_value(&GetEventsReq {
            session_id: "sess-hooks".to_owned(),
            after_seq: 0,
            limit: Some(100),
        })?,
    )
    .await?;
    assert!(
        events.events.iter().any(|e| {
            e.kind == "context_message" && e.payload["content"] == "Updated reminder."
        })
    );
    Ok(())
}

fn test_turn_req(base_url: String) -> RunTurnReq {
    RunTurnReq {
        session_id: "sess-hooks".to_owned(),
        prompt: "hello".to_owned(),
        images: Vec::new(),
        attachments: Vec::new(),
        model_config: ModelConfig {
            provider: "openai-compatible".to_owned(),
            model: "test-model".to_owned(),
            base_url: Some(base_url),
            api_key: Some("k".to_owned()),
            max_tokens: None,
            reasoning_effort: None,
            account_id: None,
        },
        max_steps: 4,
        step_budget: None,
        supports_vision: Some(true),
        context_window: None,
        expected_runtime_id: None,
    }
}

fn assert_captured_hook_messages(captured: &Mutex<Vec<Value>>) -> Result<(), Box<dyn Error>> {
    let sent = captured.lock().unwrap_or_else(|e| e.into_inner()).clone();
    assert_eq!(sent.len(), 1);
    let msgs = sent[0]["messages"].as_array().ok_or("missing messages")?;
    let system = msgs[0]["content"].as_str().unwrap_or_default();
    let proj_idx = system
        .find("Active project:")
        .ok_or("missing project section")?;
    let custom_idx = system
        .find("Custom persona rules.")
        .ok_or("missing custom section")?;
    assert!(proj_idx < custom_idx);
    assert!(!system.contains("Git branch"));
    assert!(msgs.iter().any(|m| m["content"] == "Focus on tests."));
    assert!(msgs.iter().any(|m| m["content"] == "Runtime reminder."));
    Ok(())
}
