mod api;
mod auth;
mod bundles;
mod catalog;
mod crypto;
mod host;
mod manifest;
mod model;
mod store;

#[cfg(target_arch = "wasm32")]
mod guest;

#[cfg(feature = "native")]
mod native;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_bundles;

#[cfg(feature = "native")]
pub use native::{PluginReposNativePlugin, read_official_index};
