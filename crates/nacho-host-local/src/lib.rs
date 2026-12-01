pub mod acp_stdio;
pub mod auth;
pub mod capabilities;
pub mod remote_http;
pub mod server;
pub mod wasm;
mod web;

pub use acp_stdio::{ACP_PROTOCOL_VERSION, serve_stdio, serve_stdio_lines};
pub use auth::{AuthDecision, RequestAuthorizer, StaticTokenAuthorizer};
pub use capabilities::{
    KernelControlPlugin, LocalEnvPlugin, LocalHttpPlugin, LocalWasmExecPlugin,
    LocalWorkspacePlugin, SqliteStoragePlugin,
};
pub use server::{
    boot_full_kernel, boot_full_kernel_with_options, build_router, build_router_with_authorizer,
    build_router_with_token, serve, serve_with_token,
};
pub use wasm::WasmtimeLoader;
