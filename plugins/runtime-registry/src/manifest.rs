use nacho_contracts::services;

pub(crate) const ID: &str = "nacho.runtime.registry";
pub(crate) const VERSION: &str = "0.1.0";
pub(crate) const PROVIDES: [&str; 1] = [services::RUNTIMES];
pub(crate) const REQUIRES: [&str; 1] = [services::STORAGE];
pub(crate) const NAMESPACE: &str = "runtimes";
pub(crate) const THREADS_NAMESPACE: &str = "runtime_threads";
pub(crate) const SANDBOXES_NAMESPACE: &str = "runtime_sandboxes";
pub(crate) const TARGETS_KEY: &str = "targets";
pub(crate) const DEFAULT_KEY: &str = "default";
pub(crate) const LOCAL: &str = "local";
