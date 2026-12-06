#[cfg(any(feature = "native", all(target_arch = "wasm32", target_os = "wasi")))]
mod api;
#[cfg(any(feature = "native", all(target_arch = "wasm32", target_os = "wasi")))]
mod client;
#[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
mod guest;
#[cfg(any(feature = "native", all(target_arch = "wasm32", target_os = "wasi")))]
mod host;
#[cfg(any(feature = "native", all(target_arch = "wasm32", target_os = "wasi")))]
mod manifest;
#[cfg(feature = "native")]
mod native;
#[cfg(any(feature = "native", all(target_arch = "wasm32", target_os = "wasi")))]
mod ops;
#[cfg(any(feature = "native", all(target_arch = "wasm32", target_os = "wasi")))]
mod store;
#[cfg(all(test, feature = "native"))]
mod tests;
#[cfg(all(test, feature = "native"))]
mod tests_url_safety;
#[cfg(any(feature = "native", all(target_arch = "wasm32", target_os = "wasi")))]
mod tools;
#[cfg(any(feature = "native", all(target_arch = "wasm32", target_os = "wasi")))]
mod url;

#[cfg(feature = "native")]
pub use native::GithubNativePlugin;
