use nacho_contracts::services;

pub(crate) const ID: &str = "nacho.compute.registry";
pub(crate) const VERSION: &str = "0.1.0";
pub(crate) const PROVIDES: [&str; 1] = [services::COMPUTE];
pub(crate) const REQUIRES: [&str; 1] = [services::STORAGE];
pub(crate) const PROVIDERS_NAMESPACE: &str = "compute_providers";
pub(crate) const PINS_NAMESPACE: &str = "compute_pins";
pub(crate) const OVERRIDES_NAMESPACE: &str = "compute_overrides";
pub(crate) const POOL_NAMESPACE: &str = "compute_pool";
pub(crate) const POOL_POLICY_KEY: &str = "policy";
