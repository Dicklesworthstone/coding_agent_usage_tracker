//! Account-selection audit and its read-only viewer.

use std::fmt::Write as _;
use std::path::Path;

use chrono::{DateTime, Duration, NaiveDate, Utc};
use clap::Subcommand;
use serde::Serialize;

use crate::cli::OutputFormat;
use crate::core::provider::Provider;
use crate::error::{CautError, Result};
use crate::render::safe_text;
use crate::storage::switches::{
    AuditAccount, SwitchContext, SwitchEvent, SwitchFilter, TokenSwitchAttempt,
};
use crate::storage::{AppPaths, HistoryStore, TokenAccount, TokenAccountStore};

const NOTE: &str = "caut_default events change caut's saved selection; native_login events are \
    confirmed observations of a provider CLI login change. Pending events have an unconfirmed \
    outcome after an interrupted operation. No credential contents are recorded.";

#[derive(Debug, Subcommand)]
pub enum SwitchCommand {
    /// Inspect account switches and failed selection attempts without fetching providers
    Log {
        /// Filter by provider
        #[arg(long)]
        provider: Option<String>,

        /// Look back by duration (60m, 24h, 7d, 4w), or use an RFC3339 timestamp / UTC date
        #[arg(long, default_value = "7d")]
        since: String,

        /// Maximum events to return (1-10000)
        #[arg(long, default_value_t = 100, value_parser = clap::value_parser!(u32).range(1..=10000))]
        limit: u32,
    },
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SwitchOutput {
    schema_version: &'static str,
    command: &'static str,
    generated_at: DateTime<Utc>,
    since: DateTime<Utc>,
    events: Vec<SwitchEvent>,
    note: &'static str,
}

/// Display durable account selection history in human, Markdown or JSON form.
///
/// # Errors
/// Returns invalid-filter, database or serialization errors. Missing history
/// produces an empty result without creating storage.
pub fn execute(command: &SwitchCommand, format: OutputFormat, pretty: bool) -> Result<()> {
    let SwitchCommand::Log {
        provider,
        since,
        limit,
    } = command;
    let now = Utc::now();
    let filter = SwitchFilter {
        provider: provider
            .as_deref()
            .map(Provider::from_cli_name)
            .transpose()?,
        since: parse_since(since, now)?,
        until: now,
        limit: *limit,
    };
    let output = read_output(&AppPaths::new().history_db_file(), &filter)?;
    match format {
        OutputFormat::Json => {
            let json = if pretty {
                serde_json::to_string_pretty(&output)?
            } else {
                serde_json::to_string(&output)?
            };
            println!("{json}");
        }
        OutputFormat::Human | OutputFormat::Md => {
            print!("{}", render_text(&output, format == OutputFormat::Md));
        }
    }
    Ok(())
}

fn read_output(path: &Path, filter: &SwitchFilter) -> Result<SwitchOutput> {
    let events = HistoryStore::open_read_only(path)?
        .map(|store| store.switch_history().list(filter))
        .transpose()?
        .unwrap_or_default();
    Ok(SwitchOutput {
        schema_version: "caut.v1",
        command: "switch log",
        generated_at: filter.until,
        since: filter.since,
        events,
        note: NOTE,
    })
}

fn parse_since(value: &str, now: DateTime<Utc>) -> Result<DateTime<Utc>> {
    let invalid = || {
        CautError::Config(
        "--since must be a positive duration (60m, 24h, 7d, 4w), an RFC3339 timestamp, or a UTC date in the past".into(),
    )
    };
    let value = value.trim();
    let absolute = DateTime::parse_from_rfc3339(value)
        .map(|at| at.with_timezone(&Utc))
        .ok()
        .or_else(|| {
            NaiveDate::parse_from_str(value, "%Y-%m-%d")
                .ok()?
                .and_hms_opt(0, 0, 0)
                .map(|at| at.and_utc())
        });
    if let Some(at) = absolute {
        return (at <= now).then_some(at).ok_or_else(invalid);
    }
    let (digits, multiplier) = [("m", 60), ("h", 3600), ("d", 86_400), ("w", 604_800)]
        .into_iter()
        .find_map(|(suffix, multiplier)| {
            value
                .strip_suffix(suffix)
                .map(|digits| (digits, multiplier))
        })
        .ok_or_else(invalid)?;
    let amount = digits
        .parse::<i64>()
        .ok()
        .filter(|amount| *amount > 0)
        .ok_or_else(invalid)?;
    amount
        .checked_mul(multiplier)
        .and_then(Duration::try_seconds)
        .and_then(|duration| now.checked_sub_signed(duration))
        .ok_or_else(invalid)
}

fn display_account(account: Option<&AuditAccount>, fallback: &str, markdown: bool) -> String {
    safe_text(
        account.map_or(fallback, |account| {
            account.label.as_deref().unwrap_or(&account.id)
        }),
        markdown,
    )
}

fn render_text(output: &SwitchOutput, markdown: bool) -> String {
    let mut text = if markdown {
        "# Account switch history\n\n"
    } else {
        "Account switch history\n\n"
    }
    .to_string();
    if output.events.is_empty() {
        text.push_str("No account switches match these filters.\n");
    }
    for event in &output.events {
        let from = display_account(
            event.from_account.as_ref(),
            "unknown / local discovery",
            markdown,
        );
        let fallback = if event.status == "succeeded" {
            "local discovery"
        } else {
            event
                .requested_account
                .as_deref()
                .unwrap_or("local discovery")
        };
        let to = display_account(event.to_account.as_ref(), fallback, markdown);
        let _ = writeln!(
            text,
            "- {}  {} [{}]  {from} → {to}  {} ({}/{})",
            event.timestamp.format("%Y-%m-%d %H:%M:%S UTC"),
            safe_text(&event.provider, markdown),
            event.scope,
            safe_text(&event.status, markdown),
            safe_text(&event.origin, markdown),
            safe_text(&event.trigger, markdown)
        );
        if let Some(quota) = &event.quota {
            let _ = writeln!(
                text,
                "  Required headroom: {:.1}%; selected headroom: {}",
                quota.minimum_remaining,
                quota
                    .to_remaining
                    .map_or_else(|| "unavailable".into(), |value| format!("{value:.1}%"))
            );
        }
        if let Some(code) = &event.failure_code {
            let _ = writeln!(text, "  Failure: {}", safe_text(code, markdown));
        }
    }
    let _ = writeln!(text, "\n{}", output.note);
    text
}

fn audit_account(account: &TokenAccount) -> AuditAccount {
    AuditAccount {
        id: account.id.clone(),
        label: Some(account.label.clone()),
    }
}

/// Inputs for one real saved-account change, shared by the CLI, rotation and MCP.
pub(crate) struct AuditedSelection<'a> {
    pub token_path: &'a Path,
    pub history_path: &'a Path,
    pub provider: Provider,
    pub requested_label: Option<&'a str>,
    pub context: SwitchContext,
}

impl AuditedSelection<'_> {
    /// A failed audit intent prevents the credential write. Once the file is
    /// committed, failure to finalize is reported explicitly and stays pending.
    pub fn apply<T>(
        &self,
        edit: impl FnOnce(&mut TokenAccountStore) -> Result<T>,
        after_save: impl FnOnce(),
    ) -> Result<T> {
        self.apply_guarded(|_| Ok(()), edit, after_save)
    }

    /// Evaluate automatic-selection prerequisites under the same writer lock
    /// as the mutation. A rejected prerequisite is not a switch attempt and
    /// does not manufacture a failed audit event on every monitor refresh.
    pub fn apply_guarded<T>(
        &self,
        guard: impl FnOnce(&TokenAccountStore) -> Result<()>,
        edit: impl FnOnce(&mut TokenAccountStore) -> Result<T>,
        after_save: impl FnOnce(),
    ) -> Result<T> {
        TokenAccountStore::with_locked_file(self.token_path, |store, target| {
            self.apply_locked(store, target, guard, edit, || Ok(()), after_save)
        })
    }

    /// Nonblocking automatic selection. `None` means a competing writer owns
    /// the credential file; the monitor can retry on its next ordinary poll.
    pub fn try_apply_guarded<T>(
        &self,
        guard: impl FnOnce(&TokenAccountStore) -> Result<()>,
        edit: impl FnOnce(&mut TokenAccountStore) -> Result<T>,
        before_save: impl FnOnce() -> Result<()>,
        after_save: impl FnOnce(),
    ) -> Result<Option<T>> {
        TokenAccountStore::try_with_locked_file(self.token_path, |store, target| {
            self.apply_locked(store, target, guard, edit, before_save, after_save)
        })
    }

    fn apply_locked<T>(
        &self,
        store: &mut TokenAccountStore,
        target: &Path,
        guard: impl FnOnce(&TokenAccountStore) -> Result<()>,
        edit: impl FnOnce(&mut TokenAccountStore) -> Result<T>,
        before_save: impl FnOnce() -> Result<()>,
        after_save: impl FnOnce(),
    ) -> Result<T> {
        guard(store)?;
        let original = store.data().clone();
        let previous = store.get_active(self.provider).map(audit_account);
        let requested = self
            .requested_label
            .and_then(|label| store.get_by_label(self.provider, label))
            .map(audit_account);
        let edited = edit(store);
        let selected = if edited.is_ok() {
            store.get_active(self.provider).map(audit_account)
        } else {
            requested
        };
        // Editing an inactive credential and idempotent selection do not
        // claim an account switch or manufacture an audit database.
        let audit = if edited.is_err() || previous != selected {
            let history = HistoryStore::open(self.history_path)?;
            let id = history
                .switch_history()
                .begin_token_switch(&TokenSwitchAttempt {
                    provider: self.provider,
                    previous: previous.as_ref(),
                    selected: selected.as_ref(),
                    requested_label: self.requested_label,
                    context: &self.context,
                })?;
            Some((history, id))
        } else {
            None
        };
        let result = match edited {
            Ok(result) => result,
            Err(error) => {
                finish_failed(audit.as_ref(), &error);
                return Err(error);
            }
        };
        if store.data() != &original {
            // Audit intent may wait for SQLite. Validate time-sensitive
            // automatic evidence again immediately before publishing.
            if let Err(error) = before_save() {
                finish_failed(audit.as_ref(), &error);
                return Err(error);
            }
            if let Err(error) = store.save_locked(target) {
                finish_failed(audit.as_ref(), &error);
                return Err(error);
            }
            after_save();
        }
        if let Some((history, id)) = audit {
            history.switch_history().finish_token_switch(id, None).map_err(|_| {
                    CautError::Config("The saved account selection changed, but its audit outcome could not be finalized. Inspect `caut switch log`; the event remains pending.".into())
                })?;
        }
        Ok(result)
    }
}

fn finish_failed(audit: Option<&(HistoryStore, i64)>, error: &CautError) {
    if let Some((history, id)) = audit
        && history
            .switch_history()
            .finish_token_switch(*id, Some(error.error_code()))
            .is_err()
    {
        tracing::warn!(
            event_id = id,
            "Failed account selection has an unconfirmed audit outcome"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn fixture() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let tokens = dir.path().join("tokens.json");
        let history = dir.path().join("history.db");
        TokenAccountStore::update(&tokens, |store| {
            store.add(
                Provider::Zai,
                TokenAccount::new("first", "first-private-credential"),
            )?;
            store.add(
                Provider::Zai,
                TokenAccount::new("second", "second-private-credential"),
            )
        })
        .unwrap();
        (dir, tokens, history)
    }

    fn select<'a>(tokens: &'a Path, history: &'a Path, label: &'a str) -> AuditedSelection<'a> {
        AuditedSelection {
            token_path: tokens,
            history_path: history,
            provider: Provider::Zai,
            requested_label: Some(label),
            context: SwitchContext::manual("cli", "use"),
        }
    }

    fn events(path: &Path) -> Vec<SwitchEvent> {
        let now = Utc::now();
        read_output(
            path,
            &SwitchFilter {
                provider: None,
                since: now - Duration::days(1),
                until: now,
                limit: 100,
            },
        )
        .unwrap()
        .events
    }

    #[test]
    fn switch_audit_intent_precedes_the_save_and_never_creates_observed_accounts() {
        let (_dir, tokens, history) = fixture();
        select(&tokens, &history, "second")
            .apply(
                |store| store.set_active(Provider::Zai, "second"),
                || {
                    let pending = events(&history);
                    assert_eq!(pending.len(), 1);
                    assert_eq!(pending[0].status, "pending");
                    assert_eq!(
                        TokenAccountStore::load(&tokens)
                            .unwrap()
                            .get_active(Provider::Zai)
                            .unwrap()
                            .label,
                        "second"
                    );
                },
            )
            .unwrap();
        let recorded = events(&history);
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].status, "succeeded");
        assert_eq!(recorded[0].scope, "caut_default");
        assert_eq!(
            recorded[0].from_account.as_ref().unwrap().label.as_deref(),
            Some("first")
        );
        assert_eq!(
            recorded[0].to_account.as_ref().unwrap().label.as_deref(),
            Some("second")
        );
        let connection = rusqlite::Connection::open(&history).unwrap();
        let accounts: i64 = connection
            .query_row("SELECT COUNT(*) FROM accounts", [], |row| row.get(0))
            .unwrap();
        assert_eq!(accounts, 0);
        assert!(
            !serde_json::to_string(&recorded)
                .unwrap()
                .contains("private-credential")
        );
    }

    #[test]
    fn switch_audit_noop_preserves_the_file_and_does_not_create_history() {
        let (_dir, tokens, history) = fixture();
        let before = std::fs::read(&tokens).unwrap();
        select(&tokens, &history, "FIRST")
            .apply(
                |store| store.set_active(Provider::Zai, "FIRST"),
                || panic!("no save for no-op"),
            )
            .unwrap();
        assert!(!history.exists());
        assert_eq!(std::fs::read(&tokens).unwrap(), before);
    }

    #[test]
    fn switch_guard_rejection_precedes_edits_and_does_not_create_audit_events() {
        let (_dir, tokens, history) = fixture();
        let before = std::fs::read(&tokens).unwrap();
        assert!(
            select(&tokens, &history, "second")
                .apply_guarded::<()>(
                    |locked| {
                        assert_eq!(locked.get_active(Provider::Zai).unwrap().label, "first");
                        Err(CautError::Config("cooldown has not elapsed".into()))
                    },
                    |_| panic!("a rejected prerequisite cannot edit credentials"),
                    || panic!("a rejected prerequisite cannot publish a selection"),
                )
                .is_err()
        );
        assert_eq!(std::fs::read(&tokens).unwrap(), before);
        assert!(!history.exists());
    }

    #[test]
    fn automatic_final_guard_runs_after_audit_intent_and_can_reject_expired_evidence() {
        let (_dir, tokens, history) = fixture();
        let before = std::fs::read(&tokens).unwrap();
        assert!(
            select(&tokens, &history, "second")
                .try_apply_guarded(
                    |_| Ok(()),
                    |store| store.set_active(Provider::Zai, "second"),
                    || {
                        assert_eq!(events(&history)[0].status, "pending");
                        assert_eq!(std::fs::read(&tokens).unwrap(), before);
                        Err(CautError::Config(
                            "quota reset while the intent was being saved".into(),
                        ))
                    },
                    || panic!("expired evidence cannot publish a selection"),
                )
                .is_err()
        );
        assert_eq!(std::fs::read(&tokens).unwrap(), before);
        let recorded = events(&history);
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].status, "failed");
        assert!(recorded[0].failure_code.is_some());
    }

    #[test]
    fn switch_audit_rejected_selection_records_only_a_stable_error_code() {
        let (_dir, tokens, history) = fixture();
        let before = std::fs::read(&tokens).unwrap();
        let error = select(&tokens, &history, "missing")
            .apply::<()>(
                |_store| {
                    Err(CautError::Config(
                        "private-error-response-must-not-be-stored".into(),
                    ))
                },
                || panic!("failed mutation cannot save"),
            )
            .unwrap_err();
        let recorded = events(&history);
        assert_eq!(recorded[0].status, "failed");
        assert_eq!(recorded[0].requested_account.as_deref(), Some("missing"));
        assert_eq!(
            recorded[0].failure_code.as_deref(),
            Some(error.error_code())
        );
        assert!(recorded[0].to_account.is_none());
        assert!(
            !serde_json::to_string(&recorded)
                .unwrap()
                .contains("private-error")
        );
        assert_eq!(std::fs::read(&tokens).unwrap(), before);
    }

    #[test]
    fn switch_audit_unavailable_storage_prevents_credential_mutation() {
        let (_dir, tokens, history) = fixture();
        std::fs::write(&history, b"not a SQLite database").unwrap();
        let before = std::fs::read(&tokens).unwrap();
        assert!(
            select(&tokens, &history, "second")
                .apply(
                    |store| store.set_active(Provider::Zai, "second"),
                    || panic!("audit failed before save")
                )
                .is_err()
        );
        assert_eq!(std::fs::read(&tokens).unwrap(), before);
    }

    #[test]
    fn switch_audit_save_failure_is_never_reported_as_success() {
        let dir = tempfile::tempdir().unwrap();
        let tokens = dir.path().join("tokens.json");
        let history = dir.path().join("history.db");
        assert!(
            select(&tokens, &history, "first")
                .apply(
                    |store| {
                        // A directory at the previously absent destination makes atomic
                        // publication fail deterministically without permission tricks.
                        std::fs::create_dir(&tokens)?;
                        store.add(Provider::Zai, TokenAccount::new("first", "private-token"))
                    },
                    || panic!("file save did not succeed")
                )
                .is_err()
        );
        let recorded = events(&history);
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].status, "failed");
        assert!(recorded[0].failure_code.is_some());
        assert!(tokens.is_dir());
    }

    #[test]
    fn switch_audit_finalization_failure_preserves_pending_and_reports_committed_change() {
        let (_dir, tokens, history) = fixture();
        let error = select(&tokens, &history, "second")
            .apply(
                |store| store.set_active(Provider::Zai, "second"),
                || {
                    rusqlite::Connection::open(&history).unwrap().execute_batch(
                "CREATE TRIGGER reject_audit_outcome BEFORE UPDATE ON token_account_switch_log
                 BEGIN SELECT RAISE(ABORT, 'simulated audit storage failure'); END;"
            ).unwrap();
                },
            )
            .unwrap_err();
        assert!(error.to_string().contains("selection changed"));
        assert_eq!(
            TokenAccountStore::load(&tokens)
                .unwrap()
                .get_active(Provider::Zai)
                .unwrap()
                .label,
            "second"
        );
        assert_eq!(events(&history)[0].status, "pending");
    }

    #[test]
    fn switch_audit_filters_before_limiting_and_reads_without_creating_storage() {
        let (_dir, tokens, history) = fixture();
        let now = Utc::now();
        let mut filter = SwitchFilter {
            provider: Some(Provider::Claude),
            since: now - Duration::days(1),
            until: now + Duration::minutes(1),
            limit: 1,
        };
        assert!(read_output(&history, &filter).unwrap().events.is_empty());
        assert!(!history.exists());
        for label in ["second", "first", "second"] {
            select(&tokens, &history, label)
                .apply(|store| store.set_active(Provider::Zai, label), || {})
                .unwrap();
        }
        assert!(read_output(&history, &filter).unwrap().events.is_empty());
        filter.provider = Some(Provider::Zai);
        let output = read_output(&history, &filter).unwrap();
        assert_eq!(output.events.len(), 1);
        assert_eq!(output.events[0].event_id, "token:3");
        filter.since = now + Duration::seconds(30);
        assert!(read_output(&history, &filter).unwrap().events.is_empty());
    }

    #[test]
    fn switch_history_since_parser_checks_unicode_overflow_and_time_bounds() {
        let now = DateTime::parse_from_rfc3339("2026-12-04T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(parse_since("7d", now).unwrap(), now - Duration::days(7));
        assert_eq!(
            parse_since("2026-12-04", now).unwrap(),
            now - Duration::hours(12)
        );
        assert_eq!(parse_since("2026-12-04T08:00:00-04:00", now).unwrap(), now);
        for value in [
            "",
            "é",
            "0d",
            "-1h",
            "10q",
            "9223372036854775807w",
            "2027-01-01",
        ] {
            assert!(parse_since(value, now).is_err(), "{value}");
        }
    }
}
