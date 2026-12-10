//! Application state and main event loop for the TUI dashboard.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use tokio::sync::mpsc;

use crate::cli::args::UsageArgs;
use crate::cli::polling::UsagePoller;
use crate::cli::switch::AuditedSelection;
use crate::cli::usage::{UsageResults, resolve_usage_providers, saved_account_scopes};
use crate::cli::watch::BudgetMonitor;
use crate::core::local_collection::CollectionMonitor;
use crate::core::models::ProviderPayload;
use crate::core::provider::Provider;
use crate::core::quota_alerts::{
    AlertOrigin, QuotaAlert, QuotaAlertConfig, QuotaAlertMonitor, QuotaAlerts,
};
use crate::error::{CautError, Result};
use crate::render::safe_text;
use crate::storage::config::Config;
use crate::storage::switches::SwitchContext;
use crate::storage::{AppPaths, TokenAccount, TokenAccountStore};

use super::Tui;
use super::dashboard::{Dashboard, SelectionMode, grid_columns, selection_can_confirm};
use super::event::{Event, EventHandler, KeyAction};
use super::fleet::{AccountKey, DaemonSource, FleetSnapshot, FleetState};
use super::history::{AccountHistory, HistoryState};
use super::provider_panel::account_label;

/// Result type for the app.
pub type AppResult<T> = std::result::Result<T, CautError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PanelView {
    Grid,
    Details,
    History,
}

enum RefreshMessage {
    Daemon(Result<FleetSnapshot>),
    History(AccountKey, Result<AccountHistory>),
    Selection(String),
}

/// The exact saved credential and previous default accepted by a preview.
/// Display labels alone never authorize selection of a registered account.
struct DefaultSelection {
    provider: Provider,
    token_path: PathBuf,
    args: UsageArgs,
    observation_scope: String,
    target: TokenAccount,
    previous: Option<TokenAccount>,
}

impl DefaultSelection {
    fn preview(
        args: &UsageArgs,
        payload: &ProviderPayload,
        token_path: &Path,
        config: &Config,
    ) -> Result<Self> {
        let provider = Provider::from_cli_name(&payload.provider)?;
        if !provider.supports_token_accounts() || payload.cache.is_some() {
            return Err(CautError::Config(
                "Select a live observation of a saved account to change caut's default".into(),
            ));
        }
        let observation_scope = payload
            .observation_scope
            .as_ref()
            .filter(|scope| !scope.is_empty())
            .ok_or_else(|| {
                CautError::Config(
                    "This observation is not bound to a verified saved account; refresh the selected account".into(),
                )
            })?;
        let token_path = token_path.canonicalize()?;
        let store = TokenAccountStore::load(&token_path)?;
        let accounts = store
            .get_provider(provider)
            .map(|data| data.accounts.clone())
            .unwrap_or_default();
        let previous = store.get_active(provider).cloned();
        // Reconstruct every saved ID with the same source/configuration as the
        // displayed observation. Native observations have different scopes even
        // when their email happens to equal a saved display label.
        let mut args = args.clone();
        args.provider = Some(provider.cli_name().to_string());
        args.account = None;
        args.account_index = None;
        args.all_accounts = true;
        let scopes = saved_account_scopes(&args, config, store)?;
        let mut matches = accounts.iter().filter(|account| {
            scopes.get(&(provider, account.id.clone())) == Some(observation_scope)
        });
        let target = matches
            .next()
            .filter(|_| matches.next().is_none())
            .ok_or_else(|| {
                CautError::Config(
                    "The displayed account no longer matches exactly one saved credential; refresh before selecting it".into(),
                )
            })?;
        Self::unique_account(&accounts, &target.id)?;
        if payload.account.as_deref() != Some(target.label.as_str()) {
            return Err(Self::changed());
        }
        if let Some(previous) = &previous {
            Self::unique_account(&accounts, &previous.id)?;
        }
        Ok(Self {
            provider,
            token_path,
            args,
            observation_scope: observation_scope.clone(),
            target: target.clone(),
            previous,
        })
    }

    fn changed() -> CautError {
        CautError::Config(
            "The saved account, current caut default, or source configuration changed. Refresh and open a new preview.".into(),
        )
    }

    fn unique_account<'a>(accounts: &'a [TokenAccount], id: &str) -> Result<&'a TokenAccount> {
        let mut matches = accounts.iter().filter(|account| account.id == id);
        let account = matches
            .next()
            .filter(|_| !id.is_empty() && matches.next().is_none())
            .ok_or_else(Self::changed)?;
        let label = account.label.trim().to_lowercase();
        if label.is_empty()
            || accounts
                .iter()
                .filter(|other| other.label.trim().to_lowercase() == label)
                .count()
                != 1
        {
            return Err(Self::changed());
        }
        Ok(account)
    }

    fn validate_store(&self, store: &TokenAccountStore) -> Result<()> {
        let accounts = &store
            .get_provider(self.provider)
            .ok_or_else(Self::changed)?
            .accounts;
        if Self::unique_account(accounts, &self.target.id)? != &self.target
            || store.get_active(self.provider) != self.previous.as_ref()
        {
            return Err(Self::changed());
        }
        if let Some(previous) = &self.previous {
            Self::unique_account(accounts, &previous.id)?;
        }
        Ok(())
    }

    fn validate_current(&self, token_path: &Path, config: &Config) -> Result<()> {
        let store = TokenAccountStore::load(token_path)?;
        self.validate_store(&store)?;
        let scopes = saved_account_scopes(&self.args, config, store)?;
        if scopes.get(&(self.provider, self.target.id.clone())) != Some(&self.observation_scope) {
            return Err(Self::changed());
        }
        Ok(())
    }

    fn apply(
        &self,
        token_path: &Path,
        history_path: &Path,
        read_config: impl Fn() -> Result<Config>,
    ) -> Result<bool> {
        if token_path.canonicalize()? != self.token_path {
            return Err(Self::changed());
        }
        // Use the preview's resolved store throughout the audited operation;
        // a redirected symlink cannot retarget an already-confirmed selection.
        let token_path = self.token_path.as_path();
        if self.previous.as_ref() == Some(&self.target) {
            // An already-selected account needs no write or audit event.
            self.validate_current(token_path, &read_config()?)?;
            return Ok(false);
        }
        AuditedSelection {
            token_path,
            history_path,
            provider: self.provider,
            requested_label: Some(&self.target.label),
            context: SwitchContext::manual("tui", "set_active"),
        }
        .try_apply_guarded(
            |store| {
                self.validate_store(store)?;
                self.validate_current(token_path, &read_config()?)
            },
            |store| store.set_active(self.provider, &self.target.label),
            || self.validate_current(token_path, &read_config()?),
            || {},
        )?
        .ok_or_else(|| {
            CautError::Config(
                "Another process is updating saved accounts. Open a new preview and try again."
                    .into(),
            )
        })?;
        Ok(true)
    }

    fn description(&self) -> String {
        let previous = self
            .previous
            .as_ref()
            .map_or("local discovery", |account| account.label.as_str());
        let mut text = format!(
            "Selected saved account: {}\nProvider: {}\nCurrent caut default: {}\n\nUse this saved account for future caut invocations that use the default selection.",
            safe_text(&self.target.label, false),
            self.provider.display_name(),
            safe_text(previous, false),
        );
        if self.target.fetch_context().codex_profile.is_some() {
            text.push_str("\nA new caut run --provider codex will use this linked login.");
        }
        text.push_str("\nExisting provider sessions keep their current login.");
        text
    }
}

enum SelectionDialog {
    Preview(Box<DefaultSelection>),
    Applying(String),
    Notice(String),
}

impl SelectionDialog {
    fn description(&self) -> String {
        match self {
            Self::Preview(selection) => selection.description(),
            Self::Applying(message) | Self::Notice(message) => message.clone(),
        }
    }

    const fn mode(&self) -> SelectionMode {
        match self {
            Self::Preview(_) => SelectionMode::Preview,
            Self::Applying(_) => SelectionMode::Applying,
            Self::Notice(_) => SelectionMode::Notice,
        }
    }
}

fn selection_outcome(selection: &DefaultSelection, result: Result<bool>) -> String {
    match result {
        Ok(changed) => format!(
            "{} caut default {} {}.\nFuture caut invocations that use the default selection will use this account.\nExisting provider sessions keep their current login.",
            selection.provider.display_name(),
            if changed { "set to" } else { "is already" },
            safe_text(&selection.target.label, false),
        ),
        Err(error) => format!(
            "Could not confirm caut default: {}",
            safe_text(&error.to_string(), false),
        ),
    }
}

/// Application state for the TUI dashboard.
pub struct App {
    /// Usage command arguments.
    args: UsageArgs,
    /// Read-only daemon fleet mode; provider polling is disabled in this mode.
    daemon: Option<FleetState>,
    /// Direct-mode refreshes share provider cooldowns across timer and keypresses.
    poller: Option<UsagePoller>,
    /// Current provider payloads.
    payloads: Vec<ProviderPayload>,
    /// Current error messages.
    errors: Vec<String>,
    /// Direct live views retain receipts independently of quota requests.
    collection: Option<CollectionMonitor>,
    /// Direct live views discover and reload budget files independently of quotas.
    budgets: Option<BudgetMonitor>,
    /// Currently selected panel index.
    selected: usize,
    /// Columns in the last rendered layout, also used by keyboard navigation.
    columns: usize,
    /// Show the account grid or expand the selected account.
    view: PanelView,
    /// Oldest displayed observation timestamp, including cached results.
    last_update: Option<DateTime<Utc>>,
    /// Refresh interval in seconds.
    refresh_interval: Duration,
    /// Last refresh time.
    last_refresh: Instant,
    /// Whether to show help overlay.
    show_help: bool,
    /// Whether the app should quit.
    should_quit: bool,
    /// Whether a refresh is pending.
    refresh_pending: bool,
    /// History belongs to one stable registry identity, never its mutable label.
    history: Option<HistoryState>,
    /// At most one history read runs; navigation queues only the current account.
    history_pending: Option<AccountKey>,
    /// Direct live monitoring shares watch's persistent detector and delivery workers.
    quota_alerts: Option<QuotaAlertMonitor>,
    /// A failed notification worker stays visible after unrelated usage refreshes.
    quota_alert_error: Option<String>,
    /// Most recent detections, separate from transient fetch errors.
    recent_alerts: Vec<QuotaAlert>,
    /// An immutable preview remains bound to its saved ID across refreshes.
    selection_dialog: Option<SelectionDialog>,
    /// Keyboard consent uses the same available area as the last rendered view.
    last_draw_area: Option<ratatui::layout::Rect>,
}

impl App {
    /// Create a new application instance.
    ///
    #[must_use]
    pub fn new(args: UsageArgs, refresh_interval_secs: u64) -> Self {
        Self {
            args,
            daemon: None,
            poller: None,
            payloads: Vec::new(),
            errors: Vec::new(),
            collection: None,
            budgets: None,
            selected: 0,
            columns: 1,
            view: PanelView::Grid,
            last_update: None,
            refresh_interval: Duration::from_secs(refresh_interval_secs),
            last_refresh: Instant::now(),
            show_help: false,
            should_quit: false,
            // run() starts the initial fetch. Nothing is in flight until then.
            refresh_pending: false,
            history: None,
            history_pending: None,
            quota_alerts: None,
            quota_alert_error: None,
            recent_alerts: Vec::new(),
            selection_dialog: None,
            last_draw_area: None,
        }
    }

    pub(super) fn with_daemon(mut self, source: DaemonSource) -> Self {
        self.daemon = Some(FleetState::new(source));
        self.poller = None;
        self.collection = None;
        self.budgets = None;
        self.quota_alerts = None;
        self.quota_alert_error = None;
        self.recent_alerts.clear();
        self.selection_dialog = None;
        self.last_draw_area = None;
        self
    }

    pub(super) fn with_notifications(mut self, config: QuotaAlertConfig) -> Self {
        // A daemon owns delivery for its saved observations. Opening a viewer
        // must never create another detector or mutate alert history.
        if self.daemon.is_none() && !self.args.offline && config.enabled {
            match QuotaAlertMonitor::start(QuotaAlerts::persistent(config, AlertOrigin::Watch)) {
                Ok(monitor) => {
                    self.quota_alerts = Some(monitor);
                    self.quota_alert_error = None;
                }
                Err(error) => self.quota_alert_failed(&error),
            }
        }
        self
    }

    /// Run the application event loop.
    ///
    /// # Errors
    ///
    /// Returns an error if rendering or event handling fails.
    pub async fn run(mut self, terminal: &mut Tui) -> Result<()> {
        self.start_collection();
        self.start_budgets();
        let event_handler = EventHandler::new(100); // 100ms tick rate
        let (tx, mut rx) = mpsc::channel::<RefreshMessage>(1);

        // Initial fetch
        self.spawn_fetch(tx.clone());

        while !self.should_quit {
            // Render the current state
            let errors = self.display_errors();
            let budget = self.budgets.as_ref().map(BudgetMonitor::status);
            let selection_view = self
                .selection_dialog
                .as_ref()
                .map(|dialog| (dialog.description(), dialog.mode()));
            terminal
                .draw(|frame| {
                    self.last_draw_area = Some(frame.area());
                    self.columns = if self.view == PanelView::Grid {
                        grid_columns(frame.area().width)
                            .min(self.payloads.len())
                            .max(1)
                    } else {
                        1
                    };
                    let fleet = self.daemon.as_ref().map(|state| state.view(Utc::now()));
                    let mut dashboard = Dashboard::new(
                        &self.payloads,
                        &errors,
                        self.selected,
                        self.last_update,
                        self.show_help,
                    )
                    .with_details(self.view != PanelView::Grid)
                    .with_alerts(&self.recent_alerts)
                    .with_default_selection(self.daemon.is_none() && !self.args.offline);
                    if let Some(budget) = &budget {
                        dashboard = dashboard.with_budget(budget);
                    }
                    if let Some(fleet) = &fleet {
                        dashboard = dashboard.with_fleet(fleet);
                    }
                    if let Some((text, mode)) = &selection_view {
                        dashboard = dashboard.with_selection(text, *mode);
                    }
                    if self.view == PanelView::History
                        && let Some(history) = &self.history
                        && Some(&history.key) == self.daemon_key()
                    {
                        dashboard = dashboard.with_history(
                            history,
                            self.history_pending.as_ref() == Some(&history.key),
                        );
                    }
                    frame.render_widget(dashboard, frame.area());
                })
                .map_err(CautError::Io)?;

            // Handle events
            match event_handler.next() {
                Ok(Event::Key(key)) => {
                    let action = KeyAction::from_key_event(key);
                    self.handle_action(action, tx.clone());
                }
                Ok(Event::Tick) => {
                    self.drain_alerts();
                    if let Some(results) = self.poller.as_mut().and_then(UsagePoller::take_update) {
                        self.update_from_results(results);
                    }
                    // Check for fetch results
                    if let Ok(message) = rx.try_recv() {
                        match message {
                            RefreshMessage::Daemon(result) => self.update_from_daemon(result),
                            RefreshMessage::History(key, result) => {
                                self.update_history(&key, result);
                            }
                            RefreshMessage::Selection(message) => self.complete_selection(message),
                        }
                    }

                    // Reset and age boundaries still matter when the daemon
                    // is unreachable. Keep unknown capacity below known rows.
                    let selected = self.daemon_key().cloned();
                    if self
                        .daemon
                        .as_mut()
                        .is_some_and(|state| state.refresh_order(Utc::now()))
                    {
                        self.project_daemon(selected.as_ref());
                    }

                    // Check if we need to refresh
                    if self.daemon.is_some() && self.last_refresh.elapsed() >= self.refresh_interval
                    {
                        self.spawn_fetch(tx.clone());
                    }
                    self.spawn_history_fetch(tx.clone());
                }
                Ok(Event::Resize(_, _) | Event::Mouse(_)) => {
                    // Terminal will be redrawn on next iteration; mouse events ignored
                }
                Err(e) => {
                    // Log but don't crash on event errors
                    tracing::warn!("Event error: {e}");
                }
            }
        }

        Ok(())
    }

    fn start_collection(&mut self) {
        // The daemon captures its own sources. A remote viewer or offline
        // snapshot must never ingest this machine's unrelated native logs.
        if self.daemon.is_none() && !self.args.offline && self.collection.is_none() {
            let args = self.args.clone();
            self.collection = Some(CollectionMonitor::start(self.refresh_interval, move || {
                resolve_usage_providers(&args)
            }));
        }
    }

    fn start_budgets(&mut self) {
        if self.daemon.is_none() && !self.args.offline && self.budgets.is_none() {
            let delivery = self.quota_alerts.as_ref().map_or_else(
                || QuotaAlerts::new(QuotaAlertConfig::default()).budget_delivery(),
                QuotaAlertMonitor::budget_delivery,
            );
            self.budgets = Some(BudgetMonitor::start(
                AlertOrigin::Watch,
                delivery,
                self.quota_alerts.is_some(),
                false,
            ));
        }
    }

    fn display_errors(&self) -> Vec<String> {
        let mut errors = self
            .collection
            .as_ref()
            .map_or_else(Vec::new, |collection| collection.health().warnings());
        errors.extend(self.quota_alert_error.iter().cloned());
        errors.extend(self.errors.iter().cloned());
        errors
    }

    /// Handle a key action.
    fn handle_action(&mut self, action: KeyAction, tx: mpsc::Sender<RefreshMessage>) {
        if matches!(self.selection_dialog, Some(SelectionDialog::Applying(_))) {
            // The audited write has started; cancelling a dialog cannot undo
            // it. Keep rendering and receiving updates until its outcome arrives.
            return;
        }
        if self.selection_dialog.is_some() {
            let can_confirm = self.last_draw_area.is_some_and(|area| {
                self.selection_dialog.as_ref().is_some_and(|dialog| {
                    dialog.mode() == SelectionMode::Preview
                        && selection_can_confirm(area, &dialog.description())
                })
            });
            match action {
                KeyAction::Quit => {
                    self.selection_dialog = None;
                    self.should_quit = true;
                }
                KeyAction::Confirm if can_confirm => {
                    let paths = AppPaths::new();
                    self.spawn_selection_at(
                        tx,
                        paths.token_accounts_file(),
                        paths.history_db_file(),
                        Config::load_for_invocation,
                    );
                }
                KeyAction::Cancel | KeyAction::Escape => self.selection_dialog = None,
                KeyAction::Select | KeyAction::Confirm
                    if matches!(self.selection_dialog, Some(SelectionDialog::Notice(_))) =>
                {
                    self.selection_dialog = None;
                }
                _ => {}
            }
            // Navigation and refresh keypresses cannot retarget a pending
            // preview. Background observations may continue updating the grid.
            return;
        }
        // If help is shown, any key dismisses it
        if self.show_help && action != KeyAction::None {
            self.show_help = false;
            return;
        }

        match action {
            KeyAction::Quit | KeyAction::Escape => {
                self.should_quit = true;
            }
            KeyAction::SwitchDefault => self.preview_selection(),
            KeyAction::Refresh => {
                if let Some(history) = &mut self.history {
                    history.invalidate();
                }
                self.spawn_fetch(tx.clone());
            }
            KeyAction::Up => {
                self.move_selection_vertical(-1);
            }
            KeyAction::Down => {
                self.move_selection_vertical(1);
            }
            KeyAction::Left => {
                self.move_selection_horizontal(-1);
            }
            KeyAction::Right => {
                self.move_selection_horizontal(1);
            }
            KeyAction::Help => {
                self.show_help = !self.show_help;
            }
            KeyAction::Select => {
                if !self.payloads.is_empty() {
                    self.view = match self.view {
                        PanelView::Grid => PanelView::Details,
                        PanelView::Details | PanelView::History => PanelView::Grid,
                    };
                }
            }
            KeyAction::NextProvider | KeyAction::PreviousProvider | KeyAction::Sort => {
                let selected = self.daemon_key().cloned();
                if let Some(state) = &mut self.daemon {
                    if action == KeyAction::Sort {
                        state.cycle_order(Utc::now());
                    } else {
                        state.cycle_provider(action == KeyAction::PreviousProvider, Utc::now());
                    }
                    self.project_daemon(selected.as_ref());
                }
            }
            KeyAction::History => {
                if self.daemon_key().is_some() {
                    self.view = if self.view == PanelView::History {
                        PanelView::Details
                    } else {
                        PanelView::History
                    };
                }
            }
            KeyAction::Confirm | KeyAction::Cancel | KeyAction::None => {}
        }
        if !self.should_quit {
            self.spawn_history_fetch(tx);
        }
    }

    fn preview_selection(&mut self) {
        let selection = (|| {
            if self.daemon.is_some() || self.args.offline {
                return Err(CautError::Config(
                    "This view is read-only. Open a live direct TUI with saved accounts to change caut's default.".into(),
                ));
            }
            let payload = self.payloads.get(self.selected).ok_or_else(|| {
                CautError::Config("Select a saved account after live usage has loaded".into())
            })?;
            DefaultSelection::preview(
                &self.args,
                payload,
                &AppPaths::new().token_accounts_file(),
                &Config::load_for_invocation()?,
            )
        })();
        self.selection_dialog = Some(match selection {
            Ok(selection) => SelectionDialog::Preview(Box::new(selection)),
            Err(error) => SelectionDialog::Notice(safe_text(&error.to_string(), false)),
        });
    }

    fn spawn_selection_at(
        &mut self,
        tx: mpsc::Sender<RefreshMessage>,
        token_path: PathBuf,
        history_path: PathBuf,
        read_config: impl Fn() -> Result<Config> + Send + 'static,
    ) {
        if !matches!(self.selection_dialog, Some(SelectionDialog::Preview(_))) {
            return;
        }
        let Some(SelectionDialog::Preview(selection)) = self.selection_dialog.take() else {
            return;
        };
        self.selection_dialog = Some(SelectionDialog::Applying(format!(
            "Applying caut default: {} ({})\n\nThe confirmed change is in progress. Wait for its result before starting another selection.",
            safe_text(&selection.target.label, false),
            selection.provider.display_name(),
        )));
        tokio::spawn(async move {
            // SQLite audit writes can wait for another writer. Keep terminal
            // drawing and polling on the event loop while this operation runs.
            let message = tokio::task::spawn_blocking(move || {
                let result = selection.apply(&token_path, &history_path, read_config);
                selection_outcome(&selection, result)
            })
            .await
            .unwrap_or_else(|_| {
                "The selection task ended without a confirmed outcome. Inspect caut switch log and the saved default before retrying.".into()
            });
            let _ = tx.send(RefreshMessage::Selection(message)).await;
        });
    }

    fn complete_selection(&mut self, message: String) {
        if !matches!(self.selection_dialog, Some(SelectionDialog::Applying(_))) {
            return;
        }
        self.selection_dialog = Some(SelectionDialog::Notice(message));
        // Audit finalization can fail after a committed change. Re-read the
        // current selection on every outcome, while keeping the result visible.
        if let Some(poller) = &self.poller {
            poller.refresh();
        }
    }

    #[cfg(test)]
    fn confirm_selection_at(
        &mut self,
        token_path: &Path,
        history_path: &Path,
        read_config: impl Fn() -> Result<Config>,
    ) {
        let Some(SelectionDialog::Preview(selection)) = self.selection_dialog.take() else {
            return;
        };
        let result = selection.apply(token_path, history_path, read_config);
        self.selection_dialog = Some(SelectionDialog::Notice(selection_outcome(
            &selection, result,
        )));
    }

    /// Move through actual grid rows, including an incomplete final row.
    const fn move_selection_vertical(&mut self, delta: i32) {
        if self.payloads.is_empty() {
            return;
        }

        if delta < 0 {
            if let Some(selected) = self.selected.checked_sub(self.columns) {
                self.selected = selected;
            }
        } else if delta > 0 {
            let next_row_start = (self.selected / self.columns + 1) * self.columns;
            if next_row_start < self.payloads.len() {
                let next = self.selected.saturating_add(self.columns);
                self.selected = if next < self.payloads.len() {
                    next
                } else {
                    self.payloads.len() - 1
                };
            }
        }
    }

    /// Move within a row without wrapping into another account row.
    const fn move_selection_horizontal(&mut self, delta: i32) {
        if self.payloads.is_empty() {
            return;
        }

        let column = self.selected % self.columns;
        if delta < 0 && column > 0 {
            self.selected -= 1;
        } else if delta > 0 && column + 1 < self.columns && self.selected + 1 < self.payloads.len()
        {
            self.selected += 1;
        }
    }

    /// Spawn a background fetch task.
    fn spawn_fetch(&mut self, tx: mpsc::Sender<RefreshMessage>) {
        if self.daemon.is_none() {
            // One live coordinator owns all direct refreshes. A keypress can
            // refresh idle providers while a peer is still waiting on I/O.
            if let Some(poller) = &self.poller {
                poller.refresh();
            } else {
                self.poller = Some(UsagePoller::start(
                    self.args.clone(),
                    self.refresh_interval,
                    self.quota_alerts.as_ref().map(QuotaAlertMonitor::sink),
                ));
            }
            self.last_refresh = Instant::now();
            self.refresh_pending = true;
            return;
        }
        if self.refresh_pending {
            return; // Already fetching
        }

        self.refresh_pending = true;
        self.last_refresh = Instant::now();

        let daemon = self
            .daemon
            .as_ref()
            .expect("direct mode returned above")
            .source
            .clone();
        tokio::spawn(async move {
            let message = RefreshMessage::Daemon(daemon.fetch().await);
            let _ = tx.send(message).await;
        });
    }

    fn daemon_key(&self) -> Option<&AccountKey> {
        self.daemon.as_ref()?.key_at(self.selected)
    }

    fn spawn_history_fetch(&mut self, tx: mpsc::Sender<RefreshMessage>) {
        if self.view != PanelView::History {
            return;
        }
        let Some(key) = self.daemon_key().cloned() else {
            self.history = None;
            return;
        };
        if self
            .history
            .as_ref()
            .is_none_or(|history| history.key != key)
        {
            self.history = Some(HistoryState::new(key.clone()));
        }
        let Some(history) = &mut self.history else {
            return;
        };
        if self.history_pending.is_some() || !history.needs_refresh(self.refresh_interval) {
            return;
        }
        let Some(source) = self.daemon.as_ref().map(|state| state.source.clone()) else {
            return;
        };
        history.requested();
        self.history_pending = Some(key.clone());
        tokio::spawn(async move {
            let result = source.fetch_history(&key).await;
            let _ = tx.send(RefreshMessage::History(key, result)).await;
        });
    }

    fn update_history(&mut self, key: &AccountKey, result: Result<AccountHistory>) {
        if self.history_pending.as_ref() != Some(key) {
            return;
        }
        self.history_pending = None;
        // A response for an account left during the request cannot replace
        // the new selection's history. The next tick fetches that selection.
        if let Some(history) = &mut self.history
            && history.key == *key
            && self
                .daemon
                .as_ref()
                .and_then(|state| state.key_at(self.selected))
                == Some(key)
        {
            history.complete(result);
        }
    }

    fn update_from_daemon(&mut self, result: Result<FleetSnapshot>) {
        self.refresh_pending = false;
        let selected = self.daemon_key().cloned();
        if let Some(state) = &mut self.daemon {
            match result {
                Ok(snapshot) => state.update(snapshot, Utc::now()),
                Err(error) => state.fail(&error),
            }
            self.project_daemon(selected.as_ref());
        }
    }

    /// Reordering and renamed labels preserve the selected registry identity.
    fn project_daemon(&mut self, selected: Option<&AccountKey>) {
        if let Some(state) = &self.daemon {
            self.payloads = state.payloads();
            self.errors = state.warnings();
            self.last_update = state.oldest_observation();
            self.selected = selected
                .and_then(|key| state.position(key))
                .unwrap_or_else(|| self.selected.min(self.payloads.len().saturating_sub(1)));
        }
    }

    /// Detection is ordered independently of the UI's coalesced usage frames.
    /// Draining completed alerts never opens SQLite or waits for its writer.
    fn drain_alerts(&mut self) {
        while let Some(monitor) = &mut self.quota_alerts {
            match monitor.take_update() {
                Ok(Some(alerts)) => self.record_alerts(alerts),
                Ok(None) => break,
                Err(error) => {
                    self.quota_alert_failed(&error);
                    break;
                }
            }
        }
    }

    fn quota_alert_failed(&mut self, error: &CautError) {
        self.quota_alert_error = Some(error.to_string());
        self.quota_alerts = None;
    }

    fn record_alerts(&mut self, alerts: Vec<QuotaAlert>) {
        for alert in alerts {
            self.recent_alerts.insert(0, alert);
            self.recent_alerts.truncate(3);
        }
    }

    /// Update state from fetch results.
    fn update_from_results(&mut self, results: UsageResults) {
        self.refresh_pending = false;

        // The coordinator owns scoped fallback retention. An empty result can
        // invalidate a previous login; the view must not resurrect its data.
        let selected = self.payloads.get(self.selected).and_then(|previous| {
            results.payloads.iter().position(|payload| {
                payload.provider == previous.provider
                    && account_label(payload) == account_label(previous)
            })
        });
        self.payloads = results.payloads;
        self.last_update = self
            .payloads
            .iter()
            .map(|payload| payload.usage.updated_at)
            .min();
        self.selected =
            selected.unwrap_or_else(|| self.selected.min(self.payloads.len().saturating_sub(1)));

        self.errors = results.errors;
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;
    use crate::core::models::UsageCacheInfo;
    use crate::test_utils::make_test_provider_payload_minimal;

    fn test_args() -> UsageArgs {
        // Invalid provider selection returns a real fetch error before any
        // provider can be contacted, so lifecycle tests require no credentials.
        UsageArgs::try_parse_from(["caut", "--provider", "invalid-provider"])
            .expect("parse usage arguments")
    }

    #[test]
    fn daemon_and_offline_views_never_start_local_receipt_collection() {
        let mut daemon = daemon_app();
        daemon.start_collection();
        daemon.start_budgets();
        assert!(daemon.collection.is_none());
        assert!(daemon.budgets.is_none());

        let mut offline_args = test_args();
        offline_args.offline = true;
        let mut offline = App::new(offline_args, 30).with_notifications(notification_config());
        offline.start_collection();
        offline.start_budgets();
        assert!(offline.collection.is_none());
        assert!(offline.budgets.is_none());
        assert!(offline.quota_alerts.is_none());
    }

    #[tokio::test]
    async fn direct_view_collection_failures_survive_quota_refreshes() {
        let mut app = App::new(test_args(), 30);
        app.start_collection();
        let mut updates = app.collection.as_ref().unwrap().subscribe();
        tokio::time::timeout(Duration::from_secs(2), async {
            while app.display_errors().is_empty() {
                updates.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        let warnings = app.display_errors();
        assert_eq!(
            warnings,
            ["Local receipt capture: provider selection is unavailable"]
        );
        app.update_from_results(UsageResults {
            payloads: Vec::new(),
            errors: vec!["quota fetch failed".into()],
        });
        assert_eq!(app.display_errors()[0], warnings[0]);
        assert_eq!(app.display_errors()[1], "quota fetch failed");
        app.update_from_results(UsageResults {
            payloads: Vec::new(),
            errors: Vec::new(),
        });
        assert_eq!(app.display_errors(), warnings);
        let mut daemon = app.with_daemon(daemon_app().daemon.unwrap().source);
        daemon.start_collection();
        assert!(daemon.collection.is_none());
        assert_eq!(daemon.display_errors(), Vec::<String>::new());
    }

    #[tokio::test]
    async fn initial_fetch_runs_and_manual_refresh_recovers_after_error() {
        let mut app = App::new(test_args(), 30);
        let (tx, mut rx) = mpsc::channel(1);
        assert!(!app.refresh_pending);

        app.spawn_fetch(tx.clone());
        assert!(app.refresh_pending);
        app.handle_action(KeyAction::Refresh, tx.clone());

        let result = tokio::time::timeout(
            Duration::from_secs(5),
            app.poller.as_mut().unwrap().changed(),
        )
        .await
        .expect("initial fetch must complete")
        .expect("initial result");
        assert!(
            rx.try_recv().is_err(),
            "direct providers use their bounded snapshot stream"
        );
        assert!(result.payloads.is_empty());
        assert_ne!(result.errors, Vec::<String>::new());
        app.update_from_results(result);
        assert!(!app.refresh_pending);
        assert_ne!(app.errors, Vec::<String>::new());

        app.handle_action(KeyAction::Refresh, tx);
        assert!(app.refresh_pending);
        let retry = tokio::time::timeout(
            Duration::from_secs(5),
            app.poller.as_mut().unwrap().changed(),
        )
        .await
        .expect("manual retry must complete")
        .expect("retry result");
        app.update_from_results(retry);
        assert!(!app.refresh_pending);
    }

    #[test]
    fn cached_results_keep_their_observation_age() {
        let mut app = App::new(test_args(), 30);
        let observed_at = Utc::now() - chrono::Duration::hours(2);
        let mut cached = make_test_provider_payload_minimal("codex", "cli");
        cached.usage.updated_at = observed_at;
        cached.cache = Some(UsageCacheInfo {
            cached_at: observed_at,
            age_seconds: 7_200,
            stale: true,
            reason: "fallback".to_string(),
            fetch_error: Some("network unavailable".to_string()),
        });
        let fresh = make_test_provider_payload_minimal("claude", "oauth");
        app.update_from_results(UsageResults {
            payloads: vec![fresh, cached],
            errors: Vec::new(),
        });
        assert_eq!(app.last_update, Some(observed_at));

        // Only observations explicitly retained by the coordinator survive.
        let retained = app.payloads.clone();
        app.update_from_results(UsageResults {
            payloads: retained,
            errors: vec!["refresh failed".to_string()],
        });
        assert_eq!(app.payloads.len(), 2);
        assert_eq!(app.last_update, Some(observed_at));
        assert_eq!(app.errors, ["refresh failed"]);
    }

    #[test]
    fn construction_accepts_large_refresh_intervals_without_overflow() {
        let app = App::new(test_args(), u64::MAX);
        assert_eq!(app.refresh_interval, Duration::from_secs(u64::MAX));
        assert!(!app.refresh_pending);
    }

    fn account(provider: &str, label: &str) -> ProviderPayload {
        let mut payload = make_test_provider_payload_minimal(provider, "oauth");
        payload.account = Some(label.to_string());
        payload
    }

    struct SelectionFixture {
        _dir: tempfile::TempDir,
        tokens: PathBuf,
        history: PathBuf,
        args: UsageArgs,
        payload: ProviderPayload,
    }

    impl SelectionFixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let tokens = dir.path().join("accounts.json");
            let history = dir.path().join("history.sqlite");
            TokenAccountStore::update(&tokens, |store| {
                for label in ["personal", "work", "team"] {
                    store.add(
                        Provider::Zai,
                        TokenAccount::new(label, format!("private-{label}")),
                    )?;
                }
                Ok(())
            })
            .unwrap();
            let args = UsageArgs {
                provider: Some("zai".into()),
                source: Some("api".into()),
                all_accounts: true,
                ..UsageArgs::default()
            };
            let store = TokenAccountStore::load(&tokens).unwrap();
            let id = store
                .get_by_label(Provider::Zai, "work")
                .unwrap()
                .id
                .clone();
            let scopes = saved_account_scopes(&args, &Config::default(), store).unwrap();
            let mut payload = account("zai", "work");
            payload.source = "api".into();
            payload.observation_scope = Some(scopes[&(Provider::Zai, id)].clone());
            Self {
                _dir: dir,
                tokens,
                history,
                args,
                payload,
            }
        }

        fn preview(&self) -> DefaultSelection {
            DefaultSelection::preview(&self.args, &self.payload, &self.tokens, &Config::default())
                .unwrap()
        }

        fn app(&self) -> App {
            let mut app = App::new(self.args.clone(), 30);
            app.payloads = vec![self.payload.clone()];
            app.selection_dialog = Some(SelectionDialog::Preview(Box::new(self.preview())));
            app
        }
    }

    #[test]
    fn default_preview_and_cancellation_never_write_selection_or_audit() {
        let _lock = crate::test_utils::lock_env();
        let fixture = SelectionFixture::new();
        let before = std::fs::read(&fixture.tokens).unwrap();
        let mut app = fixture.app();
        let (tx, _rx) = mpsc::channel(1);
        assert_eq!(std::fs::read(&fixture.tokens).unwrap(), before);
        assert!(!fixture.history.exists());

        // The visible-mode guard also applies to keyboard confirmation.
        assert!(app.last_draw_area.is_none());
        app.last_draw_area = Some(ratatui::layout::Rect::new(0, 0, 20, 8));
        app.handle_action(KeyAction::Confirm, tx.clone());
        assert!(matches!(
            app.selection_dialog,
            Some(SelectionDialog::Preview(_))
        ));

        // Enter is ordinary navigation, not consent to change an account.
        app.handle_action(KeyAction::Select, tx.clone());
        assert!(matches!(
            app.selection_dialog,
            Some(SelectionDialog::Preview(_))
        ));
        app.handle_action(KeyAction::Down, tx.clone());
        assert_eq!(app.selected, 0);
        app.update_from_results(UsageResults {
            payloads: vec![account("zai", "a different refreshed row")],
            errors: Vec::new(),
        });
        let Some(SelectionDialog::Preview(preview)) = &app.selection_dialog else {
            panic!("refresh must not replace confirmation state");
        };
        assert_eq!(preview.target.label, "work");
        app.handle_action(KeyAction::Cancel, tx.clone());
        assert!(app.selection_dialog.is_none());
        assert!(!app.should_quit);
        assert_eq!(std::fs::read(&fixture.tokens).unwrap(), before);
        assert!(!fixture.history.exists());

        app.selection_dialog = Some(SelectionDialog::Preview(Box::new(fixture.preview())));
        app.handle_action(KeyAction::Escape, tx);
        assert!(app.selection_dialog.is_none());
        assert!(!app.should_quit);
        assert_eq!(std::fs::read(&fixture.tokens).unwrap(), before);
        assert!(!fixture.history.exists());
    }

    #[tokio::test]
    async fn pending_default_selection_keeps_events_responsive_and_starts_only_once() {
        let _lock = crate::test_utils::lock_env();
        let fixture = SelectionFixture::new();
        let mut app = fixture.app();
        let before = std::fs::read(&fixture.tokens).unwrap();
        let (tx, mut rx) = mpsc::channel(1);
        let (entered, started) = tokio::sync::oneshot::channel();
        let entered = std::sync::Mutex::new(Some(entered));
        let (release, wait) = std::sync::mpsc::channel();
        app.spawn_selection_at(
            tx.clone(),
            fixture.tokens.clone(),
            fixture.history.clone(),
            move || {
                let entered = entered.lock().unwrap().take();
                if let Some(entered) = entered {
                    let _ = entered.send(());
                    wait.recv().unwrap();
                }
                Ok(Config::default())
            },
        );
        tokio::time::timeout(Duration::from_secs(5), started)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            app.selection_dialog,
            Some(SelectionDialog::Applying(_))
        ));
        for action in [
            KeyAction::Confirm,
            KeyAction::SwitchDefault,
            KeyAction::Escape,
            KeyAction::Cancel,
            KeyAction::Quit,
        ] {
            app.handle_action(action, tx.clone());
            assert!(matches!(
                app.selection_dialog,
                Some(SelectionDialog::Applying(_))
            ));
        }
        assert!(!app.should_quit);
        assert_eq!(std::fs::read(&fixture.tokens).unwrap(), before);
        assert!(!fixture.history.exists());
        app.update_from_results(UsageResults {
            payloads: Vec::new(),
            errors: Vec::new(),
        });
        assert!(matches!(
            app.selection_dialog,
            Some(SelectionDialog::Applying(_))
        ));
        release.send(()).unwrap();
        let message = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap();
        let RefreshMessage::Selection(message) = message else {
            panic!("expected selection completion");
        };
        app.complete_selection(message);
        assert!(matches!(
            app.selection_dialog,
            Some(SelectionDialog::Notice(_))
        ));
        assert_eq!(
            TokenAccountStore::load(&fixture.tokens)
                .unwrap()
                .get_active(Provider::Zai)
                .unwrap()
                .label,
            "work"
        );
        assert!(rx.try_recv().is_err());
        app.handle_action(KeyAction::Escape, tx);
        assert!(app.selection_dialog.is_none());
    }

    #[test]
    fn confirmed_default_is_persisted_with_exact_ids_and_tui_audit_origin() {
        let _lock = crate::test_utils::lock_env();
        let fixture = SelectionFixture::new();
        let before = TokenAccountStore::load(&fixture.tokens).unwrap();
        let previous = before.get_active(Provider::Zai).unwrap().id.clone();
        let target = before
            .get_by_label(Provider::Zai, "work")
            .unwrap()
            .id
            .clone();
        let mut app = fixture.app();
        app.confirm_selection_at(&fixture.tokens, &fixture.history, || Ok(Config::default()));
        let after = TokenAccountStore::load(&fixture.tokens).unwrap();
        assert_eq!(after.get_active(Provider::Zai).unwrap().id, target);
        assert_eq!(
            before.get_provider(Provider::Zai).unwrap().accounts,
            after.get_provider(Provider::Zai).unwrap().accounts,
        );
        let history = crate::storage::HistoryStore::open_read_only(&fixture.history)
            .unwrap()
            .unwrap();
        let now = Utc::now();
        let events = history
            .switch_history()
            .list(&crate::storage::switches::SwitchFilter {
                provider: Some(Provider::Zai),
                since: now - chrono::Duration::minutes(1),
                until: now + chrono::Duration::minutes(1),
                limit: 10,
            })
            .unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].from_account.as_ref().unwrap().id, previous);
        assert_eq!(events[0].to_account.as_ref().unwrap().id, target);
        assert_eq!(events[0].scope, "caut_default");
        assert_eq!(events[0].origin, "tui");
        assert_eq!(events[0].operation, "set_active");
        assert_eq!(events[0].status, "succeeded");
        assert_eq!(events[0].trigger, "manual");
        let Some(SelectionDialog::Notice(message)) = &app.selection_dialog else {
            panic!("selection outcome must remain visible");
        };
        assert!(message.contains("caut default set to work"));
        assert!(message.contains("Future caut invocations"));
        assert!(!message.contains("private-work"));

        // Confirming the same default does not create an extra audit event.
        assert!(
            !fixture
                .preview()
                .apply(&fixture.tokens, &fixture.history, || Ok(Config::default()))
                .unwrap()
        );
        assert_eq!(
            history
                .switch_history()
                .list(&crate::storage::switches::SwitchFilter {
                    provider: Some(Provider::Zai),
                    since: now - chrono::Duration::minutes(1),
                    until: now + chrono::Duration::minutes(1),
                    limit: 10,
                })
                .unwrap()
                .len(),
            1,
        );
    }

    #[test]
    fn default_confirmation_rejects_changed_identity_credentials_and_previous_default() {
        let _lock = crate::test_utils::lock_env();
        for change in [
            "default",
            "credential",
            "replacement",
            "duplicate-id",
            "duplicate-label",
        ] {
            let fixture = SelectionFixture::new();
            let mut app = fixture.app();
            let mut data = TokenAccountStore::load(&fixture.tokens)
                .unwrap()
                .data()
                .clone();
            let provider = data.providers.get_mut("zai").unwrap();
            match change {
                "default" => provider.active_index = 2,
                "credential" => provider.accounts[1].token = "replacement-private-token".into(),
                "replacement" => provider.accounts[1] = TokenAccount::new("work", "private-work"),
                "duplicate-id" => provider.accounts[2].id = provider.accounts[1].id.clone(),
                "duplicate-label" => provider.accounts[2].label = " WORK ".into(),
                _ => unreachable!(),
            }
            std::fs::write(&fixture.tokens, serde_json::to_vec(&data).unwrap()).unwrap();
            let before = std::fs::read(&fixture.tokens).unwrap();
            if change != "default" {
                assert!(
                    DefaultSelection::preview(
                        &fixture.args,
                        &fixture.payload,
                        &fixture.tokens,
                        &Config::default(),
                    )
                    .is_err(),
                    "{change}",
                );
            }
            app.confirm_selection_at(&fixture.tokens, &fixture.history, || Ok(Config::default()));
            assert_eq!(std::fs::read(&fixture.tokens).unwrap(), before, "{change}");
            assert!(!fixture.history.exists(), "{change}");
            let Some(SelectionDialog::Notice(message)) = &app.selection_dialog else {
                panic!("rejection must remain visible");
            };
            assert!(message.contains("changed"), "{change}: {message}");
            assert!(!message.contains("private-token"));
        }
    }

    #[test]
    fn default_preview_requires_a_registered_scope_and_confirmation_rechecks_source_policy() {
        let _lock = crate::test_utils::lock_env();
        let fixture = SelectionFixture::new();
        for scope in [None, Some("native-login-scope".to_string())] {
            let mut payload = fixture.payload.clone();
            payload.observation_scope = scope;
            // The same visible label is never a substitute for the saved ID.
            assert!(
                DefaultSelection::preview(
                    &fixture.args,
                    &payload,
                    &fixture.tokens,
                    &Config::default(),
                )
                .is_err()
            );
        }
        let mut wrong_label = fixture.payload.clone();
        wrong_label.account = Some("personal".into());
        assert!(
            DefaultSelection::preview(
                &fixture.args,
                &wrong_label,
                &fixture.tokens,
                &Config::default(),
            )
            .is_err()
        );
        let before = std::fs::read(&fixture.tokens).unwrap();
        let mut app = fixture.app();
        app.confirm_selection_at(&fixture.tokens, &fixture.history, || {
            let mut config = Config::default();
            config
                .providers
                .settings
                .entry("zai".into())
                .or_default()
                .api_base = Some("https://api.z.ai/api/paas/v4/".into());
            Ok(config)
        });
        assert_eq!(std::fs::read(&fixture.tokens).unwrap(), before);
        assert!(!fixture.history.exists());
        let Some(SelectionDialog::Notice(message)) = &app.selection_dialog else {
            panic!("policy change must remain visible");
        };
        assert!(message.contains("source configuration changed"));
    }

    #[test]
    fn daemon_and_offline_views_cannot_open_a_mutating_selection_preview() {
        let (tx, _rx) = mpsc::channel(1);
        let mut offline_args = test_args();
        offline_args.offline = true;
        for mut app in [daemon_app(), App::new(offline_args, 30)] {
            app.handle_action(KeyAction::SwitchDefault, tx.clone());
            let Some(SelectionDialog::Notice(message)) = &app.selection_dialog else {
                panic!("read-only mode must explain unavailable selection");
            };
            assert!(message.contains("read-only"));
        }
    }

    #[test]
    fn selection_tracks_the_account_across_reordering_and_source_changes() {
        let mut app = App::new(test_args(), 30);
        app.payloads = vec![
            account("claude", "personal"),
            account("claude", "work"),
            account("codex", "work"),
        ];
        app.selected = 1;
        let mut selected = account("claude", "work");
        selected.source = "web".to_string();
        app.update_from_results(UsageResults {
            payloads: vec![
                account("codex", "work"),
                account("claude", "personal"),
                selected,
            ],
            errors: Vec::new(),
        });
        assert_eq!(app.selected, 2);
        assert_eq!(app.payloads[app.selected].provider, "claude");

        app.update_from_results(UsageResults {
            payloads: vec![account("claude", "personal")],
            errors: vec!["claude (work): unavailable".to_string()],
        });
        assert_eq!(app.selected, 0);
    }

    #[test]
    fn navigation_follows_responsive_columns_and_incomplete_rows() {
        let mut app = App::new(test_args(), 30);
        app.payloads = (0..8).map(|i| account("claude", &i.to_string())).collect();
        for (width, next) in [(40, 3), (80, 4), (120, 5), (160, 6)] {
            app.columns = grid_columns(width);
            app.selected = 2;
            app.move_selection_vertical(1);
            assert_eq!(app.selected, next, "navigation at width {width}");
            app.move_selection_vertical(-1);
            assert_eq!(app.selected, 2);
        }

        app.columns = 3;
        app.selected = 5;
        app.move_selection_horizontal(1);
        assert_eq!(app.selected, 5, "right does not wrap into the next row");
        app.move_selection_vertical(1);
        assert_eq!(app.selected, 7, "down selects the last remaining column");
        app.move_selection_vertical(1);
        assert_eq!(app.selected, 7);
        app.move_selection_horizontal(-1);
        assert_eq!(app.selected, 6);
        app.move_selection_horizontal(-1);
        assert_eq!(app.selected, 6, "left stays in the same row");

        app.columns = 1;
        app.move_selection_horizontal(1);
        assert_eq!(app.selected, 6);
        app.move_selection_vertical(1);
        assert_eq!(app.selected, 7);
    }

    #[test]
    fn empty_refresh_clears_invalidated_accounts_and_their_forecasts() {
        use crate::core::prediction::UsageForecasts;

        let mut app = App::new(test_args(), 30);
        let mut payload = account("claude", "work");
        payload.forecasts = Some(UsageForecasts {
            forecast_as_of: Utc::now(),
            primary_forecast: None,
            secondary_forecast: None,
            tertiary_forecast: None,
            scoped_forecasts: Vec::new(),
            provider_cost_forecast: None,
            history_error: None,
        });
        app.update_from_results(UsageResults {
            payloads: vec![account("codex", "personal"), payload],
            errors: Vec::new(),
        });
        app.selected = 1;
        app.refresh_pending = true;
        app.update_from_results(UsageResults {
            payloads: Vec::new(),
            errors: vec!["selected credentials changed during provider cooldown".to_string()],
        });
        assert!(
            app.payloads.is_empty(),
            "invalidated account data must disappear"
        );
        assert_eq!(app.last_update, None);
        assert_eq!(app.selected, 0);
        assert!(!app.refresh_pending);
        assert_eq!(
            app.errors,
            ["selected credentials changed during provider cooldown"]
        );
    }

    #[test]
    fn enter_opens_and_closes_selected_account_details() {
        let mut app = App::new(test_args(), 30);
        let (tx, _rx) = mpsc::channel(1);
        app.handle_action(KeyAction::Select, tx.clone());
        assert_eq!(app.view, PanelView::Grid);
        app.payloads = vec![account("claude", "work")];
        app.handle_action(KeyAction::Select, tx.clone());
        assert_eq!(app.view, PanelView::Details);
        app.handle_action(KeyAction::Select, tx);
        assert_eq!(app.view, PanelView::Grid);
    }

    fn daemon_snapshot(rows: &[(&str, &str, &str, f64)], observed: DateTime<Utc>) -> FleetSnapshot {
        let accounts: Vec<_> = rows
            .iter()
            .map(|&(id, provider, label, used)| {
                serde_json::json!({
                    "account_id":id, "provider":provider, "label":label,
                    "fetched_at":observed, "source":"oauth", "usage_complete":true,
                    "usage": {"updatedAt":observed, "primary":{"usedPercent":used}}
                })
            })
            .collect();
        super::super::fleet::parse_snapshot(
            &serde_json::json!({
                "schemaVersion":"caut.v1", "accounts":accounts
            })
            .to_string(),
            observed,
        )
        .unwrap()
    }

    fn daemon_app() -> App {
        let args = crate::cli::args::DashboardArgs::parse_from(["dashboard", "--daemon"]);
        App::new(args.to_usage_args(), 30).with_daemon(DaemonSource::from_args(&args).unwrap())
    }

    #[test]
    fn daemon_selection_survives_duplicate_labels_renaming_and_sort_changes() {
        let observed = Utc::now() - chrono::Duration::seconds(10);
        let mut app = daemon_app();
        app.update_from_daemon(Ok(daemon_snapshot(
            &[
                ("a", "claude", "same", 20.0),
                ("b", "claude", "same", 80.0),
                ("c", "codex", "work", 5.0),
            ],
            observed,
        )));
        app.selected = 1;
        let selected = app.daemon_key().unwrap().clone();
        app.update_from_daemon(Ok(daemon_snapshot(
            &[
                ("a", "claude", "same", 80.0),
                ("c", "codex", "work", 5.0),
                ("b", "claude", "renamed", 10.0),
            ],
            observed,
        )));
        assert_eq!(app.daemon_key(), Some(&selected));
        assert_eq!(app.selected, 0);
        assert_eq!(
            app.payloads[app.selected].account.as_deref(),
            Some("renamed")
        );
        let (tx, _rx) = mpsc::channel(1);
        app.handle_action(KeyAction::Sort, tx.clone());
        assert_eq!(app.daemon_key(), Some(&selected));
        app.handle_action(KeyAction::NextProvider, tx);
        assert_eq!(app.payloads.len(), 2);
        assert_eq!(app.daemon_key(), Some(&selected));
    }

    #[test]
    fn daemon_failure_keeps_old_data_but_successful_empty_response_clears_it() {
        let observed = Utc::now() - chrono::Duration::hours(2);
        let mut app = daemon_app();
        app.update_from_daemon(Ok(daemon_snapshot(
            &[("a", "claude", "work", 25.0)],
            observed,
        )));
        app.refresh_pending = true;
        app.update_from_daemon(Err(CautError::Config("connection refused".into())));
        assert!(!app.refresh_pending);
        assert_eq!(app.payloads.len(), 1);
        assert_eq!(app.last_update, Some(observed));
        assert_eq!(app.payloads[0].usage.updated_at, observed);
        assert!(app.errors[0].contains("Daemon unavailable"));
        assert_eq!(
            app.daemon.as_ref().unwrap().view(Utc::now()).counts.stale,
            1
        );

        app.update_from_daemon(Ok(daemon_snapshot(&[], observed)));
        assert!(app.payloads.is_empty());
        assert_eq!(app.errors, Vec::<String>::new());
        assert_eq!(app.last_update, None);
        assert_eq!(app.selected, 0);
    }

    fn history_text(app: &App) -> String {
        let area = ratatui::layout::Rect::new(0, 0, 90, 20);
        let mut buffer = ratatui::buffer::Buffer::empty(area);
        app.history
            .as_ref()
            .unwrap()
            .render("same", false, area, &mut buffer);
        buffer
            .content()
            .iter()
            .map(ratatui::buffer::Cell::symbol)
            .collect()
    }

    async fn mount_history_response(
        server: &wiremock::MockServer,
        key: &AccountKey,
        body: serde_json::Value,
    ) {
        use wiremock::matchers::{header, method, path, query_param};
        wiremock::Mock::given(method("GET"))
            .and(path("/api/v1/history/claude"))
            .and(header("authorization", "Bearer history-view-secret"))
            .and(query_param("account", key.id.as_str()))
            .and(query_param("resolution", "daily"))
            .and(query_param("days", "7"))
            .and(query_param("limit", "7"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(body))
            .expect(1)
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn daemon_history_authenticates_and_discards_late_results_after_navigation() {
        use crate::tui::history::test_response;

        let server = wiremock::MockServer::start().await;
        let temp = tempfile::tempdir().unwrap();
        let pid = temp.path().join("monitor.json");
        let token = temp.path().join("api-token");
        std::fs::write(&token, "history-view-secret").unwrap();
        let _owner =
            crate::cli::daemon::Registration::publish(Some(&pid), *server.address()).unwrap();
        let mut args = crate::cli::args::DashboardArgs::parse_from(["dashboard", "--daemon"]);
        args.pid_file = Some(pid);
        args.api_token_file = Some(token);
        let mut app =
            App::new(args.to_usage_args(), 30).with_daemon(DaemonSource::from_args(&args).unwrap());
        let first = AccountKey {
            provider: crate::core::provider::Provider::Claude,
            id: "Case/Team+One&Two".into(),
        };
        let second = AccountKey {
            provider: first.provider,
            id: "second-account".into(),
        };
        mount_history_response(&server, &first, test_response(&first)).await;
        let mut second_body = test_response(&second);
        second_body["data"][2]["costUsd"] = serde_json::json!(99.5);
        mount_history_response(&server, &second, second_body).await;
        app.update_from_daemon(Ok(daemon_snapshot(
            &[
                (&first.id, "claude", "same", 20.0),
                (&second.id, "claude", "same", 80.0),
            ],
            Utc::now() - chrono::Duration::seconds(10),
        )));

        let (tx, mut rx) = mpsc::channel(1);
        app.handle_action(KeyAction::History, tx.clone());
        assert_eq!(app.view, PanelView::History);
        assert_eq!(app.history_pending.as_ref(), Some(&first));
        app.handle_action(KeyAction::Down, tx.clone());
        assert_eq!(app.daemon_key(), Some(&second));
        assert_eq!(app.history.as_ref().unwrap().key, second);
        app.spawn_history_fetch(tx.clone());
        assert_eq!(app.history_pending.as_ref(), Some(&first));

        let message = tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await
            .unwrap()
            .unwrap();
        let RefreshMessage::History(key, result) = message else {
            panic!("expected history");
        };
        assert_eq!(key, first);
        assert!(result.is_ok());
        app.update_history(&key, result);
        assert!(app.history_pending.is_none());
        assert!(history_text(&app).contains("Loading saved history"));
        assert!(!history_text(&app).contains("5.75"));

        app.spawn_history_fetch(tx.clone());
        let message = tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await
            .unwrap()
            .unwrap();
        let RefreshMessage::History(key, result) = message else {
            panic!("expected history");
        };
        assert_eq!(key, second);
        app.update_history(&key, result);
        assert!(history_text(&app).contains("99.50"));
        assert!(!history_text(&app).contains("5.75"));
        app.handle_action(KeyAction::History, tx.clone());
        assert_eq!(app.view, PanelView::Details);
        app.handle_action(KeyAction::History, tx);
        assert_eq!(app.view, PanelView::History);
        assert!(app.history_pending.is_none());
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
        server.verify().await;
    }

    fn notification_config() -> QuotaAlertConfig {
        toml::from_str("enabled = true\nthresholds_percent = [70, 85, 95]\ncooldown_seconds = 900")
            .unwrap()
    }

    fn notifying_app() -> App {
        let mut app = App::new(test_args(), 30);
        // In-memory injection exercises the real detector without configuring
        // any external desktop or webhook destination.
        app.quota_alerts =
            Some(QuotaAlertMonitor::start(QuotaAlerts::new(notification_config())).unwrap());
        app
    }

    fn alert_payload(account: &str, percent: f64, at: DateTime<Utc>) -> ProviderPayload {
        let mut payload = make_test_provider_payload_minimal("claude", "oauth");
        payload.account = Some(account.into());
        payload.usage.updated_at = at;
        payload.usage.primary = Some(crate::core::models::RateWindow {
            resets_at: Some(at + chrono::Duration::hours(1)),
            ..crate::core::models::RateWindow::new(percent)
        });
        payload
    }

    fn show_observation(app: &mut App, payload: ProviderPayload) {
        // Emulate the live coordinator's FIFO handoff, before the view sees its
        // latest usage frame. Wait for this frame even when it emits no alert.
        if let Some(monitor) = &mut app.quota_alerts {
            let alerts = tokio_test::block_on(async {
                monitor
                    .sink()
                    .reserve()
                    .await
                    .unwrap()
                    .submit(vec![payload.clone()], Utc::now());
                monitor.changed().await.unwrap()
            });
            app.record_alerts(alerts);
        }
        app.update_from_results(UsageResults {
            payloads: vec![payload],
            errors: Vec::new(),
        });
    }

    fn advance_observation(payload: &mut ProviderPayload) {
        payload.usage.updated_at += chrono::Duration::seconds(1);
        if let Some(forecasts) = &mut payload.forecasts {
            forecasts.forecast_as_of = payload.usage.updated_at;
        }
    }

    #[test]
    fn direct_tui_threshold_alerts_escalate_per_account_and_remain_bounded() {
        use crate::core::quota_alerts::AlertCondition;
        let at = Utc::now() - chrono::Duration::seconds(10);
        let mut app = notifying_app();
        let mut current = alert_payload("work", 69.0, at);
        show_observation(&mut app, current.clone());
        assert!(app.recent_alerts.is_empty());
        for (percent, expected) in [(70.0, 1), (85.0, 2), (85.0, 2)] {
            advance_observation(&mut current);
            current.usage.primary.as_mut().unwrap().used_percent = percent;
            show_observation(&mut app, current.clone());
            assert_eq!(app.recent_alerts.len(), expected);
        }
        show_observation(&mut app, alert_payload("personal", 90.0, at));
        assert_eq!(app.recent_alerts.len(), 3);
        assert_eq!(app.recent_alerts[0].account.as_deref(), Some("personal"));
        current.usage.primary.as_mut().unwrap().used_percent = 95.0;
        advance_observation(&mut current);
        show_observation(&mut app, current);
        assert_eq!(app.recent_alerts.len(), 3);
        assert_eq!(app.recent_alerts[0].account.as_deref(), Some("work"));
        assert!(matches!(
            app.recent_alerts[0].condition,
            AlertCondition::Threshold { percent: 95 }
        ));
        assert!(
            !app.recent_alerts
                .iter()
                .any(|alert| matches!(alert.condition, AlertCondition::Threshold { percent: 70 }))
        );
    }

    #[tokio::test]
    async fn direct_tui_keeps_transient_alerts_when_usage_frames_are_coalesced() {
        let at = Utc::now() - chrono::Duration::seconds(10);
        let mut app = notifying_app();
        let sink = app.quota_alerts.as_ref().unwrap().sink();
        let mut latest = None;
        for (offset, percent) in [(0, 90.0), (1, 20.0), (2, 90.0)] {
            let observed = at + chrono::Duration::seconds(offset);
            let payload = alert_payload("work", percent, observed);
            sink.reserve()
                .await
                .unwrap()
                .submit(vec![payload.clone()], observed);
            latest = Some(payload);
        }
        // A slow terminal may see only the latest usage frame. The detector's
        // separate FIFO must retain both crossings and their intervening recovery.
        app.update_from_results(UsageResults {
            payloads: vec![latest.unwrap()],
            errors: Vec::new(),
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            while app.recent_alerts.len() != 2 {
                app.drain_alerts();
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            app.recent_alerts[0].observed_at,
            at + chrono::Duration::seconds(2)
        );
        assert_eq!(app.recent_alerts[1].observed_at, at);
        assert_eq!(app.payloads.len(), 1);
    }

    #[test]
    fn notification_worker_failure_remains_visible_after_usage_updates() {
        let mut app = notifying_app();
        let failure =
            CautError::Config("Quota alert monitoring ended before its next update".into());
        let message = failure.to_string();
        // Startup and receive failures share this path. A usage frame can
        // already be ready in the same UI tick that handles disconnection.
        app.quota_alert_failed(&failure);
        app.update_from_results(UsageResults {
            payloads: Vec::new(),
            errors: vec!["provider request failed".into()],
        });
        assert_eq!(
            app.display_errors(),
            [message.clone(), "provider request failed".into()]
        );
        app.update_from_results(UsageResults {
            payloads: vec![alert_payload("work", 50.0, Utc::now())],
            errors: Vec::new(),
        });
        assert_eq!(app.display_errors(), [message]);
        assert!(app.quota_alerts.is_none());
    }

    #[test]
    fn direct_tui_forecast_alerts_require_recent_history_and_escalate() {
        use crate::core::prediction::{
            ForecastMethod, ForecastStatus, UsageForecast, UsageForecasts,
        };
        use crate::core::quota_alerts::AlertCondition;
        let at = Utc::now() - chrono::Duration::seconds(10);
        let mut current = alert_payload("work", 50.0, at);
        current.forecasts = Some(UsageForecasts {
            forecast_as_of: at,
            primary_forecast: Some(UsageForecast {
                status: ForecastStatus::Exhausting,
                method: Some(ForecastMethod::WindowPace),
                velocity_percent_per_hour: Some(20.0),
                time_to_limit_seconds: Some(25.0 * 60.0),
                will_last_to_reset: Some(false),
                historical_range: None,
            }),
            secondary_forecast: None,
            tertiary_forecast: None,
            scoped_forecasts: Vec::new(),
            provider_cost_forecast: None,
            history_error: None,
        });
        let mut app = notifying_app();
        show_observation(&mut app, current.clone());
        assert!(app.recent_alerts.is_empty());
        current
            .forecasts
            .as_mut()
            .unwrap()
            .primary_forecast
            .as_mut()
            .unwrap()
            .method = Some(ForecastMethod::RecentHistory);
        advance_observation(&mut current);
        show_observation(&mut app, current.clone());
        assert_eq!(app.recent_alerts.len(), 1);
        assert!(matches!(
            app.recent_alerts[0].condition,
            AlertCondition::Forecast {
                within_minutes: 30,
                ..
            }
        ));
        advance_observation(&mut current);
        show_observation(&mut app, current.clone());
        assert_eq!(app.recent_alerts.len(), 1);
        current
            .forecasts
            .as_mut()
            .unwrap()
            .primary_forecast
            .as_mut()
            .unwrap()
            .time_to_limit_seconds = Some(5.0 * 60.0);
        advance_observation(&mut current);
        show_observation(&mut app, current);
        assert_eq!(app.recent_alerts.len(), 2);
        assert!(matches!(
            app.recent_alerts[0].condition,
            AlertCondition::Forecast {
                within_minutes: 10,
                ..
            }
        ));
    }

    #[test]
    fn cached_stale_failed_and_future_results_do_not_create_or_rearm_tui_alerts() {
        let at = Utc::now() - chrono::Duration::seconds(10);
        let mut app = notifying_app();
        let mut current = alert_payload("work", 85.0, at);
        let mut cached = current.clone();
        cached.cache = Some(UsageCacheInfo {
            cached_at: at,
            age_seconds: 10,
            stale: false,
            reason: "fallback".into(),
            fetch_error: Some("offline".into()),
        });
        show_observation(&mut app, cached.clone());
        let mut stale = current.clone();
        stale.usage.updated_at = Utc::now() - chrono::Duration::hours(2);
        show_observation(&mut app, stale);
        let mut future = current.clone();
        future.usage.updated_at = Utc::now() + chrono::Duration::minutes(1);
        show_observation(&mut app, future);
        assert!(app.recent_alerts.is_empty());
        show_observation(&mut app, current.clone());
        assert_eq!(app.recent_alerts.len(), 1);
        app.update_from_results(UsageResults {
            payloads: Vec::new(),
            errors: vec!["offline".into()],
        });
        assert_eq!(app.recent_alerts.len(), 1);
        assert!(
            app.payloads.is_empty(),
            "preserve authoritative polling semantics"
        );
        cached.usage.primary.as_mut().unwrap().used_percent = 20.0;
        advance_observation(&mut cached);
        show_observation(&mut app, cached);
        current.usage.updated_at += chrono::Duration::seconds(2);
        show_observation(&mut app, current);
        assert_eq!(
            app.recent_alerts.len(),
            1,
            "cached recovery must not rearm the threshold"
        );
    }

    struct AlertDataDirectory(Option<std::ffi::OsString>);

    impl AlertDataDirectory {
        #[allow(unsafe_code)]
        fn set(path: &std::path::Path) -> Self {
            let previous = std::env::var_os("CAUT_DATA_DIR");
            // The caller holds the shared environment lock for this guard's lifetime.
            unsafe {
                std::env::set_var("CAUT_DATA_DIR", path);
            }
            Self(previous)
        }
    }

    impl Drop for AlertDataDirectory {
        #[allow(unsafe_code)]
        fn drop(&mut self) {
            // Restore even if an assertion unwinds; the environment lock is still held.
            unsafe {
                if let Some(previous) = &self.0 {
                    std::env::set_var("CAUT_DATA_DIR", previous);
                } else {
                    std::env::remove_var("CAUT_DATA_DIR");
                }
            }
        }
    }

    #[test]
    fn direct_tui_uses_persistent_cooldowns_while_disabled_and_daemon_views_do_not_write() {
        let _env = crate::test_utils::lock_env();
        let temp = tempfile::tempdir().unwrap();
        let _directory = AlertDataDirectory::set(temp.path());
        let path = temp.path().join("usage-history.sqlite");
        let at = Utc::now() - chrono::Duration::seconds(10);
        let mut daemon = daemon_app().with_notifications(notification_config());
        daemon.update_from_daemon(Ok(daemon_snapshot(&[("a", "claude", "work", 99.0)], at)));
        assert!(daemon.quota_alerts.is_none());
        assert!(daemon.recent_alerts.is_empty());
        assert!(!path.exists());
        let mut disabled =
            App::new(test_args(), 30).with_notifications(QuotaAlertConfig::default());
        show_observation(&mut disabled, alert_payload("work", 99.0, at));
        assert!(disabled.recent_alerts.is_empty());
        assert!(!path.exists());

        let mut first = App::new(test_args(), 30).with_notifications(notification_config());
        let mut current = alert_payload("work", 85.0, at);
        show_observation(&mut first, current.clone());
        assert_eq!(first.recent_alerts.len(), 1);
        drop(first);
        let mut restarted = App::new(test_args(), 30).with_notifications(notification_config());
        advance_observation(&mut current);
        show_observation(&mut restarted, current.clone());
        assert!(restarted.recent_alerts.is_empty());
        current.usage.primary.as_mut().unwrap().used_percent = 95.0;
        advance_observation(&mut current);
        show_observation(&mut restarted, current);
        assert_eq!(restarted.recent_alerts.len(), 1);
        let conn = rusqlite::Connection::open(&path).unwrap();
        let recorded: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM quota_alert_events WHERE origin='watch'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(recorded, 2);
    }
}
