use nacho_contracts::services;

pub(crate) const ID: &str = "nacho.runtime.local";
pub(crate) const VERSION: &str = "0.1.0";
pub(crate) const SERVICE: &str = "service.runtime.local";
pub(crate) const RUNTIME_ID: &str = "local";
pub(crate) const PROVIDES: [&str; 1] = [SERVICE];
pub(crate) const REQUIRES: [&str; 3] = [services::RUNTIMES, services::LOOP, services::COMPUTE];