use nacho_contracts::services;

pub(crate) const ID: &str = "nacho.compute.local";
pub(crate) const VERSION: &str = "0.1.0";
pub(crate) const SERVICE: &str = "service.compute.local";
pub(crate) const PROVIDER_ID: &str = "local-host";
pub(crate) const PROVIDES: [&str; 1] = [SERVICE];
pub(crate) const REQUIRES: [&str; 1] = [services::COMPUTE];
