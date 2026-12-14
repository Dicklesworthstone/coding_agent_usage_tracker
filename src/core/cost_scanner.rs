//! Local cost scanning for Claude, Codex and Gemini.
//!
//! Scans local JSONL history files and stats caches to compute
//! usage statistics for the cost command.

use crate::core::models::{
    CostDailyEntry, CostModelBreakdown, CostPayload, CostTotals, UndatedCostUsage,
};
use crate::core::pricing::{PricingTable, canonical_model_id};
use crate::core::provider::Provider;
use crate::core::session_logs::{
    SessionResponse, claude_config_dirs, codex_config_dirs, codex_session_dirs, collect_logs_for,
    gemini_config_dirs, scan_directories, scan_directories_retained,
};
use crate::error::{CautError, Result};
use crate::storage::session_history::{ArchiveRevision, ArchiveSnapshot};
use crate::storage::{cache, paths::AppPaths};
use chrono::{DateTime, Duration, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Days of history the cost command reports.
const COST_WINDOW_DAYS: i64 = 30;

fn reporting_days(now: DateTime<Utc>) -> RangeInclusive<NaiveDate> {
    let today = now.date_naive();
    (today - Duration::days(COST_WINDOW_DAYS - 1))..=today
}

/// Version of the on-disk envelope. The build revision also invalidates cached
/// prices and parser results when a new binary is installed.
const COST_CACHE_VERSION: u32 = 10;
const COST_CACHE_BUILD: &str = concat!(
    env!("CARGO_PKG_VERSION"),
    ":",
    env!("VERGEN_GIT_SHA"),
    ":",
    env!("VERGEN_BUILD_TIMESTAMP")
);

/// A metadata-only manifest avoids re-reading every transcript on repeated
/// queries. File identity and change time detect replacements that preserve
/// length and modification time on Unix.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct CostInputFile {
    path: PathBuf,
    len: u64,
    modified: SystemTime,
    created: Option<SystemTime>,
    #[cfg(unix)]
    identity: (u64, u64, i64, i64),
}

impl CostInputFile {
    fn read(path: PathBuf) -> std::io::Result<Self> {
        // Reject pipes and other special files before opening them: even a
        // metadata probe must not wait for a stream writer that never arrives.
        if !path.metadata()?.is_file() {
            return Err(std::io::Error::other("cost source is not a regular file"));
        }
        let metadata = File::open(&path)?.metadata()?;
        if !metadata.is_file() {
            return Err(std::io::Error::other("cost source is not a regular file"));
        }
        Ok(Self {
            path,
            len: metadata.len(),
            modified: metadata.modified()?,
            created: metadata.created().ok(),
            #[cfg(unix)]
            identity: {
                use std::os::unix::fs::MetadataExt;
                (
                    metadata.dev(),
                    metadata.ino(),
                    metadata.ctime(),
                    metadata.ctime_nsec(),
                )
            },
        })
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct CachedCostScan {
    version: u32,
    build: String,
    pricing_digest: Option<String>,
    history_revision: Option<ArchiveRevision>,
    history_digest: Option<String>,
    history_inputs: Vec<CostInputFile>,
    history_context: Option<HistoryCacheContext>,
    day: NaiveDate,
    roots: Vec<PathBuf>,
    inputs: Vec<CostInputFile>,
    payload: CostPayload,
}

/// A revision is meaningful only within its archive and effective policy.
/// Data and cache directories can be configured independently, and changing
/// retention must not reuse a report that skipped the new pruning policy.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct HistoryCacheContext {
    path: PathBuf,
    detailed_retention_days: Option<i64>,
    aggregate_retention_days: Option<i64>,
    max_size_bytes: Option<u64>,
    compaction_enabled: bool,
    prune_interval_hours: i64,
}

/// Track all files that can affect the selected provider, including new logs,
/// archive moves, and Claude's stats-cache fallback. Source roots are recorded
/// separately so environment overrides cannot reuse another account's costs.
fn cost_inputs(provider: Provider, roots: &[PathBuf]) -> std::io::Result<Vec<CostInputFile>> {
    let mut files = BTreeSet::new();
    let mut issues = Vec::new();
    for root in roots {
        let directories: &[&str] = match provider {
            Provider::Claude => &["projects"],
            Provider::Codex => &["sessions", "archived_sessions"],
            Provider::Gemini => &["tmp"],
            _ => &[],
        };
        for directory in directories {
            collect_logs_for(provider, &root.join(directory), &mut files, &mut issues);
        }
        if provider == Provider::Claude {
            let stats = root.join("stats-cache.json");
            match stats.metadata() {
                Ok(metadata) if metadata.is_file() => {
                    files.insert(stats);
                }
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
    }
    if !issues.is_empty() {
        return Err(std::io::Error::other(issues.join("; ")));
    }
    files.into_iter().map(CostInputFile::read).collect()
}

/// Claude stats cache format (from ~/.claude/stats-cache.json).
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClaudeStatsCache {
    #[allow(dead_code)]
    version: i32,
    last_computed_date: String,
    daily_activity: Vec<ClaudeDailyActivity>,
    /// Tokens per model per day (newer caches only; there is no input/output split).
    #[serde(default)]
    daily_model_tokens: Vec<ClaudeDailyModelTokens>,
}

fn stats_cache_source_issues(
    stats: &ClaudeStatsCache,
    window: &RangeInclusive<NaiveDate>,
) -> Vec<String> {
    let today = *window.end();
    let mut issues = Vec::new();
    match stats.last_computed_date.parse::<NaiveDate>() {
        Ok(computed) if computed < today => issues.push(format!(
            "Claude stats cache was last computed on {computed}; newer usage is unknown"
        )),
        Ok(computed) if computed > today => issues.push(format!(
            "Claude stats cache has a future computation date ({computed}); coverage is unknown"
        )),
        Err(_) => issues.push(format!(
            "Claude stats cache has an invalid computation date ({}); coverage is unknown",
            stats.last_computed_date
        )),
        Ok(_) => {}
    }

    let counted_dates: BTreeSet<&str> = stats
        .daily_model_tokens
        .iter()
        .filter(|day| !day.tokens_by_model.is_empty())
        .map(|day| day.date.as_str())
        .collect();
    let dates: BTreeSet<&str> = stats
        .daily_activity
        .iter()
        .map(|day| day.date.as_str())
        .chain(stats.daily_model_tokens.iter().map(|day| day.date.as_str()))
        .collect();
    for date in dates {
        match date.parse::<NaiveDate>() {
            Ok(parsed) if window.contains(&parsed) && !counted_dates.contains(date) => {
                issues.push(format!(
                    "Claude stats cache has activity without token counts on {date}"
                ));
            }
            Err(_) => issues.push(format!(
                "Claude stats cache contains an invalid activity date ({date}); usage is unassigned"
            )),
            Ok(_) => {}
        }
    }
    issues
}

/// Per-day token totals by model from Claude stats cache.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClaudeDailyModelTokens {
    date: String,
    #[serde(default)]
    tokens_by_model: BTreeMap<String, i64>,
}

/// One day of provider usage read from session logs.
#[derive(Debug, Default)]
struct DailyUsage {
    input: i64,
    output: i64,
    cache_read: i64,
    cache_creation: i64,
    cost_usd: f64,
    priced_responses: u64,
    models: BTreeMap<String, ModelUsage>,
}

#[derive(Debug, Default)]
struct ModelUsage {
    tokens: i64,
    cost: Option<f64>,
    unpriced_tokens: i64,
}

impl DailyUsage {
    const fn total_tokens(&self) -> i64 {
        self.input
            .saturating_add(self.output)
            .saturating_add(self.cache_read)
            .saturating_add(self.cache_creation)
    }

    /// Cost of the priced responses, or `None` when no response that day had a known price.
    fn cost(&self) -> Option<f64> {
        (self.priced_responses > 0).then_some(self.cost_usd)
    }
}

/// What a scan of provider session logs found.
#[derive(Debug, Default)]
struct SessionLogScan {
    /// Session log files found, inside the window or not.
    log_files: usize,
    source_issues: Vec<String>,
    history: Option<ArchiveSnapshot>,
    /// Usage per UTC date (`YYYY-MM-DD`).
    days: BTreeMap<String, DailyUsage>,
    /// Observed independently of the dated 30-day window.
    undated: Option<UndatedCostUsage>,
    /// Models whose tokens are counted but have no price in the table.
    unpriced_models: BTreeSet<String>,
}

/// Daily activity entry from Claude stats cache.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClaudeDailyActivity {
    date: String,
    // Activity counts are parsed but not reported: they are not token counts.
    #[allow(dead_code)]
    message_count: i64,
    #[allow(dead_code)]
    session_count: i64,
    #[allow(dead_code)]
    tool_call_count: i64,
}

/// Cost scanner for local usage data.
pub struct CostScanner {
    paths: AppPaths,
    pricing: PricingTable,
    retain_history: bool,
}

impl CostScanner {
    /// Create a scanner with built-in prices, without reading configuration.
    #[must_use]
    pub fn new() -> Self {
        Self {
            paths: AppPaths::new(),
            pricing: PricingTable::current(),
            retain_history: false,
        }
    }

    /// Create a scanner using the application's configured prices.
    ///
    /// # Errors
    /// Returns an error if the optional pricing file is unreadable or invalid.
    pub fn configured() -> Result<Self> {
        let paths = AppPaths::new();
        let pricing = PricingTable::configured()?;
        Ok(Self {
            paths,
            pricing,
            retain_history: true,
        })
    }

    /// Scan cost data for a provider. Unchanged inputs reuse a persistent cache;
    /// `refresh` forces a new scan. The cache is invalidated at UTC midnight so
    /// today's usage and the rolling window remain accurate without new logs.
    ///
    /// # Errors
    /// Returns an error if the provider does not support local cost scanning
    /// or if the stats cache or session files cannot be read.
    pub async fn scan(&self, provider: Provider, refresh: bool) -> Result<CostPayload> {
        let roots = match provider {
            Provider::Claude => claude_config_dirs()?,
            Provider::Codex => codex_config_dirs()?,
            Provider::Gemini => gemini_config_dirs()?,
            _ => {
                return Err(CautError::Config(format!(
                    "Provider {} does not support local cost scanning",
                    provider.cli_name()
                )));
            }
        };
        self.scan_cached(provider, &roots, refresh, Utc::now())
    }

    fn scan_cached(
        &self,
        provider: Provider,
        roots: &[PathBuf],
        refresh: bool,
        now: DateTime<Utc>,
    ) -> Result<CostPayload> {
        let cwd = std::env::current_dir()?;
        let roots: Vec<PathBuf> = roots
            .iter()
            .map(|root| {
                if root.is_absolute() {
                    root.clone()
                } else {
                    cwd.join(root)
                }
            })
            .collect();
        let inputs = cost_inputs(provider, &roots).ok();
        let history_inputs = self.history_inputs();
        let history_revision = self.history_revision(provider, &roots);
        let history_context = self.history_cache_context();
        let cache_path = self.paths.cost_usage_cache(provider.cli_name());
        if !refresh
            && let Some(inputs) = &inputs
            && let Ok(history_inputs) = &history_inputs
            && let Ok(history_revision) = &history_revision
            && let Ok(history_context) = &history_context
            && let Ok(file) = File::open(&cache_path)
            && let Ok(mut cached) = serde_json::from_reader::<_, CachedCostScan>(file)
            && cached.version == COST_CACHE_VERSION
            && cached.build == COST_CACHE_BUILD
            && cached.pricing_digest == self.pricing.override_digest
            && cached.history_revision.as_ref() == history_revision.as_ref()
            && cached.history_context.as_ref() == history_context.as_ref()
            && cached.day == now.date_naive()
            && cached.roots == roots
            && cached.inputs == *inputs
            && cached.payload.provider == provider.cli_name()
            && cached.payload.updated_at <= now
            && self.revalidate_cached_history(provider, &roots, &mut cached, history_inputs)
        {
            tracing::debug!(provider = provider.cli_name(), "Reusing local cost scan");
            return Ok(cached.payload);
        }

        let mut observed_history = None;
        let mut payload = self.scan_sources(provider, &roots, now, &mut observed_history)?;

        // A provider may append, replace, or archive a transcript while it is
        // being parsed. Return that observation, but never cache it against a
        // manifest captured after a change it may not have read.
        if let Some(inputs) = inputs {
            match cost_inputs(provider, &roots) {
                Ok(after) if after == inputs => {}
                Ok(_) => {
                    payload.add_source_issue(
                        "Source files changed during the scan; run again for complete totals"
                            .into(),
                    );
                    return Ok(payload);
                }
                Err(error) => {
                    payload.add_source_issue(format!(
                        "Cannot verify source files after the scan: {error}"
                    ));
                    return Ok(payload);
                }
            }
            // Verify the actual receipts as well as the revision. An external
            // repair or corruption can leave the logical revision unchanged.
            let Ok(Some(history_inputs)) =
                self.verified_history_inputs(provider, &roots, observed_history.as_ref())
            else {
                return Ok(payload);
            };
            // Config may change while the sources are being read. Do not
            // stamp a report with a policy that its scan did not observe.
            let history_context = match (history_context, self.history_cache_context()) {
                (Ok(before), Ok(after)) if before == after => after,
                _ => return Ok(payload),
            };
            let cached = CachedCostScan {
                version: COST_CACHE_VERSION,
                build: COST_CACHE_BUILD.to_string(),
                pricing_digest: self.pricing.override_digest.clone(),
                history_digest: observed_history
                    .as_ref()
                    .map(|snapshot| snapshot.content_digest.clone()),
                history_revision: observed_history.map(|snapshot| snapshot.revision),
                history_inputs,
                history_context,
                day: now.date_naive(),
                roots,
                inputs,
                payload: payload.clone(),
            };
            if let Err(error) = cache::write(&cache_path, &cached) {
                tracing::warn!(provider = provider.cli_name(), %error, "Cannot cache local cost scan");
            }
        }
        Ok(payload)
    }

    fn scan_sources(
        &self,
        provider: Provider,
        roots: &[PathBuf],
        now: DateTime<Utc>,
        history: &mut Option<ArchiveSnapshot>,
    ) -> Result<CostPayload> {
        match provider {
            Provider::Claude => self.scan_claude_dirs(roots, now, history),
            Provider::Codex => self.scan_codex_dirs(roots, now, history),
            Provider::Gemini => self.scan_gemini_dirs(roots, now, history),
            _ => Err(CautError::Config(format!(
                "Provider {} does not support local cost scanning",
                provider.cli_name()
            ))),
        }
    }

    fn history_cache_context(&self) -> Result<Option<HistoryCacheContext>> {
        if !self.retain_history {
            return Ok(None);
        }
        let retention = crate::storage::Config::load_for_invocation()?
            .storage
            .retention_policy()?;
        // Resolve relative data overrides without requiring an existing DB.
        // Keep '..' components: collapsing through a symlink can join archives.
        let path = std::path::absolute(self.paths.history_db_file())?
            .components()
            .collect();
        Ok(Some(HistoryCacheContext {
            path,
            detailed_retention_days: retention.detailed_retention_days,
            aggregate_retention_days: retention.aggregate_retention_days,
            max_size_bytes: retention.max_size_bytes,
            compaction_enabled: retention.compaction_enabled,
            prune_interval_hours: retention.prune_interval_hours,
        }))
    }

    fn history_revision(
        &self,
        provider: Provider,
        roots: &[PathBuf],
    ) -> Result<Option<ArchiveRevision>> {
        if !self.retain_history {
            return Ok(None);
        }
        crate::storage::session_history::revision(
            &self.paths.history_db_file(),
            provider,
            &history_directories(provider, roots),
        )
        .map(Some)
    }

    /// Include sidecars so commits still in SQLite's WAL invalidate a cached
    /// report even when the main database file has not changed.
    fn history_inputs(&self) -> std::io::Result<Vec<CostInputFile>> {
        if !self.retain_history {
            return Ok(Vec::new());
        }
        let path: PathBuf = std::path::absolute(self.paths.history_db_file())?
            .components()
            .collect();
        let mut inputs = Vec::new();
        for suffix in ["", "-wal", "-journal"] {
            let mut file = path.as_os_str().to_os_string();
            file.push(suffix);
            match CostInputFile::read(file.into()) {
                Ok(input) => inputs.push(input),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        Ok(inputs)
    }

    /// Other reports and quota observations can change the shared database or
    /// checkpoint its WAL without changing these receipts.
    ///
    /// Verify their exact content before reusing a payload after such metadata
    /// changes, then save the new fingerprint so later quiet hits remain metadata-only.
    fn revalidate_cached_history(
        &self,
        provider: Provider,
        roots: &[PathBuf],
        cached: &mut CachedCostScan,
        inputs: &[CostInputFile],
    ) -> bool {
        if cached.history_inputs == inputs
            && self.history_inputs().is_ok_and(|after| after == inputs)
        {
            return true;
        }
        let observed = cached
            .history_revision
            .clone()
            .zip(cached.history_digest.clone())
            .map(|(revision, content_digest)| ArchiveSnapshot {
                revision,
                content_digest,
            });
        let Ok(Some(inputs)) = self.verified_history_inputs(provider, roots, observed.as_ref())
        else {
            return false;
        };
        cached.history_inputs = inputs;
        if let Err(error) = cache::write(&self.paths.cost_usage_cache(provider.cli_name()), cached)
        {
            tracing::warn!(provider = provider.cli_name(), %error, "Cannot refresh local cost cache metadata");
        }
        true
    }

    /// The fresh payload must match a coherent archive snapshot, and that
    /// snapshot must not change while its metadata cache key is captured.
    fn verified_history_inputs(
        &self,
        provider: Provider,
        roots: &[PathBuf],
        observed: Option<&ArchiveSnapshot>,
    ) -> Result<Option<Vec<CostInputFile>>> {
        // SQLite can create an empty WAL when a read-only connection first
        // opens a checkpointed database. Establish those read sidecars before
        // bracketing the snapshot, so our own probe does not disable caching.
        self.history_revision(provider, roots)?;
        let inputs = self.history_inputs()?;
        let current = if self.retain_history {
            Some(crate::storage::session_history::snapshot(
                &self.paths.history_db_file(),
                provider,
                &history_directories(provider, roots),
            )?)
        } else {
            None
        };
        if current.as_ref() != observed || self.history_inputs()? != inputs {
            return Ok(None);
        }
        Ok(Some(inputs))
    }

    fn scan_logs(
        &self,
        provider: Provider,
        directories: &[PathBuf],
        window: &RangeInclusive<NaiveDate>,
    ) -> SessionLogScan {
        let history_path = self.retain_history.then(|| self.paths.history_db_file());
        scan_session_logs(
            provider,
            directories,
            window,
            &self.pricing,
            history_path.as_deref(),
        )
    }

    /// Scan Claude usage under the given Claude Code config directories.
    ///
    /// Session logs (`<dir>/projects/**/*.jsonl`) are the primary source: each assistant
    /// entry records the model and the API `usage` of one response. Responses are
    /// deduplicated by message and request id, because Claude Code writes one entry per
    /// content block and resumed sessions repeat earlier entries. Without session logs,
    /// `stats-cache.json` gives per-day token totals but no cost. With neither, this is an
    /// error, so a missing source is not reported as zero usage.
    fn scan_claude_dirs(
        &self,
        config_dirs: &[PathBuf],
        now: DateTime<Utc>,
        history: &mut Option<ArchiveSnapshot>,
    ) -> Result<CostPayload> {
        let window = reporting_days(now);
        let projects_dirs: Vec<PathBuf> =
            config_dirs.iter().map(|dir| dir.join("projects")).collect();
        let scan = self.scan_logs(Provider::Claude, &projects_dirs, &window);
        history.clone_from(&scan.history);
        if scan.log_files > 0 || !scan.days.is_empty() || scan.undated.is_some() {
            return Ok(payload_from_logs("claude", &scan, now));
        }

        if crate::storage::session_history::source_groups(Provider::Claude, &projects_dirs).len()
            > 1
        {
            let mut payload = payload_from_logs("claude", &scan, now);
            if config_dirs
                .iter()
                .any(|dir| dir.join("stats-cache.json").is_file())
            {
                payload.add_source_issue(
                    "Independent Claude profile stats caches lack response identities and cannot establish combined token or cost totals; only verified session receipts are included".into(),
                );
            }
            return Ok(payload);
        }

        if let Some(stats_path) = config_dirs
            .iter()
            .map(|dir| dir.join("stats-cache.json"))
            .find(|path| path.is_file())
        {
            let mut payload = Self::scan_claude_stats_cache(&stats_path, &window, now)?;
            for issue in scan.source_issues {
                payload.add_source_issue(issue);
            }
            return Ok(payload);
        }
        if !scan.source_issues.is_empty() {
            return Ok(payload_from_logs("claude", &scan, now));
        }

        let searched: Vec<String> = config_dirs
            .iter()
            .map(|dir| dir.display().to_string())
            .collect();
        Err(CautError::Config(format!(
            "no Claude usage data found: no session logs (projects/**/*.jsonl) or \
             stats-cache.json under {}",
            searched.join(" or ")
        )))
    }

    /// Fallback: per-day token totals from Claude Code's `stats-cache.json`.
    ///
    /// The cache has no input/output split, so no cost can be derived from it. Days with
    /// only message counts get no token count: a message count is not a token count.
    fn scan_claude_stats_cache(
        stats_path: &Path,
        window: &RangeInclusive<NaiveDate>,
        now: DateTime<Utc>,
    ) -> Result<CostPayload> {
        tracing::debug!(?stats_path, "Reading Claude stats cache");

        let file = File::open(stats_path)
            .map_err(|e| CautError::Config(format!("Failed to open Claude stats cache: {e}")))?;

        let stats: ClaudeStatsCache = serde_json::from_reader(file).map_err(|e| {
            CautError::ParseResponse(format!("Failed to parse Claude stats cache: {e}"))
        })?;
        let source_issues = stats_cache_source_issues(&stats, window);

        let mut days: BTreeMap<String, Option<Vec<CostModelBreakdown>>> = BTreeMap::new();
        let in_window = |date: &str| {
            date.parse::<NaiveDate>()
                .is_ok_and(|date| window.contains(&date))
        };
        for activity in &stats.daily_activity {
            if in_window(&activity.date) {
                days.entry(activity.date.clone()).or_insert(None);
            }
        }
        for day in stats.daily_model_tokens {
            if in_window(&day.date) {
                let models: Vec<_> = day
                    .tokens_by_model
                    .into_iter()
                    .map(|(model_name, tokens)| CostModelBreakdown {
                        model_name,
                        total_tokens: tokens.max(0),
                        cost: None,
                        unpriced_tokens: None,
                    })
                    .collect();
                days.insert(day.date, (!models.is_empty()).then_some(models));
            }
        }

        let today = now.format("%Y-%m-%d").to_string();
        let mut total_tokens: Option<i64> = None;
        let daily_entries: Vec<CostDailyEntry> = days
            .into_iter()
            .rev()
            .map(|(date, model_breakdowns)| {
                let tokens = model_breakdowns.as_ref().map(|rows| {
                    rows.iter()
                        .fold(0_i64, |sum, row| sum.saturating_add(row.total_tokens))
                });
                let models = model_breakdowns
                    .as_ref()
                    .map(|rows| rows.iter().map(|row| row.model_name.clone()).collect());
                if let Some(tokens) = tokens {
                    total_tokens = Some(total_tokens.unwrap_or(0).saturating_add(tokens));
                }
                CostDailyEntry {
                    date,
                    input_tokens: None,
                    output_tokens: None,
                    cache_read_tokens: None,
                    cache_creation_tokens: None,
                    total_tokens: tokens,
                    total_cost: None,
                    models_used: models,
                    model_breakdowns,
                }
            })
            .collect();

        let mut payload = CostPayload {
            provider: "claude".to_string(),
            source: "local".to_string(),
            updated_at: now,
            source_issues: Vec::new(),
            undated_usage: None,
            session_tokens: daily_entries
                .iter()
                .find(|entry| entry.date == today)
                .map_or_else(|| total_tokens.map(|_| 0), |entry| entry.total_tokens),
            session_cost_usd: None,
            last_30_days_tokens: total_tokens,
            last_30_days_cost_usd: None,
            daily: daily_entries,
            totals: Some(CostTotals {
                unpriced_tokens: total_tokens,
                input_tokens: None,
                output_tokens: None,
                cache_read_tokens: None,
                cache_creation_tokens: None,
                total_tokens,
                total_cost: None,
            }),
        };
        for issue in source_issues {
            payload.add_source_issue(issue);
        }
        Ok(payload)
    }

    /// Scan Codex's local session files, including archived sessions.
    fn scan_codex_dirs(
        &self,
        codex_dirs: &[PathBuf],
        now: DateTime<Utc>,
        history: &mut Option<ArchiveSnapshot>,
    ) -> Result<CostPayload> {
        let window = reporting_days(now);
        let directories = codex_session_dirs(codex_dirs);
        let scan = self.scan_logs(Provider::Codex, &directories, &window);
        history.clone_from(&scan.history);
        if scan.log_files == 0 && scan.source_issues.is_empty() {
            return Err(CautError::Config(format!(
                "no Codex usage data found: no session logs under selected homes {} (sessions or archived_sessions)",
                codex_dirs
                    .iter()
                    .map(|home| home.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            )));
        }
        Ok(payload_from_logs("codex", &scan, now))
    }

    /// Scan native Gemini conversation files, including older JSON snapshots.
    /// The shared parser reconciles repeated messages before event-time billing.
    fn scan_gemini_dirs(
        &self,
        roots: &[PathBuf],
        now: DateTime<Utc>,
        history: &mut Option<ArchiveSnapshot>,
    ) -> Result<CostPayload> {
        let window = reporting_days(now);
        let directories = history_directories(Provider::Gemini, roots);
        let scan = self.scan_logs(Provider::Gemini, &directories, &window);
        history.clone_from(&scan.history);
        if scan.log_files == 0 && scan.source_issues.is_empty() {
            return Err(CautError::Config(format!(
                "no Gemini usage data found: no session JSON or JSONL logs under {} (tmp/*/chats)",
                roots
                    .iter()
                    .map(|dir| dir.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            )));
        }
        Ok(payload_from_logs("gemini", &scan, now))
    }
}

impl Default for CostScanner {
    fn default() -> Self {
        Self::new()
    }
}

fn history_directories(provider: Provider, roots: &[PathBuf]) -> Vec<PathBuf> {
    let subdirectories: &[&str] = match provider {
        Provider::Claude => &["projects"],
        Provider::Codex => &["sessions", "archived_sessions"],
        Provider::Gemini => &["tmp"],
        _ => &[],
    };
    roots
        .iter()
        .flat_map(|root| {
            subdirectories
                .iter()
                .map(move |directory| root.join(directory))
        })
        .collect()
}

/// Use the same discovery, parsing and deduplication as calendar budgets.
fn scan_session_logs(
    provider: Provider,
    directories: &[PathBuf],
    window: &RangeInclusive<NaiveDate>,
    pricing: &PricingTable,
    history_path: Option<&Path>,
) -> SessionLogScan {
    let observed = history_path.map_or_else(
        || scan_directories(provider, directories),
        |path| scan_directories_retained(provider, directories, path),
    );
    let mut scan = SessionLogScan {
        log_files: observed.log_files,
        source_issues: observed.issues,
        history: observed.history,
        ..SessionLogScan::default()
    };
    add_responses(observed.responses, window, pricing, &mut scan);
    if !scan.unpriced_models.is_empty() {
        tracing::warn!(
            provider = provider.cli_name(),
            models = ?scan.unpriced_models,
            "Some responses have no known tariff: their tokens are counted, not costed"
        );
    }
    scan
}

fn add_responses(
    responses: Vec<SessionResponse>,
    window: &RangeInclusive<NaiveDate>,
    pricing: &PricingTable,
    scan: &mut SessionLogScan,
) {
    for response in responses {
        let Some(timestamp) = response.timestamp else {
            let tokens = response.tokens.total_tokens();
            if tokens > 0 {
                let undated = scan.undated.get_or_insert_with(UndatedCostUsage::default);
                undated.responses += 1;
                undated.total_tokens = undated.total_tokens.saturating_add(tokens);
                if let Some(cost) =
                    pricing.response_cost_at(&response.model, &response.tokens, None)
                {
                    *undated.known_cost_usd.get_or_insert(0.0) += cost;
                } else {
                    undated.unpriced_tokens = undated.unpriced_tokens.saturating_add(tokens);
                }
            }
            continue;
        };
        let date = timestamp.date_naive();
        if !window.contains(&date) {
            continue;
        }
        let tokens = response.tokens;
        let day = scan.days.entry(date.to_string()).or_default();
        day.input = day.input.saturating_add(tokens.input);
        day.output = day.output.saturating_add(tokens.output);
        day.cache_read = day.cache_read.saturating_add(tokens.cache_read);
        day.cache_creation = day
            .cache_creation
            .saturating_add(tokens.cache_write_5m)
            .saturating_add(tokens.cache_write_1h);
        let model = day
            .models
            .entry(canonical_model_id(&response.model))
            .or_default();
        model.tokens = model.tokens.saturating_add(tokens.total_tokens());
        if let Some(cost) = pricing.response_cost_at(&response.model, &tokens, Some(timestamp)) {
            day.cost_usd += cost;
            day.priced_responses += 1;
            *model.cost.get_or_insert(0.0) += cost;
        } else {
            model.unpriced_tokens = model.unpriced_tokens.saturating_add(tokens.total_tokens());
            let unpriced = tokens
                .service_tier
                .filter(|tier| *tier != crate::core::pricing::OpenAiServiceTier::Standard)
                .map_or_else(
                    || response.model.clone(),
                    |tier| {
                        format!(
                            "{} (no applicable tariff for returned service tier: {tier:?})",
                            response.model
                        )
                    },
                );
            scan.unpriced_models.insert(unpriced);
        }
    }
}

/// Build the cost payload from session-log usage.
fn payload_from_logs(provider: &str, scan: &SessionLogScan, now: DateTime<Utc>) -> CostPayload {
    let today = now.format("%Y-%m-%d").to_string();
    let mut totals = DailyUsage::default();
    for day in scan.days.values() {
        totals.input = totals.input.saturating_add(day.input);
        totals.output = totals.output.saturating_add(day.output);
        totals.cache_read = totals.cache_read.saturating_add(day.cache_read);
        totals.cache_creation = totals.cache_creation.saturating_add(day.cache_creation);
        totals.cost_usd += day.cost_usd;
        totals.priced_responses += day.priced_responses;
    }

    let daily: Vec<CostDailyEntry> = scan
        .days
        .iter()
        .rev()
        .map(|(date, day)| CostDailyEntry {
            date: date.clone(),
            input_tokens: Some(day.input),
            output_tokens: Some(day.output),
            cache_read_tokens: Some(day.cache_read),
            cache_creation_tokens: Some(day.cache_creation),
            total_tokens: Some(day.total_tokens()),
            total_cost: day.cost(),
            models_used: Some(day.models.keys().cloned().collect()),
            model_breakdowns: Some(
                day.models
                    .iter()
                    .map(|(model_name, model)| CostModelBreakdown {
                        model_name: model_name.clone(),
                        total_tokens: model.tokens,
                        cost: model.cost,
                        unpriced_tokens: (model.unpriced_tokens > 0)
                            .then_some(model.unpriced_tokens),
                    })
                    .collect(),
            ),
        })
        .collect();

    // No usage at all is a real zero; usage with no known price has no cost.
    let cost_or_zero = |day: &DailyUsage| {
        if day.total_tokens() == 0 {
            Some(0.0)
        } else {
            day.cost()
        }
    };
    let today_usage = scan.days.get(&today);
    let can_confirm_zero = scan.undated.is_none() && scan.source_issues.is_empty();
    let period_observed = can_confirm_zero || !daily.is_empty();
    let unpriced_tokens = daily
        .iter()
        .filter_map(CostDailyEntry::unpriced_tokens)
        .fold(0_i64, i64::saturating_add);

    CostPayload {
        provider: provider.to_string(),
        source: "local".to_string(),
        updated_at: now,
        source_issues: scan.source_issues.clone(),
        undated_usage: scan.undated.clone(),
        session_tokens: today_usage.map_or_else(
            || can_confirm_zero.then_some(0),
            |day| Some(day.total_tokens()),
        ),
        session_cost_usd: today_usage.map_or_else(|| can_confirm_zero.then_some(0.0), cost_or_zero),
        last_30_days_tokens: period_observed.then(|| totals.total_tokens()),
        last_30_days_cost_usd: period_observed.then(|| cost_or_zero(&totals)).flatten(),
        daily,
        totals: period_observed.then_some(CostTotals {
            unpriced_tokens: Some(unpriced_tokens),
            input_tokens: Some(totals.input),
            output_tokens: Some(totals.output),
            cache_read_tokens: Some(totals.cache_read),
            cache_creation_tokens: Some(totals.cache_creation),
            total_tokens: Some(totals.total_tokens()),
            total_cost: cost_or_zero(&totals),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::session_logs::CodexSessionParser;
    use std::fmt::Write;
    use tempfile::TempDir;

    // =========================================================================
    // CostScanner Creation Tests
    // =========================================================================

    #[test]
    fn test_cost_scanner_new() {
        let scanner = CostScanner::new();
        // Just verify it creates without panic
        // Using scanner to avoid warning
        let _ = scanner.paths;
    }

    #[test]
    fn test_cost_scanner_default() {
        let scanner = CostScanner::default();
        // Default implementation works
        let _ = scanner.paths;
    }

    // =========================================================================
    // Empty Cost Payload Tests
    // =========================================================================

    // =========================================================================
    // ClaudeStatsCache Parsing Tests
    // =========================================================================

    #[test]
    fn test_claude_stats_cache_parse_full() {
        let json = r#"{
            "version": 1,
            "lastComputedDate": "2026-01-18",
            "dailyActivity": [
                {"date": "2026-01-18", "messageCount": 42, "sessionCount": 3, "toolCallCount": 15},
                {"date": "2026-01-17", "messageCount": 35, "sessionCount": 2, "toolCallCount": 12}
            ]
        }"#;

        let stats: ClaudeStatsCache = serde_json::from_str(json).unwrap();
        assert_eq!(stats.version, 1);
        assert_eq!(stats.last_computed_date, "2026-01-18");
        assert_eq!(stats.daily_activity.len(), 2);

        let first = &stats.daily_activity[0];
        assert_eq!(first.date, "2026-01-18");
        assert_eq!(first.message_count, 42);
        assert_eq!(first.session_count, 3);
        assert_eq!(first.tool_call_count, 15);
    }

    #[test]
    fn test_claude_stats_cache_parse_empty_activity() {
        let json = r#"{
            "version": 1,
            "lastComputedDate": "2026-01-18",
            "dailyActivity": []
        }"#;

        let stats: ClaudeStatsCache = serde_json::from_str(json).unwrap();
        assert!(stats.daily_activity.is_empty());
    }

    #[test]
    fn test_claude_stats_cache_parse_malformed() {
        let json = r#"{ "version": 1, "lastComputedDate": "2026-01-18" "dailyActivity": [] }"#;
        let result: std::result::Result<ClaudeStatsCache, _> = serde_json::from_str(json);
        assert!(result.is_err());
    }

    // =========================================================================
    // Date Filtering Tests
    // =========================================================================

    #[test]
    fn test_date_comparison() {
        // Test that string date comparison works correctly
        let cutoff = "2026-01-01";
        let recent_date = "2026-01-18";
        let old_date = "2025-12-01";

        assert!(recent_date >= cutoff);
        assert!((old_date < cutoff));
    }

    #[test]
    fn test_date_sorting() {
        let mut dates = vec!["2026-01-15", "2026-01-18", "2026-01-10", "2026-01-17"];
        dates.sort_by(|a, b| b.cmp(a)); // Descending

        assert_eq!(
            dates,
            vec!["2026-01-18", "2026-01-17", "2026-01-15", "2026-01-10"]
        );
    }

    // =========================================================================
    // Integration-style Tests (with temp directories)
    // =========================================================================

    #[test]
    fn test_codex_directory_structure() {
        let dir = TempDir::new().unwrap();
        let sessions_dir = dir
            .path()
            .join("sessions")
            .join("2026")
            .join("01")
            .join("18");
        std::fs::create_dir_all(&sessions_dir).unwrap();

        let session_file = sessions_dir.join("session_abc.jsonl");
        let content = r#"{"timestamp": "2026-01-18T10:30:00Z", "type": "message"}"#;
        std::fs::write(&session_file, content).unwrap();

        // Verify structure was created
        assert!(session_file.exists());
    }

    #[test]
    fn test_cost_daily_entry_creation() {
        let entry = CostDailyEntry {
            date: "2026-01-18".to_string(),
            input_tokens: None,
            output_tokens: None,
            cache_read_tokens: None,
            cache_creation_tokens: None,
            total_tokens: Some(42),
            total_cost: None,
            models_used: None,
            model_breakdowns: None,
        };

        assert_eq!(entry.date, "2026-01-18");
        assert_eq!(entry.total_tokens, Some(42));
    }

    // =========================================================================
    // Error Handling Tests
    // =========================================================================

    #[tokio::test]
    async fn test_scan_unsupported_provider() {
        let scanner = CostScanner::new();

        // Cursor doesn't support local cost scanning.
        let result = scanner.scan(Provider::Cursor, false).await;
        assert!(result.is_err());

        if let Err(CautError::Config(msg)) = result {
            assert!(msg.contains("does not support local cost scanning"));
        } else {
            panic!("Expected Config error");
        }
    }

    // =========================================================================
    // Claude Session Log Tests
    // =========================================================================

    /// 2026-11-20 12:00 UTC: the scan window starts on 2026-10-21.
    fn claude_scan_now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-11-20T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    #[allow(clippy::too_many_arguments)]
    fn assistant_line(
        message_id: &str,
        request_id: &str,
        timestamp: &str,
        model: &str,
        input: i64,
        output: i64,
        cache_read: i64,
        cache_creation: (i64, i64),
    ) -> String {
        serde_json::json!({
            "type": "assistant",
            "timestamp": timestamp,
            "requestId": request_id,
            "sessionId": "s1",
            "message": {
                "id": message_id,
                "model": model,
                "role": "assistant",
                "content": [{"type": "text", "text": "ok"}],
                "usage": {
                    "input_tokens": input,
                    "output_tokens": output,
                    "cache_read_input_tokens": cache_read,
                    "cache_creation_input_tokens": cache_creation.0 + cache_creation.1,
                    "cache_creation": {
                        "ephemeral_5m_input_tokens": cache_creation.0,
                        "ephemeral_1h_input_tokens": cache_creation.1
                    },
                    "service_tier": "standard",
                    "inference_geo": "global",
                    "speed": "standard"
                }
            }
        })
        .to_string()
    }

    fn write_lines(path: &Path, lines: &[String]) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut body = lines.join("\n");
        body.push('\n');
        std::fs::write(path, body).unwrap();
    }

    fn assert_cost(actual: Option<f64>, expected: f64) {
        let actual = actual.expect("cost should be known");
        assert!(
            (actual - expected).abs() < 1e-9,
            "cost {actual} != expected {expected}"
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)] // one fixture tree, checked end to end
    fn claude_session_logs_give_daily_tokens_and_cost() {
        let dir = TempDir::new().unwrap();
        let config = dir.path().join("claude");
        let project = config.join("projects").join("-work-app");

        // Today: one Opus 5.5 response written once per content block (the same message
        // and request id), plus noise that must not count.
        let opus = assistant_line(
            "msg_a",
            "req_a",
            "2026-11-20T08:00:00.000Z",
            "claude-opus-5-5",
            1_000,
            2_000,
            1_000_000,
            (0, 10_000),
        );
        let user_mentioning_usage = serde_json::json!({
            "type": "user",
            "timestamp": "2026-11-20T08:01:00.000Z",
            "message": {"role": "user", "content": "what does \"usage\" mean for an \"assistant\"?"}
        })
        .to_string();
        let synthetic = serde_json::json!({
            "type": "assistant",
            "timestamp": "2026-11-20T08:02:00.000Z",
            "message": {
                "id": "synthetic-1",
                "model": "<synthetic>",
                "usage": {"input_tokens": 0, "output_tokens": 0}
            }
        })
        .to_string();
        let outside_window = assistant_line(
            "msg_old",
            "req_old",
            "2026-10-01T00:00:00.000Z",
            "claude-opus-5-5",
            9_999,
            9_999,
            0,
            (0, 0),
        );
        let unpriced = assistant_line(
            "msg_u",
            "req_u",
            "2026-11-20T09:00:00.000Z",
            "claude-imaginary-9",
            100,
            100,
            0,
            (0, 0),
        );
        write_lines(
            &project.join("s1.jsonl"),
            &[
                opus.clone(),
                opus.clone(),
                user_mentioning_usage,
                "{not json \"usage\" \"assistant\"".to_string(),
                synthetic,
                outside_window,
                unpriced,
            ],
        );

        // Yesterday: a subagent transcript (5-minute cache writes, Sonnet 4.6 by dated id).
        write_lines(
            &project.join("s1").join("subagents").join("agent-1.jsonl"),
            &[assistant_line(
                "msg_b",
                "req_b",
                "2026-11-19T23:59:59.000Z",
                "claude-sonnet-4-6-20260217",
                500_000,
                100_000,
                0,
                (40_000, 0),
            )],
        );

        // A resumed session that repeats today's response in another file.
        write_lines(
            &config.join("projects").join("-work-other").join("s2.jsonl"),
            &[opus],
        );

        let scanner = CostScanner::new();
        let payload = scanner
            .scan_claude_dirs(&[config], claude_scan_now(), &mut None)
            .expect("session logs should be scanned");

        assert_eq!(payload.provider, "claude");
        let dates: Vec<&str> = payload.daily.iter().map(|d| d.date.as_str()).collect();
        assert_eq!(dates, vec!["2026-11-20", "2026-11-19"]);

        // Today: msg_a once (the duplicates and the copy are dropped) plus the unpriced model.
        let today = &payload.daily[0];
        assert_eq!(today.input_tokens, Some(1_100));
        assert_eq!(today.output_tokens, Some(2_100));
        assert_eq!(today.cache_read_tokens, Some(1_000_000));
        assert_eq!(today.cache_creation_tokens, Some(10_000));
        assert_eq!(today.total_tokens, Some(1_013_200));
        // Opus 5.5: 1,000 x $4 + 2,000 x $20 + 1M cache reads x $0.20 + 10,000 1-hour
        // cache writes x $8 (per million) = $0.324. The unpriced model adds tokens only.
        assert_cost(today.total_cost, 0.324);
        let breakdowns = today.model_breakdowns.as_ref().unwrap();
        assert_eq!(breakdowns.len(), 2);
        assert_eq!(breakdowns[0].model_name, "claude-imaginary-9");
        assert_eq!(breakdowns[0].total_tokens, 200);
        assert_eq!(breakdowns[0].cost, None);
        assert_eq!(breakdowns[1].model_name, "claude-opus-5-5");
        assert_eq!(breakdowns[1].total_tokens, 1_013_000);
        assert_cost(breakdowns[1].cost, 0.324);
        let human =
            crate::render::human::render_cost(std::slice::from_ref(&payload), true).unwrap();
        assert!(human.contains("Today: ≥$0.32"));
        assert!(human.contains("Unpriced (30 days): 200 tokens"));
        let md = crate::render::robot::render_cost_md(std::slice::from_ref(&payload)).unwrap();
        assert!(md.contains("last_30d_unpriced_tokens: 200"));
        assert!(md.contains("| 2026-11-20 | claude-imaginary-9 | 200 | unpriced |"));
        assert_eq!(
            today.models_used.as_deref(),
            Some(
                &[
                    "claude-imaginary-9".to_string(),
                    "claude-opus-5-5".to_string()
                ][..]
            )
        );

        // Yesterday: Sonnet 4.6 500,000 x $3 + 100,000 x $15 + 40,000 5-minute cache
        // writes x $3.75 (per million) = $3.15.
        let yesterday = &payload.daily[1];
        assert_eq!(yesterday.total_tokens, Some(640_000));
        assert_cost(yesterday.total_cost, 3.15);
        assert_eq!(
            yesterday.models_used.as_deref(),
            Some(&["claude-sonnet-4-6".to_string()][..])
        );

        assert_eq!(payload.session_tokens, Some(1_013_200));
        assert_cost(payload.session_cost_usd, 0.324);
        assert_eq!(payload.last_30_days_tokens, Some(1_653_200));
        assert_cost(payload.last_30_days_cost_usd, 3.474);
        let totals = payload.totals.expect("totals");
        assert_eq!(totals.unpriced_tokens, Some(200));
        assert_eq!(totals.input_tokens, Some(501_100));
        assert_eq!(totals.output_tokens, Some(102_100));
        assert_eq!(totals.cache_creation_tokens, Some(50_000));
    }

    #[test]
    fn claude_session_logs_with_no_recent_usage_report_zero() {
        let dir = TempDir::new().unwrap();
        let config = dir.path().join("claude");
        write_lines(
            &config.join("projects").join("-work-app").join("s1.jsonl"),
            &[assistant_line(
                "msg_old",
                "req_old",
                "2026-09-01T00:00:00.000Z",
                "claude-opus-4-7",
                10,
                10,
                0,
                (0, 0),
            )],
        );

        let payload = CostScanner::new()
            .scan_claude_dirs(&[config], claude_scan_now(), &mut None)
            .expect("an existing but quiet log directory is a real zero");
        assert!(payload.daily.is_empty());
        assert_eq!(payload.session_tokens, Some(0));
        assert_eq!(payload.last_30_days_tokens, Some(0));
        assert_cost(payload.last_30_days_cost_usd, 0.0);
    }

    #[test]
    fn claude_without_any_source_is_an_error_not_zero_usage() {
        let dir = TempDir::new().unwrap();
        let config = dir.path().join("claude");
        std::fs::create_dir_all(config.join("projects")).unwrap();

        let err = CostScanner::new()
            .scan_claude_dirs(&[config], claude_scan_now(), &mut None)
            .expect_err("no session logs and no stats cache must be reported");
        let message = err.to_string();
        assert!(
            message.contains("no Claude usage data found"),
            "unexpected error: {message}"
        );
        assert!(message.contains("stats-cache.json"), "{message}");
    }

    #[test]
    fn claude_stats_cache_fallback_reports_tokens_not_message_counts() {
        let dir = TempDir::new().unwrap();
        let config = dir.path().join("claude");
        std::fs::create_dir_all(&config).unwrap();
        std::fs::write(
            config.join("stats-cache.json"),
            r#"{
                "version": 5,
                "lastComputedDate": "2026-11-20",
                "dailyActivity": [
                    {"date": "2026-11-20", "messageCount": 104, "sessionCount": 1, "toolCallCount": 30},
                    {"date": "2026-11-18", "messageCount": 7, "sessionCount": 1, "toolCallCount": 2},
                    {"date": "2026-09-01", "messageCount": 5, "sessionCount": 1, "toolCallCount": 1}
                ],
                "dailyModelTokens": [
                    {"date": "2026-11-20", "tokensByModel": {"claude-opus-4-7": 1549497, "claude-haiku-4-5": 3}}
                ]
            }"#,
        )
        .unwrap();

        let payload = CostScanner::new()
            .scan_claude_dirs(&[config], claude_scan_now(), &mut None)
            .expect("stats cache fallback");

        let dates: Vec<&str> = payload.daily.iter().map(|d| d.date.as_str()).collect();
        assert_eq!(dates, vec!["2026-11-20", "2026-11-18"]);
        assert_eq!(payload.daily[0].total_tokens, Some(1_549_500));
        let models = payload.daily[0].model_breakdowns.as_ref().unwrap();
        assert_eq!(models[0].model_name, "claude-haiku-4-5");
        assert_eq!(models[0].total_tokens, 3);
        assert_eq!(models[0].cost, None);
        assert_eq!(payload.daily[0].unpriced_tokens(), Some(1_549_500));
        assert_eq!(payload.daily[1].unpriced_tokens(), None);
        // A day with only a message count has no token count.
        assert_eq!(payload.daily[1].total_tokens, None);
        assert_eq!(payload.session_tokens, Some(1_549_500));
        assert_eq!(payload.last_30_days_tokens, Some(1_549_500));
        assert_eq!(payload.last_30_days_cost_usd, None);
    }

    #[test]
    fn stale_or_invalid_stats_dates_do_not_establish_zero_usage_today() {
        let dir = TempDir::new().unwrap();
        let now = claude_scan_now();
        let roots = vec![dir.path().to_path_buf()];
        let scanner = isolated_scanner(dir.path());
        let write_cache = |computed: &str| {
            std::fs::write(
                dir.path().join("stats-cache.json"),
                serde_json::json!({
                    "version": 1, "lastComputedDate": computed, "dailyActivity": [],
                    "dailyModelTokens": [{"date": "2026-11-19", "tokensByModel": {
                        "claude-sonnet-4-6": 1_000
                    }}]
                })
                .to_string(),
            )
            .unwrap();
        };
        for computed in ["2026-11-19", "2026-11-21", "not-a-date"] {
            write_cache(computed);
            for refresh in [false, true] {
                let payload = scanner
                    .scan_cached(Provider::Claude, &roots, refresh, now)
                    .unwrap();
                assert_eq!(payload.source_issues.len(), 1);
                assert!(payload.source_issues[0].contains(computed));
                assert_eq!(payload.session_tokens, None);
                assert_eq!(payload.last_30_days_tokens, Some(1_000));
                assert_eq!(payload.last_30_days_cost_usd, None);
            }
        }

        write_cache("2026-11-20");
        let current = scanner
            .scan_cached(Provider::Claude, &roots, false, now)
            .unwrap();
        assert_eq!(current.source_issues, Vec::<String>::new());
        assert_eq!(current.session_tokens, Some(0));
        assert_eq!(current.last_30_days_tokens, Some(1_000));
    }

    #[test]
    fn stats_missing_token_counts_and_invalid_dates_are_partial_observations() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("stats-cache.json");
        let mut stats = serde_json::json!({
            "version": 1, "lastComputedDate": "2026-11-20",
            "dailyActivity": [{"date": "2026-11-20", "messageCount": 3,
                "sessionCount": 1, "toolCallCount": 0}],
            "dailyModelTokens": [
                {"date": "2026-11-19", "tokensByModel": {"claude-sonnet-4-6": 1_000}},
                {"date": "2026-11-20", "tokensByModel": {}},
                {"date": "unknown", "tokensByModel": {"claude-sonnet-4-6": 500}}
            ]
        });
        std::fs::write(&path, stats.to_string()).unwrap();
        let now = claude_scan_now();
        let scan =
            || CostScanner::scan_claude_stats_cache(&path, &reporting_days(now), now).unwrap();
        let partial = scan();
        assert_eq!(partial.source_issues.len(), 2);
        assert!(
            partial
                .source_issues
                .iter()
                .any(|issue| issue.contains("without token counts"))
        );
        assert!(
            partial
                .source_issues
                .iter()
                .any(|issue| issue.contains("invalid activity date"))
        );
        assert_eq!(partial.session_tokens, None);
        assert_eq!(partial.daily[0].total_tokens, None);
        assert_eq!(partial.last_30_days_tokens, Some(1_000));

        stats["dailyModelTokens"] = serde_json::json!([
            {"date": "2026-11-19", "tokensByModel": {"claude-sonnet-4-6": 1_000}},
            {"date": "2026-11-20", "tokensByModel": {"claude-sonnet-4-6": 2_000}}
        ]);
        std::fs::write(&path, stats.to_string()).unwrap();
        let complete = scan();
        assert_eq!(complete.source_issues, Vec::<String>::new());
        assert_eq!(complete.session_tokens, Some(2_000));
        assert_eq!(complete.last_30_days_tokens, Some(3_000));
        assert_eq!(complete.last_30_days_cost_usd, None);
    }

    const CODEX_ROLLOUT: &str = include_str!("../../tests/fixtures/cost/codex/token_usage.jsonl");

    #[test]
    fn codex_cost_uses_shared_response_accounting_and_deduplicates_archives() {
        let dir = TempDir::new().unwrap();
        let session = dir.path().join("sessions/2026/11/20/rollout.jsonl");
        std::fs::create_dir_all(session.parent().unwrap()).unwrap();
        std::fs::write(&session, CODEX_ROLLOUT).unwrap();
        std::fs::create_dir_all(dir.path().join("archived_sessions")).unwrap();
        std::fs::write(
            dir.path().join("archived_sessions/copy.jsonl"),
            CODEX_ROLLOUT,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("history.jsonl"),
            "{\"session_id\":\"s1\",\"ts\":1795161600,\"text\":\"hello\"}\n",
        )
        .unwrap();

        let payload = CostScanner::new()
            .scan_codex_dirs(&[dir.path().to_path_buf()], claude_scan_now(), &mut None)
            .unwrap();
        assert_eq!(payload.provider, "codex");
        assert_eq!(payload.daily.len(), 2);
        assert_eq!(payload.daily[0].date, "2026-11-20");
        assert_eq!(payload.daily[0].input_tokens, Some(1_300));
        assert_eq!(payload.daily[0].output_tokens, Some(350));
        assert_eq!(payload.daily[0].cache_read_tokens, Some(500));
        assert_eq!(payload.daily[0].total_tokens, Some(2_150));
        assert_cost(payload.daily[0].total_cost, 0.002_675);
        assert_eq!(payload.last_30_days_tokens, Some(3_350));
        assert_cost(payload.last_30_days_cost_usd, 0.006_925);
        let usage = CodexSessionParser.parse(&session).unwrap();
        let cost = crate::core::pricing::SessionCostCalculator::new().calculate(&usage);
        assert_cost(payload.last_30_days_cost_usd, cost.total_usd);
    }

    #[test]
    fn mixed_tariff_coverage_within_one_model_stays_visible_after_caching() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("sessions/writes.jsonl");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let now = claude_scan_now();
        let mut records = Vec::new();
        for (id, input, cached, write) in [
            ("known-read", 2_000, 1_000, 0),
            ("unknown-write", 1_000, 0, 100),
        ] {
            records.push(
                serde_json::json!({
                    "type": "token_usage_record", "timestamp": now.to_rfc3339(),
                    "payload": {"thread_id": "writes", "response_id": id,
                        "model": "gpt-6.2-sol", "usage": {
                            "input_tokens": input, "cached_input_tokens": cached,
                            "cache_write_input_tokens": write, "output_tokens": 100
                        }}
                })
                .to_string(),
            );
        }
        std::fs::write(&path, records.join("\n")).unwrap();
        let scanner = isolated_scanner(dir.path());
        let roots = vec![dir.path().to_path_buf()];
        let payload = scanner
            .scan_cached(Provider::Codex, &roots, false, now)
            .unwrap();
        assert_eq!(payload.last_30_days_tokens, Some(3_200));
        assert_cost(payload.last_30_days_cost_usd, 0.003_1);
        assert_eq!(payload.daily[0].unpriced_tokens(), Some(1_100));
        let models = payload.daily[0].model_breakdowns.as_ref().unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].unpriced_tokens, Some(1_100));
        assert_cost(models[0].cost, 0.003_1);

        let human =
            crate::render::human::render_cost(std::slice::from_ref(&payload), true).unwrap();
        assert!(human.contains("Unpriced (30 days): 1,100 tokens"));
        assert!(human.contains("3,200 tokens · ≥$0.0031"));
        let md = crate::render::robot::render_cost_md(std::slice::from_ref(&payload)).unwrap();
        assert!(md.contains("last_30d_unpriced_tokens: 1100"));
        assert!(md.contains("| gpt-6.2-sol | 3200 | ≥$0.0031 |"));
        let compatibility: serde_json::Value = serde_json::from_str(
            &crate::render::codexbar::cost(std::slice::from_ref(&payload), false).unwrap(),
        )
        .unwrap();
        assert!(compatibility[0]["sessionCostUSD"].is_null());
        assert!(compatibility[0]["last30DaysCostUSD"].is_null());
        assert!(compatibility[0]["daily"][0]["totalCost"].is_null());
        assert_eq!(
            compatibility[0]["daily"][0]["modelBreakdowns"],
            serde_json::json!([])
        );

        let usage = CodexSessionParser.parse(&path).unwrap();
        let session = crate::core::pricing::SessionCostCalculator::new().calculate(&usage);
        assert!(session.fallback_cost_usd > 0.0);
        assert_eq!(
            session.confidence,
            crate::core::pricing::CostConfidence::Low
        );

        // Old caches could not express partial coverage inside one model. Even
        // under the same build identity, their apparently complete costs must
        // be replaced rather than reused after the accounting change.
        let cache_path = scanner.paths.cost_usage_cache("codex");
        let mut cached: CachedCostScan =
            serde_json::from_reader(File::open(&cache_path).unwrap()).unwrap();
        cached.version = COST_CACHE_VERSION - 1;
        cached.payload.totals.as_mut().unwrap().unpriced_tokens = Some(0);
        cached.payload.daily[0].model_breakdowns.as_mut().unwrap()[0].unpriced_tokens = None;
        serde_json::to_writer(File::create(&cache_path).unwrap(), &cached).unwrap();
        let refreshed = scanner
            .scan_cached(Provider::Codex, &roots, false, now + Duration::minutes(1))
            .unwrap();
        assert_eq!(refreshed.updated_at, now + Duration::minutes(1));
        assert_eq!(refreshed.totals.unwrap().unpriced_tokens, Some(1_100));
        assert_eq!(refreshed.daily[0].unpriced_tokens(), Some(1_100));
    }

    #[test]
    fn codex_usage_before_last_hundred_lines_is_not_lost() {
        let dir = TempDir::new().unwrap();
        let session = dir.path().join("sessions/flat.jsonl");
        std::fs::create_dir_all(session.parent().unwrap()).unwrap();
        let mut content = CODEX_ROLLOUT.to_string();
        for _ in 0..150 {
            writeln!(
                content,
                "{{\"type\":\"event_msg\",\"payload\":{{\"type\":\"user_message\"}}}}"
            )
            .unwrap();
        }
        content.push_str("\n{malformed trailing record\n");
        std::fs::write(session, content).unwrap();
        let payload = CostScanner::new()
            .scan_codex_dirs(&[dir.path().to_path_buf()], claude_scan_now(), &mut None)
            .unwrap();
        assert_eq!(payload.last_30_days_tokens, Some(3_350));
        assert_cost(payload.last_30_days_cost_usd, 0.006_925);
    }

    #[test]
    fn codex_old_counter_baseline_is_applied_before_date_filtering() {
        let dir = TempDir::new().unwrap();
        let session = dir.path().join("sessions/rollout.jsonl");
        std::fs::create_dir_all(session.parent().unwrap()).unwrap();
        std::fs::write(session, CODEX_ROLLOUT.replace("2026-11-19", "2026-09-19")).unwrap();
        let payload = CostScanner::new()
            .scan_codex_dirs(&[dir.path().to_path_buf()], claude_scan_now(), &mut None)
            .unwrap();
        assert_eq!(payload.daily.len(), 1);
        assert_eq!(payload.last_30_days_tokens, Some(2_150));
        assert_cost(payload.last_30_days_cost_usd, 0.002_675);
    }

    #[test]
    fn codex_missing_source_is_an_error_even_with_prompt_history() {
        let dir = TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("history.jsonl"),
            "{\"session_id\":\"s1\",\"ts\":1795161600,\"text\":\"hello\"}\n",
        )
        .unwrap();
        let error = CostScanner::new()
            .scan_codex_dirs(&[dir.path().to_path_buf()], claude_scan_now(), &mut None)
            .unwrap_err();
        assert!(error.to_string().contains("no Codex usage data found"));
    }

    #[test]
    fn codex_unknown_model_counts_tokens_without_inventing_cost() {
        let dir = TempDir::new().unwrap();
        let session = dir.path().join("archived_sessions/rollout.jsonl");
        std::fs::create_dir_all(session.parent().unwrap()).unwrap();
        std::fs::write(session, CODEX_ROLLOUT.replace("gpt-4o", "unpriced-model")).unwrap();
        let payload = CostScanner::new()
            .scan_codex_dirs(&[dir.path().to_path_buf()], claude_scan_now(), &mut None)
            .unwrap();
        assert_eq!(payload.last_30_days_tokens, Some(3_350));
        assert_eq!(payload.last_30_days_cost_usd, None);
    }

    #[test]
    fn claude_replayed_files_choose_complete_usage_independent_of_root_order() {
        let dir = TempDir::new().unwrap();
        let partial = dir.path().join("first");
        let complete = dir.path().join("second");
        write_lines(
            &partial.join("projects/app/a-partial.jsonl"),
            &[assistant_line(
                "msg1",
                "req1",
                "2026-11-20T10:00:00Z",
                "claude-sonnet-4-6",
                100,
                0,
                0,
                (0, 0),
            )],
        );
        write_lines(
            &complete.join("projects/app/z-complete.jsonl"),
            &[assistant_line(
                "msg1",
                "req1",
                "2026-11-20T10:00:01Z",
                "claude-sonnet-4-6",
                100,
                1_000,
                0,
                (0, 0),
            )],
        );
        for roots in [
            vec![partial.clone(), complete.clone()],
            vec![complete, partial],
        ] {
            let payload = CostScanner::new()
                .scan_claude_dirs(&roots, claude_scan_now(), &mut None)
                .unwrap();
            assert_eq!(payload.last_30_days_tokens, Some(1_100));
            assert_cost(payload.last_30_days_cost_usd, 0.0153);
        }
    }

    #[cfg(unix)]
    #[test]
    fn claude_nonretaining_aliases_share_physical_coverage_without_counting_twice() {
        let dir = TempDir::new().unwrap();
        let home = dir.path().join("work");
        let alias = dir.path().join("work-alias");
        write_lines(
            &home.join("projects/app/receipt.jsonl"),
            &[assistant_line(
                "msg1",
                "req1",
                "2026-11-20T10:00:00Z",
                "claude-sonnet-4-6",
                100,
                1_000,
                0,
                (0, 0),
            )],
        );
        std::os::unix::fs::symlink(&home, &alias).unwrap();
        for roots in [vec![home.clone(), alias.clone()], vec![alias, home]] {
            let payload = CostScanner::new()
                .scan_claude_dirs(&roots, claude_scan_now(), &mut None)
                .unwrap();
            assert_eq!(payload.last_30_days_tokens, Some(1_100));
            assert_eq!(payload.source_issues, [] as [String; 0]);
        }
    }

    fn isolated_scanner(root: &Path) -> CostScanner {
        CostScanner {
            paths: AppPaths {
                config: root.join("caut-config"),
                cache: root.join("caut-cache"),
                data: root.join("caut-data"),
            },
            pricing: PricingTable::current(),
            retain_history: false,
        }
    }

    fn cached_claude_line(id: &str, input: i64, timestamp: DateTime<Utc>) -> String {
        assistant_line(
            id,
            id,
            &timestamp.to_rfc3339(),
            "claude-sonnet-4-6",
            input,
            0,
            0,
            (0, 0),
        )
    }

    struct HistoryConfigOverride(Option<std::ffi::OsString>);

    impl HistoryConfigOverride {
        #[allow(unsafe_code)]
        fn set(path: &Path) -> Self {
            let previous = std::env::var_os("CAUT_CONFIG");
            // SAFETY: Callers hold the suite-wide environment lock.
            unsafe { std::env::set_var("CAUT_CONFIG", path) };
            Self(previous)
        }
    }

    impl Drop for HistoryConfigOverride {
        #[allow(unsafe_code)]
        fn drop(&mut self) {
            // SAFETY: The override is dropped before its environment lock.
            unsafe {
                if let Some(previous) = &self.0 {
                    std::env::set_var("CAUT_CONFIG", previous);
                } else {
                    std::env::remove_var("CAUT_CONFIG");
                }
            }
        }
    }

    #[test]
    fn retained_cost_cache_isolates_data_directories_with_equal_revisions() {
        let _env = crate::test_utils::lock_env();
        let dir = TempDir::new().unwrap();
        let config = dir.path().join("config.toml");
        std::fs::write(&config, "[storage]\nretention = 'unlimited'\n").unwrap();
        let _config = HistoryConfigOverride::set(&config);
        let now = claude_scan_now();
        let roots = vec![dir.path().join("native")];
        let source = roots[0].join("projects/p/session.jsonl");
        let mut first = isolated_scanner(dir.path());
        first.retain_history = true;
        first.paths.data = dir.path().join("history-a");
        let mut second = isolated_scanner(dir.path());
        second.retain_history = true;
        second.paths.data = dir.path().join("history-b");

        write_lines(&source, &[cached_claude_line("m1", 1_000, now)]);
        first
            .scan_cached(Provider::Claude, &roots, false, now)
            .unwrap();
        write_lines(&source, &[cached_claude_line("m1", 2_000, now)]);
        second
            .scan_cached(Provider::Claude, &roots, false, now)
            .unwrap();
        std::fs::rename(&source, dir.path().join("removed-native.jsonl")).unwrap();
        assert_eq!(
            first
                .history_revision(Provider::Claude, &roots)
                .unwrap()
                .map(|revision| revision.sequence),
            Some(1)
        );
        assert_eq!(
            second
                .history_revision(Provider::Claude, &roots)
                .unwrap()
                .map(|revision| revision.sequence),
            Some(1)
        );

        let from_first = first
            .scan_cached(Provider::Claude, &roots, false, now + Duration::seconds(1))
            .unwrap();
        assert_eq!(from_first.last_30_days_tokens, Some(1_000));
        // Both invocations have the same cache directory, native source
        // manifest and archive revision; their retained receipts still differ.
        let from_second = second
            .scan_cached(Provider::Claude, &roots, false, now + Duration::seconds(2))
            .unwrap();
        assert_eq!(from_second.last_30_days_tokens, Some(2_000));
        assert_eq!(from_second.updated_at, now + Duration::seconds(2));

        second.paths.data.push(".");
        let same_archive = second
            .scan_cached(Provider::Claude, &roots, false, now + Duration::seconds(3))
            .unwrap();
        assert_eq!(same_archive.updated_at, from_second.updated_at);
        assert_eq!(same_archive.last_30_days_tokens, Some(2_000));
    }

    #[test]
    fn retained_cost_cache_invalidates_after_in_place_database_restore() {
        let _env = crate::test_utils::lock_env();
        let dir = TempDir::new().unwrap();
        let config = dir.path().join("config.toml");
        std::fs::write(&config, "[storage]\nretention = 'unlimited'\n").unwrap();
        let _config = HistoryConfigOverride::set(&config);
        let now = claude_scan_now();
        let roots = vec![dir.path().join("native")];
        let source = roots[0].join("projects/p/session.jsonl");
        let mut active = isolated_scanner(dir.path());
        active.retain_history = true;
        let mut replacement = isolated_scanner(dir.path());
        replacement.retain_history = true;
        replacement.paths.data = dir.path().join("replacement-history");

        write_lines(&source, &[cached_claude_line("m1", 1_000, now)]);
        active
            .scan_cached(Provider::Claude, &roots, false, now)
            .unwrap();
        write_lines(&source, &[cached_claude_line("m1", 2_000, now)]);
        replacement
            .scan_cached(Provider::Claude, &roots, false, now)
            .unwrap();
        std::fs::rename(&source, dir.path().join("removed-native.jsonl")).unwrap();
        let original_revision = active
            .history_revision(Provider::Claude, &roots)
            .unwrap()
            .unwrap();
        let replacement_revision = replacement
            .history_revision(Provider::Claude, &roots)
            .unwrap()
            .unwrap();
        assert_eq!(original_revision.sequence, replacement_revision.sequence);
        assert_ne!(original_revision.token, replacement_revision.token);
        let original = active
            .scan_cached(Provider::Claude, &roots, false, now + Duration::seconds(1))
            .unwrap();
        assert_eq!(original.last_30_days_tokens, Some(1_000));

        // All SQLite connections are closed. Overwrite the existing DB in
        // place: its path, source roots, numeric revision and native manifest
        // stay unchanged, so file-path or sequence-only keys cannot detect it.
        let restored_bytes = std::fs::read(replacement.paths.history_db_file()).unwrap();
        std::fs::write(active.paths.history_db_file(), restored_bytes).unwrap();
        assert_eq!(
            active.history_revision(Provider::Claude, &roots).unwrap(),
            Some(replacement_revision.clone())
        );
        let restored = active
            .scan_cached(Provider::Claude, &roots, false, now + Duration::seconds(2))
            .unwrap();
        assert_eq!(restored.last_30_days_tokens, Some(2_000));
        assert_eq!(restored.updated_at, now + Duration::seconds(2));
        let cached: CachedCostScan =
            serde_json::from_reader(File::open(active.paths.cost_usage_cache("claude")).unwrap())
                .unwrap();
        assert_eq!(cached.history_revision, Some(replacement_revision));
        let unchanged = active
            .scan_cached(Provider::Claude, &roots, false, now + Duration::seconds(3))
            .unwrap();
        assert_eq!(unchanged.updated_at, restored.updated_at);
        assert_eq!(unchanged.last_30_days_tokens, Some(2_000));
    }

    #[test]
    fn cost_cache_rejects_archive_changes_after_the_report_transaction() {
        let _env = crate::test_utils::lock_env();
        let dir = TempDir::new().unwrap();
        let config = dir.path().join("config.toml");
        std::fs::write(&config, "[storage]\nretention = 'unlimited'\n").unwrap();
        let _config = HistoryConfigOverride::set(&config);
        let now = claude_scan_now();
        let roots = vec![dir.path().join("native")];
        write_lines(
            &roots[0].join("projects/p/session.jsonl"),
            &[cached_claude_line("m1", 1_000, now)],
        );
        let mut scanner = isolated_scanner(dir.path());
        scanner.retain_history = true;
        let mut observed = None;
        let payload = scanner
            .scan_sources(Provider::Claude, &roots, now, &mut observed)
            .unwrap();
        assert_eq!(payload.last_30_days_tokens, Some(1_000));
        assert!(
            scanner
                .verified_history_inputs(Provider::Claude, &roots, observed.as_ref())
                .unwrap()
                .is_some()
        );
        let connection = rusqlite::Connection::open(scanner.paths.history_db_file()).unwrap();
        let original: String = connection
            .query_row("SELECT usage_json FROM session_usage_archive", [], |row| {
                row.get(0)
            })
            .unwrap();
        // A later metadata stamp must not certify a previously healthy report
        // against receipts it never read, even when the revision is unchanged.
        connection
            .execute("UPDATE session_usage_archive SET usage_json='{}'", [])
            .unwrap();
        assert_eq!(
            scanner.history_revision(Provider::Claude, &roots).unwrap(),
            observed.as_ref().map(|snapshot| snapshot.revision.clone())
        );
        assert!(
            scanner
                .verified_history_inputs(Provider::Claude, &roots, observed.as_ref())
                .unwrap()
                .is_none()
        );
        connection
            .execute(
                "UPDATE session_usage_archive SET usage_json=?1",
                [&original],
            )
            .unwrap();
        connection
            .execute(
                "UPDATE session_usage_scopes SET issues_json='[\"coverage repaired externally\"]'",
                [],
            )
            .unwrap();
        drop(connection);
        assert!(
            scanner
                .verified_history_inputs(Provider::Claude, &roots, observed.as_ref())
                .unwrap()
                .is_none(),
            "coverage evidence also belongs to the report's archive snapshot"
        );
    }

    #[test]
    fn retained_cost_cache_applies_changed_retention_without_new_logs() {
        let _env = crate::test_utils::lock_env();
        let dir = TempDir::new().unwrap();
        let config = dir.path().join("config.toml");
        std::fs::write(&config, "[storage]\nretention = 'unlimited'\n").unwrap();
        let _config = HistoryConfigOverride::set(&config);
        let now = Utc::now();
        let roots = vec![dir.path().join("native")];
        let source = roots[0].join("projects/p/session.jsonl");
        write_lines(
            &source,
            &[
                cached_claude_line("older", 2_000, now - Duration::days(2)),
                cached_claude_line("recent", 1_000, now - Duration::hours(2)),
            ],
        );
        let mut scanner = isolated_scanner(dir.path());
        scanner.retain_history = true;
        scanner
            .scan_cached(Provider::Claude, &roots, false, now)
            .unwrap();
        std::fs::rename(&source, dir.path().join("removed-native.jsonl")).unwrap();
        let retained = scanner
            .scan_cached(Provider::Claude, &roots, false, now + Duration::seconds(1))
            .unwrap();
        assert_eq!(retained.last_30_days_tokens, Some(3_000));

        std::fs::write(&config, "[storage]\nretention = 1\n").unwrap();
        let expired = scanner
            .scan_cached(Provider::Claude, &roots, false, now + Duration::seconds(2))
            .unwrap();
        assert_eq!(expired.last_30_days_tokens, Some(1_000));
        assert_eq!(expired.updated_at, now + Duration::seconds(2));
        assert!(
            expired
                .source_issues
                .iter()
                .any(|issue| issue.contains("history policy"))
        );
    }

    #[test]
    fn retained_cost_cache_does_not_hide_invalid_retention_configuration() {
        let _env = crate::test_utils::lock_env();
        let dir = TempDir::new().unwrap();
        let config = dir.path().join("config.toml");
        std::fs::write(&config, "[storage]\nretention = 'unlimited'\n").unwrap();
        let _config = HistoryConfigOverride::set(&config);
        let now = claude_scan_now();
        let roots = vec![dir.path().join("native")];
        write_lines(
            &roots[0].join("projects/p/session.jsonl"),
            &[cached_claude_line("m1", 1_000, now)],
        );
        let mut scanner = isolated_scanner(dir.path());
        scanner.retain_history = true;
        scanner
            .scan_cached(Provider::Claude, &roots, false, now)
            .unwrap();
        let cache_path = scanner.paths.cost_usage_cache("claude");
        let cached = std::fs::read(&cache_path).unwrap();
        std::fs::write(&config, "[storage]\nretention = 0\n").unwrap();
        let live = scanner
            .scan_cached(Provider::Claude, &roots, false, now + Duration::seconds(1))
            .unwrap();
        assert_eq!(live.last_30_days_tokens, Some(1_000));
        assert_eq!(live.updated_at, now + Duration::seconds(1));
        assert!(
            live.source_issues
                .iter()
                .any(|issue| issue.contains("retention"))
        );
        assert_eq!(std::fs::read(&cache_path).unwrap(), cached);
    }

    #[test]
    fn cost_cache_reuses_unchanged_inputs_and_refresh_recomputes() {
        let dir = TempDir::new().unwrap();
        let now = claude_scan_now();
        let roots = vec![dir.path().to_path_buf()];
        write_lines(
            &dir.path().join("projects/p/session.jsonl"),
            &[cached_claude_line("m1", 1_000, now)],
        );
        let scanner = isolated_scanner(dir.path());
        let first = scanner
            .scan_cached(Provider::Claude, &roots, false, now)
            .unwrap();
        assert_cost(first.last_30_days_cost_usd, 0.003);
        // A new scanner models a new CLI invocation reusing the on-disk result.
        let cached = isolated_scanner(dir.path())
            .scan_cached(Provider::Claude, &roots, false, now + Duration::minutes(5))
            .unwrap();
        assert_eq!(cached.updated_at, now);
        assert_eq!(cached.last_30_days_tokens, Some(1_000));
        let refreshed = scanner
            .scan_cached(Provider::Claude, &roots, true, now + Duration::minutes(10))
            .unwrap();
        assert_eq!(refreshed.updated_at, now + Duration::minutes(10));
        assert_eq!(refreshed.last_30_days_tokens, cached.last_30_days_tokens);
    }

    #[test]
    fn claude_damaged_logs_keep_readable_usage_and_recover_after_repair() {
        let dir = TempDir::new().unwrap();
        let now = claude_scan_now();
        let roots = vec![dir.path().to_path_buf()];
        let path = dir.path().join("projects/p/session.jsonl");
        let first = cached_claude_line("m1", 1_000, now - Duration::days(1));
        let second = cached_claude_line("m2", 2_000, now - Duration::days(1));
        write_lines(&path, std::slice::from_ref(&first));
        let mut damaged = format!("{first}\n").into_bytes();
        damaged.extend_from_slice(b"\xff\n{broken\n");
        damaged.extend_from_slice(second.as_bytes());
        std::fs::write(&path, damaged).unwrap();
        // A valid replay must not double count the first response.
        write_lines(
            &dir.path().join("projects/replay/copy.jsonl"),
            std::slice::from_ref(&first),
        );
        let scanner = isolated_scanner(dir.path());
        let scan = || {
            scanner
                .scan_cached(Provider::Claude, &roots, false, now)
                .unwrap()
        };
        let partial = scan();
        assert_eq!(partial.last_30_days_tokens, Some(3_000));
        assert_cost(partial.last_30_days_cost_usd, 0.009);
        assert_eq!(partial.session_tokens, None);
        assert_eq!(partial.session_cost_usd, None);
        assert_eq!(partial.source_issues.len(), 1);
        assert!(partial.source_issues[0].contains("2 malformed JSON lines"));
        assert_eq!(scan().source_issues, partial.source_issues);

        write_lines(&path, &[first, second]);
        let complete = scan();
        assert_eq!(complete.source_issues, Vec::<String>::new());
        assert_eq!(complete.session_tokens, Some(0));
        assert_eq!(complete.last_30_days_tokens, Some(3_000));
        assert_cost(complete.last_30_days_cost_usd, 0.009);
    }

    #[test]
    fn discovery_failure_does_not_reuse_a_complete_cached_scan() {
        let dir = TempDir::new().unwrap();
        let now = claude_scan_now();
        let roots = vec![dir.path().to_path_buf()];
        let sessions = dir.path().join("sessions");
        write_lines(
            &sessions.join("original.jsonl"),
            &[CODEX_ROLLOUT.to_string()],
        );
        write_lines(
            &dir.path().join("archived_sessions/copy.jsonl"),
            &[CODEX_ROLLOUT.to_string()],
        );
        let scanner = isolated_scanner(dir.path());
        let scan = || {
            scanner
                .scan_cached(Provider::Codex, &roots, false, now)
                .unwrap()
        };
        assert_eq!(scan().source_issues, Vec::<String>::new());

        // Deterministic read_dir failure, including when tests run as root.
        let moved = dir.path().join("moved");
        std::fs::rename(&sessions, &moved).unwrap();
        std::fs::write(&sessions, "this is not a transcript directory").unwrap();
        let partial = scan();
        assert_eq!(partial.source_issues.len(), 1);
        assert!(partial.source_issues[0].contains("Cannot inspect"));
        assert_eq!(partial.last_30_days_tokens, Some(3_350));
        assert_cost(partial.last_30_days_cost_usd, 0.006_925);

        std::fs::rename(&sessions, dir.path().join("blocker")).unwrap();
        std::fs::rename(&moved, &sessions).unwrap();
        assert_eq!(scan().source_issues, Vec::<String>::new());
    }

    #[test]
    fn cost_cache_tracks_append_truncation_and_new_logs() {
        use std::io::Write as _;

        let dir = TempDir::new().unwrap();
        let now = claude_scan_now();
        let roots = vec![dir.path().to_path_buf()];
        let path = dir.path().join("projects/p/session.jsonl");
        let line = cached_claude_line("m1", 1_000, now);
        write_lines(&path, std::slice::from_ref(&line));
        let scanner = isolated_scanner(dir.path());
        let scan = || {
            scanner
                .scan_cached(Provider::Claude, &roots, false, now)
                .unwrap()
        };
        assert_eq!(scan().last_30_days_tokens, Some(1_000));
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        writeln!(file, "{}", cached_claude_line("m2", 2_000, now)).unwrap();
        assert_eq!(scan().last_30_days_tokens, Some(3_000));
        write_lines(&path, &[line]);
        assert_eq!(scan().last_30_days_tokens, Some(1_000));
        let additional = dir.path().join("projects/p/subagents/other.jsonl");
        write_lines(&additional, &[cached_claude_line("m3", 500, now)]);
        assert_eq!(scan().last_30_days_tokens, Some(1_500));
        // Moving a file out of the discovery tree must remove its contribution.
        std::fs::rename(&additional, dir.path().join("outside.jsonl")).unwrap();
        assert_eq!(scan().last_30_days_tokens, Some(1_000));
    }

    #[cfg(unix)]
    #[test]
    fn cost_cache_detects_replacement_with_preserved_size_and_mtime() {
        let dir = TempDir::new().unwrap();
        let now = claude_scan_now();
        let roots = vec![dir.path().to_path_buf()];
        let path = dir.path().join("projects/p/session.jsonl");
        write_lines(&path, &[cached_claude_line("m1", 1_000, now)]);
        let scanner = isolated_scanner(dir.path());
        assert_eq!(
            scanner
                .scan_cached(Provider::Claude, &roots, false, now)
                .unwrap()
                .last_30_days_tokens,
            Some(1_000)
        );
        let original = path.metadata().unwrap();
        let replacement = dir.path().join("replacement.jsonl");
        write_lines(&replacement, &[cached_claude_line("m1", 2_000, now)]);
        File::options()
            .write(true)
            .open(&replacement)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(original.modified().unwrap()))
            .unwrap();
        assert_eq!(replacement.metadata().unwrap().len(), original.len());
        std::fs::rename(&path, dir.path().join("previous.jsonl")).unwrap();
        std::fs::rename(&replacement, &path).unwrap();
        assert_eq!(
            scanner
                .scan_cached(Provider::Claude, &roots, false, now)
                .unwrap()
                .last_30_days_tokens,
            Some(2_000)
        );
    }

    #[test]
    fn cost_cache_rolls_today_and_expired_usage_without_log_changes() {
        let dir = TempDir::new().unwrap();
        let now = claude_scan_now();
        let roots = vec![dir.path().to_path_buf()];
        write_lines(
            &dir.path().join("projects/p/session.jsonl"),
            &[
                cached_claude_line("expired", 4_000, now - Duration::days(30)),
                cached_claude_line("old", 2_000, now - Duration::days(29)),
                cached_claude_line("today", 1_000, now),
                cached_claude_line("future", 8_000, now + Duration::days(1)),
            ],
        );
        let scanner = isolated_scanner(dir.path());
        let today = scanner
            .scan_cached(Provider::Claude, &roots, false, now)
            .unwrap();
        assert_eq!(today.last_30_days_tokens, Some(3_000));
        assert_eq!(today.session_tokens, Some(1_000));
        let tomorrow = scanner
            .scan_cached(Provider::Claude, &roots, false, now + Duration::days(1))
            .unwrap();
        assert_eq!(tomorrow.last_30_days_tokens, Some(9_000));
        assert_eq!(tomorrow.session_tokens, Some(8_000));
        assert_eq!(tomorrow.daily.len(), 2);
    }

    #[test]
    fn cost_cache_does_not_mask_missing_sources_or_changed_roots() {
        let dir = TempDir::new().unwrap();
        let now = claude_scan_now();
        let first_root = dir.path().join("account-a");
        let second_root = dir.path().join("account-b");
        let first_path = first_root.join("projects/p/session.jsonl");
        write_lines(&first_path, &[cached_claude_line("m1", 1_000, now)]);
        write_lines(
            &second_root.join("projects/p/session.jsonl"),
            &[cached_claude_line("m2", 2_000, now)],
        );
        let scanner = isolated_scanner(dir.path());
        for (root, expected) in [(&first_root, 1_000), (&second_root, 2_000)] {
            let result = scanner
                .scan_cached(Provider::Claude, std::slice::from_ref(root), false, now)
                .unwrap();
            assert_eq!(result.last_30_days_tokens, Some(expected));
        }
        scanner
            .scan_cached(
                Provider::Claude,
                std::slice::from_ref(&first_root),
                false,
                now,
            )
            .unwrap();
        std::fs::rename(first_path, dir.path().join("removed-source.jsonl")).unwrap();
        assert!(
            scanner
                .scan_cached(Provider::Claude, &[first_root], false, now)
                .is_err()
        );
    }

    #[test]
    fn cost_cache_recovers_from_corruption_and_write_failure() {
        let dir = TempDir::new().unwrap();
        let now = claude_scan_now();
        let roots = vec![dir.path().to_path_buf()];
        write_lines(
            &dir.path().join("projects/p/session.jsonl"),
            &[cached_claude_line("m1", 1_000, now)],
        );
        let mut scanner = isolated_scanner(dir.path());
        let cache_file = scanner.paths.cost_usage_cache("claude");
        std::fs::create_dir_all(cache_file.parent().unwrap()).unwrap();
        std::fs::write(&cache_file, "{broken").unwrap();
        let result = scanner
            .scan_cached(Provider::Claude, &roots, false, now)
            .unwrap();
        assert_eq!(result.last_30_days_tokens, Some(1_000));
        let cached: CachedCostScan =
            serde_json::from_reader(File::open(&cache_file).unwrap()).unwrap();
        assert_eq!(cached.payload.last_30_days_tokens, Some(1_000));
        // Point the cache directory at a regular file to force a write error.
        scanner.paths.cache = cache_file;
        let result = scanner
            .scan_cached(Provider::Claude, &roots, false, now)
            .unwrap();
        assert_eq!(result.last_30_days_tokens, Some(1_000));
    }

    #[test]
    fn codex_cost_cache_tracks_archives_and_recomputes_rolling_window() {
        let dir = TempDir::new().unwrap();
        let now = claude_scan_now();
        let roots = vec![dir.path().to_path_buf()];
        let session = dir.path().join("sessions/rollout.jsonl");
        std::fs::create_dir_all(session.parent().unwrap()).unwrap();
        std::fs::write(&session, CODEX_ROLLOUT).unwrap();
        let scanner = isolated_scanner(dir.path());
        let first = scanner
            .scan_cached(Provider::Codex, &roots, false, now)
            .unwrap();
        assert_eq!(first.last_30_days_tokens, Some(3_350));
        let archive = dir.path().join("archived_sessions/copy.jsonl");
        std::fs::create_dir_all(archive.parent().unwrap()).unwrap();
        std::fs::write(&archive, CODEX_ROLLOUT).unwrap();
        std::fs::rename(&session, dir.path().join("outside.jsonl")).unwrap();
        let archived = scanner
            .scan_cached(Provider::Codex, &roots, false, now + Duration::minutes(5))
            .unwrap();
        assert_eq!(archived.last_30_days_tokens, Some(3_350));
        assert_eq!(archived.updated_at, now + Duration::minutes(5));
        let expired = scanner
            .scan_cached(Provider::Codex, &roots, false, now + Duration::days(31))
            .unwrap();
        assert_eq!(expired.last_30_days_tokens, Some(0));
        assert_eq!(expired.session_tokens, Some(0));
    }

    #[test]
    fn codex_cost_cache_tracks_compression_damage_and_resumption() {
        let dir = TempDir::new().unwrap();
        let now = claude_scan_now();
        let roots = vec![dir.path().to_path_buf()];
        let plain = dir.path().join("archived_sessions/rollout.jsonl");
        let compressed = plain.with_extension("jsonl.zst");
        std::fs::create_dir_all(plain.parent().unwrap()).unwrap();
        let bytes = zstd::stream::encode_all(CODEX_ROLLOUT.as_bytes(), 3).unwrap();
        std::fs::write(&compressed, &bytes).unwrap();
        let scanner = isolated_scanner(dir.path());

        // A cold archive must count on the first run, without retained history.
        let first = scanner
            .scan_cached(Provider::Codex, &roots, false, now)
            .unwrap();
        assert_eq!(first.last_30_days_tokens, Some(3_350));
        assert_cost(first.last_30_days_cost_usd, 0.006_925);
        assert!(first.source_issues.is_empty(), "{:?}", first.source_issues);
        let cached = scanner
            .scan_cached(Provider::Codex, &roots, false, now + Duration::seconds(1))
            .unwrap();
        assert_eq!(cached.updated_at, first.updated_at);

        std::fs::write(&compressed, &bytes[..bytes.len() / 2]).unwrap();
        let damaged = scanner
            .scan_cached(Provider::Codex, &roots, false, now + Duration::seconds(2))
            .unwrap();
        assert!(damaged.has_incomplete_source());
        assert_ne!(damaged.updated_at, first.updated_at);

        // Rematerialization outranks the broken archive and invalidates its cache.
        std::fs::write(&plain, CODEX_ROLLOUT).unwrap();
        let resumed = scanner
            .scan_cached(Provider::Codex, &roots, false, now + Duration::seconds(3))
            .unwrap();
        assert_eq!(resumed.last_30_days_tokens, Some(3_350));
        assert!(
            resumed.source_issues.is_empty(),
            "{:?}",
            resumed.source_issues
        );
        assert_eq!(resumed.updated_at, now + Duration::seconds(3));

        // A later native compression pass changes the physical manifest again.
        std::fs::write(&compressed, &bytes).unwrap();
        std::fs::rename(&plain, dir.path().join("plain.backup")).unwrap();
        let cold = scanner
            .scan_cached(Provider::Codex, &roots, false, now + Duration::seconds(4))
            .unwrap();
        assert_eq!(cold.last_30_days_tokens, Some(3_350));
        assert!(cold.source_issues.is_empty(), "{:?}", cold.source_issues);
        assert_eq!(cold.updated_at, now + Duration::seconds(4));
    }

    #[test]
    fn cost_cache_tracks_claude_stats_fallback_and_transition_to_logs() {
        let dir = TempDir::new().unwrap();
        let now = claude_scan_now();
        let roots = vec![dir.path().to_path_buf()];
        let stats = dir.path().join("stats-cache.json");
        let stats_content = |tokens| {
            serde_json::json!({
                "version": 1,
                "lastComputedDate": "2026-11-20",
                "dailyActivity": [],
                "dailyModelTokens": [{
                    "date": "2026-11-20",
                    "tokensByModel": {"claude-sonnet-4-6": tokens}
                }]
            })
            .to_string()
        };
        std::fs::write(&stats, stats_content(1_000)).unwrap();
        let scanner = isolated_scanner(dir.path());
        let scan = || {
            scanner
                .scan_cached(Provider::Claude, &roots, false, now)
                .unwrap()
        };
        let first = scan();
        assert_eq!(first.last_30_days_tokens, Some(1_000));
        assert_eq!(first.last_30_days_cost_usd, None);
        std::fs::write(&stats, stats_content(12_000)).unwrap();
        assert_eq!(scan().last_30_days_tokens, Some(12_000));
        write_lines(
            &dir.path().join("projects/p/session.jsonl"),
            &[cached_claude_line("m1", 2_000, now)],
        );
        let from_logs = scan();
        assert_eq!(from_logs.last_30_days_tokens, Some(2_000));
        assert_cost(from_logs.last_30_days_cost_usd, 0.006);
    }
}
