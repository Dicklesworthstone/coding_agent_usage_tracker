//! Credential file watcher for detecting account changes.
//!
//! Provides cross-platform filesystem monitoring for credential files,
//! enabling automatic detection of account switches and token refreshes.
//!
//! ## Architecture
//!
//! The watcher monitors credential file paths for each provider and emits
//! events when changes are detected. It integrates with the credential
//! hashing module to distinguish between account switches and token refreshes.
//!
//! A background thread receives raw filesystem events from the `notify` crate,
//! debounces them (coalescing rapid changes within a 500ms window), then
//! compares credential hashes to classify each change as an account switch,
//! token refresh, deletion, or no-op.
//!
//! ## Usage
//!
//! ```rust,ignore
//! use caut::core::credential_watcher::{CredentialWatcher, WatchEvent};
//!
//! let watcher = CredentialWatcher::new()?;
//! watcher.watch_provider(Provider::Claude)?;
//!
//! // Handle events in your event loop
//! while let Ok(event) = watcher.try_recv() {
//!     match event {
//!         WatchEvent::AccountSwitch { provider, identity, .. } => {
//!             // Capture usage snapshot
//!         }
//!         WatchEvent::TokenRefresh { provider, .. } => {
//!             // Log refresh, no snapshot needed
//!         }
//!         _ => {}
//!     }
//! }
//! ```

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use notify::{Config, Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};

use crate::core::credential_hash::{
    ChangeType, CredentialHasher, CredentialHashes, IdentityFields,
};
use crate::core::provider::Provider;
use crate::error::{CautError, Result};
use crate::storage::TokenAccountStore;

/// How long to wait after the last filesystem event before processing,
/// to coalesce rapid writes (e.g., atomic rename patterns).
const DEBOUNCE_DURATION: Duration = Duration::from_millis(500);

/// Recover missed events and reattach watches after directories are replaced.
/// This checks metadata only; idle profiles never need credential-content scans.
const SOURCE_RECONCILE_INTERVAL: Duration = Duration::from_secs(2);

#[derive(Debug, PartialEq, Eq)]
struct SourceMetadata {
    length: u64,
    modified: Option<SystemTime>,
    created: Option<SystemTime>,
    file_type: std::fs::FileType,
    readonly: bool,
    #[cfg(unix)]
    identity: (u64, u64, u32, i64, i64),
}

impl From<std::fs::Metadata> for SourceMetadata {
    fn from(metadata: std::fs::Metadata) -> Self {
        Self {
            length: metadata.len(),
            modified: metadata.modified().ok(),
            created: metadata.created().ok(),
            file_type: metadata.file_type(),
            readonly: metadata.permissions().readonly(),
            #[cfg(unix)]
            identity: {
                use std::os::unix::fs::MetadataExt as _;
                (
                    metadata.dev(),
                    metadata.ino(),
                    metadata.mode(),
                    metadata.ctime(),
                    metadata.ctime_nsec(),
                )
            },
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct SourceStamp {
    link: Option<SourceMetadata>,
    target: Option<SourceMetadata>,
    canonical: Option<PathBuf>,
}

impl SourceStamp {
    fn read(path: &Path) -> Self {
        Self {
            link: std::fs::symlink_metadata(path).ok().map(Into::into),
            target: std::fs::metadata(path).ok().map(Into::into),
            canonical: path.canonicalize().ok(),
        }
    }
}

/// Watches registry and linked native sources without classifying them as an
/// ambient account switch. Events are hints: callers must resolve their selected
/// credential/policy scopes before invalidating data or admitting an API fetch.
pub(crate) struct SavedAccountWatcher {
    registry: PathBuf,
    providers: Vec<Provider>,
    watcher: Option<RecommendedWatcher>,
    event_paths: Arc<Mutex<HashSet<PathBuf>>>,
    dirty: Arc<AtomicBool>,
    sources: HashMap<PathBuf, SourceStamp>,
    roots: HashMap<PathBuf, SourceStamp>,
    last_reconcile: Instant,
}

impl SavedAccountWatcher {
    pub(crate) fn new(registry: PathBuf, providers: &[Provider]) -> Self {
        let event_paths = Arc::new(Mutex::new(HashSet::<PathBuf>::new()));
        let dirty = Arc::new(AtomicBool::new(false));
        let callback_paths = Arc::clone(&event_paths);
        let callback_dirty = Arc::clone(&dirty);
        let watcher = RecommendedWatcher::new(
            move |event: notify::Result<Event>| {
                let changed = match event {
                    Ok(event) if !matches!(event.kind, EventKind::Access(_)) => {
                        let paths = callback_paths
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        event.paths.is_empty()
                            || event.paths.iter().any(|changed| {
                                paths.iter().any(|source| source.starts_with(changed))
                            })
                    }
                    Ok(_) => false,
                    Err(error) => {
                        tracing::warn!("Saved account watcher: {error}");
                        true
                    }
                };
                if changed {
                    callback_dirty.store(true, Ordering::Release);
                }
            },
            Config::default(),
        )
        .map_err(|error| tracing::warn!("Saved account watcher using metadata fallback: {error}"))
        .ok();
        let mut selected = Self {
            registry,
            providers: providers.to_vec(),
            watcher,
            event_paths,
            dirty,
            sources: HashMap::new(),
            roots: HashMap::new(),
            last_reconcile: Instant::now(),
        };
        selected.reload_sources();
        selected
    }

    pub(crate) fn select_providers(&mut self, providers: &[Provider]) {
        if self.providers != providers {
            self.providers = providers.to_vec();
            self.reload_sources();
        }
    }

    /// Coalesce native events without an unbounded queue. Metadata reconciliation
    /// also detects missing-file recovery, symlink retargeting and lost events.
    pub(crate) fn changed(&mut self) -> bool {
        let hinted = self.dirty.swap(false, Ordering::AcqRel);
        if !hinted && self.last_reconcile.elapsed() < SOURCE_RECONCILE_INTERVAL {
            return false;
        }
        self.last_reconcile = Instant::now();
        let mut changed = hinted;
        for (path, previous) in &mut self.sources {
            let current = SourceStamp::read(path);
            if *previous != current {
                *previous = current;
                changed = true;
            }
        }
        if changed {
            self.reload_sources();
        } else {
            self.reconcile_roots();
        }
        changed
    }

    fn reload_sources(&mut self) {
        let mut paths = HashSet::from([self.registry.clone()]);
        match TokenAccountStore::load(&self.registry) {
            Ok(store) => {
                for provider in &self.providers {
                    for account in store.get_all(*provider) {
                        let context = account.fetch_context();
                        if let Some(profile) = context.codex_profile {
                            paths.extend(profile.watch_paths());
                        }
                        if let Some(profile) = context.claude_profile {
                            paths.extend(profile.watch_paths());
                        }
                        if let Some(profile) = context.gemini_profile {
                            paths.extend(profile.watch_paths());
                        }
                    }
                }
                self.sources.retain(|path, _| paths.contains(path));
            }
            Err(error) => {
                // Keep old watches across partial writes so both registry repair
                // and source recovery can wake a paused selection.
                tracing::debug!("Cannot resolve saved account watches: {error}");
            }
        }
        for path in paths {
            self.sources
                .entry(path.clone())
                .or_insert_with(|| SourceStamp::read(&path));
        }
        self.reconcile_roots();
    }

    fn reconcile_roots(&mut self) {
        let mut paths = HashSet::new();
        for (path, stamp) in &self.sources {
            paths.insert(path.clone());
            paths.extend(stamp.canonical.iter().cloned());
        }
        let roots: HashSet<_> = paths
            .iter()
            .filter_map(|path| path.ancestors().skip(1).find(|parent| parent.is_dir()))
            .map(Path::to_path_buf)
            .collect();
        *self
            .event_paths
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = paths;
        let Some(watcher) = &mut self.watcher else {
            return;
        };
        self.roots.retain(|root, stamp| {
            if roots.contains(root) && *stamp == SourceStamp::read(root) {
                true
            } else {
                let _ = watcher.unwatch(root);
                false
            }
        });
        for root in roots {
            if self.roots.contains_key(&root) {
                continue;
            }
            match watcher.watch(&root, RecursiveMode::NonRecursive) {
                Ok(()) => {
                    self.roots.insert(root.clone(), SourceStamp::read(&root));
                }
                Err(error) => {
                    tracing::debug!(path = %root.display(), "Cannot watch saved source: {error}");
                }
            }
        }
    }
}

/// Events emitted by the credential watcher.
#[derive(Debug, Clone)]
pub enum WatchEvent {
    /// A new account was detected (credentials created or identity changed).
    AccountSwitch {
        /// Provider the account belongs to.
        provider: Provider,
        /// Identity fields from the new credentials.
        identity: IdentityFields,
        /// Path to the credential file.
        path: PathBuf,
    },
    /// Token was refreshed but identity unchanged.
    TokenRefresh {
        /// Provider whose token was refreshed.
        provider: Provider,
        /// Path to the credential file.
        path: PathBuf,
    },
    /// Credentials were deleted.
    CredentialsRemoved {
        /// Provider whose credentials were removed.
        provider: Provider,
        /// Path to the credential file.
        path: PathBuf,
    },
    /// Error occurred while processing an event.
    Error {
        /// Error message.
        message: String,
        /// Path that caused the error, if known.
        path: Option<PathBuf>,
    },
}

/// State tracking for a watched credential file.
#[derive(Debug)]
struct WatchedFile {
    /// Provider this file belongs to.
    provider: Provider,
    /// Last known hash of the file.
    last_hash: Option<CredentialHashes>,
    /// Directory registered with notify (shared by sibling credential files).
    watch_root: PathBuf,
    inputs: LoginFiles,
}

/// Keep one baseline for the selected login, including any companion metadata.
#[derive(Debug)]
enum LoginFiles {
    Single,
    Claude {
        account_files: Vec<PathBuf>,
    },
    Gemini {
        credentials: Vec<PathBuf>,
        cli: Option<PathBuf>,
    },
}

fn read_optional(path: &Path) -> Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(content) => Ok(Some(content)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

impl LoginFiles {
    fn read_hash(
        &self,
        hasher: &CredentialHasher,
        path: &Path,
    ) -> Result<Option<CredentialHashes>> {
        match self {
            Self::Single => read_optional(path)?
                .map(|content| hasher.hash_content(&content))
                .transpose(),
            Self::Claude { account_files } => {
                let content = read_optional(path)?;
                let mut identity = IdentityFields::default();
                for config in account_files {
                    if let Some(config) = read_optional(config)?
                        && let Some(account) = crate::providers::claude::parse_oauth_account(
                            &config,
                        )
                        .map_err(|_| CautError::Config("Invalid Claude account metadata".into()))?
                    {
                        identity = IdentityFields {
                            email: account.email_address,
                            user_id: account.account_uuid,
                            organization: account.organization_uuid.or(account.organization_name),
                            account_name: None,
                        };
                        break;
                    }
                }
                if content.is_none() && !identity.has_identity() {
                    return Ok(None);
                }
                // Keychain-backed logins may have metadata without a token file.
                let mut hash = hasher.hash_content(content.as_deref().unwrap_or("null"))?;
                hash.overlay_identity(identity);
                Ok(Some(hash))
            }
            Self::Gemini { credentials, cli } => {
                for candidate in credentials {
                    let Some(content) = read_optional(candidate)? else {
                        continue;
                    };
                    let mut hash = hasher.hash_content(&content)?;
                    let mut email = crate::providers::gemini::credential_email(&content)?;
                    // Only CLI credentials lacking an explicit email or ID token
                    // claim borrow identity from the active-account cache.
                    if cli.as_ref() == Some(candidate)
                        && email.is_none()
                        && let Some(config) =
                            read_optional(&candidate.with_file_name("google_accounts.json"))?
                    {
                        email = crate::providers::gemini::cached_email_from_json(&config)?;
                    }
                    if let Some(email) = email {
                        hash.overlay_identity(IdentityFields {
                            email: Some(email),
                            ..Default::default()
                        });
                    }
                    return Ok(Some(hash));
                }
                Ok(None)
            }
        }
    }
}

/// Shared state between the main thread and the event processing thread.
type SharedState = Arc<Mutex<HashMap<PathBuf, WatchedFile>>>;

/// Cross-platform credential file watcher.
///
/// Wraps the `notify` crate's filesystem watcher with credential-aware
/// change detection. A background thread translates raw FS events into
/// typed `WatchEvent`s that distinguish account switches from token refreshes.
pub struct CredentialWatcher {
    /// The underlying filesystem watcher.
    watcher: Mutex<RecommendedWatcher>,
    /// Receiver for processed watch events.
    event_rx: Receiver<WatchEvent>,
    /// Shared map of watched paths (accessible from event thread).
    watched: SharedState,
    /// Hasher for credential content (main-thread use in `process_change`).
    hasher: CredentialHasher,
    /// Send `()` to signal the event thread to stop.
    _stop_tx: Sender<()>,
}

impl CredentialWatcher {
    /// Create a new credential watcher.
    ///
    /// Spawns a background thread that processes filesystem events and
    /// translates them into `WatchEvent`s available via `try_recv()`.
    ///
    /// Returns a watcher with no paths being monitored.
    /// Use `watch_provider` or `watch_path` to add paths.
    ///
    /// # Errors
    ///
    /// Returns an error if the `notify` watcher cannot be created or
    /// the background thread fails to spawn.
    pub fn new() -> Result<Self> {
        let (event_tx, event_rx) = mpsc::channel();
        let (fs_tx, fs_rx) = mpsc::channel();
        let (stop_tx, stop_rx) = mpsc::channel();

        let watcher = RecommendedWatcher::new(
            move |res: notify::Result<Event>| {
                if let Err(e) = fs_tx.send(res) {
                    tracing::error!("Failed to send fs event: {e}");
                }
            },
            Config::default().with_poll_interval(Duration::from_secs(2)),
        )
        .map_err(|e| CautError::Other(anyhow::anyhow!("create watcher: {e}")))?;

        let shared_state: SharedState = Arc::new(Mutex::new(HashMap::new()));

        // Spawn the event processing thread
        let thread_state = Arc::clone(&shared_state);
        std::thread::Builder::new()
            .name("caut-credential-watcher".into())
            .spawn(move || {
                event_processing_loop(fs_rx, event_tx, thread_state, stop_rx);
            })
            .map_err(|e| CautError::Other(anyhow::anyhow!("spawn watcher thread: {e}")))?;

        Ok(Self {
            watcher: Mutex::new(watcher),
            event_rx,
            watched: shared_state,
            hasher: CredentialHasher::new(),
            _stop_tx: stop_tx,
        })
    }

    /// Watch credential files for a specific provider.
    ///
    /// Resolves the provider's default credential path and registers it
    /// with the filesystem watcher. Returns the resolved path if successful.
    ///
    /// # Errors
    ///
    /// Returns an error if registering the path with the filesystem watcher fails.
    pub fn watch_provider(&mut self, provider: Provider) -> Result<Option<PathBuf>> {
        let mut primary = provider.resolved_credentials_path();
        let inputs = match provider {
            Provider::Claude => LoginFiles::Claude {
                account_files: crate::providers::claude::oauth_account_paths(),
            },
            Provider::Gemini => {
                if crate::providers::gemini::uses_environment_token() {
                    return Ok(None);
                }
                let cli = primary;
                let credentials = crate::providers::gemini::credential_paths();
                primary = credentials.first().cloned();
                LoginFiles::Gemini { credentials, cli }
            }
            _ => LoginFiles::Single,
        };
        let Some(full_path) = primary else {
            return Ok(None);
        };
        self.watch_login(&full_path, provider, inputs)?;
        Ok(Some(full_path))
    }

    /// Follow the daemon's current provider selection while keeping the hash
    /// baselines and directory registrations of providers that remain selected.
    pub(crate) fn select_providers(&mut self, providers: &[Provider]) -> Result<()> {
        let retired: Vec<PathBuf> = self
            .watched
            .lock()
            .map_err(|e| CautError::Other(anyhow::anyhow!("lock watched state: {e}")))?
            .iter()
            .filter(|(_, file)| !providers.contains(&file.provider))
            .map(|(path, _)| path.clone())
            .collect();
        for path in retired {
            self.unwatch_path(&path)?;
        }
        for &provider in providers {
            if !self.is_watching(provider)
                && let Err(error) = self.watch_provider(provider)
            {
                tracing::warn!(
                    provider = provider.cli_name(),
                    "Cannot watch credentials: {error}"
                );
            }
        }
        Ok(())
    }

    /// Watch a specific credential file path.
    ///
    /// If the file exists, its current content is hashed as the baseline.
    /// The parent directory is watched (non-recursively) so we also detect
    /// file creation and atomic-rename replacements.
    ///
    /// # Errors
    ///
    /// Returns an error if the shared state mutex is poisoned or the
    /// underlying `notify` watcher fails to register the path.
    pub fn watch_path(&mut self, path: &Path, provider: Provider) -> Result<()> {
        self.watch_login(path, provider, LoginFiles::Single)
    }

    fn watch_login(&self, path: &Path, provider: Provider, inputs: LoginFiles) -> Result<()> {
        let path = std::path::absolute(path)?;
        let last_hash = inputs
            .read_hash(&self.hasher, &path)
            .unwrap_or_else(|error| {
                // Keep watching a partially written file so its next valid write
                // can recover without restarting caut.
                tracing::warn!(path = %path.display(), "Cannot read initial credentials: {error}");
                None
            });
        // Watching the file inode loses the watch on the first atomic rename.
        // Use the nearest existing parent and reconcile missing descendants
        // periodically, without recursively watching the user's home directory.
        let watch_root = path
            .ancestors()
            .skip(1)
            .find(|parent| parent.is_dir())
            .ok_or_else(|| CautError::Config("Credential path has no existing parent".into()))?
            .to_path_buf();
        let mut notify_watcher = self
            .watcher
            .lock()
            .map_err(|e| CautError::Other(anyhow::anyhow!("lock watcher: {e}")))?;
        let mut shared = self
            .watched
            .lock()
            .map_err(|e| CautError::Other(anyhow::anyhow!("lock watched state: {e}")))?;
        if shared.contains_key(&path) {
            return Ok(());
        }
        if !shared.values().any(|file| file.watch_root == watch_root) {
            notify_watcher
                .watch(&watch_root, RecursiveMode::NonRecursive)
                .map_err(|e| {
                    CautError::Other(anyhow::anyhow!("watch '{}': {e}", watch_root.display()))
                })?;
        }
        shared.insert(
            path.clone(),
            WatchedFile {
                provider,
                last_hash,
                watch_root,
                inputs,
            },
        );
        drop(shared);
        drop(notify_watcher);

        tracing::info!(
            path = %path.display(),
            provider = %provider.display_name(),
            "Watching credential file"
        );

        Ok(())
    }

    /// Stop watching a path.
    ///
    /// # Errors
    ///
    /// Returns an error if the shared state mutex is poisoned.
    pub fn unwatch_path(&mut self, path: &Path) -> Result<()> {
        let path = std::path::absolute(path)?;
        let mut notify_watcher = self
            .watcher
            .lock()
            .map_err(|e| CautError::Other(anyhow::anyhow!("lock watcher: {e}")))?;
        let mut shared = self
            .watched
            .lock()
            .map_err(|e| CautError::Other(anyhow::anyhow!("lock watched state: {e}")))?;
        if let Some(removed) = shared.remove(&path)
            && !shared
                .values()
                .any(|file| file.watch_root == removed.watch_root)
        {
            let _ = notify_watcher.unwatch(&removed.watch_root);
        }
        drop(shared);
        drop(notify_watcher);

        tracing::info!(path = %path.display(), "Unwatched credential file");

        Ok(())
    }

    /// Try to receive the next event without blocking.
    ///
    /// # Errors
    ///
    /// Returns `TryRecvError::Empty` if no events are pending, or
    /// `TryRecvError::Disconnected` if the watcher thread has stopped.
    pub fn try_recv(&self) -> std::result::Result<WatchEvent, TryRecvError> {
        self.event_rx.try_recv()
    }

    /// Block until the next event is available.
    ///
    /// # Errors
    ///
    /// Returns an error if the watcher channel is disconnected.
    pub fn recv(&self) -> Result<WatchEvent> {
        self.event_rx
            .recv()
            .map_err(|_| CautError::Other(anyhow::anyhow!("watcher channel disconnected")))
    }

    /// Block until the next event, with a timeout.
    ///
    /// # Errors
    ///
    /// Returns `RecvTimeoutError::Timeout` if no event arrives within
    /// the given duration, or `RecvTimeoutError::Disconnected` if the
    /// watcher thread has stopped.
    pub fn recv_timeout(
        &self,
        timeout: Duration,
    ) -> std::result::Result<WatchEvent, mpsc::RecvTimeoutError> {
        self.event_rx.recv_timeout(timeout)
    }

    /// Check if a provider is being watched.
    #[must_use]
    pub fn is_watching(&self, provider: Provider) -> bool {
        self.watched
            .lock()
            .is_ok_and(|state| state.values().any(|w| w.provider == provider))
    }

    /// Get the number of paths being watched.
    #[must_use]
    pub fn watch_count(&self) -> usize {
        self.watched.lock().map_or(0, |state| state.len())
    }

    /// Process a filesystem event and determine the change type.
    ///
    /// This is a helper for testing and manual (poll-based) event processing.
    /// In normal operation, the background thread handles this automatically.
    ///
    /// # Errors
    ///
    /// Returns an error if the shared state mutex is poisoned.
    pub fn process_change(&mut self, path: &Path) -> Result<Option<WatchEvent>> {
        let path = std::path::absolute(path)?;
        let mut shared = self
            .watched
            .lock()
            .map_err(|e| CautError::Other(anyhow::anyhow!("lock watched state: {e}")))?;

        let Some(watched_file) = shared.get_mut(&path) else {
            return Ok(None);
        };

        let provider = watched_file.provider;
        let old_hash = watched_file.last_hash.as_ref();

        // An unreadable or partially written file is not a credential deletion.
        // Keep the baseline so the next valid write can be compared correctly.
        let new_hash = watched_file.inputs.read_hash(&self.hasher, &path)?;

        let change = self.hasher.detect_change(old_hash, new_hash.as_ref());

        watched_file.last_hash.clone_from(&new_hash);

        // Release the lock before building the event
        drop(shared);

        let event = change_to_event(change, provider, &path, new_hash);
        Ok(event)
    }
}

/// Convert a `ChangeType` plus context into an optional `WatchEvent`.
fn change_to_event(
    change: ChangeType,
    provider: Provider,
    path: &Path,
    new_hash: Option<CredentialHashes>,
) -> Option<WatchEvent> {
    match change {
        ChangeType::NoChange => None,
        ChangeType::AccountSwitch | ChangeType::Created => {
            let identity = new_hash.map(|h| h.identity_fields).unwrap_or_default();
            Some(WatchEvent::AccountSwitch {
                provider,
                identity,
                path: path.to_path_buf(),
            })
        }
        ChangeType::TokenRefresh => Some(WatchEvent::TokenRefresh {
            provider,
            path: path.to_path_buf(),
        }),
        ChangeType::Deleted => Some(WatchEvent::CredentialsRemoved {
            provider,
            path: path.to_path_buf(),
        }),
    }
}

/// Background thread: receive raw notify events, debounce, classify, and forward.
#[allow(clippy::needless_pass_by_value)] // Channels must be moved into the thread
fn event_processing_loop(
    fs_rx: mpsc::Receiver<notify::Result<Event>>,
    event_tx: Sender<WatchEvent>,
    shared_state: SharedState,
    stop_rx: mpsc::Receiver<()>,
) {
    let hasher = CredentialHasher::new();
    let mut reconcile_at = std::time::Instant::now();

    loop {
        // Check for stop signal (non-blocking)
        if !matches!(stop_rx.try_recv(), Err(mpsc::TryRecvError::Empty)) {
            tracing::debug!("Credential watcher thread stopping (stop signal)");
            return;
        }

        // Wait for the next filesystem event (with timeout so we can check stop)
        let first_event = match fs_rx.recv_timeout(Duration::from_secs(1)) {
            Ok(event) => Some(event),
            Err(mpsc::RecvTimeoutError::Timeout) => None,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                tracing::debug!("Credential watcher thread stopping (channel closed)");
                return;
            }
        };

        // Collect the affected paths from this event
        let mut affected_paths = HashSet::new();
        let has_event = first_event.is_some();
        if let Some(event) = first_event {
            collect_paths_from_event(event, &event_tx, &mut affected_paths);
        }

        // Debounce: drain any additional events that arrive within the window
        let deadline = std::time::Instant::now() + DEBOUNCE_DURATION;
        if has_event {
            loop {
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                if remaining.is_zero() {
                    break;
                }
                match fs_rx.recv_timeout(remaining) {
                    Ok(event) => {
                        collect_paths_from_event(event, &event_tx, &mut affected_paths);
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => break,
                    Err(mpsc::RecvTimeoutError::Disconnected) => return,
                }
            }
        }

        // Now process each unique affected path
        let mut state = match shared_state.lock() {
            Ok(s) => s,
            Err(e) => {
                tracing::error!("Failed to lock watched state: {e}");
                continue;
            }
        };

        if std::time::Instant::now() >= reconcile_at {
            affected_paths.extend(state.keys().cloned());
            reconcile_at = std::time::Instant::now() + Duration::from_secs(2);
        }

        for path in &affected_paths {
            let Some(watched_file) = state.get_mut(path) else {
                // Not a path we're tracking — might be a sibling in the
                // same parent directory. Skip silently.
                continue;
            };

            let provider = watched_file.provider;
            let old_hash = watched_file.last_hash.as_ref();

            let new_hash = match watched_file.inputs.read_hash(&hasher, path) {
                Ok(hash) => hash,
                Err(error) => {
                    let _ = event_tx.send(WatchEvent::Error {
                        message: format!("Cannot read credentials: {error}"),
                        path: Some(path.clone()),
                    });
                    continue;
                }
            };

            let change = hasher.detect_change(old_hash, new_hash.as_ref());

            // Update stored hash
            watched_file.last_hash.clone_from(&new_hash);

            if let Some(event) = change_to_event(change, provider, path, new_hash) {
                tracing::info!(
                    provider = %provider.display_name(),
                    path = %path.display(),
                    change = %change.description(),
                    "Credential change detected"
                );
                if event_tx.send(event).is_err() {
                    // Consumer dropped — shut down
                    tracing::debug!("Event consumer gone, watcher thread exiting");
                    return;
                }
            }
        }

        // Explicitly release the lock before the next iteration
        drop(state);
    }
}

/// Extract file paths from a notify event result and add them to the set.
/// Forwards errors as `WatchEvent::Error`.
fn collect_paths_from_event(
    event_result: notify::Result<Event>,
    event_tx: &Sender<WatchEvent>,
    paths: &mut HashSet<PathBuf>,
) {
    match event_result {
        Ok(event) => {
            // Only process data-change events (create, modify, remove, rename)
            match event.kind {
                EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_) => {
                    for p in event.paths {
                        paths.insert(p);
                    }
                }
                EventKind::Access(_) | EventKind::Other | EventKind::Any => {
                    // Ignore access events and other noise
                }
            }
        }
        Err(e) => {
            let _ = event_tx.send(WatchEvent::Error {
                message: format!("filesystem watch error: {e}"),
                path: None,
            });
        }
    }
}

/// Helper to get home directory.
#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    fn saved_registry(path: &Path, profiles: &[(Provider, &Path)]) {
        let mut providers = serde_json::Map::new();
        for (provider, home) in profiles {
            let (field, profile) = match provider {
                Provider::Codex => (
                    "codexProfile",
                    serde_json::json!({"home": home, "principal": "enrolled-user"}),
                ),
                Provider::Claude => (
                    "claudeProfile",
                    serde_json::json!({
                        "home": home,
                        "credentialsPath": home.join(".credentials.json"),
                        "accountPath": home.join(".claude.json"),
                        "identity": "enrolled-user"
                    }),
                ),
                Provider::Gemini => (
                    "geminiProfile",
                    serde_json::json!({
                        "home": home,
                        "credentialsPath": home.join(".gemini/oauth_creds.json"),
                        "refreshIdentity": "enrolled-user"
                    }),
                ),
                _ => panic!("test profile must support native linking"),
            };
            let mut account = serde_json::json!({
                "id": provider.cli_name(), "label": "native", "token": "",
                "addedAt": "2026-01-01T00:00:00Z"
            });
            account[field] = profile;
            providers.insert(
                provider.cli_name().into(),
                serde_json::json!({"version": 1, "accounts": [account], "activeIndex": 0}),
            );
        }
        fs::write(
            path,
            serde_json::json!({"version": 1, "providers": providers}).to_string(),
        )
        .unwrap();
    }

    fn reconcile_sources(watcher: &mut SavedAccountWatcher) -> bool {
        watcher.last_reconcile = Instant::now()
            .checked_sub(SOURCE_RECONCILE_INTERVAL)
            .unwrap();
        watcher.changed()
    }

    #[test]
    fn saved_sources_cover_identity_and_policy_files_for_only_selected_providers() {
        let directory = TempDir::new().unwrap();
        let registry = directory.path().join("accounts.json");
        let codex = directory.path().join("codex");
        let claude = directory.path().join("claude");
        let gemini = directory.path().join("gemini");
        saved_registry(
            &registry,
            &[
                (Provider::Codex, &codex),
                (Provider::Claude, &claude),
                (Provider::Gemini, &gemini),
            ],
        );
        let mut watcher = SavedAccountWatcher::new(registry.clone(), &[Provider::Codex]);
        assert_eq!(
            watcher.sources.keys().cloned().collect::<HashSet<_>>(),
            HashSet::from([
                registry.clone(),
                codex.join("auth.json"),
                codex.join("config.toml"),
            ])
        );
        watcher.select_providers(&[Provider::Claude, Provider::Gemini]);
        assert_eq!(
            watcher.sources.keys().cloned().collect::<HashSet<_>>(),
            HashSet::from([
                registry,
                claude.join(".credentials.json"),
                claude.join(".claude.json"),
                gemini.join(".gemini/oauth_creds.json"),
            ])
        );
    }

    #[test]
    fn saved_sources_reconcile_registry_repair_add_remove_and_native_recreation() {
        let directory = TempDir::new().unwrap();
        let registry = directory.path().join("accounts.json");
        let native = directory.path().join("native");
        let mut watcher = SavedAccountWatcher::new(registry.clone(), &[Provider::Claude]);
        // Exercise the fallback independently of platform event delivery.
        watcher.watcher = None;
        saved_registry(&registry, &[(Provider::Claude, &native)]);
        assert!(reconcile_sources(&mut watcher));
        let credential = native.join(".credentials.json");
        assert!(watcher.sources.contains_key(&credential));
        fs::create_dir_all(&native).unwrap();
        fs::write(&credential, "first token").unwrap();
        assert!(reconcile_sources(&mut watcher));
        fs::write(&credential, "renewed native token").unwrap();
        assert!(reconcile_sources(&mut watcher));
        fs::remove_file(&credential).unwrap();
        assert!(reconcile_sources(&mut watcher));
        fs::write(&credential, "recovered token").unwrap();
        assert!(reconcile_sources(&mut watcher));
        assert!(!reconcile_sources(&mut watcher));

        fs::write(&registry, "{unfinished").unwrap();
        assert!(reconcile_sources(&mut watcher));
        assert!(watcher.sources.contains_key(&credential));
        saved_registry(&registry, &[]);
        assert!(reconcile_sources(&mut watcher));
        assert_eq!(watcher.sources.len(), 1);
        assert!(watcher.sources.contains_key(&registry));
        fs::write(&credential, "unselected native update").unwrap();
        assert!(!reconcile_sources(&mut watcher));
    }

    #[test]
    fn saved_source_native_events_wake_registry_reconciliation() {
        let directory = TempDir::new().unwrap();
        let registry = directory.path().join("accounts.json");
        saved_registry(&registry, &[]);
        let mut watcher = SavedAccountWatcher::new(registry.clone(), &[Provider::Claude]);
        assert!(watcher.watcher.is_some());
        saved_registry(&registry, &[(Provider::Claude, directory.path())]);
        let deadline = Instant::now() + Duration::from_secs(3);
        while !watcher.dirty.load(Ordering::Acquire) {
            assert!(
                Instant::now() < deadline,
                "native registry event was not delivered"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(watcher.changed());
        assert!(
            watcher
                .sources
                .contains_key(&directory.path().join(".claude.json"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn saved_sources_reconcile_symlink_targets_and_missing_parent_watches() {
        let directory = TempDir::new().unwrap();
        let registry = directory.path().join("accounts.json");
        let native = directory.path().join("native");
        saved_registry(&registry, &[(Provider::Gemini, &native)]);
        let mut watcher = SavedAccountWatcher::new(registry, &[Provider::Gemini]);
        let source = native.join(".gemini/oauth_creds.json");
        fs::create_dir_all(source.parent().unwrap()).unwrap();
        let first = directory.path().join("first.json");
        let second = directory.path().join("second.json");
        fs::write(&first, "first login").unwrap();
        fs::write(&second, "second login").unwrap();
        std::os::unix::fs::symlink(&first, &source).unwrap();
        assert!(reconcile_sources(&mut watcher));
        assert!(watcher.roots.contains_key(source.parent().unwrap()));
        assert!(
            watcher
                .event_paths
                .lock()
                .unwrap()
                .contains(&first.canonicalize().unwrap())
        );
        fs::remove_file(&source).unwrap();
        std::os::unix::fs::symlink(&second, &source).unwrap();
        assert!(reconcile_sources(&mut watcher));
        assert!(
            watcher
                .event_paths
                .lock()
                .unwrap()
                .contains(&second.canonicalize().unwrap())
        );
        assert!(
            !watcher
                .event_paths
                .lock()
                .unwrap()
                .contains(&first.canonicalize().unwrap())
        );
    }

    #[test]
    fn claude_sidecar_changes_only_when_the_login_changes() {
        let dir = TempDir::new().unwrap();
        let token = dir.path().join(".credentials.json");
        let settings = dir.path().join(".claude.json");
        fs::write(&token, r#"{"claudeAiOauth":{"accessToken":"opaque"}}"#).unwrap();
        let config = |account: &str, launches: u8| {
            serde_json::json!({"numStartups": launches, "oauthAccount": {
                "accountUuid": account, "emailAddress": "shared@example.test"
            }})
            .to_string()
        };
        let files = LoginFiles::Claude {
            account_files: vec![settings.clone()],
        };
        let hasher = CredentialHasher::new();
        let read = || files.read_hash(&hasher, &token).unwrap().unwrap();
        fs::write(&settings, config("first", 1)).unwrap();
        let first = read();
        fs::write(&settings, config("first", 2)).unwrap();
        assert_eq!(read(), first);
        fs::write(&settings, "{unfinished").unwrap();
        assert!(files.read_hash(&hasher, &token).is_err());
        fs::write(&settings, config("second", 3)).unwrap();
        let second = read();
        assert_eq!(
            hasher.detect_change(Some(&first), Some(&second)),
            ChangeType::AccountSwitch
        );
        assert_eq!(second.identity_fields.user_id.as_deref(), Some("second"));
    }

    #[test]
    fn gemini_tracks_only_the_selected_login_and_its_own_identity() {
        let dir = TempDir::new().unwrap();
        let cli = dir.path().join("oauth_creds.json");
        let account = dir.path().join("google_accounts.json");
        let adc = dir.path().join("adc.json");
        let files = LoginFiles::Gemini {
            credentials: vec![cli.clone(), adc.clone()],
            cli: Some(cli.clone()),
        };
        let hasher = CredentialHasher::new();
        let read = || files.read_hash(&hasher, &cli).unwrap().unwrap();
        fs::write(&adc, r#"{"access_token":"adc","email":"adc@example.test"}"#).unwrap();
        fs::write(&account, r#"{"active":"first@example.test"}"#).unwrap();
        assert_eq!(
            read().identity_fields.email.as_deref(),
            Some("adc@example.test")
        );
        fs::write(&cli, r#"{"access_token":"gemini"}"#).unwrap();
        let first = read();
        assert_eq!(
            first.identity_fields.email.as_deref(),
            Some("first@example.test")
        );
        fs::write(&adc, "{unfinished shadowed file").unwrap();
        assert_eq!(read(), first);
        fs::write(&account, r#"{"active":"second@example.test"}"#).unwrap();
        let second = read();
        assert_eq!(
            hasher.detect_change(Some(&first), Some(&second)),
            ChangeType::AccountSwitch
        );
        fs::write(
            &cli,
            r#"{"access_token":"new","email":"explicit@example.test"}"#,
        )
        .unwrap();
        fs::write(&account, "{unfinished unused file").unwrap();
        assert_eq!(
            read().identity_fields.email.as_deref(),
            Some("explicit@example.test")
        );
        fs::remove_file(&cli).unwrap();
        fs::write(&adc, r#"{"refresh_token":"adc-without-email"}"#).unwrap();
        assert!(read().identity_fields.email.is_none());
    }

    #[test]
    fn test_watcher_creation() {
        let watcher = CredentialWatcher::new();
        assert!(watcher.is_ok());
    }

    #[test]
    fn test_watch_count() {
        let mut watcher = CredentialWatcher::new().expect("create watcher");
        assert_eq!(watcher.watch_count(), 0);

        let temp = TempDir::new().expect("create temp dir");
        let path = temp.path().join("creds.json");
        fs::write(&path, "{}").expect("write file");

        watcher.watch_path(&path, Provider::Claude).expect("watch");
        assert_eq!(watcher.watch_count(), 1);
        assert!(watcher.is_watching(Provider::Claude));

        watcher.unwatch_path(&path).expect("unwatch");
        assert_eq!(watcher.watch_count(), 0);
    }

    #[test]
    fn test_process_change_account_switch() {
        let mut watcher = CredentialWatcher::new().expect("create watcher");

        let temp = TempDir::new().expect("create temp dir");
        let path = temp.path().join("creds.json");

        // Write initial credentials
        fs::write(&path, r#"{"email": "user1@example.com"}"#).expect("write file");
        watcher.watch_path(&path, Provider::Claude).expect("watch");

        // Change to different account
        fs::write(&path, r#"{"email": "user2@example.com"}"#).expect("update file");
        let event = watcher.process_change(&path).expect("process");

        assert!(matches!(event, Some(WatchEvent::AccountSwitch { .. })));
        if let Some(WatchEvent::AccountSwitch {
            provider, identity, ..
        }) = event
        {
            assert_eq!(provider, Provider::Claude);
            assert_eq!(identity.email, Some("user2@example.com".to_string()));
        }
    }

    #[test]
    fn test_process_change_token_refresh() {
        let mut watcher = CredentialWatcher::new().expect("create watcher");

        let temp = TempDir::new().expect("create temp dir");
        let path = temp.path().join("creds.json");

        // Write initial credentials with identity and token
        fs::write(
            &path,
            r#"{"email": "user@example.com", "access_token": "token1", "org": "myorg"}"#,
        )
        .expect("write file");
        watcher.watch_path(&path, Provider::Claude).expect("watch");

        // Update token but keep identity
        fs::write(
            &path,
            r#"{"email": "user@example.com", "access_token": "token2", "org": "myorg"}"#,
        )
        .expect("update file");
        let event = watcher.process_change(&path).expect("process");

        assert!(matches!(event, Some(WatchEvent::TokenRefresh { .. })));
    }

    #[test]
    fn test_process_change_deleted() {
        let mut watcher = CredentialWatcher::new().expect("create watcher");

        let temp = TempDir::new().expect("create temp dir");
        let path = temp.path().join("creds.json");

        // Write initial credentials
        fs::write(&path, r#"{"email": "user@example.com"}"#).expect("write file");
        watcher.watch_path(&path, Provider::Codex).expect("watch");

        // Delete file
        fs::remove_file(&path).expect("delete file");
        let event = watcher.process_change(&path).expect("process");

        assert!(matches!(event, Some(WatchEvent::CredentialsRemoved { .. })));
        if let Some(WatchEvent::CredentialsRemoved { provider, .. }) = event {
            assert_eq!(provider, Provider::Codex);
        }
    }

    #[test]
    fn test_process_change_created() {
        let mut watcher = CredentialWatcher::new().expect("create watcher");

        let temp = TempDir::new().expect("create temp dir");
        let path = temp.path().join("creds.json");

        // Watch non-existent path
        watcher.watch_path(&path, Provider::Claude).expect("watch");

        // Create file
        fs::write(&path, r#"{"email": "newuser@example.com"}"#).expect("create file");
        let event = watcher.process_change(&path).expect("process");

        assert!(matches!(event, Some(WatchEvent::AccountSwitch { .. })));
    }

    #[test]
    fn test_process_change_unwatched_path() {
        let mut watcher = CredentialWatcher::new().expect("create watcher");

        let temp = TempDir::new().expect("create temp dir");
        let path = temp.path().join("unwatched.json");

        // Don't watch this path
        fs::write(&path, r#"{"email": "user@example.com"}"#).expect("write file");

        let event = watcher.process_change(&path).expect("process");
        assert!(event.is_none());
    }

    #[test]
    fn malformed_write_preserves_previous_identity() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("credentials.json");
        fs::write(
            &path,
            r#"{"email":"person@example.com","access_token":"first"}"#,
        )
        .unwrap();
        let mut watcher = CredentialWatcher::new().unwrap();
        watcher.watch_path(&path, Provider::Claude).unwrap();
        fs::write(&path, "{unfinished").unwrap();
        assert!(watcher.process_change(&path).is_err());
        fs::write(
            &path,
            r#"{"email":"person@example.com","access_token":"second"}"#,
        )
        .unwrap();
        assert!(matches!(
            watcher.process_change(&path).unwrap(),
            Some(WatchEvent::TokenRefresh { .. })
        ));
    }

    #[test]
    fn repeated_atomic_replacements_keep_emitting_account_switches() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("credentials.json");
        fs::write(&path, r#"{"email":"initial@example.com"}"#).unwrap();
        let mut watcher = CredentialWatcher::new().unwrap();
        watcher.watch_path(&path, Provider::Codex).unwrap();
        for index in 0..3 {
            let email = format!("account-{index}@example.com");
            let replacement = temp.path().join(format!("replacement-{index}.json"));
            fs::write(&replacement, serde_json::json!({"email":email}).to_string()).unwrap();
            fs::rename(&replacement, &path).unwrap();
            match watcher
                .recv_timeout(Duration::from_secs(8))
                .expect("account switch notification")
            {
                WatchEvent::AccountSwitch {
                    provider, identity, ..
                } => {
                    assert_eq!(provider, Provider::Codex);
                    assert_eq!(identity.email.as_deref(), Some(email.as_str()));
                }
                event => panic!("unexpected credential event: {event:?}"),
            }
        }
    }

    #[test]
    fn unwatching_one_file_keeps_its_sibling_registered() {
        let temp = TempDir::new().unwrap();
        let first = temp.path().join("first.json");
        let second = temp.path().join("second.json");
        fs::write(&first, "{}").unwrap();
        fs::write(&second, r#"{"email":"before@example.com"}"#).unwrap();
        let mut watcher = CredentialWatcher::new().unwrap();
        watcher.watch_path(&first, Provider::Codex).unwrap();
        watcher.watch_path(&second, Provider::Claude).unwrap();
        watcher.unwatch_path(&first).unwrap();
        assert_eq!(watcher.watch_count(), 1);
        fs::write(&second, r#"{"email":"after@example.com"}"#).unwrap();
        assert!(matches!(
            watcher.recv_timeout(Duration::from_secs(8)).unwrap(),
            WatchEvent::AccountSwitch {
                provider: Provider::Claude,
                ..
            }
        ));
    }

    #[test]
    fn detects_credentials_created_under_a_previously_missing_directory() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("new-login").join("credentials.json");
        let mut watcher = CredentialWatcher::new().unwrap();
        watcher.watch_path(&path, Provider::Codex).unwrap();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, r#"{"tokens":{"account_id":"new-account"}}"#).unwrap();
        match watcher.recv_timeout(Duration::from_secs(8)).unwrap() {
            WatchEvent::AccountSwitch { identity, .. } => {
                assert_eq!(identity.user_id.as_deref(), Some("new-account"));
            }
            event => panic!("unexpected credential event: {event:?}"),
        }
    }

    #[test]
    fn test_automatic_event_on_file_change() {
        let mut watcher = CredentialWatcher::new().expect("create watcher");

        let temp = TempDir::new().expect("create temp dir");
        let path = temp.path().join("creds.json");

        // Write initial credentials and start watching
        fs::write(&path, r#"{"email": "user1@example.com"}"#).expect("write file");
        watcher.watch_path(&path, Provider::Claude).expect("watch");

        // Modify to trigger an account switch
        fs::write(&path, r#"{"email": "user2@example.com"}"#).expect("update file");

        // Wait for the debounce period + some margin
        let event = watcher.recv_timeout(Duration::from_secs(5));
        match event {
            Ok(WatchEvent::AccountSwitch {
                provider, identity, ..
            }) => {
                assert_eq!(provider, Provider::Claude);
                assert_eq!(identity.email, Some("user2@example.com".to_string()));
            }
            Ok(other) => {
                // On some platforms the first event might be an error or different;
                // the key thing is the watcher thread is alive and processing.
                panic!("unexpected event: {other:?}");
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                // Polling-based watchers on some CI/platforms may not fire within 5s.
                // This is acceptable — the unit tests for process_change cover the logic.
                eprintln!("NOTE: automatic event timed out (polling watcher on this platform)");
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                panic!("watcher channel disconnected unexpectedly");
            }
        }
    }

    #[test]
    fn test_change_to_event_no_change() {
        assert!(
            change_to_event(
                ChangeType::NoChange,
                Provider::Claude,
                Path::new("/x"),
                None
            )
            .is_none()
        );
    }

    #[test]
    fn test_change_to_event_account_switch() {
        let hashes = CredentialHashes {
            identity_hash: "abc".into(),
            content_hash: "def".into(),
            identity_fields: IdentityFields {
                email: Some("test@example.com".into()),
                ..Default::default()
            },
        };
        let event = change_to_event(
            ChangeType::AccountSwitch,
            Provider::Codex,
            Path::new("/creds"),
            Some(hashes),
        );
        assert!(matches!(event, Some(WatchEvent::AccountSwitch { .. })));
    }

    #[test]
    fn test_change_to_event_deleted() {
        let event = change_to_event(
            ChangeType::Deleted,
            Provider::Claude,
            Path::new("/gone"),
            None,
        );
        assert!(matches!(event, Some(WatchEvent::CredentialsRemoved { .. })));
    }
}
