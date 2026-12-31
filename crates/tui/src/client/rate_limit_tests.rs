use super::*;

#[allow(clippy::await_holding_lock)]
#[tokio::test(flavor = "current_thread")]
async fn forkguard_rate_limit_owned_codex_refresh_preserves_live_legacy_receipt() {
    let _env = crate::test_support::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let _home = crate::test_support::EnvVarGuard::set(
        "CODEWHALE_HOME",
        home.path().canonicalize().unwrap(),
    );
    let _access = crate::test_support::EnvVarGuard::remove("OPENAI_CODEX_ACCESS_TOKEN");
    let _legacy_access = crate::test_support::EnvVarGuard::remove("CODEX_ACCESS_TOKEN");
    let storage = home.path().join("rate-limit-recovery");
    std::fs::create_dir(&storage).unwrap();
    let endpoint = crate::config::DEFAULT_OPENAI_CODEX_BASE_URL;
    let issuer = crate::oauth::CHATGPT_OAUTH_ISSUER;
    let client_id = crate::oauth::CHATGPT_OAUTH_CLIENT_ID;
    let scope = format!("{issuer}::{client_id}");
    let old_token = "old-access-fixture";
    let new_token = "refreshed-access-fixture";
    let now = chrono::Utc::now();

    for (deadline, active) in [
        (now + chrono::Duration::hours(1), true),
        (now - chrono::Duration::hours(1), false),
    ] {
        let account = uuid::Uuid::new_v4().simple().to_string();
        let generation = format!("chatgpt-auth-{account}.json");
        let mut config = Config {
            provider: Some(ApiProvider::OpenaiCodex.as_str().to_owned()),
            rate_limit_recovery_dir: Some(storage.clone()),
            ..Config::default()
        };
        config.mark_codewhale_owned_chatgpt_oauth(generation.clone());
        config
            .provider_config_for_mut(ApiProvider::OpenaiCodex)
            .base_url = Some(endpoint.to_owned());
        let stale = json!({(&scope): {
            "access_token": old_token,
            "refresh_token": "old-refresh-fixture",
            "expires_at": "2000-01-01T00:00:00Z",
            "account_id": account,
            "oidc_issuer": issuer,
            "oidc_client_id": client_id,
        }});
        codewhale_config::with_xai_oauth_lifecycle_lock(|store| {
            store.write(&generation, &serde_json::to_vec(&stale)?, false)
        })
        .unwrap();

        let headers = build_default_headers(
            old_token,
            &config.http_headers(),
            ApiProvider::OpenaiCodex,
            endpoint,
            WireFormat::Responses,
            false,
        )
        .unwrap();
        let (key, legacy) = recovery_scope_keys(endpoint, &headers, Some(&account), true).unwrap();
        let account_receipt = storage.join(format!("{key}.json"));
        let legacy_receipt = storage.join(format!("{}.json", legacy.unwrap()));
        let legacy_bytes = serde_json::to_vec(&deadline).unwrap();
        std::fs::write(&legacy_receipt, &legacy_bytes).unwrap();
        assert!(!account_receipt.exists());

        let client = crate::oauth::with_test_oauth_form(move |url, form| {
            assert_eq!(url, format!("{issuer}/oauth/token"));
            assert!(form.contains(&("grant_type", "refresh_token")));
            assert!(form.contains(&("refresh_token", "old-refresh-fixture")));
            // The old token is about to be replaced. Check the disk receipt at
            // the refresh boundary so per-dispatch migration cannot mask a gap.
            if active {
                let saved: chrono::DateTime<chrono::Utc> = serde_json::from_slice(&std::fs::read(&account_receipt).expect("live legacy deadline must be saved before refresh")).unwrap();
                assert_eq!(saved, deadline);
            } else {
                assert!(!account_receipt.exists(), "expired legacy deadline was migrated");
            }
            Ok((200, json!({"access_token":new_token,"refresh_token":"next-refresh-fixture","expires_in":3600}).to_string()))
        }, || DeepSeekClient::new(&config)).unwrap();

        assert!(
            client.api_key == new_token,
            "client did not use the refreshed fixture bearer"
        );
        assert_eq!(client.shared_quota.key, key);
        assert_eq!(std::fs::read(legacy_receipt).unwrap(), legacy_bytes);
        let remaining = client.provider_quota_pause_remaining().await.unwrap();
        if active {
            assert_eq!(*client.shared_quota.pause.lock().unwrap(), Some(deadline));
            assert!(remaining.is_some());
        } else {
            assert_eq!(remaining, None);
            assert!(!storage.join(format!("{key}.json")).exists());
        }
    }
}

#[allow(clippy::await_holding_lock)]
#[tokio::test(flavor = "current_thread")]
async fn forkguard_rate_limit_codex_oauth_rotation_preserves_quota_and_saved_deadline() {
    let _env = crate::test_support::lock_test_env();
    let directory = tempfile::tempdir().unwrap();
    let auth_path = directory.path().canonicalize().unwrap().join("auth.json");
    let _path = crate::test_support::EnvVarGuard::set("OPENAI_CODEX_AUTH_FILE", &auth_path);
    let _access = crate::test_support::EnvVarGuard::remove("OPENAI_CODEX_ACCESS_TOKEN");
    let _legacy_access = crate::test_support::EnvVarGuard::remove("CODEX_ACCESS_TOKEN");
    let account = uuid::Uuid::new_v4().to_string();
    let _extra_ca = crate::test_support::EnvVarGuard::remove("SSL_CERT_FILE");
    let _extra_ca_dir = crate::test_support::EnvVarGuard::remove("SSL_CERT_DIR");
    let write_credentials = |token_label: &str, account_id: &str| {
        std::fs::write(
            &auth_path,
            serde_json::to_vec(&json!({"tokens": {
                "access_token": token_label,
                "account_id": account_id,
            }}))
            .unwrap(),
        )
        .unwrap();
    };
    write_credentials(&crate::test_support::future_test_jwt("first"), &account);
    let config = Config {
        provider: Some("openai-codex".into()),
        providers: Some(crate::config::ProvidersConfig {
            openai_codex: crate::config::ProviderConfig {
                auth_mode: Some("oauth".into()),
                external_credentials: Some(
                    codewhale_config::ExternalCredentialConsentToml::read_only(
                        codewhale_config::ProviderKind::OpenaiCodex,
                        codewhale_config::ExternalCredentialSource::CodexCli,
                        auth_path.clone(),
                    ),
                ),
                ..Default::default()
            },
            ..Default::default()
        }),
        rate_limit_recovery_dir: Some(directory.path().to_owned()),
        ..Default::default()
    };
    let first = DeepSeekClient::new(&config).unwrap();
    let official = reqwest::Url::parse("https://chatgpt.com/backend-api/codex/responses").unwrap();
    let other = reqwest::Url::parse("https://chatgpt.example/backend-api/codex/responses").unwrap();
    assert!(first.allows_codex_stream_output(&official, true, first.reasoning_scope.is_some()));
    assert!(!first.allows_codex_stream_output(&other, true, true));
    assert!(!first.allows_codex_stream_output(&official, false, true));
    assert!(!first.allows_codex_stream_output(&official, true, false));
    let key = first.shared_quota.key.clone();
    let legacy_for = |token: &str| {
        let headers = build_default_headers(
            token,
            &config.http_headers(),
            ApiProvider::OpenaiCodex,
            &first.base_url,
            first.wire_format,
            false,
        )
        .unwrap();
        recovery_scope_keys(&first.base_url, &headers, Some(&account), false)
            .unwrap()
            .0
    };
    let legacy_key = legacy_for(&first.api_key);
    let old_path = directory.path().join(format!("{legacy_key}.json"));
    let deadline = chrono::Utc::now() + chrono::Duration::hours(1);
    let old_bytes = serde_json::to_vec(&deadline).unwrap();
    std::fs::write(&old_path, &old_bytes).unwrap();
    // The account receipt is the canonical location even before its first
    // migration; the available legacy receipt is reported alongside it.
    let account_path = directory.path().join(format!("{key}.json"));
    assert_eq!(
        recovery_receipt_location(&config).unwrap(),
        (account_path.clone(), Some(old_path.clone())),
    );
    assert!(
        first
            .provider_quota_pause_remaining()
            .await
            .unwrap()
            .is_some()
    );
    let new_path = account_path;
    assert!(first.shared_quota.remaining().unwrap() > Duration::from_secs(3595));
    assert_eq!(std::fs::read(&old_path).unwrap(), old_bytes);
    // Both receipt files exist after the dispatch migration; the locator
    // reports the account receipt and keeps the legacy path available for
    // repair workflows.
    let (located, legacy_located) = recovery_receipt_location(&config).unwrap();
    assert_eq!(located, new_path);
    assert_eq!(legacy_located.as_deref(), Some(old_path.as_path()));
    first.shared_quota.refused().await;
    let first_capacity = first
        .shared_quota
        .concurrency
        .as_ref()
        .unwrap()
        .gate
        .capacity();

    let rotated_token = crate::test_support::future_test_jwt("rotated");
    write_credentials(&rotated_token, &account);
    let rotated_legacy = legacy_for(&rotated_token);
    let longer = deadline + chrono::Duration::hours(1);
    std::fs::write(
        directory.path().join(format!("{rotated_legacy}.json")),
        serde_json::to_vec(&longer).unwrap(),
    )
    .unwrap();
    let rotated = DeepSeekClient::new(&config).unwrap();
    assert_ne!(first.api_key, rotated.api_key);
    assert_ne!(
        first.operation_route_identity,
        rotated.operation_route_identity
    );
    assert!(Arc::ptr_eq(&first.shared_quota, &rotated.shared_quota));
    assert_eq!(
        rotated
            .shared_quota
            .concurrency
            .as_ref()
            .unwrap()
            .gate
            .capacity(),
        first_capacity
    );
    assert_eq!(recovery_receipt_location(&config).unwrap().0, new_path);
    assert!(
        rotated
            .provider_quota_pause_remaining()
            .await
            .unwrap()
            .unwrap()
            > Duration::from_secs(7195)
    );
    // A separate process holding only the first, shorter observation cannot
    // replace the saved newer deadline, regardless of write order.
    assert_eq!(
        reconcile_codex_recovery_deadline(directory.path(), &key, None, Some(deadline)).unwrap(),
        Some(longer),
    );
    let other_storage = tempfile::tempdir().unwrap();
    let mut separate_config = config.clone();
    separate_config.rate_limit_recovery_dir = Some(other_storage.path().to_path_buf());
    let separate = DeepSeekClient::new(&separate_config).unwrap();
    assert!(!Arc::ptr_eq(&first.shared_quota, &separate.shared_quota));
    assert!(separate.shared_quota.remaining().is_none());
    drop(separate);
    drop(first);
    drop(rotated);
    forget_quota_process_state_for_restart(&key);
    let restarted = DeepSeekClient::new(&config).unwrap();
    assert!(
        restarted
            .provider_quota_pause_remaining()
            .await
            .unwrap()
            .unwrap()
            > Duration::from_secs(7195)
    );

    let _account = crate::test_support::EnvVarGuard::set("OPENAI_CODEX_ACCOUNT_ID", &account);
    let override_token =
        crate::test_support::EnvVarGuard::set("OPENAI_CODEX_ACCESS_TOKEN", "env-token");
    let environment = DeepSeekClient::new(&config).unwrap();
    assert_ne!(environment.shared_quota.key, key);
    assert!(!environment.shared_quota.account_scoped);
    drop(override_token);
    write_credentials(
        &crate::test_support::future_test_jwt("other"),
        &uuid::Uuid::new_v4().to_string(),
    );
    let other_account = DeepSeekClient::new(&config).unwrap();
    assert_ne!(other_account.shared_quota.key, key);
    assert!(other_account.shared_quota.remaining().is_none());

    // Keep the authenticated OAuth route and change one configuration input
    // at a time. The stream-output witness is narrower than ordinary replay.
    let mut headers_config = config.clone();
    headers_config.http_headers = Some(HashMap::from([(
        "x-fixture-header".to_owned(),
        "fixture".to_owned(),
    )]));
    let custom_headers = DeepSeekClient::new(&headers_config).unwrap();
    assert!(custom_headers.reasoning_scope.is_some());
    assert!(!custom_headers.allows_codex_stream_output(&official, true, true));

    let mut policy_config = config.clone();
    policy_config.model_http_policy = Some(Arc::new(ScopeGateNoPolicy));
    let host_policy = DeepSeekClient::new(&policy_config).unwrap();
    assert!(!host_policy.allows_codex_stream_output(&official, true, true));

    let cert = rcgen::generate_simple_self_signed(vec!["other.invalid".into()]).unwrap();
    // Native root loading on Linux rejects an empty SSL_CERT_DIR.
    let ca_dir = directory.path().join("roots");
    std::fs::create_dir(&ca_dir).unwrap();
    let cert_path = ca_dir.join("fixture-ca.pem");
    std::fs::write(&cert_path, cert.cert.pem()).unwrap();
    {
        let _roots = crate::test_support::EnvVarGuard::set("SSL_CERT_DIR", &ca_dir);
        let custom_dir = DeepSeekClient::new(&config).unwrap();
        assert!(custom_dir.reasoning_scope.is_some());
        assert!(!custom_dir.allows_codex_stream_output(&official, true, true));
    }

    let _roots = crate::test_support::EnvVarGuard::set("SSL_CERT_FILE", &cert_path);
    let custom_ca = DeepSeekClient::new(&config).unwrap();
    assert!(custom_ca.reasoning_scope.is_some());
    assert!(!custom_ca.allows_codex_stream_output(&official, true, true));
}

// A migrated account receipt is the authoritative deadline copy; the legacy
// receipt is a spent migration source that nothing deletes.
#[test]
fn forkguard_rate_limit_corrupt_legacy_receipt_yields_to_live_account_deadline() {
    let directory = tempfile::tempdir().unwrap();
    let key = format!("account-{}", uuid::Uuid::new_v4().simple());
    let legacy = format!("legacy-{}", uuid::Uuid::new_v4().simple());
    let key_receipt = directory.path().join(format!("{key}.json"));
    let legacy_receipt = directory.path().join(format!("{legacy}.json"));
    let deadline = chrono::Utc::now() + chrono::Duration::hours(1);
    std::fs::write(&key_receipt, serde_json::to_vec(&deadline).unwrap()).unwrap();
    std::fs::write(&legacy_receipt, b"damaged legacy fixture").unwrap();
    // Dispatch and the pre-refresh migration must not wedge on the spent
    // legacy file while the account receipt holds an active deadline.
    assert_eq!(
        reconcile_codex_recovery_deadline(directory.path(), &key, Some(&legacy), None).unwrap(),
        Some(deadline),
    );
    assert_eq!(
        std::fs::read(&legacy_receipt).unwrap(),
        b"damaged legacy fixture"
    );
    // Without an active account deadline the corrupt legacy receipt still
    // fails loudly so storage repair stays actionable.
    let expired = chrono::Utc::now() - chrono::Duration::hours(1);
    std::fs::write(&key_receipt, serde_json::to_vec(&expired).unwrap()).unwrap();
    assert!(
        reconcile_codex_recovery_deadline(directory.path(), &key, Some(&legacy), None).is_err()
    );
    std::fs::remove_file(&key_receipt).unwrap();
    assert!(
        reconcile_codex_recovery_deadline(directory.path(), &key, Some(&legacy), None).is_err()
    );
}

#[derive(Debug)]
struct ScopeGateNoPolicy;

impl crate::config::ModelHttpPolicy for ScopeGateNoPolicy {
    fn configure(
        &self,
        builder: reqwest::ClientBuilder,
        _base_url: &str,
    ) -> anyhow::Result<reqwest::ClientBuilder> {
        Ok(builder)
    }
}

// The pre-refresh migration only runs for an owned, official-issuer,
// header-representable bearer without a host HTTP policy. Every other gate
// keeps the saved files untouched at the refresh boundary.
#[allow(clippy::await_holding_lock)]
#[tokio::test(flavor = "current_thread")]
async fn forkguard_rate_limit_pre_refresh_migration_respects_scope_gates() {
    let _env = crate::test_support::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let _home = crate::test_support::EnvVarGuard::set(
        "CODEWHALE_HOME",
        home.path().canonicalize().unwrap(),
    );
    let _access = crate::test_support::EnvVarGuard::remove("OPENAI_CODEX_ACCESS_TOKEN");
    let _legacy_access = crate::test_support::EnvVarGuard::remove("CODEX_ACCESS_TOKEN");
    let storage = home.path().join("rate-limit-recovery");
    std::fs::create_dir(&storage).unwrap();
    let endpoint = crate::config::DEFAULT_OPENAI_CODEX_BASE_URL;
    let official_issuer = crate::oauth::CHATGPT_OAUTH_ISSUER;
    let client_id = crate::oauth::CHATGPT_OAUTH_CLIENT_ID;
    let deadline = chrono::Utc::now() + chrono::Duration::hours(1);

    for (label, issuer, http_policy, old_token) in [
        (
            "alternate issuer",
            "https://issuer.example.invalid/oauth",
            false,
            "old-access-fixture",
        ),
        (
            "model http policy",
            official_issuer,
            true,
            "old-access-fixture",
        ),
        (
            "unusable bearer",
            official_issuer,
            false,
            "old\naccess-fixture",
        ),
    ] {
        let account = uuid::Uuid::new_v4().simple().to_string();
        let generation = format!("chatgpt-auth-{account}.json");
        let mut config = Config {
            provider: Some(ApiProvider::OpenaiCodex.as_str().to_owned()),
            rate_limit_recovery_dir: Some(storage.clone()),
            ..Config::default()
        };
        if http_policy {
            config.model_http_policy = Some(std::sync::Arc::new(ScopeGateNoPolicy));
        }
        config.mark_codewhale_owned_chatgpt_oauth(generation.clone());
        config
            .provider_config_for_mut(ApiProvider::OpenaiCodex)
            .base_url = Some(endpoint.to_owned());
        let scope = format!("{issuer}::{client_id}");
        let stale = json!({(&scope): {
            "access_token": old_token,
            "refresh_token": "old-refresh-fixture",
            "expires_at": "2000-01-01T00:00:00Z",
            "account_id": account,
            "oidc_issuer": issuer,
            "oidc_client_id": client_id,
        }});
        codewhale_config::with_xai_oauth_lifecycle_lock(|store| {
            store.write(&generation, &serde_json::to_vec(&stale)?, false)
        })
        .unwrap();

        // A live legacy deadline exists for the variants that can still
        // locate their bearer; an unusable bearer never had a dispatch scope.
        let legacy_receipt = if old_token.contains('\n') {
            None
        } else {
            let headers = build_default_headers(
                old_token,
                &config.http_headers(),
                ApiProvider::OpenaiCodex,
                endpoint,
                WireFormat::Responses,
                false,
            )
            .unwrap();
            // The migration source is the legacy credential key (`.1`); the
            // account key (`.0`) must stay absent until a gate allows the copy.
            let (_, legacy_key) =
                recovery_scope_keys(endpoint, &headers, Some(&account), true).unwrap();
            let legacy_receipt = storage.join(format!("{}.json", legacy_key.unwrap()));
            std::fs::write(&legacy_receipt, serde_json::to_vec(&deadline).unwrap()).unwrap();
            Some(legacy_receipt)
        };
        let before_files: std::collections::BTreeSet<std::path::PathBuf> =
            std::fs::read_dir(&storage)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .collect();
        let fixture_label = label.to_owned();
        let fixture_storage = storage.clone();
        let new_token = "refreshed-access-fixture";
        let client = crate::oauth::with_test_oauth_form(
            move |url, form| {
                assert_eq!(url, format!("{issuer}/oauth/token"));
                assert!(form.contains(&("grant_type", "refresh_token")));
                assert!(form.contains(&("refresh_token", "old-refresh-fixture")));
                let now_files: std::collections::BTreeSet<std::path::PathBuf> =
                    std::fs::read_dir(&fixture_storage)
                        .unwrap()
                        .map(|entry| entry.unwrap().path())
                        .collect();
                assert_eq!(
                    now_files, before_files,
                    "{fixture_label}: pre-refresh migration ran despite its scope gate"
                );
                Ok((200, json!({"access_token":new_token,"refresh_token":"next-refresh-fixture","expires_in":3600}).to_string()))
            },
            || DeepSeekClient::new(&config),
        )
        .unwrap();

        assert_eq!(
            client.api_key, new_token,
            "{label}: client did not use the refreshed fixture bearer"
        );
        if let Some(legacy_receipt) = legacy_receipt {
            // The gate keeps the credential-bound scope: no continuity across
            // the rotation and the legacy file stays exactly as written.
            assert!(!client.shared_quota.account_scoped, "{label}");
            assert_eq!(
                std::fs::read(&legacy_receipt).unwrap(),
                serde_json::to_vec(&deadline).unwrap()
            );
        } else {
            // The unusable bearer still rotates into an account scope for the
            // refreshed bearer; its lost legacy scope is disclosed upstream.
            assert!(client.shared_quota.account_scoped, "{label}");
        }
        assert_eq!(
            client.provider_quota_pause_remaining().await.unwrap(),
            None,
            "{label}: gated migration must not restore the legacy deadline"
        );
    }
}

// Credential environment is process-wide; keep this fixture on one runtime.
#[allow(clippy::await_holding_lock)]
#[tokio::test(flavor = "current_thread")]
async fn forkguard_recovery_locator_matches_writer_without_changing_saved_state() {
    let _env = crate::test_support::lock_test_env();
    let _ambient_source = crate::test_support::EnvVarGuard::set(
        codewhale_config::LEGACY_CLI_API_KEY_SOURCE_ENV,
        "cli",
    );
    let _ambient_key = crate::test_support::EnvVarGuard::set(
        codewhale_config::CLI_API_KEY_ENV,
        "fixture-ambient-cli",
    );
    let _source =
        crate::test_support::EnvVarGuard::remove(codewhale_config::CLI_API_KEY_SOURCE_ENV);
    let _legacy_source =
        crate::test_support::EnvVarGuard::remove(codewhale_config::LEGACY_CLI_API_KEY_SOURCE_ENV);
    let _cli_key = crate::test_support::EnvVarGuard::remove(codewhale_config::CLI_API_KEY_ENV);
    let directory = tempfile::tempdir().unwrap();
    let config = Config {
        provider: Some("custom".into()),
        api_key: Some(format!("locator-account-a-{}", uuid::Uuid::new_v4())),
        base_url: Some("https://locator.example.invalid/v1".into()),
        rate_limit_recovery_dir: Some(directory.path().to_owned()),
        http_headers: Some(HashMap::from([(
            "X-Project-Token".into(),
            "locator-header-canary".into(),
        )])),
        ..Default::default()
    };
    let mut other_config = config.clone();
    other_config.api_key = Some(format!("locator-account-b-{}", uuid::Uuid::new_v4()));
    let first = DeepSeekClient::new(&config).unwrap();
    let second = DeepSeekClient::new(&other_config).unwrap();
    assert_ne!(first.shared_quota.key, second.shared_quota.key);
    for client in [&first, &second] {
        client.shared_quota.pause(Duration::from_secs(3600));
        client.shared_quota.persist().await.unwrap();
    }
    let first_path = directory
        .path()
        .join(format!("{}.json", first.shared_quota.key));
    let second_path = directory
        .path()
        .join(format!("{}.json", second.shared_quota.key));
    // Corrupt only a real writer's receipt; locating it must not read/relearn it.
    std::fs::write(&first_path, b"damaged deadline fixture").unwrap();
    assert!(first.shared_quota.initialize().await.is_err());
    let first_bytes = std::fs::read(&first_path).unwrap();
    let second_bytes = std::fs::read(&second_path).unwrap();
    let first_touch = *first.shared_quota.last_used.lock().unwrap();
    let second_touch = *second.shared_quota.last_used.lock().unwrap();
    let second_deadline = *second.shared_quota.pause.lock().unwrap();
    assert_eq!(recovery_receipt_location(&config).unwrap().0, first_path);
    assert_eq!(
        recovery_receipt_location(&other_config).unwrap().0,
        second_path
    );
    assert_eq!(std::fs::read(&first_path).unwrap(), first_bytes);
    assert_eq!(std::fs::read(&second_path).unwrap(), second_bytes);
    assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 2);
    assert_eq!(*first.shared_quota.last_used.lock().unwrap(), first_touch);
    assert_eq!(*second.shared_quota.last_used.lock().unwrap(), second_touch);
    assert_eq!(*second.shared_quota.pause.lock().unwrap(), second_deadline);

    let _token = crate::test_support::EnvVarGuard::set(
        "OPENAI_CODEX_ACCESS_TOKEN",
        "locator-codex-token-canary",
    );
    let codex = Config {
        provider: Some("openai-codex".into()),
        ..config
    };
    let _account =
        crate::test_support::EnvVarGuard::set("OPENAI_CODEX_ACCOUNT_ID", "locator-codex-account-a");
    let account_a = DeepSeekClient::new(&codex).unwrap();
    let (path_a, legacy_a) = recovery_receipt_location(&codex).unwrap();
    assert_eq!(legacy_a, None);
    assert_eq!(
        path_a.file_stem().unwrap().to_str().unwrap(),
        account_a.shared_quota.key
    );
    let _account_b =
        crate::test_support::EnvVarGuard::set("OPENAI_CODEX_ACCOUNT_ID", "locator-codex-account-b");
    let account_b = DeepSeekClient::new(&codex).unwrap();
    let (path_b, legacy_b) = recovery_receipt_location(&codex).unwrap();
    assert_eq!(legacy_b, None);
    assert_eq!(
        path_b.file_stem().unwrap().to_str().unwrap(),
        account_b.shared_quota.key
    );
    assert_ne!(path_a, path_b);
    assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 2);
}

fn native_auth_fixture_client(provider: &str, url: &str, key: &str) -> DeepSeekClient {
    let route = crate::config::ProviderConfig {
        api_key: Some(key.into()),
        base_url: Some(url.into()),
        ..Default::default()
    };
    DeepSeekClient::new(&Config {
        provider: Some(provider.into()),
        api_key: Some(key.into()),
        base_url: Some(url.into()),
        providers: Some(crate::config::ProvidersConfig {
            minimax: route.clone(),
            minimax_anthropic: route,
            ..Default::default()
        }),
        ..Default::default()
    })
    .unwrap()
}

async fn native_auth_public_call(
    client: &DeepSeekClient,
    isolated: bool,
) -> Result<MessageResponse> {
    let request = translation_message_request(
        "owned auth fixture",
        client.default_model.clone(),
        "English",
        64,
    );
    if isolated {
        client.create_message_without_response_cache(request).await
    } else {
        client.create_message(request).await
    }
}

// Config and dispatch must see the same private home and credential-source state.
#[allow(clippy::await_holding_lock)]
#[tokio::test(flavor = "current_thread")]
async fn forkguard_rate_limit_native_auth_is_terminal_in_both_senders() {
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};

    let _env = crate::test_support::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let _home = crate::test_support::EnvVarGuard::set("CODEWHALE_HOME", home.path());
    let _backend = crate::test_support::EnvVarGuard::remove("CODEWHALE_SECRET_BACKEND");
    let _cli_key = crate::test_support::EnvVarGuard::remove("CODEWHALE_CLI_API_KEY");
    let _cli_source = crate::test_support::EnvVarGuard::remove("CODEWHALE_CLI_API_KEY_SOURCE");
    let _legacy_source = crate::test_support::EnvVarGuard::remove("DEEPSEEK_API_KEY_SOURCE");
    let _local_rate = crate::test_support::EnvVarGuard::set("CODEWHALE_RATE_LIMIT_RPS", "0");
    let mut cases = Vec::new();
    for isolated in [false, true] {
        for code in [1004, 2049] {
            cases.push(("minimax", isolated, serde_json::json!(code)));
            cases.push(("minimax", isolated, serde_json::json!(code.to_string())));
        }
    }
    cases.push(("mini_max", false, serde_json::json!(1004)));
    cases.push(("mini_max_anthropic", true, serde_json::json!("2049")));
    for (provider, isolated, code) in cases {
        let server = MockServer::start().await;
        let secret = format!("owned-auth-{}", uuid::Uuid::new_v4());
        let client = native_auth_fixture_client(provider, &server.uri(), &secret);
        assert!(
            client.retry.enabled,
            "the regression must keep automatic retries enabled"
        );
        let escaped = secret
            .chars()
            .map(|ch| format!("\\u{:04x}", u32::from(ch)))
            .collect::<String>();
        let mut refusal = serde_json::json!({
            "base_resp": {"status_code": code, "status_msg": format!("opaque {secret}")},
            "retry_after": 7200,
        })
        .to_string();
        if code.is_string() {
            refusal = refusal.replace(&secret, &escaped);
        }
        let zero = if code.is_string() {
            serde_json::json!("0")
        } else {
            serde_json::json!(0)
        };
        let success = if client.wire_format == WireFormat::AnthropicMessages {
            serde_json::json!({"id":"owned-success","type":"message","role":"assistant","model":client.default_model,
                "content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn","usage":{"input_tokens":1,"output_tokens":1},
                "base_resp":{"status_code":zero}})
        } else {
            serde_json::json!({"id":"owned-success","object":"chat.completion","model":client.default_model,
                "choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],
                "usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2},"base_resp":{"status_code":zero}})
        };
        let sends = Arc::new(AtomicUsize::new(0));
        let seen = sends.clone();
        Mock::given(method("POST"))
            .respond_with(move |_: &Request| {
                if seen.fetch_add(1, Ordering::SeqCst) == 0 {
                    ResponseTemplate::new(200)
                        .insert_header("Retry-After", "7200")
                        .set_body_raw(refusal.clone(), "application/json")
                } else {
                    ResponseTemplate::new(200).set_body_json(success.clone())
                }
            })
            .expect(2)
            .mount(&server)
            .await;
        let error = tokio::time::timeout(
            Duration::from_secs(5),
            native_auth_public_call(&client, isolated),
        )
        .await
        .expect("native auth must terminate without waiting for Retry-After")
        .unwrap_err();
        let typed = error
            .downcast_ref::<LlmError>()
            .expect("preserve typed authentication error");
        assert!(
            matches!(typed, LlmError::AuthenticationError(_)),
            "{provider}/{isolated}/{code}: {typed:?}"
        );
        assert!(!typed.is_retryable());
        assert_eq!(typed.suggested_retry_delay(), None);
        let diagnostic = format!("{error:#?}");
        assert!(!diagnostic.contains(&secret) && !diagnostic.contains(&escaped));
        assert_eq!(
            server.received_requests().await.unwrap().len(),
            1,
            "no extra POST or health probe for a fresh client"
        );
        assert!(
            client.shared_quota.remaining().is_none(),
            "HTTP200 authentication must not create quota backoff"
        );
        tokio::time::timeout(
            Duration::from_secs(5),
            native_auth_public_call(&client, isolated),
        )
        .await
        .expect("the same client must admit its next call")
        .expect("next valid call succeeds");
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
        assert!(client.shared_quota.remaining().is_none());
    }
}

#[allow(clippy::await_holding_lock)]
#[tokio::test(flavor = "current_thread")]
async fn forkguard_rate_limit_native_auth_keeps_provider_and_429_boundaries() {
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let _env = crate::test_support::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let _home = crate::test_support::EnvVarGuard::set("CODEWHALE_HOME", home.path());
    let _backend = crate::test_support::EnvVarGuard::remove("CODEWHALE_SECRET_BACKEND");
    let _cli_key = crate::test_support::EnvVarGuard::remove("CODEWHALE_CLI_API_KEY");
    let _cli_source = crate::test_support::EnvVarGuard::remove("CODEWHALE_CLI_API_KEY_SOURCE");
    let _legacy_source = crate::test_support::EnvVarGuard::remove("DEEPSEEK_API_KEY_SOURCE");
    let _local_rate = crate::test_support::EnvVarGuard::set("CODEWHALE_RATE_LIMIT_RPS", "0");
    for isolated in [false, true] {
        for (provider, status) in [("custom", 200), ("custom", 400), ("minimax", 429)] {
            let server = MockServer::start().await;
            let raw = r#"{"base_resp":{"status_code":1004,"status_msg":"opaque fixture"}}"#;
            Mock::given(method("POST"))
                .respond_with(
                    ResponseTemplate::new(status)
                        .insert_header("Retry-After", "7200")
                        .set_body_raw(raw, "application/json"),
                )
                .expect(1)
                .mount(&server)
                .await;
            let key = format!("owned-boundary-{}", uuid::Uuid::new_v4());
            let mut client = native_auth_fixture_client(provider, &server.uri(), &key);
            client.isolated_request_state = isolated;
            let operation = client.for_operation(uuid::Uuid::new_v4());
            let url = server.uri();
            let body = serde_json::json!({"fixture":true});
            let result = tokio::time::timeout(
                Duration::from_secs(5),
                operation.send_json_with_retry(&url, &body),
            )
            .await
            .expect("boundary responses must terminate without retrying");
            if status == 200 {
                assert_eq!(result.unwrap().text().await.unwrap(), raw);
                assert!(client.shared_quota.remaining().is_none());
            } else {
                let error = result.unwrap_err();
                let typed = error.downcast_ref::<LlmError>().unwrap();
                if status == 429 {
                    assert!(matches!(typed, LlmError::AuthenticationError(_)));
                    if isolated {
                        assert!(client.shared_quota.remaining().is_none());
                    } else {
                        assert!(
                            client.shared_quota.remaining().unwrap() > Duration::from_secs(7190),
                            "retain the existing explicit HTTP429 minimum"
                        );
                    }
                } else {
                    assert!(matches!(
                        typed,
                        LlmError::InvalidRequest { status: 400, .. }
                    ));
                }
            }
            assert_eq!(server.received_requests().await.unwrap().len(), 1);
        }
    }
}

#[tokio::test]
async fn forkguard_rate_limit_native_and_raw_errors_reach_both_senders() {
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};
    for isolated in [false, true] {
        for escaped in [false, true] {
            for (status, raw, expected) in [
                (
                    200,
                    r#"{"base_resp":{"status_code":2045,"status_msg":"weekly plan quota exhausted fixture-config-secret"},"retry_after":7200}"#,
                    "window",
                ),
                (
                    429,
                    r#"{"base_resp":{"status_code":1002,"status_msg":"retry in 7200s fixture-config-secret"}}"#,
                    "window",
                ),
                (
                    429,
                    r#"{"error":{"message":"opaque fixture-config-secret"},"detail":"Billing quota has been exhausted"}"#,
                    "billing",
                ),
            ] {
                let server = MockServer::start().await;
                let secret = format!("fixture-secret-{}", uuid::Uuid::new_v4());
                let echoed = if escaped {
                    secret
                        .chars()
                        .map(|ch| format!("\\u{:04x}", u32::from(ch)))
                        .collect::<String>()
                } else {
                    secret.clone()
                };
                let raw = raw.replace("fixture-config-secret", &echoed);
                Mock::given(method("POST"))
                    .respond_with(
                        ResponseTemplate::new(status).set_body_raw(raw, "application/json"),
                    )
                    .expect(1)
                    .mount(&server)
                    .await;
                let mut client = DeepSeekClient::new(&Config {
                    provider: Some("minimax".into()),
                    providers: Some(crate::config::ProvidersConfig {
                        minimax: crate::config::ProviderConfig {
                            api_key: Some(secret.clone()),
                            base_url: Some(server.uri()),
                            ..Default::default()
                        },
                        ..Default::default()
                    }),
                    ..Default::default()
                })
                .unwrap();
                client.isolated_request_state = isolated;
                let error = client
                    .for_operation(uuid::Uuid::new_v4())
                    .send_json_with_retry(&server.uri(), &serde_json::json!({"fixture":true}))
                    .await
                    .unwrap_err();
                let typed = error.downcast_ref::<LlmError>().unwrap();
                assert!(!error.to_string().contains(&secret));
                assert!(!error.to_string().contains(&echoed));
                let diagnostic = if expected == "billing" {
                    "opaque"
                } else if status == 200 {
                    "weekly plan quota"
                } else {
                    "retry in 7200s"
                };
                assert!(error.to_string().contains(diagnostic));
                if expected == "window" {
                    assert!(
                        matches!(typed, LlmError::QuotaWindow { retry_after: Some(delay), .. } if *delay == Duration::from_secs(7200))
                    );
                    if !isolated {
                        assert!(
                            client.shared_quota.remaining().unwrap() > Duration::from_secs(7190)
                        );
                    }
                } else {
                    assert!(matches!(typed, LlmError::QuotaExhausted(_)));
                }
                assert_eq!(server.received_requests().await.unwrap().len(), 1);
            }
        }
    }
}

#[tokio::test(start_paused = true)]
async fn forkguard_rate_limit_local_tokens_consume_active_budget() {
    let client = DeepSeekClient::new(&Config {
        provider: Some("custom".into()),
        api_key: Some(uuid::Uuid::new_v4().to_string()),
        base_url: Some("https://fixture.example.test/v1".into()),
        ..Default::default()
    })
    .unwrap();
    *client.rate_limiter.lock().await = TokenBucket {
        enabled: true,
        capacity: 1.0,
        tokens: 0.0,
        refill_per_sec: 0.0001,
        normal_refill_per_sec: 0.0001,
        last_refill: Instant::now(),
    };
    assert!(
        crate::llm_client::rate_limit::active_timeout_total(
            Duration::from_secs(2),
            client.wait_for_rate_limit(),
        )
        .await
        .is_err()
    );
}

#[tokio::test]
async fn forkguard_rate_limit_unknown_quota_sender_and_billing_boundary() {
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};
    for (provider, message, expected_wires) in [
        ("custom", "TPM exceeded", 2),
        ("custom", "Credit balance exhausted", 1),
        ("openai", "TPM exceeded", 1),
    ] {
        let server = MockServer::start().await;
        let count = Arc::new(AtomicUsize::new(0));
        let seen = count.clone();
        let first_wire = Arc::new(std::sync::Mutex::new(None));
        let first = first_wire.clone();
        Mock::given(method("POST"))
            .respond_with(move |_: &Request| {
                if seen.fetch_add(1, Ordering::SeqCst) == 0 {
                    *first.lock().unwrap() = Some(Instant::now());
                    ResponseTemplate::new(429).insert_header("retry-after", "1")
                        .set_body_json(serde_json::json!({"error":{"type":"insufficient_quota","message":message}}))
                } else {
                    assert!(first.lock().unwrap().unwrap().elapsed() >= Duration::from_secs(1));
                    ResponseTemplate::new(200).set_body_string("ok")
                }
            })
            .mount(&server).await;
        let mut client = DeepSeekClient::new(&Config {
            provider: Some(provider.into()),
            api_key: Some(uuid::Uuid::new_v4().to_string()),
            base_url: Some(server.uri()),
            providers: Some(crate::config::ProvidersConfig {
                openai: crate::config::ProviderConfig {
                    api_key: Some(uuid::Uuid::new_v4().to_string()),
                    base_url: Some(server.uri()),
                    ..Default::default()
                },
                ..Default::default()
            }),
            ..Default::default()
        })
        .unwrap();
        client.retry.rate_limit.initial_delay_secs = 1;
        client.retry.rate_limit.max_delay_secs = 1;
        let result = client
            .for_operation(uuid::Uuid::new_v4())
            .send_json_with_retry(&server.uri(), &serde_json::json!({"fixture":true}))
            .await;
        assert_eq!(count.load(Ordering::SeqCst), expected_wires);
        if expected_wires == 2 {
            assert_eq!(result.unwrap().text().await.unwrap(), "ok");
        } else {
            assert!(matches!(
                result.unwrap_err().downcast_ref::<LlmError>(),
                Some(LlmError::QuotaExhausted(_))
            ));
        }
    }
}

#[test]
fn forkguard_rate_limit_identity_uses_effective_accounts_and_normalized_headers() {
    let _env = crate::test_support::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let _home = crate::test_support::EnvVarGuard::set("CODEWHALE_HOME", home.path());
    let token = crate::test_support::future_test_jwt(&uuid::Uuid::new_v4().to_string());
    let _token = crate::test_support::EnvVarGuard::set("OPENAI_CODEX_ACCESS_TOKEN", token);
    let _account = crate::test_support::EnvVarGuard::set("OPENAI_CODEX_ACCOUNT_ID", "account-a");
    let config = Config {
        provider: Some("openai-codex".into()),
        base_url: Some("https://relay.example.test/v1".into()),
        ..Default::default()
    };
    let first = DeepSeekClient::new(&config).unwrap();
    let _second_account =
        crate::test_support::EnvVarGuard::set("OPENAI_CODEX_ACCOUNT_ID", "account-b");
    let second = DeepSeekClient::new(&config).unwrap();
    assert_ne!(first.shared_quota.key, second.shared_quota.key);
    first.shared_quota.pause(Duration::from_secs(3600));
    assert!(second.shared_quota.remaining().is_none());

    let mut upper = config.clone();
    upper.http_headers = Some(HashMap::from([
        (" OpenAI-Project ".into(), " project-fixture ".into()),
        ("Authorization".into(), "ignored-auth-a".into()),
        ("X-Request-Id".into(), "trace-a".into()),
    ]));
    let mut lower = config;
    lower.http_headers = Some(HashMap::from([
        ("openai-project".into(), "project-fixture".into()),
        ("Authorization".into(), "ignored-auth-b".into()),
        ("X-Request-Id".into(), "trace-b".into()),
    ]));
    let upper = DeepSeekClient::new(&upper).unwrap();
    let lower = DeepSeekClient::new(&lower).unwrap();
    assert!(Arc::ptr_eq(&upper.shared_quota, &lower.shared_quota));
    upper.shared_quota.pause(Duration::from_secs(10));
    assert!(lower.shared_quota.remaining().is_some());
}

#[tokio::test]
async fn forkguard_rate_limit_restores_default_capacity_and_durable_deadlines() {
    let directory = tempfile::tempdir().unwrap();
    let key = uuid::Uuid::new_v4().to_string();
    let quota = shared_quota(
        key.clone(),
        Some(16),
        Some(directory.path().to_owned()),
        false,
    )
    .unwrap();
    quota.initialize().await.unwrap();
    quota.refused().await;
    assert_eq!(quota.concurrency.as_ref().unwrap().gate.capacity(), 8);
    for _ in 0..24 {
        quota.recovered().await;
    }
    assert_eq!(quota.concurrency.as_ref().unwrap().gate.capacity(), 16);
    quota.limiter.lock().await.enabled = false;
    quota.refused().await;
    for _ in 0..24 {
        quota.recovered().await;
    }
    assert_eq!(quota.concurrency.as_ref().unwrap().gate.capacity(), 16);

    quota.pause(Duration::from_secs(1000));
    quota.persist().await.unwrap();
    quota.pause(Duration::from_secs(3600));
    quota.persist().await.unwrap();
    drop(quota);
    forget_quota_process_state_for_restart(&key);
    let restored = shared_quota(
        key.clone(),
        Some(16),
        Some(directory.path().to_owned()),
        false,
    )
    .unwrap();
    restored.initialize().await.unwrap();
    assert!(restored.remaining().unwrap() > Duration::from_secs(3595));
    drop(restored);
    forget_quota_process_state_for_restart(&key);
    tokio::fs::write(
        directory.path().join(format!("{key}.json")),
        b"corrupt fixture",
    )
    .await
    .unwrap();
    let corrupt = shared_quota(
        key.clone(),
        Some(16),
        Some(directory.path().to_owned()),
        false,
    )
    .unwrap();
    assert!(corrupt.initialize().await.is_err());
    // Repairing the receipt permits the next manual call; a failed load is not cached forever.
    tokio::fs::write(
        directory.path().join(format!("{key}.json")),
        serde_json::to_vec(&(chrono::Utc::now() - chrono::Duration::seconds(1))).unwrap(),
    )
    .await
    .unwrap();
    corrupt.initialize().await.unwrap();
    assert!(corrupt.remaining().is_none());
    let blocked_directory = tempfile::NamedTempFile::new().unwrap();
    let blocked = shared_quota(
        uuid::Uuid::new_v4().to_string(),
        Some(1),
        Some(blocked_directory.path().to_owned()),
        false,
    )
    .unwrap();
    blocked.pause(Duration::from_secs(3600));
    assert!(blocked.persist().await.is_err());
    assert!(blocked.remaining().unwrap() > Duration::from_secs(3595));
}

#[tokio::test]
async fn forkguard_rate_limit_keeps_extreme_deadline_across_storage_reload() {
    let directory = tempfile::tempdir().unwrap();
    let key = uuid::Uuid::new_v4().to_string();
    let quota = shared_quota(key.clone(), None, Some(directory.path().to_owned()), false).unwrap();
    quota.initialize().await.unwrap();
    quota.pause(Duration::from_secs(u64::MAX));
    quota.persist().await.unwrap();
    let saved: chrono::DateTime<chrono::Utc> = serde_json::from_slice(
        &tokio::fs::read(directory.path().join(format!("{key}.json")))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(saved, chrono::DateTime::<chrono::Utc>::MAX_UTC);
    drop(quota);
    forget_quota_process_state_for_restart(&key);

    let restored =
        shared_quota(key.clone(), None, Some(directory.path().to_owned()), false).unwrap();
    restored.initialize().await.unwrap();
    let restored_deadline = *restored.pause.lock().unwrap();
    let near_maximum = chrono::DateTime::<chrono::Utc>::MAX_UTC - chrono::Duration::seconds(5);
    assert!(
        restored_deadline.is_some_and(|deadline| deadline >= near_maximum),
        "restored extreme minimum must remain within five seconds of MAX_UTC"
    );
    assert!(restored.remaining().unwrap() > Duration::from_secs(86400));
    drop(restored);
    forget_quota_process_state_for_restart(&key);
}

async fn hold_http_response(
    reply: &'static [u8],
) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let attempts = Arc::new(AtomicUsize::new(0));
    let observed = attempts.clone();
    let fixture = tokio::spawn(async move {
        let mut connections = tokio::task::JoinSet::new();
        while let Ok((mut socket, _)) = listener.accept().await {
            let observed = observed.clone();
            connections.spawn(async move {
                let mut request = [0; 4096];
                if socket.read(&mut request).await.unwrap_or(0) == 0 {
                    return;
                }
                observed.fetch_add(1, Ordering::Relaxed);
                let _ = socket.write_all(reply).await;
                std::future::pending::<()>().await;
                drop(socket);
            });
        }
    });
    (url, attempts, fixture)
}

#[tokio::test]
async fn forkguard_rate_limit_stalled_error_body_preserves_the_retry_after() {
    use super::stream_entry::{
        StreamHttpPolicy, StreamOpenRequest, client_for_policy, open_sse_response,
    };

    let (url, attempts, fixture) = hold_http_response(
        b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 7200\r\nContent-Length: 128\r\n\r\n",
    )
    .await;
    let state = tempfile::tempdir().unwrap();
    let mut client = DeepSeekClient::new(&Config {
        api_key: Some(format!("owned-fixture-{}", uuid::Uuid::new_v4())),
        base_url: Some(url.clone()),
        ..Default::default()
    })
    .unwrap();
    client.shared_quota = shared_quota(
        uuid::Uuid::new_v4().to_string(),
        None,
        Some(state.path().to_owned()),
        false,
    )
    .unwrap();
    client.retry.rate_limit.recovery_budget_secs = 1;
    client.stream_idle_timeout = Duration::from_secs(3);
    let open = StreamOpenRequest {
        policy: StreamHttpPolicy::DualWithH1Fallback,
        open_timeout: Duration::from_secs(1),
        idle_timeout: client.stream_idle_timeout,
    };
    let body = serde_json::json!({"fixture": true});
    let open_stream = |policy| {
        let transport =
            client_for_policy(&client.http_client, client.http1_fallback_client(), policy);
        client.open_stream_json_with_retry(transport, &url, &body, policy)
    };
    let persisted = state
        .path()
        .join(format!("{}.json", client.shared_quota.key));
    let peer = async {
        tokio::time::timeout(Duration::from_millis(700), async {
            while !persisted.is_file() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            open_stream(StreamHttpPolicy::DualWithH1Fallback).await
        })
        .await
    };
    let (result, peer_result) = tokio::join!(
        tokio::time::timeout(
            Duration::from_secs(2),
            open_sse_response(&open, open_stream)
        ),
        peer,
    );
    fixture.abort();

    let error = result.expect("known status must finish").unwrap_err();
    assert!(
        matches!(error.downcast_ref::<LlmError>(), Some(LlmError::QuotaWindow { retry_after: Some(delay), .. }) if *delay == Duration::from_secs(7200))
    );
    let peer_error = peer_result
        .expect("persist and share the header minimum before reading the stalled body")
        .unwrap_err();
    assert!(
        matches!(peer_error.downcast_ref::<LlmError>(), Some(LlmError::QuotaWindow { retry_after: Some(delay), .. }) if *delay > Duration::from_secs(7195))
    );
    assert_eq!(attempts.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn forkguard_rate_limit_incomplete_native_success_body_never_reopens() {
    use super::stream_entry::{
        StreamHttpPolicy, StreamOpenRequest, client_for_policy, open_sse_response,
    };
    let (url, attempts, fixture) = hold_http_response(
        b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 128\r\n\r\n{",
    )
    .await;
    let mut client = DeepSeekClient::new(&Config {
        provider: Some("minimax".into()),
        providers: Some(crate::config::ProvidersConfig {
            minimax: crate::config::ProviderConfig {
                api_key: Some(format!("owned-fixture-{}", uuid::Uuid::new_v4())),
                base_url: Some(url.clone()),
                ..Default::default()
            },
            ..Default::default()
        }),
        ..Default::default()
    })
    .unwrap();
    client.stream_idle_timeout = Duration::from_millis(600);
    let open = StreamOpenRequest {
        policy: StreamHttpPolicy::DualWithH1Fallback,
        open_timeout: Duration::from_millis(350),
        idle_timeout: client.stream_idle_timeout,
    };
    let body = serde_json::json!({"fixture": true});
    let result = tokio::time::timeout(
        Duration::from_secs(3),
        open_sse_response(&open, |policy| {
            let transport =
                client_for_policy(&client.http_client, client.http1_fallback_client(), policy);
            client.open_stream_json_with_retry(transport, &url, &body, policy)
        }),
    )
    .await;
    fixture.abort();

    let error = result
        .expect("native response inspection is bounded")
        .unwrap_err();
    assert!(
        matches!(error.downcast_ref::<LlmError>(), Some(LlmError::ParseError(message)) if message.contains("provider JSON envelope"))
    );
    assert_eq!(attempts.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn forkguard_rate_limit_blocked_receipt_after_headers_never_reopens() {
    use super::stream_entry::{
        StreamHttpPolicy, StreamOpenRequest, client_for_policy, open_sse_response,
    };
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_string("accepted"))
        .expect(1)
        .mount(&server)
        .await;
    let url = server.uri();
    let client = DeepSeekClient::new(&Config {
        api_key: Some(format!("owned-fixture-{}", uuid::Uuid::new_v4())),
        base_url: Some(url.clone()),
        ..Default::default()
    })
    .unwrap();
    let saw_recovered = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let observed = saw_recovered.clone();
    let observer: crate::llm_client::rate_limit::RecoveryObserver = Arc::new(move |receipt| {
        let observed = observed.clone();
        Box::pin(async move {
            if receipt.state == "recovered" {
                observed.store(true, Ordering::Relaxed);
                std::future::pending::<()>().await;
            }
        })
    });
    let open = StreamOpenRequest {
        policy: StreamHttpPolicy::DualWithH1Fallback,
        open_timeout: Duration::from_millis(500),
        idle_timeout: client.stream_idle_timeout,
    };
    let body = serde_json::json!({"fixture": true});
    client.shared_quota.pause(Duration::from_millis(250));
    let result = crate::llm_client::rate_limit::with_observer(
        observer,
        open_sse_response(&open, |policy| {
            let transport =
                client_for_policy(&client.http_client, client.http1_fallback_client(), policy);
            client.open_stream_json_with_retry(transport, &url, &body, policy)
        }),
    )
    .await;

    assert!(saw_recovered.load(Ordering::Relaxed));
    assert!(
        matches!(result.unwrap_err().downcast_ref::<LlmError>(), Some(LlmError::ParseError(message)) if message.contains("processing the response headers"))
    );
    server.verify().await;
}

#[tokio::test]
async fn forkguard_rate_limit_blocked_terminal_receipt_preserves_quota_result() {
    use super::stream_entry::{
        StreamHttpPolicy, StreamOpenRequest, client_for_policy, open_sse_response,
    };
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    for wire_request in [true, false] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "7200"))
            .expect(u64::from(wire_request))
            .mount(&server)
            .await;
        let url = server.uri();
        let client = DeepSeekClient::new(&Config {
            api_key: Some(format!("owned-fixture-{}", uuid::Uuid::new_v4())),
            base_url: Some(url.clone()),
            ..Default::default()
        })
        .unwrap();
        if !wire_request {
            client.shared_quota.pause(Duration::from_secs(7200));
        }
        let saw_terminal = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let observed = saw_terminal.clone();
        let observer: crate::llm_client::rate_limit::RecoveryObserver = Arc::new(move |receipt| {
            let observed = observed.clone();
            Box::pin(async move {
                if receipt.state == "interrupted" {
                    observed.store(true, Ordering::Relaxed);
                    std::future::pending::<()>().await;
                }
            })
        });
        let open = StreamOpenRequest {
            policy: StreamHttpPolicy::DualWithH1Fallback,
            open_timeout: Duration::from_millis(500),
            idle_timeout: client.stream_idle_timeout,
        };
        let body = serde_json::json!({"fixture": true});
        let result = crate::llm_client::rate_limit::with_observer(
            observer,
            open_sse_response(&open, |policy| {
                let transport =
                    client_for_policy(&client.http_client, client.http1_fallback_client(), policy);
                client.open_stream_json_with_retry(transport, &url, &body, policy)
            }),
        )
        .await;

        assert!(saw_terminal.load(Ordering::Relaxed));
        assert!(
            matches!(result.unwrap_err().downcast_ref::<LlmError>(), Some(LlmError::QuotaWindow { retry_after: Some(delay), .. }) if *delay > Duration::from_secs(7195))
        );
        server.verify().await;
    }
}

#[tokio::test]
async fn forkguard_rate_limit_blocked_persistence_respects_recovery_deadline() {
    use super::stream_entry::{
        StreamHttpPolicy, StreamOpenRequest, client_for_policy, open_sse_response,
    };
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let native = ResponseTemplate::new(200).set_body_json(
        serde_json::json!({"base_resp":{"status_code":1002,"status_msg":"rate limit"}}),
    );
    for (response, budget, open_timeout) in [
        (ResponseTemplate::new(429), 1, Duration::from_secs(4)),
        (ResponseTemplate::new(429), 600, Duration::from_millis(500)),
        (native, 1, Duration::from_secs(4)),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(response.insert_header("Retry-After", "7200"))
            .expect(1)
            .mount(&server)
            .await;
        let url = server.uri();
        let state = tempfile::tempdir().unwrap();
        let mut client = DeepSeekClient::new(&Config {
            provider: Some("minimax".into()),
            providers: Some(crate::config::ProvidersConfig {
                minimax: crate::config::ProviderConfig {
                    api_key: Some(format!("owned-fixture-{}", uuid::Uuid::new_v4())),
                    base_url: Some(url.clone()),
                    ..Default::default()
                },
                ..Default::default()
            }),
            rate_limit_recovery_dir: Some(state.path().to_owned()),
            ..Default::default()
        })
        .unwrap();
        client.retry.rate_limit.recovery_budget_secs = budget;
        let _blocked = client.shared_quota.persistence.lock().await;
        let open = StreamOpenRequest {
            policy: StreamHttpPolicy::DualWithH1Fallback,
            open_timeout,
            idle_timeout: client.stream_idle_timeout,
        };
        let body = serde_json::json!({"fixture": true});
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            open_sse_response(&open, |policy| {
                let transport =
                    client_for_policy(&client.http_client, client.http1_fallback_client(), policy);
                client.open_stream_json_with_retry(transport, &url, &body, policy)
            }),
        )
        .await
        .expect("either deadline must bound a blocked quota store");
        let error = result.unwrap_err();
        assert!(
            matches!(error.downcast_ref::<LlmError>(), Some(LlmError::QuotaWindow { retry_after: Some(delay), .. }) if *delay == Duration::from_secs(7200)),
            "{error:#}"
        );
        assert!(client.shared_quota.remaining().unwrap() > Duration::from_secs(7195));
        server.verify().await;
    }
}

#[tokio::test]
async fn forkguard_rate_limit_definitive_stream_status_does_not_probe_or_fallback() {
    use super::stream_entry::{
        StreamHttpPolicy, StreamOpenRequest, client_for_policy, open_sse_response,
    };
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(401))
        .expect(2)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(500).set_delay(Duration::from_secs(2)))
        .expect(0)
        .mount(&server)
        .await;
    let url = server.uri();
    let client = DeepSeekClient::new(&Config {
        api_key: Some(format!("owned-fixture-{}", uuid::Uuid::new_v4())),
        base_url: Some(url.clone()),
        ..Default::default()
    })
    .unwrap();
    let open = StreamOpenRequest {
        policy: StreamHttpPolicy::DualWithH1Fallback,
        open_timeout: Duration::from_secs(1),
        idle_timeout: client.stream_idle_timeout,
    };
    let body = serde_json::json!({"fixture": true});
    for _ in 0..2 {
        let error = open_sse_response(&open, |policy| {
            let transport =
                client_for_policy(&client.http_client, client.http1_fallback_client(), policy);
            client.open_stream_json_with_retry(transport, &url, &body, policy)
        })
        .await
        .unwrap_err();
        assert!(matches!(
            error.downcast_ref::<LlmError>(),
            Some(LlmError::AuthenticationError(_))
        ));
    }
    server.verify().await;
}

#[tokio::test]
async fn forkguard_rate_limit_http1_does_not_retry_ordinary_server_errors() {
    use super::stream_entry::StreamHttpPolicy;
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(503))
        .expect(1)
        .mount(&server)
        .await;
    let client = DeepSeekClient::new(&Config {
        api_key: Some(format!("owned-fixture-{}", uuid::Uuid::new_v4())),
        base_url: Some(server.uri()),
        ..Default::default()
    })
    .unwrap();
    let result = client
        .open_stream_json_with_retry(
            client.http1_fallback_client(),
            &server.uri(),
            &serde_json::json!({"fixture": true}),
            StreamHttpPolicy::Http1Only,
        )
        .await;
    assert!(result.is_err());
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn forkguard_rate_limit_recovery_expires_while_queued_for_a_provider_slot() {
    let state = tempfile::tempdir().unwrap();
    let mut client = DeepSeekClient::new(&Config {
        api_key: Some(format!("owned-fixture-{}", uuid::Uuid::new_v4())),
        base_url: Some("http://127.0.0.1:1".into()),
        ..Default::default()
    })
    .unwrap();
    let quota = shared_quota(
        uuid::Uuid::new_v4().to_string(),
        Some(1),
        Some(state.path().to_owned()),
        false,
    )
    .unwrap();
    client.shared_quota = quota.clone();
    client.request_concurrency = quota.concurrency.clone();
    client.rate_limiter = quota.limiter.clone();
    client.retry.rate_limit.recovery_budget_secs = 2;
    quota.initialize().await.unwrap();
    let blocker = ProviderRequestPermit {
        lease: std::sync::Mutex::new(None),
        limiter: quota.concurrency.as_ref().unwrap().clone(),
    };
    blocker.resume().await;

    let operation_id = uuid::Uuid::new_v4();
    let call = client.for_operation(operation_id);
    let _lease = call.acquire_provider_request_permit().await;
    let recovery = call.recovery_for_operation(operation_id).unwrap();
    recovery.lock().unwrap().started = Some(tokio::time::Instant::now());
    let result = tokio::time::timeout(
        Duration::from_secs(3),
        call.send_stream_open_with_retry(|| call.http_client.get("http://127.0.0.1:1")),
    )
    .await
    .expect("recovery deadline must stop a queued stream open");
    assert!(matches!(
        result.unwrap_err().downcast_ref::<LlmError>(),
        Some(LlmError::QuotaWindow {
            retry_after: None,
            ..
        })
    ));
    assert_eq!(recovery.lock().unwrap().wire_attempts, Some(0));
    assert_eq!(quota.concurrency.as_ref().unwrap().active(), 1);
}

#[tokio::test]
async fn forkguard_rate_limit_rechecks_cooldown_after_admission_queues() {
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};
    for queued_on_tokens in [false, true] {
        let server = MockServer::start().await;
        let wire_time = Arc::new(std::sync::Mutex::new(None));
        let receipt = wire_time.clone();
        Mock::given(method("POST"))
            .respond_with(move |_: &Request| {
                *receipt.lock().unwrap() = Some(Instant::now());
                ResponseTemplate::new(200).set_body_string("ok")
            })
            .mount(&server)
            .await;
        let mut client = DeepSeekClient::new(&Config {
            api_key: Some("owned-fixture".into()),
            base_url: Some(server.uri()),
            ..Default::default()
        })
        .unwrap();
        let quota = shared_quota(uuid::Uuid::new_v4().to_string(), Some(1), None, false).unwrap();
        client.shared_quota = quota.clone();
        client.request_concurrency = quota.concurrency.clone();
        client.rate_limiter = quota.limiter.clone();
        {
            let mut bucket = quota.limiter.lock().await;
            bucket.enabled = queued_on_tokens;
            bucket.tokens = 0.0;
            bucket.refill_per_sec = 10.0;
            bucket.last_refill = Instant::now();
        }
        let blocker = ProviderRequestPermit {
            lease: std::sync::Mutex::new(None),
            limiter: quota.concurrency.as_ref().unwrap().clone(),
        };
        if !queued_on_tokens {
            blocker.resume().await;
        }
        let url = server.uri();
        let receipts = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen_receipts = receipts.clone();
        let observer: crate::llm_client::rate_limit::RecoveryObserver = Arc::new(move |receipt| {
            seen_receipts.lock().unwrap().push(receipt);
            Box::pin(async {})
        });
        let call = client.for_operation(uuid::Uuid::new_v4());
        let _lease = call.acquire_provider_request_permit().await;
        let body = serde_json::json!({"fixture": true});
        let sender = crate::llm_client::rate_limit::with_operation(
            Default::default(),
            crate::llm_client::rate_limit::with_observer(
                observer,
                call.send_json_with_retry(&url, &body),
            ),
        );
        tokio::pin!(sender);
        // Poll until the actual send path has reached the held slot or token
        // sleep before publishing the peer's new cooldown. No scheduler race.
        assert!(futures_util::poll!(sender.as_mut()).is_pending());
        assert!(wire_time.lock().unwrap().is_none());
        if queued_on_tokens {
            assert!(quota.limiter.lock().await.tokens < 0.0);
        } else {
            assert_eq!(quota.concurrency.as_ref().unwrap().active(), 1);
        }
        let not_before = Instant::now() + Duration::from_millis(250);
        quota.pause(Duration::from_millis(250));
        blocker.suspend();
        tokio::time::timeout(Duration::from_secs(10), sender)
            .await
            .unwrap()
            .unwrap();
        assert!(
            wire_time.lock().unwrap().unwrap() >= not_before,
            "a queued request must obey a peer's new cooldown"
        );
        let receipts = receipts.lock().unwrap();
        assert!(
            receipts
                .iter()
                .any(|r| r.state == "waiting" && r.attempt == 0)
        );
        assert!(
            receipts
                .iter()
                .any(|r| r.state == "recovered" && r.attempt == 1)
        );
    }
}

#[tokio::test]
async fn forkguard_rate_limit_scope_admission_and_leases() {
    let key = uuid::Uuid::new_v4().to_string();
    let first = shared_quota(key.clone(), Some(4), None, false).unwrap();
    let second = shared_quota(key, Some(2), None, false).unwrap();
    let other = shared_quota(uuid::Uuid::new_v4().to_string(), Some(4), None, false).unwrap();
    assert!(Arc::ptr_eq(&first, &second));
    assert!(!Arc::ptr_eq(&first, &other));
    first.pause(Duration::from_secs(3600));
    assert!(second.remaining().unwrap() > Duration::from_secs(3598));
    assert!(other.remaining().is_none());
    let limiter = first.concurrency.as_ref().unwrap();
    assert_eq!(limiter.limit(), 2);
    let lease = ProviderRequestPermit {
        lease: std::sync::Mutex::new(None),
        limiter: limiter.clone(),
    };
    lease.resume().await;
    assert_eq!(limiter.active(), 1);
    lease.suspend();
    assert_eq!(limiter.active(), 0);
    first.refused().await;
    assert_eq!(limiter.gate.capacity(), 1);
    let policy = crate::config::RateLimitRetryPolicy {
        max_attempts: 3,
        ..Default::default()
    };
    assert!(first.admit_recovery(&policy).is_none());
    assert!(second.admit_recovery(&policy).is_none());
    assert!(first.admit_recovery(&policy).is_some());
    assert!(other.admit_recovery(&policy).is_none());
    for _ in 0..3 {
        first.recovered().await;
    }
    assert_eq!(limiter.gate.capacity(), 2);
    lease.resume().await;
    assert_eq!(limiter.active(), 1);
    drop(lease);
    assert_eq!(limiter.active(), 0);
}

#[tokio::test]
async fn forkguard_rate_limit_isolated_classifier_normalizes_native_json_refusal() {
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            serde_json::json!({"base_resp":{"status_code":1002,"status_msg":"owned-fixture"}}),
        ))
        .expect(1)
        .mount(&server)
        .await;
    let mut client = DeepSeekClient::new(&Config {
        provider: Some("minimax".into()),
        providers: Some(crate::config::ProvidersConfig {
            minimax: crate::config::ProviderConfig {
                api_key: Some("owned-fixture".into()),
                base_url: Some(server.uri()),
                ..Default::default()
            },
            ..Default::default()
        }),
        ..Default::default()
    })
    .unwrap();
    client.retry.enabled = false;
    client.isolated_request_state = true;
    let error = client
        .send_with_retry(|| client.http_client.post(server.uri()))
        .await
        .unwrap_err();
    assert!(matches!(
        error.downcast_ref::<LlmError>(),
        Some(LlmError::RateLimited { .. })
    ));
    assert!(!error.to_string().contains("owned-fixture"));
}

// The environment lock must cover construction and wire dispatch: this is an
// exact-credential boundary under source-marked process-wide CLI overrides.
#[allow(clippy::await_holding_lock)]
#[tokio::test(flavor = "current_thread")]
async fn forkguard_rate_limit_auxiliary_route_keeps_its_explicit_credential() {
    use wiremock::matchers::{header, method};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    let _env = crate::test_support::lock_test_env();
    let _key =
        crate::test_support::EnvVarGuard::set("CODEWHALE_CLI_API_KEY", "main-cli-fixture-key");
    let _source = crate::test_support::EnvVarGuard::set("CODEWHALE_CLI_API_KEY_SOURCE", "cli");
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(header("authorization", "Bearer independent-vision-fixture"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"fixture": true})),
        )
        .expect(1)
        .mount(&server)
        .await;
    let route = DeepSeekClient::auxiliary_json_route(
        None,
        &server.uri(),
        "independent-vision-fixture",
        "vision-model",
    )
    .unwrap();
    assert_eq!(route.api_key, "independent-vision-fixture");
    route
        .request_auxiliary_json(&server.uri(), &serde_json::json!({}), uuid::Uuid::new_v4())
        .await
        .unwrap();
}

#[tokio::test]
async fn forkguard_rate_limit_auxiliary_apis_publish_distinct_runtime_identities() {
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};
    let server = MockServer::start().await;
    let calls = Arc::new(AtomicUsize::new(0));
    let seen_calls = calls.clone();
    Mock::given(method("POST")).respond_with(move |_: &Request| {
        if seen_calls.fetch_add(1, Ordering::SeqCst).is_multiple_of(2) {
            ResponseTemplate::new(429).insert_header("retry-after", "0")
        } else {
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"choices":[{"message":{"content":"translated"},"text":"completed"}]}))
        }
    }).mount(&server).await;
    let policy = crate::config::RateLimitRetryPolicy {
        initial_delay_secs: 1,
        max_delay_secs: 1,
        ..Default::default()
    };
    let client = DeepSeekClient::new(&Config {
        api_key: Some("owned-auxiliary-key".into()),
        base_url: Some(server.uri()),
        retry: Some(crate::config::RetryConfig {
            rate_limit: policy,
            enabled: None,
            max_retries: None,
            initial_delay: None,
            max_delay: None,
            exponential_base: None,
        }),
        ..Default::default()
    })
    .unwrap();
    let receipts = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = receipts.clone();
    let observer: crate::llm_client::rate_limit::RecoveryObserver = Arc::new(move |receipt| {
        let seen = seen.clone();
        Box::pin(async move {
            seen.lock().unwrap().push(receipt);
        })
    });
    crate::llm_client::rate_limit::with_observer(observer, async {
        assert_eq!(
            client
                .translate("fixture", "deepseek-chat", "English")
                .await
                .unwrap(),
            "translated"
        );
        assert_eq!(
            client
                .fim_completion("deepseek-chat", "fixture", "suffix", 16)
                .await
                .unwrap(),
            "completed"
        );
    })
    .await;
    let receipts = receipts.lock().unwrap();
    let ids: std::collections::BTreeSet<_> = receipts
        .iter()
        .map(|r| r.operation_id.clone().unwrap())
        .collect();
    assert_eq!(ids.len(), 2);
    for id in ids {
        let states: Vec<_> = receipts
            .iter()
            .filter(|r| r.operation_id.as_deref() == Some(id.as_str()))
            .map(|r| (r.state.as_str(), r.attempt))
            .collect();
        assert_eq!(states, [("waiting", 1), ("recovered", 2)]);
    }
    assert_eq!(calls.load(Ordering::SeqCst), 4);
}

// Simulate a process boundary without bypassing the production file reader.
fn forget_quota_process_state_for_restart(key: &str) {
    let mut registry = quota_registry().lock().unwrap();
    registry.retain(|(scope, _), quota| {
        if scope != key {
            return true;
        }
        assert_eq!(
            Arc::strong_count(quota),
            1,
            "no live client may be forgotten"
        );
        false
    });
}

#[tokio::test]
async fn forkguard_rate_limit_episode_survives_last_auxiliary_client_drop() {
    let key = uuid::Uuid::new_v4().to_string();
    let policy = crate::config::RateLimitRetryPolicy {
        max_attempts: 2,
        ..Default::default()
    };
    let first = shared_quota(key.clone(), Some(16), None, false).unwrap();
    first.refused().await;
    assert!(first.admit_recovery(&policy).is_none());
    assert!(first.admit_recovery(&policy).is_some());
    drop(first);
    let next = shared_quota(key, Some(16), None, false).unwrap();
    assert!(
        next.admit_recovery(&policy).is_some(),
        "client turnover cannot reset the process recovery episode"
    );
    assert_eq!(next.concurrency.as_ref().unwrap().gate.capacity(), 8);
    next.recovered().await;
    assert!(
        next.admit_recovery(&policy).is_none(),
        "a real success ends the shared refusal episode"
    );
    let isolated = shared_quota(uuid::Uuid::new_v4().to_string(), Some(16), None, false).unwrap();
    assert_eq!(isolated.concurrency.as_ref().unwrap().gate.capacity(), 16);
}

#[tokio::test]
async fn forkguard_rate_limit_isolated_unknown_quota_uses_route_classification() {
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};
    let server = MockServer::start().await;
    Mock::given(method("POST")).respond_with(ResponseTemplate::new(429).set_body_json(
        serde_json::json!({"error":{"code":null,"type":"insufficient_quota","message":"TPM exceeded"}})
    )).expect(1).mount(&server).await;
    let mut client = DeepSeekClient::new(&Config {
        provider: Some("custom".into()),
        api_key: Some(uuid::Uuid::new_v4().to_string()),
        base_url: Some(server.uri()),
        ..Default::default()
    })
    .unwrap();
    client.retry.enabled = false;
    client.isolated_request_state = true;
    let error = client
        .send_with_retry(|| client.http_client.post(server.uri()))
        .await
        .unwrap_err();
    assert!(matches!(
        error.downcast_ref::<LlmError>(),
        Some(LlmError::RateLimited { .. })
    ));
}
