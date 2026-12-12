pub mod catalog;
pub mod cli;
pub mod config;
pub mod detect;
pub mod engine;
pub mod error;
pub mod fleet;
pub mod model;
pub mod net;
pub mod paths;
pub mod platform;
pub mod providers;
pub mod redact;
pub mod timeutil;
pub mod tui;
pub mod versions;

pub const AIUP_VERSION: &str = env!("AIUP_VERSION");
pub const CATALOG_MANIFEST_SHA256: &str = env!("CATALOG_MANIFEST_SHA256");
