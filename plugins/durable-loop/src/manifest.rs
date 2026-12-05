use nacho_contracts::services;

pub(crate) const ID: &str = "nacho.durable-loop";
pub(crate) const VERSION: &str = "0.1.0";
pub(crate) const PROVIDES: [&str; 1] = [services::LOOP];
pub(crate) const REQUIRES: [&str; 2] = [services::SESSION, services::LLM];
