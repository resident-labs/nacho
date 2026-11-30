use nacho_contracts::services;

pub(crate) const ID: &str = "nacho.prompt-diff";
pub(crate) const VERSION: &str = "0.1.0";
pub(crate) const PROVIDES: [&str; 0] = [];
pub(crate) const REQUIRES: [&str; 1] = [services::STORAGE];
