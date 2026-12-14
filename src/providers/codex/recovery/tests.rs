use super::*;
use base64::Engine as _;
use serde_json::json;

fn jwt(claims: &Value) -> String {
    format!(
        "header.{}.signature",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims.to_string())
    )
}

fn access(workspace: &str, user: &str, expiration: i64) -> String {
    jwt(&json!({
        "exp": expiration,
        "https://api.openai.com/auth": {
            "chatgpt_account_id": workspace,
            "chatgpt_user_id": user
        }
    }))
}

fn native_json() -> Value {
    json!({
        "auth_mode": "chatgpt",
        "tokens": {
            "access_token": access("workspace", "user", 4_102_444_800),
            "id_token": jwt(&json!({
                "email": "native@example.com",
                "https://api.openai.com/auth": {
                    "chatgpt_account_id": "workspace",
                    "chatgpt_user_id": "user"
                }
            })),
            "refresh_token": "private-refresh-token",
            "account_id": "workspace",
            "login_owner_id": "original-login"
        }
    })
}

#[test]
fn linked_home_keeps_its_original_identity_across_optional_claim_changes() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("auth.json");
    let mut doc = native_json();
    let write = |doc: &Value| fs::write(&path, doc.to_string()).unwrap();
    write(&doc);
    let by_user = CodexProfile::link(home.path()).unwrap();
    let legacy: CodexProfile = serde_json::from_value(json!({
        "home": home.path(),
        "principal": hex::encode(Sha256::digest(br#"["workspace","user","native@example.com"]"#)),
    }))
    .unwrap();
    assert!(legacy.credential().is_some());

    // The access token still proves the same user and workspace on renewal.
    doc["tokens"]["id_token"] = Value::Null;
    write(&doc);
    assert!(by_user.credential().is_some());
    assert!(legacy.credential().is_none());

    doc["tokens"]["id_token"] = json!(jwt(&json!({"email": "native@example.com"})));
    doc["tokens"]["access_token"] = json!("opaque-access-token");
    write(&doc);
    assert!(by_user.credential().is_none());
    let by_email = CodexProfile::link(home.path()).unwrap();

    doc["tokens"]["access_token"] = json!(access("workspace", "user", 4_102_444_800));
    write(&doc);
    assert!(by_email.credential().is_some());
    doc["tokens"]["id_token"] = json!(jwt(&json!({"email": "new@example.com"})));
    write(&doc);
    assert!(by_user.credential().is_some());
    assert!(by_email.credential().is_none());
    doc["tokens"]["access_token"] = json!(access("workspace", "another-user", 4_102_444_800));
    write(&doc);
    assert!(by_user.credential().is_none());
}

#[test]
fn linked_launch_rechecks_identity_store_and_home() {
    let directory = tempfile::tempdir().unwrap();
    let home = directory.path().join("linked");
    fs::create_dir(&home).unwrap();
    let auth_path = home.join("auth.json");
    let document = native_json();
    fs::write(&auth_path, document.to_string()).unwrap();
    let profile = CodexProfile::link(&home).unwrap();
    assert_eq!(
        profile.verified_launch_home().unwrap(),
        (home.canonicalize().unwrap(), "workspace".into()),
    );

    let mut changed = document.clone();
    changed["tokens"]["access_token"] = json!(access("workspace", "another-user", 4_102_444_800));
    fs::write(&auth_path, changed.to_string()).unwrap();
    assert!(profile.verified_launch_home().is_err());
    fs::write(&auth_path, document.to_string()).unwrap();

    fs::write(
        home.join("config.toml"),
        "cli_auth_credentials_store = 'keyring'\n",
    )
    .unwrap();
    assert!(profile.verified_launch_home().is_err());
    fs::write(
        home.join("config.toml"),
        "cli_auth_credentials_store = 'file'\n",
    )
    .unwrap();
    assert!(profile.verified_launch_home().is_ok());

    let moved = directory.path().join("moved");
    fs::rename(&home, &moved).unwrap();
    assert!(profile.verified_launch_home().is_err());
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&moved, &home).unwrap();
        assert!(profile.verified_launch_home().is_err());
    }
}

fn account() -> NativeAuthRefresh {
    NativeAuthRefresh {
        account_email: Some("native@example.com".into()),
        user_id: Some("user".into()),
        workspace_id: Some("workspace".into()),
        plan: Some("pro".into()),
    }
}

#[test]
fn native_gate_rejects_static_and_incomplete_account_selections() {
    for ctx in [
        FetchContext::with_account("saved", "selected-token"),
        FetchContext::with_account("empty", "  "),
        FetchContext {
            account_id: Some("selected".into()),
            ..FetchContext::default()
        },
        FetchContext {
            account_label: Some("selected".into()),
            ..FetchContext::default()
        },
    ] {
        assert!(!native_managed_credentials_available(&ctx));
    }
}

#[test]
fn linked_renewal_tracks_its_pinned_home_and_requires_the_prepared_generation() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("auth.json");
    let original = native_json();
    fs::write(&path, original.to_string()).unwrap();
    let account = crate::storage::TokenAccount::linked_codex("linked", directory.path()).unwrap();
    let mut ctx = account.fetch_context();
    let native = NativeLogin::for_context(&ctx).unwrap();
    assert_eq!(native.path, path.canonicalize().unwrap());
    assert!(native_managed_credentials_available(&ctx));

    let mut renewed = original.clone();
    renewed["tokens"]["access_token"] = json!(access("workspace", "user", 4_102_444_801));
    fs::write(&path, renewed.to_string()).unwrap();
    assert!(NativeLogin::for_context(&ctx).is_none());
    let reloaded = native.reload().unwrap();
    assert_ne!(
        reloaded.credentials.access_token,
        native.credentials.access_token
    );
    ctx.account_token = ctx.codex_profile.as_ref().unwrap().credential();
    assert!(native_managed_credentials_available(&ctx));

    for (pointer, value) in [
        ("/tokens/login_owner_id", json!("different-login")),
        ("/tokens/account_id", json!("different-workspace")),
        (
            "/tokens/access_token",
            json!(access("workspace", "different-user", 4_102_444_801)),
        ),
    ] {
        let mut changed = renewed.clone();
        *changed.pointer_mut(pointer).unwrap() = value;
        fs::write(&path, changed.to_string()).unwrap();
        assert!(native.reload().is_err(), "accepted {pointer}");
    }
    fs::write(&path, renewed.to_string()).unwrap();
    fs::write(
        directory.path().join("config.toml"),
        "cli_auth_credentials_store = 'keyring'\n",
    )
    .unwrap();
    assert!(native.reload().is_err());
    assert!(!native_managed_credentials_available(&ctx));
}

#[cfg(unix)]
#[test]
fn linked_renewal_rejects_a_retargeted_native_credential_file() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("auth.json");
    fs::write(&path, native_json().to_string()).unwrap();
    let profile = CodexProfile::link(directory.path()).unwrap();
    let native = NativeLogin::linked(&profile).unwrap();
    let other = directory.path().join("other-auth.json");
    fs::rename(&path, &other).unwrap();
    std::os::unix::fs::symlink(&other, &path).unwrap();
    assert!(native.reload().is_err());
}

#[test]
fn failure_cooldowns_remain_independent_when_linked_profiles_interleave() {
    let mut coordinator = RefreshCoordinator {
        attempts: Vec::new(),
    };
    let now = Instant::now();
    let first = [1; 32];
    let second = [2; 32];
    assert!(coordinator.admit(first, now).is_ok());
    assert!(coordinator.admit(second, now).is_ok());
    coordinator.confirmed(second);
    assert!(
        coordinator
            .admit(first, now + Duration::from_secs(1))
            .is_err()
    );
    assert!(
        coordinator
            .admit(second, now + Duration::from_secs(1))
            .is_ok()
    );
    assert!(coordinator.admit(first, now + REFRESH_TIMEOUT).is_ok());
}

#[test]
fn native_file_requires_refresh_material_and_a_single_principal() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("auth.json");
    let original = native_json();
    fs::write(&path, original.to_string()).unwrap();
    assert!(NativeLogin::read(path.clone()).is_some());
    let mut legacy = original.clone();
    legacy.as_object_mut().unwrap().remove("auth_mode");
    legacy["tokens"]
        .as_object_mut()
        .unwrap()
        .remove("login_owner_id");
    fs::write(&path, legacy.to_string()).unwrap();
    assert!(NativeLogin::read(path.clone()).is_some());
    let invalid = [
        ("/auth_mode", json!("apikey")),
        ("/auth_mode", json!("chatgptAuthTokens")),
        ("/tokens/refresh_token", json!("")),
        ("/tokens/account_id", json!("another-workspace")),
        (
            "/tokens/access_token",
            json!(access("workspace", "another-user", 4_102_444_800)),
        ),
    ];
    for (pointer, value) in invalid {
        let mut changed = original.clone();
        *changed.pointer_mut(pointer).unwrap() = value;
        fs::write(&path, changed.to_string()).unwrap();
        assert!(
            NativeLogin::read(path.clone()).is_none(),
            "accepted {pointer}"
        );
    }
    let mut api_key = original;
    api_key["OPENAI_API_KEY"] = json!("private-api-key");
    fs::write(&path, api_key.to_string()).unwrap();
    assert!(NativeLogin::read(path).is_none());
}

#[test]
fn automatic_renewal_requires_the_selected_file_store() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("config.toml");
    assert!(file_store_config(directory.path()).unwrap().is_none());
    fs::write(&path, "cli_auth_credentials_store = 'file'\n").unwrap();
    assert!(file_store_config(directory.path()).unwrap().is_some());
    for content in [
        "cli_auth_credentials_store = 'keyring'\n",
        "cli_auth_credentials_store = 'auto'\n",
        "cli_auth_credentials_store = 'ephemeral'\n",
        "profile = 'secure'\n[profiles.secure]\ncli_auth_credentials_store = 'keyring'\n",
        "cli_auth_credentials_store = 7\n",
        "invalid toml = [",
    ] {
        fs::write(&path, content).unwrap();
        assert!(file_store_config(directory.path()).is_err());
    }
}

#[test]
fn rpc_confirmation_matches_both_user_and_workspace() {
    let credentials = parse_auth_json(&native_json().to_string()).unwrap();
    let principal = NativePrincipal::from_credentials(&credentials).unwrap();
    let target = RecoveryTarget {
        principal: &principal,
        token_fingerprint: token_fingerprint(&credentials.access_token),
    };
    let token = access("workspace", "user", 4_102_444_800);
    assert!(target.verify(&account(), &token).is_ok());
    let mut changed_user = account();
    changed_user.user_id = Some("other-user-in-same-workspace".into());
    assert!(target.verify(&changed_user, &token).is_err());
    let mut changed_email = account();
    changed_email.account_email = Some("different@example.com".into());
    assert!(target.verify(&changed_email, &token).is_err());
    let mut changed_workspace = account();
    changed_workspace.workspace_id = Some("another-workspace".into());
    assert!(target.verify(&changed_workspace, &token).is_err());
    assert!(
        target
            .verify(&account(), &access("different", "user", 4_102_444_800))
            .is_err()
    );
    assert!(
        target
            .verify(&account(), &access("workspace", "different", 4_102_444_800))
            .is_err()
    );
    // Older Codex versions can omit RPC workspace metadata; the actual bearer
    // token must still prove the original workspace and user.
    let mut older = account();
    older.workspace_id = None;
    older.user_id = None;
    assert!(target.verify(&older, &token).is_ok());
}

#[test]
fn replacement_reuse_requires_a_changed_nonexpiring_token() {
    let credentials = parse_auth_json(&native_json().to_string()).unwrap();
    let principal = NativePrincipal::from_credentials(&credentials).unwrap();
    let target = RecoveryTarget {
        principal: &principal,
        token_fingerprint: token_fingerprint(&credentials.access_token),
    };
    assert!(!target.is_fresh_replacement(&credentials.access_token));
    assert!(!target.is_fresh_replacement(&access("workspace", "user", 1)));
    assert!(target.is_fresh_replacement(&access("workspace", "user", 4_102_444_801)));
    assert!(!target.is_fresh_replacement("opaque-replacement-with-unknown-expiry"));
}

#[test]
fn recovery_failures_stop_fallback_but_keep_received_cooldowns() {
    let cooldown = stop_recovery_fallback(CautError::RateLimited {
        provider: "codex".into(),
        retry_after: Some(Duration::from_secs(91)),
        message: "HTTP 429".into(),
    });
    assert!(matches!(cooldown, CautError::RateLimited { .. }));
    assert_eq!(cooldown.retry_after(), Some(Duration::from_secs(91)));
    let failed = stop_recovery_fallback(recovery_error("private-token-must-not-escape"));
    assert!(!super::super::oauth_should_fallback(&failed));
    assert_eq!(
        failed.category(),
        crate::error::ErrorCategory::Authentication
    );
    assert!(!failed.to_string().contains("private-token-must-not-escape"));
}

#[tokio::test]
async fn waiting_for_another_native_renewal_honors_the_deadline() {
    let guard = lock_native_refresh(Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    let result = lock_native_refresh(Instant::now() + Duration::from_millis(1)).await;
    assert!(matches!(result, Err(CautError::TimeoutWithProvider { .. })));
    drop(result);
    drop(guard);
}
