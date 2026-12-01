pub mod acp_stdio;
mod auth;
pub mod capabilities;
pub mod files;
pub mod remote_http;
pub mod server;
pub mod wasm;
mod web;

pub use acp_stdio::{ACP_PROTOCOL_VERSION, serve_stdio, serve_stdio_lines};
pub use capabilities::{
    KernelControlPlugin, LocalEnvPlugin, LocalHttpPlugin, LocalWasmExecPlugin,
    LocalWorkspacePlugin, SqliteStoragePlugin,
};
pub use files::default_file_staging_dir;
pub use server::{
    boot_full_kernel, boot_full_kernel_with_options, build_router, build_router_with_staging_dir,
    build_router_with_token, serve, serve_with_token,
};
pub use wasm::WasmtimeLoader;
