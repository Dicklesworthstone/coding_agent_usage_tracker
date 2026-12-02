//! Session log discovery and parsing.
//!
//! Provides discovery of provider session logs and parsers for extracting
//! per-session usage totals from native JSONL journals and JSON conversations.

mod gemini;

use crate::core::pricing::ResponseTokens;
use crate::core::provider::Provider;
use crate::error::{CautError, Result};
use chrono::{DateTime, Utc};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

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
    codex_base: PathBuf,
    gemini_base: Option<PathBuf>,
}

impl SessionLogFinder {
    /// Create a new finder using default home-based paths.
    ///
    /// # Errors
    /// Returns an error if the home directory cannot be determined.
    pub fn new() -> Result<Self> {
        Ok(Self {
            claude_bases: claude_config_dirs()?,
            codex_base: codex_config_dir()?,
            gemini_base: Some(gemini_config_dir()?),
        })
    }

    /// Create a finder with explicit base paths (useful for tests).
    #[must_use]
    pub fn with_paths(claude_base: PathBuf, codex_base: PathBuf) -> Self {
        Self {
            claude_bases: vec![claude_base],
            codex_base,
            gemini_base: None,
        }
    }

    /// Create a finder with explicit roots for every supported local provider.
    #[must_use]
    pub fn with_all_paths(claude_base: PathBuf, codex_base: PathBuf, gemini_base: PathBuf) -> Self {
        Self {
            claude_bases: vec![claude_base],
            codex_base,
            gemini_base: Some(gemini_base),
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
            Provider::Codex => ["sessions", "archived_sessions"]
                .iter()
                .map(|directory| self.codex_base.join(directory))
                .collect(),
            Provider::Gemini => self
                .gemini_base
                .iter()
                .map(|base| base.join("tmp"))
                .collect(),
            _ => return (Vec::new(), Vec::new()),
        };
        let mut sessions = Vec::new();
        let mut projects = BTreeMap::new();
        let coverage = scan_directory_sessions(provider, &directories, |path, parsed| {
            if provider == Provider::Claude
                && let Some(project) = extract_claude_project_path(path)
            {
                for usage in &parsed {
                    projects
                        .entry(usage.session_id.clone())
                        .or_insert_with(|| project.clone());
                }
            }
            sessions.extend(parsed);
        });
        let mut sessions = merge_session_usages(sessions);
        for usage in &mut sessions {
            if usage.project_path.is_none() {
                usage.project_path = projects.remove(&usage.session_id);
            }
        }
        (sessions, coverage.issues)
    }

    fn find_claude_sessions(
        &self,
        since: Option<DateTime<Utc>>,
        until: Option<DateTime<Utc>>,
    ) -> Vec<SessionLogPath> {
        let mut results = Vec::new();
        for base in &self.claude_bases {
            for path in collect_jsonl_files(&base.join("projects")) {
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
        for directory in ["sessions", "archived_sessions"] {
            for path in collect_jsonl_files(&self.codex_base.join(directory)) {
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
        if let Some(base) = &self.gemini_base {
            gemini::collect_logs(&base.join("tmp"), &mut paths, &mut Vec::new());
        }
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
#[derive(Debug, Default)]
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
#[derive(Debug, Clone)]
pub struct SessionResponse {
    pub timestamp: Option<DateTime<Utc>>,
    pub model: String,
    pub tokens: ResponseTokens,
    /// Provider response identity, also used to deduplicate replayed files.
    pub dedup_key: Option<String>,
    /// Other observations proven to describe this same response. Codex writes
    /// both response-id records and legacy summaries for a completed request.
    pub dedup_aliases: Vec<String>,
}

impl SessionResponse {
    fn dedup_keys(&self) -> impl Iterator<Item = &String> {
        self.dedup_key.iter().chain(self.dedup_aliases.iter())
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
        let keys: BTreeSet<_> = self
            .dedup_keys()
            .chain(other.dedup_keys())
            .cloned()
            .collect();
        if other.preferred_to(self) {
            *self = other;
        }
        self.timestamp = timestamp;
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

    fn insert(&mut self, response: SessionResponse, position: Option<(usize, usize)>) {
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

    fn refresh_totals(&mut self) {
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
    }

    fn merge(&mut self, other: Self) {
        if let Some(start) = other.started_at {
            self.record_timestamp(start);
        }
        if let Some(end) = other.ended_at {
            self.record_timestamp(end);
        }
        if self.project_path.is_none() {
            self.project_path = other.project_path;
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
        let mut sessions = parse_session_logs(path, Provider::Claude)?.into_sessions()?;
        for usage in &mut sessions {
            if usage.project_path.is_none() {
                usage.project_path = extract_claude_project_path(path);
            }
        }
        Ok(sessions)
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
    issues: Vec<String>,
}

impl ParsedSessionLog {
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
        Ok(self.sessions)
    }
}

pub(super) fn parse_session_logs(path: &Path, provider: Provider) -> Result<ParsedSessionLog> {
    if provider == Provider::Gemini {
        return gemini::parse(path);
    }
    let file = File::open(path)
        .map_err(|e| CautError::Config(format!("Failed to open session log: {e}")))?;
    let mut reader = BufReader::new(file);
    let mut parsed = ParsedSessionLog::default();
    let mut bytes = Vec::new();
    let mut session_id = session_id_from_path(path);
    let mut codex = CodexUsageParser::new(session_id.clone());
    let mut sessions = BTreeMap::<String, (SessionUsage, SessionResponses)>::new();

    loop {
        bytes.clear();
        if reader.read_until(b'\n', &mut bytes)? == 0 {
            break;
        }
        let Ok(line) = std::str::from_utf8(&bytes) else {
            parsed.invalid_utf8 = true;
            parsed.malformed_lines += 1;
            continue;
        };
        if line.trim().is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            parsed.malformed_lines += 1;
            continue;
        };
        let metadata_id = if provider == Provider::Codex {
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
        };
        if let Some(id) = metadata_id {
            session_id = id.to_string();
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
        if let Some(cwd) = value
            .get("cwd")
            .and_then(Value::as_str)
            .or_else(|| value.get("payload")?.get("cwd")?.as_str())
        {
            usage.project_path = Some(PathBuf::from(cwd));
        }
        let response = if provider == Provider::Codex {
            codex.parse(&value)
        } else {
            claude_response(&value)
        };
        if let Some(timestamp) = response.as_ref().and_then(|r| r.timestamp) {
            usage.record_timestamp(timestamp);
        }
        responses.extend(response);
    }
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

fn response_tokens(value: &Value) -> ResponseTokens {
    let count = |keys: &[&str]| first_i64(value, keys).unwrap_or(0).max(0);
    let creation = count(&["cache_creation_input_tokens", "cache_creation_tokens"]);
    let split = value.get("cache_creation");
    let short = split
        .and_then(|v| first_i64(v, &["ephemeral_5m_input_tokens"]))
        .unwrap_or(0)
        .max(0);
    let long = split
        .and_then(|v| first_i64(v, &["ephemeral_1h_input_tokens"]))
        .unwrap_or(0)
        .max(0);
    ResponseTokens {
        input: count(&["input_tokens", "prompt_tokens"]),
        output: count(&["output_tokens", "completion_tokens"]),
        cache_read: count(&["cache_read_input_tokens", "cache_read_tokens"]),
        cache_write_5m: short
            .saturating_add(creation.saturating_sub(short).saturating_sub(long).max(0)),
        cache_write_1h: long,
        fast: value.get("speed").and_then(Value::as_str) == Some("fast"),
        us_only_inference: value.get("inference_geo").and_then(Value::as_str) == Some("us"),
    }
}

fn claude_response(value: &Value) -> Option<SessionResponse> {
    if value
        .get("type")
        .and_then(Value::as_str)
        .is_some_and(|kind| kind != "assistant")
    {
        return None;
    }
    let model = extract_model(value).unwrap_or("unknown");
    if model.starts_with('<') {
        return None;
    }
    let tokens = response_tokens(
        extract_usage_candidates(value)
            .into_iter()
            .find(|v| v.is_object())?,
    );
    let dedup_key = value
        .get("message")
        .and_then(|message| message.get("id"))
        .and_then(Value::as_str)
        .map(|id| {
            format!(
                "claude:{:?}",
                (
                    id,
                    value.get("requestId").and_then(Value::as_str).unwrap_or("")
                )
            )
        });
    Some(SessionResponse {
        timestamp: extract_timestamp(value),
        model: model.to_string(),
        tokens,
        dedup_key,
        dedup_aliases: Vec::new(),
    })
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
    fn parse(value: &Value) -> Option<Self> {
        if !value.is_object()
            || !["input_tokens", "output_tokens", "cached_input_tokens"]
                .iter()
                .any(|key| value.get(key).is_some())
        {
            return None;
        }
        let count = |key| value.get(key).and_then(Value::as_i64).unwrap_or(0).max(0);
        Some(Self {
            input: count("input_tokens"),
            cached: count("cached_input_tokens"),
            cache_write: count("cache_write_input_tokens"),
            output: count("output_tokens"),
        })
    }

    fn delta(self, previous: Self) -> Self {
        Self {
            input: self.input.saturating_sub(previous.input).max(0),
            cached: self.cached.saturating_sub(previous.cached).max(0),
            cache_write: self.cache_write.saturating_sub(previous.cache_write).max(0),
            output: self.output.saturating_sub(previous.output).max(0),
        }
    }

    fn tokens(self) -> ResponseTokens {
        let cached = self.cached.min(self.input);
        let cache_write = self.cache_write.min(self.input - cached);
        ResponseTokens {
            input: self.input - cached - cache_write,
            output: self.output,
            cache_read: cached,
            cache_write_5m: cache_write,
            ..ResponseTokens::default()
        }
    }
}

struct CodexUsageParser {
    session: String,
    models: HashMap<String, String>,
    cumulative: HashMap<String, CodexTokenTotals>,
    seen: HashSet<String>,
    pending_responses: HashMap<String, SessionResponses>,
    pending_thread_totals: HashMap<String, (String, CodexTokenTotals)>,
}

impl CodexUsageParser {
    fn new(session: String) -> Self {
        Self {
            session,
            models: HashMap::new(),
            cumulative: HashMap::new(),
            seen: HashSet::new(),
            pending_responses: HashMap::new(),
            pending_thread_totals: HashMap::new(),
        }
    }

    fn parse(&mut self, value: &Value) -> Option<SessionResponse> {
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
        if value.get("type").and_then(Value::as_str) == Some("session_meta") {
            if let Some(id) = payload.get("id").and_then(Value::as_str) {
                self.session = id.to_string();
            }
            if let Some(model) = extract_model(value) {
                self.models.insert(self.session.clone(), model.to_string());
            }
            return None;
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
                .filter(|id| !id.is_empty())?;
            let response_key = format!("codex:response:{response_id}");
            let response = SessionResponse {
                timestamp: extract_timestamp(value),
                model,
                tokens: CodexTokenTotals::parse(payload.get("usage")?)?.tokens(),
                dedup_key: Some(response_key.clone()),
                dedup_aliases: Vec::new(),
            };
            self.pending_responses
                .entry(self.session.clone())
                .or_default()
                .extend([response.clone()]);
            if let Some(total) = payload
                .get("thread_token_usage")
                .and_then(CodexTokenTotals::parse)
            {
                self.pending_thread_totals
                    .insert(self.session.clone(), (response_key, total));
            } else {
                self.pending_thread_totals.remove(&self.session);
            }
            return Some(response);
        }
        if payload.get("type").and_then(Value::as_str) == Some("token_count") {
            return self.token_count_response(value, model);
        }
        Self::direct_response(value, &model)
    }

    fn token_count_response(&mut self, value: &Value, model: String) -> Option<SessionResponse> {
        let payload = value.get("payload").unwrap_or(value);
        let info = payload.get("info")?;
        let total = info
            .get("total_token_usage")
            .and_then(CodexTokenTotals::parse);
        let last = info
            .get("last_token_usage")
            .and_then(CodexTokenTotals::parse);
        let key = format!(
            "codex:{:?}",
            (&self.session, extract_timestamp(value), total, last)
        );
        if !self.seen.insert(key.clone()) {
            return None;
        }
        let previous = total.and_then(|total| self.cumulative.insert(self.session.clone(), total));
        let increment = total
            .zip(previous)
            .filter(|(total, previous)| {
                total.input >= previous.input && total.output >= previous.output
            })
            .map(|(total, previous)| total.delta(previous).tokens());
        let delta = if let Some(total) = total {
            match previous {
                Some(previous) if previous == total => return None,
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
            last?
        };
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
        if let Some(mut response) = pending
            .last()
            .filter(|r| {
                r.tokens == delta.tokens()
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
        {
            response.dedup_aliases.push(key);
            return Some(response);
        }
        // Context-window estimates use total_tokens only; every billable
        // component is zero. They are neither responses nor spending.
        if delta.tokens().total_tokens() == 0 {
            return None;
        }
        Some(SessionResponse {
            timestamp: extract_timestamp(value),
            model,
            tokens: delta.tokens(),
            dedup_key: Some(key),
            dedup_aliases: Vec::new(),
        })
    }

    fn direct_response(event: &Value, context_model: &str) -> Option<SessionResponse> {
        let payload = event.get("payload");
        let (record, usage) = [
            Some(event),
            event.get("message"),
            event.get("response"),
            payload,
            payload.and_then(|p| p.get("response")),
        ]
        .into_iter()
        .flatten()
        .find_map(|record| {
            ["usage", "token_usage", "usage_stats", "tokens"]
                .iter()
                .find_map(|key| record.get(key).filter(|usage| usage.is_object()))
                .map(|usage| (record, usage))
        })?;

        // The Responses and Chat Completions APIs both include cache hits in
        // their input counters and reasoning in their output counters. Legacy
        // records with explicit disjoint cache_read_tokens keep that convention.
        let mut tokens = response_tokens(usage);
        let cached = first_i64(usage, &["cached_input_tokens"]).or_else(|| {
            ["input_tokens_details", "prompt_tokens_details"]
                .iter()
                .find_map(|key| first_i64(usage.get(key)?, &["cached_tokens"]))
        });
        if cached.is_some() || usage.get("cache_write_input_tokens").is_some() {
            tokens = CodexTokenTotals {
                input: tokens.input,
                output: tokens.output,
                cached: cached.unwrap_or_default().max(0),
                cache_write: first_i64(usage, &["cache_write_input_tokens"])
                    .unwrap_or_default()
                    .max(0),
            }
            .tokens();
        }
        let response_id = record.get("id").and_then(Value::as_str).filter(|id| {
            id.starts_with("resp_")
                || id.starts_with("chatcmpl-")
                || matches!(
                    record.get("object").and_then(Value::as_str),
                    Some("response" | "chat.completion" | "chat.completion.chunk")
                )
        });
        Some(SessionResponse {
            timestamp: extract_timestamp(event)
                .or_else(|| extract_timestamp(record))
                .or_else(|| record.get("created").and_then(parse_timestamp)),
            model: record
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or(context_model)
                .to_string(),
            tokens,
            dedup_key: response_id.map(|id| format!("codex:response:{id}")),
            dedup_aliases: Vec::new(),
        })
    }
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

#[allow(clippy::cast_possible_wrap)] // u64 token counts won't exceed i64::MAX
fn first_i64(value: &Value, keys: &[&str]) -> Option<i64> {
    for key in keys {
        if let Some(v) = value.get(*key)
            && let Some(num) = v.as_i64().or_else(|| v.as_u64().map(|u| u as i64))
        {
            return Some(num);
        }
    }
    None
}

fn is_jsonl_file(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext == "jsonl")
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
}

pub(super) fn scan_directories(provider: Provider, directories: &[PathBuf]) -> CostObservations {
    let mut responses = SessionResponses::default();
    let coverage = scan_directory_sessions(provider, directories, |_, sessions| {
        for usage in sessions {
            responses.extend(usage.responses);
        }
    });
    // Deduplicate complete records before clipping calendar windows. Replays
    // can live in archives or copied logs with unrelated modification dates.
    CostObservations {
        responses: responses.into_records(),
        log_files: coverage.log_files,
        issues: coverage.issues,
    }
}

#[derive(Default)]
struct ScanCoverage {
    log_files: usize,
    issues: Vec<String>,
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
    observed.log_files = paths.len();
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
                consume(&path, parsed.sessions);
            }
            Err(error) => observed
                .issues
                .push(format!("Cannot parse {}: {error}", path.display())),
        }
        let after = fs::metadata(&path)
            .ok()
            .map(|data| (data.len(), data.modified().ok()));
        if before != after {
            observed.issues.push(format!(
                "{} changed during the scan; run again for a complete observation",
                path.display()
            ));
        }
    }
    observed.issues.sort();
    observed
}

fn session_id_from_path(path: &Path) -> String {
    path.file_stem()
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

/// Shared discovery roots for the cost and session commands.
pub(crate) fn claude_config_dirs() -> Result<Vec<PathBuf>> {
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

pub(crate) fn codex_config_dir() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("CODEX_HOME").filter(|p| !p.is_empty()) {
        return Ok(PathBuf::from(path));
    }
    dirs::home_dir()
        .map(|home| home.join(".codex"))
        .ok_or_else(|| CautError::Config("Cannot determine home directory".to_string()))
}

/// Gemini CLI's runtime directory, honoring its home and Seatbelt overrides.
pub(crate) fn gemini_config_dir() -> Result<PathBuf> {
    let home = std::env::var_os("GEMINI_CLI_HOME")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .or_else(dirs::home_dir)
        .ok_or_else(|| CautError::Config("Cannot determine Gemini home directory".into()))?;
    let sandbox = std::env::var("SANDBOX").is_ok_and(|value| value == "sandbox-exec");
    Ok(gemini::runtime_directory(&home, sandbox))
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
