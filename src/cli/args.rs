//! CLI argument definitions using clap.
//!
//! Matches `CodexBar` CLI semantics.
//! See `EXISTING_CODEXBAR_STRUCTURE.md` section 2.

use clap::{Parser, Subcommand, ValueEnum};

/// Coding Agent Usage Tracker - Monitor LLM provider usage.
#[derive(Parser, Debug)]
#[command(name = "caut")]
#[command(author, version, about, long_about = None)]
#[command(propagate_version = true)]
#[allow(clippy::struct_excessive_bools)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Commands>,

    // === Global flags ===
    /// Output format (defaults to configuration, then human)
    #[arg(long, value_enum, global = true)]
    pub format: Option<OutputFormat>,

    /// Shorthand for --format json
    #[arg(long, global = true)]
    pub json: bool,

    /// Pretty-print JSON output
    #[arg(long, global = true)]
    pub pretty: bool,

    /// Disable colored output
    #[arg(long, global = true)]
    pub no_color: bool,

    /// Log level
    #[arg(long, value_name = "LEVEL", global = true)]
    pub log_level: Option<String>,

    /// Emit JSONL logs to stderr
    #[arg(long, global = true)]
    pub json_output: bool,

    /// Verbose output (sets log level to debug)
    #[arg(short, long, global = true)]
    pub verbose: bool,

    /// Print rich output diagnostics and exit
    #[arg(long, global = true)]
    pub debug_rich: bool,
}

impl Cli {
    /// Explicit output selection, including flags that require JSON.
    /// An omitted format remains distinct from an explicit `--format human`.
    #[must_use]
    pub const fn explicit_format(&self) -> Option<OutputFormat> {
        if self.json
            || matches!(
                self.command,
                Some(
                    Commands::Usage { codexbar: true, .. } | Commands::Cost { codexbar: true, .. }
                )
            )
        {
            Some(OutputFormat::Json)
        } else {
            self.format
        }
    }

    /// Resolve output from CLI flags alone, before environment or config defaults.
    #[must_use]
    pub const fn effective_format(&self) -> OutputFormat {
        match self.explicit_format() {
            Some(format) => format,
            None => OutputFormat::Human,
        }
    }
}

/// Available commands.
#[derive(Subcommand, Debug)]
pub enum Commands {
    /// Show usage for providers (default command)
    Usage {
        #[command(flatten)]
        args: UsageArgs,
        /// Emit a CodexBar-compatible JSON array
        #[arg(long, conflicts_with_all = ["watch", "tui"])]
        codexbar: bool,
    },

    /// Forecast quota exhaustion from live usage and the selected account's history
    Forecast(crate::cli::forecast::ForecastArgs),

    /// Capture a quota observation from Antigravity CLI's status line on stdin
    AntigravityStatusline,

    /// Capture Claude Code quota JSON from stdin and print a compact status line
    ClaudeStatusline,

    /// Check public provider service status without signing in
    Status(StatusArgs),

    /// Show local cost usage
    Cost {
        #[command(flatten)]
        args: CostArgs,
        /// Emit a CodexBar-compatible JSON array
        #[arg(long)]
        codexbar: bool,
    },

    /// Check calendar cost budgets against local response usage
    #[command(visible_alias = "budgets")]
    Budget(BudgetArgs),

    /// Show session cost attribution
    Session(SessionArgs),

    /// Compare weekly, monthly or custom-period native usage and API cost estimates
    Report(crate::cli::report::ReportArgs),

    /// Manage usage history and retention
    #[command(subcommand)]
    History(HistoryCommand),

    /// Manage token accounts
    #[command(subcommand)]
    TokenAccounts(TokenAccountsCommand),

    /// Inspect account selection changes and failed switch attempts
    #[command(subcommand)]
    Switch(crate::cli::switch::SwitchCommand),

    /// Maintain a provider's native CLI authentication
    #[command(subcommand)]
    Auth(crate::cli::auth::AuthCommand),

    /// Run Codex with a verified linked account's native home
    Run(crate::cli::run::RunArgs),

    /// Inspect and manage accounts discovered in saved usage history
    #[command(subcommand)]
    Accounts(AccountsCommand),

    /// Inspect and export recorded quota alerts
    #[command(subcommand)]
    Alerts(crate::cli::alerts::AlertsCommand),

    /// Diagnose caut setup and provider health
    Doctor(DoctorArgs),

    /// Output usage for shell prompt integration (fast, cached)
    Prompt(PromptArgs),

    /// Launch interactive TUI dashboard
    Dashboard(DashboardArgs),

    /// Start a background HTTP server for programmatic queries
    Serve(ServeArgs),

    /// Manage the usage monitor as a background process
    #[command(subcommand)]
    Daemon(DaemonCommand),

    /// Query a running caut server and print JSON to stdout
    Query(QueryArgs),

    /// Inspect or create the config file
    #[command(subcommand)]
    Config(ConfigCommand),

    /// Run a Model Context Protocol server on stdio for AI agents
    /// (e.g. `claude mcp add caut -- caut mcp`)
    Mcp,
}

/// Manage the historical account registry, independently of provider logins.
#[derive(Subcommand, Debug)]
pub enum AccountsCommand {
    /// Analyze observed fleet utilization, rotation outcomes and candidates to verify
    Analytics(crate::cli::accounts::analytics::AnalyticsArgs),
    /// List observed accounts and their latest saved usage
    List {
        /// Filter by provider
        #[arg(short, long, value_name = "PROVIDER")]
        provider: Option<String>,

        /// Include deactivated accounts
        #[arg(long)]
        all: bool,
    },
    /// Show an account's complete latest observation and recent history
    Show {
        /// Exact account ID, email, or label (ambiguous names are rejected)
        account: String,

        /// Restrict account selection to a provider
        #[arg(short, long, value_name = "PROVIDER")]
        provider: Option<String>,

        /// Number of recent observations to include (1-1000)
        #[arg(short, long, default_value = "10", value_parser = clap::value_parser!(u16).range(1..=1000))]
        limit: u16,
    },
    /// Set a persistent display label; --clear restores the observed label
    Label {
        /// Exact account ID, email, or current label
        account: String,

        /// New display label
        #[arg(required_unless_present = "clear", conflicts_with = "clear")]
        label: Option<String>,

        /// Remove the user label and restore the latest observed label
        #[arg(long)]
        clear: bool,

        /// Restrict account selection to a provider
        #[arg(short, long, value_name = "PROVIDER")]
        provider: Option<String>,
    },
    /// Hide an account from the default list without removing history
    /// (the next successful observation reactivates it)
    Deactivate {
        /// Exact account ID, email, or label
        account: String,

        /// Restrict account selection to a provider
        #[arg(short, long, value_name = "PROVIDER")]
        provider: Option<String>,
    },
    /// Show a deactivated account in the default list again
    Reactivate {
        /// Exact account ID, email, or label
        account: String,

        /// Restrict account selection to a provider
        #[arg(short, long, value_name = "PROVIDER")]
        provider: Option<String>,
    },
}

/// Config subcommands.
#[derive(Subcommand, Debug)]
pub enum ConfigCommand {
    /// Import preferences from another application
    #[command(subcommand)]
    Import(ConfigImportCommand),
    /// Print the config file path
    Path,
    /// Print the effective configuration (file contents merged with defaults)
    Show,
    /// Write a commented starter config file
    Init {
        /// Overwrite an existing config file
        #[arg(long)]
        force: bool,
    },
}

/// Supported configuration import sources.
#[derive(Subcommand, Debug)]
pub enum ConfigImportCommand {
    /// Import ordered provider preferences from `CodexBar`
    Codexbar {
        /// Read this `CodexBar` `config.json` instead of discovering it
        #[arg(long, value_name = "PATH")]
        file: Option<std::path::PathBuf>,
    },
}

/// History subcommands.
#[derive(Subcommand, Debug)]
pub enum HistoryCommand {
    /// Display usage history with trend visualization
    Show(HistoryShowArgs),
    /// Analyze account quota observations by UTC hour, weekday, week of month, or month
    Patterns(crate::cli::history::patterns::PatternArgs),
    /// Find unusual quota-consumption spikes in retained account observations
    Anomalies(crate::cli::history::anomalies::AnomalyArgs),
    /// Prune old history data according to retention policy
    Prune(HistoryPruneArgs),
    /// Show history database statistics
    Stats,
    /// Export detailed observations to JSON or CSV
    Export(HistoryExportArgs),
    /// Copy the entire history database, including compacted data, to a new SQLite file
    Backup {
        /// New backup file path
        #[arg(short, long, value_name = "PATH")]
        output: std::path::PathBuf,
    },
    /// Rebuild known history indexes into a verified new SQLite file
    Repair {
        /// New repaired file path; the current history database is preserved
        #[arg(short, long, value_name = "PATH")]
        output: std::path::PathBuf,
    },
}

/// Arguments for `history show`.
#[derive(Parser, Debug)]
pub struct HistoryShowArgs {
    /// Provider to show history for (defaults to all)
    #[arg(short, long, value_name = "PROVIDER")]
    pub provider: Option<String>,

    /// Select one account by registry ID, exact email, or exact label
    #[arg(long, requires = "provider", value_name = "ACCOUNT")]
    pub account: Option<String>,

    /// Number of days to show (default: 7)
    #[arg(short, long, value_name = "DAYS", default_value = "7")]
    pub days: u32,

    /// Use ASCII characters instead of Unicode
    #[arg(long)]
    pub ascii: bool,
}

/// Arguments for `history prune`.
#[derive(Parser, Debug)]
pub struct HistoryPruneArgs {
    /// Preview what would be deleted without making changes
    #[arg(long)]
    pub dry_run: bool,

    /// Expire session receipts and compact detailed snapshots older than this many days
    #[arg(long, value_name = "DAYS")]
    pub keep_days: Option<i64>,

    /// Days to keep daily aggregates (default: unlimited)
    #[arg(long, value_name = "DAYS")]
    pub keep_aggregates: Option<i64>,

    /// Maximum database size in MB (default: unlimited)
    #[arg(long, value_name = "MB")]
    pub max_size_mb: Option<u64>,
}

/// Arguments for `history export`.
#[derive(Parser, Debug)]
// Reserve the inherited global ID with its original value type. Export's
// differently typed --format then has its own ID without a duplicate long flag.
#[command(arg(
    clap::Arg::new("format")
        .long("output-format")
        .hide(true)
        .value_parser(clap::value_parser!(OutputFormat))
))]
pub struct HistoryExportArgs {
    /// Export format (json or csv)
    #[arg(
        id = "history_export_format",
        short = 'f',
        long = "format",
        value_name = "FORMAT",
        default_value = "json"
    )]
    pub format: ExportFormat,

    /// Output file path (defaults to stdout)
    #[arg(short, long, value_name = "PATH")]
    pub output: Option<std::path::PathBuf>,

    /// Start date (RFC3339 or YYYY-MM-DD)
    #[arg(long, value_name = "DATE")]
    pub since: Option<String>,

    /// End date (RFC3339 or YYYY-MM-DD)
    #[arg(long, value_name = "DATE")]
    pub until: Option<String>,

    /// Filter by provider
    #[arg(short, long, value_name = "PROVIDER")]
    pub provider: Option<String>,

    /// Export only this account's observations (registry ID, exact email, or exact label)
    #[arg(long, requires = "provider", value_name = "ACCOUNT")]
    pub account: Option<String>,

    /// Maximum number of rows to export
    #[arg(short, long, value_name = "N")]
    pub limit: Option<usize>,
}

/// Export format for history data.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ExportFormat {
    #[default]
    Json,
    Csv,
}

impl std::str::FromStr for ExportFormat {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "json" => Ok(Self::Json),
            "csv" => Ok(Self::Csv),
            _ => Err(format!("Unknown export format: {s}. Use 'json' or 'csv'.")),
        }
    }
}

impl std::fmt::Display for ExportFormat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Json => write!(f, "json"),
            Self::Csv => write!(f, "csv"),
        }
    }
}

/// Arguments for the public service status command.
#[derive(Parser, Debug)]
pub struct StatusArgs {
    /// Provider name, "both", or "all"
    #[arg(default_value = "all", value_name = "PROVIDER")]
    pub provider: String,

    /// Bypass the one-minute status cache
    #[arg(long)]
    pub refresh: bool,

    /// Print nothing and return the aggregate status as an exit code
    #[arg(long, short)]
    pub quiet: bool,
}

/// Arguments for the `usage` command.
#[derive(Parser, Debug, Clone)]
#[allow(clippy::struct_excessive_bools)]
pub struct UsageArgs {
    /// Provider to query (name, "both", or "all")
    #[arg(long, value_name = "PROVIDER")]
    pub provider: Option<String>,

    /// Account label to use
    #[arg(long, value_name = "LABEL")]
    pub account: Option<String>,

    /// Account index to use (1-based)
    #[arg(long, value_name = "N")]
    pub account_index: Option<usize>,

    /// Query every saved account of each selected provider.
    /// Providers without saved accounts use their local credentials.
    #[arg(long)]
    pub all_accounts: bool,

    /// Hide credits in text output
    #[arg(long)]
    pub no_credits: bool,

    /// Fetch provider status
    #[arg(long)]
    pub status: bool,

    /// Read the last saved observation without contacting providers.
    #[arg(long)]
    pub offline: bool,

    /// Data source (auto, web, cli, oauth, api, local)
    #[arg(long, value_name = "SOURCE")]
    pub source: Option<String>,

    /// Shorthand for --source web
    #[arg(long)]
    pub web: bool,

    /// Timeout per provider fetch in seconds (overrides defaults)
    #[arg(long, value_name = "SECONDS")]
    pub timeout: Option<u64>,

    /// Web fetch timeout in seconds
    #[arg(long, value_name = "SECONDS")]
    pub web_timeout: Option<u64>,

    /// Dump HTML for web debugging
    #[arg(long, hide = true)]
    pub web_debug_dump_html: bool,

    /// Run in watch mode, continuously updating display.
    #[arg(long, short = 'w')]
    pub watch: bool,

    /// Interval between updates in seconds (default: 30).
    #[arg(long, default_value = "30")]
    pub interval: u64,

    /// Use TUI dashboard mode (interactive terminal UI with ratatui).
    /// Implies --watch mode.
    #[arg(long, short = 't')]
    pub tui: bool,
}

impl Default for UsageArgs {
    fn default() -> Self {
        Self {
            provider: None,
            account: None,
            account_index: None,
            all_accounts: false,
            no_credits: false,
            status: false,
            offline: false,
            source: None,
            web: false,
            timeout: None,
            web_timeout: None,
            web_debug_dump_html: false,
            watch: false,
            interval: 30,
            tui: false,
        }
    }
}

impl UsageArgs {
    /// Validate argument combinations.
    ///
    /// # Errors
    /// Returns an error if conflicting flags are used (e.g., `--all-accounts`
    /// with `--account`) or if invalid values are provided (e.g., zero timeout).
    pub fn validate(&self) -> crate::error::Result<()> {
        use crate::error::CautError;

        // --all-accounts conflicts with --account and --account-index
        if self.all_accounts && (self.account.is_some() || self.account_index.is_some()) {
            return Err(CautError::AllAccountsConflict);
        }

        if self.account_index == Some(0) {
            return Err(CautError::Config(
                "--account-index is 1-based; use 1 for the first account".to_string(),
            ));
        }

        if let Some(source) = self.source.as_deref()
            && crate::core::fetch_plan::SourceMode::from_arg(source).is_none()
        {
            return Err(CautError::Config(format!(
                "Unknown --source '{source}'. Valid values: {}",
                crate::core::fetch_plan::SourceMode::ARG_VALUES
            )));
        }

        if self.timeout == Some(0) {
            return Err(CautError::Config(
                "Timeout must be greater than 0 seconds".to_string(),
            ));
        }

        if self.web_timeout == Some(0) {
            return Err(CautError::Config(
                "Web timeout must be greater than 0 seconds".to_string(),
            ));
        }

        if self.watch && self.interval == 0 {
            return Err(CautError::Config(
                "Watch interval must be greater than 0 seconds".to_string(),
            ));
        }

        Ok(())
    }

    /// Get effective source mode.
    #[must_use]
    pub fn effective_source(&self) -> crate::core::fetch_plan::SourceMode {
        use crate::core::fetch_plan::SourceMode;

        if self.web {
            return SourceMode::Web;
        }

        self.source
            .as_deref()
            .and_then(SourceMode::from_arg)
            .unwrap_or_default()
    }

    /// Resolve timeout override (CLI --timeout takes precedence over --web-timeout).
    #[must_use]
    pub fn effective_timeout_override(&self) -> Option<u64> {
        self.timeout.or(self.web_timeout)
    }
}

/// Arguments for calendar cost budget status and checks.
#[derive(Parser, Debug, Default)]
pub struct BudgetArgs {
    /// Omit the subcommand to show current budget status
    #[command(subcommand)]
    pub action: Option<BudgetAction>,

    /// Provider(s) to inspect (default: local cost providers and configured providers)
    #[arg(short, long, value_name = "PROVIDER", global = true)]
    pub provider: Option<String>,

    /// Budget file (default: `CAUT_BUDGETS` or the config directory's budgets.toml)
    #[arg(long, value_name = "PATH", global = true)]
    pub config: Option<std::path::PathBuf>,

    /// Fail unless configured dollar budgets are complete and below all alert thresholds
    #[arg(long, global = true)]
    pub check: bool,
}

/// Optional budget actions; status is the default.
#[derive(Subcommand, Debug)]
pub enum BudgetAction {
    /// Show costs, limits, coverage, alerts and calendar reset times
    Status,
    /// Create a commented starter file without overwriting an existing one
    Init,
}

/// Arguments for the `cost` command.
#[derive(Parser, Debug)]
pub struct CostArgs {
    /// Provider to query (name, "both", or "all")
    #[arg(long, value_name = "PROVIDER")]
    pub provider: Option<String>,

    /// Refresh cached cost data
    #[arg(long)]
    pub refresh: bool,
}

/// Arguments for the `doctor` command.
#[derive(Parser, Debug)]
pub struct DoctorArgs {
    /// Only check specific provider(s)
    #[arg(short, long, value_name = "PROVIDER", conflicts_with = "local")]
    pub provider: Option<Vec<String>>,

    /// Check local storage and the monitor without contacting provider APIs
    #[arg(long)]
    pub local: bool,

    /// Inspect the monitor registered in this discovery file
    #[arg(long, value_name = "PATH")]
    pub pid_file: Option<std::path::PathBuf>,

    /// Read the monitor's HTTP bearer token from this file (otherwise `CAUT_API_TOKEN`)
    #[arg(long, value_name = "PATH")]
    pub api_token_file: Option<std::path::PathBuf>,

    /// Timeout for each provider, storage, and monitor check in seconds
    #[arg(long, default_value = "5")]
    pub timeout: u64,
}

/// Arguments for the `prompt` command.
#[derive(Parser, Debug)]
pub struct PromptArgs {
    /// Provider to show (defaults to primary configured provider)
    #[arg(short, long, value_name = "PROVIDER")]
    pub provider: Option<String>,

    /// Output format
    #[arg(long, value_enum, default_value = "compact")]
    pub prompt_format: PromptFormat,

    /// Include ANSI color codes
    #[arg(long)]
    pub color: bool,

    /// Disable ANSI color codes
    #[arg(long)]
    pub no_color: bool,

    /// Maximum cache age in seconds before showing empty (default: 60)
    /// Only used when --strict-freshness is enabled.
    #[arg(long, value_name = "SECONDS", default_value = "60")]
    pub cache_max_age: u64,

    /// Strict freshness mode: show nothing if cache exceeds `max_age`.
    /// Without this flag, stale data is shown with a staleness indicator (~/?).
    #[arg(long)]
    pub strict_freshness: bool,

    /// Generate shell integration snippet and exit
    #[arg(long, value_enum)]
    pub install: Option<ShellType>,
}

/// Arguments for the `dashboard` command.
#[derive(Parser, Debug)]
pub struct DashboardArgs {
    /// Provider to query/filter (name, "both", or "all"; daemon defaults to all)
    #[arg(long, value_name = "PROVIDER")]
    pub provider: Option<String>,

    /// Data source (auto, web, cli, oauth, api, local)
    #[arg(long, value_name = "SOURCE", conflicts_with = "daemon")]
    pub source: Option<String>,

    /// Interval between updates in seconds (default: 30)
    #[arg(long, default_value = "30", value_parser = clap::value_parser!(u64).range(1..))]
    pub interval: u64,

    /// Show all saved account observations from a running caut daemon
    #[arg(long)]
    pub daemon: bool,

    /// Discover a separate daemon instance from its server discovery file
    #[arg(long, value_name = "PATH", requires = "daemon")]
    pub pid_file: Option<std::path::PathBuf>,

    /// Read the daemon bearer token from this file (otherwise `CAUT_API_TOKEN`)
    #[arg(long, value_name = "PATH", requires = "daemon")]
    pub api_token_file: Option<std::path::PathBuf>,
}

/// UTC calendar buckets for recorded session activity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionTimeGrouping {
    /// Combine responses from the same hour of the day (00 through 23 UTC)
    Hour,
    /// Combine responses from the same weekday (Monday through Sunday UTC)
    Weekday,
}

/// Arguments for the `session` command.
#[derive(Parser, Debug, Clone, Default)]
#[allow(clippy::struct_excessive_bools)] // Clap switches; report modes are mutually exclusive.
pub struct SessionArgs {
    /// Show a session from any date by ID (unique partial match supported)
    #[arg(long, value_name = "ID", conflicts_with_all = ["list", "by_project", "by_model", "by_time"])]
    pub id: Option<String>,

    /// List recent sessions across all history, newest first
    #[arg(long, short = 'l', conflicts_with_all = ["by_project", "by_model", "by_time"])]
    pub list: bool,

    /// Show usage recorded since local midnight (not entire resumed sessions)
    #[arg(long, conflicts_with_all = ["since", "until"])]
    pub today: bool,

    /// Include usage at or after this local date or RFC 3339 timestamp
    #[arg(long, value_name = "DATE")]
    pub since: Option<String>,

    /// Include usage before this timestamp, or through this entire local date
    #[arg(long, value_name = "DATE")]
    pub until: Option<String>,

    /// Aggregate costs by project (last 30 days unless a date range is given)
    #[arg(long, visible_alias = "project", conflicts_with_all = ["by_model", "by_time"])]
    pub by_project: bool,

    /// Aggregate tokens and costs by model (last 30 days unless dates are given)
    #[arg(long)]
    pub by_model: bool,

    /// Aggregate recorded tokens and costs by UTC hour or weekday (last 30 days)
    #[arg(
        long,
        value_enum,
        value_name = "HOUR|WEEKDAY",
        conflicts_with = "by_model"
    )]
    pub by_time: Option<SessionTimeGrouping>,

    /// Filter by provider (claude, codex, gemini)
    #[arg(long, short = 'p', value_name = "PROVIDER")]
    pub provider: Option<String>,

    /// Maximum number of sessions to show in list mode (default: 10)
    #[arg(long, short = 'n', value_name = "N", default_value = "10")]
    pub limit: usize,
}

/// Arguments for the `serve` command (background daemon).
#[derive(Parser, Debug)]
pub struct ServeArgs {
    /// Port to listen on (default: 19485)
    #[arg(long, default_value = "19485")]
    pub port: u16,

    /// Bind address (default: 127.0.0.1)
    #[arg(long, default_value = "127.0.0.1")]
    pub bind: String,

    /// Read the HTTP bearer token from this file (otherwise `CAUT_API_TOKEN`).
    /// Authentication is required when binding to a non-loopback address.
    #[arg(long, value_name = "PATH")]
    pub api_token_file: Option<std::path::PathBuf>,

    /// Background refresh interval in seconds (default: 30).
    /// The server caches usage data and refreshes it at this interval.
    #[arg(long, default_value = "30")]
    pub interval: u64,

    /// Provider to query (name, "both", or "all")
    #[arg(long, value_name = "PROVIDER")]
    pub provider: Option<String>,

    /// Monitor every saved token account for each selected provider.
    /// Providers without saved accounts use their local login.
    #[arg(long)]
    pub all_accounts: bool,

    /// Data source (auto, web, cli, oauth, api, local)
    #[arg(long, value_name = "SOURCE")]
    pub source: Option<String>,

    /// Server discovery file (default: <data_dir>/caut-server.json)
    #[arg(long, value_name = "PATH")]
    pub pid_file: Option<std::path::PathBuf>,

    /// Run in foreground (don't daemonize, default behavior)
    #[arg(long)]
    pub foreground: bool,
}

/// Lifecycle commands for the local usage monitor.
#[derive(Subcommand, Debug)]
pub enum DaemonCommand {
    /// Start the monitor in the background and wait for its listener
    Start(ServeArgs),
    /// Show whether the monitor is running
    Status {
        /// Server discovery file used at startup
        #[arg(long)]
        pid_file: Option<std::path::PathBuf>,
    },
    /// Gracefully stop the running monitor
    Stop {
        /// Server discovery file used at startup
        #[arg(long)]
        pid_file: Option<std::path::PathBuf>,
    },
    /// Show recent output from the background monitor
    Logs {
        /// Server discovery file used at startup
        #[arg(long)]
        pid_file: Option<std::path::PathBuf>,
        /// Number of recent lines to display
        #[arg(long, default_value_t = 50)]
        lines: usize,
    },
}

impl ServeArgs {
    /// Convert to `UsageArgs` for the fetch pipeline.
    #[must_use]
    pub fn to_usage_args(&self) -> UsageArgs {
        UsageArgs {
            provider: self.provider.clone(),
            account: None,
            account_index: None,
            all_accounts: self.all_accounts,
            no_credits: false,
            status: true,
            offline: false,
            source: self.source.clone(),
            web: false,
            timeout: None,
            web_timeout: None,
            web_debug_dump_html: false,
            watch: false,
            interval: self.interval,
            tui: false,
        }
    }
}

/// Arguments for the `query` command (client for the background daemon).
#[derive(Parser, Debug, Clone)]
pub struct QueryArgs {
    /// Endpoint to query: usage, accounts, events, budget, cost, session, report, health (default: usage)
    #[arg(default_value = "usage")]
    pub endpoint: String,

    /// Connect directly to this port (default for direct connections: 19485)
    #[arg(long)]
    pub port: Option<u16>,

    /// Connect directly to this host (default for direct connections: 127.0.0.1)
    #[arg(long)]
    pub host: Option<String>,

    /// Read the HTTP bearer token from this file (otherwise `CAUT_API_TOKEN`)
    #[arg(long, value_name = "PATH")]
    pub api_token_file: Option<std::path::PathBuf>,

    /// Discover a running monitor from this server discovery file
    #[arg(long, conflicts_with_all = ["host", "port"])]
    pub pid_file: Option<std::path::PathBuf>,

    /// Connection timeout in seconds
    #[arg(long, default_value = "5")]
    pub timeout: u64,
}

impl DashboardArgs {
    /// Convert to `UsageArgs` for the TUI runner.
    #[must_use]
    pub fn to_usage_args(&self) -> UsageArgs {
        UsageArgs {
            provider: self.provider.clone(),
            account: None,
            account_index: None,
            all_accounts: false,
            no_credits: false,
            status: true, // Always show status in dashboard
            offline: false,
            source: self.source.clone(),
            web: false,
            timeout: None,
            web_timeout: None,
            web_debug_dump_html: false,
            watch: true,
            interval: self.interval,
            tui: true,
        }
    }
}

/// Prompt output format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
pub enum PromptFormat {
    /// Compact format: "claude:45%|$12"
    #[default]
    Compact,
    /// Full format: "claude:45%/67% codex:$12"
    Full,
    /// Minimal format: "45%"
    Minimal,
    /// Icon format: "⚡45%"
    Icon,
}

/// Shell type for installation snippets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ShellType {
    /// Bash shell
    Bash,
    /// Zsh shell
    Zsh,
    /// Fish shell
    Fish,
}

/// Token account subcommands.
#[derive(Subcommand, Debug)]
pub enum TokenAccountsCommand {
    /// List configured accounts
    List {
        /// Provider to list accounts for
        #[arg(long)]
        provider: Option<String>,
    },

    /// Add an account (an API key, cookie header or OAuth token)
    Add {
        /// Provider the credential belongs to
        #[arg(long)]
        provider: String,

        /// Label used to select the account with `usage --account`
        #[arg(long)]
        label: String,

        /// The credential. Omit to read it from stdin, which keeps it out of
        /// shell history.
        #[arg(long)]
        token: Option<String>,

        /// Link a file-backed Codex, Claude or Gemini CLI home and follow its current login.
        /// For Claude, this is `CLAUDE_CONFIG_DIR`, containing `.credentials.json` and `.claude.json`.
        /// For Gemini, this is `GEMINI_CLI_HOME`, containing `.gemini/oauth_creds.json`.
        #[arg(long, conflicts_with = "token")]
        native_home: Option<std::path::PathBuf>,

        /// Code Assist project for a linked Gemini home; otherwise use the file's
        /// project or provider discovery, never another login's environment project.
        #[arg(long, requires = "native_home")]
        native_project: Option<String>,

        /// Make this the provider's active account
        #[arg(long)]
        activate: bool,
    },

    /// Remove an account
    Remove {
        /// Provider the account belongs to
        #[arg(long)]
        provider: String,

        /// Label of the account to remove
        #[arg(long)]
        label: String,
    },

    /// Make an account the provider's active (default) account
    Use {
        /// Provider the account belongs to
        #[arg(long)]
        provider: String,

        /// Label of the account to activate
        #[arg(long)]
        label: String,
    },

    /// Check live quotas and rotate caut's default token account when it needs more headroom
    Rotate {
        /// Provider whose saved token accounts to measure
        #[arg(long)]
        provider: String,

        /// Minimum percent left in every measured quota
        #[arg(long, default_value_t = crate::cli::rotation::DEFAULT_MIN_REMAINING, value_name = "PERCENT")]
        min_remaining: f64,

        /// Activate the selected account (the default is to preview the decision)
        #[arg(long)]
        apply: bool,
    },

    /// Convert between `CodexBar` and caut formats
    Convert {
        /// Source format
        #[arg(long, value_name = "FORMAT")]
        from: String,

        /// Target format
        #[arg(long, value_name = "FORMAT")]
        to: String,
    },
}

/// Output format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
pub enum OutputFormat {
    /// Human-readable rich output
    #[default]
    Human,
    /// JSON output
    Json,
    /// Markdown output
    Md,
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn cli_parses() {
        Cli::command().debug_assert();
    }

    #[test]
    fn history_export_format_is_independent_of_global_output_format() {
        for (global, expected_global) in [
            ("human", OutputFormat::Human),
            ("json", OutputFormat::Json),
            ("md", OutputFormat::Md),
        ] {
            for (export, expected_export) in
                [("json", ExportFormat::Json), ("csv", ExportFormat::Csv)]
            {
                let cli = Cli::try_parse_from([
                    "caut", "--format", global, "history", "export", "--format", export,
                ])
                .unwrap();
                assert_eq!(cli.format, Some(expected_global));
                let Some(Commands::History(HistoryCommand::Export(args))) = cli.command else {
                    panic!("expected history export");
                };
                assert_eq!(args.format, expected_export);
            }
        }
        let cli = Cli::try_parse_from(["caut", "history", "export", "-f", "csv"]).unwrap();
        assert_eq!(cli.format, None);
        let Some(Commands::History(HistoryCommand::Export(args))) = cli.command else {
            panic!("expected history export");
        };
        assert_eq!(args.format, ExportFormat::Csv);
        assert!(Cli::try_parse_from(["caut", "history", "export", "--format", "md"]).is_err());
        assert!(Cli::try_parse_from(["caut", "usage", "--format", "csv"]).is_err());
        assert_eq!(
            Cli::try_parse_from(["caut", "history", "show", "--format", "md"])
                .unwrap()
                .format,
            Some(OutputFormat::Md),
        );
    }

    #[test]
    fn explicit_human_format_is_distinct_from_no_format_flag() {
        assert_eq!(
            Cli::try_parse_from(["caut", "usage"])
                .unwrap()
                .explicit_format(),
            None,
        );
        for args in [
            ["caut", "--format", "human", "usage"],
            ["caut", "usage", "--format", "human"],
        ] {
            assert_eq!(
                Cli::try_parse_from(args).unwrap().explicit_format(),
                Some(OutputFormat::Human),
            );
        }
    }

    #[test]
    fn codexbar_selects_json_for_single_usage_and_cost_reports() {
        for command in ["usage", "cost"] {
            let cli = Cli::try_parse_from(["caut", command, "--codexbar"]).unwrap();
            assert_eq!(cli.effective_format(), OutputFormat::Json);
        }
        for mode in ["--watch", "--tui"] {
            assert!(Cli::try_parse_from(["caut", "usage", "--codexbar", mode]).is_err());
        }
        assert!(Cli::try_parse_from(["caut", "budget", "--codexbar"]).is_err());
    }

    #[test]
    fn usage_args_validate() {
        let args = UsageArgs {
            provider: None,
            account: Some("test".to_string()),
            account_index: None,
            all_accounts: true,
            no_credits: false,
            status: false,
            offline: false,
            source: None,
            web: false,
            timeout: None,
            web_timeout: None,
            web_debug_dump_html: false,
            watch: false,
            interval: 30,
            tui: false,
        };
        assert!(args.validate().is_err());
    }
}
