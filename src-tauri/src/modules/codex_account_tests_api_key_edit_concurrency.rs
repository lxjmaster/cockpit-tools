// Exercise the production credential editor and real account files/index under concurrent edits.
use super::{
    build_api_key_account_id, commit_api_key_credential_index, load_account_index_checked,
};
use std::collections::HashMap;

fn seed_api_key_edit_accounts(count: usize) -> Vec<CodexAccount> {
    let mut index = CodexAccountIndex::new();
    let accounts = (0..count)
        .map(|n| {
            let key = format!("sk-concurrency-before-{n}");
            let account = CodexAccount::new_api_key(
                build_api_key_account_id(&key),
                format!("key-{n}@example.invalid"),
                key,
                CodexApiProviderMode::Custom,
                Some("https://example.invalid/v1".into()),
                Some("fixture".into()),
                Some("Fixture".into()),
                Vec::new(),
            );
            save_account(&account).unwrap();
            index.accounts.push(CodexAccountSummary {
                id: account.id.clone(),
                email: account.email.clone(),
                plan_type: account.plan_type.clone(),
                subscription_active_until: account.subscription_active_until.clone(),
                created_at: account.created_at,
                last_used: account.last_used,
            });
            account
        })
        .collect::<Vec<_>>();
    save_account_index(&index).unwrap();
    accounts
}

fn edit_api_key_fixture(account_id: &str, key: &str) -> Result<CodexAccount, String> {
    update_api_key_credentials(
        account_id, key.into(), Some("https://edited.example.invalid/v1".into()),
        Some(CodexApiProviderMode::Custom), Some("fixture".into()), Some("Fixture".into()),
        vec!["fixture-model".into()], Some(false), Some("chat_completions".into()),
        false, false, HashMap::new(), None, Some("Edited fixture".into()),
        None, Some("bearer".into()), Some(true),
    )
}

#[test]
fn api_key_edit_unchanged_key_updates_fields_and_can_be_saved_again() {
    let _lock = crate::modules::test_support::env_lock()
        .lock().unwrap_or_else(|error| error.into_inner());
    let _env = TestEnvGuard::new("codex-key-edit-unchanged-key");
    let original = seed_api_key_edit_accounts(1).remove(0);
    let key = original.openai_api_key.as_deref().unwrap();
    for _ in 0..2 {
        let edited = edit_api_key_fixture(&original.id, key).unwrap();
        assert_eq!(edited.id, original.id);
        let saved = load_account(&edited.id).unwrap();
        assert_eq!(saved.api_base_url.as_deref(), Some("https://edited.example.invalid/v1"));
        assert_eq!(saved.api_wire_api.as_deref(), Some("chat_completions"));
        assert_eq!(saved.api_model_catalog, vec!["fixture-model"]);
        assert!(saved.api_sync_model_catalog_to_api_service);
        assert_eq!(load_account_index_checked().unwrap().accounts.len(), 1);
    }
}

#[test]
fn api_key_edit_destination_transport_busy_preserves_data_and_releases_source() {
    let _lock = crate::modules::test_support::env_lock()
        .lock().unwrap_or_else(|error| error.into_inner());
    let _env = TestEnvGuard::new("codex-key-edit-destination-busy");
    let original = seed_api_key_edit_accounts(1).remove(0);
    let before_account = serde_json::to_value(load_account(&original.id).unwrap()).unwrap();
    let before_index = serde_json::to_value(load_account_index_checked().unwrap()).unwrap();
    let destination = build_api_key_account_id("sk-fixture-busy-destination-3");
    assert!(original.id < destination, "The source lease must be acquired before the blocked destination");
    let lease = crate::modules::codex_local_account_lease::transport_lease(&destination)
        .unwrap().unwrap();
    assert_eq!(edit_api_key_fixture(&original.id, "sk-fixture-busy-destination-3").unwrap_err(),
        "CODEX_LOCAL_ACCOUNT_TRANSPORT_BUSY");
    assert_eq!(serde_json::to_value(load_account(&original.id).unwrap()).unwrap(), before_account);
    assert_eq!(serde_json::to_value(load_account_index_checked().unwrap()).unwrap(), before_index);
    assert!(crate::modules::codex_local_account_lease::try_acquire(&original.id).unwrap().is_some());
    assert!(load_account(&destination).is_none());
    drop(lease);
    assert_eq!(edit_api_key_fixture(&original.id, "sk-fixture-busy-destination-3").unwrap().id,
        destination);
}

#[test]
fn api_key_edit_active_local_run_rejects_save_without_changing_account() {
    let _lock = crate::modules::test_support::env_lock()
        .lock().unwrap_or_else(|error| error.into_inner());
    let _env = TestEnvGuard::new("codex-key-edit-active-run");
    let original = seed_api_key_edit_accounts(1).remove(0);
    let before = serde_json::to_value(load_account(&original.id).unwrap()).unwrap();
    let lease = crate::modules::codex_local_account_lease::try_acquire(&original.id)
        .unwrap().unwrap();
    assert_eq!(edit_api_key_fixture(&original.id, original.openai_api_key.as_deref().unwrap())
        .unwrap_err(), "CODEX_LOCAL_ACCOUNT_REFRESH_BUSY");
    assert_eq!(serde_json::to_value(load_account(&original.id).unwrap()).unwrap(), before);
    drop(lease);
    assert!(edit_api_key_fixture(&original.id, original.openai_api_key.as_deref().unwrap()).is_ok());
}

#[test]
fn api_key_edit_another_account_completes_while_one_account_edit_lock_is_held() {
    let _lock = crate::modules::test_support::env_lock()
        .lock().unwrap_or_else(|error| error.into_inner());
    let _env = TestEnvGuard::new("codex-key-edit-independent-account");
    let accounts = seed_api_key_edit_accounts(2);
    let locks = super::api_key_credential_edit_locks(&accounts[0].id, &accounts[0].id).unwrap();
    let guard = locks[0].lock().unwrap();
    let target = accounts[1].id.clone();
    let (send, receive) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        send.send(edit_api_key_fixture(&target, "sk-independent-edited-key")).unwrap();
    });
    let while_locked = receive.recv_timeout(std::time::Duration::from_secs(10));
    // Release before asserting so even an incorrect global lock cannot hang the test.
    drop(guard);
    worker.join().unwrap();
    assert!(while_locked.expect("An unrelated account waited for this account's lock").is_ok());
}

#[test]
fn api_key_edit_committed_rotation_reports_current_id_and_retries_only_service_refresh() {
    let _lock = crate::modules::test_support::env_lock()
        .lock().unwrap_or_else(|error| error.into_inner());
    let _env = TestEnvGuard::new("codex-key-edit-refresh-recovery");
    let original = seed_api_key_edit_accounts(1).remove(0);
    let saved = edit_api_key_fixture(&original.id, "sk-fixture-committed-rotation").unwrap();
    assert_ne!(saved.id, original.id);
    assert!(load_account(&original.id).is_none());
    let before_account = serde_json::to_value(load_account(&saved.id).unwrap()).unwrap();
    let before_index = serde_json::to_value(load_account_index_checked().unwrap()).unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let error = runtime.block_on(crate::commands::codex::finish_codex_credential_save(
        saved.clone(), async { Err("fixture refresh unavailable".into()) },
    )).unwrap_err();
    assert_eq!(serde_json::to_value(error).unwrap(), serde_json::json!({
        "code": "CODEX_API_SERVICE_REFRESH_PENDING",
        "accountId": saved.id,
        "message": "fixture refresh unavailable",
    }));
    let retry_error = runtime.block_on(crate::commands::codex::refresh_saved_codex_account(
        &saved.id, async { Err("fixture refresh still unavailable".into()) },
    )).unwrap_err();
    assert_eq!(serde_json::to_value(retry_error).unwrap()["accountId"], saved.id);
    let refreshed = runtime.block_on(crate::commands::codex::refresh_saved_codex_account(
        &saved.id, async { Ok(()) },
    )).unwrap();
    assert_eq!(refreshed.id, saved.id);
    assert_eq!(serde_json::to_value(load_account(&saved.id).unwrap()).unwrap(), before_account);
    assert_eq!(serde_json::to_value(load_account_index_checked().unwrap()).unwrap(), before_index);
    let legacy_error = crate::commands::codex::CodexCredentialSaveError::from(
        "CODEX_LOCAL_ACCOUNT_TRANSPORT_BUSY".to_string());
    assert_eq!(serde_json::to_value(legacy_error).unwrap(), "CODEX_LOCAL_ACCOUNT_TRANSPORT_BUSY");
}

#[test]
fn api_key_edit_concurrent_commits_merge_latest_index_and_current_account() {
    let _lock = crate::modules::test_support::env_lock()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let _env = TestEnvGuard::new("codex-key-edit-index-concurrency");
    let accounts = seed_api_key_edit_accounts(3);
    let mut index = load_account_index();
    index.current_account_id = Some(accounts[0].id.clone());
    save_account_index(&index).unwrap();
    let barrier = std::sync::Barrier::new(2);
    let edited = std::thread::scope(|scope| {
        let handles = accounts[..2]
            .iter()
            .enumerate()
            .map(|(n, original)| {
                let barrier = &barrier;
                scope.spawn(move || {
                    // Both edits have read the same early index before reference migration.
                    let early_index = load_account_index_checked().unwrap();
                    assert!(early_index
                        .accounts
                        .iter()
                        .any(|item| item.id == original.id));
                    let mut edited = original.clone();
                    edited.id = build_api_key_account_id(&format!("sk-concurrency-after-{n}"));
                    edited.openai_api_key = Some(format!("sk-concurrency-after-{n}"));
                    save_account(&edited).unwrap();
                    barrier.wait();
                    commit_api_key_credential_index(&original.id, &edited).unwrap();
                    edited
                })
            })
            .collect::<Vec<_>>();
        handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect::<Vec<_>>()
    });
    let index = load_account_index_checked().unwrap();
    assert_eq!(index.accounts.len(), 3);
    assert_eq!(
        index.current_account_id.as_deref(),
        Some(edited[0].id.as_str())
    );
    for (original, edited) in accounts.iter().zip(&edited) {
        assert!(index.accounts.iter().any(|item| item.id == edited.id));
        assert!(load_account(&edited.id).is_some());
        assert!(load_account(&original.id).is_none());
    }
    assert!(index.accounts.iter().any(|item| item.id == accounts[2].id));
    assert!(load_account(&accounts[2].id).is_some());
}

#[test]
fn api_key_edit_parallel_credentials_preserve_all_rotated_accounts() {
    let _lock = crate::modules::test_support::env_lock()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let _env = TestEnvGuard::new("codex-key-edit-production-concurrency");
    let accounts = seed_api_key_edit_accounts(8);
    let barrier = std::sync::Barrier::new(accounts.len());
    let edited = std::thread::scope(|scope| {
        let handles = accounts
            .iter()
            .enumerate()
            .map(|(n, original)| {
                let barrier = &barrier;
                scope.spawn(move || {
                    barrier.wait();
                    update_api_key_credentials(
                        &original.id,
                        format!("sk-concurrency-after-{n}"),
                        Some("https://example.invalid/v1".into()),
                        Some(CodexApiProviderMode::Custom),
                        Some("fixture".into()),
                        Some("Fixture".into()),
                        Vec::new(),
                        Some(false),
                        Some("responses".into()),
                        false,
                        false,
                        HashMap::new(),
                        None,
                        None,
                        None,
                        None,
                        Some(n % 2 == 0),
                    )
                    .unwrap()
                })
            })
            .collect::<Vec<_>>();
        handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect::<Vec<_>>()
    });
    let index = load_account_index_checked().unwrap();
    assert_eq!(index.accounts.len(), accounts.len());
    for (n, (original, edited)) in accounts.iter().zip(&edited).enumerate() {
        assert!(index.accounts.iter().any(|item| item.id == edited.id));
        assert!(load_account(&original.id).is_none());
        assert_eq!(load_account(&edited.id).unwrap().api_sync_model_catalog_to_api_service, n % 2 == 0);
        assert_eq!(
            load_account(&edited.id).unwrap().openai_api_key.as_deref(),
            Some(format!("sk-concurrency-after-{n}").as_str())
        );
    }
}

#[test]
fn api_key_edit_commit_accepts_new_detail_discovered_by_index_repair() {
    let _lock = crate::modules::test_support::env_lock()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let _env = TestEnvGuard::new("codex-key-edit-repair-before-commit");
    let accounts = seed_api_key_edit_accounts(2);
    let original = &accounts[0];
    let mut index = load_account_index();
    index.current_account_id = Some(original.id.clone());
    save_account_index(&index).unwrap();
    let mut edited = original.clone();
    edited.id = build_api_key_account_id("sk-discovered-before-commit");
    edited.openai_api_key = Some("sk-discovered-before-commit".into());
    save_account(&edited).unwrap();
    // A maintenance read can legitimately pick up the new detail during reference migration.
    let repaired = load_account_index_checked().unwrap();
    assert!(repaired
        .accounts
        .iter()
        .any(|summary| summary.id == edited.id));
    assert!(repaired
        .accounts
        .iter()
        .any(|summary| summary.id == original.id));
    let expected = repaired
        .accounts
        .iter()
        .filter(|summary| summary.id != edited.id)
        .map(|summary| {
            if summary.id == original.id {
                edited.id.clone()
            } else {
                summary.id.clone()
            }
        })
        .collect::<Vec<_>>();
    commit_api_key_credential_index(&original.id, &edited).unwrap();
    let index = load_account_index_checked().unwrap();
    assert_eq!(
        index
            .accounts
            .iter()
            .map(|summary| summary.id.clone())
            .collect::<Vec<_>>(),
        expected
    );
    assert_eq!(
        index.current_account_id.as_deref(),
        Some(edited.id.as_str())
    );
    assert!(load_account(&original.id).is_none());
    assert_eq!(
        load_account(&edited.id).unwrap().openai_api_key,
        edited.openai_api_key
    );
}

#[test]
fn api_key_edit_shared_destination_cannot_overwrite_another_account() {
    let _lock = crate::modules::test_support::env_lock()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let _env = TestEnvGuard::new("codex-key-edit-shared-destination");
    let accounts = seed_api_key_edit_accounts(2);
    let barrier = std::sync::Barrier::new(2);
    let results = std::thread::scope(|scope| {
        let handles = accounts
            .iter()
            .map(|original| {
                let barrier = &barrier;
                scope.spawn(move || {
                    barrier.wait();
                    update_api_key_credentials(
                        &original.id,
                        "sk-shared-destination".into(),
                        Some("https://example.invalid/v1".into()),
                        Some(CodexApiProviderMode::Custom),
                        Some("fixture".into()),
                        Some("Fixture".into()),
                        Vec::new(),
                        Some(false),
                        Some("responses".into()),
                        false,
                        false,
                        HashMap::new(),
                        None,
                        None,
                        None,
                        None, None,
                    )
                })
            })
            .collect::<Vec<_>>();
        handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect::<Vec<_>>()
    });
    assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
    let index = load_account_index_checked().unwrap();
    assert_eq!(index.accounts.len(), 2);
    for summary in &index.accounts {
        assert!(load_account(&summary.id).is_some());
    }
    let winning = results
        .iter()
        .find_map(|result| result.as_ref().ok())
        .unwrap();
    assert_eq!(load_account(&winning.id).unwrap().email, winning.email);
    let losing = results.iter().position(Result::is_err).unwrap();
    assert!(index
        .accounts
        .iter()
        .any(|item| item.id == accounts[losing].id));
}

#[test]
fn api_key_edit_same_account_keeps_service_sync_with_its_credential_snapshot() {
    let _lock = crate::modules::test_support::env_lock()
        .lock().unwrap_or_else(|error| error.into_inner());
    let _env = TestEnvGuard::new("codex-key-edit-service-sync");
    let original = seed_api_key_edit_accounts(1).remove(0);
    let barrier = std::sync::Barrier::new(8);
    std::thread::scope(|scope| {
        let handles = (0..8).map(|n| {
            let original = &original;
            let barrier = &barrier;
            scope.spawn(move || {
                barrier.wait();
                update_api_key_credentials(
                    &original.id, original.openai_api_key.clone().unwrap(),
                    Some(format!("https://relay-{n}.example.invalid/v1")),
                    Some(CodexApiProviderMode::Custom), Some("fixture".into()),
                    Some("Fixture".into()), vec![format!("model-{n}")],
                    Some(false), Some("responses".into()), false, false,
                    HashMap::new(), None, Some(format!("edit-{n}")), None, None, Some(n % 2 == 0),
                ).unwrap()
            })
        }).collect::<Vec<_>>();
        for (n, handle) in handles.into_iter().enumerate() {
            let edited = handle.join().unwrap();
            assert_eq!(edited.account_name, Some(format!("edit-{n}")));
            assert_eq!(edited.api_sync_model_catalog_to_api_service, n % 2 == 0);
        }
    });
    let saved = load_account(&original.id).unwrap();
    let n: usize = saved.account_name.as_ref().unwrap().strip_prefix("edit-").unwrap().parse().unwrap();
    assert_eq!(saved.api_base_url, Some(format!("https://relay-{n}.example.invalid/v1")));
    assert_eq!(saved.api_model_catalog, vec![format!("model-{n}")]);
    assert_eq!(saved.api_sync_model_catalog_to_api_service, n % 2 == 0);
    let unchanged = update_api_key_credentials(
        &saved.id, saved.openai_api_key.clone().unwrap(), saved.api_base_url.clone(),
        Some(CodexApiProviderMode::Custom), saved.api_provider_id.clone(), saved.api_provider_name.clone(),
        saved.api_model_catalog.clone(), None, Some("responses".into()), false, false,
        HashMap::new(), None, None, None, None, None,
    ).unwrap();
    assert_eq!(unchanged.api_sync_model_catalog_to_api_service, saved.api_sync_model_catalog_to_api_service);
}
