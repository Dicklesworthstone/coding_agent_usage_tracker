//! CLI argument parsing and command dispatch.

pub mod accounts;
pub mod alerts;
pub mod args;
pub mod auth;
pub mod budget;
pub mod config;
pub mod cost;
pub mod daemon;
pub mod doctor;
pub mod forecast;
pub mod history;
pub mod mcp;
pub(crate) mod polling;
pub mod prompt;
pub mod query;
pub mod report;
mod rotation;
pub mod run;
pub mod serve;
pub mod session;
pub mod status;
pub mod switch;
pub mod token_accounts;
pub mod usage;
pub mod watch;

pub use args::{Cli, Commands, OutputFormat};
