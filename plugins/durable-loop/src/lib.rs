#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod api;
pub mod attachments;
#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod clear;
#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod commands;
#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod compact;
#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod driver;
#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod external;
#[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
mod guest;
#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod hooks;
#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod host;
#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod machine;
#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod manifest;
#[cfg(feature = "native")]
mod native;
#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod store;
#[cfg(all(test, feature = "native"))]
mod tests;

#[cfg(feature = "native")]
pub use native::DurableLoopNativePlugin;
