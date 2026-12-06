#[cfg(target_arch = "wasm32")]
mod compute_cf;
mod compute_ops;
#[cfg(target_arch = "wasm32")]
mod container_cf;
mod daemon_files;
#[cfg(target_arch = "wasm32")]
mod exec_cf;
#[cfg(target_arch = "wasm32")]
mod http_cf;
#[cfg(target_arch = "wasm32")]
mod kernel_control_cf;
pub mod shell;
#[cfg(target_arch = "wasm32")]
mod storage_do;
#[cfg(target_arch = "wasm32")]
mod stream_cf;
#[cfg(test)]
mod tests_ensure;
#[cfg(test)]
mod tests_unpin;
#[cfg(target_arch = "wasm32")]
mod worker_app;
mod workspace_router;

#[cfg(target_arch = "wasm32")]
pub use worker_app::*;
