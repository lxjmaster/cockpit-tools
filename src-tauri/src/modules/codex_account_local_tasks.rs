// Included into codex_account to reuse its private refresh contracts.
pub struct LocalTaskAccountProjection {
    pub account: CodexAccount,
    generation: u64,
}

pub(crate) fn local_task_profile_account_id(home: &Path) -> Option<String> {
    oauth_account_id_for_runtime_snapshot(home, &list_accounts())
}

pub(crate) async fn reconcile_native_local_task(home: &Path, account_id: &str) -> Result<(), String> {
    let lock = codex_token_lock_for(account_id);
    let _guard = lock.lock().await;
    let _file_guard = acquire_codex_token_refresh_file_lock(
        account_id, crate::modules::codex_local_account_lease::RECONCILE_REASON,
    ).await?;
    sync_account_from_runtime_authority_dirs(account_id, &[home.to_path_buf()])?;
    Ok(())
}

pub async fn prepare_local_task_projection(
    account_id: &str,
    home: &Path,
    cancel: &Arc<std::sync::atomic::AtomicBool>,
) -> Result<LocalTaskAccountProjection, String> {
    use crate::modules::codex_local_account_lease::PREPARE_REASON;
    let current = load_account(account_id).ok_or("CODEX_LOCAL_ACCOUNT_MISSING")?;
    if current.is_agent_identity_auth() || current.is_web_session_auth() {
        return Err("CODEX_LOCAL_ACCOUNT_TYPE_UNSUPPORTED".into());
    }
    if current.is_api_key_auth() && current.bound_oauth_account_id.is_some() {
        return Err("CODEX_LOCAL_BOUND_OAUTH_REQUIRES_VERIFIED_REFRESH_AUTHORITY".into());
    }
    if !current.is_api_key_auth() && running_codex_oauth_account_ids()?.contains(account_id) {
        return Err("CODEX_LOCAL_ACCOUNT_HAS_OTHER_REFRESH_OWNER".into());
    }
    let lock = codex_token_lock_for(account_id);
    let cancellation = async {
        while !cancel.load(std::sync::atomic::Ordering::SeqCst) {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    };
    tokio::pin!(cancellation);
    let _guard = tokio::select! {
        biased;
        _ = &mut cancellation => return Err("CODEX_LOCAL_CANCELLED_BEFORE_CREDENTIAL_PREPARATION".into()),
        guard = lock.lock() => guard,
    };
    let _file_guard = tokio::select! {
        biased;
        _ = &mut cancellation => return Err("CODEX_LOCAL_CANCELLED_BEFORE_CREDENTIAL_PREPARATION".into()),
        guard = acquire_codex_token_refresh_file_lock(account_id, PREPARE_REASON) => guard?,
    };
    // Once a refresh request starts, finish committing its result before
    // honouring cancellation; abandoning it could lose a rotated refresh token.
    let account =
        refresh_managed_account_locked(account_id, false, PREPARE_REASON, None, false, false)
            .await?;
    write_prepared_account_bundle_to_dir(home, &account)?;
    Ok(LocalTaskAccountProjection {
        generation: account.token_generation,
        account,
    })
}

pub async fn reconcile_local_task_projection(
    projection: &LocalTaskAccountProjection,
    home: &Path,
) -> Result<(), String> {
    use crate::modules::codex_local_account_lease::RECONCILE_REASON;
    let account_id = &projection.account.id;
    let lock = codex_token_lock_for(account_id);
    let _guard = lock.lock().await;
    let _file_guard = acquire_codex_token_refresh_file_lock(account_id, RECONCILE_REASON).await?;
    let current = load_account(account_id).ok_or("CODEX_LOCAL_ACCOUNT_MISSING")?;
    if current.token_generation != projection.generation {
        return Err("CODEX_LOCAL_ACCOUNT_AUTH_SYNC_CONFLICT".into());
    }
    if !current.is_api_key_auth() {
        sync_managed_projection_from_auth_dir(account_id, home)?;
    }
    Ok(())
}

/// Recovery never refreshes or overwrites a newer central credential generation.
pub async fn reconcile_interrupted_local_task_projection(
    account_id: &str,
    home: &Path,
) -> Result<(), String> {
    let account = load_account(account_id).ok_or("CODEX_LOCAL_ACCOUNT_MISSING")?;
    if account.is_api_key_auth() || !home.exists() {
        return Ok(());
    }
    let saved =
        read_managed_projection_from_dir(home).ok_or("CODEX_LOCAL_ACCOUNT_PROJECTION_MISSING")?;
    let generation = saved
        .credential_token_generation
        .unwrap_or(saved.token_generation);
    reconcile_local_task_projection(
        &LocalTaskAccountProjection {
            account,
            generation,
        },
        home,
    )
    .await
}
