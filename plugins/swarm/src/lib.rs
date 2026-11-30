#[cfg(any(feature = "native", all(target_arch = "wasm32", target_os = "wasi")))]
mod api;
#[cfg(any(feature = "native", all(target_arch = "wasm32", target_os = "wasi")))]
mod board;
#[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
mod guest;
#[cfg(any(feature = "native", all(target_arch = "wasm32", target_os = "wasi")))]
mod host;
#[cfg(any(feature = "native", all(target_arch = "wasm32", target_os = "wasi")))]
mod manifest;
#[cfg(feature = "native")]
mod native;
#[cfg(any(feature = "native", all(target_arch = "wasm32", target_os = "wasi")))]
mod runtime;
#[cfg(any(feature = "native", all(target_arch = "wasm32", target_os = "wasi")))]
mod store;
#[cfg(any(feature = "native", all(target_arch = "wasm32", target_os = "wasi")))]
mod system_prompt;
#[cfg(all(test, feature = "native"))]
mod tests;
#[cfg(any(feature = "native", all(target_arch = "wasm32", target_os = "wasi")))]
mod tools;

#[cfg(feature = "native")]
pub use native::SwarmNativePlugin;
