//! Session log discovery and parsing.
//!
//! Provides discovery of provider session logs and parsers for extracting
//! per-session usage totals from native JSONL journals and JSON conversations.

mod gemini;

use crate::core::pricing::{OpenAiServiceTier, ResponseTokens};
use crate::core::provider::Provider;
use crate::error::{CautError, Result};
use crate::storage::session_history::{ArchiveRevision, ArchiveSnapshot};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

pub(crate) const DISCOVERY_NOTICE: &str =
    "Some native log sources could not be discovered; unobserved historical usage may be missing";

/// Discovered session log file with metadata.
#[derive(Debug, Clone)]
pub struct SessionLogPath {
    pub provider: Provider,
    pub path: PathBuf,
    pub project_path: Option<PathBuf>,
    pub session_id: String,
    pub modified_at: Option<DateTime<Utc>>,
}

impl SessionLogPath {
    fn new(provider: Provider, path: PathBuf, project_path: Option<PathBuf>) -> Self {
        let session_id = session_id_from_path(&path);
        let modified_at = file_modified_at(&path);
        Self {
            provider,
            path,
            project_path,
            session_id,
            modified_at,
        }
    }
}

/// Session log discovery for supported providers.
pub struct SessionLogFinder {
    claude_bases: Vec<PathBuf>,
    codex_bases: Vec<PathBuf>,
    gemini_bases: Vec<PathBuf>,
    history_path: Option<PathBuf>,
}

impl SessionLogFinder {
    /// Create a new finder using default home-based paths.
    ///
    /// # Errors
    /// Returns an error if the home directory cannot be determined.
    pub fn new() -> Result<Self> {
        Ok(Self {
            claude_bases: claude_config_dirs()?,
            codex_bases: codex_config_dirs()?,
            gemini_bases: gemini_config_dirs()?,
            history_path: Some(crate::storage::AppPaths::new().history_db_file()),
        })
    }

    /// Create a finder with explicit base paths (useful for tests).
    #[must_use]
    pub fn with_paths(claude_base: PathBuf, codex_base: PathBuf) -> Self {
        Self {
            claude_bases: vec![claude_base],
            codex_bases: vec![codex_base],
            gemini_bases: Vec::new(),
            history_path: None,
        }
    }

    /// Create a finder with explicit roots for every supported local provider.
    #[must_use]
    pub fn with_all_paths(claude_base: PathBuf, codex_base: PathBuf, gemini_base: PathBuf) -> Self {
        Self {
            claude_bases: vec![claude_base],
            codex_bases: vec![codex_base],
            gemini_bases: vec![gemini_base],
            history_path: None,
        }
    }

    /// Find session logs for a provider, optionally filtering by modified time.
    #[must_use]
    pub fn find_sessions(
        &self,
        provider: Provider,
        since: Option<DateTime<Utc>>,
        until: Option<DateTime<Utc>>,
    ) -> Vec<SessionLogPath> {
        match provider {
            Provider::Claude => self.find_claude_sessions(since, until),
            Provider::Codex => self.find_codex_sessions(since, until),
            Provider::Gemini => self.find_gemini_sessions(since, until),
            _ => Vec::new(),
        }
    }

    /// Read every available fragment, retaining valid records and reporting
    /// discovery or syntax problems instead of discarding an entire session.
    pub(crate) fn scan_sessions(&self, provider: Provider) -> (Vec<SessionUsage>, Vec<String>) {
        let directories: Vec<_> = match provider {
            Provider::Claude => self
                .claude_bases
                .iter()
                .map(|base| base.join("projects"))
                .collect(),
            Provider::Codex => codex_session_dirs(&self.codex_bases),
            Provider::Gemini => self
                .gemini_bases
                .iter()
                .map(|base| base.join("tmp"))
                .collect(),
            _ => return (Vec::new(), Vec::new()),
        };
        if let Some(history_path) = &self.history_path {
            let observed = scan_sessions_retained(provider, &directories, history_path);
            return (observed.sessions, observed.issues);
        }
        let mut sessions = Vec::new();
        let coverage = scan_directory_sessions(provider, &directories, |_, parsed| {
            sessions.extend(parsed);
        });
        (merge_session_usages(sessions), coverage.into_issues())
    }

    fn find_claude_sessions(
        &self,
        since: Option<DateTime<Utc>>,
        until: Option<DateTime<Utc>>,
    ) -> Vec<SessionLogPath> {
        let mut results = Vec::new();
        let mut seen = BTreeSet::new();
        for base in &self.claude_bases {
            for path in collect_jsonl_files(&base.join("projects")) {
                if !seen.insert(fs::canonicalize(&path).unwrap_or_else(|_| path.clone())) {
                    continue;
                }
                let project = extract_claude_project_path(&path);
                let log = SessionLogPath::new(Provider::Claude, path, project);
                if within_range(log.modified_at, since, until) {
                    results.push(log);
                }
            }
        }
        sort_logs_by_mtime(&mut results);
        results
    }

    fn find_codex_sessions(
        &self,
        since: Option<DateTime<Utc>>,
        until: Option<DateTime<Utc>>,
    ) -> Vec<SessionLogPath> {
        let mut results = Vec::new();
        let mut seen = BTreeSet::new();
        for directory in codex_session_dirs(&self.codex_bases) {
            let mut paths = BTreeSet::new();
            collect_logs_for(Provider::Codex, &directory, &mut paths, &mut Vec::new());
            for path in paths {
                if !seen.insert(fs::canonicalize(&path).unwrap_or_else(|_| path.clone())) {
                    continue;
                }
                let log = SessionLogPath::new(Provider::Codex, path, None);
                if within_range(log.modified_at, since, until) {
                    results.push(log);
                }
            }
        }
        sort_logs_by_mtime(&mut results);
        results
    }

    fn find_gemini_sessions(
        &self,
        since: Option<DateTime<Utc>>,
        until: Option<DateTime<Utc>>,
    ) -> Vec<SessionLogPath> {
        let mut paths = BTreeSet::new();
        for base in &self.gemini_bases {
            gemini::collect_logs(&base.join("tmp"), &mut paths, &mut Vec::new());
        }
        let mut seen = BTreeSet::new();
        paths.retain(|path| seen.insert(fs::canonicalize(path).unwrap_or_else(|_| path.clone())));
        let mut results: Vec<_> = paths
            .into_iter()
            .map(|path| {
                let project = gemini::project_path(&path);
                SessionLogPath::new(Provider::Gemini, path, project)
            })
            .filter(|log| within_range(log.modified_at, since, until))
            .collect();
        sort_logs_by_mtime(&mut results);
        results
    }
}

/// Usage totals parsed from one logical session.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SessionUsage {
    pub session_id: String,
    pub project_path: Option<PathBuf>,
    pub started_at: Option<DateTime<Utc>>,
    pub ended_at: Option<DateTime<Utc>>,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_creation_tokens: i64,
    pub models_used: HashSet<String>,
    pub message_count: i64,
    /// Deduplicated responses shared by session and daily cost accounting.
    pub responses: Vec<SessionResponse>,
}

/// One billable response. Input excludes cached tokens; output includes reasoning.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionResponse {
    pub timestamp: Option<DateTime<Utc>>,
    pub model: String,
    pub tokens: ResponseTokens,
    /// Working-directory evidence belonging to this response. Older receipts
    /// have no such evidence; their session's last cwd must not be substituted.
    #[serde(default, skip_serializing_if = "ResponseProject::is_unknown")]
    pub project: ResponseProject,
    /// Provider response identity, also used to deduplicate replayed files.
    pub dedup_key: Option<String>,
    /// Other observations proven to describe this same response. Codex writes
    /// both response-id records and legacy summaries for a completed request.
    pub dedup_aliases: Vec<String>,
}

/// Project attribution is independent of token completeness. Conflicting
/// replay copies remain ambiguous, even if a later copy has larger counters.
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "status", content = "path", rename_all = "camelCase")]
pub enum ResponseProject {
    #[default]
    Unknown,
    Known(PathBuf),
    Ambiguous,
}

impl ResponseProject {
    fn from_path(path: Option<PathBuf>) -> Self {
        path.filter(|path| !path.as_os_str().is_empty())
            .map_or(Self::Unknown, Self::Known)
    }

    const fn is_unknown(&self) -> bool {
        matches!(self, Self::Unknown)
    }

    pub(crate) fn path(&self) -> Option<&Path> {
        match self {
            Self::Known(path) => Some(path),
            Self::Unknown | Self::Ambiguous => None,
        }
    }

    pub(crate) const fn status(&self) -> &'static str {
        match self {
            Self::Known(_) => "known",
            Self::Unknown => "unknown",
            Self::Ambiguous => "ambiguous",
        }
    }

    fn merge(&self, other: &Self) -> Self {
        match (self, other) {
            (Self::Ambiguous, _) | (_, Self::Ambiguous) => Self::Ambiguous,
            (Self::Known(left), Self::Known(right)) if left != right => Self::Ambiguous,
            (Self::Unknown, known) | (known, _) => known.clone(),
        }
    }
}

impl SessionResponse {
    fn dedup_keys(&self) -> impl Iterator<Item = &String> {
        self.dedup_key.iter().chain(self.dedup_aliases.iter())
    }

    /// Retained Claude receipts used to include optional transport metadata in
    /// their primary key. Recover the message identity even without a live log,
    /// keeping the old key as evidence for existing aliases and diagnostics.
    fn normalize_claude_identity(&mut self) {
        if let Some(canonical) = self
            .dedup_key
            .as_deref()
            .and_then(canonical_claude_archive_key)
            && let Some(previous) = self.dedup_key.replace(canonical)
            && !self.dedup_aliases.contains(&previous)
        {
            self.dedup_aliases.push(previous);
        }
    }

    /// Choose complete usage deterministically, independent of discovery order.
    fn preferred_to(&self, previous: &Self) -> bool {
        let rank = |response: &Self| {
            let tokens = response.tokens;
            (
                // A response's actual model and usage outrank the turn context
                // carried by a matching legacy Codex counter snapshot.
                response
                    .dedup_key
                    .as_deref()
                    .is_some_and(|key| key.starts_with("codex:response:")),
                tokens.total_tokens(),
                response.model != "unknown",
                tokens.output,
                tokens.input,
                tokens.cache_read,
                tokens.cache_write_1h,
                tokens.cache_write_5m,
                tokens.fast,
                tokens.us_only_inference,
            )
        };
        rank(self)
            .cmp(&rank(previous))
            .then_with(|| self.model.cmp(&previous.model))
            // Among identical payloads, retain ownership by the earlier
            // observed session, with an undated observation ranked last.
            .then_with(|| self.timestamp.is_some().cmp(&previous.timestamp.is_some()))
            .then_with(|| previous.timestamp.cmp(&self.timestamp))
            .is_gt()
    }

    fn merge_observation(&mut self, other: Self) {
        let timestamp = first_observed(self.timestamp, other.timestamp);
        let project = self.project.merge(&other.project);
        // Tier evidence is independent of counter completeness. An older
        // archive or native token record with larger counters must not erase
        // a direct response's observed nonstandard tier.
        let service_tier = match (self.tokens.service_tier, other.tokens.service_tier) {
            (Some(left), Some(right)) if left != right => Some(OpenAiServiceTier::Other),
            (left, right) => left.or(right),
        };
        let keys: BTreeSet<_> = self
            .dedup_keys()
            .chain(other.dedup_keys())
            .cloned()
            .collect();
        if other.preferred_to(self) {
            *self = other;
        }
        self.timestamp = timestamp;
        self.project = project;
        self.tokens.service_tier = service_tier;
        self.dedup_aliases = keys
            .into_iter()
            .filter(|key| Some(key) != self.dedup_key.as_ref())
            .collect();
    }
}

/// The original observation dates a replay even when the copy with the final
/// token counters has lost its timestamp. Taking the earliest available time
/// composes across blocks, files, and sessions in any discovery order.
fn first_observed(
    left: Option<DateTime<Utc>>,
    right: Option<DateTime<Utc>>,
) -> Option<DateTime<Utc>> {
    match (left, right) {
        (Some(left), Some(right)) => Some(left.min(right)),
        _ => left.or(right),
    }
}

/// Shared deduplication for streaming responses and replayed session files.
#[derive(Default)]
pub(crate) struct SessionResponses {
    records: Vec<Option<OwnedResponse>>,
    indices: HashMap<String, usize>,
}

struct OwnedResponse {
    response: SessionResponse,
    /// Preserve attribution when the same response occurs in multiple sessions.
    position: Option<(usize, usize)>,
}

impl SessionResponses {
    pub(crate) fn extend(&mut self, responses: impl IntoIterator<Item = SessionResponse>) {
        for response in responses {
            self.insert(response, None);
        }
    }

    fn insert(&mut self, mut response: SessionResponse, position: Option<(usize, usize)>) {
        response.normalize_claude_identity();
        let matches: BTreeSet<_> = response
            .dedup_keys()
            .filter_map(|key| self.indices.get(key).copied())
            .collect();
        let index = matches.first().copied().unwrap_or(self.records.len());
        let mut merged = OwnedResponse { response, position };
        for previous_index in matches {
            if let Some(mut previous) = self.records[previous_index].take() {
                if merged.response.preferred_to(&previous.response) {
                    merged.response.merge_observation(previous.response);
                } else {
                    previous.response.merge_observation(merged.response);
                    merged = previous;
                }
            }
        }
        for key in merged.response.dedup_keys() {
            self.indices.insert(key.clone(), index);
        }
        if index == self.records.len() {
            self.records.push(Some(merged));
        } else {
            self.records[index] = Some(merged);
        }
    }

    pub(crate) fn into_records(self) -> Vec<SessionResponse> {
        self.records
            .into_iter()
            .flatten()
            .map(|r| r.response)
            .collect()
    }
}

impl SessionUsage {
    /// Split only recorded response evidence. One logical session may appear
    /// in several projects; no response or token is duplicated between them.
    pub(crate) fn project_usages(&self) -> BTreeMap<ResponseProject, Self> {
        let mut projects = BTreeMap::<ResponseProject, Self>::new();
        for response in &self.responses {
            let usage = projects
                .entry(response.project.clone())
                .or_insert_with(|| Self {
                    session_id: self.session_id.clone(),
                    ..Self::default()
                });
            if let Some(timestamp) = response.timestamp {
                usage.record_timestamp(timestamp);
            }
            usage.responses.push(response.clone());
        }
        for usage in projects.values_mut() {
            usage.refresh_totals();
        }
        projects
    }

    pub(crate) fn project_attribution(&self) -> &'static str {
        let projects: BTreeSet<_> = self.responses.iter().map(|row| &row.project).collect();
        if projects.contains(&ResponseProject::Ambiguous) {
            "ambiguous"
        } else if projects.is_empty()
            || projects.len() == 1 && projects.contains(&ResponseProject::Unknown)
        {
            "unknown"
        } else if projects.contains(&ResponseProject::Unknown) {
            "partial"
        } else if projects.len() > 1 {
            "mixed"
        } else {
            "known"
        }
    }

    /// Keep billable responses in a half-open event-time interval. File mtimes
    /// cannot identify when usage was incurred: copies and resumed transcripts
    /// commonly contain older responses. Call this after merging replays.
    ///
    /// Returns the number of undated responses omitted from the report. The
    /// reported session span describes the retained responses, so period costs
    /// are never divided by an unrelated full-session duration.
    pub(crate) fn retain_response_period(
        &mut self,
        since: Option<DateTime<Utc>>,
        until: Option<DateTime<Utc>>,
    ) -> usize {
        let mut undated = 0;
        self.responses.retain(|response| {
            let Some(timestamp) = response.timestamp else {
                undated += 1;
                return false;
            };
            since.is_none_or(|start| timestamp >= start) && until.is_none_or(|end| timestamp < end)
        });
        self.started_at = self.responses.iter().filter_map(|r| r.timestamp).min();
        self.ended_at = self.responses.iter().filter_map(|r| r.timestamp).max();
        self.refresh_totals();
        undated
    }

    fn record_timestamp(&mut self, ts: DateTime<Utc>) {
        self.started_at = Some(self.started_at.map_or(ts, |cur| cur.min(ts)));
        self.ended_at = Some(self.ended_at.map_or(ts, |cur| cur.max(ts)));
    }

    pub(crate) fn refresh_totals(&mut self) {
        self.input_tokens = 0;
        self.output_tokens = 0;
        self.cache_read_tokens = 0;
        self.cache_creation_tokens = 0;
        self.models_used.clear();
        for response in &self.responses {
            let tokens = response.tokens;
            self.input_tokens = self.input_tokens.saturating_add(tokens.input);
            self.output_tokens = self.output_tokens.saturating_add(tokens.output);
            self.cache_read_tokens = self.cache_read_tokens.saturating_add(tokens.cache_read);
            self.cache_creation_tokens = self
                .cache_creation_tokens
                .saturating_add(tokens.cache_write_5m)
                .saturating_add(tokens.cache_write_1h);
            self.models_used.insert(response.model.clone());
        }
        self.project_path = self.responses.first().and_then(|first| {
            first.project.path().and_then(|path| {
                self.responses
                    .iter()
                    .all(|row| row.project == first.project)
                    .then(|| path.to_path_buf())
            })
        });
    }

    fn merge(&mut self, other: Self) {
        if let Some(start) = other.started_at {
            self.record_timestamp(start);
        }
        if let Some(end) = other.ended_at {
            self.record_timestamp(end);
        }
        self.message_count = self.message_count.max(other.message_count);
        let mut responses = SessionResponses::default();
        responses.extend(std::mem::take(&mut self.responses));
        responses.extend(other.responses);
        self.responses = responses.into_records();
        self.refresh_totals();
    }
}

/// The session and record with the best counters, plus the first timestamp
/// seen for that provider response across all sessions.
/// Merge fragments and archive copies by metadata identity. A response replayed in
/// another logical session is still billed once across the displayed sessions.
pub(crate) fn merge_session_usages(usages: Vec<SessionUsage>) -> Vec<SessionUsage> {
    let mut sessions = BTreeMap::<String, SessionUsage>::new();
    for usage in usages {
        if let Some(existing) = sessions.get_mut(&usage.session_id) {
            existing.merge(usage);
        } else {
            sessions.insert(usage.session_id.clone(), usage);
        }
    }
    let mut sessions: Vec<_> = sessions.into_values().collect();
    let had_responses: Vec<_> = sessions.iter().map(|s| !s.responses.is_empty()).collect();
    let mut responses = SessionResponses::default();
    for (session_index, session) in sessions.iter_mut().enumerate() {
        for (response_index, response) in std::mem::take(&mut session.responses)
            .into_iter()
            .enumerate()
        {
            responses.insert(response, Some((session_index, response_index)));
        }
    }
    let mut records: Vec<_> = responses.records.into_iter().flatten().collect();
    records.sort_unstable_by_key(|record| record.position);
    for record in records {
        if let Some((session_index, _)) = record.position {
            let session = &mut sessions[session_index];
            if let Some(time) = record.response.timestamp {
                session.record_timestamp(time);
            }
            session.responses.push(record.response);
        }
    }
    let mut result = Vec::new();
    for (session_index, mut session) in sessions.into_iter().enumerate() {
        session.refresh_totals();
        if !had_responses[session_index] || !session.responses.is_empty() {
            result.push(session);
        }
    }
    result
}

/// Parser for Claude Code session logs.
pub struct ClaudeSessionParser;

impl ClaudeSessionParser {
    /// Parse aggregate usage from a Claude session log.
    ///
    /// # Errors
    /// Returns an error if the file cannot be opened or read.
    pub fn parse(&self, path: &Path) -> Result<SessionUsage> {
        Ok(combine_log_sessions(self.parse_sessions(path)?, path))
    }

    /// Parse logical sessions, preserving Claude's session ids.
    ///
    /// # Errors
    /// Returns an error if the file cannot be opened or read.
    pub fn parse_sessions(&self, path: &Path) -> Result<Vec<SessionUsage>> {
        parse_session_logs(path, Provider::Claude)?.into_sessions()
    }
}

/// Parser for Codex CLI session logs.
pub struct CodexSessionParser;

impl CodexSessionParser {
    /// Parse aggregate usage from a Codex session log.
    ///
    /// # Errors
    /// Returns an error if the file cannot be opened or read.
    pub fn parse(&self, path: &Path) -> Result<SessionUsage> {
        Ok(combine_log_sessions(self.parse_sessions(path)?, path))
    }

    /// Parse logical sessions, preserving ids from session metadata.
    ///
    /// # Errors
    /// Returns an error if the file cannot be opened or read.
    pub fn parse_sessions(&self, path: &Path) -> Result<Vec<SessionUsage>> {
        parse_session_logs(path, Provider::Codex)?.into_sessions()
    }
}

/// Parser for Gemini CLI's JSONL journals and legacy JSON conversations.
pub struct GeminiSessionParser;

impl GeminiSessionParser {
    /// Parse aggregate usage from a Gemini conversation.
    ///
    /// # Errors
    /// Returns an error if the file cannot be opened or contains invalid legacy JSON.
    pub fn parse(&self, path: &Path) -> Result<SessionUsage> {
        Ok(combine_log_sessions(self.parse_sessions(path)?, path))
    }

    /// Parse logical sessions while preserving stable Gemini message identities.
    ///
    /// # Errors
    /// Returns an error if the file cannot be read or contains invalid legacy JSON.
    pub fn parse_sessions(&self, path: &Path) -> Result<Vec<SessionUsage>> {
        parse_session_logs(path, Provider::Gemini)?.into_sessions()
    }
}

fn combine_log_sessions(sessions: Vec<SessionUsage>, path: &Path) -> SessionUsage {
    let mut sessions = sessions.into_iter();
    let mut usage = sessions.next().unwrap_or_else(|| SessionUsage {
        session_id: session_id_from_path(path),
        ..SessionUsage::default()
    });
    for other in sessions {
        let message_count = usage.message_count.saturating_add(other.message_count);
        usage.merge(other);
        usage.message_count = message_count;
    }
    usage
}

/// Session records and syntax errors from the same pass over a transcript.
#[derive(Default)]
pub(super) struct ParsedSessionLog {
    pub sessions: Vec<SessionUsage>,
    pub malformed_lines: usize,
    invalid_utf8: bool,
    incomplete_read: bool,
    issues: Vec<String>,
    usage_diagnostics: UsageDiagnostics,
}

/// Reconcile missing streaming counters with usable observations of the same
/// response. Corrupt counters or damaged completed receipts remain incomplete:
/// a valid earlier partial observation cannot prove the final billed amount.
/// Reports group fixed reasons instead of exposing transcript contents or IDs.
#[derive(Default)]
struct UsageDiagnostics {
    unresolved: HashMap<String, &'static str>,
    valid: HashSet<String>,
    unidentified: BTreeMap<&'static str, usize>,
}

impl UsageDiagnostics {
    fn invalid(&mut self, key: Option<String>, reason: &'static str, recoverable: bool) {
        if let Some(key) = key.filter(|_| recoverable) {
            if !self.valid.contains(&key) {
                self.unresolved.insert(key, reason);
            }
        } else {
            let count = self.unidentified.entry(reason).or_default();
            *count = count.saturating_add(1);
        }
    }

    fn valid(&mut self, key: &str) {
        self.unresolved.remove(key);
        self.valid.insert(key.to_string());
    }

    fn merge(&mut self, other: Self) {
        for key in other.valid {
            self.valid(&key);
        }
        for (key, reason) in other.unresolved {
            self.invalid(Some(key), reason, true);
        }
        for (reason, count) in other.unidentified {
            let total = self.unidentified.entry(reason).or_default();
            *total = total.saturating_add(count);
        }
    }

    /// Keep a pending response identifiable until every selected home's
    /// archive has been read. Persist only its fingerprint and fixed reason.
    fn archive_issues(mut self, confirmed: &mut HashSet<String>) -> Vec<String> {
        confirmed.extend(self.valid.drain());
        let pending = std::mem::take(&mut self.unresolved);
        let mut issues = self.into_issues();
        issues.extend(pending.into_iter().map(|(key, reason)| {
            format!("{PENDING_USAGE_PREFIX}{} {reason}", usage_fingerprint(&key))
        }));
        issues
    }

    fn into_issues(mut self) -> Vec<String> {
        for reason in self.unresolved.into_values() {
            let count = self.unidentified.entry(reason).or_default();
            *count = count.saturating_add(1);
        }
        self.unidentified
            .into_iter()
            .map(|(reason, count)| {
                format!("{count} usage record(s) {reason}; totals are incomplete")
            })
            .collect()
    }
}

// An entry in the archive's existing string-valued coverage ledger. Earlier
// archives may contain unkeyed summary warnings; keep those conservative.
const PENDING_USAGE_PREFIX: &str = "Pending native usage receipt v1 ";

fn usage_fingerprint(key: &str) -> String {
    hex::encode(Sha256::digest(key.as_bytes()))
}

/// Render scoped evidence only after deciding which homes belong in this
/// report. Never write another home's confirmation into the source archive.
fn resolve_pending_usage(issues: &mut Vec<String>, confirmed: &HashSet<String>) {
    let mut pending = BTreeMap::new();
    issues.retain(|issue| {
        let Some((key, reason)) = issue
            .strip_prefix(PENDING_USAGE_PREFIX)
            .and_then(|entry| entry.split_once(' '))
        else {
            return true;
        };
        if key.len() != 64 || !key.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return true;
        }
        pending.insert(key.to_owned(), reason.to_owned());
        false
    });
    for key in confirmed {
        if pending.is_empty() {
            return;
        }
        pending.remove(&usage_fingerprint(key));
    }
    let mut counts = BTreeMap::<String, usize>::new();
    for reason in pending.into_values() {
        *counts.entry(reason).or_default() += 1;
    }
    // Hard failures can have the same reason as a streaming placeholder.
    // Count both when an unresolved placeholder remains, and always keep the
    // hard failure when all placeholders have been confirmed.
    issues.retain(|issue| {
        let Some((count, reason)) = issue
            .strip_suffix("; totals are incomplete")
            .and_then(|text| text.split_once(" usage record(s) "))
        else {
            return true;
        };
        if let Some(total) = counts.get_mut(reason)
            && let Ok(count) = count.parse::<usize>()
        {
            *total = total.saturating_add(count);
            return false;
        }
        true
    });
    issues.extend(
        counts.into_iter().map(|(reason, count)| {
            format!("{count} usage record(s) {reason}; totals are incomplete")
        }),
    );
    issues.sort();
}

fn recoverable_usage_failure(provider: Provider, value: &Value, reason: &str) -> bool {
    matches!(
        reason,
        "are missing required input or output token counts" | "have no recorded token usage"
    ) && !completed_usage_record(provider, value)
}

fn completed_usage_record(provider: Provider, value: &Value) -> bool {
    if provider == Provider::Claude {
        return value
            .get("message")
            .unwrap_or(value)
            .get("stop_reason")
            .and_then(Value::as_str)
            .is_some_and(|reason| !reason.is_empty());
    }
    codex_direct_records(value).any(|record| {
        matches!(
            record.get("type").and_then(Value::as_str),
            Some("token_usage_record" | "response.completed" | "response.incomplete")
        ) || matches!(
            record.get("status").and_then(Value::as_str),
            Some("completed" | "incomplete")
        ) || record.get("object").and_then(Value::as_str) == Some("chat.completion")
    })
}

fn explicitly_partial_usage(value: &Value) -> bool {
    codex_direct_records(value).any(|record| {
        record.get("isPartial").and_then(Value::as_bool) == Some(true)
            || matches!(
                record.get("status").and_then(Value::as_str),
                Some("in_progress" | "queued")
            )
            || matches!(
                record.get("type").and_then(Value::as_str),
                Some("response.created" | "response.in_progress" | "message_start")
            )
    })
}

impl ParsedSessionLog {
    fn claude_response(&mut self, value: &Value) -> Option<SessionResponse> {
        match claude_response(value) {
            Ok(response) => {
                if !explicitly_partial_usage(value)
                    && let Some(response) = &response
                {
                    for key in response.dedup_keys() {
                        self.usage_diagnostics.valid(key);
                    }
                }
                response
            }
            Err(reason) => {
                self.usage_diagnostics.invalid(
                    claude_response_key(value),
                    reason,
                    recoverable_usage_failure(Provider::Claude, value, reason),
                );
                None
            }
        }
    }

    // Session callers reject non-UTF-8 files. Cost and budget reports use the
    // diagnostics path so they can retain valid records with partial coverage.
    fn into_sessions(self) -> Result<Vec<SessionUsage>> {
        if self.invalid_utf8 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "Session transcript contains invalid UTF-8",
            )
            .into());
        }
        if self.incomplete_read {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "Session transcript could not be read completely",
            )
            .into());
        }
        Ok(self.sessions)
    }
}

pub(super) fn parse_session_logs(path: &Path, provider: Provider) -> Result<ParsedSessionLog> {
    if provider == Provider::Gemini {
        return gemini::parse(path);
    }
    let mut reader = open_session_reader(path, provider)
        .map_err(|e| CautError::Config(format!("Failed to open session log: {e}")))?;
    let mut parsed = ParsedSessionLog::default();
    let mut bytes = Vec::new();
    let mut session_id = session_id_from_path(path);
    let mut codex = CodexUsageParser::new(session_id.clone());
    let mut sessions = BTreeMap::<String, (SessionUsage, SessionResponses)>::new();
    let mut projects = HashMap::<String, ResponseProject>::new();

    loop {
        bytes.clear();
        match reader.inner.read_until(b'\n', &mut bytes) {
            Ok(0) => break,
            Ok(_) => {}
            Err(error) => {
                parsed.incomplete_read = true;
                parsed.issues.push(format!(
                    "Cannot finish reading session transcript: {error}; totals are incomplete"
                ));
                break;
            }
        }
        let Ok(line) = std::str::from_utf8(&bytes) else {
            parsed.invalid_utf8 = true;
            parsed.malformed_lines += 1;
            projects.clear();
            codex.projects.clear();
            continue;
        };
        if line.trim().is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            parsed.malformed_lines += 1;
            projects.clear();
            codex.projects.clear();
            continue;
        };
        if let Some(id) = recorded_session_id(&value, provider) {
            session_id = id.to_string();
        }
        if provider == Provider::Claude
            && let Some(project) = recorded_project(&value)
        {
            projects.insert(session_id.clone(), project);
        }
        let (usage, responses) = sessions.entry(session_id.clone()).or_insert_with(|| {
            (
                SessionUsage {
                    session_id: session_id.clone(),
                    ..SessionUsage::default()
                },
                SessionResponses::default(),
            )
        });
        usage.message_count = usage.message_count.saturating_add(1);
        if let Some(ts) = extract_timestamp(&value) {
            usage.record_timestamp(ts);
        }
        let response = if provider == Provider::Codex {
            codex.parse(&value)
        } else {
            parsed.claude_response(&value).map(|mut response| {
                response.project = projects.get(&session_id).cloned().unwrap_or_default();
                response
            })
        };
        if let Some(timestamp) = response.as_ref().and_then(|r| r.timestamp) {
            usage.record_timestamp(timestamp);
        }
        responses.extend(response);
    }
    if reader.changed() {
        parsed.incomplete_read = true;
        parsed.issues.push(
            "Session transcript changed during the scan; run again for a complete observation"
                .into(),
        );
    }
    parsed.usage_diagnostics.merge(codex.diagnostics);
    parsed.sessions = sessions
        .into_values()
        .map(|(mut usage, responses)| {
            usage.responses = responses.into_records();
            usage.refresh_totals();
            usage
        })
        .collect();
    Ok(parsed)
}

fn recorded_session_id(value: &Value, provider: Provider) -> Option<&str> {
    if provider == Provider::Codex {
        if value.get("type").and_then(Value::as_str) == Some("session_meta") {
            value
                .get("payload")
                .and_then(|p| p.get("id"))
                .and_then(Value::as_str)
        } else if value.get("type").and_then(Value::as_str) == Some("token_usage_record") {
            value
                .get("payload")
                .and_then(|p| p.get("thread_id"))
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
        } else {
            None
        }
    } else {
        value
            .get("sessionId")
            .or_else(|| value.get("session_id"))
            .and_then(Value::as_str)
    }
}

/// An explicit cwd belongs to this point in the native journal. Missing or
/// conflicting metadata must not borrow a later session summary's project.
fn recorded_project(value: &Value) -> Option<ResponseProject> {
    let mut project: Option<ResponseProject> = None;
    for record in codex_direct_records(value) {
        if let Some(cwd) = record.get("cwd") {
            let observed = ResponseProject::from_path(
                cwd.as_str()
                    .filter(|path| !path.trim().is_empty())
                    .map(PathBuf::from),
            );
            project = Some(project.map_or_else(|| observed.clone(), |old| old.merge(&observed)));
        }
    }
    project
}

/// Validate every supplied alias. A malformed counter cannot turn into zero
/// or fall through to another alias. Billable counts must fit signed storage.
fn token_count(value: &Value, keys: &[&str]) -> std::result::Result<Option<i64>, &'static str> {
    let mut count = None;
    for key in keys {
        if let Some(raw) = value.get(*key) {
            let parsed = raw
                .as_i64()
                .filter(|count| *count >= 0)
                .ok_or("contain invalid, negative, or out-of-range token counts")?;
            if count.is_some_and(|previous| previous != parsed) {
                return Err("contain conflicting token count aliases");
            }
            count = Some(parsed);
        }
    }
    Ok(count)
}

fn required_token_count(value: &Value, keys: &[&str]) -> std::result::Result<i64, &'static str> {
    token_count(value, keys)?.ok_or("are missing required input or output token counts")
}

fn optional_details<'a>(
    value: &'a Value,
    key: &str,
) -> std::result::Result<Option<&'a Value>, &'static str> {
    match value.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(details) if details.is_object() => Ok(Some(details)),
        Some(_) => Err("contain invalid token detail objects"),
    }
}

fn response_tokens(value: &Value) -> std::result::Result<ResponseTokens, &'static str> {
    if !value.is_object() {
        return Err("have a non-object usage payload");
    }
    let input = required_token_count(value, &["input_tokens", "prompt_tokens"])?;
    let output = required_token_count(value, &["output_tokens", "completion_tokens"])?;
    let creation = token_count(
        value,
        &["cache_creation_input_tokens", "cache_creation_tokens"],
    )?;
    let split = optional_details(value, "cache_creation")?;
    let short = split
        .map(|v| token_count(v, &["ephemeral_5m_input_tokens"]))
        .transpose()?
        .flatten()
        .unwrap_or_default();
    let long = split
        .map(|v| token_count(v, &["ephemeral_1h_input_tokens"]))
        .transpose()?
        .flatten()
        .unwrap_or_default();
    let split_total = short
        .checked_add(long)
        .ok_or("have token totals outside the supported range")?;
    if creation.is_some_and(|total| total < split_total) {
        return Err("have cache-write components exceeding their total");
    }
    validate_reasoning_tokens(value, output)?;
    token_count(value, &["total_tokens"])?;
    let tokens = ResponseTokens {
        input,
        output,
        cache_read: token_count(value, &["cache_read_input_tokens", "cache_read_tokens"])?
            .unwrap_or_default(),
        cache_write_5m: creation.map_or(short, |total| total - long),
        cache_write_1h: long,
        fast: value.get("speed").and_then(Value::as_str) == Some("fast"),
        us_only_inference: value.get("inference_geo").and_then(Value::as_str) == Some("us"),
        service_tier: None,
    };
    tokens
        .input
        .checked_add(tokens.output)
        .and_then(|total| total.checked_add(tokens.cache_read))
        .and_then(|total| total.checked_add(tokens.cache_write_5m))
        .and_then(|total| total.checked_add(tokens.cache_write_1h))
        .ok_or("have token totals outside the supported range")?;
    Ok(tokens)
}

fn validate_reasoning_tokens(value: &Value, output: i64) -> std::result::Result<(), &'static str> {
    let mut reasoning = vec![token_count(value, &["reasoning_output_tokens"])?];
    for key in ["output_tokens_details", "completion_tokens_details"] {
        if let Some(details) = optional_details(value, key)? {
            reasoning.push(token_count(details, &["reasoning_tokens"])?);
        }
    }
    if reasoning.into_iter().flatten().any(|count| count > output) {
        return Err("have reasoning tokens exceeding their output tokens");
    }
    Ok(())
}

fn claude_message_id(value: &Value) -> Option<&str> {
    value
        .get("message")?
        .get("id")?
        .as_str()
        .filter(|id| !id.is_empty())
}

fn claude_response_key(value: &Value) -> Option<String> {
    // Anthropic defines Message.id as the unique object identifier. A missing
    // or enriched requestId does not create a second billable response.
    // Source: https://platform.claude.com/docs/en/api/messages/create
    claude_message_id(value).map(|id| format!("claude:message:{id:?}"))
}

fn claude_request_alias(value: &Value) -> Option<String> {
    let id = claude_message_id(value)?;
    Some(format!(
        "claude:{:?}",
        (
            id,
            value.get("requestId").and_then(Value::as_str).unwrap_or("")
        )
    ))
}

/// Recover the first string from the old Rust-debug tuple without decoding or
/// assuming ASCII-only provider IDs. Keeping its exact quoted representation
/// preserves escaped quotes, backslashes and Unicode control characters.
fn canonical_claude_archive_key(key: &str) -> Option<String> {
    let tuple = key.strip_prefix("claude:(")?.strip_suffix(')')?;
    let (message, rest) = quoted_key_prefix(tuple)?;
    let (_, trailing) = quoted_key_prefix(rest.strip_prefix(", ")?)?;
    if message == "\"\"" || !trailing.is_empty() {
        return None;
    }
    Some(format!("claude:message:{message}"))
}

fn quoted_key_prefix(value: &str) -> Option<(&str, &str)> {
    let body = value.strip_prefix('"')?;
    let mut escaped = false;
    for (index, character) in body.char_indices() {
        if escaped {
            escaped = false;
        } else if character == '\\' {
            escaped = true;
        } else if character == '"' {
            return Some(value.split_at(index + 2));
        }
    }
    None
}

fn claude_response(value: &Value) -> std::result::Result<Option<SessionResponse>, &'static str> {
    if value
        .get("type")
        .and_then(Value::as_str)
        .is_some_and(|kind| kind != "assistant")
    {
        return Ok(None);
    }
    let model = extract_model(value).unwrap_or("unknown");
    if model.starts_with('<') {
        return Ok(None);
    }
    let Some(usage) = extract_usage_candidates(value).into_iter().next() else {
        return if value.get("type").and_then(Value::as_str) == Some("assistant") {
            Err("have no recorded token usage")
        } else {
            Ok(None)
        };
    };
    let tokens = response_tokens(usage)?;
    Ok(Some(SessionResponse {
        timestamp: extract_timestamp(value),
        model: model.to_string(),
        tokens,
        project: recorded_project(value).unwrap_or_default(),
        dedup_key: claude_response_key(value),
        dedup_aliases: claude_request_alias(value).into_iter().collect(),
    }))
}

/// Codex's raw counters include cached input and reasoning output.
/// Source: <https://github.com/openai/codex/blob/main/codex-rs/protocol/src/protocol.rs>
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct CodexTokenTotals {
    input: i64,
    cached: i64,
    cache_write: i64,
    output: i64,
}

impl CodexTokenTotals {
    fn parse(value: &Value) -> std::result::Result<Self, &'static str> {
        if !value.is_object() {
            return Err("have a non-object usage payload");
        }
        let totals = Self {
            input: required_token_count(value, &["input_tokens"])?,
            cached: token_count(value, &["cached_input_tokens"])?.unwrap_or_default(),
            cache_write: token_count(value, &["cache_write_input_tokens"])?.unwrap_or_default(),
            output: required_token_count(value, &["output_tokens"])?,
        };
        validate_reasoning_tokens(value, totals.output)?;
        // Context estimates are independent of Codex's billable components.
        // Validate the total's shape, not equality with those components.
        token_count(value, &["total_tokens"])?;
        totals.tokens()?;
        Ok(totals)
    }

    fn optional(value: &Value, key: &str) -> std::result::Result<Option<Self>, &'static str> {
        value
            .get(key)
            .filter(|value| !value.is_null())
            .map(Self::parse)
            .transpose()
    }

    fn delta(self, previous: Self) -> Self {
        Self {
            input: self.input.saturating_sub(previous.input).max(0),
            cached: self.cached.saturating_sub(previous.cached).max(0),
            cache_write: self.cache_write.saturating_sub(previous.cache_write).max(0),
            output: self.output.saturating_sub(previous.output).max(0),
        }
    }

    fn tokens(self) -> std::result::Result<ResponseTokens, &'static str> {
        if self.cached > self.input || self.cache_write > self.input - self.cached {
            return Err("have cached or cache-write tokens exceeding their input tokens");
        }
        self.input
            .checked_add(self.output)
            .ok_or("have token totals outside the supported range")?;
        Ok(ResponseTokens {
            input: self.input - self.cached - self.cache_write,
            output: self.output,
            cache_read: self.cached,
            cache_write_5m: self.cache_write,
            ..ResponseTokens::default()
        })
    }
}

struct CodexUsageParser {
    session: String,
    models: HashMap<String, String>,
    projects: HashMap<String, ResponseProject>,
    cumulative: HashMap<String, CodexTokenTotals>,
    seen: HashSet<String>,
    pending_responses: HashMap<String, SessionResponses>,
    pending_thread_totals: HashMap<String, (String, CodexTokenTotals)>,
    diagnostics: UsageDiagnostics,
}

impl CodexUsageParser {
    fn new(session: String) -> Self {
        Self {
            session,
            models: HashMap::new(),
            projects: HashMap::new(),
            cumulative: HashMap::new(),
            seen: HashSet::new(),
            pending_responses: HashMap::new(),
            pending_thread_totals: HashMap::new(),
            diagnostics: UsageDiagnostics::default(),
        }
    }

    fn parse(&mut self, value: &Value) -> Option<SessionResponse> {
        match self.parse_record(value) {
            Ok(response) => {
                if !explicitly_partial_usage(value)
                    && let Some(response) = &response
                {
                    for key in response.dedup_keys() {
                        self.diagnostics.valid(key);
                    }
                }
                response
            }
            Err(reason) => {
                // A damaged usage event breaks pairing with a later legacy
                // snapshot. Already collected responses remain billable.
                self.pending_responses.remove(&self.session);
                self.pending_thread_totals.remove(&self.session);
                self.diagnostics.invalid(
                    codex_response_key(value),
                    reason,
                    recoverable_usage_failure(Provider::Codex, value, reason),
                );
                None
            }
        }
    }

    fn parse_record(
        &mut self,
        value: &Value,
    ) -> std::result::Result<Option<SessionResponse>, &'static str> {
        let payload = value.get("payload").unwrap_or(value);
        let is_response_record =
            value.get("type").and_then(Value::as_str) == Some("token_usage_record");
        if is_response_record
            && let Some(id) = payload
                .get("thread_id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
        {
            self.session = id.to_string();
        }
        let is_metadata = value.get("type").and_then(Value::as_str) == Some("session_meta");
        if is_metadata && let Some(id) = payload.get("id").and_then(Value::as_str) {
            self.session = id.to_string();
        }
        if let Some(project) = recorded_project(value) {
            self.projects.insert(self.session.clone(), project);
        }
        if is_metadata {
            if let Some(model) = extract_model(value) {
                self.models.insert(self.session.clone(), model.to_string());
            }
            return Ok(None);
        }
        if let Some(model) = extract_model(value) {
            self.models.insert(self.session.clone(), model.to_string());
        }
        let model = self
            .models
            .get(&self.session)
            .map_or("unknown", String::as_str)
            .to_string();
        if is_response_record {
            let response_id = payload
                .get("response_id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .ok_or("have no response identifier")?;
            let response_key = format!("codex:response:{response_id}");
            let usage = payload.get("usage").ok_or("have no recorded token usage")?;
            let tokens = CodexTokenTotals::parse(usage)?.tokens()?;
            let thread_total = CodexTokenTotals::optional(payload, "thread_token_usage")?;
            let response = SessionResponse {
                timestamp: extract_timestamp(value),
                model,
                tokens,
                project: self
                    .projects
                    .get(&self.session)
                    .cloned()
                    .unwrap_or_default(),
                dedup_key: Some(response_key.clone()),
                dedup_aliases: Vec::new(),
            };
            self.pending_responses
                .entry(self.session.clone())
                .or_default()
                .extend([response.clone()]);
            if let Some(total) = thread_total {
                self.pending_thread_totals
                    .insert(self.session.clone(), (response_key, total));
            } else {
                self.pending_thread_totals.remove(&self.session);
            }
            return Ok(Some(response));
        }
        if payload.get("type").and_then(Value::as_str) == Some("token_count") {
            return self.token_count_response(value, model);
        }
        Self::direct_response(
            value,
            &model,
            self.projects
                .get(&self.session)
                .unwrap_or(&ResponseProject::Unknown),
        )
    }

    fn token_count_response(
        &mut self,
        value: &Value,
        model: String,
    ) -> std::result::Result<Option<SessionResponse>, &'static str> {
        let payload = value.get("payload").unwrap_or(value);
        let Some(info) = payload.get("info").filter(|info| !info.is_null()) else {
            // Rate-limit-only notifications have no billable usage snapshot.
            return Ok(None);
        };
        if !info.is_object() {
            return Err("have a non-object usage payload");
        }
        let total = CodexTokenTotals::optional(info, "total_token_usage")?;
        let last = CodexTokenTotals::optional(info, "last_token_usage")?;
        if total.is_none() && last.is_none() {
            return Err("have no recorded token usage");
        }
        let key = format!(
            "codex:{:?}",
            (&self.session, extract_timestamp(value), total, last)
        );
        if !self.seen.insert(key.clone()) {
            return Ok(None);
        }
        let previous = total.and_then(|total| self.cumulative.insert(self.session.clone(), total));
        let increment = total
            .zip(previous)
            .filter(|(total, previous)| {
                total.input >= previous.input && total.output >= previous.output
            })
            .and_then(|(total, previous)| total.delta(previous).tokens().ok());
        let delta = if let Some(total) = total {
            match previous {
                Some(previous) if previous == total => return Ok(None),
                Some(previous)
                    if total.input >= previous.input && total.output >= previous.output =>
                {
                    // A partial copy can skip intermediate events. The latest
                    // response is authoritative; the cumulative gap may include
                    // responses already present in another file or another model.
                    last.unwrap_or_else(|| total.delta(previous))
                }
                // A resumed/truncated log or a reset may include historical
                // cumulative usage. Only the latest response belongs to this time.
                _ => last.unwrap_or(total),
            }
        } else {
            last.ok_or("have no recorded token usage")?
        };
        let tokens = delta.tokens()?;
        if let Some(mut response) = self.reconcile_pending(total, increment, tokens) {
            response.dedup_aliases.push(key);
            return Ok(Some(response));
        }
        // Context-window estimates use total_tokens only; every billable
        // component is zero. They are neither responses nor spending.
        if tokens.total_tokens() == 0 {
            return Ok(None);
        }
        Ok(Some(SessionResponse {
            timestamp: extract_timestamp(value),
            model,
            tokens,
            project: self
                .projects
                .get(&self.session)
                .cloned()
                .unwrap_or_default(),
            dedup_key: Some(key),
            dedup_aliases: Vec::new(),
        }))
    }

    fn reconcile_pending(
        &mut self,
        total: Option<CodexTokenTotals>,
        increment: Option<ResponseTokens>,
        tokens: ResponseTokens,
    ) -> Option<SessionResponse> {
        let pending = self
            .pending_responses
            .remove(&self.session)
            .unwrap_or_default()
            .into_records();
        let pending_thread_total = self.pending_thread_totals.remove(&self.session);
        let pending_tokens =
            pending
                .iter()
                .fold(ResponseTokens::default(), |sum, r| ResponseTokens {
                    input: sum.input.saturating_add(r.tokens.input),
                    output: sum.output.saturating_add(r.tokens.output),
                    cache_read: sum.cache_read.saturating_add(r.tokens.cache_read),
                    cache_write_5m: sum.cache_write_5m.saturating_add(r.tokens.cache_write_5m),
                    cache_write_1h: sum.cache_write_1h.saturating_add(r.tokens.cache_write_1h),
                    ..ResponseTokens::default()
                });
        // Current Codex persists the response-id record before updating
        // legacy counters, then emits token_count after pending tools finish.
        // SpendingOnly updates leave last_token_usage as the old context
        // snapshot, so also compare the cumulative increment with actual
        // pending usage (including multiple incomplete/retried responses).
        // Pair only that session's pending responses with matching usage;
        // older or unmatched summaries remain independently billable.
        // Sources: openai/codex codex-rs/core/src/session/{turn,mod}.rs.
        pending
            .last()
            .filter(|r| {
                r.tokens == tokens
                    || increment.is_some_and(|tokens| tokens == r.tokens || tokens == pending_tokens)
                    // A truncated SpendingOnly fragment has no legacy
                    // baseline. Exact equality with this response's native
                    // thread total still proves the snapshot covers it.
                    // Old or compacted sessions can have different totals;
                    // those differences never authorize reconciliation.
                    || pending_thread_total
                        .as_ref()
                        .is_some_and(|(key, thread_total)| {
                            r.dedup_key.as_ref() == Some(key) && total == Some(*thread_total)
                        })
            })
            .cloned()
    }

    fn direct_response(
        event: &Value,
        context_model: &str,
        project: &ResponseProject,
    ) -> std::result::Result<Option<SessionResponse>, &'static str> {
        let Some((record, usage)) = codex_direct_records(event).find_map(|record| {
            ["usage", "token_usage", "usage_stats", "tokens"]
                .iter()
                .find_map(|key| record.get(key))
                .map(|usage| (record, usage))
        }) else {
            return if codex_response_key(event).is_some()
                || completed_usage_record(Provider::Codex, event)
            {
                Err("have no recorded token usage")
            } else {
                Ok(None)
            };
        };

        // The Responses and Chat Completions APIs both include cache hits in
        // their input counters and reasoning in their output counters. Legacy
        // records with explicit disjoint cache_read_tokens keep that convention.
        let mut tokens = response_tokens(usage)?;
        let mut cached = token_count(usage, &["cached_input_tokens"])?;
        for key in ["input_tokens_details", "prompt_tokens_details"] {
            if let Some(details) = optional_details(usage, key)?
                && let Some(count) = token_count(details, &["cached_tokens"])?
            {
                if cached.is_some_and(|previous| previous != count) {
                    return Err("contain conflicting cached token counts");
                }
                cached = Some(count);
            }
        }
        let cache_write = token_count(usage, &["cache_write_input_tokens"])?;
        if cached.is_some() || usage.get("cache_write_input_tokens").is_some() {
            tokens = CodexTokenTotals {
                input: tokens.input,
                output: tokens.output,
                cached: cached.unwrap_or_default(),
                cache_write: cache_write.unwrap_or_default(),
            }
            .tokens()?;
        }
        // Only a returned API response supplies an actual billed tier. Turn
        // context, request options and native token records cannot establish
        // which tier served the response.
        if codex_direct_response_key(record).is_some()
            || matches!(
                record.get("object").and_then(Value::as_str),
                Some("response" | "chat.completion" | "chat.completion.chunk")
            )
        {
            tokens.service_tier = record
                .get("service_tier")
                .filter(|value| !value.is_null())
                .map(|value| match value.as_str() {
                    Some("default") => OpenAiServiceTier::Standard,
                    Some("auto") => OpenAiServiceTier::Auto,
                    Some("flex") => OpenAiServiceTier::Flex,
                    Some("scale") => OpenAiServiceTier::Scale,
                    Some("priority") => OpenAiServiceTier::Priority,
                    Some("fast") => OpenAiServiceTier::Fast,
                    Some("ultrafast") => OpenAiServiceTier::Ultrafast,
                    Some("batch") => OpenAiServiceTier::Batch,
                    _ => OpenAiServiceTier::Other,
                });
        }
        Ok(Some(SessionResponse {
            timestamp: extract_timestamp(event)
                .or_else(|| extract_timestamp(record))
                .or_else(|| record.get("created").and_then(parse_timestamp)),
            model: record
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or(context_model)
                .to_string(),
            tokens,
            project: project.clone(),
            dedup_key: codex_direct_response_key(record),
            dedup_aliases: Vec::new(),
        }))
    }
}

fn codex_direct_records(event: &Value) -> impl Iterator<Item = &Value> {
    let payload = event.get("payload");
    [
        Some(event),
        event.get("message"),
        event.get("response"),
        payload,
        payload.and_then(|p| p.get("response")),
    ]
    .into_iter()
    .flatten()
}

fn codex_direct_response_key(record: &Value) -> Option<String> {
    record
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .filter(|id| {
            id.starts_with("resp_")
                || id.starts_with("chatcmpl-")
                || matches!(
                    record.get("object").and_then(Value::as_str),
                    Some("response" | "chat.completion" | "chat.completion.chunk")
                )
        })
        .map(|id| format!("codex:response:{id}"))
}

fn codex_response_key(event: &Value) -> Option<String> {
    if event.get("type").and_then(Value::as_str) == Some("token_usage_record") {
        return event
            .get("payload")
            .unwrap_or(event)
            .get("response_id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(|id| format!("codex:response:{id}"));
    }
    codex_direct_records(event).find_map(codex_direct_response_key)
}

fn extract_usage_candidates(value: &Value) -> Vec<&Value> {
    let mut candidates = Vec::new();

    let usage_keys = ["usage", "token_usage", "usage_stats", "tokens"];

    for key in usage_keys {
        if let Some(usage) = value.get(key) {
            candidates.push(usage);
        }
    }

    for container_key in ["message", "response", "payload"] {
        if let Some(container) = value.get(container_key) {
            for key in usage_keys {
                if let Some(usage) = container.get(key) {
                    candidates.push(usage);
                }
            }
        }
    }

    candidates
}

fn extract_model(value: &Value) -> Option<&str> {
    if let Some(model) = value.get("model").and_then(Value::as_str) {
        return Some(model);
    }

    for container_key in ["message", "response", "payload"] {
        if let Some(model) = value
            .get(container_key)
            .and_then(|v| v.get("model"))
            .and_then(Value::as_str)
        {
            return Some(model);
        }
    }

    None
}

fn extract_timestamp(value: &Value) -> Option<DateTime<Utc>> {
    let ts_keys = ["timestamp", "created_at", "createdAt", "ts", "time"];

    for key in ts_keys {
        if let Some(ts) = value.get(key).and_then(parse_timestamp) {
            return Some(ts);
        }
    }

    for container_key in ["message", "response", "payload"] {
        if let Some(container) = value.get(container_key) {
            for key in ts_keys {
                if let Some(ts) = container.get(key).and_then(parse_timestamp) {
                    return Some(ts);
                }
            }
        }
    }

    None
}

fn parse_timestamp(value: &Value) -> Option<DateTime<Utc>> {
    match value {
        Value::String(s) => DateTime::parse_from_rfc3339(s)
            .ok()
            .map(|dt| dt.with_timezone(&Utc)),
        Value::Number(num) => {
            #[allow(clippy::cast_possible_wrap)] // u64 timestamps won't exceed i64::MAX
            let raw = num.as_i64().or_else(|| num.as_u64().map(|u| u as i64))?;
            let (secs, nanos) = if raw > 1_000_000_000_000 {
                let secs = raw / 1000;
                #[allow(clippy::cast_sign_loss)] // raw % 1000 is always non-negative here
                let millis = (raw % 1000) as u32;
                (secs, millis * 1_000_000)
            } else {
                (raw, 0)
            };
            DateTime::from_timestamp(secs, nanos)
        }
        _ => None,
    }
}

fn is_jsonl_file(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext == "jsonl")
}

fn is_compressed_codex_log(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext == "zst") && is_jsonl_file(&path.with_extension(""))
}

fn plain_codex_log_path(path: &Path) -> PathBuf {
    if is_compressed_codex_log(path) {
        path.with_extension("")
    } else {
        path.to_path_buf()
    }
}

fn is_codex_log(path: &Path) -> bool {
    is_jsonl_file(path) || is_compressed_codex_log(path)
}

struct SessionLogReader {
    inner: Box<dyn BufRead>,
    path: PathBuf,
    opened: fs::Metadata,
    plain_sibling: Option<PathBuf>,
}

impl SessionLogReader {
    fn new(path: &Path, file: File, compressed: bool) -> std::io::Result<Self> {
        let opened = file.metadata()?;
        if !opened.is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "session transcript is not a regular file",
            ));
        }
        let inner: Box<dyn BufRead> = if compressed {
            let mut decoder = zstd::stream::read::Decoder::new(file)?;
            // Bound decoder memory without loading the expanded journal.
            // Read every frame to EOF so a damaged tail cannot pass unnoticed.
            decoder.window_log_max(27)?;
            Box::new(BufReader::new(decoder))
        } else {
            Box::new(BufReader::new(file))
        };
        Ok(Self {
            inner,
            path: path.to_path_buf(),
            opened,
            plain_sibling: compressed.then(|| plain_codex_log_path(path)),
        })
    }

    fn changed(&self) -> bool {
        // A resumed plain journal outranks this archive, even when the archive
        // itself stays untouched throughout the read.
        if self.plain_sibling.as_ref().is_some_and(|plain| {
            !matches!(fs::symlink_metadata(plain), Err(error) if error.kind() == std::io::ErrorKind::NotFound)
        }) {
            return true;
        }
        let Ok(after) = fs::symlink_metadata(&self.path) else {
            return true;
        };
        if !after.is_file()
            || after.len() != self.opened.len()
            || after.modified().ok() != self.opened.modified().ok()
            || after.created().ok() != self.opened.created().ok()
        {
            return true;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if (after.dev(), after.ino(), after.ctime(), after.ctime_nsec())
                != (
                    self.opened.dev(),
                    self.opened.ino(),
                    self.opened.ctime(),
                    self.opened.ctime_nsec(),
                )
            {
                return true;
            }
        }
        false
    }
}

/// Codex publishes a replacement before removing the old representation, and
/// always prefers an existing plain journal. A compressed sibling can be stale.
/// Retry only missing files: unreadable or invalid plain sources cannot fall
/// through to another representation and silently undercount resumed usage.
fn open_session_reader(path: &Path, provider: Provider) -> std::io::Result<SessionLogReader> {
    if provider != Provider::Codex || !is_codex_log(path) {
        return SessionLogReader::new(path, File::open(path)?, false);
    }
    let plain = plain_codex_log_path(path);
    let compressed = plain.with_extension("jsonl.zst");
    for _ in 0..4 {
        for candidate in [&plain, &compressed] {
            let opened = std::fs::symlink_metadata(candidate).and_then(|metadata| {
                if !metadata.is_file() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "session transcript is not a regular file",
                    ));
                }
                File::open(candidate)
            });
            let file = match opened {
                Ok(file) => file,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    continue;
                }
                Err(error) => return Err(error),
            };
            return SessionLogReader::new(candidate, file, candidate == &compressed);
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::NotFound,
        "session transcript is missing in both plain and compressed representations",
    ))
}

pub(crate) fn collect_jsonl_files(root: &Path) -> Vec<PathBuf> {
    let mut paths = BTreeSet::new();
    collect_logs(root, &mut paths, &mut Vec::new());
    paths.into_iter().collect()
}

/// Discover transcripts while recording anything that may hide billable usage.
pub(super) fn collect_logs(root: &Path, paths: &mut BTreeSet<PathBuf>, issues: &mut Vec<String>) {
    collect_matching_logs(root, paths, issues, is_jsonl_file);
}

/// Provider-aware transcript discovery. Gemini roots are its runtime `tmp`
/// directory; only project `chats` folders contain billable conversation logs.
pub(super) fn collect_logs_for(
    provider: Provider,
    root: &Path,
    paths: &mut BTreeSet<PathBuf>,
    issues: &mut Vec<String>,
) {
    if provider == Provider::Gemini {
        gemini::collect_logs(root, paths, issues);
    } else if provider == Provider::Codex {
        collect_matching_logs(root, paths, issues, is_codex_log);
        // Use one representation per logical rollout. Keeping physical paths
        // here also makes cost and collection manifests notice every transition.
        let discovered = paths.clone();
        paths.retain(|path| {
            !is_compressed_codex_log(path) || !discovered.contains(&plain_codex_log_path(path))
        });
    } else {
        collect_logs(root, paths, issues);
    }
}

fn collect_matching_logs(
    root: &Path,
    paths: &mut BTreeSet<PathBuf>,
    issues: &mut Vec<String>,
    accepts: fn(&Path) -> bool,
) {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                issues.push(format!("Cannot inspect {}: {error}", dir.display()));
                continue;
            }
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    issues.push(format!("Cannot inspect {}: {error}", dir.display()));
                    continue;
                }
            };
            let path = entry.path();
            match entry.file_type() {
                Ok(kind) if kind.is_dir() => stack.push(path),
                Ok(kind) if kind.is_file() && accepts(&path) => {
                    paths.insert(path);
                }
                Ok(kind) if kind.is_symlink() => issues.push(format!(
                    "Skipped symlink {}; linked transcripts may be missing",
                    path.display()
                )),
                Ok(_) => {}
                Err(error) => issues.push(format!("Cannot inspect {}: {error}", path.display())),
            }
        }
    }
}

/// One deduplicated observation shared by local cost reporting and budgets.
#[derive(Debug, Default)]
pub(super) struct CostObservations {
    pub responses: Vec<SessionResponse>,
    pub log_files: usize,
    pub issues: Vec<String>,
    pub history: Option<ArchiveSnapshot>,
}

pub(super) fn scan_directories(provider: Provider, directories: &[PathBuf]) -> CostObservations {
    let mut responses = SessionResponses::default();
    let mut coverage = scan_directory_sessions(provider, directories, |_, sessions| {
        for usage in sessions {
            responses.extend(usage.responses);
        }
    });
    if provider == Provider::Claude {
        let groups = crate::storage::session_history::source_groups(provider, directories);
        if groups.len() > 1 {
            for group in groups {
                if !coverage
                    .sources
                    .iter()
                    .any(|source| group.iter().any(|root| source_belongs_to(source, root)))
                {
                    coverage
                        .issues
                        .extend(missing_profile_issues(provider, &group));
                }
            }
        }
    }
    // Deduplicate complete records before clipping calendar windows. Replays
    // can live in archives or copied logs with unrelated modification dates.
    CostObservations {
        responses: responses.into_records(),
        log_files: coverage.log_files,
        issues: coverage.into_issues(),
        history: None,
    }
}

/// Live and previously observed response metadata in the same source namespace.
/// `log_files` counts only files that still exist, never retained documents.
pub(crate) struct RetainedSessionScan {
    pub sessions: Vec<SessionUsage>,
    pub log_files: usize,
    pub issues: Vec<String>,
    pub history_revision: Option<ArchiveRevision>,
    history_digest: Option<String>,
}

/// Retain identifiable billing receipts before applying any report's time
/// filters. Reusing the parser's reconciliation rules keeps session reports,
/// costs and calendar budgets consistent after native logs are pruned.
pub(crate) fn scan_sessions_retained(
    provider: Provider,
    directories: &[PathBuf],
    history_path: &Path,
) -> RetainedSessionScan {
    let primary_groups = crate::storage::session_history::source_groups(provider, directories);
    let (groups, selection_error) = retained_source_groups(history_path, provider, directories);
    let mut confirmed = HashSet::new();
    if let [group] = groups.as_slice() {
        let live = read_session_sources(provider, group, false);
        let mut observed =
            retain_session_sources(provider, group, history_path, live, &mut confirmed);
        if let Some(error) = selection_error {
            observed.issues.push(error);
            observed.history_revision = None;
            observed.history_digest = None;
        }
        if provider == Provider::Claude {
            confirm_reconciled_aliases(&observed.sessions, &mut confirmed);
        }
        resolve_pending_usage(&mut observed.issues, &confirmed);
        return observed;
    }
    let mut sessions = Vec::new();
    let selection_complete = selection_error.is_none();
    let mut issues: Vec<_> = selection_error.into_iter().collect();
    let mut source_files = BTreeSet::new();
    let mut anonymous_sources = BTreeSet::new();
    let mut snapshots = Vec::new();
    for group in groups {
        // Preserve each scope's declared source paths for damage recovery.
        // Reusing another alias's coverage would leave repaired files unable
        // to clear diagnostics previously recorded under a different spelling.
        let live = read_session_sources(provider, &group, true);
        for source in &live.coverage.sources {
            source_files.insert(fs::canonicalize(source).unwrap_or_else(|_| source.clone()));
        }
        for (source, anonymous) in &live.anonymous {
            if anonymous_sources.insert(source.clone()) {
                sessions.extend(anonymous.iter().cloned());
            }
        }
        let mut observed =
            retain_session_sources(provider, &group, history_path, live, &mut confirmed);
        if observed.log_files == 0 && primary_groups.len() > 1 && primary_groups.contains(&group) {
            observed
                .issues
                .extend(missing_profile_issues(provider, &group));
        }
        // Each archive sees its own full evidence, including anonymous rows.
        // Their live contribution was selected once per physical file above;
        // only stable identities can be merged across retained scopes below.
        for session in &mut observed.sessions {
            session
                .responses
                .retain(|response| response.dedup_key.is_some());
            session.refresh_totals();
        }
        sessions.extend(observed.sessions);
        issues.extend(observed.issues);
        snapshots.push(observed.history_revision.zip(observed.history_digest).map(
            |(revision, content_digest)| ArchiveSnapshot {
                revision,
                content_digest,
            },
        ));
    }
    issues.sort();
    issues.dedup();
    let sessions = merge_session_usages(sessions);
    if provider == Provider::Claude {
        confirm_reconciled_aliases(&sessions, &mut confirmed);
    }
    resolve_pending_usage(&mut issues, &confirmed);
    let history = snapshots
        .into_iter()
        .collect::<Option<Vec<_>>>()
        .filter(|_| selection_complete)
        .map(|snapshots| ArchiveSnapshot::combine(&snapshots));
    RetainedSessionScan {
        sessions,
        log_files: source_files.len(),
        issues,
        history_revision: history.as_ref().map(|snapshot| snapshot.revision.clone()),
        history_digest: history.map(|snapshot| snapshot.content_digest),
    }
}

/// A current complete observation confirms the old request-key aliases of
/// that same message after all selected archives have been reconciled. Stored
/// counters alone cannot prove finality and never create a confirmation.
fn confirm_reconciled_aliases(sessions: &[SessionUsage], confirmed: &mut HashSet<String>) {
    for response in sessions.iter().flat_map(|session| &session.responses) {
        if response.dedup_keys().any(|key| confirmed.contains(key)) {
            confirmed.extend(response.dedup_keys().cloned());
        }
    }
}

fn retained_source_groups(
    history_path: &Path,
    provider: Provider,
    directories: &[PathBuf],
) -> (Vec<Vec<PathBuf>>, Option<String>) {
    match crate::storage::session_history::selected_source_groups(
        history_path,
        provider,
        directories,
    ) {
        Ok(groups) => (groups, None),
        Err(error) => (
            crate::storage::session_history::source_groups(provider, directories),
            Some(format!(
                "Cannot select retained session sources: {error}; historical coverage is incomplete"
            )),
        ),
    }
}

fn source_belongs_to(source: &Path, root: &Path) -> bool {
    source.starts_with(root)
        || fs::canonicalize(source)
            .ok()
            .zip(fs::canonicalize(root).ok())
            .is_some_and(|(source, root)| source.starts_with(root))
}

fn missing_profile_issues(provider: Provider, group: &[PathBuf]) -> Vec<String> {
    let home = group.first().and_then(|root| root.parent());
    let mut issues = vec![format!(
        "No native {} session logs found under selected home {}; coverage is incomplete",
        provider.display_name(),
        home.unwrap_or_else(|| Path::new(".")).display()
    )];
    if provider == Provider::Claude {
        for root in group {
            let Some(home) = root.parent() else {
                continue;
            };
            if home.join("stats-cache.json").is_file() {
                issues.push(format!(
                    "Claude profile {} has only a stats cache; its tokens lack response identities and are excluded from combined receipt totals",
                    home.display()
                ));
            }
        }
    }
    issues
}

struct LiveSessionScan {
    sessions: Vec<SessionUsage>,
    coverage: ScanCoverage,
    anonymous: Vec<(PathBuf, Vec<SessionUsage>)>,
}

fn read_session_sources(
    provider: Provider,
    directories: &[PathBuf],
    track_anonymous_sources: bool,
) -> LiveSessionScan {
    let mut sessions = Vec::new();
    let mut anonymous = Vec::new();
    let coverage = scan_directory_sessions(provider, directories, |path, parsed| {
        if track_anonymous_sources {
            let unidentified: Vec<_> = parsed
                .iter()
                .filter(|session| {
                    session
                        .responses
                        .iter()
                        .any(|response| response.dedup_key.is_none())
                })
                .cloned()
                .map(|mut session| {
                    session
                        .responses
                        .retain(|response| response.dedup_key.is_none());
                    session.refresh_totals();
                    session
                })
                .collect();
            if !unidentified.is_empty() {
                anonymous.push((
                    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()),
                    unidentified,
                ));
            }
        }
        sessions.extend(parsed);
    });
    LiveSessionScan {
        sessions: merge_session_usages(sessions),
        coverage,
        anonymous,
    }
}

fn retain_session_sources(
    provider: Provider,
    directories: &[PathBuf],
    history_path: &Path,
    live: LiveSessionScan,
    confirmed: &mut HashSet<String>,
) -> RetainedSessionScan {
    let coverage = live.coverage;
    let mut issues = coverage.issues;
    issues.extend(coverage.usage_diagnostics.archive_issues(confirmed));
    let mut observed = RetainedSessionScan {
        sessions: live.sessions,
        log_files: coverage.log_files,
        issues,
        history_revision: None,
        history_digest: None,
    };
    if coverage.discovery_incomplete {
        // A later clean scan of known files cannot recover the unknown files
        // behind an unreadable directory or a skipped link that disappeared.
        observed.issues.push(DISCOVERY_NOTICE.into());
    }
    let retention = match crate::storage::Config::load_for_invocation()
        .and_then(|config| config.storage.retention_policy())
    {
        Ok(policy) => policy,
        Err(error) => {
            observed.issues.push(format!(
                "Cannot apply session history retention: {error}; showing live usage only"
            ));
            return observed;
        }
    };
    match crate::storage::session_history::reconcile(
        history_path,
        provider,
        directories,
        observed.sessions.clone(),
        &observed.issues,
        &coverage
            .sources
            .iter()
            .map(|path| {
                if provider == Provider::Codex {
                    plain_codex_log_path(path)
                } else {
                    path.clone()
                }
            })
            .collect::<Vec<_>>(),
        &retention,
    ) {
        Ok(retained) => {
            // Gemini emits a response only after validating its complete
            // native token object. Other providers can archive intermediate
            // counters too; their stored receipts alone cannot certify finality.
            if provider == Provider::Gemini && retained.retained_responses > 0 {
                confirmed.extend(
                    retained
                        .sessions
                        .iter()
                        .flat_map(|session| &session.responses)
                        .filter_map(|response| response.dedup_key.clone()),
                );
            }
            observed.history_revision = Some(retained.revision);
            observed.history_digest = Some(retained.content_digest);
            observed.sessions = retained.sessions;
            observed.issues = retained.issues;
            if retained.retained_responses > 0 {
                observed.issues.push(format!(
                    "{} previously observed response(s) are retained in history but no longer present in local logs; totals include retained usage, and unobserved usage may be missing",
                    retained.retained_responses
                ));
            }
        }
        Err(error) => observed.issues.push(format!(
            "Cannot reconcile retained session history: {error}; showing live usage only, which may exclude earlier observations"
        )),
    }
    if (retention.detailed_retention_days.is_some()
        || retention.aggregate_retention_days.is_some()
        || retention.max_size_bytes.is_some())
        && history_path.exists()
        && let Err(error) = crate::storage::HistoryStore::open(history_path)
            .and_then(|store| store.maybe_prune(&retention))
    {
        observed
            .issues
            .push(format!("Cannot maintain retained session history: {error}"));
    }
    observed.issues.sort();
    observed.issues.dedup();
    observed
}

/// The cost and budget views flatten the same retained session observation.
pub(super) fn scan_directories_retained(
    provider: Provider,
    directories: &[PathBuf],
    history_path: &Path,
) -> CostObservations {
    let observed = scan_sessions_retained(provider, directories, history_path);
    CostObservations {
        responses: observed
            .sessions
            .into_iter()
            .flat_map(|session| session.responses)
            .collect(),
        log_files: observed.log_files,
        issues: observed.issues,
        history: observed.history_revision.zip(observed.history_digest).map(
            |(revision, content_digest)| ArchiveSnapshot {
                revision,
                content_digest,
            },
        ),
    }
}

#[derive(Default)]
struct ScanCoverage {
    log_files: usize,
    issues: Vec<String>,
    sources: Vec<PathBuf>,
    discovery_incomplete: bool,
    usage_diagnostics: UsageDiagnostics,
}

impl ScanCoverage {
    fn into_issues(mut self) -> Vec<String> {
        self.issues.extend(self.usage_diagnostics.into_issues());
        self.issues.sort();
        self.issues
    }
}

/// Keep discovery and read diagnostics identical for costs, budgets and
/// sessions. Each caller consumes records as files are read, so cost scans
/// still deduplicate incrementally without retaining every archive copy.
fn scan_directory_sessions(
    provider: Provider,
    directories: &[PathBuf],
    mut consume: impl FnMut(&Path, Vec<SessionUsage>),
) -> ScanCoverage {
    let mut observed = ScanCoverage::default();
    let mut paths = BTreeSet::new();
    for directory in directories {
        collect_logs_for(provider, directory, &mut paths, &mut observed.issues);
    }
    if matches!(provider, Provider::Claude | Provider::Codex) {
        let mut identities = BTreeSet::new();
        paths.retain(|path| {
            identities.insert(fs::canonicalize(path).unwrap_or_else(|_| path.clone()))
        });
    }
    observed.discovery_incomplete = !observed.issues.is_empty();
    observed.log_files = paths.len();
    observed.sources = paths.iter().cloned().collect();
    for path in paths {
        let before = fs::metadata(&path)
            .ok()
            .map(|data| (data.len(), data.modified().ok()));
        match parse_session_logs(&path, provider) {
            Ok(parsed) => {
                if parsed.malformed_lines > 0 {
                    observed.issues.push(format!(
                        "{} contains {} malformed JSON lines; totals are incomplete",
                        path.display(),
                        parsed.malformed_lines
                    ));
                }
                observed.issues.extend(
                    parsed
                        .issues
                        .into_iter()
                        .map(|issue| format!("{}: {issue}", path.display())),
                );
                observed.usage_diagnostics.merge(parsed.usage_diagnostics);
                consume(&path, parsed.sessions);
            }
            Err(error) => observed
                .issues
                .push(format!("Cannot parse {}: {error}", path.display())),
        }
        let after = fs::metadata(&path)
            .ok()
            .map(|data| (data.len(), data.modified().ok()));
        // JSONL readers verify the actual opened file, which can change from
        // the discovered name while Codex compresses or resumes a rollout.
        if provider == Provider::Gemini && before != after {
            observed.issues.push(format!(
                "{} changed during the scan; run again for a complete observation",
                path.display()
            ));
        }
    }
    observed
}

fn session_id_from_path(path: &Path) -> String {
    plain_codex_log_path(path)
        .file_stem()
        .and_then(|s| s.to_str())
        .map_or_else(|| "unknown".to_string(), str::to_string)
}

fn extract_claude_project_path(path: &Path) -> Option<PathBuf> {
    for parent in path.ancestors().skip(1) {
        if parent.parent()?.file_name()? == "projects" {
            return Some(parent.to_path_buf());
        }
    }
    None
}

/// The native active profile, or the legacy pair of default locations. Keep
/// this pair together when selecting additional independent receipt archives.
pub(crate) fn claude_active_config_dirs() -> Result<Vec<PathBuf>> {
    if let Some(path) = std::env::var_os("CLAUDE_CONFIG_DIR").filter(|p| !p.is_empty()) {
        return Ok(vec![PathBuf::from(path)]);
    }
    let home = dirs::home_dir()
        .ok_or_else(|| CautError::Config("Cannot determine home directory".to_string()))?;
    Ok(vec![
        home.join(".config").join("claude"),
        home.join(".claude"),
    ])
}

/// Shared discovery roots for Claude costs, sessions, budgets and collection.
pub(crate) fn claude_config_dirs() -> Result<Vec<PathBuf>> {
    let config = crate::storage::Config::load_for_invocation()?;
    let mut directories = claude_active_config_dirs()?
        .into_iter()
        .chain(config.local_sources.claude_config_dirs)
        .map(|home| std::path::absolute(home).map(|path| path.components().collect::<PathBuf>()))
        .collect::<std::io::Result<Vec<_>>>()?;
    let mut seen = BTreeSet::new();
    directories.retain(|home| seen.insert(home.clone()));
    Ok(directories)
}

pub(crate) fn codex_config_dir() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("CODEX_HOME").filter(|p| !p.is_empty()) {
        return Ok(PathBuf::from(path));
    }
    dirs::home_dir()
        .map(|home| home.join(".codex"))
        .ok_or_else(|| CautError::Config("Cannot determine home directory".to_string()))
}

/// Selected receipt homes retain their declared paths for archive identity.
/// Aliases are deduplicated when aggregating usage, but each selected home keeps
/// its own retained scope so removing an alias cannot discard another home's past.
pub(crate) fn codex_config_dirs() -> Result<Vec<PathBuf>> {
    let config = crate::storage::Config::load_for_invocation()?;
    selected_directories([codex_config_dir()?], config.local_sources.codex_homes)
}

fn selected_directories(
    active: impl IntoIterator<Item = PathBuf>,
    additional: Vec<PathBuf>,
) -> Result<Vec<PathBuf>> {
    active
        .into_iter()
        .chain(additional)
        .map(|home| std::path::absolute(home).map(|path| path.components().collect()))
        .collect::<std::io::Result<BTreeSet<_>>>()
        .map(|homes| homes.into_iter().collect())
        .map_err(Into::into)
}

pub(crate) fn codex_session_dirs(homes: &[PathBuf]) -> Vec<PathBuf> {
    homes
        .iter()
        .flat_map(|home| [home.join("sessions"), home.join("archived_sessions")])
        .collect()
}

/// Shared provider receipt roots for live retention and dollar budgets.
pub(crate) fn local_receipt_dirs(provider: Provider) -> Result<Vec<PathBuf>> {
    match provider {
        Provider::Claude => claude_config_dirs().map(|homes| {
            homes
                .into_iter()
                .map(|home| home.join("projects"))
                .collect()
        }),
        Provider::Codex => codex_config_dirs().map(|homes| codex_session_dirs(&homes)),
        Provider::Gemini => gemini_config_dirs()
            .map(|homes| homes.into_iter().map(|home| home.join("tmp")).collect()),
        _ => Err(CautError::Config(format!(
            "{} has no supported local receipt source",
            provider.cli_name()
        ))),
    }
}

/// Gemini CLI's runtime directory, honoring its home and Seatbelt overrides.
pub(crate) fn gemini_config_dirs() -> Result<Vec<PathBuf>> {
    let home = std::env::var_os("GEMINI_CLI_HOME")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .or_else(dirs::home_dir)
        .ok_or_else(|| CautError::Config("Cannot determine Gemini home directory".into()))?;
    let sandbox = std::env::var("SANDBOX").is_ok_and(|value| value == "sandbox-exec");
    let config = crate::storage::Config::load_for_invocation()?;
    selected_directories(
        [gemini::runtime_directory(&home, sandbox)],
        config.local_sources.gemini_config_dirs,
    )
}

fn file_modified_at(path: &Path) -> Option<DateTime<Utc>> {
    let metadata = fs::metadata(path).ok()?;
    let modified = metadata.modified().ok()?;
    Some(system_time_to_utc(modified))
}

fn system_time_to_utc(time: SystemTime) -> DateTime<Utc> {
    DateTime::<Utc>::from(time)
}

fn within_range(
    modified_at: Option<DateTime<Utc>>,
    since: Option<DateTime<Utc>>,
    until: Option<DateTime<Utc>>,
) -> bool {
    if let Some(modified) = modified_at {
        if let Some(since) = since
            && modified < since
        {
            return false;
        }
        if let Some(until) = until
            && modified > until
        {
            return false;
        }
    }
    true
}

fn sort_logs_by_mtime(entries: &mut [SessionLogPath]) {
    entries.sort_by(|a, b| {
        let by_time = b.modified_at.cmp(&a.modified_at);
        if by_time == std::cmp::Ordering::Equal {
            a.path.cmp(&b.path)
        } else {
            by_time
        }
    });
}

/// Module-level access to dirs crate.
mod dirs {
    use std::path::PathBuf;

    pub fn home_dir() -> Option<PathBuf> {
        directories::BaseDirs::new().map(|d| d.home_dir().to_path_buf())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn find_claude_sessions_discovers_conversations() {
        let temp = TempDir::new().unwrap();
        let claude_base = temp.path().join(".claude");
        let project = claude_base.join("projects").join("proj1");
        let conversations = project.join("conversations");
        std::fs::create_dir_all(&conversations).unwrap();
        let log_path = conversations.join("session_abc.jsonl");
        std::fs::write(&log_path, "{}\n").unwrap();

        let finder = SessionLogFinder::with_paths(claude_base, temp.path().join(".codex"));
        let logs = finder.find_sessions(Provider::Claude, None, None);

        assert_eq!(logs.len(), 1);
        assert_eq!(logs[0].session_id, "session_abc");
        assert_eq!(
            logs[0].project_path.as_ref().unwrap().file_name().unwrap(),
            "proj1"
        );
    }

    #[test]
    fn find_codex_sessions_recurses_directories() {
        let temp = TempDir::new().unwrap();
        let codex_base = temp.path().join(".codex");
        let sessions = codex_base
            .join("sessions")
            .join("2026")
            .join("01")
            .join("18");
        std::fs::create_dir_all(&sessions).unwrap();
        let log_path = sessions.join("session_xyz.jsonl");
        std::fs::write(&log_path, "{}\n").unwrap();

        let finder = SessionLogFinder::with_paths(temp.path().join(".claude"), codex_base);
        let logs = finder.find_sessions(Provider::Codex, None, None);

        assert_eq!(logs.len(), 1);
        assert_eq!(logs[0].session_id, "session_xyz");
    }

    fn compressed_codex_record(id: &str, input: i64) -> String {
        format!(
            "{}\n",
            serde_json::json!({
                "type": "response.completed", "timestamp": "2026-11-20T12:00:00Z",
                "response": {"object": "response", "id": id, "model": "gpt-4o",
                    "usage": {"input_tokens": input, "output_tokens": 100}}
            })
        )
    }

    #[test]
    fn codex_discovery_finds_compressed_archives_and_prefers_plain_siblings() {
        let directory = TempDir::new().unwrap();
        let home = directory.path().join("codex");
        let active = home.join("sessions/2026/11/20");
        let archived = home.join("archived_sessions");
        fs::create_dir_all(&active).unwrap();
        fs::create_dir_all(&archived).unwrap();
        let contents = compressed_codex_record("resp_active", 1_000);
        let compressed = zstd::stream::encode_all(contents.as_bytes(), 3).unwrap();
        fs::write(active.join("active.jsonl"), &contents).unwrap();
        fs::write(active.join("active.jsonl.zst"), &compressed).unwrap();
        fs::write(archived.join("cold.jsonl.zst"), &compressed).unwrap();
        fs::write(archived.join("cold.jsonl.zst.compress.1.tmp"), &compressed).unwrap();
        fs::write(archived.join("unrelated.zst"), &compressed).unwrap();

        let finder = SessionLogFinder::with_paths(directory.path().join("claude"), home);
        let logs = finder.find_sessions(Provider::Codex, None, None);
        let paths: BTreeSet<_> = logs.iter().map(|log| log.path.clone()).collect();
        assert_eq!(
            paths,
            BTreeSet::from([active.join("active.jsonl"), archived.join("cold.jsonl.zst")])
        );
        assert_eq!(
            logs.iter()
                .map(|log| log.session_id.as_str())
                .collect::<BTreeSet<_>>(),
            BTreeSet::from(["active", "cold"])
        );
        let observations = scan_directories(Provider::Codex, &[active, archived]);
        assert_eq!(observations.log_files, 2);
        assert_eq!(observations.responses.len(), 1);
        assert!(observations.issues.is_empty(), "{:?}", observations.issues);
    }

    #[test]
    fn codex_reader_follows_representation_transitions_without_changing_identity() {
        let directory = TempDir::new().unwrap();
        let plain = directory.path().join("rollout.jsonl");
        let compressed = plain.with_extension("jsonl.zst");
        let contents = compressed_codex_record("resp_resume", 1_000);
        fs::write(&plain, &contents).unwrap();
        let original = CodexSessionParser.parse(&plain).unwrap();
        let archive = zstd::stream::encode_all(contents.as_bytes(), 3).unwrap();
        fs::write(&compressed, &archive).unwrap();
        fs::rename(&plain, directory.path().join("before-compression.backup")).unwrap();

        // Discovery can precede compression: a remembered plain path still reads.
        let cold = CodexSessionParser.parse(&plain).unwrap();
        let explicit = CodexSessionParser.parse(&compressed).unwrap();
        assert_eq!(original.session_id, "rollout");
        assert_eq!(cold.session_id, original.session_id);
        assert_eq!(explicit.session_id, original.session_id);
        assert_eq!(cold.input_tokens, 1_000);
        assert_eq!(explicit.input_tokens, 1_000);

        // Resumption makes the plain journal authoritative even when the old
        // compressed sibling survives. A stale remembered path follows it too.
        let resumed = compressed_codex_record("resp_resume", 2_000);
        fs::write(&plain, &resumed).unwrap();
        let current = CodexSessionParser.parse(&compressed).unwrap();
        assert_eq!(current.session_id, original.session_id);
        assert_eq!(current.input_tokens, 2_000);
        fs::rename(&compressed, directory.path().join("compressed.backup")).unwrap();
        assert_eq!(
            CodexSessionParser.parse(&compressed).unwrap().input_tokens,
            2_000
        );
        assert_eq!(fs::read(&plain).unwrap(), resumed.as_bytes());
        assert_eq!(
            fs::read(directory.path().join("compressed.backup")).unwrap(),
            archive
        );
    }

    #[test]
    fn codex_compressed_reader_handles_multiple_frames_and_reports_damaged_tails() {
        let directory = TempDir::new().unwrap();
        let compressed = directory.path().join("frames.jsonl.zst");
        let first = compressed_codex_record("resp_first", 1_000);
        let second = compressed_codex_record("resp_second", 2_000);
        let first_frame = zstd::stream::encode_all(first.as_bytes(), 3).unwrap();
        let second_frame = zstd::stream::encode_all(second.as_bytes(), 3).unwrap();
        let mut archive = first_frame.clone();
        archive.extend_from_slice(&second_frame);
        fs::write(&compressed, &archive).unwrap();
        let complete = CodexSessionParser.parse(&compressed).unwrap();
        assert_eq!(complete.input_tokens, 3_000);
        assert_eq!(complete.responses.len(), 2);

        for tail in [
            &second_frame[..second_frame.len() / 2],
            b"invalid-zstd-frame",
        ] {
            let mut damaged = first_frame.clone();
            damaged.extend_from_slice(tail);
            fs::write(&compressed, damaged).unwrap();
            assert!(CodexSessionParser.parse(&compressed).is_err());
            let observed = scan_directories(Provider::Codex, &[directory.path().to_path_buf()]);
            assert_eq!(observed.log_files, 1);
            assert_eq!(observed.responses.len(), 1);
            assert_eq!(observed.responses[0].tokens.input, 1_000);
            assert!(
                observed
                    .issues
                    .iter()
                    .any(|issue| issue.contains("Cannot finish reading"))
            );
        }
    }

    #[test]
    fn codex_reader_does_not_hide_damaged_plain_input_behind_compressed_sibling() {
        let directory = TempDir::new().unwrap();
        let plain = directory.path().join("rollout.jsonl");
        let compressed = plain.with_extension("jsonl.zst");
        let archive =
            zstd::stream::encode_all(compressed_codex_record("resp_stale", 1_000).as_bytes(), 3)
                .unwrap();
        fs::write(&compressed, archive).unwrap();
        fs::write(&plain, "{malformed\n").unwrap();
        let observed = scan_directories(Provider::Codex, &[directory.path().to_path_buf()]);
        assert_eq!(observed.log_files, 1);
        assert!(observed.responses.is_empty());
        assert!(
            observed
                .issues
                .iter()
                .any(|issue| issue.contains("malformed JSON"))
        );

        fs::rename(&plain, directory.path().join("damaged.backup")).unwrap();
        fs::create_dir(&plain).unwrap();
        assert!(CodexSessionParser.parse(&compressed).is_err());
    }

    #[test]
    fn codex_reader_verifies_the_opened_representation_and_plain_precedence() {
        let directory = TempDir::new().unwrap();
        let plain = directory.path().join("rollout.jsonl");
        let compressed = plain.with_extension("jsonl.zst");
        let contents = compressed_codex_record("resp_resume", 1_000);
        fs::write(
            &compressed,
            zstd::stream::encode_all(contents.as_bytes(), 3).unwrap(),
        )
        .unwrap();
        let cold = open_session_reader(&plain, Provider::Codex).unwrap();
        assert_eq!(cold.path, compressed);
        assert!(!cold.changed());
        fs::write(&plain, &contents).unwrap();
        assert!(
            cold.changed(),
            "a newly preferred plain journal invalidates the archive read"
        );

        let resumed = open_session_reader(&compressed, Provider::Codex).unwrap();
        assert_eq!(resumed.path, plain);
        assert!(!resumed.changed());
        fs::write(
            &plain,
            format!("{contents}{}", compressed_codex_record("resp_new", 2_000)),
        )
        .unwrap();
        assert!(
            resumed.changed(),
            "the opened plain journal is verified, not the requested archive"
        );
    }

    #[test]
    fn parse_claude_session_log_extracts_tokens_and_models() {
        let temp = TempDir::new().unwrap();
        let log_path = temp.path().join("claude.jsonl");
        let content = r#"{"model":"claude-3-opus","usage":{"input_tokens":100,"output_tokens":50,"cache_read_input_tokens":5,"cache_creation_input_tokens":2},"created_at":"2026-01-18T12:00:00Z"}
{"message":{"model":"claude-3-sonnet","usage":{"prompt_tokens":25,"completion_tokens":10}},"timestamp":"2026-01-18T12:05:00Z"}
malformed-line
"#;
        std::fs::write(&log_path, content).unwrap();

        let parser = ClaudeSessionParser;
        let usage = parser.parse(&log_path).unwrap();

        assert_eq!(usage.input_tokens, 125);
        assert_eq!(usage.output_tokens, 60);
        assert_eq!(usage.cache_read_tokens, 5);
        assert_eq!(usage.cache_creation_tokens, 2);
        assert!(usage.models_used.contains("claude-3-opus"));
        assert!(usage.models_used.contains("claude-3-sonnet"));
        assert_eq!(usage.message_count, 2);
        assert!(usage.started_at.is_some());
        assert!(usage.ended_at.is_some());
    }

    #[test]
    fn claude_attributes_each_response_to_its_own_context_and_stops_at_invalid_records() {
        let temp = TempDir::new().unwrap();
        let log_path = temp.path().join("changing-project.jsonl");
        let receipt = |session, id, minute| {
            serde_json::json!({
                "sessionId": session,
                "timestamp": format!("2026-11-20T10:{minute:02}:00Z"),
                "message": {"id": id, "model": "claude-sonnet-4-6",
                    "usage": {"input_tokens": 100, "output_tokens": 10}}
            })
        };
        let lines = [
            serde_json::json!({"sessionId": "main", "cwd": "/work/alpha"}).to_string(),
            receipt("main", "a", 0).to_string(),
            serde_json::json!({"sessionId": "other", "cwd": "/work/other"}).to_string(),
            receipt("main", "a2", 1).to_string(),
            serde_json::json!({"sessionId": "main", "cwd": "/work/beta"}).to_string(),
            receipt("main", "b", 2).to_string(),
            "{truncated-context".into(),
            receipt("main", "unknown", 3).to_string(),
            serde_json::json!({"sessionId": "main", "cwd": "/work/gamma"}).to_string(),
            receipt("main", "c", 4).to_string(),
        ];
        fs::write(&log_path, lines.join("\n")).unwrap();
        let parsed = parse_session_logs(&log_path, Provider::Claude).unwrap();
        assert_eq!(parsed.malformed_lines, 1);
        let main = parsed
            .sessions
            .iter()
            .find(|row| row.session_id == "main")
            .unwrap();
        assert_eq!(main.responses.len(), 5);
        assert!(main.project_path.is_none());
        assert_eq!(main.project_attribution(), "partial");
        assert_eq!(
            main.responses[0].project,
            ResponseProject::Known("/work/alpha".into())
        );
        assert_eq!(main.responses[1].project, main.responses[0].project);
        assert_eq!(
            main.responses[2].project,
            ResponseProject::Known("/work/beta".into())
        );
        assert_eq!(main.responses[3].project, ResponseProject::Unknown);
        assert_eq!(
            main.responses[4].project,
            ResponseProject::Known("/work/gamma".into())
        );
        let projects = main.project_usages();
        assert_eq!(projects.len(), 4);
        assert_eq!(
            projects.values().map(|row| row.input_tokens).sum::<i64>(),
            main.input_tokens
        );
        let alpha = &projects[&ResponseProject::Known("/work/alpha".into())];
        assert_eq!(alpha.responses.len(), 2);
        assert_eq!(
            (alpha.ended_at.unwrap() - alpha.started_at.unwrap()).num_minutes(),
            1
        );
        assert_eq!(
            alpha.project_path.as_deref(),
            Some(Path::new("/work/alpha"))
        );
    }

    #[test]
    fn codex_pending_usage_keeps_its_original_project_when_legacy_counters_arrive_later() {
        let mut parser = CodexUsageParser::new("session".into());
        parser.parse(&serde_json::json!({"type": "session_meta",
            "payload": {"id": "session", "cwd": "/work/alpha"}}));
        let mut responses = SessionResponses::default();
        responses.extend(parser.parse(&serde_json::json!({
            "timestamp": "2026-11-20T10:00:00Z", "type": "token_usage_record",
            "payload": {"thread_id": "session", "response_id": "native", "model": "gpt-4o",
                "usage": {"input_tokens": 100, "output_tokens": 10},
                "thread_token_usage": {"input_tokens": 100, "output_tokens": 10}}
        })));
        parser
            .parse(&serde_json::json!({"type": "turn_context", "payload": {"cwd": "/work/beta"}}));
        let summary = |second, input, output| {
            serde_json::json!({
                "timestamp": format!("2026-11-20T10:00:{second:02}Z"), "type": "event_msg",
                "payload": {"type": "token_count", "info": {
                    "total_token_usage": {"input_tokens": input, "output_tokens": output},
                    "last_token_usage": {"input_tokens": 100, "output_tokens": 10}}}
            })
        };
        responses.extend(parser.parse(&summary(1, 100, 10)));
        responses.extend(parser.parse(&summary(2, 200, 20)));
        let responses = responses.into_records();
        assert_eq!(responses.len(), 2);
        assert_eq!(
            responses[0].project,
            ResponseProject::Known("/work/alpha".into())
        );
        assert_eq!(responses[0].dedup_aliases.len(), 1);
        assert_eq!(
            responses[1].project,
            ResponseProject::Known("/work/beta".into())
        );

        parser.parse(&serde_json::json!({"type": "session_meta", "payload": {"id": "other"}}));
        let other = parser
            .parse(&serde_json::json!({
                "type": "token_usage_record", "payload": {"thread_id": "other",
                    "response_id": "other", "model": "gpt-4o",
                    "usage": {"input_tokens": 10, "output_tokens": 1}}
            }))
            .unwrap();
        assert_eq!(other.project, ResponseProject::Unknown);
    }

    #[test]
    fn replay_project_evidence_is_order_independent_and_conflicts_cannot_be_erased() {
        let receipt = |input, project| SessionResponse {
            timestamp: DateTime::from_timestamp(1_800_000_000, 0),
            model: "known".into(),
            tokens: ResponseTokens {
                input,
                ..ResponseTokens::default()
            },
            project,
            dedup_key: Some("same-response".into()),
            dedup_aliases: Vec::new(),
        };
        let records = [
            receipt(10, ResponseProject::Known("/work/alpha".into())),
            receipt(500, ResponseProject::Unknown),
            receipt(150, ResponseProject::Known("/work/beta".into())),
        ];
        let mut known = SessionResponses::default();
        known.extend([records[1].clone(), records[0].clone()]);
        let known = known.into_records();
        assert_eq!(known[0].tokens.input, 500);
        assert_eq!(known[0].project, records[0].project);
        for order in [
            [0, 1, 2],
            [0, 2, 1],
            [1, 0, 2],
            [1, 2, 0],
            [2, 0, 1],
            [2, 1, 0],
        ] {
            let mut stream = SessionResponses::default();
            stream.extend(order.map(|index| records[index].clone()));
            stream.extend([receipt(900, ResponseProject::Known("/work/alpha".into()))]);
            let responses = stream.into_records();
            assert_eq!(responses.len(), 1);
            assert_eq!(responses[0].tokens.input, 900);
            assert_eq!(responses[0].project, ResponseProject::Ambiguous);
            let restored: SessionResponse =
                serde_json::from_str(&serde_json::to_string(&responses[0]).unwrap()).unwrap();
            assert_eq!(restored.project, ResponseProject::Ambiguous);
        }
    }

    #[test]
    fn parse_codex_session_log_extracts_tokens() {
        let temp = TempDir::new().unwrap();
        let log_path = temp.path().join("codex.jsonl");
        let content = r#"{"timestamp":"2026-01-18T10:30:00Z","type":"message","payload":{"usage":{"input_tokens":120,"output_tokens":30},"model":"gpt-4.1"}}
{"timestamp":1768782000,"type":"response","usage":{"prompt_tokens":10,"completion_tokens":5,"cache_read_tokens":2}}
"#;
        std::fs::write(&log_path, content).unwrap();

        let parser = CodexSessionParser;
        let usage = parser.parse(&log_path).unwrap();

        assert_eq!(usage.input_tokens, 130);
        assert_eq!(usage.output_tokens, 35);
        assert_eq!(usage.cache_read_tokens, 2);
        assert!(usage.models_used.contains("gpt-4.1"));
        assert_eq!(usage.message_count, 2);
    }

    #[test]
    fn parse_session_log_handles_empty_file() {
        let temp = TempDir::new().unwrap();
        let log_path = temp.path().join("empty.jsonl");
        std::fs::write(&log_path, "\n\n").unwrap();

        let parser = CodexSessionParser;
        let usage = parser.parse(&log_path).unwrap();

        assert_eq!(usage.message_count, 0);
        assert_eq!(usage.input_tokens, 0);
    }

    fn usage_record(provider: Provider, id: &str, tokens: &Value) -> Value {
        match provider {
            Provider::Claude => serde_json::json!({
                "type": "assistant", "sessionId": "session", "requestId": id,
                "timestamp": "2026-11-20T10:00:00Z",
                "message": {"id": id, "model": "claude-sonnet-4-6", "usage": tokens}
            }),
            Provider::Codex => serde_json::json!({
                "type": "response.completed", "timestamp": "2026-11-20T10:00:00Z",
                "response": {"id": id, "object": "response", "model": "gpt-4o", "usage": tokens}
            }),
            _ => unreachable!(),
        }
    }

    #[test]
    fn claude_request_metadata_does_not_multiply_unique_messages() {
        let directory = TempDir::new().unwrap();
        let mut partial = usage_record(
            Provider::Claude,
            "msg_replayed",
            &serde_json::json!({"input_tokens": 1000, "output_tokens": 0}),
        );
        partial["requestId"] = serde_json::json!("req_shared");
        partial["message"]["model"] = serde_json::json!("unknown");
        let mut complete = partial.clone();
        complete.as_object_mut().unwrap().remove("requestId");
        complete["timestamp"] = serde_json::json!("2026-11-20T10:01:00Z");
        complete["message"]["model"] = serde_json::json!("claude-sonnet-4-6");
        complete["message"]["usage"]["output_tokens"] = serde_json::json!(200);
        let mut replay = complete.clone();
        replay["requestId"] = serde_json::json!("req_enriched");
        replay["timestamp"] = serde_json::json!("2026-11-21T10:00:00Z");
        let mut separate = complete.clone();
        separate["message"]["id"] = serde_json::json!("msg_separate");
        separate["requestId"] = serde_json::json!("req_shared");
        separate["message"]["usage"]["input_tokens"] = serde_json::json!(500);
        separate["message"]["usage"]["output_tokens"] = serde_json::json!(100);
        let records = [partial, complete, replay, separate];
        for order in [[0, 1, 2, 3], [3, 2, 1, 0], [2, 0, 3, 1]] {
            for (file, index) in order.into_iter().enumerate() {
                fs::write(
                    directory.path().join(format!("{file}.jsonl")),
                    records[index].to_string(),
                )
                .unwrap();
            }
            let observed = scan_directories(Provider::Claude, &[directory.path().to_path_buf()]);
            assert!(observed.issues.is_empty(), "{:?}", observed.issues);
            assert_eq!(observed.responses.len(), 2);
            assert_eq!(
                observed
                    .responses
                    .iter()
                    .map(|r| r.tokens.input)
                    .sum::<i64>(),
                1500
            );
            assert_eq!(
                observed
                    .responses
                    .iter()
                    .map(|r| r.tokens.output)
                    .sum::<i64>(),
                300
            );
            let replayed = observed
                .responses
                .iter()
                .find(|response| response.tokens.input == 1000)
                .unwrap();
            assert_eq!(replayed.model, "claude-sonnet-4-6");
            assert_eq!(
                replayed.timestamp,
                Some("2026-11-20T10:00:00Z".parse().unwrap())
            );
            let cost: f64 = observed
                .responses
                .iter()
                .map(|response| {
                    crate::core::pricing::PricingTable::current()
                        .response_cost_at(&response.model, &response.tokens, response.timestamp)
                        .unwrap()
                })
                .sum();
            assert!((cost - 0.009).abs() < 1e-12);
        }
    }

    #[test]
    fn claude_archived_tuple_keys_preserve_escaped_message_identity() {
        let messages = [
            "msg_first",
            "msg_second",
            "message\", \"looks-like-a-request",
            "message\\",
            "message\n\0\u{85}",
            "message-\u{03bb}",
        ];
        let mut canonical = BTreeSet::new();
        for message in messages {
            for request in ["", "request\", \"not-an-id", "request\\\n\0"] {
                let archived = format!("claude:{:?}", (message, request));
                let key = canonical_claude_archive_key(&archived).unwrap();
                assert_eq!(key, format!("claude:message:{message:?}"));
                canonical.insert(key);
            }
        }
        assert_eq!(canonical.len(), messages.len());
        for invalid in [
            r#"codex:("msg_first", "request")"#,
            r#"claude:message:"msg_first""#,
            r#"claude:("", "request")"#,
            r#"claude:("msg_first")"#,
            r#"claude:("msg_first", request)"#,
            r#"claude:("msg_first", "request", "extra")"#,
            r#"claude:("msg_first", "request")trailing"#,
        ] {
            assert!(canonical_claude_archive_key(invalid).is_none(), "{invalid}");
        }
    }

    #[test]
    fn claude_request_metadata_cannot_split_missing_usage_diagnostics() {
        let directory = TempDir::new().unwrap();
        let incomplete = usage_record(
            Provider::Claude,
            "msg_pending",
            &serde_json::json!({"input_tokens": 1000}),
        );
        let mut complete = incomplete.clone();
        complete.as_object_mut().unwrap().remove("requestId");
        complete["message"]["usage"]["output_tokens"] = serde_json::json!(200);
        for (first, second) in [(&incomplete, &complete), (&complete, &incomplete)] {
            fs::write(directory.path().join("a.jsonl"), first.to_string()).unwrap();
            fs::write(directory.path().join("z.jsonl"), second.to_string()).unwrap();
            let observed = scan_directories(Provider::Claude, &[directory.path().to_path_buf()]);
            assert_eq!(observed.responses.len(), 1);
            assert!(observed.issues.is_empty(), "{:?}", observed.issues);
        }
        let mut completed_failure = incomplete;
        completed_failure["message"]["stop_reason"] = serde_json::json!("end_turn");
        fs::write(
            directory.path().join("a.jsonl"),
            completed_failure.to_string(),
        )
        .unwrap();
        fs::write(directory.path().join("z.jsonl"), complete.to_string()).unwrap();
        let observed = scan_directories(Provider::Claude, &[directory.path().to_path_buf()]);
        assert_eq!(observed.responses.len(), 1);
        assert_eq!(
            observed.issues.len(),
            1,
            "damaged completed receipts stay incomplete"
        );
    }

    #[test]
    fn claude_archive_aliases_clear_only_currently_confirmed_pending_receipts() {
        let complete = usage_record(
            Provider::Claude,
            "msg_confirmed",
            &serde_json::json!({"input_tokens": 1000, "output_tokens": 200}),
        );
        let response = claude_response(&complete).unwrap().unwrap();
        let current_key = response.dedup_key.clone().unwrap();
        let mut old = response.clone();
        old.dedup_key = Some(r#"claude:("msg_confirmed", "old-request")"#.into());
        old.dedup_aliases.clear();
        old.tokens.output = 0;
        let sessions = merge_session_usages(vec![SessionUsage {
            session_id: "resumed".into(),
            responses: vec![old.clone(), response],
            ..SessionUsage::default()
        }]);
        let reason = "have no recorded token usage";
        let pending =
            |key: &str| format!("{PENDING_USAGE_PREFIX}{} {reason}", usage_fingerprint(key));
        let original = vec![
            pending(old.dedup_key.as_deref().unwrap()),
            pending(r#"claude:("msg_unobserved", "old-request")"#),
            format!("1 usage record(s) {reason}; totals are incomplete"),
        ];
        for observed_current in [false, true] {
            let mut confirmed = HashSet::new();
            if observed_current {
                confirmed.insert(current_key.clone());
            }
            confirm_reconciled_aliases(&sessions, &mut confirmed);
            let mut issues = original.clone();
            resolve_pending_usage(&mut issues, &confirmed);
            let count = if observed_current { 2 } else { 3 };
            assert_eq!(
                issues,
                [format!(
                    "{count} usage record(s) {reason}; totals are incomplete"
                )]
            );
        }
    }

    fn invalid_common_usage() -> Vec<Value> {
        vec![
            serde_json::json!({"input_tokens": "secret-not-a-count", "output_tokens": 100}),
            serde_json::json!({"input_tokens": -1, "output_tokens": 100}),
            serde_json::json!({"input_tokens": u64::MAX, "output_tokens": 100}),
            serde_json::json!({"input_tokens": i64::MAX, "output_tokens": 100}),
            serde_json::json!({"input_tokens": 1000}),
            serde_json::json!({"output_tokens": 100}),
            serde_json::json!({"input_tokens": 1000, "output_tokens": null}),
            serde_json::json!({"input_tokens": 1000, "output_tokens": 1.5}),
            serde_json::json!({"input_tokens": 1000, "prompt_tokens": 2000, "output_tokens": 100}),
            serde_json::json!({"input_tokens": 1000, "output_tokens": 100, "cache_read_tokens": -1}),
            serde_json::json!({"input_tokens": 1000, "output_tokens": 100, "cache_creation": "secret"}),
            serde_json::json!({"input_tokens": 1000, "output_tokens": 100,
                "cache_creation_input_tokens": 10, "cache_creation": {"ephemeral_1h_input_tokens": 20}}),
            serde_json::json!({"input_tokens": 1000, "output_tokens": 100, "reasoning_output_tokens": 101}),
            serde_json::json!({"input_tokens": 1000, "output_tokens": 100,
                "output_tokens_details": {"reasoning_tokens": -1}}),
            serde_json::json!([1000, 100]),
            Value::Null,
        ]
    }

    #[test]
    fn invalid_usage_is_omitted_with_diagnostics_while_valid_responses_survive() {
        for provider in [Provider::Claude, Provider::Codex] {
            let directory = TempDir::new().unwrap();
            let valid = usage_record(
                provider,
                "valid",
                &serde_json::json!({"input_tokens": 1000, "output_tokens": 100}),
            );
            for tokens in invalid_common_usage() {
                let invalid = usage_record(provider, "secret-response-id", &tokens);
                std::fs::write(
                    directory.path().join("usage.jsonl"),
                    format!("{valid}\n{invalid}\n{valid}\n"),
                )
                .unwrap();
                let scan = scan_directories(provider, &[directory.path().to_path_buf()]);
                assert_eq!(scan.responses.len(), 1, "{provider:?}: {invalid}");
                assert_eq!(scan.responses[0].tokens.input, 1000);
                assert_eq!(scan.responses[0].tokens.output, 100);
                assert_eq!(scan.issues.len(), 1, "{provider:?}: {invalid}");
                assert!(scan.issues[0].contains("totals are incomplete"));
                assert!(!scan.issues[0].contains("secret"));
            }
        }
    }

    #[test]
    fn complete_replays_resolve_missing_usage_across_files_in_any_order() {
        for provider in [Provider::Claude, Provider::Codex] {
            for reversed in [false, true] {
                let directory = TempDir::new().unwrap();
                let mut incomplete = usage_record(
                    provider,
                    "streamed",
                    &serde_json::json!({"input_tokens": 1000}),
                );
                if provider == Provider::Codex {
                    incomplete["type"] = serde_json::json!("response.in_progress");
                }
                let complete = usage_record(
                    provider,
                    "streamed",
                    &serde_json::json!({"input_tokens": 1000, "output_tokens": 100}),
                );
                let records = if reversed {
                    [complete, incomplete]
                } else {
                    [incomplete, complete]
                };
                for (name, record) in ["a.jsonl", "z.jsonl"].into_iter().zip(records) {
                    std::fs::write(directory.path().join(name), record.to_string()).unwrap();
                }
                let scan = scan_directories(provider, &[directory.path().to_path_buf()]);
                assert!(scan.issues.is_empty(), "{provider:?}: {:?}", scan.issues);
                assert_eq!(scan.responses.len(), 1);
                assert_eq!(scan.responses[0].tokens.total_tokens(), 1100);
            }
        }
    }

    #[test]
    fn earlier_partial_counters_never_hide_damaged_completed_usage() {
        for provider in [Provider::Claude, Provider::Codex] {
            for broken in [
                serde_json::json!({"input_tokens": 1000, "output_tokens": "damaged"}),
                serde_json::json!({"input_tokens": 1000}),
            ] {
                for reversed in [false, true] {
                    let directory = TempDir::new().unwrap();
                    let mut partial = usage_record(
                        provider,
                        "same",
                        &serde_json::json!({
                            "input_tokens": 1000, "output_tokens": 0
                        }),
                    );
                    let mut completed = usage_record(provider, "same", &broken);
                    if provider == Provider::Claude {
                        partial["message"]["stop_reason"] = Value::Null;
                        completed["message"]["stop_reason"] = serde_json::json!("end_turn");
                    } else {
                        partial["type"] = serde_json::json!("response.in_progress");
                    }
                    let records = if reversed {
                        [completed, partial]
                    } else {
                        [partial, completed]
                    };
                    for (name, record) in ["a.jsonl", "z.jsonl"].into_iter().zip(records) {
                        std::fs::write(directory.path().join(name), record.to_string()).unwrap();
                    }
                    let scan = scan_directories(provider, &[directory.path().to_path_buf()]);
                    assert_eq!(scan.responses.len(), 1);
                    assert_eq!(scan.responses[0].tokens.input, 1000);
                    assert_eq!(scan.issues.len(), 1, "{provider:?}, reversed: {reversed}");
                }
            }
        }
    }

    #[test]
    fn corrupt_usage_is_not_repaired_by_a_well_shaped_legacy_observation() {
        for provider in [Provider::Claude, Provider::Codex] {
            let directory = TempDir::new().unwrap();
            let mut good = usage_record(
                provider,
                "same",
                &serde_json::json!({
                    "input_tokens": 1000, "output_tokens": 0
                }),
            );
            let mut bad = usage_record(
                provider,
                "same",
                &serde_json::json!({
                    "input_tokens": 1000, "output_tokens": -1
                }),
            );
            if provider == Provider::Codex {
                good["type"] = serde_json::json!("response");
                bad["type"] = serde_json::json!("response");
            }
            std::fs::write(
                directory.path().join("usage.jsonl"),
                format!("{good}\n{bad}\n{good}\n"),
            )
            .unwrap();
            let scan = scan_directories(provider, &[directory.path().to_path_buf()]);
            assert_eq!(scan.responses.len(), 1);
            assert_eq!(scan.issues.len(), 1);
        }
    }

    #[test]
    fn anonymous_codex_completion_requires_usage_but_ordinary_messages_do_not() {
        let directory = TempDir::new().unwrap();
        let records = [
            serde_json::json!({"type": "response.completed"}),
            serde_json::json!({"type": "response.completed", "response": {"model": "gpt-4o"}}),
            serde_json::json!({"payload": {"response": {"object": "response", "status": "completed"}}}),
            serde_json::json!({"type": "response", "payload": {"text": "legacy message"}}),
            serde_json::json!({"type": "response.created", "response": {"status": "in_progress"}}),
        ];
        std::fs::write(
            directory.path().join("usage.jsonl"),
            records.map(|record| record.to_string()).join("\n"),
        )
        .unwrap();
        let scan = scan_directories(Provider::Codex, &[directory.path().to_path_buf()]);
        assert!(scan.responses.is_empty());
        assert_eq!(scan.issues.len(), 1);
        assert!(scan.issues[0].starts_with("3 usage record(s)"));
    }

    #[test]
    fn zero_usage_and_absent_optional_details_are_complete_observations() {
        for provider in [Provider::Claude, Provider::Codex] {
            let directory = TempDir::new().unwrap();
            let records = [
                usage_record(
                    provider,
                    "zero",
                    &serde_json::json!({"input_tokens": 0, "output_tokens": 0}),
                ),
                usage_record(
                    provider,
                    "aliases",
                    &serde_json::json!({"prompt_tokens": 10, "completion_tokens": 2,
                    "cache_creation": null, "input_tokens_details": null, "output_tokens_details": null}),
                ),
                serde_json::json!({"type": "user", "message": {"content": "text"}}),
                serde_json::json!({"type": "assistant", "message": {"model": "<synthetic>", "content": []}}),
                serde_json::json!({"type": "event_msg", "payload": {"type": "token_count", "info": null, "rate_limits": {}}}),
            ];
            std::fs::write(
                directory.path().join("usage.jsonl"),
                records.map(|record| record.to_string()).join("\n"),
            )
            .unwrap();
            let scan = scan_directories(provider, &[directory.path().to_path_buf()]);
            assert!(scan.issues.is_empty(), "{provider:?}: {:?}", scan.issues);
            assert_eq!(scan.responses.len(), 2);
            assert_eq!(
                scan.responses
                    .iter()
                    .map(|response| response.tokens.total_tokens())
                    .sum::<i64>(),
                12
            );
        }
    }

    #[test]
    fn codex_rejects_impossible_cache_details_in_native_and_direct_records() {
        for usage in [
            serde_json::json!({"input_tokens": 1000, "output_tokens": 100, "cached_input_tokens": 1001}),
            serde_json::json!({"input_tokens": 1000, "output_tokens": 100, "cached_input_tokens": 500, "cache_write_input_tokens": 501}),
            serde_json::json!({"input_tokens": 1000, "output_tokens": 100, "cached_input_tokens": "secret"}),
        ] {
            let mut parser = CodexUsageParser::new("session".into());
            let native = serde_json::json!({"type": "token_usage_record", "payload": {
                "thread_id": "session", "response_id": "native", "model": "gpt-4o", "usage": usage
            }});
            assert!(parser.parse(&native).is_none());
            assert!(
                parser
                    .parse(&usage_record(Provider::Codex, "direct", &usage))
                    .is_none()
            );
            let issues = parser.diagnostics.into_issues();
            assert_eq!(issues.len(), 1);
            assert!(issues[0].starts_with("2 usage record(s)"));
        }
        for details in [
            serde_json::json!({"cached_tokens": 1001}),
            serde_json::json!({"cached_tokens": -1}),
            serde_json::json!(false),
        ] {
            let mut parser = CodexUsageParser::new("session".into());
            let direct = usage_record(
                Provider::Codex,
                "direct",
                &serde_json::json!({
                    "input_tokens": 1000, "output_tokens": 100, "input_tokens_details": details
                }),
            );
            assert!(parser.parse(&direct).is_none());
            assert_eq!(parser.diagnostics.into_issues().len(), 1);
        }
    }

    #[test]
    fn codex_invalid_summary_does_not_update_cumulative_baseline() {
        let mut parser = CodexUsageParser::new("session".into());
        let summary = |total, last| {
            serde_json::json!({"type": "event_msg", "payload": {
                "type": "token_count", "info": {"total_token_usage": total, "last_token_usage": last}
            }})
        };
        let first = serde_json::json!({"input_tokens": 100, "output_tokens": 20});
        assert_eq!(
            parser
                .parse(&summary(first, Value::Null))
                .unwrap()
                .tokens
                .total_tokens(),
            120
        );
        let broken = serde_json::json!({"input_tokens": 250, "output_tokens": -1});
        assert!(parser.parse(&summary(broken, Value::Null)).is_none());
        let next = serde_json::json!({"input_tokens": 300, "output_tokens": 50});
        assert_eq!(
            parser
                .parse(&summary(next, Value::Null))
                .unwrap()
                .tokens
                .total_tokens(),
            230
        );
        let last = serde_json::json!({"input_tokens": 10, "output_tokens": 2});
        assert_eq!(
            parser
                .parse(&summary(Value::Null, last))
                .unwrap()
                .tokens
                .total_tokens(),
            12
        );
        assert_eq!(parser.diagnostics.into_issues().len(), 1);
    }

    #[test]
    fn codex_invalid_record_breaks_pending_summary_pairing() {
        let mut parser = CodexUsageParser::new("session".into());
        let mut responses = SessionResponses::default();
        let native = |id, tokens| {
            serde_json::json!({"type": "token_usage_record", "payload": {
                "response_id": id, "model": "gpt-4o", "usage": tokens
            }})
        };
        let valid = serde_json::json!({"input_tokens": 100, "output_tokens": 20});
        responses.extend(parser.parse(&native("first", valid.clone())));
        assert!(parser.parse(&native("broken", Value::Null)).is_none());
        responses.extend(
            parser.parse(&serde_json::json!({"type": "event_msg", "payload": {
                "type": "token_count", "info": {"last_token_usage": valid}
            }})),
        );
        assert_eq!(responses.into_records().len(), 2);
        assert_eq!(parser.diagnostics.into_issues().len(), 1);
    }

    #[test]
    fn unidentified_usage_errors_cannot_be_repaired_by_an_empty_response_id() {
        for provider in [Provider::Claude, Provider::Codex] {
            let directory = TempDir::new().unwrap();
            let invalid = usage_record(provider, "", &serde_json::json!({"input_tokens": 1000}));
            let valid = usage_record(
                provider,
                "",
                &serde_json::json!({"input_tokens": 1000, "output_tokens": 100}),
            );
            std::fs::write(
                directory.path().join("usage.jsonl"),
                format!("{invalid}\n{valid}\n"),
            )
            .unwrap();
            let scan = scan_directories(provider, &[directory.path().to_path_buf()]);
            assert_eq!(scan.responses.len(), 1);
            assert_eq!(scan.issues.len(), 1);
        }
    }

    #[test]
    fn usage_diagnostics_group_repeated_unidentified_errors_without_raw_records() {
        let mut diagnostics = UsageDiagnostics::default();
        for _ in 0..100 {
            diagnostics.invalid(
                None,
                "are missing required input or output token counts",
                true,
            );
        }
        let issues = diagnostics.into_issues();
        assert_eq!(issues.len(), 1);
        assert!(issues[0].starts_with("100 usage record(s)"));
    }

    #[test]
    fn codex_cumulative_resets_and_replayed_lines_do_not_inflate_usage() {
        let mut parser = CodexUsageParser::new("session".to_string());
        let event = |timestamp, input, output, last_input, last_output| {
            serde_json::json!({
                "timestamp": timestamp,
                "type": "event_msg",
                "payload": {
                    "type": "token_count",
                    "info": {
                        "total_token_usage": {"input_tokens": input, "output_tokens": output},
                        "last_token_usage": {"input_tokens": last_input, "output_tokens": last_output}
                    }
                }
            })
        };
        let initial = event("2026-11-20T10:00:00Z", 10_000, 2_000, 100, 20);
        assert_eq!(parser.parse(&initial).unwrap().tokens.total_tokens(), 120);
        assert!(parser.parse(&initial).is_none());
        assert!(
            parser
                .parse(&event("2026-11-20T10:00:01Z", 10_000, 2_000, 100, 20))
                .is_none()
        );
        let delta = parser
            .parse(&event("2026-11-20T10:01:00Z", 10_500, 2_050, 500, 50))
            .unwrap();
        assert_eq!(delta.tokens.total_tokens(), 550);
        let reset = parser
            .parse(&event("2026-11-20T10:02:00Z", 400, 50, 200, 25))
            .unwrap();
        assert_eq!(reset.tokens.total_tokens(), 225);
        let next = parser
            .parse(&event("2026-11-20T10:03:00Z", 500, 75, 100, 25))
            .unwrap();
        assert_eq!(next.tokens.total_tokens(), 125);
    }

    #[test]
    fn codex_normalizes_cache_and_reasoning_and_merges_copied_sessions() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("rollout.jsonl");
        let copy = temp.path().join("renamed-copy.jsonl");
        let fixture = include_str!("../../tests/fixtures/cost/codex/token_usage.jsonl");
        std::fs::write(&path, fixture).unwrap();
        std::fs::write(&copy, fixture).unwrap();
        let usage = CodexSessionParser.parse(&path).unwrap();
        assert_eq!(usage.responses.len(), 3);
        assert_eq!(usage.input_tokens, 2_100);
        assert_eq!(usage.cache_read_tokens, 700);
        assert_eq!(usage.output_tokens, 550);
        assert_eq!(usage.responses[1].model, "gpt-4o-mini");
        assert_eq!(usage.responses[1].tokens.total_tokens(), 1_300);

        let mut sessions = CodexSessionParser.parse_sessions(&path).unwrap();
        sessions.extend(CodexSessionParser.parse_sessions(&copy).unwrap());
        let sessions = merge_session_usages(sessions);
        assert_eq!(sessions.len(), 2);
        assert_eq!(sessions[0].session_id, "session-a");
        assert_eq!(sessions[1].session_id, "session-b");
        assert_eq!(sessions.iter().map(|s| s.input_tokens).sum::<i64>(), 2_100);
        assert_eq!(sessions.iter().map(|s| s.output_tokens).sum::<i64>(), 550);
    }

    #[test]
    fn codex_response_records_bridge_partial_copies_in_every_discovery_order() {
        let temp = TempDir::new().unwrap();
        let fixture = include_str!("../../tests/fixtures/cost/codex/response_records.jsonl");
        let lines: Vec<_> = fixture
            .lines()
            .map(|line| (line, serde_json::from_str::<Value>(line).unwrap()))
            .collect();
        let record_only = lines
            .iter()
            .filter(|(_, value)| value["type"] == "token_usage_record")
            .map(|(line, _)| *line)
            .collect::<Vec<_>>()
            .join("\n");
        let summary_only = lines
            .iter()
            .filter(|(_, value)| value["type"] != "token_usage_record")
            .map(|(line, _)| *line)
            .collect::<Vec<_>>()
            .join("\n");
        let paths =
            ["full.jsonl", "records.jsonl", "summaries.jsonl"].map(|name| temp.path().join(name));
        for (path, contents) in paths.iter().zip([fixture, &record_only, &summary_only]) {
            std::fs::write(path, contents).unwrap();
        }
        let native = CodexSessionParser.parse_sessions(&paths[1]).unwrap();
        assert_eq!(native.len(), 1);
        assert_eq!(
            native[0].session_id, "modern",
            "use thread_id without a header"
        );

        for order in [
            [0, 1, 2],
            [0, 2, 1],
            [1, 0, 2],
            [1, 2, 0],
            [2, 0, 1],
            [2, 1, 0],
        ] {
            let usages = order
                .into_iter()
                .flat_map(|index| CodexSessionParser.parse_sessions(&paths[index]).unwrap())
                .collect();
            let mut sessions = merge_session_usages(usages);
            assert_eq!(sessions.len(), 1);
            let session = &mut sessions[0];
            assert_eq!(
                session.responses.len(),
                4,
                "keep legacy-only usage before and after upgrade"
            );
            assert_eq!(session.project_path, Some(PathBuf::from("/work/app")));
            assert_eq!(session.input_tokens, 1_900);
            assert_eq!(session.output_tokens, 480);
            assert_eq!(session.cache_read_tokens, 900);
            let cost = crate::core::pricing::SessionCostCalculator::new().calculate(session);
            assert!((cost.total_usd - 0.006_915).abs() < 1e-12);

            let first = session
                .responses
                .iter()
                .find(|r| r.dedup_key.as_deref() == Some("codex:response:response-one"))
                .unwrap();
            assert_eq!(
                first.model, "gpt-4o",
                "actual model wins over stale summary context"
            );
            assert_eq!(
                first.timestamp.unwrap().to_rfc3339(),
                "2026-11-19T23:59:59+00:00"
            );
            assert_eq!(first.dedup_aliases.len(), 1);

            session.retain_response_period(Some("2026-11-20T00:00:00Z".parse().unwrap()), None);
            assert_eq!(
                session.responses.len(),
                2,
                "a delayed summary cannot move yesterday's response into today"
            );
            assert_eq!(session.input_tokens, 900);
            assert_eq!(session.output_tokens, 230);
            let cost = crate::core::pricing::SessionCostCalculator::new().calculate(session);
            assert!((cost.total_usd - 0.001_29).abs() < 1e-12);
        }
    }

    #[test]
    fn codex_matching_summary_consumes_only_its_pending_response() {
        let mut parser = CodexUsageParser::new("session".into());
        let mut responses = SessionResponses::default();
        let record = serde_json::json!({
            "timestamp": "2026-11-20T10:00:00Z", "type": "token_usage_record",
            "payload": {"response_id": "arbitrary-response-id", "model": "gpt-4o",
                "usage": {"input_tokens": 100, "output_tokens": 20}}
        });
        let summary = |timestamp, total_input, total_output| {
            serde_json::json!({
                "timestamp": timestamp, "type": "event_msg", "payload": {
                    "type": "token_count", "info": {
                        "total_token_usage": {"input_tokens": total_input, "output_tokens": total_output},
                        "last_token_usage": {"input_tokens": 100, "output_tokens": 20}
                    }
                }
            })
        };
        responses.extend(parser.parse(&record));
        responses.extend(parser.parse(&summary("2026-11-20T10:00:01Z", 100, 20)));
        responses.extend(parser.parse(&summary("2026-11-20T10:01:00Z", 200, 40)));
        let records = responses.into_records();
        assert_eq!(
            records.len(),
            2,
            "equal-sized later legacy usage is a separate response"
        );
        assert_eq!(
            records.iter().map(|r| r.tokens.total_tokens()).sum::<i64>(),
            240
        );
    }

    #[test]
    fn codex_service_tiers_come_only_from_returned_api_responses() {
        let mut parser = CodexUsageParser::new("tiers".into());
        assert!(
            parser
                .parse(&serde_json::json!({
                    "type": "turn_context", "payload": {
                        "model": "gpt-6.2-sol", "service_tier": "priority"
                    }
                }))
                .is_none()
        );
        for (tier, expected) in [
            (Value::Null, None),
            (
                serde_json::json!("default"),
                Some(OpenAiServiceTier::Standard),
            ),
            (serde_json::json!("auto"), Some(OpenAiServiceTier::Auto)),
            (serde_json::json!("scale"), Some(OpenAiServiceTier::Scale)),
            (
                serde_json::json!("standard"),
                Some(OpenAiServiceTier::Other),
            ),
            (
                serde_json::json!("priority"),
                Some(OpenAiServiceTier::Priority),
            ),
            (serde_json::json!("flex"), Some(OpenAiServiceTier::Flex)),
            (serde_json::json!("fast"), Some(OpenAiServiceTier::Fast)),
            (
                serde_json::json!("ultrafast"),
                Some(OpenAiServiceTier::Ultrafast),
            ),
            (serde_json::json!("batch"), Some(OpenAiServiceTier::Batch)),
            (
                serde_json::json!("future-tier"),
                Some(OpenAiServiceTier::Other),
            ),
            (serde_json::json!(42), Some(OpenAiServiceTier::Other)),
        ] {
            let returned = serde_json::json!({
                "type": "response.completed", "payload": {"response": {
                    "object": "response", "id": "resp_tier", "model": "gpt-6.2-sol",
                    "service_tier": tier, "usage": {"input_tokens": 1_000,
                        "output_tokens": 100, "input_tokens_details": {"cached_tokens": 400}}
                }}
            });
            let response = parser.parse(&returned).unwrap();
            assert_eq!(response.tokens.service_tier, expected);
            assert_eq!(response.tokens.input, 600);
            assert_eq!(response.tokens.cache_read, 400);
        }
        let native = serde_json::json!({
            "type": "token_usage_record", "payload": {
                "response_id": "resp_native", "service_tier": "priority",
                "model": "gpt-6.2-sol", "usage": {"input_tokens": 1_000, "output_tokens": 100}
            }
        });
        assert_eq!(parser.parse(&native).unwrap().tokens.service_tier, None);
    }

    #[test]
    fn duplicate_receipts_merge_tier_evidence_independently_of_counter_completeness() {
        let returned = serde_json::json!({
            "type": "response.completed", "payload": {"response": {
                "object": "response", "id": "resp_shared", "model": "gpt-6.2-sol",
                "service_tier": "priority", "usage": {"input_tokens": 100, "output_tokens": 20}
            }}
        });
        let native = serde_json::json!({
            "type": "token_usage_record", "payload": {
                "response_id": "resp_shared", "model": "gpt-6.2-sol",
                "usage": {"input_tokens": 200, "output_tokens": 50}
            }
        });
        for records in [[&returned, &native], [&native, &returned]] {
            let mut parser = CodexUsageParser::new("tiers".into());
            let mut responses = SessionResponses::default();
            for record in records {
                responses.extend(parser.parse(record));
            }
            let mut merged = responses.into_records();
            assert_eq!(merged.len(), 1);
            assert_eq!(merged[0].tokens.total_tokens(), 250);
            assert_eq!(
                merged[0].tokens.service_tier,
                Some(OpenAiServiceTier::Priority)
            );
            // Disagreement must stay unknown, even when the other copy has
            // larger counters or is visited after the unsupported tier.
            let mut conflicting = merged[0].clone();
            conflicting.tokens.service_tier = Some(OpenAiServiceTier::Standard);
            conflicting.tokens.output += 1;
            merged[0].merge_observation(conflicting);
            assert_eq!(merged[0].tokens.total_tokens(), 251);
            assert_eq!(
                merged[0].tokens.service_tier,
                Some(OpenAiServiceTier::Other)
            );
        }
    }

    #[test]
    fn codex_spending_only_summaries_and_context_estimates_do_not_rebill_stale_usage() {
        let mut parser = CodexUsageParser::new("session".into());
        let mut responses = SessionResponses::default();
        let summary = |second, input, output, last_input, last_output| {
            serde_json::json!({
                "timestamp": format!("2026-11-20T10:00:{second:02}Z"), "type": "event_msg",
                "payload": {"type": "token_count", "info": {
                    "total_token_usage": {"input_tokens": input, "output_tokens": output},
                    "last_token_usage": {"input_tokens": last_input, "output_tokens": last_output}
                }}
            })
        };
        responses.extend(parser.parse(&summary(0, 100, 20, 100, 20)));
        // Two incomplete/retried responses add real spending without replacing
        // the last installed context snapshot in Codex's legacy counters.
        for (id, input, output) in [("incomplete", 50, 5), ("retry", 70, 7)] {
            responses.extend(parser.parse(&serde_json::json!({
                "timestamp": "2026-11-20T10:00:01Z", "type": "token_usage_record",
                "payload": {"response_id": id, "model": "gpt-4o",
                    "usage": {"input_tokens": input, "output_tokens": output}}
            })));
        }
        responses.extend(parser.parse(&summary(2, 220, 32, 100, 20)));
        // A genuine legacy-only response of the same size still counts.
        responses.extend(parser.parse(&summary(3, 320, 52, 100, 20)));
        let estimate = |second, total_input, total_output| {
            serde_json::json!({
                "timestamp": format!("2026-11-20T10:00:{second:02}Z"), "type": "event_msg",
                "payload": {"type": "token_count", "info": {
                    "total_token_usage": {"input_tokens": total_input, "output_tokens": total_output,
                        "total_tokens": 200_000},
                    "last_token_usage": {"input_tokens": 0, "cached_input_tokens": 0,
                        "output_tokens": 0, "total_tokens": 200_000},
                    "model_context_window": 200_000
                }}
            })
        };
        // recompute_token_usage retains spending; fill_to_context_window resets
        // billable fields. Both expose only a total_tokens context estimate.
        assert!(parser.parse(&estimate(4, 320, 52)).is_none());
        assert!(parser.parse(&estimate(5, 0, 0)).is_none());
        responses.extend(parser.parse(&summary(6, 100, 20, 100, 20)));
        let records = responses.into_records();
        assert_eq!(records.len(), 5);
        assert_eq!(
            records.iter().map(|r| r.tokens.total_tokens()).sum::<i64>(),
            492
        );
        let retry = records
            .iter()
            .find(|r| r.dedup_key.as_deref() == Some("codex:response:retry"))
            .unwrap();
        assert_eq!(retry.tokens.total_tokens(), 77);
        assert_eq!(retry.dedup_aliases.len(), 1);
    }

    #[test]
    fn codex_truncated_spending_only_fragment_requires_matching_thread_totals() {
        for (input, output, expected_responses, expected_tokens) in
            [(150, 25, 1, 55), (250, 45, 2, 175)]
        {
            let mut parser = CodexUsageParser::new("session".into());
            let mut responses = SessionResponses::default();
            responses.extend(parser.parse(&serde_json::json!({
                "timestamp": "2026-11-20T10:00:00Z", "type": "token_usage_record",
                "payload": {
                    "response_id": "partial", "model": "gpt-4o",
                    "usage": {"input_tokens": 50, "output_tokens": 5},
                    "thread_token_usage": {"input_tokens": 150, "output_tokens": 25}
                }
            })));
            responses.extend(parser.parse(&serde_json::json!({
                "timestamp": "2026-11-20T10:00:01Z", "type": "event_msg",
                "payload": {"type": "token_count", "info": {
                    "total_token_usage": {"input_tokens": input, "output_tokens": output},
                    "last_token_usage": {"input_tokens": 100, "output_tokens": 20}
                }}
            })));
            let records = responses.into_records();
            assert_eq!(records.len(), expected_responses);
            assert_eq!(
                records.iter().map(|r| r.tokens.total_tokens()).sum::<i64>(),
                expected_tokens
            );
            let native = records
                .iter()
                .find(|r| r.dedup_key.as_deref() == Some("codex:response:partial"))
                .unwrap();
            assert_eq!(
                native.dedup_aliases.len(),
                usize::from(expected_responses == 1),
                "unequal thread totals must preserve independent legacy usage"
            );
        }
    }

    #[test]
    fn streamed_usage_keeps_its_timestamp_across_partial_and_undated_replays() {
        let original = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        let later = DateTime::from_timestamp(1_800_086_400, 0).unwrap();
        let observation = |input, timestamp| SessionResponse {
            timestamp,
            model: "known".into(),
            tokens: ResponseTokens {
                input,
                ..ResponseTokens::default()
            },
            project: ResponseProject::Unknown,
            dedup_key: Some("same-response".into()),
            dedup_aliases: Vec::new(),
        };
        let records = [
            observation(10, Some(original)),
            observation(500, None),
            observation(150, Some(later)),
        ];
        for order in [
            [0, 1, 2],
            [0, 2, 1],
            [1, 0, 2],
            [1, 2, 0],
            [2, 0, 1],
            [2, 1, 0],
        ] {
            let mut stream = SessionResponses::default();
            stream.extend(order.map(|i| records[i].clone()));
            let responses = stream.into_records();
            assert_eq!(responses.len(), 1);
            assert_eq!(responses[0].tokens.input, 500);
            assert_eq!(responses[0].timestamp, Some(original));

            let sessions = merge_session_usages(
                order
                    .map(|i| SessionUsage {
                        session_id: ["partial", "complete", "copy"][i].into(),
                        responses: vec![records[i].clone()],
                        ..SessionUsage::default()
                    })
                    .into(),
            );
            assert_eq!(sessions.len(), 1);
            let session = &sessions[0];
            assert_eq!(session.session_id, "complete");
            assert_eq!(session.input_tokens, 500);
            assert_eq!(session.started_at, Some(original));
            assert_eq!(session.responses[0].timestamp, Some(original));
        }
    }

    #[test]
    fn modern_claude_sessions_choose_complete_responses_across_files() {
        let temp = TempDir::new().unwrap();
        let base = temp.path().join("claude");
        let project = base.join("projects/-work-app");
        let subagent = project.join("session/subagents/agent.jsonl");
        std::fs::create_dir_all(subagent.parent().unwrap()).unwrap();
        let line = |id, model, output, cache_write| {
            serde_json::json!({
                "type": "assistant",
                "sessionId": "shared-session",
                "cwd": "/work/app",
                "timestamp": "2026-11-20T10:00:00Z",
                "requestId": id,
                "message": {
                    "id": id, "model": model,
                    "usage": {
                        "input_tokens": 1000, "output_tokens": output,
                        "cache_creation_input_tokens": cache_write,
                        "cache_creation": {"ephemeral_1h_input_tokens": cache_write}
                    }
                }
            })
            .to_string()
        };
        std::fs::write(
            project.join("a-partial.jsonl"),
            line("m1", "claude-sonnet-4-6", 0, 0),
        )
        .unwrap();
        std::fs::write(
            project.join("z-full.jsonl"),
            line("m1", "claude-sonnet-4-6", 200, 0),
        )
        .unwrap();
        std::fs::write(&subagent, line("m2", "claude-opus-5-5", 100, 500)).unwrap();
        let finder = SessionLogFinder::with_paths(base, temp.path().join("codex"));
        let mut logs = finder.find_sessions(Provider::Claude, None, None);
        assert_eq!(logs.len(), 3);
        for _ in 0..2 {
            let usages = logs
                .iter()
                .flat_map(|log| ClaudeSessionParser.parse_sessions(&log.path).unwrap())
                .collect();
            let sessions = merge_session_usages(usages);
            assert_eq!(sessions.len(), 1);
            let usage = &sessions[0];
            assert_eq!(usage.session_id, "shared-session");
            assert_eq!(usage.responses.len(), 2);
            assert_eq!(usage.input_tokens, 2_000);
            assert_eq!(usage.output_tokens, 300);
            assert_eq!(usage.cache_creation_tokens, 500);
            assert_eq!(usage.project_path, Some(PathBuf::from("/work/app")));
            let cost = crate::core::pricing::SessionCostCalculator::new().calculate(usage);
            assert!((cost.total_usd - 0.016).abs() < 1e-12);
            assert_eq!(cost.confidence, crate::core::pricing::CostConfidence::High);
            logs.reverse();
        }
    }

    #[test]
    fn codex_gapped_copies_do_not_inflate_the_latest_response() {
        let event = |timestamp, total| {
            serde_json::json!({
                "timestamp": timestamp,
                "type": "event_msg",
                "payload": {
                    "type": "token_count",
                    "info": {
                        "total_token_usage": {"input_tokens": total, "output_tokens": 0},
                        "last_token_usage": {"input_tokens": 100, "output_tokens": 0}
                    }
                }
            })
        };
        let first = event("2026-11-20T10:00:00Z", 100);
        let middle = event("2026-11-20T10:01:00Z", 200);
        let last = event("2026-11-20T10:02:00Z", 300);
        let mut full = CodexUsageParser::new("session".to_string());
        let mut gapped = CodexUsageParser::new("session".to_string());
        let mut responses = SessionResponses::default();
        for value in [&first, &middle, &last] {
            responses.extend(full.parse(value));
        }
        for value in [&first, &last] {
            responses.extend(gapped.parse(value));
        }
        let responses = responses.into_records();
        assert_eq!(responses.len(), 3);
        assert_eq!(
            responses
                .iter()
                .map(|r| r.tokens.total_tokens())
                .sum::<i64>(),
            300
        );
    }
}
