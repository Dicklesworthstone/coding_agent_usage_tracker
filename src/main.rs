//! caut - Coding Agent Usage Tracker
//!
//! CLI entry point.

#![forbid(unsafe_code)]
// The usage pipeline dispatches to one async fetcher per provider, which makes
// the command futures deep enough to overflow the default limit when
// `clippy::future_not_send` proves them `Send`.
#![recursion_limit = "256"]
#![warn(clippy::pedantic, clippy::nursery)]
#![allow(clippy::module_name_repetitions)]

use clap::Parser;
use std::process::ExitCode;

use caut::cli::{Cli, Commands};
use caut::core::logging;
use caut::storage::config::ResolvedOutput;

/// Build information embedded at compile time.
mod build_info {
    /// Build timestamp.
    #[expect(dead_code, reason = "reserved for future version display")]
    pub const BUILD_TIMESTAMP: &str = env!("VERGEN_BUILD_TIMESTAMP");
    /// Git SHA.
    pub const GIT_SHA: &str = env!("VERGEN_GIT_SHA");
    /// Whether the build is dirty.
    pub const GIT_DIRTY: &str = env!("VERGEN_GIT_DIRTY");
    /// Rustc version.
    #[expect(dead_code, reason = "reserved for future version display")]
    pub const RUSTC_SEMVER: &str = env!("VERGEN_RUSTC_SEMVER");
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();

    // Initialize logging
    let log_level = cli
        .log_level
        .as_deref()
        .and_then(logging::LogLevel::from_arg)
        .or_else(|| logging::parse_log_level_from_env().map(logging::LogLevel::from_tracing_level))
        .unwrap_or_default();
    let log_format = if cli.json_output {
        logging::LogFormat::Json
    } else {
        logging::parse_log_format_from_env().unwrap_or_default()
    };
    let log_file = logging::parse_log_file_from_env();
    logging::init(log_level, log_format, log_file, cli.verbose);

    let output_result = resolve_output(&cli);
    let output = output_result
        .as_ref()
        .copied()
        .unwrap_or_else(|_| ResolvedOutput::fallback(&cli));
    let format = output.format;
    let no_color = output.no_color;
    let pretty = output.pretty;
    let _rich_enabled = caut::rich::should_use_rich_output(format, no_color);

    if cli.debug_rich {
        let diagnostics = caut::rich::collect_rich_diagnostics(format, no_color);
        println!("{diagnostics}");
        return ExitCode::SUCCESS;
    }

    // Execute command
    let result = match output_result {
        Ok(output) => run(cli, output).await,
        Err(error) => Err(error),
    };

    match result {
        Ok(code) => code,
        Err(e) => {
            tracing::error!("{}", e);
            // Use rich error rendering (respects format, no_color, TTY, and pretty)
            let error_output = caut::render::error::render_error_full(&e, format, no_color, pretty);
            eprintln!("{error_output}");
            ExitCode::from(e.exit_code() as u8)
        }
    }
}

/// Report defaults apply to every report, while protocol output and recovery
/// commands remain available when unrelated output configuration is broken.
fn resolve_output(cli: &Cli) -> caut::Result<ResolvedOutput> {
    use caut::cli::alerts::AlertsCommand;
    use caut::cli::args::{BudgetAction, DaemonCommand, HistoryCommand};

    if matches!(
        &cli.command,
        None | Some(
            Commands::Mcp
                | Commands::AntigravityStatusline
                | Commands::ClaudeStatusline
                | Commands::Prompt(_)
                | Commands::Query(_)
                | Commands::Serve(_)
                | Commands::Dashboard(_)
                | Commands::Run(_)
                | Commands::History(HistoryCommand::Export(_))
                | Commands::Alerts(AlertsCommand::Export(_))
        )
    ) || matches!(&cli.command, Some(Commands::Usage { args, .. }) if args.tui)
        || matches!(&cli.command, Some(Commands::Status(args)) if args.quiet)
    {
        return Ok(ResolvedOutput::fallback(cli));
    }

    let resolved = ResolvedOutput::resolve(cli);
    let recovery_command = cli.debug_rich
        || matches!(
            &cli.command,
            Some(Commands::Config(_) | Commands::Doctor(_))
        )
        || matches!(
            &cli.command,
            Some(Commands::Daemon(
                DaemonCommand::Status { .. }
                    | DaemonCommand::Stop { .. }
                    | DaemonCommand::Logs { .. }
            ))
        )
        || matches!(
            &cli.command,
            Some(Commands::Budget(args)) if matches!(args.action, Some(BudgetAction::Init))
        );
    if recovery_command {
        Ok(resolved.unwrap_or_else(|_| ResolvedOutput::fallback(cli)))
    } else {
        resolved
    }
}

async fn run(cli: Cli, output: ResolvedOutput) -> caut::Result<ExitCode> {
    let format = output.format;
    let pretty = output.pretty;
    let no_color = output.no_color || !caut::util::env::should_use_color(output.no_color);

    match cli.command {
        // Default to usage command
        None => {
            print_quickstart();
            Ok(())
        }

        Some(Commands::Status(args)) => {
            return caut::cli::status::execute(&args, format, pretty)
                .await
                .map(ExitCode::from);
        }

        Some(Commands::Usage { args, codexbar }) => {
            // Preserve validation before entering a continuous monitor. Output
            // defaults were resolved separately so these failures use them too.
            caut::storage::config::Config::load_for_invocation()?;
            if codexbar {
                caut::cli::usage::execute_codexbar(&args, pretty).await
            } else {
                caut::cli::usage::execute(&args, format, pretty, no_color).await
            }
        }

        Some(Commands::AntigravityStatusline) => caut::providers::antigravity::capture_stdin(),

        Some(Commands::Forecast(args)) => caut::cli::forecast::execute(&args, format, pretty).await,

        Some(Commands::ClaudeStatusline) => caut::providers::claude::capture_statusline(),

        Some(Commands::Cost { args, codexbar }) => {
            if codexbar {
                caut::cli::cost::execute_codexbar(&args, pretty).await
            } else {
                caut::cli::cost::execute(&args, format, pretty, no_color).await
            }
        }

        Some(Commands::Budget(args)) => caut::cli::budget::execute(&args, format, pretty),

        Some(Commands::TokenAccounts(cmd)) => {
            caut::cli::token_accounts::execute(cmd, format, pretty).await
        }

        Some(Commands::Switch(cmd)) => caut::cli::switch::execute(&cmd, format, pretty),

        Some(Commands::Auth(cmd)) => caut::cli::auth::execute(&cmd, format, pretty).await,

        Some(Commands::Run(args)) => {
            return caut::cli::run::execute(&args, format, pretty).await;
        }

        Some(Commands::Accounts(cmd)) => caut::cli::accounts::execute(&cmd, format, pretty),

        Some(Commands::Alerts(command)) => caut::cli::alerts::execute(&command, format, pretty),

        Some(Commands::Doctor(args)) => {
            caut::cli::doctor::execute(&args, format, pretty, no_color).await
        }

        Some(Commands::History(cmd)) => caut::cli::history::execute(&cmd, format, pretty, no_color),

        Some(Commands::Prompt(args)) => caut::cli::prompt::execute(&args),

        Some(Commands::Session(args)) => {
            caut::cli::session::execute(&args, format, pretty, no_color).await
        }

        Some(Commands::Report(args)) => caut::cli::report::execute(&args, format, pretty, no_color),

        Some(Commands::Dashboard(args)) => {
            if args.daemon {
                caut::tui::run_daemon_dashboard(&args).await
            } else {
                let usage_args = args.to_usage_args();
                caut::tui::run_dashboard(&usage_args, args.interval).await
            }
        }

        Some(Commands::Serve(args)) => caut::cli::serve::execute(&args).await,

        Some(Commands::Daemon(cmd)) => caut::cli::daemon::execute(&cmd, format, pretty).await,

        Some(Commands::Query(args)) => caut::cli::query::execute(&args, pretty).await,

        Some(Commands::Config(cmd)) => caut::cli::config::execute(&cmd, format, pretty),

        Some(Commands::Mcp) => caut::cli::mcp::execute().await,
    }
    .map(|()| ExitCode::SUCCESS)
}

/// Print quickstart help when no command is given.
fn print_quickstart() {
    println!(
        r"caut - Coding Agent Usage Tracker

Track your LLM provider usage (Codex, Claude, Gemini, and more).

USAGE:
    caut [OPTIONS] <COMMAND>

COMMANDS:
    usage           Show usage for providers (default)
    status          Check public provider service status
    cost            Show local cost usage
    budget          Check calendar spending limits and alert thresholds
    session         Show session cost attribution
    dashboard       Launch interactive TUI dashboard
    serve           Start background HTTP server for programmatic queries
    query           Query a running caut server (prints JSON to stdout)
    history         Manage usage history and retention
    token-accounts  Manage token accounts
    auth            Refresh supported native CLI authentication
    accounts        Inspect observed accounts and saved quota history
    doctor          Diagnose caut setup and provider health
    prompt          Output usage for shell prompt integration

QUICK START:
    caut usage                    # Show usage for primary providers
    caut usage --provider all     # Show usage for all providers
    caut usage --status           # Include provider status
    caut status claude --quiet    # Get a service-health exit code
    caut dashboard                # Launch interactive TUI dashboard
    caut cost --provider claude   # Show Claude cost usage
    caut budget                   # Check configured daily/weekly/monthly spending
    caut session                  # Show last session cost attribution
    caut session --list           # List recent sessions with costs
    caut doctor                   # Check setup and provider health
    caut auth refresh codex       # Renew Codex CLI's native ChatGPT login

SHELL PROMPT INTEGRATION:
    caut prompt                   # Output for shell prompt (fast, cached)
    caut prompt --install bash    # Generate bash integration snippet

BACKGROUND SERVER (for plugins and scripts):
    caut serve                    # Start HTTP server on localhost:19485
    caut serve --port 8080        # Custom port
    caut query usage              # Query cached usage data (JSON)
    caut query cost               # Query cost data (JSON)
    caut query health             # Check server health

ROBOT MODE (for AI agents):
    caut usage --json             # JSON output
    caut usage --format md        # Markdown output

For more help: caut --help
"
    );

    // Print version info
    println!(
        "Version: {} ({}{})",
        env!("CARGO_PKG_VERSION"),
        &build_info::GIT_SHA[..7],
        if build_info::GIT_DIRTY == "true" {
            "-dirty"
        } else {
            ""
        }
    );
}
