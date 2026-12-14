//! Read-only links to Claude Code's file-backed login directories.
//!
//! Claude documents separate `CLAUDE_CONFIG_DIR` directories for simultaneous
//! accounts: <https://code.claude.com/docs/en/authentication>. The opaque access
//! token cannot establish its owner from local metadata alone. Each live fetch
//! therefore verifies `/api/oauth/profile` with that same token before quota
//! collection. The response contract was checked in `CodexBar` at
//! `bae2085f2ab0bb81d1d6c4ecaf4bfff83db5a3d4`,
//! `Sources/CodexBarCore/Providers/Claude/ClaudeOAuth/ClaudeOAuthUsageFetcher.swift`.

use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::core::fetch_plan::FetchContext;
use crate::core::http::DEFAULT_TIMEOUT;
use crate::core::models::ProviderIdentity;
use crate::core::provider::Provider;
use crate::error::{CautError, Result};
use crate::providers::common;

const MAX_CREDENTIAL_BYTES: u64 = 1_048_576;
const MAX_ACCOUNT_BYTES: u64 = 8 * MAX_CREDENTIAL_BYTES;

/// A native file login pinned to its directory, credential files and owner.
/// Only paths and a one-way account/organization digest enter the registry.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaudeProfile {
    home: PathBuf,
    credentials_path: PathBuf,
    account_path: PathBuf,
    identity: String,
}

struct NativeCredential {
    credentials_path: PathBuf,
    account_path: PathBuf,
    identity: String,
    payload: String,
}

impl ClaudeProfile {
    pub(crate) fn link(home: &Path) -> Result<Self> {
        let home = home.canonicalize().map_err(|_| {
            CautError::Config(
                "--native-home must name an existing Claude configuration directory".into(),
            )
        })?;
        let native = read_native(&home).ok_or_else(|| {
            CautError::Config(
                "The selected Claude home needs a readable .credentials.json OAuth login and .claude.json account/organization UUIDs; keychain-only logins are not linked"
                    .into(),
            )
        })?;
        Ok(Self {
            home,
            credentials_path: native.credentials_path,
            account_path: native.account_path,
            identity: native.identity,
        })
    }

    /// Read the current native token and metadata without saving either.
    /// The complete selected generation participates in cache/publication guards.
    pub(crate) fn credential(&self) -> Option<String> {
        let native = read_native(&self.home)?;
        (native.credentials_path == self.credentials_path
            && native.account_path == self.account_path
            && native.identity == self.identity)
            .then_some(native.payload)
    }

    /// Watch both native names and pinned targets, including creation of local
    /// metadata that would supersede the default home's neighboring account file.
    pub(crate) fn watch_paths(&self) -> Vec<PathBuf> {
        let mut paths = vec![
            self.home.join(".credentials.json"),
            self.home.join(".claude.json"),
            self.credentials_path.clone(),
            self.account_path.clone(),
        ];
        paths.extend(account_file(&self.home));
        // Keep the lexical default-home alias even when local metadata is
        // currently present. Its symlink can be retargeted without changing the
        // enrolled canonical file, and it becomes selected if local metadata
        // disappears during a native save.
        if let Some(base) = directories::BaseDirs::new() {
            paths.extend(default_account_file(&self.home, base.home_dir()));
        }
        paths
    }

    pub(crate) fn already_links(&self, candidate: &Self) -> bool {
        self.home == candidate.home
            || self.credentials_path == candidate.credentials_path
            || self.identity == candidate.identity
    }

    /// Local account metadata can lag a native login replacement. Require the
    /// server to identify the enrolled account and organization for this token.
    pub(super) async fn verify_identity(
        &self,
        token: &str,
        ctx: &FetchContext,
    ) -> Result<ProviderIdentity> {
        let client = reqwest::Client::builder()
            .timeout(DEFAULT_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(format!("caut/{}", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|error| common::map_send_error(Provider::Claude, &error))?;
        let mut request = client
            .get(profile_endpoint(ctx)?)
            .bearer_auth(token)
            .header("Accept", "application/json");
        if let Some(deadline) = ctx.deadline {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(CautError::TimeoutWithProvider {
                    provider: "claude".into(),
                    seconds: 0,
                });
            }
            request = request.timeout(remaining.min(DEFAULT_TIMEOUT));
        }
        let response = request
            .send()
            .await
            .map_err(|error| common::map_send_error(Provider::Claude, &error))?;
        if let Some(error) = common::rate_limit_error(Provider::Claude, &response) {
            return Err(error);
        }
        if !response.status().is_success() {
            return Err(common::status_error(
                Provider::Claude,
                response.status(),
                "could not verify the linked Claude login",
            ));
        }
        let profile = read_profile_response(response).await?;
        if remote_identity(&profile).as_deref() != Some(self.identity.as_str()) {
            return Err(CautError::AuthInvalid {
                provider: "claude".into(),
                reason: "the linked Claude token does not identify the enrolled account and organization; sign in to that home or link the new login".into(),
            });
        }
        Ok(ProviderIdentity {
            account_email: profile_email(&profile),
            account_organization: identity_field(
                &profile,
                "organization",
                &["organizationUuid", "organization_uuid"],
            )
            .map(str::to_owned),
            login_method: Some(super::SOURCE_OAUTH.into()),
        })
    }
}

fn profile_endpoint(ctx: &FetchContext) -> Result<reqwest::Url> {
    let invalid = || {
        CautError::Config(
            "Claude api_base must be an HTTP(S) base URL without credentials, query, or fragment"
                .into(),
        )
    };
    let mut endpoint = reqwest::Url::parse(ctx.api_base.as_deref().unwrap_or(super::API_BASE))
        .map_err(|_| invalid())?;
    if !matches!(endpoint.scheme(), "https" | "http")
        || endpoint.host_str().is_none()
        || !endpoint.username().is_empty()
        || endpoint.password().is_some()
        || endpoint.query().is_some()
        || endpoint.fragment().is_some()
    {
        return Err(invalid());
    }
    endpoint.set_path(&format!(
        "{}/api/oauth/profile",
        endpoint.path().trim_end_matches('/')
    ));
    Ok(endpoint)
}

async fn read_profile_response(mut response: reqwest::Response) -> Result<Value> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| common::map_send_error(Provider::Claude, &error))?
    {
        if (bytes.len() + chunk.len()) as u64 > MAX_CREDENTIAL_BYTES {
            return Err(CautError::ParseResponse(
                "Claude OAuth profile exceeds 1 MiB".into(),
            ));
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes)
        .map_err(|_| CautError::ParseResponse("Claude OAuth profile returned invalid JSON".into()))
}

fn remote_identity(value: &Value) -> Option<String> {
    let account = identity_field(value, "account", &["accountUuid", "account_uuid"])?;
    let organization = identity_field(
        value,
        "organization",
        &["organizationUuid", "organization_uuid"],
    )?;
    Some(identity_digest(account, organization))
}

fn profile_email(value: &Value) -> Option<String> {
    value
        .get("account")
        .into_iter()
        .chain(std::iter::once(value))
        .find_map(|account| {
            ["emailAddress", "email_address", "email"]
                .iter()
                .find_map(|field| account.get(field)?.as_str().and_then(label))
        })
        .map(str::to_owned)
}

fn identity_field<'a>(value: &'a Value, nested: &str, aliases: &[&str]) -> Option<&'a str> {
    let nested = match value.get(nested).filter(|value| !value.is_null()) {
        Some(value) => value.as_object()?.get("uuid"),
        None => None,
    };
    let mut fields = nested
        .into_iter()
        .chain(aliases.iter().filter_map(|key| value.get(key)))
        .filter(|value| !value.is_null());
    let first = label(fields.next()?.as_str()?)?;
    fields
        .all(|field| field.as_str().and_then(label) == Some(first))
        .then_some(first)
}

fn identity_digest(account: &str, organization: &str) -> String {
    hex::encode(Sha256::digest(
        json!(["claude-native-account", account, organization])
            .to_string()
            .as_bytes(),
    ))
}

fn label(value: &str) -> Option<&str> {
    let value = value.trim();
    (!value.is_empty() && value.len() <= 512 && !value.chars().any(char::is_control))
        .then_some(value)
}

fn account_file(home: &Path) -> Option<PathBuf> {
    let local = home.join(".claude.json");
    if local.try_exists().ok()? {
        return Some(local);
    }
    // The default native home keeps account metadata beside the directory.
    // A relocated profile must never borrow that unrelated login's metadata.
    let base = directories::BaseDirs::new()?;
    default_account_file(home, base.home_dir())
}

fn default_account_file(home: &Path, user_home: &Path) -> Option<PathBuf> {
    (user_home.join(".claude").canonicalize().ok()?.as_path() == home)
        .then(|| user_home.join(".claude.json"))
}

fn read_native(home: &Path) -> Option<NativeCredential> {
    if !home.is_absolute() || home.canonicalize().ok()?.as_path() != home || !home.is_dir() {
        return None;
    }
    let credentials_source = home.join(".credentials.json");
    let account_source = account_file(home)?;
    let credentials = FileSnapshot::read(&credentials_source, MAX_CREDENTIAL_BYTES)?;
    let metadata = FileSnapshot::read(&account_source, MAX_ACCOUNT_BYTES)?;
    let oauth = super::oauth_from_credentials_json(&credentials.content)?;
    let token = oauth.access_token?;
    if !super::is_oauth_access_token(&token) || !super::oauth_token_is_well_formed(&token) {
        return None;
    }
    let account = super::parse_oauth_account(&metadata.content).ok()??;
    let account_id = label(account.account_uuid.as_deref()?)?;
    let organization_id = label(account.organization_uuid.as_deref()?)?;
    if !credentials.is_current(&credentials_source)
        || !metadata.is_current(&account_source)
        || home.canonicalize().ok()?.as_path() != home
    {
        return None;
    }
    Some(NativeCredential {
        credentials_path: credentials.path,
        account_path: metadata.path,
        identity: identity_digest(account_id, organization_id),
        payload: json!({
            "claudeAiOauth": {"accessToken": token, "expiresAt": oauth.expires_at},
            "oauthAccount": {
                "accountUuid": account_id, "organizationUuid": organization_id,
                "emailAddress": account.email_address.as_deref().and_then(label),
                "organizationName": account.organization_name.as_deref().and_then(label)
            }
        })
        .to_string(),
    })
}

struct FileSnapshot {
    path: PathBuf,
    metadata: fs::Metadata,
    content: String,
}

impl FileSnapshot {
    fn read(source: &Path, limit: u64) -> Option<Self> {
        let path = source.canonicalize().ok()?;
        let before = fs::metadata(&path).ok()?;
        if !before.is_file() || before.len() > limit {
            return None;
        }
        let mut file = fs::File::open(&path).ok()?;
        let metadata = file.metadata().ok()?;
        if !same_generation(&before, &metadata) {
            return None;
        }
        let mut content = String::new();
        (&mut file)
            .take(limit + 1)
            .read_to_string(&mut content)
            .ok()?;
        if content.len() as u64 > limit || !same_generation(&metadata, &file.metadata().ok()?) {
            return None;
        }
        drop(file);
        let snapshot = Self {
            path,
            metadata,
            content,
        };
        snapshot.is_current(source).then_some(snapshot)
    }

    fn is_current(&self, source: &Path) -> bool {
        source.canonicalize().ok().as_ref() == Some(&self.path)
            && fs::metadata(source).is_ok_and(|current| same_generation(&self.metadata, &current))
    }
}

fn same_generation(before: &fs::Metadata, after: &fs::Metadata) -> bool {
    let unchanged = after.is_file()
        && before.len() == after.len()
        && before.modified().ok() == after.modified().ok()
        && before.created().ok() == after.created().ok();
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        unchanged
            && before.dev() == after.dev()
            && before.ino() == after.ino()
            && before.ctime() == after.ctime()
            && before.ctime_nsec() == after.ctime_nsec()
    }
    #[cfg(not(unix))]
    {
        unchanged
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_login(home: &Path, token: &str, account: &str, organization: &str) {
        fs::create_dir_all(home).unwrap();
        fs::write(home.join(".credentials.json"), json!({
            "claudeAiOauth": {"accessToken": token, "refreshToken": "native-private-refresh", "expiresAt": 4_102_444_800_000_i64}
        }).to_string()).unwrap();
        fs::write(home.join(".claude.json"), json!({
            "oauthAccount": {"accountUuid": account, "organizationUuid": organization, "emailAddress": "native@example.test"},
            "projects": {"private-workspace": {}}
        }).to_string()).unwrap();
    }

    #[test]
    fn links_without_copying_secrets_and_follows_native_renewal_for_the_same_owner() {
        let root = tempfile::tempdir().unwrap();
        write_login(root.path(), "sk-ant-oat-first", "user", "org");
        let profile = ClaudeProfile::link(root.path()).unwrap();
        let saved = serde_json::to_string(&profile).unwrap();
        for secret in [
            "sk-ant-oat-first",
            "native-private-refresh",
            "native@example.test",
            "private-workspace",
        ] {
            assert!(!saved.contains(secret));
        }
        let first = profile.credential().unwrap();
        write_login(root.path(), "sk-ant-oat-renewed", "user", "org");
        let renewed = profile.credential().unwrap();
        assert_ne!(first, renewed);
        assert!(renewed.contains("sk-ant-oat-renewed"));
        assert!(!renewed.contains("native-private-refresh"));
        for (account, organization) in [("different-user", "org"), ("user", "different-org")] {
            write_login(root.path(), "sk-ant-oat-renewed", account, organization);
            assert!(profile.credential().is_none());
        }
    }

    #[test]
    fn deduplicates_copied_logins_and_requires_local_account_identity() {
        let root = tempfile::tempdir().unwrap();
        let first = root.path().join("first");
        let second = root.path().join("second");
        write_login(&first, "sk-ant-oat-first", "user", "org");
        let profile = ClaudeProfile::link(&first).unwrap();
        write_login(&second, "sk-ant-oat-second", "user", "org");
        assert!(profile.already_links(&ClaudeProfile::link(&second).unwrap()));
        write_login(&second, "sk-ant-oat-second", "other", "org");
        assert!(!profile.already_links(&ClaudeProfile::link(&second).unwrap()));
        for metadata in ["{}", "{", r#"{"oauthAccount":{"accountUuid":"user"}}"#] {
            fs::write(second.join(".claude.json"), metadata).unwrap();
            assert!(ClaudeProfile::link(&second).is_err());
        }
        fs::rename(second.join(".claude.json"), second.join("metadata.backup")).unwrap();
        assert!(ClaudeProfile::link(&second).is_err());
    }

    #[test]
    fn bounds_reads_and_rejects_nonregular_native_stores() {
        let root = tempfile::tempdir().unwrap();
        write_login(root.path(), "sk-ant-oat-first", "user", "org");
        let profile = ClaudeProfile::link(root.path()).unwrap();
        let credentials = root.path().join(".credentials.json");
        fs::File::create(&credentials)
            .unwrap()
            .set_len(MAX_CREDENTIAL_BYTES + 1)
            .unwrap();
        assert!(profile.credential().is_none());
        fs::rename(&credentials, root.path().join("oversize.backup")).unwrap();
        fs::create_dir(&credentials).unwrap();
        assert!(profile.credential().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn refuses_retargeted_native_files_and_homes_with_identical_logins() {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let other = root.path().join("other");
        write_login(&home, "sk-ant-oat-first", "user", "org");
        write_login(&other, "sk-ant-oat-first", "user", "org");
        let profile = ClaudeProfile::link(&home).unwrap();
        let credentials = home.join(".credentials.json");
        fs::rename(&credentials, home.join("credentials.backup")).unwrap();
        symlink(other.join(".credentials.json"), &credentials).unwrap();
        assert!(profile.credential().is_none());
        fs::rename(&home, root.path().join("home.backup")).unwrap();
        symlink(&other, &home).unwrap();
        assert!(profile.credential().is_none());
    }

    #[test]
    fn remote_identity_accepts_native_shapes_but_refuses_partial_or_conflicting_owners() {
        let expected = identity_digest("user", "org");
        for value in [
            json!({"account":{"uuid":"user"},"organization":{"uuid":"org"}}),
            json!({"account_uuid":"user","organization_uuid":"org"}),
            json!({"accountUuid":" user ","organizationUuid":"org"}),
        ] {
            assert_eq!(remote_identity(&value), Some(expected.clone()));
        }
        for value in [
            json!({"account":{"uuid":"user"}}),
            json!({"email":"native@example.test","organizationUuid":"org"}),
            json!({"accountUuid":"user","account_uuid":"other","organizationUuid":"org"}),
            json!({"account":[],"accountUuid":"user","organizationUuid":"org"}),
            json!({"accountUuid":"user","organizationUuid":" "}),
        ] {
            assert!(remote_identity(&value).is_none());
        }
    }
}
