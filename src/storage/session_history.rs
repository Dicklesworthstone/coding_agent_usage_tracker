//! Durable, source-isolated local usage receipts.
//!
//! Native logs can be rotated or pruned independently of caut. Keep their
//! identified billing receipts and reconcile later observations with the same
//! alias-aware accounting used by live scans. No transcript content, prices or
//! current-login identity belongs in this archive.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{DateTime, Utc};
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::core::provider::Provider;
use crate::core::session_logs::{
    DISCOVERY_NOTICE, ResponseProject, SessionResponse, SessionUsage, merge_session_usages,
};
use crate::error::{CautError, Result};
use crate::storage::RetentionPolicy;
use crate::storage::history_schema::{configure_wal, run_migrations};

const DOCUMENT_VERSION: i64 = 1;
const ANONYMOUS_NOTICE: &str = "Some live responses lack stable billing identities and cannot be retained after their native logs disappear";
const RETENTION_NOTICE: &str = "Some observed responses were excluded by the configured history policy; historical totals may be incomplete";

/// Identify a committed scope state even across restored or forked databases.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveRevision {
    pub sequence: i64,
    pub token: String,
}

impl ArchiveRevision {
    /// A single home's revision stays byte-for-byte compatible with its old
    /// archive. Multiple homes invalidate together without sharing receipts.
    pub(crate) fn combine(revisions: &[Self]) -> Self {
        if let [revision] = revisions {
            return revision.clone();
        }
        if revisions.is_empty() {
            return Self::default();
        }
        let mut hash = Sha256::new();
        hash.update(b"caut-selected-session-revisions-v1\0");
        let mut sequence = 0_i64;
        for revision in revisions {
            sequence = sequence.saturating_add(revision.sequence);
            hash.update(revision.sequence.to_le_bytes());
            hash.update(revision.token.len().to_le_bytes());
            hash.update(revision.token.as_bytes());
        }
        Self {
            sequence,
            token: hex::encode(hash.finalize()),
        }
    }
}

/// Evidence of the exact stored receipts and coverage used by a report.
/// A revision alone cannot detect a repair or corruption outside caut.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveSnapshot {
    pub revision: ArchiveRevision,
    pub content_digest: String,
}

impl ArchiveSnapshot {
    /// Bind all selected home snapshots in the same stable order as their
    /// combined revision. Each digest already binds its provider and roots.
    pub(crate) fn combine(snapshots: &[Self]) -> Self {
        if let [snapshot] = snapshots {
            return snapshot.clone();
        }
        let mut hash = Sha256::new();
        hash.update(b"caut-selected-session-snapshots-v1\0");
        for snapshot in snapshots {
            hash_field(&mut hash, &snapshot.content_digest);
        }
        Self {
            revision: ArchiveRevision::combine(
                &snapshots
                    .iter()
                    .map(|snapshot| snapshot.revision.clone())
                    .collect::<Vec<_>>(),
            ),
            content_digest: hex::encode(hash.finalize()),
        }
    }
}

/// Native profiles own separate archives. Claude's default roots keep their
/// existing combined scope whenever both declared paths are selected.
/// Explicit parser/test directories keep their old scope.
pub fn source_groups(provider: Provider, roots: &[PathBuf]) -> Vec<Vec<PathBuf>> {
    if roots.is_empty()
        || !roots.iter().all(|root| {
            matches!(
                (provider, root.file_name().and_then(|name| name.to_str())),
                (Provider::Codex, Some("sessions" | "archived_sessions"))
                    | (Provider::Gemini, Some("tmp"))
                    | (Provider::Claude, Some("projects"))
            )
        })
    {
        return vec![roots.to_vec()];
    }
    if provider == Provider::Claude {
        return claude_source_groups(roots);
    }
    let mut homes = BTreeMap::<PathBuf, BTreeSet<PathBuf>>::new();
    for root in roots {
        if let Some(home) = root.parent() {
            homes
                .entry(home.to_path_buf())
                .or_default()
                .insert(root.clone());
        }
    }
    homes
        .into_values()
        .map(|directories| directories.into_iter().collect())
        .collect()
}

fn claude_source_groups(roots: &[PathBuf]) -> Vec<Vec<PathBuf>> {
    let mut remaining: BTreeSet<_> = roots
        .iter()
        .map(|root| normalized_source_path(root).unwrap_or_else(|_| root.clone()))
        .collect();
    let mut groups = Vec::new();
    for root in remaining.clone() {
        let Some(home) = root.parent() else {
            continue;
        };
        if home.file_name().is_some_and(|name| name == ".claude")
            && let Some(base) = home.parent()
        {
            let alternate = base.join(".config/claude/projects");
            if remaining.remove(&alternate) {
                remaining.remove(&root);
                let mut pair = vec![root, alternate];
                pair.sort();
                groups.push(pair);
            }
        }
    }
    groups.extend(remaining.into_iter().map(|root| vec![root]));
    groups.sort();
    groups
}

/// Include older Claude scopes only when all their declared roots remain
/// selected. A native-home switch can turn a former singleton into the default
/// pair, or select that pair as extras; neither transition may strand receipts.
/// Combined receipts cannot safely be attributed to only one surviving root.
pub fn selected_source_groups(
    path: &Path,
    provider: Provider,
    roots: &[PathBuf],
) -> Result<Vec<Vec<PathBuf>>> {
    if !path.try_exists()? {
        return Ok(source_groups(provider, roots));
    }
    let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(storage_error)?;
    connection
        .busy_timeout(Duration::from_secs(1))
        .map_err(storage_error)?;
    selected_groups_in(&connection, provider, roots)
}

fn has_scope_table(connection: &Connection) -> Result<bool> {
    connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='session_usage_scopes')",
            [],
            |row| row.get(0),
        )
        .map_err(storage_error)
}

fn selected_groups_in(
    connection: &Connection,
    provider: Provider,
    roots: &[PathBuf],
) -> Result<Vec<Vec<PathBuf>>> {
    let normal = source_groups(provider, roots);
    if provider != Provider::Claude
        || roots.is_empty()
        || !roots
            .iter()
            .all(|root| root.file_name().is_some_and(|name| name == "projects"))
        || !has_scope_table(connection)?
    {
        return Ok(normal);
    }
    let selected: BTreeSet<_> = roots
        .iter()
        .map(|root| normalized_source_path(root))
        .collect::<std::io::Result<_>>()?;
    let mut groups: BTreeSet<_> = normal.into_iter().collect();
    let mut statement = connection
        .prepare("SELECT scope_key, roots_json FROM session_usage_scopes WHERE provider=?1")
        .map_err(storage_error)?;
    let mut rows = statement
        .query([provider.cli_name()])
        .map_err(storage_error)?;
    while let Some(row) = rows.next().map_err(storage_error)? {
        let key: String = row.get(0).map_err(storage_error)?;
        let encoded: String = row.get(1).map_err(storage_error)?;
        let saved: Vec<PathBuf> = serde_json::from_str(&encoded)
            .map_err(|_| storage_error("invalid saved source roots"))?;
        let saved: BTreeSet<_> = saved
            .iter()
            .map(|root| normalized_source_path(root))
            .collect::<std::io::Result<_>>()?;
        let saved: Vec<_> = saved.into_iter().collect();
        let scope = SourceScope::new(provider, &saved)?;
        // Check identity before selection: damaged roots must not make a
        // previously selected archive disappear without a coverage warning.
        if scope.key != key || scope.roots_json != encoded {
            return Err(storage_error("saved source scope does not match its roots"));
        }
        if !saved.is_empty() && saved.iter().all(|root| selected.contains(root)) {
            groups.insert(saved);
        }
    }
    Ok(groups.into_iter().collect())
}

pub struct RetainedSessions {
    pub sessions: Vec<SessionUsage>,
    pub issues: Vec<String>,
    /// Revision of exactly the archive snapshot used for this report.
    pub revision: ArchiveRevision,
    pub content_digest: String,
    /// Identified receipts recovered from storage but absent from live logs.
    pub retained_responses: usize,
}

/// An intentionally narrow persisted document. Derived totals and unordered
/// model sets are recalculated, making revisions stable and prices replaceable.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct SessionDocument {
    session_id: String,
    project_path: Option<PathBuf>,
    started_at: Option<DateTime<Utc>>,
    ended_at: Option<DateTime<Utc>>,
    message_count: i64,
    responses: Vec<SessionResponse>,
}

impl SessionDocument {
    fn from_usage(usage: SessionUsage) -> Self {
        let mut responses = usage.responses;
        for response in &mut responses {
            response.dedup_aliases.sort();
            response.dedup_aliases.dedup();
        }
        responses.sort_by(|left, right| left.dedup_key.cmp(&right.dedup_key));
        Self {
            session_id: usage.session_id,
            project_path: usage.project_path,
            started_at: usage.started_at,
            ended_at: usage.ended_at,
            message_count: usage.message_count,
            responses,
        }
    }

    fn into_usage(self) -> SessionUsage {
        let mut usage = SessionUsage {
            session_id: self.session_id,
            // Old documents stored the session's last cwd. Only individual
            // response evidence can establish a project for retained usage.
            project_path: None,
            started_at: self.started_at,
            ended_at: self.ended_at,
            message_count: self.message_count,
            responses: self.responses,
            ..SessionUsage::default()
        };
        usage.refresh_totals();
        usage
    }
}

struct SourceScope {
    key: String,
    roots_json: String,
}

impl SourceScope {
    fn new(provider: Provider, roots: &[PathBuf]) -> Result<Self> {
        if !provider.supports_cost_scan() {
            return Err(CautError::Config(format!(
                "{} has no supported local session archive",
                provider.cli_name()
            )));
        }
        // Do not canonicalize: deleting a native source must not change which
        // archive is found. `absolute` normalizes '.', but preserves '..' on
        // Unix because collapsing it through a symlink could join two sources.
        let roots: BTreeSet<_> = roots
            .iter()
            .map(|path| normalized_source_path(path))
            .collect::<std::io::Result<_>>()?;
        let roots_json = serde_json::to_string(&roots)?;
        let mut hash = Sha256::new();
        hash.update(b"caut-session-sources-v1\0");
        hash.update(provider.cli_name().as_bytes());
        hash.update(b"\0");
        hash.update(roots_json.as_bytes());
        Ok(Self {
            key: hex::encode(hash.finalize()),
            roots_json,
        })
    }
}

fn normalized_source_path(path: &Path) -> std::io::Result<PathBuf> {
    std::path::absolute(path).map(|absolute| absolute.components().collect())
}

fn storage_error(error: impl std::fmt::Display) -> CautError {
    CautError::Other(anyhow::anyhow!("session usage archive: {error}"))
}

fn open(path: &Path) -> Result<Connection> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut connection = Connection::open(path).map_err(storage_error)?;
    configure_wal(&connection).map_err(storage_error)?;
    run_migrations(&mut connection)?;
    Ok(connection)
}

/// Reconcile keyed live receipts atomically with the selected source archive.
/// Anonymous records are useful live evidence, but cannot be deduplicated
/// safely against a later scan and are deliberately not persisted.
#[allow(clippy::too_many_lines)] // Keep the merged evidence and its revision in one transaction.
pub fn reconcile(
    path: &Path,
    provider: Provider,
    roots: &[PathBuf],
    live: Vec<SessionUsage>,
    live_issues: &[String],
    live_sources: &[PathBuf],
    retention: &RetentionPolicy,
) -> Result<RetainedSessions> {
    retention.validate()?;
    let cutoff = retention
        .detailed_retention_days
        .map(|days| Utc::now() - chrono::Duration::days(days));
    let scope = SourceScope::new(provider, roots)?;
    let has_identified = live.iter().any(|session| {
        session
            .responses
            .iter()
            .any(|response| response.dedup_key.is_some())
    });
    let has_anonymous = live.iter().any(|session| {
        session
            .responses
            .iter()
            .any(|response| response.dedup_key.is_none())
    });
    // Asking about an unused provider must not create application storage.
    // A malformed-only source is different: retain its incomplete-coverage
    // evidence even when it has not yielded an identifiable receipt yet.
    if !has_identified && !has_anonymous && live_issues.is_empty() && !path.try_exists()? {
        return Ok(RetainedSessions {
            sessions: merge_session_usages(live),
            issues: live_issues.to_vec(),
            revision: ArchiveRevision::default(),
            content_digest: hex::encode(snapshot_hasher(&scope, provider).finalize()),
            retained_responses: 0,
        });
    }
    let mut connection = open(path)?;
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(storage_error)?;
    let saved = load_scope(&transaction, &scope, provider)?;
    let old_documents = load_documents(&transaction, Some(&scope.key))?;
    let live_keys: BTreeSet<_> = live
        .iter()
        .flat_map(|session| &session.responses)
        .flat_map(response_keys)
        .map(str::to_owned)
        .collect();
    let mut combined = old_documents
        .values()
        .map(|document| decode_document(document))
        .collect::<Result<Vec<_>>>()?;
    let mut expired = prune_expired_responses(&mut combined, cutoff);
    combined.extend(live);
    let sessions = merge_session_usages(combined);
    // A first scan can already contain receipts too old to persist. Remember
    // that lost coverage before their native files disappear; otherwise a
    // remaining healthy transcript could falsely prove a complete subtotal.
    expired += sessions
        .iter()
        .flat_map(|session| &session.responses)
        .filter(|response| response.dedup_key.is_some() && !retained_by_age(response, cutoff))
        .count();
    let retained_responses = sessions
        .iter()
        .flat_map(|session| &session.responses)
        .filter(|response| {
            response.dedup_key.is_some()
                && !response_keys(response).any(|key| live_keys.contains(key))
        })
        .count();
    let (issues, issue_sources) = reconcile_coverage(
        saved.as_ref(),
        live_issues,
        live_sources,
        has_anonymous,
        expired,
    )?;
    let archive = serialize_sessions(&scope.key, &sessions, cutoff)?;
    if !archive.is_empty() || saved.is_some() || !issues.is_empty() {
        let changed = old_documents != archive
            || saved
                .as_ref()
                .is_none_or(|saved| saved.issues != issues || saved.issue_sources != issue_sources);
        if changed {
            persist_scope(
                &transaction,
                &scope,
                provider,
                &old_documents,
                &archive,
                &issues,
                &issue_sources,
            )?;
        }
    }
    let snapshot = read_snapshot(&transaction, &scope, provider)?;
    transaction.commit().map_err(storage_error)?;
    Ok(RetainedSessions {
        sessions,
        issues,
        revision: snapshot.revision,
        content_digest: snapshot.content_digest,
        retained_responses,
    })
}

fn prune_expired_responses(
    sessions: &mut Vec<SessionUsage>,
    cutoff: Option<DateTime<Utc>>,
) -> usize {
    let mut expired = 0;
    for session in &mut *sessions {
        let before = session.responses.len();
        session
            .responses
            .retain(|response| retained_by_age(response, cutoff));
        let removed = before - session.responses.len();
        if removed > 0 {
            refresh_span(session);
        }
        expired += removed;
    }
    sessions.retain(|session| !session.responses.is_empty());
    expired
}

fn reconcile_coverage(
    saved: Option<&SavedScope>,
    live_issues: &[String],
    live_sources: &[PathBuf],
    has_anonymous: bool,
    expired: usize,
) -> Result<(Vec<String>, BTreeSet<PathBuf>)> {
    let mut issues: BTreeSet<_> = live_issues.iter().cloned().collect();
    let sources: BTreeSet<_> = live_sources
        .iter()
        .map(|path| normalized_source_path(path))
        .collect::<std::io::Result<_>>()?;
    let recovered = live_issues.is_empty()
        && saved.is_some_and(|saved| {
            !saved.issue_sources.is_empty()
                && saved
                    .issue_sources
                    .iter()
                    .all(|source| sources.contains(source))
        });
    let mut issue_sources = if live_issues.is_empty() {
        BTreeSet::new()
    } else {
        sources
    };
    if let Some(saved) = saved {
        // Reobserving known receipt IDs cannot recover a missing malformed-only
        // transcript. A clean reparse must include every source that could have
        // caused the previous scan's aggregated diagnostics.
        issues.extend(
            saved
                .issues
                .iter()
                .filter(|issue| {
                    !recovered
                        || matches!(
                            issue.as_str(),
                            ANONYMOUS_NOTICE | RETENTION_NOTICE | DISCOVERY_NOTICE
                        )
                })
                .cloned(),
        );
        if !recovered {
            issue_sources.extend(saved.issue_sources.iter().cloned());
        }
    }
    if has_anonymous {
        issues.insert(ANONYMOUS_NOTICE.into());
    }
    if expired > 0 {
        issues.insert(RETENTION_NOTICE.into());
    }
    Ok((issues.into_iter().collect(), issue_sources))
}

fn response_keys(response: &SessionResponse) -> impl Iterator<Item = &str> {
    response
        .dedup_key
        .iter()
        .chain(&response.dedup_aliases)
        .map(String::as_str)
}

fn retained_by_age(response: &SessionResponse, cutoff: Option<DateTime<Utc>>) -> bool {
    cutoff.is_none_or(|cutoff| response.timestamp.is_none_or(|time| time >= cutoff))
}

fn refresh_span(session: &mut SessionUsage) {
    session.started_at = session
        .responses
        .iter()
        .filter_map(|response| response.timestamp)
        .min();
    session.ended_at = session
        .responses
        .iter()
        .filter_map(|response| response.timestamp)
        .max();
    session.refresh_totals();
}

struct SavedScope {
    issues: Vec<String>,
    issue_sources: BTreeSet<PathBuf>,
}

fn load_scope(
    connection: &Connection,
    scope: &SourceScope,
    provider: Provider,
) -> Result<Option<SavedScope>> {
    let record: Option<(String, String, String, String)> = connection
        .query_row(
            "SELECT provider, roots_json, issues_json, issue_sources_json FROM session_usage_scopes WHERE scope_key=?1",
            [&scope.key],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()
        .map_err(storage_error)?;
    record
        .map(
            |(saved_provider, roots_json, issues_json, issue_sources_json)| {
                if saved_provider != provider.cli_name() || roots_json != scope.roots_json {
                    return Err(storage_error(
                        "source identity does not match retained usage",
                    ));
                }
                Ok(SavedScope {
                    issues: serde_json::from_str(&issues_json).map_err(storage_error)?,
                    issue_sources: serde_json::from_str(&issue_sources_json)
                        .map_err(storage_error)?,
                })
            },
        )
        .transpose()
}

/// Canonical serialized documents by (scope, session), for stable comparison
/// and transactional update of only records whose evidence actually changed.
fn load_documents(
    connection: &Connection,
    scope: Option<&str>,
) -> Result<BTreeMap<(String, String), String>> {
    // Keep the provider/source lookup indexable instead of scanning receipts
    // belonging to every other namespace through a nullable OR predicate.
    let sql = if scope.is_some() {
        "SELECT scope_key, session_id, document_version, usage_json
         FROM session_usage_archive WHERE scope_key=?1 ORDER BY session_id"
    } else {
        "SELECT scope_key, session_id, document_version, usage_json
         FROM session_usage_archive WHERE ?1 IS NULL ORDER BY scope_key, session_id"
    };
    let mut statement = connection.prepare(sql).map_err(storage_error)?;
    let records = statement
        .query_map([scope], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
            ))
        })
        .map_err(storage_error)?;
    let mut documents = BTreeMap::new();
    for record in records {
        let (scope, session_id, version, document) = record.map_err(storage_error)?;
        if version != DOCUMENT_VERSION {
            return Err(storage_error(format!(
                "unsupported session document version {version}"
            )));
        }
        let decoded = decode_document(&document)?;
        if decoded.session_id != session_id {
            return Err(storage_error(
                "session identity does not match its document",
            ));
        }
        documents.insert((scope, session_id), document);
    }
    Ok(documents)
}

fn decode_document(document: &str) -> Result<SessionUsage> {
    let document: SessionDocument = serde_json::from_str(document).map_err(storage_error)?;
    for response in &document.responses {
        let tokens = response.tokens;
        if response.dedup_key.as_ref().is_none_or(String::is_empty)
            || matches!(&response.project, ResponseProject::Known(path) if path.as_os_str().is_empty())
            || [
                tokens.input,
                tokens.output,
                tokens.cache_read,
                tokens.cache_write_5m,
                tokens.cache_write_1h,
            ]
            .into_iter()
            .any(|tokens| tokens < 0)
        {
            return Err(storage_error("invalid retained response accounting"));
        }
    }
    Ok(document.into_usage())
}

fn serialize_sessions(
    scope: &str,
    sessions: &[SessionUsage],
    cutoff: Option<DateTime<Utc>>,
) -> Result<BTreeMap<(String, String), String>> {
    let mut documents = BTreeMap::new();
    for usage in sessions {
        let mut saved = usage.clone();
        let original_count = saved.responses.len();
        saved
            .responses
            .retain(|response| response.dedup_key.is_some() && retained_by_age(response, cutoff));
        if saved.responses.is_empty() {
            continue;
        }
        if original_count != saved.responses.len() {
            refresh_span(&mut saved);
        }
        let document = SessionDocument::from_usage(saved);
        documents.insert(
            (scope.to_string(), document.session_id.clone()),
            serde_json::to_string(&document).map_err(storage_error)?,
        );
    }
    Ok(documents)
}

fn persist_scope(
    connection: &Connection,
    scope: &SourceScope,
    provider: Provider,
    old: &BTreeMap<(String, String), String>,
    documents: &BTreeMap<(String, String), String>,
    issues: &[String],
    issue_sources: &BTreeSet<PathBuf>,
) -> Result<()> {
    connection
        .execute(
            "INSERT INTO session_usage_scopes(scope_key,provider,roots_json,revision,issues_json,issue_sources_json,revision_token)
             VALUES (?1,?2,?3,1,?4,?5,lower(hex(randomblob(16))))
             ON CONFLICT(scope_key) DO UPDATE SET revision=revision+1,
             issues_json=excluded.issues_json, issue_sources_json=excluded.issue_sources_json,
             revision_token=excluded.revision_token",
            params![scope.key, provider.cli_name(), scope.roots_json, serde_json::to_string(issues)?, serde_json::to_string(issue_sources)?],
        )
        .map_err(storage_error)?;
    for ((_, session), document) in documents {
        if old.get(&(scope.key.clone(), session.clone())) == Some(document) {
            continue;
        }
        connection
            .execute(
                "INSERT INTO session_usage_archive(scope_key,session_id,document_version,usage_json)
                 VALUES (?1,?2,?3,?4)
                 ON CONFLICT(scope_key,session_id) DO UPDATE SET
                 document_version=excluded.document_version, usage_json=excluded.usage_json",
                params![scope.key, session, DOCUMENT_VERSION, document],
            )
            .map_err(storage_error)?;
    }
    for (_, session) in old.keys() {
        if !documents.contains_key(&(scope.key.clone(), session.clone())) {
            // Alias bridges can move an existing receipt to its authoritative
            // owning session. Remove only the now-redundant sanitized row.
            connection
                .execute(
                    "DELETE FROM session_usage_archive WHERE scope_key=?1 AND session_id=?2",
                    params![scope.key, session],
                )
                .map_err(storage_error)?;
        }
    }
    Ok(())
}

/// Read cache invalidation state without creating or migrating a database.
pub fn revision(path: &Path, provider: Provider, roots: &[PathBuf]) -> Result<ArchiveRevision> {
    if !path.try_exists()? {
        return Ok(empty_revision(provider, roots));
    }
    let mut connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(storage_error)?;
    connection
        .busy_timeout(Duration::from_secs(1))
        .map_err(storage_error)?;
    let transaction = connection.transaction().map_err(storage_error)?;
    if !has_scope_table(&transaction)? {
        return Ok(empty_revision(provider, roots));
    }
    selected_revision(&transaction, provider, roots)
}

fn empty_revision(provider: Provider, roots: &[PathBuf]) -> ArchiveRevision {
    ArchiveRevision::combine(&vec![
        ArchiveRevision::default();
        source_groups(provider, roots).len()
    ])
}

fn selected_revision(
    connection: &Connection,
    provider: Provider,
    roots: &[PathBuf],
) -> Result<ArchiveRevision> {
    let revisions = selected_groups_in(connection, provider, roots)?
        .iter()
        .map(|group| {
            let scope = SourceScope::new(provider, group)?;
            scope_revision(connection, &scope, provider)
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(ArchiveRevision::combine(&revisions))
}

fn scope_revision(
    connection: &Connection,
    scope: &SourceScope,
    provider: Provider,
) -> Result<ArchiveRevision> {
    connection
        .query_row(
            "SELECT revision, revision_token FROM session_usage_scopes WHERE scope_key=?1 AND provider=?2 AND roots_json=?3",
            params![scope.key, provider.cli_name(), scope.roots_json],
            read_revision,
        )
        .optional()
        .map(Option::unwrap_or_default)
        .map_err(storage_error)
}

fn read_revision(row: &rusqlite::Row<'_>) -> rusqlite::Result<ArchiveRevision> {
    Ok(ArchiveRevision {
        sequence: row.get(0)?,
        token: row.get(1)?,
    })
}

fn hash_field(hash: &mut Sha256, value: &str) {
    hash.update(value.len().to_le_bytes());
    hash.update(value.as_bytes());
}

fn snapshot_hasher(scope: &SourceScope, provider: Provider) -> Sha256 {
    let mut hash = Sha256::new();
    hash.update(b"caut-session-snapshot-v1\0");
    hash_field(&mut hash, provider.cli_name());
    hash_field(&mut hash, &scope.key);
    hash_field(&mut hash, &scope.roots_json);
    hash
}

/// Hash raw documents without reparsing receipts. Called in a transaction so
/// the scope revision, coverage and rows all describe the same database state.
fn read_snapshot(
    connection: &Connection,
    scope: &SourceScope,
    provider: Provider,
) -> Result<ArchiveSnapshot> {
    let mut hash = snapshot_hasher(scope, provider);
    let revision = connection
        .query_row(
            "SELECT revision, revision_token, provider, roots_json, issues_json, issue_sources_json
             FROM session_usage_scopes WHERE scope_key=?1",
            [&scope.key],
            |row| {
                hash.update(b"scope\0");
                let revision = read_revision(row)?;
                hash.update(revision.sequence.to_le_bytes());
                hash_field(&mut hash, &revision.token);
                for column in 2..6 {
                    hash_field(&mut hash, &row.get::<_, String>(column)?);
                }
                Ok(revision)
            },
        )
        .optional()
        .map_err(storage_error)?
        .unwrap_or_default();
    let mut statement = connection
        .prepare(
            "SELECT session_id, document_version, usage_json FROM session_usage_archive
             WHERE scope_key=?1 ORDER BY session_id",
        )
        .map_err(storage_error)?;
    let mut rows = statement.query([&scope.key]).map_err(storage_error)?;
    while let Some(row) = rows.next().map_err(storage_error)? {
        hash.update(b"document\0");
        hash_field(&mut hash, &row.get::<_, String>(0).map_err(storage_error)?);
        hash.update(row.get::<_, i64>(1).map_err(storage_error)?.to_le_bytes());
        hash_field(&mut hash, &row.get::<_, String>(2).map_err(storage_error)?);
    }
    Ok(ArchiveSnapshot {
        revision,
        content_digest: hex::encode(hash.finalize()),
    })
}

/// Verify a freshly computed report before caching it. Unchanged cache hits
/// only inspect file metadata and the revision; they do not reread receipts.
/// Multiple declared homes are read inside one transaction, so their combined
/// content digest describes one consistent database snapshot.
pub fn snapshot(path: &Path, provider: Provider, roots: &[PathBuf]) -> Result<ArchiveSnapshot> {
    let empty = || {
        Ok(ArchiveSnapshot::combine(
            &source_groups(provider, roots)
                .iter()
                .map(|group| {
                    let scope = SourceScope::new(provider, group)?;
                    Ok(ArchiveSnapshot {
                        revision: ArchiveRevision::default(),
                        content_digest: hex::encode(snapshot_hasher(&scope, provider).finalize()),
                    })
                })
                .collect::<Result<Vec<_>>>()?,
        ))
    };
    if !path.try_exists()? {
        return empty();
    }
    let mut connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(storage_error)?;
    connection
        .busy_timeout(Duration::from_secs(1))
        .map_err(storage_error)?;
    let transaction = connection.transaction().map_err(storage_error)?;
    if has_scope_table(&transaction)? {
        let snapshots = selected_groups_in(&transaction, provider, roots)?
            .iter()
            .map(|group| {
                let scope = SourceScope::new(provider, group)?;
                read_snapshot(&transaction, &scope, provider)
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(ArchiveSnapshot::combine(&snapshots))
    } else {
        empty()
    }
}

/// Verify an existing archive is still writable before an unchanged-input
/// collector reuses its last successful observation. No receipt documents are
/// read and the write reservation is rolled back without altering the archive.
pub fn collection_revision(
    path: &Path,
    provider: Provider,
    roots: &[PathBuf],
) -> Result<ArchiveRevision> {
    if !path.try_exists()? {
        return Ok(empty_revision(provider, roots));
    }
    let mut connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .map_err(storage_error)?;
    connection
        .busy_timeout(Duration::from_secs(1))
        .map_err(storage_error)?;
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(storage_error)?;
    let revision = if has_scope_table(&transaction)? {
        selected_revision(&transaction, provider, roots)?
    } else {
        empty_revision(provider, roots)
    };
    transaction.rollback().map_err(storage_error)?;
    Ok(revision)
}

/// Expire receipts within the caller's retention transaction. Return receipt
/// count, and advance every affected source revision for cost-cache invalidation.
pub fn prune_before(connection: &Connection, cutoff: DateTime<Utc>) -> Result<usize> {
    prune(connection, |response, _| {
        response.timestamp.is_some_and(|time| time < cutoff)
    })
}

/// Expire the oldest receipt batch for an explicit size limit. Undated receipts
/// are eligible here; an age policy cannot otherwise reclaim their space.
pub fn prune_oldest(connection: &Connection, limit: usize) -> Result<usize> {
    if limit == 0 {
        return Ok(0);
    }
    let mut times = Vec::new();
    for ((scope, session), document) in load_documents(connection, None)? {
        for response in decode_document(&document)?.responses {
            times.push((
                response.timestamp,
                scope.clone(),
                session.clone(),
                response.dedup_key,
            ));
        }
    }
    times.sort();
    let selected: BTreeSet<_> = times
        .into_iter()
        .take(limit)
        .map(|(_, scope, session, key)| (scope, session, key))
        .collect();
    prune(connection, |response, (scope, session)| {
        selected.contains(&(
            scope.to_string(),
            session.to_string(),
            response.dedup_key.clone(),
        ))
    })
}

fn prune(
    connection: &Connection,
    mut remove: impl FnMut(&SessionResponse, (&str, &str)) -> bool,
) -> Result<usize> {
    let documents = load_documents(connection, None)?;
    let mut changed = BTreeSet::new();
    let mut removed = 0;
    for ((scope, session), document) in documents {
        let mut usage = decode_document(&document)?;
        let before = usage.responses.len();
        usage
            .responses
            .retain(|response| !remove(response, (&scope, &session)));
        let count = before - usage.responses.len();
        if count == 0 {
            continue;
        }
        removed += count;
        changed.insert(scope.clone());
        if usage.responses.is_empty() {
            connection
                .execute(
                    "DELETE FROM session_usage_archive WHERE scope_key=?1 AND session_id=?2",
                    params![scope, session],
                )
                .map_err(storage_error)?;
        } else {
            refresh_span(&mut usage);
            connection
                .execute(
                    "UPDATE session_usage_archive SET usage_json=?3 WHERE scope_key=?1 AND session_id=?2",
                    params![scope, session, serde_json::to_string(&SessionDocument::from_usage(usage))?],
                )
                .map_err(storage_error)?;
        }
    }
    for scope in changed {
        let issues: String = connection
            .query_row(
                "SELECT issues_json FROM session_usage_scopes WHERE scope_key=?1",
                [&scope],
                |row| row.get(0),
            )
            .map_err(storage_error)?;
        let mut issues: BTreeSet<String> = serde_json::from_str(&issues).map_err(storage_error)?;
        issues.insert(RETENTION_NOTICE.into());
        connection
            .execute(
                "UPDATE session_usage_scopes SET revision=revision+1,
                 revision_token=lower(hex(randomblob(16))), issues_json=?2 WHERE scope_key=?1",
                params![scope, serde_json::to_string(&issues)?],
            )
            .map_err(storage_error)?;
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::pricing::ResponseTokens;

    fn reconcile(
        path: &Path,
        provider: Provider,
        roots: &[PathBuf],
        live: Vec<SessionUsage>,
        issues: &[String],
    ) -> Result<RetainedSessions> {
        super::reconcile(
            path,
            provider,
            roots,
            live,
            issues,
            roots,
            &RetentionPolicy::default(),
        )
    }

    fn response(id: Option<&str>, tokens: i64, minute: i64) -> SessionResponse {
        SessionResponse {
            timestamp: DateTime::from_timestamp(1_792_800_000 + minute * 60, 0),
            model: "claude-sonnet-4".into(),
            tokens: ResponseTokens {
                input: tokens,
                output: 10,
                ..ResponseTokens::default()
            },
            project: ResponseProject::Known(PathBuf::from("/work/project")),
            dedup_key: id.map(str::to_string),
            dedup_aliases: Vec::new(),
        }
    }

    fn session(id: &str, responses: Vec<SessionResponse>) -> SessionUsage {
        SessionUsage {
            session_id: id.into(),
            project_path: Some(PathBuf::from("/work/project")),
            started_at: responses
                .iter()
                .filter_map(|response| response.timestamp)
                .min(),
            ended_at: responses
                .iter()
                .filter_map(|response| response.timestamp)
                .max(),
            message_count: 20,
            responses,
            ..SessionUsage::default()
        }
    }

    fn count(output: &RetainedSessions) -> usize {
        output
            .sessions
            .iter()
            .map(|session| session.responses.len())
            .sum()
    }

    #[test]
    fn collection_probe_requires_write_admission_without_mutating_receipts_or_revision() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("history.sqlite");
        let roots = [directory.path().join("native")];
        assert_eq!(
            collection_revision(&path, Provider::Claude, &roots).unwrap(),
            ArchiveRevision::default()
        );
        assert!(!path.exists());
        let retained = reconcile(
            &path,
            Provider::Claude,
            &roots,
            vec![session(
                "session",
                vec![response(Some("claude:receipt"), 100, 0)],
            )],
            &[],
        )
        .unwrap();
        for _ in 0..2 {
            assert_eq!(
                collection_revision(&path, Provider::Claude, &roots).unwrap(),
                retained.revision
            );
        }
        let writer = Connection::open(&path).unwrap();
        let before: String = writer
            .query_row("SELECT usage_json FROM session_usage_archive", [], |row| {
                row.get(0)
            })
            .unwrap();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        assert!(collection_revision(&path, Provider::Claude, &roots).is_err());
        writer.execute_batch("ROLLBACK").unwrap();
        let after: String = writer
            .query_row("SELECT usage_json FROM session_usage_archive", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(before, after);
        assert_eq!(
            collection_revision(&path, Provider::Claude, &roots).unwrap(),
            retained.revision
        );
    }

    #[test]
    fn legacy_archive_paths_cannot_attribute_responses_but_new_evidence_survives_restarts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.sqlite");
        let roots = [dir.path().join("claude/projects")];
        let observed = response(Some("claude:project-receipt"), 100, 0);
        reconcile(
            &path,
            Provider::Claude,
            &roots,
            vec![session("resumed", vec![observed.clone()])],
            &[],
        )
        .unwrap();
        // Simulate a version-one receipt produced before response-level cwd
        // was recorded. Its old session-level last cwd is not receipt evidence.
        let connection = Connection::open(&path).unwrap();
        let document: String = connection
            .query_row("SELECT usage_json FROM session_usage_archive", [], |row| {
                row.get(0)
            })
            .unwrap();
        let mut document: serde_json::Value = serde_json::from_str(&document).unwrap();
        document["responses"][0]
            .as_object_mut()
            .unwrap()
            .remove("project");
        document["project_path"] = serde_json::json!("/work/last-session-directory");
        connection
            .execute(
                "UPDATE session_usage_archive SET usage_json=?1",
                [document.to_string()],
            )
            .unwrap();
        drop(connection);

        let unknown = reconcile(&path, Provider::Claude, &roots, Vec::new(), &[]).unwrap();
        assert_eq!(count(&unknown), 1);
        assert_eq!(
            unknown.sessions[0].responses[0].project,
            ResponseProject::Unknown
        );
        assert!(unknown.sessions[0].project_path.is_none());
        let repaired = reconcile(
            &path,
            Provider::Claude,
            &roots,
            vec![session("resumed", vec![observed.clone()])],
            &[],
        )
        .unwrap();
        assert_eq!(repaired.sessions[0].responses[0].project, observed.project);
        assert_eq!(
            repaired.sessions[0].project_path.as_deref(),
            Some(Path::new("/work/project"))
        );

        let mut conflicting = observed.clone();
        conflicting.project = ResponseProject::Known("/work/another-project".into());
        conflicting.tokens.input = 150;
        let conflict = reconcile(
            &path,
            Provider::Claude,
            &roots,
            vec![session("resumed", vec![conflicting])],
            &[],
        )
        .unwrap();
        assert_eq!(count(&conflict), 1);
        assert_eq!(conflict.sessions[0].input_tokens, 150);
        assert_eq!(
            conflict.sessions[0].responses[0].project,
            ResponseProject::Ambiguous
        );
        for live in [Vec::new(), vec![session("resumed", vec![observed])]] {
            let retained = reconcile(&path, Provider::Claude, &roots, live, &[]).unwrap();
            assert_eq!(count(&retained), 1);
            assert_eq!(
                retained.sessions[0].responses[0].project,
                ResponseProject::Ambiguous
            );
            assert!(retained.sessions[0].project_path.is_none());
        }
    }

    #[test]
    fn legacy_claude_request_keys_reconcile_without_live_logs_and_survive_new_replays() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.sqlite");
        let roots = [dir.path().join("claude/projects")];
        let initial = reconcile(
            &path,
            Provider::Claude,
            &roots,
            vec![session("resumed", vec![response(Some("seed"), 100, 0)])],
            &[],
        )
        .unwrap();
        // Model a database written by the prior parser: optional request IDs
        // split one billable response into independently retained receipts.
        let old = session(
            "resumed",
            vec![
                response(Some(r#"claude:("msg_shared", "req_shared")"#), 100, 0),
                response(Some(r#"claude:("msg_shared", "")"#), 200, 1),
                response(Some(r#"claude:("msg_distinct", "req_shared")"#), 300, 2),
            ],
        );
        let connection = Connection::open(&path).unwrap();
        connection
            .execute(
                "UPDATE session_usage_archive SET usage_json=?1",
                [serde_json::to_string(&SessionDocument::from_usage(old)).unwrap()],
            )
            .unwrap();
        drop(connection);
        let recovered = reconcile(&path, Provider::Claude, &roots, Vec::new(), &[]).unwrap();
        assert_eq!(count(&recovered), 2);
        assert_eq!(recovered.sessions[0].input_tokens, 500);
        assert!(recovered.revision.sequence > initial.revision.sequence);
        let shared = recovered.sessions[0]
            .responses
            .iter()
            .find(|row| row.tokens.input == 200)
            .unwrap();
        assert_eq!(shared.timestamp, response(None, 0, 0).timestamp);
        assert_eq!(
            shared.dedup_key.as_deref(),
            Some(r#"claude:message:"msg_shared""#)
        );
        assert!(
            shared
                .dedup_aliases
                .contains(&r#"claude:("msg_shared", "req_shared")"#.into())
        );
        assert!(
            shared
                .dedup_aliases
                .contains(&r#"claude:("msg_shared", "")"#.into())
        );
        let repeated = reconcile(&path, Provider::Claude, &roots, Vec::new(), &[]).unwrap();
        assert_eq!(repeated.revision, recovered.revision);
        let updated = reconcile(
            &path,
            Provider::Claude,
            &roots,
            vec![session(
                "resumed",
                vec![response(Some(r#"claude:message:"msg_shared""#), 250, 5)],
            )],
            &[],
        )
        .unwrap();
        assert_eq!(count(&updated), 2);
        assert_eq!(updated.sessions[0].input_tokens, 550);
        let retained = reconcile(&path, Provider::Claude, &roots, Vec::new(), &[]).unwrap();
        assert_eq!(count(&retained), 2);
        assert_eq!(retained.sessions[0].input_tokens, 550);
        assert_eq!(retained.revision, updated.revision);
    }

    #[test]
    fn keyed_receipts_survive_disappearing_logs_and_repeated_scans() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.sqlite");
        let roots = [dir.path().join("claude/projects")];
        let live = vec![session(
            "original",
            vec![response(Some("claude:m1"), 100, 0)],
        )];
        let first = reconcile(&path, Provider::Claude, &roots, live.clone(), &[]).unwrap();
        assert_eq!(count(&first), 1);
        assert_eq!(first.retained_responses, 0);
        assert_eq!(first.revision.sequence, 1);
        let initial_revision = revision(&path, Provider::Claude, &roots).unwrap();
        assert_eq!(initial_revision, first.revision);
        assert_eq!(initial_revision.token.len(), 32);
        assert!(
            initial_revision
                .token
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit())
        );
        for _ in 0..3 {
            let repeat = reconcile(&path, Provider::Claude, &roots, live.clone(), &[]).unwrap();
            assert_eq!(repeat.sessions[0].input_tokens, 100);
            assert_eq!(count(&repeat), 1);
            assert_eq!(repeat.retained_responses, 0);
            assert_eq!(
                revision(&path, Provider::Claude, &roots).unwrap(),
                initial_revision
            );
        }
        let absent = reconcile(&path, Provider::Claude, &roots, Vec::new(), &[]).unwrap();
        assert_eq!(count(&absent), 1);
        assert_eq!(absent.retained_responses, 1);
        assert_eq!(absent.sessions[0].input_tokens, 100);
        assert_eq!(
            absent.sessions[0].project_path,
            Some(PathBuf::from("/work/project"))
        );
        assert_eq!(
            revision(&path, Provider::Claude, &roots).unwrap(),
            initial_revision
        );
    }

    #[test]
    fn copied_archives_get_distinct_tokens_when_their_history_diverges() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.sqlite");
        let fork = dir.path().join("fork.sqlite");
        let roots = [dir.path().join("source")];
        let first = reconcile(
            &path,
            Provider::Claude,
            &roots,
            vec![session("same", vec![response(Some("claude:same"), 100, 0)])],
            &[],
        )
        .unwrap();
        Connection::open(&path)
            .unwrap()
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
            .unwrap();
        std::fs::copy(&path, &fork).unwrap();
        assert_eq!(
            revision(&fork, Provider::Claude, &roots).unwrap(),
            first.revision
        );

        let original = reconcile(
            &path,
            Provider::Claude,
            &roots,
            vec![session("same", vec![response(Some("claude:same"), 200, 0)])],
            &[],
        )
        .unwrap();
        let diverged = reconcile(
            &fork,
            Provider::Claude,
            &roots,
            vec![session("same", vec![response(Some("claude:same"), 300, 0)])],
            &[],
        )
        .unwrap();
        assert_eq!(original.revision.sequence, 2);
        assert_eq!(diverged.revision.sequence, 2);
        assert_ne!(original.revision.token, first.revision.token);
        assert_ne!(diverged.revision.token, first.revision.token);
        assert_ne!(original.revision.token, diverged.revision.token);
        assert_eq!(original.sessions[0].input_tokens, 200);
        assert_eq!(diverged.sessions[0].input_tokens, 300);
    }

    #[test]
    fn streaming_updates_and_alias_bridges_keep_one_authoritative_receipt() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.sqlite");
        let roots = [dir.path().join("codex/sessions")];
        let native = response(Some("codex:response:r1"), 10, 3);
        let legacy = response(Some("codex:legacy:t1"), 100, 0);
        reconcile(
            &path,
            Provider::Codex,
            &roots,
            vec![
                session("native", vec![native]),
                session("replayed", vec![legacy]),
            ],
            &[],
        )
        .unwrap();
        let before = revision(&path, Provider::Codex, &roots).unwrap();
        let mut bridge = response(Some("codex:response:r1"), 150, 5);
        bridge.dedup_aliases.push("codex:legacy:t1".into());
        let output = reconcile(
            &path,
            Provider::Codex,
            &roots,
            vec![session("native", vec![bridge])],
            &[],
        )
        .unwrap();
        assert_eq!(count(&output), 1);
        assert_eq!(output.retained_responses, 0);
        assert_eq!(output.sessions[0].session_id, "native");
        assert_eq!(output.sessions[0].input_tokens, 150);
        assert_eq!(
            output.sessions[0].responses[0].timestamp,
            response(None, 0, 0).timestamp
        );
        let after = revision(&path, Provider::Codex, &roots).unwrap();
        assert!(after.sequence > before.sequence);
        assert_ne!(after.token, before.token);
        assert_eq!(after, output.revision);
        let retained = reconcile(&path, Provider::Codex, &roots, Vec::new(), &[]).unwrap();
        assert_eq!(count(&retained), 1);
        assert_eq!(retained.sessions[0].input_tokens, 150);
        let connection = Connection::open(&path).unwrap();
        let rows: i64 = connection
            .query_row("SELECT COUNT(*) FROM session_usage_archive", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(
            rows, 1,
            "alias bridge removes the now-redundant owning session"
        );
    }

    #[test]
    fn anonymous_receipts_stay_live_only_and_empty_queries_create_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("not-created/history.sqlite");
        let roots = [dir.path().join("source")];
        assert_eq!(
            revision(&path, Provider::Claude, &roots).unwrap(),
            ArchiveRevision::default()
        );
        let empty = reconcile(&path, Provider::Claude, &roots, Vec::new(), &[]).unwrap();
        assert_eq!(count(&empty), 0);
        assert!(!path.parent().unwrap().exists());
        let anonymous = vec![session("unidentified", vec![response(None, 12, 0)])];
        let output = reconcile(&path, Provider::Claude, &roots, anonymous, &[]).unwrap();
        assert_eq!(count(&output), 1);
        assert_eq!(output.issues, [ANONYMOUS_NOTICE]);
        assert!(
            path.exists(),
            "anonymous coverage needs a durable incompleteness marker"
        );
        let absent = reconcile(&path, Provider::Claude, &roots, Vec::new(), &[]).unwrap();
        assert_eq!(count(&absent), 0);
        assert_eq!(absent.issues, [ANONYMOUS_NOTICE]);

        let live = vec![session(
            "mixed",
            vec![response(Some("claude:known"), 25, 0), response(None, 12, 1)],
        )];
        for _ in 0..3 {
            let output = reconcile(&path, Provider::Claude, &roots, live.clone(), &[]).unwrap();
            assert_eq!(count(&output), 2);
            assert_eq!(output.sessions[0].input_tokens, 37);
        }
        let archived = reconcile(&path, Provider::Claude, &roots, Vec::new(), &[]).unwrap();
        assert_eq!(count(&archived), 1);
        assert_eq!(archived.sessions[0].input_tokens, 25);
    }

    #[test]
    fn provider_and_source_roots_are_isolated_but_root_order_is_irrelevant() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.sqlite");
        let a = dir.path().join("source-a");
        let b = dir.path().join("source-b");
        let roots = [a.clone(), b.clone()];
        reconcile(
            &path,
            Provider::Claude,
            &roots,
            vec![session(
                "shared-name",
                vec![response(Some("shared-id"), 100, 0)],
            )],
            &[],
        )
        .unwrap();
        let reversed = [b.clone(), a.clone(), b];
        let output = reconcile(&path, Provider::Claude, &reversed, Vec::new(), &[]).unwrap();
        assert_eq!(count(&output), 1);
        let normalized = [a.join("."), roots[1].join(".")];
        let saved = revision(&path, Provider::Claude, &roots).unwrap();
        assert_eq!(saved.sequence, 1);
        assert_eq!(
            revision(&path, Provider::Claude, &normalized).unwrap(),
            saved
        );
        let with_trailing_separators = [roots[1].join(""), a.join(""), a.clone()];
        assert_eq!(
            revision(&path, Provider::Claude, &with_trailing_separators).unwrap(),
            saved
        );
        for (provider, selected) in [
            (Provider::Claude, vec![a]),
            (Provider::Codex, roots.to_vec()),
        ] {
            let isolated = reconcile(&path, provider, &selected, Vec::new(), &[]).unwrap();
            assert_eq!(count(&isolated), 0);
            assert_eq!(
                revision(&path, provider, &selected).unwrap(),
                ArchiveRevision::default()
            );
        }
    }

    #[test]
    fn claude_selected_archives_include_prior_subsets_in_every_revision_and_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.sqlite");
        let legacy = dir.path().join(".claude/projects");
        let alternate = dir.path().join(".config/claude/projects");
        let selected = [legacy.clone(), alternate];
        reconcile(
            &path,
            Provider::Claude,
            std::slice::from_ref(&legacy),
            vec![session(
                "old-singleton",
                vec![response(Some("old"), 100, 0)],
            )],
            &[],
        )
        .unwrap();
        reconcile(
            &path,
            Provider::Claude,
            &selected,
            vec![session(
                "default-pair",
                vec![response(Some("pair"), 200, 0)],
            )],
            &[],
        )
        .unwrap();
        let original = snapshot(&path, Provider::Claude, &selected).unwrap();
        assert_eq!(original.revision.sequence, 2);
        for current in [
            revision(&path, Provider::Claude, &selected).unwrap(),
            collection_revision(&path, Provider::Claude, &selected).unwrap(),
        ] {
            assert_eq!(current, original.revision);
        }
        assert_eq!(
            selected_source_groups(&path, Provider::Claude, &selected).unwrap(),
            vec![vec![legacy.clone()], selected.to_vec()]
        );
        assert_eq!(
            selected_source_groups(&path, Provider::Claude, std::slice::from_ref(&legacy)).unwrap(),
            vec![vec![legacy.clone()]]
        );
        reconcile(
            &path,
            Provider::Claude,
            std::slice::from_ref(&legacy),
            vec![session(
                "new-singleton",
                vec![response(Some("new"), 300, 0)],
            )],
            &[],
        )
        .unwrap();
        let changed = snapshot(&path, Provider::Claude, &selected).unwrap();
        assert_eq!(changed.revision.sequence, 3);
        assert_ne!(changed.content_digest, original.content_digest);
        assert_eq!(
            collection_revision(&path, Provider::Claude, &selected).unwrap(),
            changed.revision
        );
    }

    #[test]
    fn claude_invalid_saved_source_roots_prevent_complete_archive_selection() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.sqlite");
        let selected = [dir.path().join("profile/projects")];
        reconcile(
            &path,
            Provider::Claude,
            &selected,
            vec![session("saved", vec![response(Some("saved"), 100, 0)])],
            &[],
        )
        .unwrap();
        let original = snapshot(&path, Provider::Claude, &selected).unwrap();
        let connection = Connection::open(&path).unwrap();
        let original_roots: String = connection
            .query_row("SELECT roots_json FROM session_usage_scopes", [], |row| {
                row.get(0)
            })
            .unwrap();
        // These are valid JSON arrays accepted by the database constraint,
        // but they cannot describe the scope identified by the saved key.
        for corrupted_roots in [
            "[null]".to_owned(),
            "[]".to_owned(),
            serde_json::to_string(&[dir.path().join("unselected/projects")]).unwrap(),
        ] {
            connection
                .execute(
                    "UPDATE session_usage_scopes SET roots_json=?1",
                    [&corrupted_roots],
                )
                .unwrap();
            assert!(
                selected_source_groups(&path, Provider::Claude, &selected).is_err(),
                "{corrupted_roots}"
            );
            assert!(revision(&path, Provider::Claude, &selected).is_err());
            assert!(snapshot(&path, Provider::Claude, &selected).is_err());
            assert!(collection_revision(&path, Provider::Claude, &selected).is_err());
        }
        connection
            .execute(
                "UPDATE session_usage_scopes SET roots_json=?1",
                [original_roots],
            )
            .unwrap();
        assert_eq!(
            snapshot(&path, Provider::Claude, &selected).unwrap(),
            original
        );
    }

    #[test]
    fn source_repairs_clear_diagnostics_but_missing_malformed_only_files_do_not() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.sqlite");
        let roots = [dir.path().join("source")];
        let sources = [roots[0].join("good.jsonl"), roots[0].join("bad.jsonl")];
        let live = vec![session("s1", vec![response(Some("claude:m1"), 100, 0)])];
        let issues = vec!["Native transcript contains a malformed usage record".into()];
        let policy = RetentionPolicy::default();
        super::reconcile(
            &path,
            Provider::Claude,
            &roots,
            live.clone(),
            &issues,
            &sources,
            &policy,
        )
        .unwrap();
        let retained = super::reconcile(
            &path,
            Provider::Claude,
            &roots,
            Vec::new(),
            &[],
            &[],
            &policy,
        )
        .unwrap();
        assert_eq!(retained.issues, issues);
        let restored = super::reconcile(
            &path,
            Provider::Claude,
            &roots,
            live.clone(),
            &[],
            &sources[..1],
            &policy,
        )
        .unwrap();
        assert_eq!(restored.issues, issues);
        assert_eq!(restored.retained_responses, 0);
        assert_eq!(
            revision(&path, Provider::Claude, &roots).unwrap().sequence,
            1
        );
        let repaired = super::reconcile(
            &path,
            Provider::Claude,
            &roots,
            live,
            &[],
            &sources,
            &policy,
        )
        .unwrap();
        assert_eq!(repaired.issues, [] as [String; 0]);
        assert_eq!(
            revision(&path, Provider::Claude, &roots).unwrap().sequence,
            2
        );
    }

    #[test]
    fn clean_known_files_cannot_recover_an_undiscovered_source() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.sqlite");
        let roots = [dir.path().join("source")];
        let good = roots[0].join("good.jsonl");
        let live = vec![session("good", vec![response(Some("claude:good"), 200, 0)])];
        let policy = RetentionPolicy::default();
        let issues = vec![
            "Cannot inspect unavailable directory".to_string(),
            DISCOVERY_NOTICE.to_string(),
        ];
        let incomplete = super::reconcile(
            &path,
            Provider::Claude,
            &roots,
            live.clone(),
            &issues,
            std::slice::from_ref(&good),
            &policy,
        )
        .unwrap();
        assert_eq!(incomplete.revision.sequence, 1);
        // The failed directory disappears. A clean parse of every discovered
        // file cannot establish that the undiscovered usage was ever recovered.
        for _ in 0..2 {
            let remaining = super::reconcile(
                &path,
                Provider::Claude,
                &roots,
                live.clone(),
                &[],
                std::slice::from_ref(&good),
                &policy,
            )
            .unwrap();
            assert_eq!(count(&remaining), 1);
            assert_eq!(remaining.retained_responses, 0);
            assert_eq!(remaining.issues, vec![DISCOVERY_NOTICE]);
            assert_eq!(remaining.revision.sequence, 2);
        }
    }

    #[test]
    fn first_malformed_only_scan_preserves_coverage_until_its_source_is_repaired() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("new/history.sqlite");
        let roots = [dir.path().join("source")];
        let bad = roots[0].join("bad.jsonl");
        let good = roots[0].join("good.jsonl");
        let policy = RetentionPolicy::default();
        let issues = vec!["bad.jsonl contains a malformed usage record".to_string()];
        let first = super::reconcile(
            &path,
            Provider::Claude,
            &roots,
            Vec::new(),
            &issues,
            std::slice::from_ref(&bad),
            &policy,
        )
        .unwrap();
        assert!(path.exists());
        assert_eq!(count(&first), 0);
        assert_eq!(first.issues, issues);
        assert_eq!(first.revision.sequence, 1);

        let missing = super::reconcile(
            &path,
            Provider::Claude,
            &roots,
            Vec::new(),
            &[],
            &[],
            &policy,
        )
        .unwrap();
        assert_eq!(missing.issues, issues);
        assert_eq!(missing.revision, first.revision);

        let good_usage = session("good", vec![response(Some("claude:good"), 200, 0)]);
        let unrelated = super::reconcile(
            &path,
            Provider::Claude,
            &roots,
            vec![good_usage.clone()],
            &[],
            std::slice::from_ref(&good),
            &policy,
        )
        .unwrap();
        assert_eq!(count(&unrelated), 1);
        assert_eq!(unrelated.issues, issues);
        assert_eq!(unrelated.retained_responses, 0);

        let repaired = super::reconcile(
            &path,
            Provider::Claude,
            &roots,
            vec![
                good_usage,
                session("bad", vec![response(Some("claude:repaired"), 100, 1)]),
            ],
            &[],
            &[good, bad],
            &policy,
        )
        .unwrap();
        assert_eq!(count(&repaired), 2);
        assert_eq!(repaired.issues, [] as [String; 0]);
        assert_eq!(repaired.retained_responses, 0);
        assert_eq!(repaired.revision.sequence, 3);
    }

    #[test]
    fn concurrent_scans_merge_without_lost_receipts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.sqlite");
        let roots = [dir.path().join("source")];
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(3));
        let workers: Vec<_> = (0..2)
            .map(|index| {
                let path = path.clone();
                let roots = roots.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    reconcile(
                        &path,
                        Provider::Claude,
                        &roots,
                        vec![session(
                            "same-session",
                            vec![response(Some(&format!("claude:m{index}")), 100, index)],
                        )],
                        &[],
                    )
                    .unwrap();
                })
            })
            .collect();
        barrier.wait();
        for worker in workers {
            worker.join().unwrap();
        }
        let output = reconcile(&path, Provider::Claude, &roots, Vec::new(), &[]).unwrap();
        assert_eq!(count(&output), 2);
        assert_eq!(output.sessions[0].input_tokens, 200);
        assert_eq!(
            revision(&path, Provider::Claude, &roots).unwrap().sequence,
            2
        );
    }

    #[test]
    fn incompatible_or_malformed_documents_are_never_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.sqlite");
        let roots = [dir.path().join("source")];
        let live = vec![session("s1", vec![response(Some("claude:m1"), 100, 0)])];
        let original = reconcile(&path, Provider::Claude, &roots, live.clone(), &[]).unwrap();
        let connection = Connection::open(&path).unwrap();
        connection
            .execute("UPDATE session_usage_archive SET document_version=2", [])
            .unwrap();
        assert!(reconcile(&path, Provider::Claude, &roots, live.clone(), &[]).is_err());
        assert_eq!(
            revision(&path, Provider::Claude, &roots).unwrap(),
            original.revision
        );
        connection
            .execute(
                "UPDATE session_usage_archive SET document_version=1, usage_json='{}'",
                [],
            )
            .unwrap();
        assert!(reconcile(&path, Provider::Claude, &roots, live, &[]).is_err());
        let stored: String = connection
            .query_row("SELECT usage_json FROM session_usage_archive", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(stored, "{}");
    }

    #[test]
    fn failed_archive_writes_roll_back_the_entire_reconciliation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.sqlite");
        let roots = [dir.path().join("source")];
        let live = vec![session("s1", vec![response(Some("claude:m1"), 100, 0)])];
        let original = reconcile(&path, Provider::Claude, &roots, live, &[]).unwrap();
        let connection = Connection::open(&path).unwrap();
        connection.execute_batch("CREATE TRIGGER reject_session_write BEFORE INSERT ON session_usage_archive BEGIN SELECT RAISE(ABORT, 'simulated write failure'); END;").unwrap();
        let append = vec![session("s2", vec![response(Some("claude:m2"), 200, 1)])];
        assert!(reconcile(&path, Provider::Claude, &roots, append, &[]).is_err());
        assert_eq!(
            revision(&path, Provider::Claude, &roots).unwrap(),
            original.revision
        );
        let retained = reconcile(&path, Provider::Claude, &roots, Vec::new(), &[]).unwrap();
        assert_eq!(count(&retained), 1);
        assert_eq!(retained.sessions[0].input_tokens, 100);
    }

    #[test]
    fn age_and_size_retention_remove_receipts_and_invalidate_report_caches() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.sqlite");
        let roots = [dir.path().join("source")];
        let mut undated = response(Some("claude:undated"), 200, 0);
        undated.timestamp = None;
        let live = vec![session(
            "s1",
            vec![
                response(Some("claude:old"), 100, 0),
                response(Some("claude:new"), 300, 5),
                undated,
            ],
        )];
        reconcile(&path, Provider::Claude, &roots, live, &[]).unwrap();
        let mut connection = Connection::open(&path).unwrap();
        let cutoff = response(None, 0, 1).timestamp.unwrap();
        let original_revision = revision(&path, Provider::Claude, &roots).unwrap();
        assert_eq!(original_revision.sequence, 1);
        let preview = crate::storage::HistoryStore::open(&path)
            .unwrap()
            .prune(&RetentionPolicy::default().with_max_size(1), true)
            .unwrap();
        assert_eq!(preview.session_receipts_deleted, 3);
        assert_eq!(
            revision(&path, Provider::Claude, &roots).unwrap(),
            original_revision
        );
        let transaction = connection.transaction().unwrap();
        assert_eq!(prune_before(&transaction, cutoff).unwrap(), 1);
        transaction.commit().unwrap();
        let age_revision = revision(&path, Provider::Claude, &roots).unwrap();
        assert_eq!(age_revision.sequence, 2);
        assert_ne!(age_revision.token, original_revision.token);
        let retained = reconcile(&path, Provider::Claude, &roots, Vec::new(), &[]).unwrap();
        assert_eq!(count(&retained), 2);
        assert_eq!(retained.sessions[0].input_tokens, 500);
        let transaction = connection.transaction().unwrap();
        assert_eq!(prune_oldest(&transaction, 1).unwrap(), 1);
        transaction.commit().unwrap();
        let size_revision = revision(&path, Provider::Claude, &roots).unwrap();
        assert_eq!(size_revision.sequence, 3);
        assert_ne!(size_revision.token, age_revision.token);
        let retained = reconcile(&path, Provider::Claude, &roots, Vec::new(), &[]).unwrap();
        assert_eq!(count(&retained), 1);
        assert_eq!(
            retained.sessions[0].responses[0].dedup_key.as_deref(),
            Some("claude:new")
        );
        let transaction = connection.transaction().unwrap();
        assert_eq!(prune_oldest(&transaction, 100).unwrap(), 1);
        transaction.commit().unwrap();
        let cleared_revision = revision(&path, Provider::Claude, &roots).unwrap();
        assert_eq!(cleared_revision.sequence, 4);
        assert_ne!(cleared_revision.token, size_revision.token);
        let empty = reconcile(&path, Provider::Claude, &roots, Vec::new(), &[]).unwrap();
        assert_eq!(count(&empty), 0);
        assert_eq!(
            revision(&path, Provider::Claude, &roots).unwrap(),
            cleared_revision
        );
    }

    #[test]
    fn ingest_retention_keeps_live_history_but_does_not_reimport_expired_receipts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.sqlite");
        let roots = [dir.path().join("source")];
        let mut old = response(Some("claude:old"), 100, 0);
        old.timestamp = Some(Utc::now() - chrono::Duration::days(10));
        let mut current = response(Some("claude:current"), 200, 0);
        current.timestamp = Some(Utc::now() - chrono::Duration::minutes(1));
        let live = vec![session("s1", vec![old, current])];
        reconcile(&path, Provider::Claude, &roots, live.clone(), &[]).unwrap();
        let policy = RetentionPolicy::default().with_detailed_days(1);
        for _ in 0..2 {
            let result = super::reconcile(
                &path,
                Provider::Claude,
                &roots,
                live.clone(),
                &[],
                &roots,
                &policy,
            )
            .unwrap();
            assert_eq!(
                count(&result),
                2,
                "retention does not hide existing live receipts"
            );
            assert!(result.issues.iter().any(|issue| issue == RETENTION_NOTICE));
            assert_eq!(
                revision(&path, Provider::Claude, &roots).unwrap().sequence,
                2
            );
        }
        let archived = super::reconcile(
            &path,
            Provider::Claude,
            &roots,
            Vec::new(),
            &[],
            &[],
            &policy,
        )
        .unwrap();
        assert_eq!(count(&archived), 1);
        assert_eq!(archived.sessions[0].input_tokens, 200);
        assert_eq!(archived.retained_responses, 1);
        assert_eq!(
            revision(&path, Provider::Claude, &roots).unwrap().sequence,
            2
        );
    }

    #[test]
    fn initial_age_exclusion_retains_coverage_after_old_native_log_disappears() {
        for keep_recent in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("history.sqlite");
            let roots = [dir.path().join("source")];
            let old_source = roots[0].join("old.jsonl");
            let recent_source = roots[0].join("recent.jsonl");
            let mut old = response(Some("claude:old"), 100, 0);
            old.timestamp = Some(Utc::now() - chrono::Duration::days(10));
            let mut recent = response(Some("claude:recent"), 200, 0);
            recent.timestamp = Some(Utc::now());
            let recent = session("recent", vec![recent]);
            let mut live = vec![session("old", vec![old])];
            let mut sources = vec![old_source];
            if keep_recent {
                live.push(recent.clone());
                sources.push(recent_source.clone());
            }
            let policy = RetentionPolicy::default().with_detailed_days(1);
            for _ in 0..2 {
                let observed = super::reconcile(
                    &path,
                    Provider::Claude,
                    &roots,
                    live.clone(),
                    &[],
                    &sources,
                    &policy,
                )
                .unwrap();
                assert_eq!(count(&observed), if keep_recent { 2 } else { 1 });
                assert_eq!(observed.retained_responses, 0);
                assert_eq!(observed.revision.sequence, 1);
                assert!(
                    observed
                        .issues
                        .iter()
                        .any(|issue| issue == RETENTION_NOTICE)
                );
            }
            let remaining = if keep_recent {
                vec![recent]
            } else {
                Vec::new()
            };
            let remaining_sources = if keep_recent {
                vec![recent_source]
            } else {
                Vec::new()
            };
            let after_deletion = super::reconcile(
                &path,
                Provider::Claude,
                &roots,
                remaining,
                &[],
                &remaining_sources,
                &policy,
            )
            .unwrap();
            assert_eq!(count(&after_deletion), usize::from(keep_recent));
            assert_eq!(after_deletion.retained_responses, 0);
            assert_eq!(after_deletion.revision.sequence, 1);
            assert!(
                after_deletion
                    .issues
                    .iter()
                    .any(|issue| issue == RETENTION_NOTICE),
                "absence of an age-excluded receipt must not look like complete history"
            );
        }
    }

    #[test]
    fn ingest_expiry_limits_retained_session_span_to_remaining_receipts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.sqlite");
        let roots = [dir.path().join("source")];
        let now = Utc::now();
        let mut old = response(Some("claude:old"), 100, 0);
        old.timestamp = Some(now - chrono::Duration::days(10));
        let start = now - chrono::Duration::hours(5);
        let end = now - chrono::Duration::hours(1);
        let mut recent_start = response(Some("claude:start"), 200, 0);
        recent_start.timestamp = Some(start);
        let mut recent_end = response(Some("claude:end"), 300, 0);
        recent_end.timestamp = Some(end);
        let mut undated = response(Some("claude:undated"), 400, 0);
        undated.timestamp = None;
        reconcile(
            &path,
            Provider::Claude,
            &roots,
            vec![
                session("dated", vec![old.clone(), recent_start, recent_end]),
                session("undated", vec![undated]),
            ],
            &[],
        )
        .unwrap();
        // Another expired receipt gives the undated session a former span.
        old.dedup_key = Some("claude:another-old".into());
        reconcile(
            &path,
            Provider::Claude,
            &roots,
            vec![session("undated", vec![old])],
            &[],
        )
        .unwrap();
        let policy = RetentionPolicy::default().with_detailed_days(1);
        for _ in 0..2 {
            let retained = super::reconcile(
                &path,
                Provider::Claude,
                &roots,
                Vec::new(),
                &[],
                &[],
                &policy,
            )
            .unwrap();
            assert_eq!(count(&retained), 3);
            assert_eq!(retained.retained_responses, 3);
            assert_eq!(retained.revision.sequence, 3);
            let dated = retained
                .sessions
                .iter()
                .find(|session| session.session_id == "dated")
                .unwrap();
            assert_eq!(dated.started_at, Some(start));
            assert_eq!(dated.ended_at, Some(end));
            assert_eq!(dated.input_tokens, 500);
            let undated = retained
                .sessions
                .iter()
                .find(|session| session.session_id == "undated")
                .unwrap();
            assert!(undated.started_at.is_none());
            assert!(undated.ended_at.is_none());
            assert_eq!(undated.input_tokens, 400);
        }
    }
}
