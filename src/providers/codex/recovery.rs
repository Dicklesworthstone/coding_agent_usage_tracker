//! Renew only the native login that supplied a failed OAuth request.
//!
//! Codex owns token rotation and persistence. These checks bind its RPC result
//! back to the original file, user, workspace, and login owner before a retry.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::Utc;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::sync::{Mutex, MutexGuard};
use tokio::time::{Instant, timeout_at};

use super::rpc::NativeAuthRefresh;
use super::{CodexCredentials, codex_home, decode_jwt_claims, non_empty, parse_auth_json};
use crate::core::fetch_plan::{FetchContext, ProviderFetch};
use crate::core::provider::Provider;
use crate::error::{CautError, Result};
use crate::providers::common;

pub(super) const REFRESH_TIMEOUT: Duration = Duration::from_secs(30);

/// A stale auth.json must not stand in for a selected keyring or externally
/// supplied Codex credential. File is Codex's documented default store.
pub fn native_file_source_available() -> bool {
    common::env_secret(&["CODEX_ACCESS_TOKEN", "CODEX_API_KEY"]).is_none()
        && codex_home().is_some_and(|home| file_store_config(&home).is_ok())
}

fn file_store_config(home: &Path) -> Result<Option<[u8; 32]>> {
    let content = match fs::read(home.join("config.toml")) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => {
            return Err(recovery_error(
                "the native Codex configuration cannot be read",
            ));
        }
    };
    let text = std::str::from_utf8(&content)
        .map_err(|_| recovery_error("the native Codex configuration cannot be read"))?;
    let config: toml::Value = toml::from_str(text)
        .map_err(|_| recovery_error("the native Codex configuration is invalid"))?;
    let profile = config
        .get("profile")
        .and_then(toml::Value::as_str)
        .and_then(|name| config.get("profiles")?.get(name));
    for source in std::iter::once(&config).chain(profile) {
        if source
            .get("cli_auth_credentials_store")
            .is_some_and(|store| store.as_str() != Some("file"))
        {
            return Err(recovery_error(
                "automatic native renewal requires Codex's file credential store",
            ));
        }
    }
    Ok(Some(Sha256::digest(&content).into()))
}

// An unsuccessful/cancelled exchange must not be repeated by simultaneous
// callers holding the same refresh token. A replaced file starts a new attempt.
pub(super) struct RefreshCoordinator {
    attempts: Vec<([u8; 32], Instant)>,
}

static NATIVE_REFRESH: Mutex<RefreshCoordinator> = Mutex::const_new(RefreshCoordinator {
    attempts: Vec::new(),
});

impl RefreshCoordinator {
    fn admit(&mut self, fingerprint: [u8; 32], now: Instant) -> Result<()> {
        self.attempts
            .retain(|(_, attempted)| now.saturating_duration_since(*attempted) < REFRESH_TIMEOUT);
        if self.attempts.iter().any(|(key, _)| key == &fingerprint) {
            return Err(recovery_error(
                "renewal of this native Codex credential was already attempted; check `codex login status` before retrying",
            ));
        }
        // Failed generations stay protected when another linked home refreshes.
        // Bound the bookkeeping without evicting an unexpired failure guard.
        if self.attempts.len() >= 1024 {
            return Err(recovery_error(
                "too many native Codex renewals are awaiting cooldown; retry later",
            ));
        }
        self.attempts.push((fingerprint, now));
        Ok(())
    }

    fn confirmed(&mut self, fingerprint: [u8; 32]) {
        self.attempts.retain(|(key, _)| key != &fingerprint);
    }
}

pub(super) async fn lock_native_refresh(
    deadline: Instant,
) -> Result<MutexGuard<'static, RefreshCoordinator>> {
    timeout_at(deadline, NATIVE_REFRESH.lock())
        .await
        .map_err(|_| CautError::TimeoutWithProvider {
            provider: Provider::Codex.cli_name().into(),
            seconds: REFRESH_TIMEOUT.as_secs(),
        })
}

// No Debug or Serialize implementations: source material and token digests
// stay private even when verbose diagnostics are enabled.
struct NativePrincipal {
    workspace: String,
    user: Option<String>,
    email: Option<String>,
}

impl NativePrincipal {
    fn from_credentials(credentials: &CodexCredentials) -> Option<Self> {
        let workspace = credentials.account_id.clone()?;
        let id_claims = credentials.id_token.as_deref().and_then(decode_jwt_claims);
        let access_claims = decode_jwt_claims(&credentials.access_token);
        for claims in [id_claims.as_ref(), access_claims.as_ref()]
            .into_iter()
            .flatten()
        {
            if super::account_id_from_claims(claims).is_some_and(|account| account != workspace) {
                return None;
            }
        }
        let id_user = id_claims.as_ref().and_then(user_id);
        let access_user = access_claims.as_ref().and_then(user_id);
        if id_user.is_some() && access_user.is_some() && id_user != access_user {
            return None;
        }
        let user = id_user.or(access_user);
        let (email, _) = super::identity_from_id_token(credentials.id_token.as_deref());
        if user.is_none() && email.is_none() {
            return None;
        }
        Some(Self {
            workspace,
            user,
            email,
        })
    }

    fn matches(&self, current: &Self) -> bool {
        self.workspace == current.workspace
            && (self.user.is_none() || self.user == current.user)
            && (self.email.is_none() || self.email == current.email)
    }
}

fn user_id(claims: &Value) -> Option<String> {
    non_empty(claims.pointer("/https:~1~1api.openai.com~1auth/chatgpt_user_id"))
        .or_else(|| non_empty(claims.pointer("/https:~1~1api.openai.com~1auth/user_id")))
}

// Older registries included both optional claims in a single digest.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum ProfilePin {
    #[default]
    Legacy,
    User,
    Email,
}

impl ProfilePin {
    fn fingerprint(self, identity: &NativePrincipal) -> Option<String> {
        let workspace = &identity.workspace;
        let fields = match self {
            Self::Legacy => serde_json::json!([workspace, identity.user, identity.email]),
            Self::User => serde_json::json!(["user", workspace, identity.user.as_ref()?]),
            Self::Email => serde_json::json!(["email", workspace, identity.email.as_ref()?]),
        };
        Some(hex::encode(Sha256::digest(fields.to_string().as_bytes())))
    }
}

/// A saved file-backed Codex login. Pin the workspace and user so a different
/// login occupying the same home cannot inherit this account's history.
#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct CodexProfile {
    home: PathBuf,
    principal: String,
    #[serde(default)]
    pin: ProfilePin,
}

impl CodexProfile {
    pub(crate) fn link(home: &Path) -> Result<Self> {
        let home = home.canonicalize().map_err(|_| {
            CautError::Config("--native-home must name an existing Codex home".into())
        })?;
        let linked = Self::read(&home).and_then(|(identity, _)| {
            let pin = if identity.user.is_some() {
                ProfilePin::User
            } else {
                ProfilePin::Email
            };
            Some(Self {
                principal: pin.fingerprint(&identity)?,
                home,
                pin,
            })
        });
        linked.ok_or_else(|| {
            CautError::Config("The selected home needs a file-backed Codex ChatGPT login with a workspace and user identity".into())
        })
    }

    fn read(home: &Path) -> Option<(NativePrincipal, String)> {
        if !home.is_absolute() || file_store_config(home).is_err() {
            return None;
        }
        let path = home.join("auth.json");
        let meta = fs::metadata(&path).ok()?;
        if !meta.is_file() || meta.len() > 1_048_576 {
            return None;
        }
        let credentials = parse_auth_json(&fs::read_to_string(path).ok()?)?;
        let identity = NativePrincipal::from_credentials(&credentials)?;
        // Only the fields needed for this quota read enter the in-memory
        // request. Refresh credentials and API keys stay in Codex's store.
        let selected = serde_json::json!({"tokens": {
            "access_token": credentials.access_token,
            "id_token": credentials.id_token,
            "account_id": credentials.account_id,
        }});
        Some((identity, selected.to_string()))
    }

    fn verified_login(&self) -> Option<(NativePrincipal, String)> {
        let (identity, credential) = Self::read(&self.home)?;
        (self.pin.fingerprint(&identity)? == self.principal).then_some((identity, credential))
    }

    pub(crate) fn credential(&self) -> Option<String> {
        self.verified_login().map(|(_, credential)| credential)
    }

    /// Renew this enrolled native login through Codex's own credential owner.
    /// The selected directory and account are checked before and after renewal;
    /// the returned metadata contains no credentials.
    ///
    /// # Errors
    /// Rejects an unavailable or changed login, non-file or external stores,
    /// missing refresh material, unconfirmed persistence, and native CLI errors.
    pub async fn refresh_native_auth(&self) -> Result<NativeAuthRefresh> {
        let original = NativeLogin::linked(self).ok_or_else(|| {
            recovery_error("the linked Codex home has no refreshable enrolled native login")
        })?;
        let deadline = Instant::now() + REFRESH_TIMEOUT;
        let mut coordinator = lock_native_refresh(deadline).await?;
        let current = original.reload()?;
        refresh_and_confirm(&original, &current, &mut coordinator, deadline)
            .await
            .map(|(_, account)| account)
    }

    /// Native inputs that can change this profile's credential or source policy.
    pub(crate) fn watch_paths(&self) -> Vec<PathBuf> {
        vec![self.home.join("auth.json"), self.home.join("config.toml")]
    }

    /// Resolve a launch destination only while it still contains the enrolled
    /// workspace and user. No access or refresh token leaves this boundary.
    pub(crate) fn verified_launch_home(&self) -> Result<(PathBuf, String)> {
        let invalid = || CautError::AuthInvalid {
            provider: Provider::Codex.cli_name().into(),
            reason: concat!(
                "the linked Codex home is unavailable or its login identity changed; ",
                "check its auth.json or link the new account",
            )
            .into(),
        };
        let home = self.home.canonicalize().map_err(|_| invalid())?;
        // Linked homes are canonical when registered. Do not follow a new
        // symlink at that saved destination into a different native store.
        if home != self.home {
            return Err(invalid());
        }
        let (identity, _) = self.verified_login().ok_or_else(invalid)?;
        Ok((home, identity.workspace))
    }

    pub(crate) fn already_links(&self, candidate: &Self, candidate_credential: &str) -> bool {
        if self.home == candidate.home
            || self
                .home
                .canonicalize()
                .is_ok_and(|home| home == candidate.home)
        {
            return true;
        }
        if self.pin == candidate.pin {
            return self.principal == candidate.principal;
        }
        // Compare the pins in the same format. Prefer the durable user ID
        // when a legacy or email-pinned login can now prove one.
        if let Some((identity, _)) = self.verified_login()
            && let Some(digest) = candidate.pin.fingerprint(&identity)
        {
            return digest == candidate.principal;
        }
        // An unavailable home still has a saved pin that the candidate may prove.
        parse_auth_json(candidate_credential)
            .and_then(|credentials| NativePrincipal::from_credentials(&credentials))
            .and_then(|identity| self.pin.fingerprint(&identity))
            .is_some_and(|digest| digest == self.principal)
    }
}

#[derive(Clone)]
enum NativeSource {
    Ambient,
    Linked(CodexProfile),
}

struct NativeLogin {
    credentials: CodexCredentials,
    path: PathBuf,
    canonical_path: PathBuf,
    config: Option<[u8; 32]>,
    owner: Option<String>,
    provenance: Option<Value>,
    principal: NativePrincipal,
    fingerprint: [u8; 32],
    source: NativeSource,
}

impl NativeLogin {
    fn load() -> Option<Self> {
        if !native_file_source_available() {
            return None;
        }
        Self::read(codex_home()?.join("auth.json"))
    }

    fn linked(profile: &CodexProfile) -> Option<Self> {
        let (home, _) = profile.verified_launch_home().ok()?;
        let mut native = Self::read(home.join("auth.json"))?;
        if profile.pin.fingerprint(&native.principal)? != profile.principal
            || parse_auth_json(&profile.credential()?)? != native.credentials
        {
            return None;
        }
        native.source = NativeSource::Linked(profile.clone());
        Some(native)
    }

    fn for_context(ctx: &FetchContext) -> Option<Self> {
        if let Some(profile) = &ctx.codex_profile {
            ctx.validate_account_token(Provider::Codex).ok()?;
            let native = Self::linked(profile)?;
            (parse_auth_json(ctx.account_token()?)? == native.credentials).then_some(native)
        } else {
            native_context(ctx).then(Self::load).flatten()
        }
    }

    fn read(path: PathBuf) -> Option<Self> {
        let metadata = fs::metadata(&path).ok()?;
        if !metadata.is_file() || metadata.len() > 1_048_576 {
            return None;
        }
        let raw = fs::read_to_string(&path).ok()?;
        if raw.len() > 1_048_576 {
            return None;
        }
        let json: Value = serde_json::from_str(&raw).ok()?;
        if json
            .get("auth_mode")
            .and_then(Value::as_str)
            .is_some_and(|mode| mode != "chatgpt")
            || non_empty(json.get("OPENAI_API_KEY")).is_some()
        {
            return None;
        }
        // No native renewal from an exported access-token-only credential.
        non_empty(json.pointer("/tokens/refresh_token"))?;
        let credentials = parse_auth_json(&raw)?;
        let principal = NativePrincipal::from_credentials(&credentials)?;
        let canonical_path = fs::canonicalize(&path).ok()?;
        let config = file_store_config(path.parent()?).ok()?;
        let mut digest = Sha256::new();
        digest.update(canonical_path.to_string_lossy().as_bytes());
        digest.update([0]);
        digest.update(raw.as_bytes());
        if let Some(config) = &config {
            digest.update(config);
        }
        Some(Self {
            credentials,
            path,
            canonical_path,
            config,
            owner: non_empty(json.pointer("/tokens/login_owner_id")),
            provenance: json.pointer("/tokens/oauth_provenance").cloned(),
            principal,
            fingerprint: digest.finalize().into(),
            source: NativeSource::Ambient,
        })
    }

    fn reload(&self) -> Result<Self> {
        let home = match &self.source {
            NativeSource::Ambient if native_file_source_available() => codex_home(),
            NativeSource::Ambient => None,
            NativeSource::Linked(profile) => profile.verified_launch_home().ok().map(|p| p.0),
        };
        if home.map(|home| home.join("auth.json")).as_ref() != Some(&self.path) {
            return Err(recovery_error("the native Codex credential source changed"));
        }
        let mut current = Self::read(self.path.clone())
            .ok_or_else(|| recovery_error("the native Codex login is no longer refreshable"))?;
        if self.canonical_path != current.canonical_path
            || self.config != current.config
            || self.owner != current.owner
            || self.provenance != current.provenance
            || !self.principal.matches(&current.principal)
        {
            return Err(recovery_error(
                "the native Codex user, workspace, or credential source changed during renewal",
            ));
        }
        current.source = self.source.clone();
        Ok(current)
    }

    fn target(&self) -> RecoveryTarget<'_> {
        RecoveryTarget {
            principal: &self.principal,
            token_fingerprint: token_fingerprint(&self.credentials.access_token),
        }
    }
}

/// Used only by the collector to decide whether a fresh generation can be
/// measured after native renewal. It never admits an old observation.
pub fn native_managed_credentials_available(ctx: &FetchContext) -> bool {
    NativeLogin::for_context(ctx).is_some()
}

const fn native_context(ctx: &FetchContext) -> bool {
    ctx.account_token.is_none() && ctx.account_id.is_none() && ctx.account_label.is_none()
}

pub(super) struct RecoveryTarget<'a> {
    principal: &'a NativePrincipal,
    token_fingerprint: [u8; 32],
}

impl RecoveryTarget<'_> {
    pub(super) fn workspace(&self) -> &str {
        &self.principal.workspace
    }

    /// Bind both the CLI's account metadata and its actual bearer token to the
    /// original user/workspace. A workspace alone can contain several users.
    pub(super) fn verify(&self, account: &NativeAuthRefresh, token: &str) -> Result<()> {
        let claims = decode_jwt_claims(token)
            .ok_or_else(|| recovery_error("Codex returned an unverifiable native access token"))?;
        if super::account_id_from_claims(&claims).as_deref()
            != Some(self.principal.workspace.as_str())
            || account
                .workspace_id
                .as_ref()
                .is_some_and(|workspace| workspace != &self.principal.workspace)
        {
            return Err(recovery_error(
                "the native Codex workspace changed during renewal",
            ));
        }
        let token_user = user_id(&claims);
        let expected_user = self.principal.user.as_deref();
        for observed in [account.user_id.as_deref(), token_user.as_deref()]
            .into_iter()
            .flatten()
        {
            if expected_user.is_some_and(|user| user != observed) {
                return Err(recovery_error(
                    "the native Codex user changed during renewal",
                ));
            }
        }
        if self.principal.email.is_some()
            && account.account_email.is_some()
            && self.principal.email != account.account_email
        {
            return Err(recovery_error(
                "the native Codex user changed during renewal",
            ));
        }
        let user_matches = expected_user.is_some_and(|user| {
            account.user_id.as_deref() == Some(user) || token_user.as_deref() == Some(user)
        });
        let email_matches =
            self.principal.email.is_some() && self.principal.email == account.account_email;
        if !user_matches && !email_matches {
            return Err(recovery_error(
                "Codex did not confirm the original native user",
            ));
        }
        Ok(())
    }

    pub(super) fn is_fresh_replacement(&self, token: &str) -> bool {
        token_fingerprint(token) != self.token_fingerprint && token_is_fresh(token)
    }
}

pub(super) fn token_fingerprint(token: &str) -> [u8; 32] {
    Sha256::digest(token.as_bytes()).into()
}

fn token_is_fresh(token: &str) -> bool {
    let credentials = CodexCredentials::from_access_token(token);
    credentials.expires_at.is_some() && !credentials.needs_refresh(Utc::now())
}

pub(super) async fn fetch_oauth(ctx: &FetchContext) -> Result<ProviderFetch> {
    ctx.validate_account_token(Provider::Codex)?;
    let native = NativeLogin::for_context(ctx);
    let credentials = native
        .as_ref()
        .map(|login| login.credentials.clone())
        .or_else(|| super::oauth_credentials_for(ctx))
        .ok_or_else(|| {
            common::missing_credential(
                Provider::Codex,
                "run `codex login` (no ChatGPT tokens in <CODEX_HOME>/auth.json)",
            )
        })?;
    match super::fetch_oauth_once(&credentials, ctx).await {
        Ok(fetched) => Ok(fetched),
        Err(failure)
            if failure.can_refresh && !ctx.permits_strategy(Provider::Codex, "codex-cli-rpc") =>
        {
            // Renewal starts the native CLI just like the CLI fetch strategy.
            // A configured OAuth-only policy must not start it indirectly.
            Err(failure.error)
        }
        Err(failure) if failure.can_refresh && ctx.auth_recovery_disabled => {
            Err(stop_recovery_fallback(failure.error))
        }
        Err(failure) if failure.can_refresh && native.is_some() => {
            let native = native.expect("native login checked above");
            let renewed = renew(&native, ctx).await.map_err(stop_recovery_fallback)?;
            // Exactly one quota retry; a rejected replacement must not launch
            // the CLI fallback and rotate the same credential a second time.
            super::fetch_oauth_once(&renewed, ctx)
                .await
                .map_err(|failure| stop_recovery_fallback(failure.error))
        }
        Err(failure) => Err(failure.error),
    }
}

async fn renew(original: &NativeLogin, ctx: &FetchContext) -> Result<CodexCredentials> {
    let deadline = ctx.deadline.map_or_else(
        || Instant::now() + REFRESH_TIMEOUT,
        |deadline| deadline.min(Instant::now() + REFRESH_TIMEOUT),
    );
    let mut coordinator = lock_native_refresh(deadline).await?;
    let current = original.reload()?;
    if current.credentials.access_token != original.credentials.access_token
        && token_is_fresh(&current.credentials.access_token)
    {
        return Ok(current.credentials);
    }
    refresh_and_confirm(original, &current, &mut coordinator, deadline)
        .await
        .map(|(credentials, _)| credentials)
}

async fn refresh_and_confirm(
    original: &NativeLogin,
    current: &NativeLogin,
    coordinator: &mut RefreshCoordinator,
    deadline: Instant,
) -> Result<(CodexCredentials, NativeAuthRefresh)> {
    coordinator.admit(current.fingerprint, Instant::now())?;
    let refreshed = super::rpc::recover_native_auth(
        &original.target(),
        current.path.parent().unwrap_or_else(|| Path::new(".")),
        deadline,
    )
    .await?;
    let persisted = original.reload()?;
    if token_fingerprint(&persisted.credentials.access_token) != refreshed.token_fingerprint
        || persisted.credentials.needs_refresh(Utc::now())
    {
        return Err(recovery_error(
            "Codex did not persist the confirmed replacement in the original native credential file",
        ));
    }
    coordinator.confirmed(current.fingerprint);
    Ok((persisted.credentials, refreshed.account))
}

fn recovery_error(reason: &str) -> CautError {
    CautError::AuthInvalid {
        provider: Provider::Codex.cli_name().into(),
        reason: reason.into(),
    }
}

fn stop_recovery_fallback(error: CautError) -> CautError {
    match error {
        CautError::AuthExpired { .. }
        | CautError::AuthInvalid { .. }
        | CautError::AuthNotConfigured { .. } => CautError::AuthRecoveryFailed {
            provider: Provider::Codex.cli_name().into(),
            reason: "native renewal could not be confirmed; check `codex login status` and use `codex login` if renewal is no longer available".into(),
        },
        other => other,
    }
}

#[cfg(test)]
mod tests;
