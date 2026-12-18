#![cfg_attr(not(test), forbid(unsafe_code))]

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

pub mod cli;
pub mod completions;
pub mod daemon;
pub mod doctor;
pub mod formatters;
pub mod identity;
pub mod ingest;
pub mod json_codec;
pub mod launchd;
pub mod live;
pub mod openapi;
pub mod paths;
pub mod query;
pub mod repl;
pub mod skill;
pub mod stats;
pub mod storage;
pub mod timeutil;
pub mod trace;
pub mod update;
pub mod watch;

#[cfg(test)]
mod tests;
