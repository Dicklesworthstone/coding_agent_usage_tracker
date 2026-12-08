//! Bounded export reads from one pinned `SQLite` snapshot.

use chrono::{DateTime, Utc};
use rusqlite::{Transaction, params};

use super::{HistoryStore, StoredSnapshot, map_row, parse_timestamp};
use crate::core::provider::Provider;
use crate::error::{CautError, Result};
use crate::storage::multi_account::{
    StoredUsageSnapshot, decode_stored_usage, map_legacy_usage_row,
};

const PAGE_SIZE: u16 = 128;

/// An indexed row and the complete observation, or explicit legacy fallback.
#[derive(Debug, Clone)]
pub struct ExportSnapshot {
    pub snapshot: StoredSnapshot,
    pub usage: StoredUsageSnapshot,
}

/// At most one page of decoded observations is resident, regardless of history size.
pub struct ExportSnapshots<'a> {
    transaction: Transaction<'a>,
    from: (i64, u32),
    to: (i64, u32),
    before: Option<(i64, u32, i64)>,
    remaining: usize,
    buffered: std::vec::IntoIter<ExportSnapshot>,
    finished: bool,
}

fn read_error(error: impl std::fmt::Display) -> CautError {
    CautError::Other(anyhow::anyhow!("read history export: {error}"))
}

impl HistoryStore {
    /// Pin the database before any export reads, including empty selections.
    /// Writers and retention can continue in WAL mode without changing later pages.
    pub(crate) fn export_snapshots(
        &self,
        providers: &[Provider],
        account: Option<&str>,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
        limit: Option<usize>,
    ) -> Result<ExportSnapshots<'_>> {
        if from > to {
            return Err(CautError::Config("Invalid history export bounds".into()));
        }
        // Only sortable metadata lives in temporary storage. Full documents
        // are read after filtering and limiting, one bounded page at a time.
        self.conn
            .execute_batch("PRAGMA temp_store=FILE; PRAGMA temp.cache_size=-2048;")
            .map_err(read_error)?;
        let transaction = self.conn.unchecked_transaction().map_err(read_error)?;
        let _: i64 = transaction
            .query_row("SELECT COUNT(*) FROM schema_migrations", [], |row| {
                row.get(0)
            })
            .map_err(read_error)?;
        let account_id = match (account, providers) {
            (Some(selector), [provider]) => self.require_history_account(*provider, selector)?,
            (Some(_), _) => {
                return Err(CautError::Config(
                    "An account export requires exactly one provider".into(),
                ));
            }
            (None, _) => None,
        };
        transaction
            .execute_batch(
                "CREATE TEMP TABLE caut_export_selection (
                fetched_seconds INTEGER NOT NULL,
                fetched_nanos INTEGER NOT NULL,
                snapshot_id INTEGER NOT NULL,
                PRIMARY KEY (fetched_seconds DESC, fetched_nanos DESC, snapshot_id DESC)
             ) WITHOUT ROWID;",
            )
            .map_err(read_error)?;
        if limit != Some(0) {
            index_selection(&transaction, providers, account, account_id.as_deref())?;
        }
        Ok(ExportSnapshots {
            transaction,
            from: (from.timestamp(), from.timestamp_subsec_nanos()),
            to: (to.timestamp(), to.timestamp_subsec_nanos()),
            before: None,
            remaining: limit.unwrap_or(usize::MAX),
            buffered: Vec::new().into_iter(),
            finished: false,
        })
    }
}

/// RFC 3339 offsets and nanoseconds must keep Chrono's exact ordering. `SQLite`'s
/// date functions round sub-millisecond values; text order misorders offsets.
/// Normalize each selected provider's small index record once, without ever
/// loading its document until the SQL date/limit selection admits that row.
fn index_selection(
    transaction: &Transaction<'_>,
    providers: &[Provider],
    account: Option<&str>,
    account_id: Option<&str>,
) -> Result<()> {
    let providers = serde_json::to_string(
        &providers
            .iter()
            .map(|provider| provider.cli_name())
            .collect::<Vec<_>>(),
    )?;
    // Bind a registry ID whenever available. Legacy email matches apply only
    // to unlinked rows. Apply this predicate before date parsing or row limits.
    let (predicate, binding) = match (account_id, account) {
        (Some(id), _) => (" AND account_id = ?2", Some(id)),
        (None, Some(email)) => (
            " AND account_id IS NULL AND account_email = ?2",
            Some(email),
        ),
        (None, None) => ("", None),
    };
    let sql = format!(
        "SELECT id, fetched_at FROM usage_snapshots
         WHERE provider IN (SELECT value FROM json_each(?1)){predicate}"
    );
    let mut source = transaction.prepare(&sql).map_err(read_error)?;
    let mut insert = transaction
        .prepare(
            "INSERT INTO temp.caut_export_selection(fetched_seconds, fetched_nanos, snapshot_id)
         VALUES (?1, ?2, ?3)",
        )
        .map_err(read_error)?;
    let mut rows = source
        .query(rusqlite::params_from_iter(
            std::iter::once(providers.as_str()).chain(binding),
        ))
        .map_err(read_error)?;
    while let Some(row) = rows.next().map_err(read_error)? {
        let id: i64 = row.get(0).map_err(read_error)?;
        let timestamp = parse_timestamp(&row.get::<_, String>(1).map_err(read_error)?)?;
        insert
            .execute(params![
                timestamp.timestamp(),
                timestamp.timestamp_subsec_nanos(),
                id
            ])
            .map_err(read_error)?;
    }
    Ok(())
}

impl ExportSnapshots<'_> {
    fn read_page(&mut self) -> Result<Vec<ExportSnapshot>> {
        let limit = u16::try_from(self.remaining)
            .unwrap_or(u16::MAX)
            .min(PAGE_SIZE);
        let (seconds, nanos, id) = self.before.unwrap_or((self.to.0, self.to.1, i64::MAX));
        let comparison = if self.before.is_some() { "<" } else { "<=" };
        let sql = format!(
            "WITH selected AS MATERIALIZED (
                SELECT fetched_seconds, fetched_nanos, snapshot_id
                FROM temp.caut_export_selection
                WHERE (fetched_seconds, fetched_nanos, snapshot_id) {comparison} (?1, ?2, ?3)
                    AND (fetched_seconds, fetched_nanos) >= (?4, ?5)
                ORDER BY fetched_seconds DESC, fetched_nanos DESC, snapshot_id DESC LIMIT ?6
             )
             SELECT s.id, s.provider, s.fetched_at, s.source,
                s.primary_used_pct, s.primary_window_minutes, s.primary_resets_at,
                s.secondary_used_pct, s.secondary_window_minutes, s.secondary_resets_at,
                s.tertiary_used_pct, s.tertiary_window_minutes, s.tertiary_resets_at,
                s.cost_today_usd, s.cost_mtd_usd, s.credits_remaining,
                s.account_email, s.account_org, s.fetch_duration_ms, s.created_at,
                s.fetched_at,
                s.primary_used_pct, s.primary_window_minutes, s.primary_resets_at,
                s.secondary_used_pct, s.secondary_window_minutes, s.secondary_resets_at,
                s.tertiary_used_pct, s.tertiary_window_minutes, s.tertiary_resets_at,
                s.account_email, s.account_org, s.usage_json,
                selected.fetched_seconds, selected.fetched_nanos
             FROM selected JOIN usage_snapshots s ON s.id = selected.snapshot_id
             ORDER BY selected.fetched_seconds DESC, selected.fetched_nanos DESC, s.id DESC",
        );
        let mut statement = self.transaction.prepare_cached(&sql).map_err(read_error)?;
        let mut rows = statement
            .query(params![seconds, nanos, id, self.from.0, self.from.1, limit,])
            .map_err(read_error)?;
        let mut page = Vec::with_capacity(usize::from(limit));
        let mut before = None;
        while let Some(row) = rows.next().map_err(read_error)? {
            let snapshot = map_row(row).map_err(read_error)?;
            let legacy = map_legacy_usage_row(row, 20).map_err(read_error)?;
            let document: Option<String> = row.get(32).map_err(read_error)?;
            let usage = decode_stored_usage(legacy, document.as_deref())?;
            before = Some((
                row.get(33).map_err(read_error)?,
                row.get(34).map_err(read_error)?,
                snapshot.id,
            ));
            page.push(ExportSnapshot { snapshot, usage });
        }
        self.remaining -= page.len();
        self.before = before;
        Ok(page)
    }
}

impl Iterator for ExportSnapshots<'_> {
    type Item = Result<ExportSnapshot>;

    fn next(&mut self) -> Option<Self::Item> {
        if let Some(snapshot) = self.buffered.next() {
            return Some(Ok(snapshot));
        }
        if self.finished || self.remaining == 0 {
            return None;
        }
        match self.read_page() {
            Ok(page) => {
                self.finished = page.is_empty();
                self.buffered = page.into_iter();
                self.buffered.next().map(Ok)
            }
            Err(error) => {
                self.finished = true;
                Some(Err(error))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::models::{RateWindow, UsageSnapshot};
    use chrono::{Duration, FixedOffset};

    fn usage(at: DateTime<Utc>) -> UsageSnapshot {
        UsageSnapshot {
            updated_at: at,
            primary: Some(RateWindow::new(25.0)),
            ..UsageSnapshot::empty()
        }
    }

    fn observed_at() -> DateTime<Utc> {
        parse_timestamp("2026-11-30T12:00:00Z").unwrap()
    }

    #[test]
    fn pages_preserve_full_precision_offset_order_and_ties_at_the_limit() {
        let store = HistoryStore::open_in_memory().unwrap();
        let at = observed_at();
        let mut expected = Vec::new();
        for index in 0..(PAGE_SIZE * 3 + 17) {
            let timestamp = at + Duration::nanoseconds(i64::from(index % 3));
            let provider = if index % 2 == 0 {
                Provider::Claude
            } else {
                Provider::Codex
            };
            let id = store.record_snapshot(&usage(timestamp), &provider).unwrap();
            // Equivalent instants have different textual dates, offsets and
            // fractions. The usage document remains in normalized UTC.
            let offset =
                FixedOffset::east_opt(if index % 2 == 0 { 50_400 } else { -39_600 }).unwrap();
            store
                .conn
                .execute(
                    "UPDATE usage_snapshots SET fetched_at=?1 WHERE id=?2",
                    params![timestamp.with_timezone(&offset).to_rfc3339(), id],
                )
                .unwrap();
            if timestamp > at {
                expected.push((timestamp, id));
            }
        }
        expected.sort_by_key(|entry| std::cmp::Reverse(*entry));
        let from = at + Duration::nanoseconds(1);
        let to = at + Duration::nanoseconds(2);
        for limit in [
            None,
            Some(usize::from(PAGE_SIZE)),
            Some(usize::from(PAGE_SIZE) + 1),
            Some(0),
        ] {
            let actual = store
                .export_snapshots(&[Provider::Claude, Provider::Codex], None, from, to, limit)
                .unwrap()
                .map(|entry| {
                    let entry = entry.unwrap();
                    assert!(entry.usage.complete);
                    assert_eq!(entry.usage.usage.updated_at, entry.snapshot.fetched_at);
                    (entry.snapshot.fetched_at, entry.snapshot.id)
                })
                .collect::<Vec<_>>();
            assert_eq!(
                actual,
                expected[..limit.unwrap_or(expected.len()).min(expected.len())]
            );
        }
    }

    #[test]
    fn documents_are_decoded_only_for_the_selected_page_and_limit() {
        let store = HistoryStore::open_in_memory().unwrap();
        let at = observed_at();
        let outside_date = store
            .record_snapshot(&usage(at - Duration::days(1)), &Provider::Claude)
            .unwrap();
        let outside_provider = store.record_snapshot(&usage(at), &Provider::Codex).unwrap();
        let beyond_limit = store
            .record_snapshot(&usage(at), &Provider::Claude)
            .unwrap();
        for _ in 0..PAGE_SIZE {
            store
                .record_snapshot(&usage(at), &Provider::Claude)
                .unwrap();
        }
        store
            .conn
            .execute(
                "UPDATE usage_snapshots SET usage_json='corrupt' WHERE id IN (?1, ?2, ?3)",
                params![outside_date, outside_provider, beyond_limit],
            )
            .unwrap();
        let selected = store
            .export_snapshots(
                &[Provider::Claude],
                None,
                at,
                at,
                Some(usize::from(PAGE_SIZE)),
            )
            .unwrap()
            .collect::<Result<Vec<_>>>()
            .unwrap();
        assert_eq!(selected.len(), usize::from(PAGE_SIZE));
        let mut unlimited = store
            .export_snapshots(&[Provider::Claude], None, at, at, None)
            .unwrap();
        for _ in 0..PAGE_SIZE {
            assert!(unlimited.next().unwrap().is_ok());
        }
        assert!(unlimited.next().unwrap().is_err());
        assert!(unlimited.next().is_none());
        drop(unlimited);
        assert_eq!(
            store
                .export_snapshots(&[Provider::Codex], None, at, at, Some(0))
                .unwrap()
                .count(),
            0
        );
    }

    #[test]
    fn export_snapshot_survives_updates_inserts_and_cleanup_between_pages() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("history.sqlite");
        let store = HistoryStore::open(&path).unwrap();
        let writer = HistoryStore::open(&path).unwrap();
        let at = Utc::now() - Duration::days(2);
        let mut expected = Vec::new();
        for _ in 0..(PAGE_SIZE * 2 + 9) {
            expected.push(
                store
                    .record_snapshot(&usage(at), &Provider::Claude)
                    .unwrap(),
            );
        }
        expected.reverse();
        let mut export = store
            .export_snapshots(&[Provider::Claude], None, at, at, None)
            .unwrap();
        // The snapshot is already pinned before its first document page.
        writer
            .record_snapshot(&usage(at), &Provider::Claude)
            .unwrap();
        writer
            .conn
            .execute(
                "UPDATE usage_snapshots SET usage_json='changed after export began' WHERE id=?1",
                [expected[0]],
            )
            .unwrap();
        let mut actual = export
            .by_ref()
            .take(usize::from(PAGE_SIZE))
            .map(|entry| entry.unwrap().snapshot.id)
            .collect::<Vec<_>>();
        assert_eq!(writer.cleanup(1).unwrap(), expected.len() + 1);
        actual.extend(export.by_ref().map(|entry| entry.unwrap().snapshot.id));
        drop(export);
        assert_eq!(actual, expected);
        assert!(
            store
                .get_snapshots(&Provider::Claude, at, at)
                .unwrap()
                .is_empty()
        );
        // Transaction rollback also removes its private temporary selection.
        assert_eq!(
            store
                .export_snapshots(&[Provider::Claude], None, at, at, None)
                .unwrap()
                .count(),
            0
        );
    }
}
