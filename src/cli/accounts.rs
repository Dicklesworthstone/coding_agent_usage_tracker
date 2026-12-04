//! Inspect and manage accounts discovered in saved usage history.
//!
//! These commands never fetch providers or select login credentials. Read-only
//! commands use one SQLite snapshot and do not create a history database.

pub mod analytics;

use std::fmt::Write as _;
use std::path::Path;
use std::time::Duration;

use chrono::{DateTime, Utc};
use rusqlite::{Connection, OpenFlags, TransactionBehavior};
use serde::Serialize;

use crate::cli::args::{AccountsCommand, OutputFormat};
use crate::core::models::{RateWindow, UsageSnapshot};
use crate::core::provider::Provider;
use crate::error::{CautError, Result};
use crate::storage::cache::DEFAULT_OFFLINE_TTL_SECS;
use crate::storage::{Account, AppPaths, MultiAccountDb, UsageSnapshotRecord};

const REGISTRY_NOTE: &str = "Saved observations describe historical usage, not current provider logins. \
    Tracked accounts appear in the default list. Deactivation preserves history; a new successful \
    observation reactivates the account. Use token-accounts to manage caut's configured credentials.";

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct AccountsOutput {
    schema_version: &'static str,
    command: &'static str,
    generated_at: DateTime<Utc>,
    accounts: Vec<AccountView>,
    note: &'static str,
}

/// Deliberately whitelist display fields: Account also holds private registry
/// keys, credential hashes and arbitrary metadata that must not reach output.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct AccountView {
    account_id: String,
    provider: String,
    label: Option<String>,
    email: Option<String>,
    organization: Option<String>,
    tracked: bool,
    added_at: DateTime<Utc>,
    last_seen_at: Option<DateTime<Utc>>,
    snapshot_count: i64,
    latest: Option<Observation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    history: Option<Vec<Observation>>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Observation {
    snapshot_id: i64,
    source: String,
    trigger: crate::storage::SnapshotTrigger,
    observed_at: DateTime<Utc>,
    age_seconds: i64,
    stale: bool,
    stale_after_seconds: u64,
    usage_complete: bool,
    #[serde(rename = "healthAtObservation")]
    health: &'static str,
    credits_remaining: Option<f64>,
    usage: UsageSnapshot,
}

/// Execute an account-registry command in human, JSON, or Markdown format.
///
/// # Errors
/// Returns an error for an invalid or ambiguous selector, a malformed saved
/// observation, a database failure, or a serialization failure.
pub fn execute(command: &AccountsCommand, format: OutputFormat, pretty: bool) -> Result<()> {
    if let AccountsCommand::Analytics(args) = command {
        return analytics::execute(args, format, pretty);
    }
    let output = build_output(command, &AppPaths::new().history_db_file(), Utc::now())?;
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

const fn command_name(command: &AccountsCommand) -> &'static str {
    match command {
        AccountsCommand::Analytics(_) => "accounts analytics",
        AccountsCommand::List { .. } => "accounts list",
        AccountsCommand::Show { .. } => "accounts show",
        AccountsCommand::Label { .. } => "accounts label",
        AccountsCommand::Deactivate { .. } => "accounts deactivate",
        AccountsCommand::Reactivate { .. } => "accounts reactivate",
    }
}

fn selection(command: &AccountsCommand) -> (Option<&str>, Option<&str>) {
    match command {
        AccountsCommand::Analytics(args) => (args.provider.as_deref(), args.account.as_deref()),
        AccountsCommand::List { provider, .. } => (provider.as_deref(), None),
        AccountsCommand::Show {
            provider, account, ..
        }
        | AccountsCommand::Label {
            provider, account, ..
        }
        | AccountsCommand::Deactivate { provider, account }
        | AccountsCommand::Reactivate { provider, account } => {
            (provider.as_deref(), Some(account.as_str()))
        }
    }
}

fn build_output(
    command: &AccountsCommand,
    path: &Path,
    now: DateTime<Utc>,
) -> Result<AccountsOutput> {
    let (provider, selector) = selection(command);
    let provider = provider.map(Provider::from_cli_name).transpose()?;
    let mut output = AccountsOutput {
        schema_version: "caut.v1",
        command: command_name(command),
        generated_at: now,
        accounts: Vec::new(),
        note: REGISTRY_NOTE,
    };
    validate_command(command)?;
    if !path.try_exists()? {
        if selector.is_some() {
            return Err(CautError::Config(
                "No observed accounts. Run `caut usage` or `caut serve` to capture usage first."
                    .into(),
            ));
        }
        return Ok(output);
    }
    let mutating = matches!(
        command,
        AccountsCommand::Label { .. }
            | AccountsCommand::Deactivate { .. }
            | AccountsCommand::Reactivate { .. }
    );
    let flags = if mutating {
        OpenFlags::SQLITE_OPEN_READ_WRITE
    } else {
        OpenFlags::SQLITE_OPEN_READ_ONLY
    };
    let mut connection = Connection::open_with_flags(path, flags)
        .map_err(|error| CautError::Other(anyhow::anyhow!("open account history: {error}")))?;
    connection
        .busy_timeout(Duration::from_secs(5))
        .map_err(|error| {
            CautError::Other(anyhow::anyhow!("set account history timeout: {error}"))
        })?;
    let transaction = connection
        .transaction_with_behavior(if mutating {
            TransactionBehavior::Immediate
        } else {
            TransactionBehavior::Deferred
        })
        .map_err(|error| CautError::Other(anyhow::anyhow!("begin account operation: {error}")))?;
    let has_accounts: bool = transaction
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'accounts')",
            [],
            |row| row.get(0),
        )
        .map_err(|error| CautError::Other(anyhow::anyhow!("inspect account registry: {error}")))?;
    if !has_accounts {
        if selector.is_some() {
            return Err(CautError::Config(
                "No observed accounts in this history database".into(),
            ));
        }
        return Ok(output);
    }
    let db = MultiAccountDb::new(&transaction);
    let accounts = db.list_all_accounts(provider.map(Provider::cli_name))?;

    if let Some(selector) = selector {
        let selected = resolve_account(&db, &accounts, selector)?;
        apply_mutation(command, &db, &selected.id)?;
        let account = db.get_account(&selected.id)?.ok_or_else(|| {
            CautError::Config("Selected account is no longer present in the registry".into())
        })?;
        let mut view = account_view(&db, &account, now)?;
        if let AccountsCommand::Show { limit, .. } = command {
            view.history = Some(
                db.get_account_snapshots(&account.id, i64::from(*limit))?
                    .into_iter()
                    .map(|record| observation(&db, record, now))
                    .collect::<Result<Vec<_>>>()?,
            );
        }
        output.accounts.push(view);
    } else {
        let include_inactive = matches!(command, AccountsCommand::List { all: true, .. });
        output.accounts = accounts
            .iter()
            .filter(|account| include_inactive || account.is_active)
            .map(|account| account_view(&db, account, now))
            .collect::<Result<Vec<_>>>()?;
        output.accounts.sort_by(|a, b| {
            (&a.provider, &a.label, &a.email, &a.account_id).cmp(&(
                &b.provider,
                &b.label,
                &b.email,
                &b.account_id,
            ))
        });
    }
    transaction
        .commit()
        .map_err(|error| CautError::Other(anyhow::anyhow!("commit account operation: {error}")))?;
    Ok(output)
}

fn validate_command(command: &AccountsCommand) -> Result<()> {
    if let AccountsCommand::Show { limit, .. } = command
        && !(1..=1000).contains(limit)
    {
        return Err(CautError::Config(
            "History limit must be between 1 and 1000".into(),
        ));
    }
    if let AccountsCommand::Label { label, clear, .. } = command {
        match (label.as_deref(), *clear) {
            (Some(label), false)
                if !label.trim().is_empty() && !label.chars().any(char::is_control) => {}
            (None, true) => {}
            _ => {
                return Err(CautError::Config(
                    "Provide one nonempty label without control characters, or --clear".into(),
                ));
            }
        }
    }
    Ok(())
}

fn apply_mutation(command: &AccountsCommand, db: &MultiAccountDb<'_>, id: &str) -> Result<()> {
    match command {
        AccountsCommand::Label { label, .. } => {
            db.update_label(id, label.as_deref().map(str::trim))
        }
        AccountsCommand::Deactivate { .. } => db.deactivate_account(id),
        AccountsCommand::Reactivate { .. } => db.reactivate_account(id),
        AccountsCommand::Analytics(_)
        | AccountsCommand::List { .. }
        | AccountsCommand::Show { .. } => Ok(()),
    }
}

pub(super) fn resolve_account<'a>(
    db: &MultiAccountDb<'_>,
    accounts: &'a [Account],
    selector: &str,
) -> Result<&'a Account> {
    let selector = selector.trim();
    if selector.is_empty() {
        return Err(CautError::Config("Account selector cannot be empty".into()));
    }
    if let Some(account) = accounts.iter().find(|account| account.id == selector) {
        return Ok(account);
    }
    let mut matched = None;
    for account in accounts {
        // Name resolution needs indexed identity fields, never a full usage
        // document. A damaged unrelated document cannot block an exact ID or
        // disguise another account with the same email or label.
        let identity_matches = if account.label.as_deref() == Some(selector) {
            true
        } else {
            let latest = db.get_latest_snapshot(&account.id)?;
            display_identity(account, latest.as_ref()).0.as_deref() == Some(selector)
        };
        if identity_matches {
            if matched.is_some() {
                return Err(CautError::Config(format!(
                    "Account '{selector}' is ambiguous. Specify --provider or use the exact accountId from `caut accounts list --all --json`."
                )));
            }
            matched = Some(account);
        }
    }
    matched.ok_or_else(|| {
        CautError::Config(format!(
            "No observed account matches '{selector}'. Use `caut accounts list --all` to find its ID."
        ))
    })
}

fn account_view(
    db: &MultiAccountDb<'_>,
    account: &Account,
    now: DateTime<Utc>,
) -> Result<AccountView> {
    let latest = db.get_latest_snapshot(&account.id)?;
    let (email, organization) = display_identity(account, latest.as_ref());
    let latest = latest
        .map(|record| observation(db, record, now))
        .transpose()?;
    Ok(AccountView {
        account_id: account.id.clone(),
        provider: account.provider.clone(),
        label: account.label.clone(),
        email,
        organization,
        tracked: account.is_active,
        added_at: account.added_at,
        last_seen_at: account.last_seen_at,
        snapshot_count: db.count_account_snapshots(&account.id)?,
        latest,
        history: None,
    })
}

fn display_identity(
    account: &Account,
    latest: Option<&UsageSnapshotRecord>,
) -> (Option<String>, Option<String>) {
    let metadata = account
        .metadata
        .as_deref()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok());
    let metadata_text = |key: &str| {
        metadata
            .as_ref()
            .and_then(|value| value.get(key))
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
    };
    let email = latest
        .and_then(|record| record.account_email.clone())
        .or_else(|| metadata_text("email"))
        .or_else(|| {
            // Pre-registry accounts used a real email here; current rows use
            // an internal identity key that must not be displayed as an email.
            (![':', '\n', '\r']
                .into_iter()
                .any(|c| account.email.contains(c))
                && account.email.contains('@'))
            .then(|| account.email.clone())
        });
    let organization = latest
        .and_then(|record| record.account_org.clone())
        .or_else(|| metadata_text("organization"));
    (email, organization)
}

fn observation(
    db: &MultiAccountDb<'_>,
    record: UsageSnapshotRecord,
    now: DateTime<Utc>,
) -> Result<Observation> {
    let stored = db.get_usage_snapshot(record.id)?.ok_or_else(|| {
        CautError::Config(format!("Saved usage observation {} is missing", record.id))
    })?;
    let age_seconds = (now - record.fetched_at).num_seconds().max(0);
    Ok(Observation {
        snapshot_id: record.id,
        source: record.source,
        trigger: record.trigger_type,
        observed_at: record.fetched_at,
        age_seconds,
        stale: record.fetched_at > now
            || u64::try_from(age_seconds).unwrap_or(u64::MAX) > DEFAULT_OFFLINE_TTL_SECS,
        stale_after_seconds: DEFAULT_OFFLINE_TTL_SECS,
        usage_complete: stored.complete,
        health: observation_health(&stored.usage, stored.complete),
        credits_remaining: record.credits_remaining,
        usage: stored.usage,
    })
}

fn observation_health(usage: &UsageSnapshot, complete: bool) -> &'static str {
    if usage.ordinary_usage_allowed == Some(false) {
        return "blocked";
    }
    match usage.worst_used_percent() {
        Some(value) if value >= 100.0 => "exhausted",
        _ if !complete => "unknown",
        Some(value) if value >= 90.0 => "critical",
        Some(value) if value >= 75.0 => "warning",
        Some(_) => "ok",
        None => "unknown",
    }
}

pub(super) fn display_text(value: &str, markdown: bool) -> String {
    let mut clean = String::new();
    for character in value.chars() {
        if character.is_control() {
            clean.extend(character.escape_default());
        } else {
            if markdown
                && matches!(
                    character,
                    '\\' | '|' | '*' | '_' | '`' | '[' | ']' | '<' | '>'
                )
            {
                clean.push('\\');
            }
            clean.push(character);
        }
    }
    clean
}

fn render_text(output: &AccountsOutput, markdown: bool) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "{}Observed accounts ({})\n",
        if markdown { "# " } else { "" },
        output.accounts.len()
    );
    if output.accounts.is_empty() {
        out.push_str("No matching observed accounts. Run `caut usage` or `caut serve` to capture usage; use `--all` to include deactivated accounts.\n");
    }
    for account in &output.accounts {
        let heading = account
            .label
            .as_deref()
            .or(account.email.as_deref())
            .unwrap_or(&account.account_id);
        let _ = writeln!(
            out,
            "{}{} / {}",
            if markdown { "## " } else { "" },
            display_text(&account.provider, markdown),
            display_text(heading, markdown)
        );
        let _ = writeln!(
            out,
            "- account_id: {}",
            display_text(&account.account_id, markdown)
        );
        let _ = writeln!(out, "- tracked: {}", account.tracked);
        if let Some(email) = &account.email {
            let _ = writeln!(out, "- email: {}", display_text(email, markdown));
        }
        if let Some(organization) = &account.organization {
            let _ = writeln!(
                out,
                "- organization: {}",
                display_text(organization, markdown)
            );
        }
        let _ = writeln!(out, "- saved_observations: {}", account.snapshot_count);
        if let Some(latest) = &account.latest {
            render_observation(&mut out, latest, markdown);
        } else {
            out.push_str("- latest: no saved observation\n");
        }
        if let Some(history) = &account.history {
            let _ = writeln!(
                out,
                "\n{}Recent observations ({})",
                if markdown { "### " } else { "" },
                history.len()
            );
            for observation in history {
                let _ = writeln!(out, "\nObservation {}", observation.snapshot_id);
                render_observation(&mut out, observation, markdown);
            }
        }
        out.push('\n');
    }
    let _ = writeln!(out, "{}", output.note);
    out
}

fn render_observation(out: &mut String, observation: &Observation, markdown: bool) {
    let _ = writeln!(
        out,
        "- observed_at: {} ({}s old{})",
        observation.observed_at.to_rfc3339(),
        observation.age_seconds,
        if observation.stale { ", stale" } else { "" }
    );
    let _ = writeln!(
        out,
        "- source: {} / {}",
        display_text(&observation.source, markdown),
        observation.trigger.as_str()
    );
    let _ = writeln!(out, "- health_at_observation: {}", observation.health);
    let _ = writeln!(
        out,
        "- coverage: {}",
        if observation.usage_complete {
            "complete saved usage"
        } else {
            "partial legacy record; model allowances and spending caps unknown"
        }
    );
    for (label, window) in [
        ("primary", observation.usage.primary.as_ref()),
        ("secondary", observation.usage.secondary.as_ref()),
        ("tertiary", observation.usage.tertiary.as_ref()),
    ] {
        if let Some(window) = window {
            render_window(out, label, window, markdown);
        }
    }
    for scoped in &observation.usage.scoped {
        render_window(out, &scoped.label, &scoped.window, markdown);
        let _ = writeln!(
            out,
            "  scoped: kind={} active={} severity={}",
            display_text(scoped.kind.as_deref().unwrap_or("unknown"), markdown),
            scoped.is_active,
            display_text(scoped.severity.as_deref().unwrap_or("unknown"), markdown)
        );
    }
    if let Some(cost) = &observation.usage.provider_cost {
        let _ = writeln!(
            out,
            "- spending: {:.2} / {:.2} {} ({})",
            cost.used,
            cost.limit,
            display_text(&cost.currency_code, markdown),
            display_text(cost.period.as_deref().unwrap_or("period unknown"), markdown)
        );
        if let Some(reset) = cost.resets_at {
            let _ = writeln!(out, "  resets_at: {}", reset.to_rfc3339());
        }
    }
    for balance in &observation.usage.balances {
        let _ = writeln!(
            out,
            "- {}: {:.2} {} remaining",
            display_text(&balance.scope, markdown),
            balance.remaining,
            display_text(&balance.currency_code, markdown)
        );
    }
    if let Some(credits) = observation.credits_remaining {
        let _ = writeln!(out, "- credits_remaining: {credits:.2}");
    }
}

fn render_window(out: &mut String, label: &str, window: &RateWindow, markdown: bool) {
    let _ = writeln!(
        out,
        "- {}: {:.1}% used / {:.1}% remaining",
        display_text(label, markdown),
        window.used_percent,
        window.remaining_percent()
    );
    if let Some(minutes) = window.window_minutes {
        let _ = writeln!(out, "  window_minutes: {minutes}");
    }
    if let Some(reset) = window.resets_at {
        let _ = writeln!(out, "  resets_at: {}", reset.to_rfc3339());
    }
    if let Some(description) = &window.reset_description {
        let _ = writeln!(
            out,
            "  reset_description: {}",
            display_text(description, markdown)
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::models::{ProviderCostSnapshot, ProviderIdentity, ScopedWindow};
    use crate::storage::{HistoryStore, NewUsageSnapshot, SnapshotTrigger};
    use crate::test_utils::make_test_provider_payload;

    fn fixed_now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-11-30T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    fn record(path: &Path, provider: &str, label: &str, token_id: &str) -> String {
        let store = HistoryStore::open(path).unwrap();
        let mut payload = make_test_provider_payload(provider, "oauth");
        payload.account = Some(label.to_string());
        payload.usage.updated_at = fixed_now() - chrono::Duration::hours(1);
        payload.usage.identity = Some(ProviderIdentity {
            account_email: Some("same@example.com".into()),
            account_organization: Some(token_id.into()),
            login_method: Some("oauth".into()),
        });
        payload.usage.scoped = vec![ScopedWindow {
            label: "Opus".into(),
            kind: Some("weekly".into()),
            severity: Some("critical".into()),
            is_active: true,
            window: RateWindow::new(100.0),
        }];
        payload.usage.provider_cost = Some(ProviderCostSnapshot {
            used: 5.5,
            limit: 10.0,
            currency_code: "USD".into(),
            period: Some("monthly".into()),
            resets_at: None,
            updated_at: payload.usage.updated_at,
        });
        store
            .record_fetch(
                &payload,
                SnapshotTrigger::Periodic,
                Some(token_id),
                Some(25),
            )
            .unwrap();
        let connection = Connection::open(path).unwrap();
        MultiAccountDb::new(&connection)
            .find_account(provider, &format!("token:{token_id}"))
            .unwrap()
            .unwrap()
            .id
    }

    fn list() -> AccountsCommand {
        AccountsCommand::List {
            provider: None,
            all: false,
        }
    }

    fn show(account: &str) -> AccountsCommand {
        AccountsCommand::Show {
            account: account.into(),
            provider: None,
            limit: 10,
        }
    }

    #[test]
    fn empty_reads_do_not_create_database_and_invalid_selectors_fail() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("missing").join("history.sqlite");
        let output = build_output(&list(), &path, fixed_now()).unwrap();
        assert!(output.accounts.is_empty());
        assert!(!path.exists());
        assert!(!path.parent().unwrap().exists());
        assert!(build_output(&show("absent"), &path, fixed_now()).is_err());
        let invalid = AccountsCommand::List {
            provider: Some("bogus".into()),
            all: false,
        };
        assert!(build_output(&invalid, &path, fixed_now()).is_err());

        let existing = temp.path().join("empty.sqlite");
        HistoryStore::open(&existing).unwrap();
        assert!(
            build_output(&list(), &existing, fixed_now())
                .unwrap()
                .accounts
                .is_empty()
        );
    }

    #[test]
    fn full_observations_are_preserved_and_registry_secrets_are_not_exposed() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("history.sqlite");
        let id = record(&path, "claude", "work", "first");
        record(&path, "claude", "work", "first");
        let connection = Connection::open(&path).unwrap();
        let db = MultiAccountDb::new(&connection);
        db.update_credential_hash(&id, "never-display-this-hash")
            .unwrap();
        db.update_metadata(
            &id,
            Some(r#"{"privateToken":"never-display-this-token","email":"same@example.com"}"#),
        )
        .unwrap();
        let observed_at = fixed_now() - chrono::Duration::hours(1);
        let ttl_seconds = i64::try_from(DEFAULT_OFFLINE_TTL_SECS).unwrap();
        let at_ttl = observed_at + chrono::Duration::seconds(ttl_seconds);
        // The cache freshness contract includes the TTL boundary. Verify both
        // sides while keeping the persisted observation timestamp unchanged.
        let at_boundary = build_output(&show(&id), &path, at_ttl).unwrap();
        let boundary_latest = at_boundary.accounts[0].latest.as_ref().unwrap();
        assert!(!boundary_latest.stale);
        assert_eq!(boundary_latest.age_seconds, ttl_seconds);
        assert_eq!(boundary_latest.observed_at, observed_at);
        let output =
            build_output(&show(&id), &path, at_ttl + chrono::Duration::seconds(1)).unwrap();
        let view = &output.accounts[0];
        assert_eq!(view.account_id, id);
        assert_eq!(view.email.as_deref(), Some("same@example.com"));
        assert_eq!(view.snapshot_count, 2);
        let latest = view.latest.as_ref().unwrap();
        assert!(latest.usage_complete);
        assert!(latest.stale);
        assert_eq!(latest.age_seconds, ttl_seconds + 1);
        assert_eq!(latest.observed_at, observed_at);
        assert_eq!(latest.health, "exhausted");
        assert_eq!(latest.usage.scoped[0].label, "Opus");
        assert!((latest.usage.provider_cost.as_ref().unwrap().used - 5.5).abs() < f64::EPSILON);
        let history = view.history.as_ref().unwrap();
        assert_eq!(history.len(), 2);
        assert!(history[0].snapshot_id > history[1].snapshot_id);
        let json = serde_json::to_value(&output).unwrap();
        assert_eq!(
            json["accounts"][0]["latest"]["healthAtObservation"],
            "exhausted"
        );
        assert!(json["accounts"][0]["latest"].get("health").is_none());
        for text in [
            json.to_string(),
            render_text(&output, false),
            render_text(&output, true),
        ] {
            assert!(!text.contains("never-display"), "{text}");
            assert!(!text.contains("token:first"), "{text}");
            assert!(text.contains("Opus"), "{text}");
            assert!(text.contains("stale"), "{text}");
        }
    }

    #[test]
    fn account_list_and_history_preserve_an_explicit_block_with_quota_remaining() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("history.sqlite");
        let store = HistoryStore::open(&path).unwrap();
        let mut payload = make_test_provider_payload("codex", "oauth");
        payload.account = Some("work".into());
        payload.usage.updated_at = fixed_now();
        payload.usage.ordinary_usage_allowed = Some(false);
        store
            .record_fetch(&payload, SnapshotTrigger::Manual, Some("work-id"), None)
            .unwrap();

        let listed = build_output(&list(), &path, fixed_now()).unwrap();
        let account = &listed.accounts[0];
        let latest = account.latest.as_ref().unwrap();
        assert_eq!(latest.health, "blocked");
        assert!(!latest.stale);
        let shown = build_output(
            &show(&account.account_id),
            &path,
            fixed_now() + chrono::Duration::days(1),
        )
        .unwrap();
        let history = &shown.accounts[0].history.as_ref().unwrap()[0];
        assert!(history.stale);
        assert_eq!(history.health, "blocked");
        assert_eq!(history.usage.ordinary_usage_allowed, Some(false));
    }

    #[test]
    fn selectors_require_unique_exact_names_and_prefer_ids() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("history.sqlite");
        let first = record(&path, "claude", "shared", "first");
        let second = record(&path, "claude", "shared", "second");
        record(&path, "codex", "shared", "third");
        for selector in ["shared", "same@example.com"] {
            assert!(
                build_output(&show(selector), &path, fixed_now())
                    .unwrap_err()
                    .to_string()
                    .contains("ambiguous")
            );
        }
        let limited = AccountsCommand::Show {
            account: "shared".into(),
            provider: Some("codex".into()),
            limit: 1,
        };
        assert_eq!(
            build_output(&limited, &path, fixed_now()).unwrap().accounts[0].provider,
            "codex"
        );
        let wrong_provider = AccountsCommand::Show {
            account: first.clone(),
            provider: Some("codex".into()),
            limit: 1,
        };
        assert!(build_output(&wrong_provider, &path, fixed_now()).is_err());
        let rename = AccountsCommand::Label {
            account: second,
            provider: None,
            label: Some(first.clone()),
            clear: false,
        };
        build_output(&rename, &path, fixed_now()).unwrap();
        let exact = build_output(&show(&first), &path, fixed_now()).unwrap();
        assert_eq!(exact.accounts[0].account_id, first);
        assert!(build_output(&show("sha"), &path, fixed_now()).is_err());
    }

    #[test]
    fn unrelated_corrupt_observations_do_not_block_scoped_account_operations() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("history.sqlite");
        let healthy = record(&path, "claude", "healthy", "first");
        let corrupt = record(&path, "claude", "damaged", "second");
        let connection = Connection::open(&path).unwrap();
        connection
            .execute(
                "UPDATE usage_snapshots SET usage_json = '{broken' WHERE account_id = ?1",
                [&corrupt],
            )
            .unwrap();
        let db = MultiAccountDb::new(&connection);
        assert_eq!(
            build_output(&show(&healthy), &path, fixed_now())
                .unwrap()
                .accounts[0]
                .account_id,
            healthy
        );
        assert_eq!(
            build_output(&show("healthy"), &path, fixed_now())
                .unwrap()
                .accounts[0]
                .account_id,
            healthy
        );
        // The damaged account still participates in ambiguity checks.
        assert!(
            build_output(&show("same@example.com"), &path, fixed_now())
                .unwrap_err()
                .to_string()
                .contains("ambiguous")
        );
        let rename = AccountsCommand::Label {
            account: healthy.clone(),
            label: Some("renamed".into()),
            clear: false,
            provider: None,
        };
        build_output(&rename, &path, fixed_now()).unwrap();
        let deactivate = AccountsCommand::Deactivate {
            account: healthy.clone(),
            provider: None,
        };
        assert!(
            !build_output(&deactivate, &path, fixed_now())
                .unwrap()
                .accounts[0]
                .tracked
        );
        db.reactivate_account(&healthy).unwrap();
        db.deactivate_account(&corrupt).unwrap();
        let output = build_output(&list(), &path, fixed_now()).unwrap();
        assert_eq!(output.accounts.len(), 1);
        assert_eq!(output.accounts[0].account_id, healthy);
        assert!(build_output(&show(&corrupt), &path, fixed_now()).is_err());
        let all = AccountsCommand::List {
            provider: None,
            all: true,
        };
        assert!(build_output(&all, &path, fixed_now()).is_err());
    }

    #[test]
    fn user_labels_survive_observations_and_clear_restores_latest_provider_label() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("history.sqlite");
        let id = record(&path, "claude", "initial", "first");
        let label = AccountsCommand::Label {
            account: id.clone(),
            provider: None,
            label: Some("  My work  ".into()),
            clear: false,
        };
        let before = build_output(&show(&id), &path, fixed_now()).unwrap();
        let changed = build_output(&label, &path, fixed_now()).unwrap();
        assert_eq!(changed.accounts[0].label.as_deref(), Some("My work"));
        assert_eq!(
            changed.accounts[0].last_seen_at,
            before.accounts[0].last_seen_at
        );
        record(&path, "claude", "provider-renamed", "first");
        assert_eq!(
            build_output(&show("My work"), &path, fixed_now())
                .unwrap()
                .accounts[0]
                .label
                .as_deref(),
            Some("My work")
        );
        let clear = AccountsCommand::Label {
            account: id.clone(),
            provider: None,
            label: None,
            clear: true,
        };
        assert_eq!(
            build_output(&clear, &path, fixed_now()).unwrap().accounts[0]
                .label
                .as_deref(),
            Some("provider-renamed")
        );
        record(&path, "claude", "latest", "first");
        assert_eq!(
            build_output(&show(&id), &path, fixed_now())
                .unwrap()
                .accounts[0]
                .label
                .as_deref(),
            Some("latest")
        );
    }

    #[test]
    fn deactivation_preserves_history_and_reactivation_preserves_observation_age() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("history.sqlite");
        let id = record(&path, "claude", "work", "first");
        let deactivate = AccountsCommand::Deactivate {
            account: id.clone(),
            provider: None,
        };
        let removed = build_output(&deactivate, &path, fixed_now()).unwrap();
        assert!(!removed.accounts[0].tracked);
        assert!(
            build_output(&list(), &path, fixed_now())
                .unwrap()
                .accounts
                .is_empty()
        );
        let all = AccountsCommand::List {
            provider: None,
            all: true,
        };
        assert_eq!(
            build_output(&all, &path, fixed_now())
                .unwrap()
                .accounts
                .len(),
            1
        );
        assert_eq!(
            build_output(&show(&id), &path, fixed_now())
                .unwrap()
                .accounts[0]
                .snapshot_count,
            1
        );
        let reactivate = AccountsCommand::Reactivate {
            account: id,
            provider: None,
        };
        let restored = build_output(&reactivate, &path, fixed_now()).unwrap();
        assert!(restored.accounts[0].tracked);
        assert_eq!(
            restored.accounts[0].last_seen_at,
            removed.accounts[0].last_seen_at
        );
        assert_eq!(
            restored.accounts[0].latest.as_ref().unwrap().age_seconds,
            3600
        );
        build_output(&deactivate, &path, fixed_now()).unwrap();
        record(&path, "claude", "work", "first");
        assert_eq!(
            build_output(&list(), &path, fixed_now())
                .unwrap()
                .accounts
                .len(),
            1
        );
    }

    #[test]
    fn legacy_observations_cannot_prove_an_account_is_healthy() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("history.sqlite");
        HistoryStore::open(&path).unwrap();
        let connection = Connection::open(&path).unwrap();
        let db = MultiAccountDb::new(&connection);
        let account = Account::new("claude", "old@example.com");
        db.insert_account(&account).unwrap();
        let mut snapshot = NewUsageSnapshot::new("claude")
            .with_account(&account.id)
            .with_primary(5.0, Some(300), None);
        snapshot.fetched_at = fixed_now() + chrono::Duration::minutes(5);
        db.insert_snapshot(&snapshot).unwrap();
        let output = build_output(&show(&account.id), &path, fixed_now()).unwrap();
        let latest = output.accounts[0].latest.as_ref().unwrap();
        assert!(!latest.usage_complete);
        assert_eq!(latest.health, "unknown");
        assert!(latest.stale);
        assert_eq!(latest.age_seconds, 0);
        assert!(render_text(&output, true).contains("partial legacy record"));
    }

    #[test]
    fn plain_and_markdown_output_escape_untrusted_control_characters() {
        assert_eq!(display_text("name\n\u{1b}[31m", false), r"name\n\u{1b}[31m");
        assert_eq!(
            display_text("[work]|<tag>*_`", true),
            r"\[work\]\|\<tag\>\*\_\`"
        );
    }
}
