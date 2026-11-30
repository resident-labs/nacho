#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod api;
#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod driver;
#[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
mod guest;
#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod host;
#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod machine;
#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod manifest;
#[cfg(feature = "native")]
mod native;
#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod pre_model;
#[cfg(all(test, feature = "native"))]
mod pre_model_tests;
#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod store;
#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod system_prompt;
#[cfg(all(test, feature = "native"))]
mod system_prompt_tests;
#[cfg(all(test, feature = "native"))]
mod tests;

#[cfg(feature = "native")]
pub use native::DurableLoopNativePlugin;
