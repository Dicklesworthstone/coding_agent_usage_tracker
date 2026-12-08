//! Gemini CLI conversation accounting.
//!
//! The append-only journal repeats a message when its usage arrives and uses
//! `$set`, `$patch` and `$rewindTo` to edit conversation history. Those edits do
//! not refund already consumed tokens. Legacy JSON conversations use the same
//! message records inside a `messages` array.
//!
//! Sources: google-gemini/gemini-cli `packages/core/src/services/`
//! `chatRecordingTypes.ts`, `chatRecordingService.ts`, and `config/storage.ts`.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde::de::IgnoredAny;
use serde_json::Value;

use super::{
    ParsedSessionLog, ResponseProject, SessionResponse, SessionResponses, SessionUsage,
    UsageDiagnostics, collect_matching_logs, parse_timestamp, session_id_from_path,
};
use crate::core::pricing::ResponseTokens;
use crate::error::{CautError, Result};

// Full-message repeats can contain tool output. Bound one journal record and
// report omitted usage, while continuing to read later complete records.
const MAX_RECORD_BYTES: u64 = 64 * 1024 * 1024;

/// Ignore content and tool output while retaining only accounting metadata.
/// Legacy documents therefore retain a small record per message rather than
/// every prompt, response and embedded tool result.
#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Record {
    session_id: Option<String>,
    start_time: Option<Value>,
    last_updated: Option<Value>,
    messages: Option<Vec<Self>>,
    id: Option<String>,
    timestamp: Option<Value>,
    #[serde(rename = "type")]
    kind: Option<String>,
    model: Option<String>,
    tokens: Option<Value>,
    #[serde(rename = "$set")]
    update: Option<Box<Self>>,
    #[serde(rename = "$patch")]
    patch: Option<IgnoredAny>,
    #[serde(rename = "$rewindTo")]
    rewind: Option<IgnoredAny>,
}

impl Record {
    const fn recognizable(&self) -> bool {
        self.session_id.is_some()
            || self.start_time.is_some()
            || self.last_updated.is_some()
            || self.messages.is_some()
            || self.kind.is_some()
            || self.update.is_some()
            || self.patch.is_some()
            || self.rewind.is_some()
    }
}

#[derive(Default)]
struct Session {
    usage: SessionUsage,
    responses: SessionResponses,
    seen_messages: HashSet<String>,
}

struct Parser {
    session_id: String,
    project_path: Option<PathBuf>,
    sessions: BTreeMap<String, Session>,
    issues: Vec<String>,
    usage_diagnostics: UsageDiagnostics,
}

impl Parser {
    fn new(path: &Path) -> Self {
        Self {
            session_id: session_id_from_path(path),
            project_path: project_path(path),
            sessions: BTreeMap::new(),
            issues: Vec::new(),
            usage_diagnostics: UsageDiagnostics::default(),
        }
    }

    fn consume(&mut self, mut record: Record) {
        // These records only edit conversational content. Rewinds, removed
        // messages and content patches cannot erase the spending ledger.
        if record.patch.is_some() || record.rewind.is_some() {
            return;
        }
        if let Some(update) = record.update.take() {
            self.consume(*update);
            return;
        }
        if let Some(id) = record.session_id.filter(|id| !id.trim().is_empty()) {
            self.session_id = id;
        }
        let session = self
            .sessions
            .entry(self.session_id.clone())
            .or_insert_with(|| Session {
                usage: SessionUsage {
                    session_id: self.session_id.clone(),
                    project_path: self.project_path.clone(),
                    ..SessionUsage::default()
                },
                ..Session::default()
            });
        for timestamp in [record.start_time, record.last_updated]
            .into_iter()
            .flatten()
            .filter_map(|value| parse_timestamp(&value))
        {
            session.usage.record_timestamp(timestamp);
        }
        if let Some(messages) = record.messages.take() {
            for message in messages {
                self.consume(message);
            }
        }
        let Some(kind) = record.kind.as_deref() else {
            return;
        };
        let session = self
            .sessions
            .get_mut(&self.session_id)
            .expect("session exists");
        let id = record.id.filter(|id| !id.trim().is_empty());
        if id
            .as_ref()
            .is_none_or(|id| session.seen_messages.insert(id.clone()))
        {
            session.usage.message_count = session.usage.message_count.saturating_add(1);
        }
        let timestamp = record.timestamp.as_ref().and_then(parse_timestamp);
        if let Some(timestamp) = timestamp {
            session.usage.record_timestamp(timestamp);
        }
        if kind != "gemini" {
            return;
        }
        let model = record
            .model
            .filter(|model| !model.trim().is_empty())
            .unwrap_or_else(|| "unknown".into());
        // The same ID survives forks, journal checkpoints and conversion from
        // legacy JSON. Use the accounting deduplication key across all files.
        let identity = id.map(|id| format!("gemini:message:{id}"));
        let Some(raw_tokens) = record.tokens else {
            // Gemini first appends a message without tokens and later repeats
            // its ID with the completed counters. Synthetic messages without
            // a model do not prove that an API request was made.
            if model != "unknown" {
                self.usage_diagnostics
                    .invalid(identity, "have no recorded token usage", true);
            }
            return;
        };
        let tokens = match response_tokens(&raw_tokens) {
            Ok(tokens) => tokens,
            Err(reason) => {
                // Gemini's recording service writes every required counter
                // together. An existing malformed tokens object is a damaged
                // receipt, not the ordinary tokenless streaming placeholder.
                // A valid earlier/later replay cannot prove its billed amount.
                self.usage_diagnostics.invalid(identity, reason, false);
                return;
            }
        };
        if let Some(key) = &identity {
            self.usage_diagnostics.valid(key);
        } else {
            self.issues.push(
                "Gemini response has no message ID; replay deduplication is unavailable".into(),
            );
        }
        session.responses.extend([SessionResponse {
            timestamp,
            model,
            tokens,
            project: ResponseProject::from_path(self.project_path.clone()),
            // IDs are generated as UUIDs by Gemini CLI and preserved when a
            // conversation is copied or forked. A replay is still billed once.
            dedup_key: identity,
            dedup_aliases: Vec::new(),
        }]);
    }

    fn finish(self, mut parsed: ParsedSessionLog) -> ParsedSessionLog {
        parsed.sessions = self
            .sessions
            .into_values()
            .map(|mut session| {
                session.usage.responses = session.responses.into_records();
                session.usage.refresh_totals();
                session.usage
            })
            .collect();
        parsed.issues.extend(self.issues);
        parsed.usage_diagnostics.merge(self.usage_diagnostics);
        parsed
    }
}

/// Normalize disjoint billable counts without adding the reported total again.
/// Google's prompt count includes cache hits; thought output and tool prompts
/// are additional components of totalTokenCount.
/// <https://googleapis.github.io/js-genai/release_docs/classes/types.GenerateContentResponseUsageMetadata.html>
fn response_tokens(value: &Value) -> std::result::Result<ResponseTokens, &'static str> {
    let count = |key: &str, required: bool| match value.get(key) {
        Some(value) => value
            .as_i64()
            .filter(|count| *count >= 0)
            .ok_or("contain an invalid token count"),
        None if !required => Ok(0),
        None => Err("are missing required token counts"),
    };
    let input = count("input", true)?;
    let cached = count("cached", true)?;
    let output = count("output", true)?;
    let thoughts = count("thoughts", false)?;
    let tool = count("tool", false)?;
    if cached > input {
        return Err("have cached tokens exceeding their prompt tokens");
    }
    let input = input
        .checked_add(tool)
        .and_then(|input| input.checked_sub(cached))
        .ok_or("have token counts outside the supported range")?;
    let output = output
        .checked_add(thoughts)
        .ok_or("have token counts outside the supported range")?;
    let total = input
        .checked_add(cached)
        .and_then(|input| input.checked_add(output))
        .ok_or("have token counts outside the supported range")?;
    if value.get("total").is_some() && count("total", true)? != total {
        return Err("have a total inconsistent with their token components");
    }
    Ok(ResponseTokens {
        input,
        output,
        cache_read: cached,
        ..ResponseTokens::default()
    })
}

pub(super) fn parse(path: &Path) -> Result<ParsedSessionLog> {
    let file = File::open(path)?;
    let reader = BufReader::new(file);
    let mut parser = Parser::new(path);
    if path
        .extension()
        .is_some_and(|extension| extension == "json")
    {
        let record: Record = serde_json::from_reader(reader).map_err(|error| {
            CautError::ParseResponse(format!("Invalid Gemini conversation JSON: {error}"))
        })?;
        if record.session_id.is_none() || record.messages.is_none() {
            return Err(CautError::ParseResponse(
                "Gemini conversation JSON requires sessionId and messages".into(),
            ));
        }
        parser.consume(record);
        return Ok(parser.finish(ParsedSessionLog::default()));
    }
    parse_journal(reader, parser, MAX_RECORD_BYTES)
}

fn parse_journal(
    mut reader: impl BufRead,
    mut parser: Parser,
    max_record_bytes: u64,
) -> Result<ParsedSessionLog> {
    let mut parsed = ParsedSessionLog::default();
    let mut bytes = Vec::new();
    loop {
        bytes.clear();
        let read = reader
            .by_ref()
            .take(max_record_bytes.saturating_add(1))
            .read_until(b'\n', &mut bytes)?;
        if read == 0 {
            break;
        }
        if u64::try_from(read).unwrap_or(u64::MAX) > max_record_bytes {
            if bytes.last() != Some(&b'\n') {
                reader.skip_until(b'\n')?;
            }
            parsed.issues.push(format!(
                "Gemini journal record exceeds {max_record_bytes} bytes; totals are incomplete"
            ));
            continue;
        }
        let Ok(line) = std::str::from_utf8(&bytes) else {
            parsed.invalid_utf8 = true;
            parsed.malformed_lines += 1;
            continue;
        };
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<Record>(line) {
            Ok(record) if record.recognizable() => parser.consume(record),
            _ => parsed.malformed_lines += 1,
        }
    }
    Ok(parser.finish(parsed))
}

pub(super) fn runtime_directory(home: &Path, sandbox_exec: bool) -> PathBuf {
    if sandbox_exec {
        home.join(".cache").join(".gemini")
    } else {
        home.join(".gemini")
    }
}

/// Gemini stores unrelated JSON in `tmp` too. Inspect each project's chats
/// directory, including nested subagents, without treating tool logs as usage.
pub(super) fn collect_logs(root: &Path, paths: &mut BTreeSet<PathBuf>, issues: &mut Vec<String>) {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
        Err(error) => {
            issues.push(format!("Cannot inspect {}: {error}", root.display()));
            return;
        }
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                issues.push(format!("Cannot inspect {}: {error}", root.display()));
                continue;
            }
        };
        let path = entry.path();
        match entry.file_type() {
            Ok(kind) if kind.is_dir() => {
                collect_matching_logs(&path.join("chats"), paths, issues, |file| {
                    file.extension()
                        .is_some_and(|extension| extension == "json" || extension == "jsonl")
                });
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

/// A project hash is not a working-directory path. Use Gemini's ownership
/// marker when available, otherwise preserve unknown project attribution.
pub(super) fn project_path(path: &Path) -> Option<PathBuf> {
    let chats = path
        .ancestors()
        .find(|parent| parent.file_name().is_some_and(|name| name == "chats"))?;
    let marker = chats.parent()?.join(".project_root");
    if !fs::symlink_metadata(&marker).ok()?.is_file() {
        return None;
    }
    let root = fs::read_to_string(marker).ok()?;
    let root = PathBuf::from(root.trim());
    root.is_absolute().then_some(root)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::provider::Provider;
    use crate::core::session_logs::{
        CostObservations, GeminiSessionParser, SessionLogFinder, merge_session_usages,
        scan_directories, scan_directories_retained,
    };
    use serde_json::json;
    use tempfile::TempDir;

    fn message(id: &str, input: i64, output: i64) -> Value {
        json!({
            "id": id,
            "type": "gemini",
            "timestamp": "2026-12-02T10:00:00Z",
            "model": "gemini-2.5-pro",
            "tokens": {"input": input, "output": output, "cached": 0,
                       "thoughts": 0, "tool": 0, "total": input + output}
        })
    }

    fn journal(rows: &[Value]) -> String {
        let mut content = rows
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        content.push('\n');
        content
    }

    #[test]
    fn legacy_json_counts_cached_thought_and_tool_tokens_once() {
        let directory = TempDir::new().unwrap();
        let path = directory.path().join("session.json");
        let mut response = message("response-a", 100, 20);
        response["tokens"] = json!({
            "input": 100, "output": 20, "cached": 40,
            "thoughts": 30, "tool": 10, "total": 160,
        });
        let record = json!({
            "sessionId": "actual-session", "projectHash": "not-a-path",
            "startTime": "2026-12-02T09:59:00Z",
            "lastUpdated": "2026-12-02T10:01:00Z",
            "messages": [
                {"id": "user", "type": "user", "tokens": {"total": 999}},
                response,
            ]
        });
        fs::write(&path, serde_json::to_string_pretty(&record).unwrap()).unwrap();
        let usage = GeminiSessionParser.parse(&path).unwrap();
        assert_eq!(usage.session_id, "actual-session");
        assert_eq!(usage.input_tokens, 70);
        assert_eq!(usage.output_tokens, 50);
        assert_eq!(usage.cache_read_tokens, 40);
        assert_eq!(usage.cache_creation_tokens, 0);
        assert_eq!(usage.responses[0].tokens.total_tokens(), 160);
        assert_eq!(usage.message_count, 2);
        assert!(usage.project_path.is_none());
        assert_eq!(usage.responses[0].project, ResponseProject::Unknown);
        let parsed = parse(&path).unwrap();
        assert_eq!(parsed.issues, Vec::<String>::new());
        assert_eq!(parsed.usage_diagnostics.into_issues(), Vec::<String>::new());
    }

    #[test]
    fn journal_updates_and_history_rewrites_do_not_double_count_or_refund_usage() {
        let directory = TempDir::new().unwrap();
        let path = directory.path().join("session.jsonl");
        let first = message("first", 100, 20);
        let mut pending = first.clone();
        pending["tokens"] = Value::Null;
        let second = message("second", 200, 30);
        fs::write(
            &path,
            journal(&[
                json!({"sessionId": "session-a", "projectHash": "project"}),
                pending,
                first.clone(),
                json!({"$set": {"messages": [first, second]}}),
                json!({"$rewindTo": "first"}),
                json!({"$patch": {"removeIds": ["first", "second"]}}),
                json!({"$set": {"messages": []}}),
                first,
                second,
            ]),
        )
        .unwrap();
        let parsed = parse(&path).unwrap();
        assert_eq!(parsed.issues, Vec::<String>::new());
        assert_eq!(parsed.usage_diagnostics.into_issues(), Vec::<String>::new());
        let usage = &parsed.sessions[0];
        assert_eq!(usage.responses.len(), 2);
        assert_eq!(usage.message_count, 2);
        assert_eq!(usage.input_tokens, 300);
        assert_eq!(usage.output_tokens, 50);
    }

    #[test]
    fn legacy_and_journal_replays_share_stable_message_identity() {
        let directory = TempDir::new().unwrap();
        let legacy = directory.path().join("old.json");
        let current = directory.path().join("new.jsonl");
        let first = message("same-response", 100, 20);
        let mut completed = message("same-response", 100, 35);
        completed["timestamp"] = json!("2026-12-02T10:00:05Z");
        fs::write(
            &legacy,
            json!({"sessionId": "original", "messages": [first]}).to_string(),
        )
        .unwrap();
        fs::write(
            &current,
            journal(&[
                json!({"sessionId": "fork", "projectHash": "project"}),
                completed,
            ]),
        )
        .unwrap();
        let mut sessions = GeminiSessionParser.parse_sessions(&legacy).unwrap();
        sessions.extend(GeminiSessionParser.parse_sessions(&current).unwrap());
        let sessions = merge_session_usages(sessions);
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].input_tokens, 100);
        assert_eq!(sessions[0].output_tokens, 35);
        assert_eq!(
            sessions[0].responses[0].timestamp.unwrap().to_rfc3339(),
            "2026-12-02T10:00:00+00:00"
        );
    }

    #[test]
    fn discovery_reads_only_chats_including_subagents_and_actual_project_markers() {
        let directory = TempDir::new().unwrap();
        let base = directory.path().join(".gemini");
        let project = base.join("tmp").join("my-project-a1b2");
        let chats = project.join("chats");
        let subagents = chats.join("parent-session");
        fs::create_dir_all(&subagents).unwrap();
        let workspace = directory.path().join("workspace");
        fs::write(project.join(".project_root"), workspace.to_str().unwrap()).unwrap();
        fs::write(
            chats.join("session-old.json"),
            json!({"sessionId": "parent", "messages": [message("a", 10, 2)]}).to_string(),
        )
        .unwrap();
        fs::write(
            subagents.join("child.jsonl"),
            journal(&[
                json!({"sessionId": "child", "projectHash": "hash"}),
                message("b", 20, 3),
            ]),
        )
        .unwrap();
        fs::write(project.join("logs.json"), "not a conversation").unwrap();
        fs::write(chats.join("notes.txt"), "not a conversation").unwrap();
        let finder = SessionLogFinder::with_all_paths(
            directory.path().join("claude"),
            directory.path().join("codex"),
            base.clone(),
        );
        let found = finder.find_sessions(Provider::Gemini, None, None);
        assert_eq!(found.len(), 2);
        assert!(
            found
                .iter()
                .all(|log| log.project_path == Some(workspace.clone()))
        );
        let (sessions, issues) = finder.scan_sessions(Provider::Gemini);
        assert_eq!(issues, Vec::<String>::new());
        assert_eq!(sessions.len(), 2);
        assert!(
            sessions
                .iter()
                .all(|session| session.project_path == Some(workspace.clone()))
        );
        let observed = scan_directories(Provider::Gemini, &[base.join("tmp")]);
        assert_eq!(observed.log_files, 2);
        assert_eq!(observed.responses.len(), 2);
        assert!(
            observed
                .responses
                .iter()
                .all(|response| response.project == ResponseProject::Known(workspace.clone()))
        );
        assert_eq!(observed.issues, Vec::<String>::new());
    }

    #[test]
    fn conflicting_project_markers_on_copied_conversations_do_not_reassign_billing() {
        let directory = TempDir::new().unwrap();
        let document =
            json!({"sessionId": "same-session", "messages": [message("same-response", 100, 10)]});
        let mut sessions = Vec::new();
        for project in ["alpha", "beta"] {
            let root = directory.path().join(project);
            let workspace = directory.path().join("workspaces").join(project);
            let chats = root.join("chats");
            fs::create_dir_all(&chats).unwrap();
            fs::write(root.join(".project_root"), workspace.to_str().unwrap()).unwrap();
            let path = chats.join("session.json");
            fs::write(&path, document.to_string()).unwrap();
            sessions.extend(GeminiSessionParser.parse_sessions(&path).unwrap());
        }
        let sessions = merge_session_usages(sessions);
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].responses.len(), 1);
        assert_eq!(sessions[0].input_tokens, 100);
        assert!(sessions[0].project_path.is_none());
        assert_eq!(sessions[0].responses[0].project, ResponseProject::Ambiguous);
    }

    #[test]
    fn damaged_journals_preserve_valid_and_undated_responses_with_diagnostics() {
        let directory = TempDir::new().unwrap();
        let project = directory.path().join("project").join("chats");
        fs::create_dir_all(&project).unwrap();
        let path = project.join("damaged.jsonl");
        let valid = message("valid", 100, 20);
        let mut undated = message("undated", 200, 30);
        undated["timestamp"] = json!("not-a-timestamp");
        let mut pending = message("pending", 300, 40);
        pending["tokens"] = Value::Null;
        let mut invalid = message("invalid", 400, 50);
        invalid["tokens"]["cached"] = json!(500);
        let mut contents = journal(&[
            json!({"sessionId": "damaged", "projectHash": "project"}),
            valid,
            undated,
            pending,
            invalid,
        ])
        .into_bytes();
        contents.extend_from_slice(b"{broken\n\xff\n");
        fs::write(path, contents).unwrap();
        let observed = scan_directories(Provider::Gemini, &[directory.path().to_path_buf()]);
        assert_eq!(observed.responses.len(), 2);
        assert_eq!(
            observed
                .responses
                .iter()
                .filter(|row| row.timestamp.is_none())
                .count(),
            1
        );
        assert!(
            observed
                .issues
                .iter()
                .any(|issue| issue.contains("2 malformed"))
        );
        assert!(
            observed
                .issues
                .iter()
                .any(|issue| issue.contains("no recorded token usage"))
        );
        assert!(
            observed
                .issues
                .iter()
                .any(|issue| issue.contains("cached tokens exceeding"))
        );
    }

    #[test]
    fn impossible_token_counts_are_never_treated_as_zero_spend() {
        for tokens in [
            json!({"input": -1, "output": 1, "cached": 0}),
            json!({"input": "100", "output": 1, "cached": 0}),
            json!({"input": 10, "output": 5, "cached": 0, "total": 50}),
            json!({"input": i64::MAX, "output": 1, "cached": 0}),
            json!({"total": 50}),
        ] {
            assert!(response_tokens(&tokens).is_err(), "{tokens}");
        }
    }

    fn scan_replays(first: &Value, second: &Value, split_files: bool) -> CostObservations {
        let directory = TempDir::new().unwrap();
        let chats = directory.path().join("project/chats");
        fs::create_dir_all(&chats).unwrap();
        if split_files {
            fs::write(chats.join("a.jsonl"), format!("{first}\n")).unwrap();
            fs::write(
                chats.join("z.json"),
                json!({"sessionId": "forked-session", "messages": [second]}).to_string(),
            )
            .unwrap();
        } else {
            fs::write(chats.join("a.jsonl"), format!("{first}\n{second}\n")).unwrap();
        }
        scan_directories(Provider::Gemini, &[directory.path().to_path_buf()])
    }

    #[test]
    fn tokenless_placeholders_reconcile_across_journals_and_legacy_forks_in_any_order() {
        let complete = message("shared-response", 100, 20);
        for split_files in [false, true] {
            for reversed in [false, true] {
                for explicit_null in [false, true] {
                    let mut pending = complete.clone();
                    if explicit_null {
                        pending["tokens"] = Value::Null;
                    } else {
                        pending.as_object_mut().unwrap().remove("tokens");
                    }
                    let (first, second) = if reversed {
                        (&complete, &pending)
                    } else {
                        (&pending, &complete)
                    };
                    let observed = scan_replays(first, second, split_files);
                    assert_eq!(observed.issues, Vec::<String>::new());
                    assert_eq!(observed.responses.len(), 1);
                    assert_eq!(observed.responses[0].tokens.total_tokens(), 120);
                }
            }
        }
    }

    #[test]
    fn selected_profiles_resolve_streaming_receipts_without_hiding_rotated_damage() {
        let directory = TempDir::new().unwrap();
        let history = directory.path().join("history.db");
        let roots = ["personal", "work"].map(|name| directory.path().join(name).join("tmp"));
        let chats = roots.each_ref().map(|root| root.join("project/chats"));
        for path in &chats {
            fs::create_dir_all(path).unwrap();
        }
        let mut complete = message("private-response", 100, 20);
        complete["timestamp"] = json!(chrono::Utc::now());
        let mut pending = complete.clone();
        pending["tokens"] = Value::Null;
        fs::write(chats[0].join("stream.jsonl"), journal(&[pending])).unwrap();
        fs::write(chats[1].join("final.jsonl"), format!("{complete}\n")).unwrap();
        let pending_issue = "1 usage record(s) have no recorded token usage; totals are incomplete";
        for retain in [false, true] {
            let scan = |roots: &[PathBuf]| {
                if retain {
                    scan_directories_retained(Provider::Gemini, roots, &history)
                } else {
                    scan_directories(Provider::Gemini, roots)
                }
            };
            let first = scan(&roots[..1]);
            assert_eq!(first.issues, [pending_issue]);
            assert!(first.responses.is_empty());

            let both = scan(&roots);
            assert_eq!(both.issues, Vec::<String>::new());
            assert_eq!(both.responses.len(), 1);
            assert_eq!(both.responses[0].tokens.total_tokens(), 120);

            let personal = scan(&roots[..1]);
            assert_eq!(personal.issues, [pending_issue]);
            assert!(personal.responses.is_empty());
        }

        // A damaged completed receipt with the very same ID is independent
        // evidence of missing usage, even after its journal is rotated away.
        let damaged_file = chats[0].join("damaged.jsonl");
        complete["tokens"]["input"] = json!(-1);
        fs::write(&damaged_file, journal(&[complete])).unwrap();
        let hard_issue = "1 usage record(s) contain an invalid token count; totals are incomplete";
        let damaged = scan_directories_retained(Provider::Gemini, &roots, &history);
        assert_eq!(damaged.issues, [hard_issue]);
        assert_eq!(damaged.responses.len(), 1);
        fs::remove_file(damaged_file).unwrap();
        let rotated = scan_directories_retained(Provider::Gemini, &roots, &history);
        assert_eq!(rotated.issues, [hard_issue]);
        assert_eq!(rotated.responses.len(), 1);

        // After the completed journal rotates too, its validated retained
        // receipt still resolves the placeholder. Independent warnings survive.
        fs::remove_file(chats[1].join("final.jsonl")).unwrap();
        let archived = scan_directories_retained(Provider::Gemini, &roots, &history);
        assert_eq!(archived.responses.len(), 1);
        assert!(archived.issues.iter().any(|issue| issue == hard_issue));
        assert!(
            archived
                .issues
                .iter()
                .any(|issue| issue.contains("retained in history"))
        );
        assert!(!archived.issues.iter().any(|issue| issue == pending_issue));
    }

    #[test]
    fn corrupt_receipts_cannot_be_repaired_by_replays_of_the_same_message() {
        let complete = message("private-response-id", 100, 20);
        for tokens in [
            json!({"input": 100, "output": -1, "cached": 0}),
            json!({"input": 100, "output": "private-invalid-count", "cached": 0}),
            json!({"input": 100, "cached": 0}),
            json!({"input": 100, "output": null, "cached": 0}),
            json!({"input": 100, "output": 20, "cached": 101}),
            json!({"input": 100, "output": 20, "cached": 0, "total": 999}),
            json!({"input": i64::MAX, "output": 20, "cached": 0}),
        ] {
            let mut damaged = complete.clone();
            damaged["tokens"] = tokens;
            for split_files in [false, true] {
                for reversed in [false, true] {
                    let (first, second) = if reversed {
                        (&complete, &damaged)
                    } else {
                        (&damaged, &complete)
                    };
                    let observed = scan_replays(first, second, split_files);
                    assert_eq!(observed.responses.len(), 1);
                    assert_eq!(observed.responses[0].tokens.total_tokens(), 120);
                    assert_eq!(observed.issues.len(), 1, "{damaged}");
                    assert!(observed.issues[0].starts_with("1 usage record(s)"));
                    assert!(!observed.issues[0].contains("private"));
                }
            }
        }
    }

    #[test]
    fn unresolved_usage_is_grouped_without_exposing_message_ids() {
        let mut first = message("private-message-a\ntranscript", 100, 20);
        first["tokens"] = Value::Null;
        let mut second = message("private-message-b\ntranscript", 100, 20);
        second["tokens"] = Value::Null;
        let observed = scan_replays(&first, &second, true);
        assert_eq!(observed.responses.len(), 0);
        assert_eq!(
            observed.issues,
            ["2 usage record(s) have no recorded token usage; totals are incomplete"]
        );

        first.as_object_mut().unwrap().remove("id");
        let mut complete = message("", 100, 20);
        complete.as_object_mut().unwrap().remove("id");
        let anonymous = scan_replays(&first, &complete, false);
        assert_eq!(anonymous.responses.len(), 1);
        assert_eq!(anonymous.issues.len(), 2);
        assert!(
            anonymous
                .issues
                .iter()
                .any(|issue| issue.contains("have no recorded token usage"))
        );
    }

    #[test]
    fn oversized_records_do_not_hide_later_completed_responses() {
        let mut contents = vec![b'x'; 1024];
        contents.push(b'\n');
        contents.extend_from_slice(message("after-large-record", 10, 20).to_string().as_bytes());
        contents.push(b'\n');
        let parsed = parse_journal(
            std::io::Cursor::new(contents),
            Parser::new(Path::new("bounded.jsonl")),
            512,
        )
        .unwrap();
        assert_eq!(parsed.sessions[0].input_tokens, 10);
        assert_eq!(parsed.sessions[0].output_tokens, 20);
        assert_eq!(parsed.issues.len(), 1);
        assert!(parsed.issues[0].contains("exceeds 512 bytes"));
    }

    #[test]
    fn runtime_paths_follow_gemini_home_and_seatbelt_layouts() {
        let home = Path::new("custom-home");
        assert_eq!(runtime_directory(home, false), home.join(".gemini"));
        assert_eq!(
            runtime_directory(home, true),
            home.join(".cache").join(".gemini")
        );
    }
}
