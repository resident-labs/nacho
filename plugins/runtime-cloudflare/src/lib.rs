#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod api;
#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod auth;
#[cfg(feature = "native")]
mod cache;
#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod cancel;
#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod compute_proxy;
#[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
mod guest;
#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod host;
#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod inventory;
#[cfg(feature = "native")]
mod login_proc;
#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod manifest;
#[cfg(feature = "native")]
mod native;
#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod provision;
#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod store;
#[cfg(all(feature = "native", not(target_arch = "wasm32")))]
pub mod export_changes;
#[cfg(all(feature = "native", not(target_arch = "wasm32")))]
pub mod hydrate_repo;
#[cfg(all(feature = "native", not(target_arch = "wasm32")))]
mod import_file;
#[cfg(all(feature = "native", not(target_arch = "wasm32")))]
pub mod stream_exec;
#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod sync;
#[cfg(all(test, feature = "native"))]
mod tests;

#[cfg(feature = "native")]
pub use native::RuntimeCloudflareNativePlugin;
#[cfg(all(feature = "native", not(target_arch = "wasm32")))]
pub use export_changes::{
    ExportChangeEntry, ExportChangesReq, ExportChangesRes, MarkPublishedReq, MarkPublishedRes,
};
#[cfg(all(feature = "native", not(target_arch = "wasm32")))]
pub use hydrate_repo::{
    CheckoutProbeState, HydrateRepoReq, HydrateRepoRes, HydrateRepoStatus, ProbeRepoReq,
    ProbeRepoRes,
};
#[cfg(all(feature = "native", not(target_arch = "wasm32")))]
pub use import_file::{ImportFileReq, ImportFileRes};
#[cfg(all(feature = "native", not(target_arch = "wasm32")))]
pub use stream_exec::{
    ExportFileReq, ExportFileRes, HostStreamCommand, SandboxExecStream, SandboxIdentity,
    SandboxStreamEvent, StreamExecError, StreamExecOpenReq, StreamExecStart, StreamTerminal,
};
