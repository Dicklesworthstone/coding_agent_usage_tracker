//! Standalone stdio entry point for clients that launch an MCP server by name.

#![forbid(unsafe_code)]

use std::process::ExitCode;

use caut::core::logging;
use clap::Parser;

/// Serve caut's usage, account and reporting tools over MCP on stdin/stdout.
#[derive(Parser)]
#[command(name = "caut-mcp", version)]
struct Args {}

#[tokio::main]
async fn main() -> ExitCode {
    Args::parse();
    logging::init(
        logging::parse_log_level_from_env()
            .map(logging::LogLevel::from_tracing_level)
            .unwrap_or_default(),
        logging::parse_log_format_from_env().unwrap_or_default(),
        logging::parse_log_file_from_env(),
        false,
    );
    match caut::cli::mcp::execute().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::from(error.exit_code() as u8)
        }
    }
}
