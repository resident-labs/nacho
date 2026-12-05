use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::extract::State;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use nacho_contracts::protocol::{RpcError, RpcNotification, RpcRequest, RpcResponse};
use nacho_contracts::services;
use nacho_kernel::{Kernel, KernelError, KernelStatus, Payload};
use rpc_acp::RpcAcpPlugin;
use serde_json::Value;
use tokio::sync::broadcast;
use tokio::sync::mpsc;

use crate::WasmtimeLoader;
use crate::auth::WsTicketStore;
use crate::capabilities::{
    KernelControlPlugin, LocalBrowserAuthPlugin, LocalEnvPlugin, LocalHttpPlugin, LocalTimerPlugin,
    LocalWasmExecPlugin, LocalWorkspacePlugin, SqliteStoragePlugin,
};

const PARSE_ERROR: i32 = -32700;
const INTERNAL_ERROR: i32 = -32603;
const DOWNSTREAM_ERROR: i32 = -32000;
const OUTBOX_CAPACITY: usize = 512;

#[derive(Clone)]
pub(crate) struct AppState {
    pub(crate) kernel: Kernel,
    pub(crate) rpc: Arc<RpcAcpPlugin>,
    pub(crate) token: Option<Arc<String>>,
    pub(crate) ws_tickets: Arc<WsTicketStore>,
    pub(crate) file_staging_dir: PathBuf,
}

pub async fn boot_full_kernel(
    db_path: Option<&Path>,
) -> Result<(Kernel, Arc<RpcAcpPlugin>), KernelError> {
    boot_full_kernel_with_options(db_path, false).await
}

pub async fn boot_full_kernel_with_options(
    db_path: Option<&Path>,
    safe_mode: bool,
) -> Result<(Kernel, Arc<RpcAcpPlugin>), KernelError> {
    let loader = Arc::new(WasmtimeLoader::new(tokio::runtime::Handle::current())?);
    let kernel = Kernel::with_loader(loader);
    mount_host_capabilities(&kernel, db_path).await?;
    mount_standard_plugins(&kernel).await?;
    let rpc = Arc::new(RpcAcpPlugin::new());
    kernel
        .register_plugin(
            Arc::clone(&rpc) as Arc<dyn nacho_kernel::PluginInstance>,
            Payload::empty(),
        )
        .await?;
    if !safe_mode {
        crate::capabilities::kernel_control::apply_persisted_wasm(&kernel).await;
        crate::capabilities::kernel_control::apply_persisted_disabled(&kernel).await;
    }
    Ok((kernel, rpc))
}

async fn mount_host_capabilities(kernel: &Kernel, db_path: Option<&Path>) -> Result<(), KernelError> {
    let storage = match db_path {
        Some(path) => SqliteStoragePlugin::open(path)?,
        None => SqliteStoragePlugin::in_memory()?,
    };
    kernel.register_plugin(Arc::new(storage), Payload::empty()).await?;
    kernel.register_plugin(Arc::new(LocalHttpPlugin::new()), Payload::empty()).await?;
    kernel.register_plugin(Arc::new(LocalWasmExecPlugin::new()), Payload::empty()).await?;
    kernel
        .register_plugin(Arc::new(LocalEnvPlugin::new()), Payload::empty())
        .await?;
    kernel
        .register_plugin(Arc::new(LocalWorkspacePlugin::new()), Payload::empty())
        .await?;
    kernel
        .register_plugin(Arc::new(LocalBrowserAuthPlugin::new()), Payload::empty())
        .await?;
    kernel
        .register_plugin(Arc::new(LocalTimerPlugin::new(kernel.clone())), Payload::empty())
        .await?;
    kernel
        .register_plugin(Arc::new(KernelControlPlugin::new(kernel.clone())), Payload::empty())
        .await?;
    Ok(())
}

async fn mount_standard_plugins(kernel: &Kernel) -> Result<(), KernelError> {
    let core_plugins: Vec<Arc<dyn nacho_kernel::PluginInstance>> = vec![
        Arc::new(session_log::SessionLogNativePlugin::new()),
        Arc::new(llm::LlmNativePlugin::new()),
        Arc::new(nacho_codemode::CodeModeNativePlugin::new()),
        Arc::new(nacho_compute_registry::ComputeRegistryNativePlugin::new()),
        Arc::new(nacho_compute_local::ComputeLocalNativePlugin::new()),
        Arc::new(nacho_projects::ProjectsNativePlugin::new()),
        Arc::new(nacho_tools_core::ToolsCoreNativePlugin::new()),
        Arc::new(nacho_commands::CommandsNativePlugin::new()),
        Arc::new(nacho_durable_loop::DurableLoopNativePlugin::new()),
        Arc::new(nacho_orchestration::OrchestrationNativePlugin::new()),
        Arc::new(nacho_swarm::SwarmNativePlugin::new()),
        Arc::new(nacho_ui_registry::UiRegistryNativePlugin::new()),
        Arc::new(nacho_providers::ProvidersNativePlugin::new()),
        Arc::new(nacho_catalog_models_dev::CatalogModelsDevNativePlugin::new()),
        Arc::new(nacho_provider_anthropic::ProviderAnthropicNativePlugin::new()),
        Arc::new(nacho_provider_deepseek::ProviderDeepseekNativePlugin::new()),
        Arc::new(nacho_provider_openai::ProviderOpenaiNativePlugin::new()),
        Arc::new(nacho_provider_openrouter::ProviderOpenrouterNativePlugin::new()),
        Arc::new(nacho_provider_gemini::ProviderGeminiNativePlugin::new()),
        Arc::new(nacho_provider_ollama::ProviderOllamaNativePlugin::new()),
        Arc::new(nacho_provider_alibaba_token_plan::ProviderAlibabaTokenPlanNativePlugin::new()),
        Arc::new(nacho_provider_opencode_go::ProviderOpencodeGoNativePlugin::new()),
        Arc::new(nacho_accounts::AccountsNativePlugin::new()),
        Arc::new(nacho_github::GithubNativePlugin::new()),
        Arc::new(nacho_plugin_repos::PluginReposNativePlugin::new()),
        Arc::new(nacho_plugin_devtools::PluginDevtoolsNativePlugin::new()),
        Arc::new(nacho_runtime_registry::RuntimeRegistryNativePlugin::new()),
        Arc::new(nacho_runtime_local::RuntimeLocalNativePlugin::new()),
        Arc::new(nacho_runtime_cloudflare::RuntimeCloudflareNativePlugin::new()),
        Arc::new(nacho_ui_theme_obsidian::ThemeObsidianNativePlugin::new()),
        Arc::new(nacho_ui_shell::ShellNativePlugin::new()),
        Arc::new(nacho_ui_sidebar::SidebarNativePlugin::new()),
        Arc::new(nacho_ui_conversation::ConversationNativePlugin::new()),
        Arc::new(nacho_ui_workbench::WorkbenchNativePlugin::new()),
    ];
    for plugin in core_plugins {
        kernel.register_plugin(plugin, Payload::empty()).await?;
    }
    Ok(())
}

pub fn build_router(kernel: Kernel, rpc: Arc<RpcAcpPlugin>) -> Router {
    build_router_with_token(kernel, rpc, None)
}

pub fn build_router_with_token(
    kernel: Kernel,
    rpc: Arc<RpcAcpPlugin>,
    token: Option<String>,
) -> Router {
    build_router_with_staging_dir(
        kernel,
        rpc,
        token,
        crate::files::default_file_staging_dir(),
    )
}

pub fn build_router_with_staging_dir(
    kernel: Kernel,
    rpc: Arc<RpcAcpPlugin>,
    token: Option<String>,
    file_staging_dir: PathBuf,
) -> Router {
    let token = token
        .filter(|value| !value.trim().is_empty())
        .map(Arc::new);
    let state = AppState {
        kernel,
        rpc,
        token,
        ws_tickets: Arc::new(WsTicketStore::new()),
        file_staging_dir,
    };
    Router::new()
        .route("/status", get(status))
        .route("/rpc", post(rpc_dispatch))
        .route("/ws", get(upgrade))
        .route("/auth/ws-ticket", post(crate::auth::issue_ws_ticket))
        .merge(crate::remote_http::routes())
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            crate::auth::require_auth,
        ))
        .merge(crate::web::routes())
        .with_state(state)
}

pub async fn serve(
    addr: SocketAddr,
    kernel: Kernel,
    rpc: Arc<RpcAcpPlugin>,
) -> Result<(), std::io::Error> {
    serve_with_token(addr, kernel, rpc, None).await
}

pub async fn serve_with_token(
    addr: SocketAddr,
    kernel: Kernel,
    rpc: Arc<RpcAcpPlugin>,
    token: Option<String>,
) -> Result<(), std::io::Error> {
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, build_router_with_token(kernel, rpc, token)).await
}

async fn status(State(state): State<AppState>) -> Json<KernelStatus> {
    Json(state.kernel.status())
}

async fn rpc_dispatch(
    State(state): State<AppState>,
    Json(request): Json<RpcRequest>,
) -> Json<RpcResponse> {
    Json(dispatch_via_kernel(&state.kernel, request).await)
}

pub(crate) async fn dispatch_via_kernel(kernel: &Kernel, request: RpcRequest) -> RpcResponse {
    let id = request.id.clone();
    let input = match Payload::json(&request) {
        Ok(payload) => payload,
        Err(error) => return internal_failure(id, &error.to_string()),
    };
    match kernel.call_service(services::RPC, "handle", input).await {
        Ok(output) => match output.parse_json::<RpcResponse>() {
            Ok(response) => response,
            Err(error) => internal_failure(id, &error.to_string()),
        },
        Err(error) => RpcResponse {
            jsonrpc: "2.0".to_owned(),
            id,
            result: None,
            error: Some(RpcError {
                code: DOWNSTREAM_ERROR,
                message: error.to_string(),
            }),
        },
    }
}

async fn upgrade(State(state): State<AppState>, ws: WebSocketUpgrade) -> impl IntoResponse {
    ws.on_upgrade(move |socket| handle_socket(socket, state))
}

async fn handle_socket(socket: WebSocket, state: AppState) {
    let (sender, stream) = socket.split();
    let (outgoing, outbox) = mpsc::channel::<String>(OUTBOX_CAPACITY);
    let writer = tokio::spawn(write_outbox(sender, outbox));
    let forwarder = tokio::spawn(forward_notifications(
        state.rpc.subscribe_notifications(),
        outgoing.clone(),
    ));
    read_requests(state, stream, &outgoing).await;
    forwarder.abort();
    drop(outgoing);
    let _ = writer.await;
}

async fn write_outbox(
    mut sender: SplitSink<WebSocket, Message>,
    mut outbox: mpsc::Receiver<String>,
) {
    while let Some(text) = outbox.recv().await {
        if sender.send(Message::Text(text.into())).await.is_err() {
            break;
        }
    }
}

async fn forward_notifications(
    mut notifications: broadcast::Receiver<RpcNotification>,
    outgoing: mpsc::Sender<String>,
) {
    loop {
        match notifications.recv().await {
            Ok(notification) => {
                let Ok(text) = serde_json::to_string(&notification) else {
                    continue;
                };
                if outgoing.send(text).await.is_err() {
                    break;
                }
            }
            Err(broadcast::error::RecvError::Lagged(_)) => continue,
            Err(broadcast::error::RecvError::Closed) => break,
        }
    }
}

async fn read_requests(
    state: AppState,
    mut stream: SplitStream<WebSocket>,
    outgoing: &mpsc::Sender<String>,
) {
    while let Some(incoming) = stream.next().await {
        let text = match incoming {
            Ok(Message::Text(text)) => text.as_str().to_owned(),
            Ok(Message::Binary(bytes)) => match String::from_utf8(bytes.to_vec()) {
                Ok(text) => text,
                Err(_) => continue,
            },
            Ok(Message::Close(_)) | Err(_) => break,
            Ok(_) => continue,
        };
        let response = match serde_json::from_str::<RpcRequest>(&text) {
            Ok(request) => dispatch_via_kernel(&state.kernel, request).await,
            Err(error) => parse_error_response(&error.to_string()),
        };
        let Ok(serialized) = serde_json::to_string(&response) else {
            continue;
        };
        if outgoing.send(serialized).await.is_err() {
            break;
        }
    }
}

fn parse_error_response(detail: &str) -> RpcResponse {
    RpcResponse {
        jsonrpc: "2.0".to_owned(),
        id: None,
        result: None,
        error: Some(RpcError {
            code: PARSE_ERROR,
            message: format!("parse error: {detail}"),
        }),
    }
}

fn internal_failure(id: Option<Value>, detail: &str) -> RpcResponse {
    RpcResponse {
        jsonrpc: "2.0".to_owned(),
        id,
        result: None,
        error: Some(RpcError {
            code: INTERNAL_ERROR,
            message: format!("internal error: {detail}"),
        }),
    }
}
