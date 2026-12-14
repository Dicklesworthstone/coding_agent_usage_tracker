//! Configuration file loading and management.
//!
//! Loads configuration from:
//! - Linux/macOS: `~/.config/caut/config.toml`
//! - Windows: `%APPDATA%/caut/config.toml`
//!
//! ## Precedence
//!
//! Settings are resolved with the following precedence (highest first):
//! 1. CLI flags
//! 2. Environment variables
//! 3. Config file
//! 4. Built-in defaults
//!
//! ## Environment Variables
//!
//! - `CAUT_PROVIDERS`: Comma-separated provider list (e.g., "claude,codex")
//! - `CAUT_FORMAT`: Output format (human, json, md)
//! - `CAUT_TIMEOUT`: Default timeout in seconds
//! - `CAUT_NO_COLOR` or `NO_COLOR`: Disable colors (1, true, yes)
//! - `CAUT_VERBOSE`: Enable verbose output (1, true, yes)
//! - `CAUT_PRETTY`: Pretty-print JSON output (1, true, yes)
//! - `CAUT_CONFIG`: Override config file path

use std::fs;
use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::AppPaths;
use crate::cli::args::{Cli, OutputFormat, UsageArgs};
use crate::core::provider::Provider;
use crate::error::Result;

// =============================================================================
// Environment Variable Names
// =============================================================================

/// Environment variable for comma-separated provider list.
pub const ENV_PROVIDERS: &str = "CAUT_PROVIDERS";
/// Environment variable for output format.
pub const ENV_FORMAT: &str = "CAUT_FORMAT";
/// Environment variable for timeout in seconds.
pub const ENV_TIMEOUT: &str = "CAUT_TIMEOUT";
/// Environment variable to disable colors.
pub const ENV_NO_COLOR: &str = "CAUT_NO_COLOR";
/// Standard environment variable to disable colors.
pub const ENV_NO_COLOR_STD: &str = "NO_COLOR";
/// Environment variable for verbose output.
pub const ENV_VERBOSE: &str = "CAUT_VERBOSE";
/// Environment variable for pretty JSON output.
pub const ENV_PRETTY: &str = "CAUT_PRETTY";
/// Environment variable to override config file path.
pub const ENV_CONFIG: &str = "CAUT_CONFIG";

// =============================================================================
// Resolved Configuration
// =============================================================================

/// Fully resolved configuration after merging CLI, env vars, and config file.
///
/// This struct represents the final, validated configuration to be used
/// by the application. All values have been resolved according to the
/// precedence rules.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone)]
pub struct ResolvedConfig {
    /// Providers to query.
    pub providers: Vec<Provider>,
    /// Output format.
    pub format: OutputFormat,
    /// Request timeout.
    pub timeout: Duration,
    /// Whether to disable colored output.
    pub no_color: bool,
    /// Whether verbose logging is enabled.
    pub verbose: bool,
    /// Whether to pretty-print JSON output.
    pub pretty: bool,
    /// Whether to include provider status.
    pub include_status: bool,
    /// Source of each setting for debugging.
    pub sources: ConfigSources,
}

/// Global report formatting, resolved independently of provider selection.
/// Read-only reports and diagnostic commands do not need a valid provider
/// list merely to choose their output format.
#[derive(Debug, Clone, Copy)]
pub struct ResolvedOutput {
    pub format: OutputFormat,
    pub no_color: bool,
    pub pretty: bool,
}

impl ResolvedOutput {
    /// Resolve report output from CLI flags, environment, then the selected file.
    ///
    /// # Errors
    /// Returns an error if the file cannot be read or parsed, or the selected
    /// output format is invalid. Commands validate their own operational settings.
    pub fn resolve(cli: &Cli) -> Result<Self> {
        Self::from_config(cli, &Config::load_invocation_file()?)
    }

    fn from_config(cli: &Cli, config: &Config) -> Result<Self> {
        let mut source = ConfigSource::default();
        Ok(Self {
            format: ResolvedConfig::resolve_format(cli, config, &mut source)?,
            no_color: ResolvedConfig::resolve_no_color(cli, config, &mut source),
            pretty: ResolvedConfig::resolve_pretty(cli, config, &mut source),
        })
    }

    /// Recover CLI/environment formatting when the file cannot be read, or a
    /// command has its own fixed output protocol. An invalid format default
    /// must not prevent configuration repair or diagnostics.
    #[must_use]
    pub fn fallback(cli: &Cli) -> Self {
        let config = Config::default();
        let mut source = ConfigSource::default();
        Self {
            format: ResolvedConfig::resolve_format(cli, &config, &mut source)
                .unwrap_or_else(|_| cli.effective_format()),
            no_color: ResolvedConfig::resolve_no_color(cli, &config, &mut source),
            pretty: ResolvedConfig::resolve_pretty(cli, &config, &mut source),
        }
    }
}

/// Tracks the source of each configuration value.
#[derive(Debug, Clone, Default)]
pub struct ConfigSources {
    pub providers: ConfigSource,
    pub format: ConfigSource,
    pub timeout: ConfigSource,
    pub no_color: ConfigSource,
    pub verbose: ConfigSource,
    pub pretty: ConfigSource,
    pub include_status: ConfigSource,
}

/// Where a configuration value came from.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ConfigSource {
    /// Value from CLI flag.
    Cli,
    /// Value from environment variable.
    Env,
    /// Value from config file.
    ConfigFile,
    /// Built-in default.
    #[default]
    Default,
}

impl std::fmt::Display for ConfigSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cli => write!(f, "CLI flag"),
            Self::Env => write!(f, "environment variable"),
            Self::ConfigFile => write!(f, "config file"),
            Self::Default => write!(f, "default"),
        }
    }
}

impl ResolvedConfig {
    /// Resolve final configuration from CLI args, environment variables, and config file.
    ///
    /// # Precedence
    ///
    /// 1. CLI flags (highest priority)
    /// 2. Environment variables
    /// 3. Config file
    /// 4. Built-in defaults (lowest priority)
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The config file exists but is invalid
    /// - Any resolved value is invalid (e.g., unknown provider)
    pub fn resolve(cli: &Cli, usage_args: Option<&UsageArgs>) -> Result<Self> {
        let config = Self::load_config()?;
        config.validate()?;

        let mut sources = ConfigSources::default();

        let providers = Self::resolve_providers(usage_args, &config, &mut sources.providers)?;
        let format = Self::resolve_format(cli, &config, &mut sources.format)?;
        let timeout = Self::resolve_timeout(usage_args, &config, &mut sources.timeout);
        let no_color = Self::resolve_no_color(cli, &config, &mut sources.no_color);
        let verbose = Self::resolve_verbose(cli, &mut sources.verbose);
        let pretty = Self::resolve_pretty(cli, &config, &mut sources.pretty);
        let include_status =
            Self::resolve_include_status(usage_args, &config, &mut sources.include_status);

        Ok(Self {
            providers,
            format,
            timeout,
            no_color,
            verbose,
            pretty,
            include_status,
            sources,
        })
    }

    /// Load config file, respecting `CAUT_CONFIG` override.
    fn load_config() -> Result<Config> {
        Config::load_for_invocation()
    }

    /// Resolve providers setting.
    fn resolve_providers(
        usage_args: Option<&UsageArgs>,
        config: &Config,
        source: &mut ConfigSource,
    ) -> Result<Vec<Provider>> {
        // 1. CLI flag
        if let Some(args) = usage_args
            && let Some(ref provider_arg) = args.provider
        {
            *source = ConfigSource::Cli;
            return Self::parse_provider_arg(provider_arg);
        }

        // 2. Environment variable
        if let Ok(providers_env) = std::env::var(ENV_PROVIDERS) {
            *source = ConfigSource::Env;
            return providers_env
                .split(',')
                .map(|s| Provider::from_cli_name(s.trim()))
                .collect();
        }

        // 3. Config file
        if !config.providers.default_providers.is_empty() {
            *source = ConfigSource::ConfigFile;
            return config
                .providers
                .default_providers
                .iter()
                .map(|s| Provider::from_cli_name(s))
                .collect();
        }

        // 4. Default
        *source = ConfigSource::Default;
        Ok(vec![Provider::Claude, Provider::Codex])
    }

    /// Parse a provider argument (single provider, "both", or "all").
    fn parse_provider_arg(arg: &str) -> Result<Vec<Provider>> {
        match arg.to_lowercase().as_str() {
            "both" => Ok(vec![Provider::Claude, Provider::Codex]),
            "all" => Ok(Provider::ALL.to_vec()),
            name => Ok(vec![Provider::from_cli_name(name)?]),
        }
    }

    /// Resolve output format setting.
    fn resolve_format(
        cli: &Cli,
        config: &Config,
        source: &mut ConfigSource,
    ) -> Result<OutputFormat> {
        // 1. Explicit CLI format, including JSON-only compatibility modes.
        if let Some(format) = cli.explicit_format() {
            *source = ConfigSource::Cli;
            return Ok(format);
        }

        // 2. Environment variable
        if let Ok(format_env) = std::env::var(ENV_FORMAT) {
            *source = ConfigSource::Env;
            return Self::parse_format(&format_env);
        }

        // 3. Config file
        if let Some(ref format_str) = config.output.format {
            *source = ConfigSource::ConfigFile;
            return Self::parse_format(format_str);
        }

        // 4. Built-in default
        *source = ConfigSource::Default;
        Ok(OutputFormat::Human)
    }

    /// Parse a format string into `OutputFormat`.
    fn parse_format(s: &str) -> Result<OutputFormat> {
        match s.to_lowercase().as_str() {
            "human" => Ok(OutputFormat::Human),
            "json" => Ok(OutputFormat::Json),
            "md" | "markdown" => Ok(OutputFormat::Md),
            _ => Err(crate::error::CautError::Config(format!(
                "Invalid format '{s}'. Valid formats: human, json, md"
            ))),
        }
    }

    /// Resolve timeout setting.
    fn resolve_timeout(
        usage_args: Option<&UsageArgs>,
        config: &Config,
        source: &mut ConfigSource,
    ) -> Duration {
        // 1. CLI --timeout or --web-timeout flag
        if let Some(args) = usage_args {
            if let Some(timeout) = args.timeout {
                *source = ConfigSource::Cli;
                return Duration::from_secs(timeout);
            }
            if let Some(timeout) = args.web_timeout {
                *source = ConfigSource::Cli;
                return Duration::from_secs(timeout);
            }
        }

        // 2. Environment variable
        if let Ok(timeout_env) = std::env::var(ENV_TIMEOUT)
            && let Ok(timeout) = timeout_env.parse::<u64>()
        {
            *source = ConfigSource::Env;
            return Duration::from_secs(timeout);
        }

        // 3. Config file
        *source = ConfigSource::ConfigFile;
        Duration::from_secs(config.general.timeout_seconds)
    }

    /// Resolve `no_color` setting.
    fn resolve_no_color(cli: &Cli, config: &Config, source: &mut ConfigSource) -> bool {
        // 1. CLI --no-color flag
        if cli.no_color {
            *source = ConfigSource::Cli;
            return true;
        }

        // 2. Standard NO_COLOR always disables color. Otherwise an explicit
        // CAUT_NO_COLOR=false can override a file's output.color=false.
        if std::env::var_os(ENV_NO_COLOR_STD).is_some() {
            *source = ConfigSource::Env;
            return true;
        }
        if let Some(no_color) = Self::env_bool(ENV_NO_COLOR) {
            *source = ConfigSource::Env;
            return no_color;
        }

        // 3. Config file (inverted: config.output.color = false means no_color = true)
        if !config.output.color {
            *source = ConfigSource::ConfigFile;
            return true;
        }

        // 4. Default
        *source = ConfigSource::Default;
        false
    }

    /// Resolve verbose setting.
    fn resolve_verbose(cli: &Cli, source: &mut ConfigSource) -> bool {
        // 1. CLI --verbose flag
        if cli.verbose {
            *source = ConfigSource::Cli;
            return true;
        }

        // 2. Environment variable
        if Self::is_env_truthy(ENV_VERBOSE) {
            *source = ConfigSource::Env;
            return true;
        }

        // 3. Default (no config file setting for verbose)
        *source = ConfigSource::Default;
        false
    }

    /// Resolve pretty setting.
    fn resolve_pretty(cli: &Cli, config: &Config, source: &mut ConfigSource) -> bool {
        // 1. CLI --pretty flag
        if cli.pretty {
            *source = ConfigSource::Cli;
            return true;
        }

        // 2. Environment variable
        if let Some(pretty) = Self::env_bool(ENV_PRETTY) {
            *source = ConfigSource::Env;
            return pretty;
        }

        // 3. Config file
        if config.output.pretty {
            *source = ConfigSource::ConfigFile;
            return true;
        }

        // 4. Default
        *source = ConfigSource::Default;
        false
    }

    /// Resolve `include_status` setting.
    const fn resolve_include_status(
        usage_args: Option<&UsageArgs>,
        config: &Config,
        source: &mut ConfigSource,
    ) -> bool {
        // 1. CLI --status flag
        if let Some(args) = usage_args
            && args.status
        {
            *source = ConfigSource::Cli;
            return true;
        }

        // 2. Config file
        if config.general.include_status {
            *source = ConfigSource::ConfigFile;
            return true;
        }

        // 3. Default
        *source = ConfigSource::Default;
        false
    }

    /// Check if an environment variable is set to a truthy value.
    fn is_env_truthy(var: &str) -> bool {
        Self::env_bool(var) == Some(true)
    }

    /// Preserve explicit false values so they can override file defaults.
    fn env_bool(var: &str) -> Option<bool> {
        match std::env::var(var).ok()?.trim().to_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => Some(true),
            "0" | "false" | "no" | "off" => Some(false),
            _ => None,
        }
    }
}

/// Application configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
#[derive(Default)]
pub struct Config {
    /// General settings.
    pub general: GeneralConfig,
    /// Provider-specific settings.
    pub providers: ProvidersConfig,
    /// Output settings.
    pub output: OutputConfig,
    /// Human-readable quota reset times.
    pub display: DisplayConfig,
    /// History retention and optional compaction settings.
    pub storage: StorageConfig,
    /// Additional native receipt sources, independent of account selection.
    pub local_sources: LocalSourcesConfig,
    /// Opt-in quota and budget warnings for continuous monitoring.
    pub notifications: crate::core::quota_alerts::QuotaAlertConfig,
    /// Explicitly enabled rotation of caut's saved-token defaults.
    pub auto_switch: AutoSwitchConfig,
    /// HTTP monitor request limits.
    pub api: ApiConfig,
}

/// Additional native receipt directories included alongside the active profile.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LocalSourcesConfig {
    pub claude_config_dirs: Vec<std::path::PathBuf>,
    pub codex_homes: Vec<std::path::PathBuf>,
    pub gemini_config_dirs: Vec<std::path::PathBuf>,
}

impl LocalSourcesConfig {
    fn validate(&self) -> Result<()> {
        for (key, directories) in [
            ("claude_config_dirs", &self.claude_config_dirs),
            ("codex_homes", &self.codex_homes),
            ("gemini_config_dirs", &self.gemini_config_dirs),
        ] {
            if directories.len() > 32 {
                return Err(crate::error::CautError::Config(format!(
                    "local_sources.{key} accepts at most 32 additional directories"
                )));
            }
            if directories.iter().any(|dir| !dir.is_absolute()) {
                return Err(crate::error::CautError::Config(format!(
                    "local_sources.{key} requires absolute paths; expand ~ before configuring a directory"
                )));
            }
        }
        Ok(())
    }
}

/// Preferences for human-readable usage display.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct DisplayConfig {
    pub reset_time: ResetTime,
}

/// How to display a known reset timestamp.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ResetTime {
    #[default]
    Countdown,
    Absolute,
}

/// Settings for the HTTP monitor.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ApiConfig {
    pub rate_limit: crate::core::api_rate_limit::ApiRateLimitConfig,
}

/// Automatic selection is disabled until an individual provider is enabled.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AutoSwitchConfig {
    pub providers: std::collections::BTreeMap<String, AutoSwitchPolicy>,
}

/// A fresh current account must cross the threshold or an explicitly enabled
/// measured forecast horizon. Its replacement must have verified headroom.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AutoSwitchPolicy {
    pub enabled: bool,
    pub threshold_percent: f64,
    /// Act on measured depletion within this many minutes; absent by default.
    /// A forecast-only replacement needs measured history for every quota.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub forecast_minutes: Option<u32>,
    pub minimum_remaining_percent: f64,
    pub cooldown_seconds: u32,
    pub max_switches_per_hour: u32,
}

impl Default for AutoSwitchPolicy {
    fn default() -> Self {
        Self {
            enabled: false,
            threshold_percent: 90.0,
            forecast_minutes: None,
            minimum_remaining_percent: 20.0,
            cooldown_seconds: 600,
            max_switches_per_hour: 5,
        }
    }
}

impl AutoSwitchConfig {
    /// Validate all policy entries, including disabled entries, before a
    /// monitor can begin making provider requests.
    ///
    /// # Errors
    /// Returns an error for ambiguous provider names, unsupported account
    /// semantics, invalid percentages, or unbounded switch rates.
    pub fn validate(&self) -> Result<()> {
        use crate::error::CautError;

        for (name, policy) in &self.providers {
            let provider = Provider::from_cli_name(name)?;
            if name != provider.cli_name()
                || !provider.supports_token_accounts()
                || matches!(provider, Provider::VertexAI | Provider::Kiro)
            {
                return Err(CautError::Config(format!(
                    "auto_switch.providers.{name} requires a canonical provider with account-scoped saved-token quotas"
                )));
            }
            if !policy.threshold_percent.is_finite()
                || !(1.0..=100.0).contains(&policy.threshold_percent)
                || !policy.minimum_remaining_percent.is_finite()
                || !(0.0..=100.0).contains(&policy.minimum_remaining_percent)
                || policy.minimum_remaining_percent <= 100.0 - policy.threshold_percent
            {
                return Err(CautError::Config(format!(
                    "auto_switch.providers.{name} requires 1 <= threshold_percent <= 100 and 100 - threshold_percent < minimum_remaining_percent <= 100"
                )));
            }
            if !(1..=86_400).contains(&policy.cooldown_seconds)
                || !(1..=60).contains(&policy.max_switches_per_hour)
            {
                return Err(CautError::Config(format!(
                    "auto_switch.providers.{name} requires 1 <= cooldown_seconds <= 86400 and 1 <= max_switches_per_hour <= 60"
                )));
            }
            if policy
                .forecast_minutes
                .is_some_and(|minutes| !(1..=1440).contains(&minutes))
            {
                return Err(CautError::Config(format!(
                    "auto_switch.providers.{name}.forecast_minutes must be between 1 and 1440"
                )));
            }
        }
        Ok(())
    }

    pub(crate) fn policy(&self, provider: Provider) -> Option<&AutoSwitchPolicy> {
        self.providers
            .get(provider.cli_name())
            .filter(|policy| policy.enabled)
    }
}

/// Historical data lifetime. Unlimited retention is the safe default.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum DataRetention {
    #[default]
    Unlimited,
    Days(i64),
}

impl Serialize for DataRetention {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self {
            Self::Unlimited => serializer.serialize_str("unlimited"),
            Self::Days(days) => serializer.serialize_i64(*days),
        }
    }
}

impl<'de> Deserialize<'de> for DataRetention {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Value {
            Days(i64),
            Name(String),
        }

        match Value::deserialize(deserializer)? {
            Value::Days(days) if days > 0 => Ok(Self::Days(days)),
            Value::Name(name) if name == "unlimited" => Ok(Self::Unlimited),
            _ => Err(serde::de::Error::custom(
                "retention must be 'unlimited' or a positive number of days",
            )),
        }
    }
}

/// Storage settings in the `[storage]` configuration section.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct StorageConfig {
    /// Maximum age of history, or `unlimited` to preserve it indefinitely.
    pub retention: DataRetention,
    /// Optional size cap in MiB. No cap is applied when omitted.
    pub max_size_mb: Option<u64>,
    /// Optional aggregation of old detailed observations.
    pub compaction: CompactionConfig,
}

/// Compaction is opt-in because daily summaries discard individual observations.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct CompactionConfig {
    pub enabled: bool,
    pub raw_retention_days: i64,
}

impl Default for CompactionConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            raw_retention_days: 90,
        }
    }
}

impl StorageConfig {
    /// Resolve storage settings into the policy used by manual and automatic pruning.
    ///
    /// # Errors
    /// Returns an error for non-positive or unrepresentable retention intervals,
    /// or a zero/overflowing size cap.
    pub fn retention_policy(&self) -> Result<super::history::RetentionPolicy> {
        let retention_days = match self.retention {
            DataRetention::Unlimited => None,
            DataRetention::Days(days) => Some(days),
        };
        let max_size_bytes = self
            .max_size_mb
            .map(|mb| {
                mb.checked_mul(1024 * 1024).ok_or_else(|| {
                    crate::error::CautError::Config("Storage size limit is too large".to_string())
                })
            })
            .transpose()?;
        let detailed_retention_days = if self.compaction.enabled {
            Some(
                retention_days.map_or(self.compaction.raw_retention_days, |days| {
                    days.min(self.compaction.raw_retention_days)
                }),
            )
        } else {
            retention_days
        };
        let policy = super::history::RetentionPolicy {
            detailed_retention_days,
            aggregate_retention_days: retention_days,
            max_size_bytes,
            compaction_enabled: self.compaction.enabled,
            ..Default::default()
        };
        policy.validate()?;
        Ok(policy)
    }
}

/// General application settings.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct GeneralConfig {
    /// Default timeout for network requests in seconds.
    pub timeout_seconds: u64,
    /// Whether to include provider status by default.
    pub include_status: bool,
    /// Default log level (error, warn, info, debug, trace).
    pub log_level: Option<String>,
}

/// Provider-specific configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ProvidersConfig {
    /// Default providers to query when none specified.
    pub default_providers: Vec<String>,
    /// Per-provider settings (keyed by provider CLI name like "claude", "codex", "gemini").
    #[serde(flatten)]
    pub settings: std::collections::HashMap<String, ProviderSettings>,
}

/// Settings for a specific provider.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ProviderSettings {
    /// Whether this provider is enabled.
    pub enabled: bool,
    /// Priority for ordering (lower = higher priority). If not set, uses provider default.
    pub priority: Option<i32>,
    /// Override timeout for this provider specifically (in seconds).
    pub timeout_seconds: Option<u64>,
    /// Allowed strategies, using full IDs or provider-local names such as
    /// `oauth` and `cli-pty`. The provider's fallback order is preserved.
    /// An explicit source must also be allowed; an empty list is invalid.
    pub strategies: Option<Vec<String>>,
    /// Custom API base URL (if different from default).
    pub api_base: Option<String>,
}

impl Default for ProviderSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            priority: None,
            timeout_seconds: None,
            strategies: None,
            api_base: None,
        }
    }
}

/// Output formatting configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct OutputConfig {
    /// Default output format (human, json, md).
    pub format: Option<String>,
    /// Whether to use colors in output.
    pub color: bool,
    /// Whether to pretty-print JSON output.
    pub pretty: bool,
}

impl Default for GeneralConfig {
    fn default() -> Self {
        Self {
            timeout_seconds: 30,
            include_status: false,
            log_level: None,
        }
    }
}

impl Default for ProvidersConfig {
    fn default() -> Self {
        let mut settings = std::collections::HashMap::new();
        settings.insert("claude".to_string(), ProviderSettings::default());
        settings.insert("codex".to_string(), ProviderSettings::default());
        Self {
            default_providers: vec!["claude".to_string(), "codex".to_string()],
            settings,
        }
    }
}

impl ProvidersConfig {
    /// Get settings for a specific provider.
    ///
    /// Returns the configured settings if present, otherwise returns default settings.
    #[must_use]
    pub fn get_settings(&self, provider_name: &str) -> ProviderSettings {
        self.settings
            .get(provider_name)
            .cloned()
            .unwrap_or_default()
    }

    /// Check if a provider is enabled.
    ///
    /// A provider is enabled if it has no explicit settings (default enabled)
    /// or if its settings have `enabled: true`.
    #[must_use]
    pub fn is_enabled(&self, provider_name: &str) -> bool {
        self.settings.get(provider_name).is_none_or(|s| s.enabled)
    }
}

impl Default for OutputConfig {
    fn default() -> Self {
        Self {
            format: None,
            color: true,
            pretty: false,
        }
    }
}

impl Config {
    /// Load and validate the configuration for the current invocation.
    ///
    /// `CAUT_CONFIG` overrides the normal configuration file location.
    ///
    /// # Errors
    /// Returns an error if the file cannot be read or any setting is invalid.
    pub fn load_for_invocation() -> Result<Self> {
        let config = Self::load_invocation_file()?;
        config.validate()?;
        Ok(config)
    }

    /// Parse the invocation's file before command-specific validation. Output
    /// settings remain available for reporting failures in other settings.
    fn load_invocation_file() -> Result<Self> {
        std::env::var(ENV_CONFIG)
            .map_or_else(|_| Self::load(), |path| Self::load_from(Path::new(&path)))
    }

    /// Load configuration from the default config file path.
    ///
    /// Returns default config if the file doesn't exist.
    /// Returns error only if the file exists but is invalid.
    ///
    /// # Errors
    /// Returns an error if the config file exists but contains invalid TOML.
    pub fn load() -> Result<Self> {
        let paths = AppPaths::new();
        Self::load_from(&paths.config.join("config.toml"))
    }

    /// Load configuration from a specific path.
    ///
    /// Returns default config if the file doesn't exist.
    /// Returns error only if the file exists but is invalid.
    ///
    /// # Errors
    /// Returns an error if the file exists but cannot be read or contains invalid TOML.
    pub fn load_from(path: &Path) -> Result<Self> {
        if !path.exists() {
            tracing::debug!(?path, "Config file not found, using defaults");
            return Ok(Self::default());
        }

        tracing::debug!(?path, "Loading config file");
        let content = fs::read_to_string(path)?;
        let config: Self = toml::from_str(&content)
            .map_err(|e| crate::error::CautError::Config(format!("Invalid config file: {e}")))?;

        Ok(config)
    }

    /// Save configuration to the default config file path.
    ///
    /// # Errors
    /// Returns an error if serialization fails or the file cannot be written.
    pub fn save(&self) -> Result<()> {
        let paths = AppPaths::new();
        self.save_to(&paths.config.join("config.toml"))
    }

    /// Save configuration to a specific path.
    ///
    /// # Errors
    /// Returns an error if the parent directory cannot be created, serialization fails,
    /// or the file cannot be written.
    pub fn save_to(&self, path: &Path) -> Result<()> {
        // Ensure parent directory exists
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }

        let content = toml::to_string_pretty(self).map_err(|e| {
            crate::error::CautError::Config(format!("Failed to serialize config: {e}"))
        })?;

        fs::write(path, content)?;
        tracing::debug!(?path, "Config file saved");
        Ok(())
    }

    /// Get the config file path.
    #[must_use]
    pub fn config_path() -> std::path::PathBuf {
        AppPaths::new().config.join("config.toml")
    }

    /// Validate configuration values.
    ///
    /// Checks that:
    /// - Provider names are valid
    /// - Output format is valid (human, json, md)
    /// - Timeout is within reasonable bounds (1-300 seconds)
    ///
    /// # Errors
    /// Returns an error if any provider name is invalid, the output format is unrecognized,
    /// the timeout is out of bounds, or a per-provider timeout is out of bounds.
    pub fn validate(&self) -> Result<()> {
        use crate::core::provider::Provider;
        use crate::error::CautError;

        // Validate default provider names
        let valid_providers = Provider::ALL
            .iter()
            .map(|provider| provider.cli_name())
            .collect::<Vec<_>>()
            .join(", ");

        for name in &self.providers.default_providers {
            Provider::from_cli_name(name).map_err(|_| {
                CautError::Config(format!(
                    "Invalid provider \"{name}\" in default_providers. Valid providers: {valid_providers}",
                ))
            })?;
        }

        // Validate output format
        if let Some(format) = &self.output.format
            && !["human", "json", "md"].contains(&format.as_str())
        {
            return Err(CautError::Config(format!(
                "Invalid format \"{format}\". Valid formats: human, json, md"
            )));
        }

        // Validate timeout bounds
        if self.general.timeout_seconds == 0 || self.general.timeout_seconds > 300 {
            return Err(CautError::Config(
                "Timeout must be between 1 and 300 seconds".to_string(),
            ));
        }

        // Validate provider names in settings
        for name in self.providers.settings.keys() {
            Provider::from_cli_name(name).map_err(|_| {
                CautError::Config(format!(
                    "Invalid provider \"{name}\" in [providers.{name}]. Valid providers: {valid_providers}",
                ))
            })?;
        }

        // Validate per-provider timeout bounds and strategy policies before
        // invoking any provider or consulting a saved observation.
        for (name, settings) in &self.providers.settings {
            if let Some(timeout) = settings.timeout_seconds
                && (timeout == 0 || timeout > 300)
            {
                return Err(CautError::Config(format!(
                    "Provider \"{name}\" timeout must be between 1 and 300 seconds, got {timeout}"
                )));
            }
            let provider = Provider::from_cli_name(name)?;
            crate::providers::fetch_plan(provider)
                .configured_strategies(settings.strategies.as_deref())?;
        }

        self.storage.retention_policy()?;
        self.local_sources.validate()?;
        self.notifications.validate()?;
        self.auto_switch.validate()?;
        self.api.rate_limit.validate()?;

        Ok(())
    }

    /// Get effective settings for a provider.
    ///
    /// Combines configuration file settings with provider defaults.
    /// Returns a resolved set of settings where:
    /// - `enabled` defaults to true
    /// - `priority` defaults to provider's `default_priority()`
    /// - `timeout_seconds` defaults to provider's `default_timeout()`
    /// - `strategies` defaults to None (use all available)
    /// - `api_base` defaults to None
    #[must_use]
    pub fn effective_provider_settings(
        &self,
        provider: crate::core::provider::Provider,
    ) -> EffectiveProviderSettings {
        let settings = self.providers.get_settings(provider.cli_name());
        EffectiveProviderSettings {
            enabled: settings.enabled,
            priority: settings
                .priority
                .unwrap_or_else(|| provider.default_priority()),
            timeout: std::time::Duration::from_secs(
                settings
                    .timeout_seconds
                    .unwrap_or_else(|| provider.default_timeout().as_secs()),
            ),
            strategies: settings.strategies.clone(),
            api_base: settings.api_base,
        }
    }

    /// Get enabled providers sorted by priority.
    ///
    /// Returns providers that are enabled (either explicitly or by default),
    /// sorted by their effective priority (lower priority number = higher precedence).
    #[must_use]
    pub fn enabled_providers_sorted(&self) -> Vec<crate::core::provider::Provider> {
        let mut providers: Vec<_> = crate::core::provider::Provider::ALL
            .iter()
            .filter(|p| self.providers.is_enabled(p.cli_name()))
            .copied()
            .collect();

        providers.sort_by_key(|p| self.effective_provider_settings(*p).priority);
        providers
    }
}

/// Effective settings for a provider after merging config with defaults.
#[derive(Debug, Clone)]
pub struct EffectiveProviderSettings {
    /// Whether this provider is enabled.
    pub enabled: bool,
    /// Effective priority (lower = higher precedence).
    pub priority: i32,
    /// Effective timeout for fetch operations.
    pub timeout: std::time::Duration,
    /// Strategies to try (None = all available).
    pub strategies: Option<Vec<String>>,
    /// Custom API base URL.
    pub api_base: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::{env_lock_held, lock_env};
    use std::io::Write;
    use tempfile::NamedTempFile;

    #[test]
    fn default_config_is_valid() {
        let config = Config::default();
        assert_eq!(config.general.timeout_seconds, 30);
        assert!(config.output.color);
        assert_ne!(config.providers.default_providers, [] as [String; 0]);
    }

    #[test]
    fn additional_codex_homes_are_explicit_bounded_absolute_paths() {
        assert_eq!(
            Config::default().local_sources.codex_homes,
            [] as [std::path::PathBuf; 0]
        );
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().join("work profile");
        let mut config = Config::default();
        config.local_sources.codex_homes = vec![home.clone()];
        config.validate().unwrap();
        let encoded = toml::to_string(&config).unwrap();
        let decoded: Config = toml::from_str(&encoded).unwrap();
        assert_eq!(decoded.local_sources.codex_homes, vec![home.clone()]);
        for relative in ["", "work", "~/codex-work"] {
            config.local_sources.codex_homes = vec![relative.into()];
            assert!(config.validate().is_err(), "{relative}");
        }
        config.local_sources.codex_homes = vec![home; 33];
        assert!(config.validate().is_err());
        assert!(toml::from_str::<Config>("[local_sources]\ncodex_home=['/typo']").is_err());
    }

    #[test]
    fn additional_claude_profiles_are_explicit_bounded_absolute_paths() {
        assert_eq!(
            Config::default().local_sources.claude_config_dirs,
            [] as [std::path::PathBuf; 0]
        );
        let directory = tempfile::tempdir().unwrap();
        let profile = directory.path().join("work profile");
        let mut config = Config::default();
        config.local_sources.claude_config_dirs = vec![profile.clone()];
        config.validate().unwrap();
        let encoded = toml::to_string(&config).unwrap();
        let decoded: Config = toml::from_str(&encoded).unwrap();
        assert_eq!(
            decoded.local_sources.claude_config_dirs,
            vec![profile.clone()]
        );
        for relative in ["", "work", "~/claude-work"] {
            config.local_sources.claude_config_dirs = vec![relative.into()];
            assert!(config.validate().is_err(), "{relative}");
        }
        config.local_sources.claude_config_dirs = vec![profile; 33];
        assert!(config.validate().is_err());
    }

    #[test]
    fn storage_defaults_preserve_unlimited_history() {
        let config = Config::default();
        assert_eq!(config.storage.retention, DataRetention::Unlimited);
        assert!(config.storage.max_size_mb.is_none());
        assert!(!config.storage.compaction.enabled);

        let encoded = toml::to_string(&config).expect("serialize config");
        let decoded: Config = toml::from_str(&encoded).expect("parse config");
        assert_eq!(decoded.storage.retention, DataRetention::Unlimited);
        assert!(!decoded.storage.compaction.enabled);
    }

    #[test]
    fn storage_retention_accepts_days_or_unlimited_only() {
        let config: Config =
            toml::from_str("[storage]\nretention = 365").expect("bounded retention");
        assert_eq!(config.storage.retention, DataRetention::Days(365));
        let encoded = toml::to_string(&config).expect("serialize bounded config");
        let decoded: Config = toml::from_str(&encoded).expect("parse bounded config");
        assert_eq!(decoded.storage.retention, DataRetention::Days(365));

        for invalid in ["0", "-1", "'forever'", "'365'", "true", "1.5"] {
            let text = format!("[storage]\nretention = {invalid}");
            assert!(toml::from_str::<Config>(&text).is_err(), "{invalid}");
        }
    }

    #[test]
    fn storage_policy_resolves_compaction_and_explicit_limits() {
        let config: Config = toml::from_str(
            "[storage]\nretention = 365\nmax_size_mb = 64\n\
             [storage.compaction]\nenabled = true\nraw_retention_days = 90",
        )
        .expect("parse storage config");
        let policy = config.storage.retention_policy().expect("storage policy");
        assert_eq!(policy.detailed_retention_days, Some(90));
        assert_eq!(policy.aggregate_retention_days, Some(365));
        assert_eq!(policy.max_size_bytes, Some(64 * 1024 * 1024));
        assert!(policy.compaction_enabled);

        let config: Config =
            toml::from_str("[storage]\nretention = 30").expect("parse expiration config");
        let policy = config
            .storage
            .retention_policy()
            .expect("expiration policy");
        assert_eq!(policy.detailed_retention_days, Some(30));
        assert_eq!(policy.aggregate_retention_days, Some(30));
        assert!(!policy.compaction_enabled);

        let config: Config =
            toml::from_str("[storage.compaction]\nenabled = true\nraw_retention_days = 90")
                .expect("parse unlimited compaction");
        let policy = config.storage.retention_policy().expect("unlimited policy");
        assert_eq!(policy.detailed_retention_days, Some(90));
        assert!(policy.aggregate_retention_days.is_none());
        assert!(policy.max_size_bytes.is_none());
    }

    #[test]
    fn storage_policy_rejects_unsafe_limits() {
        for text in [
            "[storage]\nmax_size_mb = 0",
            "[storage]\nmax_size_mb = 9223372036854775807",
            "[storage]\nretention = 9223372036854775807",
            "[storage.compaction]\nenabled = true\nraw_retention_days = 0",
        ] {
            let config: Config = toml::from_str(text).expect("parse invalid policy");
            assert!(config.validate().is_err(), "{text}");
        }
    }

    #[test]
    fn load_missing_file_returns_default() {
        let result = Config::load_from(Path::new("/nonexistent/path/config.toml"));
        assert!(result.is_ok());
        let config = result.unwrap();
        assert_eq!(config.general.timeout_seconds, 30);
    }

    #[test]
    fn load_valid_toml() {
        let mut file = NamedTempFile::new().unwrap();
        writeln!(
            file,
            r"
[general]
timeout_seconds = 60
include_status = true

[output]
color = false
pretty = true
 "
        )
        .unwrap();

        let config = Config::load_from(file.path()).unwrap();
        assert_eq!(config.general.timeout_seconds, 60);
        assert!(config.general.include_status);
        assert!(!config.output.color);
        assert!(config.output.pretty);
    }

    #[test]
    fn load_invalid_toml_returns_error() {
        let mut file = NamedTempFile::new().unwrap();
        writeln!(file, "this is not valid toml {{{{").unwrap();

        let result = Config::load_from(file.path());
        assert!(result.is_err());
    }

    #[test]
    fn roundtrip_save_load() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");

        let mut config = Config::default();
        config.general.timeout_seconds = 120;
        config.output.pretty = true;

        config.save_to(&path).unwrap();
        let loaded = Config::load_from(&path).unwrap();

        assert_eq!(loaded.general.timeout_seconds, 120);
        assert!(loaded.output.pretty);
    }

    #[test]
    fn validate_default_config_is_valid() {
        let config = Config::default();
        assert!(config.validate().is_ok());
    }

    #[test]
    fn automatic_switching_requires_individual_provider_opt_in() {
        assert!(Config::default().auto_switch.providers.is_empty());
        let configured: Config = toml::from_str(
            "[auto_switch.providers.zai]\nenabled = true\nthreshold_percent = 95\n\
             minimum_remaining_percent = 30\ncooldown_seconds = 1200\nmax_switches_per_hour = 2\n\
             [auto_switch.providers.claude]\nthreshold_percent = 90",
        )
        .unwrap();
        assert!(configured.validate().is_ok());
        let saved: Config = toml::from_str(&toml::to_string(&configured).unwrap()).unwrap();
        assert_eq!(saved.auto_switch, configured.auto_switch);
        let policy = saved.auto_switch.policy(Provider::Zai).unwrap();
        assert_eq!(policy.threshold_percent, 95.0);
        assert_eq!(policy.forecast_minutes, None);
        assert_eq!(policy.minimum_remaining_percent, 30.0);
        assert_eq!(policy.cooldown_seconds, 1200);
        assert_eq!(policy.max_switches_per_hour, 2);
        assert!(saved.auto_switch.policy(Provider::Claude).is_none());
    }

    #[test]
    fn automatic_switching_rejects_unbounded_or_ambiguous_policy() {
        for invalid in [
            "threshold_percent = 0",
            "threshold_percent = 101",
            "threshold_percent = nan",
            "minimum_remaining_percent = 10",
            "minimum_remaining_percent = 101",
            "minimum_remaining_percent = inf",
            "cooldown_seconds = 0",
            "cooldown_seconds = 86401",
            "max_switches_per_hour = 0",
            "max_switches_per_hour = 61",
            "forecast_minutes = 0",
            "forecast_minutes = 1441",
        ] {
            let config: Config =
                toml::from_str(&format!("[auto_switch.providers.zai]\n{invalid}")).unwrap();
            assert!(config.validate().is_err(), "{invalid}");
        }
        for provider in ["glm", "ZAI", "vertexai", "kiro", "antigravity", "unknown"] {
            let config: Config = toml::from_str(&format!(
                "[auto_switch.providers.{provider}]\nenabled = true"
            ))
            .unwrap();
            assert!(config.validate().is_err(), "{provider}");
        }
        assert!(toml::from_str::<Config>("[auto_switch.providers.zai]\nenabeld = true").is_err());
        assert!(toml::from_str::<Config>("[auto_switch]\nenabled = true").is_err());
    }

    #[test]
    fn forecast_switching_is_opt_in_and_round_trips_its_bounded_horizon() {
        for minutes in [1, 30, 1440] {
            let configured: Config = toml::from_str(&format!(
                "[auto_switch.providers.zai]\nenabled = true\nforecast_minutes = {minutes}"
            ))
            .unwrap();
            configured.validate().unwrap();
            let saved: Config = toml::from_str(&toml::to_string(&configured).unwrap()).unwrap();
            assert_eq!(
                saved
                    .auto_switch
                    .policy(Provider::Zai)
                    .unwrap()
                    .forecast_minutes,
                Some(minutes)
            );
        }
        for invalid in ["-1", "1.5", "'30'", "true"] {
            assert!(
                toml::from_str::<Config>(&format!(
                    "[auto_switch.providers.zai]\nforecast_minutes = {invalid}"
                ))
                .is_err()
            );
        }
    }

    #[test]
    fn notification_settings_are_opt_in_and_validated() {
        assert!(!Config::default().notifications.enabled);
        let configured: Config = toml::from_str(
            "[notifications]\nenabled = true\nthresholds_percent = [80,95]\ncooldown_seconds = 60\n\
             [notifications.forecast]\nwarning_minutes = 45\nurgent_minutes = 20\ncritical_minutes = 5",
        ).unwrap();
        assert!(configured.validate().is_ok());
        let roundtrip: Config = toml::from_str(&toml::to_string(&configured).unwrap()).unwrap();
        assert!(roundtrip.notifications.enabled);
        assert_eq!(roundtrip.notifications.forecast.warning_minutes, 45);
        for invalid in [
            "thresholds_percent = [95,80]",
            "thresholds_percent = []",
            "cooldown_seconds = 0",
            "cooldown_seconds = 86401",
            "forecast.warning_minutes = 10",
            "forecast.critical_minutes = 0",
        ] {
            let config: Config = toml::from_str(&format!("[notifications]\n{invalid}")).unwrap();
            assert!(config.validate().is_err(), "{invalid}");
        }
        assert!(toml::from_str::<Config>("[notifications]\nunknown_setting = true").is_err());
    }

    #[test]
    fn api_rate_limits_are_configurable_and_validated() {
        assert!(Config::default().api.rate_limit.enabled);
        let configured: Config = toml::from_str(
            "[api.rate_limit]\nenabled = false\nrequests_per_minute = 120\nburst = 30\nmax_clients = 256",
        )
        .unwrap();
        assert!(configured.validate().is_ok());
        let saved: Config = toml::from_str(&toml::to_string(&configured).unwrap()).unwrap();
        assert!(!saved.api.rate_limit.enabled);
        assert_eq!(saved.api.rate_limit.requests_per_minute, 120);
        assert_eq!(saved.api.rate_limit.burst, 30);
        assert_eq!(saved.api.rate_limit.max_clients, 256);
        for invalid in [
            "requests_per_minute = 0",
            "requests_per_minute = 60001",
            "burst = 0",
            "burst = 10001",
            "max_clients = 0",
            "max_clients = 65537",
        ] {
            let config: Config = toml::from_str(&format!("[api.rate_limit]\n{invalid}")).unwrap();
            assert!(config.validate().is_err(), "{invalid}");
        }
        assert!(toml::from_str::<Config>("[api.rate_limit]\nrequests_per_minte = 100").is_err());
    }

    #[test]
    fn validate_invalid_provider_name() {
        let mut config = Config::default();
        config.providers.default_providers = vec!["invalid_provider".to_string()];
        let result = config.validate();
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("Invalid provider"));
    }

    #[test]
    fn validate_invalid_format() {
        let mut config = Config::default();
        config.output.format = Some("invalid_format".to_string());
        let result = config.validate();
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("Invalid format"));
    }

    #[test]
    fn validate_timeout_zero_is_invalid() {
        let mut config = Config::default();
        config.general.timeout_seconds = 0;
        let result = config.validate();
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("Timeout must be between"));
    }

    #[test]
    fn validate_timeout_too_high_is_invalid() {
        let mut config = Config::default();
        config.general.timeout_seconds = 500;
        let result = config.validate();
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("Timeout must be between"));
    }

    #[test]
    fn validate_valid_formats() {
        for format in &["human", "json", "md"] {
            let mut config = Config::default();
            config.output.format = Some(format.to_string());
            assert!(
                config.validate().is_ok(),
                "Format '{format}' should be valid"
            );
        }
    }

    // -------------------------------------------------------------------------
    // ResolvedConfig tests
    // -------------------------------------------------------------------------

    /// Set an environment variable in a test.
    ///
    /// The calling test must hold [`lock_env`] for its whole body (bind
    /// `let _env = lock_env();` first), so that no other test reads or writes
    /// the environment between this call and the assertions that depend on it.
    #[allow(unsafe_code)]
    fn set_env(key: &str, value: &str) {
        assert!(env_lock_held(), "hold lock_env() before mutating env");
        // SAFETY: the caller holds the process-wide env lock, so no other
        // test thread touches the environment concurrently.
        unsafe { std::env::set_var(key, value) };
    }

    /// Remove an environment variable in a test (see [`set_env`]).
    #[allow(unsafe_code)]
    fn remove_env(key: &str) {
        assert!(env_lock_held(), "hold lock_env() before mutating env");
        // SAFETY: the caller holds the process-wide env lock, so no other
        // test thread touches the environment concurrently.
        unsafe { std::env::remove_var(key) };
    }

    /// Helper to create a default CLI struct for testing.
    fn make_test_cli() -> Cli {
        Cli {
            command: None,
            format: None,
            json: false,
            pretty: false,
            no_color: false,
            log_level: None,
            json_output: false,
            verbose: false,
            debug_rich: false,
        }
    }

    /// Helper to create default usage args for testing.
    fn make_test_usage_args() -> UsageArgs {
        UsageArgs {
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

    #[test]
    fn config_source_display() {
        assert_eq!(format!("{}", ConfigSource::Cli), "CLI flag");
        assert_eq!(format!("{}", ConfigSource::Env), "environment variable");
        assert_eq!(format!("{}", ConfigSource::ConfigFile), "config file");
        assert_eq!(format!("{}", ConfigSource::Default), "default");
    }

    #[test]
    fn resolved_config_default_values() {
        let _env = lock_env();
        // Clear any env vars that might affect the test
        remove_env(ENV_PROVIDERS);
        remove_env(ENV_FORMAT);
        remove_env(ENV_TIMEOUT);
        remove_env(ENV_NO_COLOR);
        remove_env(ENV_VERBOSE);
        remove_env(ENV_PRETTY);
        remove_env(ENV_CONFIG);

        let cli = make_test_cli();
        let resolved = ResolvedConfig::resolve(&cli, None).unwrap();

        // Check defaults
        assert_eq!(resolved.format, OutputFormat::Human);
        assert!(!resolved.no_color);
        assert!(!resolved.verbose);
        assert!(!resolved.pretty);
        assert!(!resolved.include_status);
    }

    #[test]
    fn resolved_config_cli_json_flag() {
        let _env = lock_env();
        remove_env(ENV_FORMAT);

        let mut cli = make_test_cli();
        cli.json = true;

        let resolved = ResolvedConfig::resolve(&cli, None).unwrap();

        assert_eq!(resolved.format, OutputFormat::Json);
        assert_eq!(resolved.sources.format, ConfigSource::Cli);
    }

    #[test]
    fn resolved_config_cli_format_flag() {
        let _env = lock_env();
        remove_env(ENV_FORMAT);

        let mut cli = make_test_cli();
        cli.format = Some(OutputFormat::Md);

        let resolved = ResolvedConfig::resolve(&cli, None).unwrap();

        assert_eq!(resolved.format, OutputFormat::Md);
        assert_eq!(resolved.sources.format, ConfigSource::Cli);
    }

    #[test]
    fn explicit_report_format_overrides_an_invalid_environment_default() {
        let _env = lock_env();
        set_env(ENV_FORMAT, "not-a-format");
        let mut config = Config::default();
        config.output.format = Some("json".into());
        let mut cli = make_test_cli();
        assert!(ResolvedOutput::from_config(&cli, &config).is_err());
        assert_eq!(ResolvedOutput::fallback(&cli).format, OutputFormat::Human);

        for format in [OutputFormat::Human, OutputFormat::Json, OutputFormat::Md] {
            cli.format = Some(format);
            assert_eq!(
                ResolvedOutput::from_config(&cli, &config).unwrap().format,
                format,
            );
        }
        cli.format = Some(OutputFormat::Human);
        cli.json = true;
        assert_eq!(
            ResolvedOutput::from_config(&cli, &config).unwrap().format,
            OutputFormat::Json,
        );
        remove_env(ENV_FORMAT);
    }

    #[test]
    fn false_environment_flags_override_file_defaults_without_disabling_no_color() {
        let _env = lock_env();
        remove_env(ENV_FORMAT);
        remove_env(ENV_NO_COLOR_STD);
        set_env(ENV_NO_COLOR, "false");
        set_env(ENV_PRETTY, "0");
        let mut config = Config::default();
        config.output.color = false;
        config.output.pretty = true;
        let mut cli = make_test_cli();
        let output = ResolvedOutput::from_config(&cli, &config).unwrap();
        assert!(!output.no_color);
        assert!(!output.pretty);

        set_env(ENV_NO_COLOR_STD, "");
        assert!(ResolvedOutput::from_config(&cli, &config).unwrap().no_color);
        remove_env(ENV_NO_COLOR_STD);
        cli.no_color = true;
        cli.pretty = true;
        let output = ResolvedOutput::from_config(&cli, &config).unwrap();
        assert!(output.no_color);
        assert!(output.pretty);
        remove_env(ENV_NO_COLOR);
        remove_env(ENV_PRETTY);
    }

    #[test]
    fn resolved_config_cli_verbose_flag() {
        let _env = lock_env();
        remove_env(ENV_VERBOSE);

        let mut cli = make_test_cli();
        cli.verbose = true;

        let resolved = ResolvedConfig::resolve(&cli, None).unwrap();

        assert!(resolved.verbose);
        assert_eq!(resolved.sources.verbose, ConfigSource::Cli);
    }

    #[test]
    fn resolved_config_cli_no_color_flag() {
        let _env = lock_env();
        remove_env(ENV_NO_COLOR);
        remove_env(ENV_NO_COLOR_STD);

        let mut cli = make_test_cli();
        cli.no_color = true;

        let resolved = ResolvedConfig::resolve(&cli, None).unwrap();

        assert!(resolved.no_color);
        assert_eq!(resolved.sources.no_color, ConfigSource::Cli);
    }

    #[test]
    fn resolved_config_cli_pretty_flag() {
        let _env = lock_env();
        remove_env(ENV_PRETTY);

        let mut cli = make_test_cli();
        cli.pretty = true;

        let resolved = ResolvedConfig::resolve(&cli, None).unwrap();

        assert!(resolved.pretty);
        assert_eq!(resolved.sources.pretty, ConfigSource::Cli);
    }

    #[test]
    fn resolved_config_usage_args_provider() {
        let _env = lock_env();
        remove_env(ENV_PROVIDERS);

        let cli = make_test_cli();
        let mut usage_args = make_test_usage_args();
        usage_args.provider = Some("claude".to_string());

        let resolved = ResolvedConfig::resolve(&cli, Some(&usage_args)).unwrap();

        assert_eq!(resolved.providers.len(), 1);
        assert_eq!(resolved.providers[0], Provider::Claude);
        assert_eq!(resolved.sources.providers, ConfigSource::Cli);
    }

    #[test]
    fn resolved_config_usage_args_provider_both() {
        let _env = lock_env();
        remove_env(ENV_PROVIDERS);

        let cli = make_test_cli();
        let mut usage_args = make_test_usage_args();
        usage_args.provider = Some("both".to_string());

        let resolved = ResolvedConfig::resolve(&cli, Some(&usage_args)).unwrap();

        assert_eq!(resolved.providers.len(), 2);
        assert!(resolved.providers.contains(&Provider::Claude));
        assert!(resolved.providers.contains(&Provider::Codex));
    }

    #[test]
    fn resolved_config_usage_args_timeout() {
        let _env = lock_env();
        remove_env(ENV_TIMEOUT);

        let cli = make_test_cli();
        let mut usage_args = make_test_usage_args();
        usage_args.web_timeout = Some(120);

        let resolved = ResolvedConfig::resolve(&cli, Some(&usage_args)).unwrap();

        assert_eq!(resolved.timeout, Duration::from_secs(120));
        assert_eq!(resolved.sources.timeout, ConfigSource::Cli);
    }

    #[test]
    fn resolved_config_usage_args_status() {
        // `resolve` reads the CAUT_* environment even though this test sets none.
        let _env = lock_env();
        let cli = make_test_cli();
        let mut usage_args = make_test_usage_args();
        usage_args.status = true;

        let resolved = ResolvedConfig::resolve(&cli, Some(&usage_args)).unwrap();

        assert!(resolved.include_status);
        assert_eq!(resolved.sources.include_status, ConfigSource::Cli);
    }

    #[test]
    fn parse_format_valid_values() {
        assert_eq!(
            ResolvedConfig::parse_format("human").unwrap(),
            OutputFormat::Human
        );
        assert_eq!(
            ResolvedConfig::parse_format("json").unwrap(),
            OutputFormat::Json
        );
        assert_eq!(
            ResolvedConfig::parse_format("md").unwrap(),
            OutputFormat::Md
        );
        assert_eq!(
            ResolvedConfig::parse_format("markdown").unwrap(),
            OutputFormat::Md
        );
        assert_eq!(
            ResolvedConfig::parse_format("JSON").unwrap(),
            OutputFormat::Json
        );
    }

    #[test]
    fn parse_format_invalid_value() {
        let result = ResolvedConfig::parse_format("invalid");
        assert!(result.is_err());
    }

    #[test]
    fn parse_provider_arg_single() {
        let providers = ResolvedConfig::parse_provider_arg("claude").unwrap();
        assert_eq!(providers.len(), 1);
        assert_eq!(providers[0], Provider::Claude);
    }

    #[test]
    fn parse_provider_arg_both() {
        let providers = ResolvedConfig::parse_provider_arg("both").unwrap();
        assert_eq!(providers.len(), 2);
        assert!(providers.contains(&Provider::Claude));
        assert!(providers.contains(&Provider::Codex));
    }

    #[test]
    fn parse_provider_arg_all() {
        let providers = ResolvedConfig::parse_provider_arg("all").unwrap();
        assert_eq!(providers.len(), Provider::ALL.len());
    }

    #[test]
    fn is_env_truthy_values() {
        let _env = lock_env();
        set_env("TEST_TRUTHY_1", "1");
        set_env("TEST_TRUTHY_TRUE", "true");
        set_env("TEST_TRUTHY_YES", "yes");
        set_env("TEST_TRUTHY_ON", "on");
        set_env("TEST_TRUTHY_FALSE", "false");
        set_env("TEST_TRUTHY_0", "0");

        assert!(ResolvedConfig::is_env_truthy("TEST_TRUTHY_1"));
        assert!(ResolvedConfig::is_env_truthy("TEST_TRUTHY_TRUE"));
        assert!(ResolvedConfig::is_env_truthy("TEST_TRUTHY_YES"));
        assert!(ResolvedConfig::is_env_truthy("TEST_TRUTHY_ON"));
        assert!(!ResolvedConfig::is_env_truthy("TEST_TRUTHY_FALSE"));
        assert!(!ResolvedConfig::is_env_truthy("TEST_TRUTHY_0"));
        assert!(!ResolvedConfig::is_env_truthy("TEST_NONEXISTENT"));

        // Clean up
        remove_env("TEST_TRUTHY_1");
        remove_env("TEST_TRUTHY_TRUE");
        remove_env("TEST_TRUTHY_YES");
        remove_env("TEST_TRUTHY_ON");
        remove_env("TEST_TRUTHY_FALSE");
        remove_env("TEST_TRUTHY_0");
    }

    // -------------------------------------------------------------------------
    // Environment Variable Override Tests
    // -------------------------------------------------------------------------

    #[test]
    fn env_providers_comma_separated() {
        let _env = lock_env();
        remove_env(ENV_CONFIG);
        set_env(ENV_PROVIDERS, "claude,codex");

        let cli = make_test_cli();
        let resolved = ResolvedConfig::resolve(&cli, None).unwrap();

        assert_eq!(resolved.providers.len(), 2);
        assert!(resolved.providers.contains(&Provider::Claude));
        assert!(resolved.providers.contains(&Provider::Codex));
        assert_eq!(resolved.sources.providers, ConfigSource::Env);

        remove_env(ENV_PROVIDERS);
    }

    #[test]
    fn env_providers_single() {
        let _env = lock_env();
        remove_env(ENV_CONFIG);
        set_env(ENV_PROVIDERS, "claude");

        let cli = make_test_cli();
        let resolved = ResolvedConfig::resolve(&cli, None).unwrap();

        assert_eq!(resolved.providers.len(), 1);
        assert_eq!(resolved.providers[0], Provider::Claude);
        assert_eq!(resolved.sources.providers, ConfigSource::Env);

        remove_env(ENV_PROVIDERS);
    }

    #[test]
    fn env_format_override() {
        let _env = lock_env();
        remove_env(ENV_CONFIG);
        set_env(ENV_FORMAT, "json");

        let cli = make_test_cli();
        let resolved = ResolvedConfig::resolve(&cli, None).unwrap();

        assert_eq!(resolved.format, OutputFormat::Json);
        assert_eq!(resolved.sources.format, ConfigSource::Env);

        remove_env(ENV_FORMAT);
    }

    #[test]
    fn env_timeout_override() {
        let _env = lock_env();
        remove_env(ENV_CONFIG);
        set_env(ENV_TIMEOUT, "90");

        let cli = make_test_cli();
        let resolved = ResolvedConfig::resolve(&cli, None).unwrap();

        assert_eq!(resolved.timeout, Duration::from_secs(90));
        assert_eq!(resolved.sources.timeout, ConfigSource::Env);

        remove_env(ENV_TIMEOUT);
    }

    #[test]
    fn env_no_color_override() {
        let _env = lock_env();
        remove_env(ENV_CONFIG);
        remove_env(ENV_NO_COLOR_STD);
        set_env(ENV_NO_COLOR, "1");

        let cli = make_test_cli();
        let resolved = ResolvedConfig::resolve(&cli, None).unwrap();

        assert!(resolved.no_color);
        assert_eq!(resolved.sources.no_color, ConfigSource::Env);

        remove_env(ENV_NO_COLOR);
    }

    #[test]
    fn env_no_color_std_override() {
        let _env = lock_env();
        remove_env(ENV_CONFIG);
        remove_env(ENV_NO_COLOR);
        set_env(ENV_NO_COLOR_STD, ""); // Any value works for NO_COLOR standard

        let cli = make_test_cli();
        let resolved = ResolvedConfig::resolve(&cli, None).unwrap();

        assert!(resolved.no_color);
        assert_eq!(resolved.sources.no_color, ConfigSource::Env);

        remove_env(ENV_NO_COLOR_STD);
    }

    #[test]
    fn env_verbose_override() {
        let _env = lock_env();
        remove_env(ENV_CONFIG);
        set_env(ENV_VERBOSE, "true");

        let cli = make_test_cli();
        let resolved = ResolvedConfig::resolve(&cli, None).unwrap();

        assert!(resolved.verbose);
        assert_eq!(resolved.sources.verbose, ConfigSource::Env);

        remove_env(ENV_VERBOSE);
    }

    #[test]
    fn env_pretty_override() {
        let _env = lock_env();
        remove_env(ENV_CONFIG);
        set_env(ENV_PRETTY, "yes");

        let cli = make_test_cli();
        let resolved = ResolvedConfig::resolve(&cli, None).unwrap();

        assert!(resolved.pretty);
        assert_eq!(resolved.sources.pretty, ConfigSource::Env);

        remove_env(ENV_PRETTY);
    }

    #[test]
    fn cli_json_flag_overrides_env() {
        let _env = lock_env();
        remove_env(ENV_CONFIG);
        set_env(ENV_FORMAT, "md");

        let mut cli = make_test_cli();
        cli.json = true; // --json flag explicitly set

        let resolved = ResolvedConfig::resolve(&cli, None).unwrap();

        // CLI --json flag takes precedence over env
        assert_eq!(resolved.format, OutputFormat::Json);
        assert_eq!(resolved.sources.format, ConfigSource::Cli);

        remove_env(ENV_FORMAT);
    }

    #[test]
    fn env_format_has_priority_over_default_cli_format() {
        // Note: When CLI format is default (Human), env var takes precedence
        // This is because clap's default_value means we can't distinguish
        // "user explicitly passed --format human" from "default value"
        let _env = lock_env();
        remove_env(ENV_CONFIG);
        set_env(ENV_FORMAT, "md");

        let cli = make_test_cli(); // format = Human (default)

        let resolved = ResolvedConfig::resolve(&cli, None).unwrap();

        // Env takes precedence over CLI default
        assert_eq!(resolved.format, OutputFormat::Md);
        assert_eq!(resolved.sources.format, ConfigSource::Env);

        remove_env(ENV_FORMAT);
    }

    // -------------------------------------------------------------------------
    // Per-Provider Settings Tests
    // -------------------------------------------------------------------------

    #[test]
    fn per_provider_default_settings() {
        let config = Config::default();

        let claude_settings = config.providers.get_settings("claude");
        let codex_settings = config.providers.get_settings("codex");
        assert!(claude_settings.enabled);
        assert!(codex_settings.enabled);
        assert!(claude_settings.api_base.is_none());
        assert!(codex_settings.api_base.is_none());
    }

    #[test]
    fn per_provider_custom_settings() {
        let mut file = NamedTempFile::new().unwrap();
        writeln!(
            file,
            r#"
[providers.claude]
enabled = false
api_base = "https://custom-claude.example.com"

[providers.codex]
enabled = true
api_base = "https://custom-codex.example.com"
"#
        )
        .unwrap();

        let config = Config::load_from(file.path()).unwrap();

        let claude_settings = config.providers.get_settings("claude");
        let codex_settings = config.providers.get_settings("codex");
        assert!(!claude_settings.enabled);
        assert_eq!(
            claude_settings.api_base,
            Some("https://custom-claude.example.com".to_string())
        );
        assert!(codex_settings.enabled);
        assert_eq!(
            codex_settings.api_base,
            Some("https://custom-codex.example.com".to_string())
        );
    }

    #[test]
    fn default_providers_from_config_file() {
        let mut file = NamedTempFile::new().unwrap();
        writeln!(
            file,
            r#"
[providers]
default_providers = ["codex"]
"#
        )
        .unwrap();

        let config = Config::load_from(file.path()).unwrap();

        assert_eq!(config.providers.default_providers, vec!["codex"]);
    }

    // -------------------------------------------------------------------------
    // Nested Config Section Tests
    // -------------------------------------------------------------------------

    #[test]
    fn nested_general_config() {
        let mut file = NamedTempFile::new().unwrap();
        writeln!(
            file,
            r#"
[general]
timeout_seconds = 45
include_status = true
log_level = "debug"
"#
        )
        .unwrap();

        let config = Config::load_from(file.path()).unwrap();

        assert_eq!(config.general.timeout_seconds, 45);
        assert!(config.general.include_status);
        assert_eq!(config.general.log_level, Some("debug".to_string()));
    }

    #[test]
    fn nested_output_config() {
        let mut file = NamedTempFile::new().unwrap();
        writeln!(
            file,
            r#"
[output]
format = "json"
color = false
pretty = true
"#
        )
        .unwrap();

        let config = Config::load_from(file.path()).unwrap();

        assert_eq!(config.output.format, Some("json".to_string()));
        assert!(!config.output.color);
        assert!(config.output.pretty);
    }

    #[test]
    fn all_nested_sections_combined() {
        let mut file = NamedTempFile::new().unwrap();
        writeln!(
            file,
            r#"
[general]
timeout_seconds = 60
include_status = true

[providers]
default_providers = ["claude", "codex"]

[providers.claude]
enabled = true

[providers.codex]
enabled = false

[output]
format = "md"
color = true
pretty = false
"#
        )
        .unwrap();

        let config = Config::load_from(file.path()).unwrap();

        // General section
        assert_eq!(config.general.timeout_seconds, 60);
        assert!(config.general.include_status);

        // Providers section
        assert_eq!(config.providers.default_providers, vec!["claude", "codex"]);
        assert!(config.providers.get_settings("claude").enabled);
        assert!(!config.providers.get_settings("codex").enabled);

        // Output section
        assert_eq!(config.output.format, Some("md".to_string()));
        assert!(config.output.color);
        assert!(!config.output.pretty);
    }

    // -------------------------------------------------------------------------
    // Forward Compatibility Tests
    // -------------------------------------------------------------------------

    #[test]
    fn unknown_fields_are_ignored() {
        // serde(default) should ignore unknown fields
        let mut file = NamedTempFile::new().unwrap();
        writeln!(
            file,
            r#"
[general]
timeout_seconds = 30
future_field = "some_value"
another_unknown = 42

[unknown_section]
foo = "bar"
"#
        )
        .unwrap();

        let config = Config::load_from(file.path());

        // Should load successfully, ignoring unknown fields
        assert!(config.is_ok());
        let config = config.unwrap();
        assert_eq!(config.general.timeout_seconds, 30);
    }

    #[test]
    fn partial_config_uses_defaults() {
        // Only specify some fields, rest should use defaults
        let mut file = NamedTempFile::new().unwrap();
        writeln!(
            file,
            r"
[general]
timeout_seconds = 45
"
        )
        .unwrap();

        let config = Config::load_from(file.path()).unwrap();

        // Specified value
        assert_eq!(config.general.timeout_seconds, 45);

        // Default values for unspecified fields
        assert!(!config.general.include_status); // default is false
        assert!(config.output.color); // default is true
        assert!(!config.output.pretty); // default is false
        assert!(config.providers.get_settings("claude").enabled); // default is true
    }

    // -------------------------------------------------------------------------
    // Config Path Override Tests
    // -------------------------------------------------------------------------

    #[test]
    fn caut_config_env_override() {
        let _env = lock_env();
        // Create a temp config file
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("custom_config.toml");

        // Write custom config
        std::fs::write(
            &config_path,
            r"
[general]
timeout_seconds = 99

[output]
pretty = true
",
        )
        .unwrap();

        // Set CAUT_CONFIG to point to custom file
        set_env(ENV_CONFIG, config_path.to_str().unwrap());

        let cli = make_test_cli();
        let resolved = ResolvedConfig::resolve(&cli, None).unwrap();

        // Should use values from custom config
        assert_eq!(resolved.timeout, Duration::from_secs(99));
        assert!(resolved.pretty);
        assert_eq!(resolved.sources.timeout, ConfigSource::ConfigFile);
        assert_eq!(resolved.sources.pretty, ConfigSource::ConfigFile);

        remove_env(ENV_CONFIG);
    }

    // -------------------------------------------------------------------------
    // Config Validation Edge Cases
    // -------------------------------------------------------------------------

    #[test]
    fn validate_valid_provider_names() {
        let mut config = Config::default();
        config.providers.default_providers = vec!["claude".to_string(), "codex".to_string()];

        assert!(config.validate().is_ok());
    }

    #[test]
    fn validate_empty_providers_is_valid() {
        let mut config = Config::default();
        config.providers.default_providers = vec![];

        // Empty providers should be valid (uses defaults at runtime)
        assert!(config.validate().is_ok());
    }

    #[test]
    fn validate_boundary_timeout() {
        // Minimum valid timeout
        let mut config = Config::default();
        config.general.timeout_seconds = 1;
        assert!(config.validate().is_ok());

        // Maximum valid timeout
        config.general.timeout_seconds = 300;
        assert!(config.validate().is_ok());

        // Just over maximum
        config.general.timeout_seconds = 301;
        assert!(config.validate().is_err());
    }

    #[test]
    fn validate_provider_strategy_allowlists() {
        for text in [
            "[providers.claude]\nstrategies = ['oauth', 'cli-pty']",
            "[providers.codex]\nstrategies = ['codex-oauth', 'web']",
            "[providers.kiro]\nstrategies = ['api']",
        ] {
            let config: Config = toml::from_str(text).unwrap();
            assert!(config.validate().is_ok(), "{text}");
        }
        for text in [
            "[providers.codex]\nstrategies = []",
            "[providers.claude]\nstrategies = ['oauth', '']",
            "[providers.claude]\nstrategies = ['codex-oauth']",
            "[providers.gemini]\nstrategies = ['web']",
            "[providers.amp]\nenabled = false\nstrategies = ['unknown']",
        ] {
            let config: Config = toml::from_str(text).unwrap();
            let error = config.validate().unwrap_err();
            assert!(error.to_string().contains("strategies"), "{text}: {error}");
        }
    }

    // -------------------------------------------------------------------------
    // Default Values Documentation Tests
    // -------------------------------------------------------------------------

    #[test]
    fn default_config_documents_sensible_defaults() {
        let config = Config::default();

        // Document all default values
        assert_eq!(
            config.general.timeout_seconds, 30,
            "Default timeout should be 30 seconds"
        );
        assert!(
            !config.general.include_status,
            "Status should be off by default"
        );
        assert!(
            config.general.log_level.is_none(),
            "Log level should use system default"
        );

        assert!(
            config.output.color,
            "Color output should be enabled by default"
        );
        assert!(
            !config.output.pretty,
            "Pretty output should be off by default"
        );
        assert!(
            config.output.format.is_none(),
            "Format should use CLI default (human)"
        );

        assert_eq!(
            config.providers.default_providers,
            vec!["claude", "codex"],
            "Default providers should be claude and codex"
        );
        assert!(
            config.providers.get_settings("claude").enabled,
            "Claude should be enabled by default"
        );
        assert!(
            config.providers.get_settings("codex").enabled,
            "Codex should be enabled by default"
        );
    }
}
