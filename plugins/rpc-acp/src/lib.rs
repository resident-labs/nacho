use std::collections::BTreeSet;
use std::sync::{Mutex, MutexGuard};

use nacho_contracts::agent::{ResumeReq, RunTurnReq};
use nacho_contracts::llm::ModelConfig;
use nacho_contracts::protocol::{
    InitializeRes, PluginLoadFileReq, PluginLoadReq, PluginReloadReq, PluginToggleReq,
    PluginUnloadReq, RpcError, RpcNotification, RpcRequest, RpcResponse, SessionPromptReq,
};
use nacho_contracts::services;
use nacho_contracts::session::{ForkSessionReq, GetEventsReq, ListSessionsRes};
use nacho_contracts::topics;
use nacho_contracts::ui::UiActionReq;
use nacho_contracts::workspace::SnapshotReq;
use nacho_kernel::{BoxFuture, Context, KernelError, Manifest, Payload, PluginInstance};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::sync::broadcast;

pub const ID: &str = "nacho.rpc-acp";
pub const VERSION: &str = "0.1.0";

const NOTIFICATION_METHOD: &str = "session/update";
const CHANNEL_CAPACITY: usize = 512;
const INVALID_PARAMS: i32 = -32602;
const METHOD_NOT_FOUND: i32 = -32601;
const DOWNSTREAM_ERROR: i32 = -32000;
const DEFAULT_MAX_STEPS: u32 = 128;

#[derive(Deserialize)]
struct NewSessionParams {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    title: String,
}

pub struct RpcAcpPlugin {
    context: Mutex<Option<Context>>,
    notifications: broadcast::Sender<RpcNotification>,
}

impl RpcAcpPlugin {
    pub fn new() -> Self {
        let (notifications, _) = broadcast::channel(CHANNEL_CAPACITY);
        Self {
            context: Mutex::new(None),
            notifications,
        }
    }

    pub fn subscribe_notifications(&self) -> broadcast::Receiver<RpcNotification> {
        self.notifications.subscribe()
    }

    pub async fn handle_request(&self, request: RpcRequest) -> RpcResponse {
        match self.dispatch(&request.method, request.params).await {
            Ok(result) => RpcResponse {
                jsonrpc: "2.0".to_owned(),
                id: request.id,
                result: Some(result),
                error: None,
            },
            Err(error) => RpcResponse {
                jsonrpc: "2.0".to_owned(),
                id: request.id,
                result: None,
                error: Some(error),
            },
        }
    }

    fn recovered(&self) -> MutexGuard<'_, Option<Context>> {
        self.context
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn mounted(&self) -> Result<Context, KernelError> {
        self.recovered()
            .clone()
            .ok_or_else(|| KernelError::plugin("not_mounted", "rpc-acp plugin is not mounted"))
    }

    async fn dispatch(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        match method {
            "initialize" => initialize_result(),
            "session/new" => self.session_new(params).await,
            "session/list" => {
                self.call(services::SESSION, "list_sessions", Value::Null)
                    .await
            }
            "session/fork" => self.session_fork(params).await,
            "session/prompt" => self.session_prompt(params).await,
            "session/resume" => self.session_resume(params).await,
            "nacho/status" => {
                self.call(services::KERNEL_CONTROL, "status", Value::Null)
                    .await
            }
            "nacho/ui/snapshot" => self.call(services::UI, "get_snapshot", Value::Null).await,
            "nacho/ui/action" => self.ui_action(params).await,
            "nacho/events" => self.nacho_events(params).await,
            "nacho/workspace" => self.nacho_workspace(params).await,
            "nacho/plugin/load"
            | "nacho/plugin/load_file"
            | "nacho/plugin/reload"
            | "nacho/plugin/enable"
            | "nacho/plugin/disable"
            | "nacho/plugin/unload" => self.plugin(method, params).await,
            other => Err(RpcError {
                code: METHOD_NOT_FOUND,
                message: format!("method not found: {other}"),
            }),
        }
    }

    async fn plugin(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        match method {
            "nacho/plugin/load" => self.plugin_load(params).await,
            "nacho/plugin/load_file" => self.plugin_load_file(params).await,
            "nacho/plugin/reload" => self.plugin_reload(params).await,
            "nacho/plugin/enable" => self.plugin_enable(params).await,
            "nacho/plugin/disable" => self.plugin_disable(params).await,
            _ => self.plugin_unload(params).await,
        }
    }

    async fn call(&self, service: &str, method: &str, params: Value) -> Result<Value, RpcError> {
        let context = self.mounted().map_err(downstream)?;
        let input = Payload::json(&params).map_err(downstream)?;
        let output = context
            .call_service(service, method, input)
            .await
            .map_err(downstream)?;
        if output.body.is_empty() {
            return Ok(Value::Null);
        }
        output.parse_json().map_err(downstream)
    }

    async fn session_new(&self, params: Value) -> Result<Value, RpcError> {
        let request: NewSessionParams = decode(params)?;
        let id = match request.id {
            Some(id) => id,
            None => self.next_session_id().await?,
        };
        let payload = json!({ "id": id, "title": request.title });
        self.call(services::SESSION, "create_session", payload)
            .await
    }

    async fn next_session_id(&self) -> Result<String, RpcError> {
        let listed = self
            .call(services::SESSION, "list_sessions", Value::Null)
            .await?;
        let parsed: ListSessionsRes = serde_json::from_value(listed).map_err(invalid_downstream)?;
        let used: BTreeSet<String> = parsed.sessions.into_iter().map(|meta| meta.id).collect();
        let mut index = 1_u64;
        loop {
            let candidate = format!("session-{index}");
            if !used.contains(&candidate) {
                return Ok(candidate);
            }
            index += 1;
        }
    }

    async fn session_fork(&self, params: Value) -> Result<Value, RpcError> {
        let request: ForkSessionReq = decode(params)?;
        self.call(services::SESSION, "fork_session", json!(request))
            .await
    }

    async fn session_prompt(&self, params: Value) -> Result<Value, RpcError> {
        let request: SessionPromptReq = decode(params)?;
        let model_config = match request.model_config {
            Some(config) => config,
            None => self.resolve_active_model().await,
        };
        let _ = self
            .call(
                services::RUNTIMES,
                "set_thread_runtime",
                json!({ "session_id": &request.session_id, "runtime_id": "local" }),
            )
            .await;
        let turn = RunTurnReq {
            session_id: request.session_id,
            prompt: request.prompt,
            images: request.images,
            attachments: Vec::new(),
            model_config,
            max_steps: request.max_steps.unwrap_or(DEFAULT_MAX_STEPS),
            step_budget: None,
            supports_vision: None,
            context_window: None,
            expected_runtime_id: None,
        };
        self.call(services::LOOP, "run_turn", json!(turn)).await
    }

    async fn resolve_active_model(&self) -> ModelConfig {
        let Ok(value) = self.call(services::PROVIDERS, "resolve_model", Value::Null).await else {
            return mock_model();
        };
        let Ok(resolved) = serde_json::from_value::<nacho_contracts::providers::ResolveModelRes>(value)
        else {
            return mock_model();
        };
        if resolved.ready {
            resolved.config
        } else {
            mock_model()
        }
    }

    async fn session_resume(&self, params: Value) -> Result<Value, RpcError> {
        let request: ResumeReq = decode(params)?;
        self.call(services::LOOP, "resume", json!(request)).await
    }

    async fn ui_action(&self, params: Value) -> Result<Value, RpcError> {
        let request: UiActionReq = decode(params)?;
        self.call(services::UI, "dispatch_action", json!(request))
            .await
    }

    async fn nacho_events(&self, params: Value) -> Result<Value, RpcError> {
        let request: GetEventsReq = decode(params)?;
        self.call(services::SESSION, "get_events", json!(request))
            .await
    }

    async fn nacho_workspace(&self, params: Value) -> Result<Value, RpcError> {
        let request: SnapshotReq = decode(params)?;
        self.call(services::WORKSPACE, "snapshot", json!(request))
            .await
    }

    async fn plugin_load(&self, params: Value) -> Result<Value, RpcError> {
        let request: PluginLoadReq = decode(params)?;
        self.call(services::KERNEL_CONTROL, "load_plugin", json!(request))
            .await
    }

    async fn plugin_load_file(&self, params: Value) -> Result<Value, RpcError> {
        let request: PluginLoadFileReq = decode(params)?;
        self.call(services::KERNEL_CONTROL, "load_plugin_file", json!(request))
            .await
    }

    async fn plugin_reload(&self, params: Value) -> Result<Value, RpcError> {
        let request: PluginReloadReq = decode(params)?;
        self.call(services::KERNEL_CONTROL, "reload_plugin", json!(request))
            .await
    }

    async fn plugin_enable(&self, params: Value) -> Result<Value, RpcError> {
        let request: PluginToggleReq = decode(params)?;
        self.call(services::KERNEL_CONTROL, "enable_plugin", json!(request))
            .await
    }

    async fn plugin_disable(&self, params: Value) -> Result<Value, RpcError> {
        let request: PluginToggleReq = decode(params)?;
        self.call(services::KERNEL_CONTROL, "disable_plugin", json!(request))
            .await
    }

    async fn plugin_unload(&self, params: Value) -> Result<Value, RpcError> {
        let request: PluginUnloadReq = decode(params)?;
        self.call(services::KERNEL_CONTROL, "unload_plugin", json!(request))
            .await
    }
}

impl Default for RpcAcpPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl PluginInstance for RpcAcpPlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: ID.to_owned(),
            version: VERSION.to_owned(),
            provides: vec![services::RPC.to_owned()],
            requires: vec![
                services::SESSION.to_owned(),
                services::LOOP.to_owned(),
                services::WORKSPACE.to_owned(),
                services::UI.to_owned(),
            ],
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            ctx.provide_service(services::RPC)?;
            for topic in [
                topics::AGENT_STEP,
                topics::AGENT_THINKING,
                topics::AGENT_DELTA,
                topics::AGENT_TOOL_CALL,
                topics::AGENT_TOOL_RESULT,
                topics::AGENT_DONE,
                topics::AGENT_CANCELLED,
                topics::SESSION_EVENT,
                topics::UI_UPDATED,
            ] {
                ctx.subscribe(topic)?;
            }
            *self.recovered() = Some(ctx);
            Ok(())
        })
    }

    fn unmount<'a>(&'a self) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            self.recovered().take();
            Ok(())
        })
    }

    fn invoke_service<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async move {
            if service != services::RPC {
                return Err(KernelError::plugin(
                    "unknown_service",
                    format!("unsupported service {service}"),
                ));
            }
            if method != "handle" {
                return Err(KernelError::plugin(
                    "unknown_method",
                    format!("unsupported method rpc.{method}"),
                ));
            }
            let request: RpcRequest = input.parse_json()?;
            Payload::json(&self.handle_request(request).await)
        })
    }

    fn on_event<'a>(
        &'a self,
        topic: &'a str,
        data: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let payload = serde_json::from_slice(&data.body).unwrap_or(Value::Null);
            let notification = RpcNotification {
                jsonrpc: "2.0".to_owned(),
                method: NOTIFICATION_METHOD.to_owned(),
                params: json!({ "topic": topic, "data": payload }),
            };
            let _ = self.notifications.send(notification);
            Ok(())
        })
    }
}

fn initialize_result() -> Result<Value, RpcError> {
    let response = InitializeRes {
        protocol_version: "1".to_owned(),
        agent_name: "nacho".to_owned(),
        agent_version: "0.1.0".to_owned(),
        capabilities: vec![
            "sessions".to_owned(),
            "codemode".to_owned(),
            "hot-swap".to_owned(),
            "acp".to_owned(),
        ],
    };
    serde_json::to_value(&response).map_err(internal)
}

fn mock_model() -> ModelConfig {
    ModelConfig {
        provider: "mock".to_owned(),
        model: "mock-v1".to_owned(),
        base_url: None,
        api_key: None,
        max_tokens: None,
        reasoning_effort: None,
        account_id: None,
    }
}

fn decode<T: DeserializeOwned>(params: Value) -> Result<T, RpcError> {
    serde_json::from_value(params).map_err(|error| RpcError {
        code: INVALID_PARAMS,
        message: format!("invalid params: {error}"),
    })
}

fn downstream(error: KernelError) -> RpcError {
    let message = match error {
        KernelError::Plugin { message, .. } => message,
        other => other.to_string(),
    };
    RpcError {
        code: DOWNSTREAM_ERROR,
        message,
    }
}

fn invalid_downstream(error: serde_json::Error) -> RpcError {
    RpcError {
        code: DOWNSTREAM_ERROR,
        message: format!("invalid downstream payload: {error}"),
    }
}

fn internal(error: serde_json::Error) -> RpcError {
    RpcError {
        code: DOWNSTREAM_ERROR,
        message: format!("serialization error: {error}"),
    }
}
