use nacho_contracts::services;

pub(crate) const ID: &str = "nacho.runtime.cloudflare";
pub(crate) const VERSION: &str = "0.1.0";
pub(crate) const SERVICE: &str = "service.runtime.cloudflare";
pub(crate) const COMPUTE_SERVICE: &str = "service.compute.cloudflare";
pub(crate) const RUNTIME_ID: &str = "cloudflare";
pub(crate) const COMPUTE_PROVIDER_ID: &str = "cloudflare";
pub(crate) const PROVIDES: [&str; 2] = [SERVICE, COMPUTE_SERVICE];
pub(crate) const REQUIRES: [&str; 4] = [
    services::STORAGE,
    services::RUNTIMES,
    services::COMPUTE,
    services::HTTP,
];
pub(crate) const NAMESPACE: &str = "runtime_cf";
pub(crate) const CONFIG_KEY: &str = "config";
pub(crate) const DEPLOYMENT_KEY: &str = "deployment";
pub(crate) const INVENTORY_KEY: &str = "inventory";
pub(crate) const LOCAL: &str = "local";
