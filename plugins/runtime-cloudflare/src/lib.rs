#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod api;
#[cfg(feature = "native")]
mod cache;
#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod cancel;
#[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
mod guest;
#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod host;
#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod inventory;
#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod manifest;
#[cfg(feature = "native")]
mod native;
#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod provision;
#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod sandbox;
#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod store;
#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod sync;
#[cfg(all(test, feature = "native"))]
mod tests;

#[cfg(feature = "native")]
pub use native::RuntimeCloudflareNativePlugin;