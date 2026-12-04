//! Local occurrences share the existing scheduler, with a durable queue and one worker.
use super::{environment, identity, runner, workflow, LocalTaskResult, ModelSource};
use crate::modules::{
    codex_account, codex_local_account_lease,
    codex_local_task_store::{EnqueueRequest, Occurrence, OccurrenceState as State, Store},
    codex_wakeup::{self as wakeup, CodexWakeupState, CodexWakeupTask as Task},
    logger,
};
use fs2::FileExt;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, LazyLock, Mutex,
    },
    time::Duration,
};
use tauri::{AppHandle, Emitter};

static WORKING: AtomicBool = AtomicBool::new(false);
static STOPPING: AtomicBool = AtomicBool::new(false);
static CONFIRMING: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(|| Mutex::new(HashSet::new()));

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}
fn root() -> Result<PathBuf, String> {
    crate::modules::account::get_data_dir()?
        .canonicalize()
        .map_err(|error| format!("CODEX_LOCAL_DATA_DIRECTORY_UNAVAILABLE:{error}"))
}
fn store() -> Result<Store, String> {
    Ok(Store::new(root()?.join("codex_local_runs.sqlite")))
}
fn run_dir(id: &str) -> Result<PathBuf, String> {
    // Only generated UUIDs become path components.
    let id = uuid::Uuid::parse_str(id).map_err(|_| "CODEX_LOCAL_RUN_ID_INVALID")?;
    Ok(root()?.join("codex_task_runs").join(id.to_string()))
}
fn scope(id: &str) -> String {
    format!("codex-local-task:{id}")
}
fn lock(path: &Path) -> Result<Option<fs::File>, String> {
    fs::create_dir_all(path.parent().ok_or("CODEX_LOCAL_LOCK_PATH")?).map_err(|e| e.to_string())?;
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
        .map_err(|e| e.to_string())?;
    match file.try_lock_exclusive() {
        Ok(()) => Ok(Some(file)),
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}

pub(crate) fn task_revision(task: &Task) -> String {
    let material = json!({
        "backend":task.execution_backend, "local":task.local_execution,
        "accounts":task.account_ids, "pool":task.use_api_service_pool,
        "prompt":task.prompt, "model":task.model, "effort":task.model_reasoning_effort,
        "schedule":task.schedule, "mode":task.execution_mode, "confirmTimeout":task.confirm_timeout_minutes,
    });
    format!("{:x}", Sha256::digest(material.to_string().as_bytes()))
}
fn snapshot(occurrence: &Occurrence) -> Result<Task, String> {
    serde_json::from_value(occurrence.payload["task"].clone()).map_err(|e| e.to_string())
}
fn account_revision(task: &Task) -> Result<String, String> {
    let config = task
        .local_execution
        .as_ref()
        .ok_or("CODEX_LOCAL_CONFIG_REQUIRED")?;
    if !config.uses_account() {
        let mut material = json!({"source":config.model_source});
        if matches!(config.model_source, Some(ModelSource::LocalConfig)) {
            let auth = codex_account::read_configured_codex_auth_value(&config.source_home())?;
            material["identity"] = auth
                .map(|auth| {
                    json!({
                        "mode":auth["auth_mode"], "account":auth["tokens"]["account_id"],
                        "apiKey":auth["OPENAI_API_KEY"],
                    })
                })
                .unwrap_or(serde_json::Value::Null);
        } else if let Some(ModelSource::ApiServicePool { api_key_id }) = &config.model_source {
            material["pool"] =
                crate::modules::codex_local_access::local_task_pool_scope(api_key_id.as_deref())?;
        }
        return Ok(format!(
            "{:x}",
            Sha256::digest(material.to_string().as_bytes())
        ));
    }
    let id = task
        .account_ids
        .first()
        .ok_or("CODEX_LOCAL_SINGLE_ACCOUNT_REQUIRED")?;
    let account = codex_account::load_account(id).ok_or("CODEX_LOCAL_ACCOUNT_MISSING")?;
    let fields = serde_json::to_value(&account).map_err(|error| error.to_string())?;
    let mut material = serde_json::Map::new();
    // Public account serialization redacts/renames the proxy. Hash the actual
    // policy in memory; only the resulting fingerprint is retained.
    material.insert(
        "proxyPolicy".into(),
        json!({
            "url":account.egress_proxy_url,
            "disabled":account.egress_proxy_disabled,
            "clientDefaults":account.egress_proxy_client_defaults,
        }),
    );
    for key in [
        "id",
        "auth_mode",
        "api_base_url",
        "api_provider_mode",
        "api_provider_id",
        "api_wire_api",
        "api_auth_scheme",
        "bound_oauth_account_id",
        "account_id",
        "user_id",
        "organization_id",
        "token_source_mode",
        "api_instance_access_mode",
        "api_model_catalog",
        "api_sync_model_catalog_to_codex",
    ] {
        material.insert(key.into(), fields[key].clone());
    }
    Ok(format!(
        "{:x}",
        Sha256::digest(serde_json::Value::Object(material).to_string().as_bytes())
    ))
}
fn valid_snapshot(state: &CodexWakeupState, occurrence: &Occurrence) -> bool {
    state
        .tasks
        .iter()
        .find(|task| task.id == occurrence.task_id)
        .is_some_and(|task| {
            wakeup::is_local_task(task)
                && task_revision(task) == occurrence.revision
                && (occurrence.trigger_type == "manual" || (state.enabled && task.enabled))
        })
}
fn validate_runtime_snapshot(task: &Task, occurrence: &Occurrence) -> Result<(), String> {
    let config = task
        .local_execution
        .as_ref()
        .ok_or("CODEX_LOCAL_CONFIG_REQUIRED")?;
    wakeup::validate_local_working_directory(&config.working_directory)?;
    if environment::configuration_revision(config)?
        != occurrence.payload["runtimeRevision"].as_str().unwrap_or("")
    {
        return Err("CODEX_LOCAL_RUNTIME_CONFIGURATION_CHANGED".into());
    }
    if account_revision(task)? != occurrence.payload["accountRevision"].as_str().unwrap_or("") {
        return Err("CODEX_LOCAL_ACCOUNT_CONFIGURATION_CHANGED".into());
    }
    Ok(())
}
fn task_result(execution: &str, reason: Option<String>) -> LocalTaskResult {
    LocalTaskResult {
        execution_status: execution.into(),
        business_status: "not_evaluated".into(),
        evidence_level: "none".into(),
        tool_count: 0,
        blocked_reason: reason,
    }
}
fn record(
    occurrence: &Occurrence,
    task: &Task,
    result: LocalTaskResult,
) -> wakeup::CodexWakeupHistoryItem {
    let account_id = identity::selected_account(task)
        .map(str::to_owned)
        .unwrap_or_else(|| {
            if matches!(
                task.local_execution
                    .as_ref()
                    .and_then(|c| c.model_source.as_ref()),
                Some(ModelSource::ApiServicePool { .. })
            ) {
                "api_service_pool"
            } else {
                "local_config"
            }
            .into()
        });
    let account = codex_account::load_account(&account_id);
    wakeup::CodexWakeupHistoryItem {
        id: occurrence.id.clone(),
        run_id: occurrence.id.clone(),
        timestamp: now() * 1000,
        trigger_type: if occurrence.trigger_type == "manual" {
            "manual_task"
        } else {
            &occurrence.trigger_type
        }
        .into(),
        task_id: Some(task.id.clone()),
        task_name: Some(task.name.clone()),
        account_id: account_id.clone(),
        account_email: account.map(|account| account.email).unwrap_or_default(),
        account_context_text: task
            .local_execution
            .as_ref()
            .filter(|c| !c.uses_account())
            .map(|_| {
                if account_id == "api_service_pool" {
                    "API 服务账号池"
                } else {
                    "本机 Codex 配置"
                }
                .into()
            }),
        success: result.execution_status == "completed" && result.business_status == "completed",
        http_status: None,
        prompt: task.prompt.clone(),
        model: task.model.clone(),
        model_display_name: task.model_display_name.clone(),
        model_reasoning_effort: task.model_reasoning_effort.clone(),
        reply: None,
        error: result.blocked_reason.clone(),
        quota_refresh_error: None,
        duration_ms: None,
        cli_path: None,
        quota_before: None,
        quota_after: None,
        local_result: Some(result),
    }
}
fn emit(
    app: Option<&AppHandle>,
    occurrence: &Occurrence,
    item: &wakeup::CodexWakeupHistoryItem,
    phase: &str,
    done: bool,
) {
    if let Some(app) = app {
        let _ = app.emit(
            wakeup::PROGRESS_EVENT,
            wakeup::CodexWakeupProgressPayload {
                run_id: occurrence.id.clone(),
                trigger_type: item.trigger_type.clone(),
                task_id: Some(occurrence.task_id.clone()),
                task_name: item.task_name.clone(),
                total: 1,
                completed: usize::from(done),
                success_count: usize::from(done && item.success),
                failure_count: usize::from(done && !item.success),
                running: !done,
                phase: phase.into(),
                account_ids: None,
                current_account_id: Some(item.account_id.clone()),
                item: Some(item.clone()),
            },
        );
        let _ = app.emit("codex://wakeup-task-finished", ());
    }
}
fn persist(
    occurrence: &Occurrence,
    item: &wakeup::CodexWakeupHistoryItem,
    finished: bool,
) -> Result<(), String> {
    let store = store()?;
    let current = store
        .get(&occurrence.id)?
        .ok_or("CODEX_LOCAL_RUN_MISSING")?;
    if !finished
        && item
            .local_result
            .as_ref()
            .is_some_and(|result| result.execution_status != current.state.as_str())
    {
        return Ok(());
    }
    if store.list_unfinished()?.iter().any(|run| {
        run.task_id == occurrence.task_id
            && run.id != occurrence.id
            && matches!(run.state, State::Preparing | State::Running)
    }) {
        return Ok(());
    }
    wakeup::update_local_task_result(&occurrence.task_id, &occurrence.revision, item, finished)
}
fn finish(
    app: Option<&AppHandle>,
    occurrence: &Occurrence,
    task: &Task,
    result: LocalTaskResult,
    reply: Option<String>,
    duration: u64,
) -> Result<(), String> {
    let mut item = record(occurrence, task, result);
    item.reply = reply;
    item.duration_ms = Some(duration);
    let store = store()?;
    if let Some(saved) = store
        .outcome(&occurrence.id)?
        .map(|outcome| serde_json::from_value(outcome).map_err(|error| error.to_string()))
        .transpose()?
    {
        // The database is the durable source of truth. Re-publish its exact
        // content when a prior attempt already committed the outcome but the
        // filesystem artifact or history write was interrupted.
        return publish(app, occurrence, &saved);
    }
    let next = match item
        .local_result
        .as_ref()
        .map(|result| result.execution_status.as_str())
    {
        Some("completed") => State::Completed,
        Some("cancelled") => State::Cancelled,
        Some("timed_out") => State::TimedOut,
        Some("invalidated") => State::Invalidated,
        Some("interrupted") => State::Interrupted,
        _ => State::Failed,
    };
    // A cancellation/invalidation may win the CAS after CLI exit. Preserve
    // that execution state and its actual business receipts, then publish.
    for _ in 0..2 {
        let state = store
            .get(&occurrence.id)?
            .ok_or("CODEX_LOCAL_RUN_MISSING")?
            .state;
        if matches!(
            state,
            State::Cancelled | State::TimedOut | State::Invalidated
        ) {
            if let Some(result) = &mut item.local_result {
                result.execution_status = state.as_str().into();
            }
            item.success = false;
        }
        let outcome = serde_json::to_value(&item).map_err(|error| error.to_string())?;
        if matches!(
            state,
            State::Queued | State::PendingConfirmation | State::Preparing | State::Running
        ) {
            if !store.finish_with_outcome(
                &occurrence.id,
                &[state],
                next,
                item.error.as_deref(),
                &outcome,
                now(),
            )? {
                continue;
            }
        } else {
            store.save_outcome(&occurrence.id, &outcome, now())?;
        }
        return publish(app, occurrence, &item);
    }
    Err("CODEX_LOCAL_FINISH_STATE_CHANGED".into())
}
fn publish(
    app: Option<&AppHandle>,
    occurrence: &Occurrence,
    item: &wakeup::CodexWakeupHistoryItem,
) -> Result<(), String> {
    let directory = run_dir(&occurrence.id)?;
    fs::create_dir_all(&directory).map_err(|error| error.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))
            .map_err(|error| error.to_string())?;
    }
    crate::modules::atomic_write::write_string_atomic(
        &directory.join("outcome.json"),
        &serde_json::to_string(item).map_err(|error| error.to_string())?,
    )?;
    // History IDs are stable for retries of local result persistence.
    wakeup::add_history_items(vec![item.clone()])?;
    persist(occurrence, item, true)?;
    store()?.mark_outcome_published(&occurrence.id, now())?;
    emit(app, occurrence, item, "account_completed", true);
    Ok(())
}

/// Existing due calculations are reused, but local interval admission has its
/// own watermark and coalesces elapsed periods in one event.
pub fn current_due_at(
    task: &Task,
    now: chrono::DateTime<chrono::Local>,
) -> Result<Option<i64>, String> {
    let watermark = store()?.watermark(&task.id)?;
    Ok(due_with_watermark(task, now, watermark))
}
fn due_with_watermark(
    task: &Task,
    now: chrono::DateTime<chrono::Local>,
    watermark: Option<i64>,
) -> Option<i64> {
    let mut projected = task.clone();
    projected.last_run_at = watermark;
    if task.schedule.kind == "interval" {
        let interval = i64::from(task.schedule.interval_hours.unwrap_or(4).max(1)) * 3600;
        let anchor = projected.last_run_at.unwrap_or(task.created_at);
        let elapsed = now.timestamp().saturating_sub(anchor);
        return (elapsed >= interval).then(|| anchor + elapsed / interval * interval);
    }
    crate::modules::codex_wakeup_scheduler::current_due_at(&projected, now)
}
pub(crate) fn next_interval_at(task: &Task) -> Result<i64, String> {
    Ok(store()?.watermark(&task.id)?.unwrap_or(task.created_at)
        + i64::from(task.schedule.interval_hours.unwrap_or(4).max(1)) * 3600)
}

enum Admission {
    Queued(Occurrence),
    Failed {
        occurrence: Occurrence,
        task: Task,
        error: String,
    },
}

fn should_record_automatic_admission_failure(error: &str) -> bool {
    (error.starts_with("CODEX_LOCAL_") || error == "CODEX_CONFIRMATION_MODE_INVALID")
        && !matches!(
            error,
            "CODEX_LOCAL_TASK_MISSING"
                | "CODEX_LOCAL_BACKEND_CHANGED"
                | "CODEX_LOCAL_TASK_DISABLED"
                | "CODEX_LOCAL_SHUTTING_DOWN"
        )
}

pub async fn enqueue(
    app: Option<&AppHandle>,
    task_id: &str,
    trigger: &str,
    requested_id: Option<String>,
    due: Option<i64>,
) -> Result<wakeup::CodexWakeupBatchResult, String> {
    if STOPPING.load(Ordering::SeqCst) {
        return Err("CODEX_LOCAL_SHUTTING_DOWN".into());
    }
    let task_id = task_id.to_string();
    let trigger = trigger.to_string();
    let manual = trigger == "manual_task";
    let occurrence = wakeup::run_state_task(move || {
        let state = wakeup::load_state_for_scheduler()?;
        let task = state
            .tasks
            .iter()
            .find(|task| task.id == task_id)
            .ok_or("CODEX_LOCAL_TASK_MISSING")?;
        if !wakeup::is_local_task(task) {
            return Err("CODEX_LOCAL_BACKEND_CHANGED".into());
        }
        if !manual && (!state.enabled || !task.enabled) {
            return Err("CODEX_LOCAL_TASK_DISABLED".into());
        }
        let due_at = due.unwrap_or_else(now);
        let kind = if manual {
            "manual"
        } else if trigger == "startup" {
            "startup"
        } else {
            "scheduled"
        };
        let key = match kind {
            "manual" => format!(
                "manual:{}",
                requested_id
                    .filter(|id| uuid::Uuid::parse_str(id).is_ok())
                    .unwrap_or_else(|| uuid::Uuid::new_v4().to_string())
            ),
            "startup" => format!("startup:{}:{due_at}", std::process::id()),
            _ => format!("scheduled:{due_at}"),
        };
        let failure = |error: String| -> Result<Admission, String> {
            if manual || !should_record_automatic_admission_failure(&error) {
                return Err(error);
            }
            let admission = store()?.enqueue(EnqueueRequest {
                task_id: task.id.clone(),
                trigger_key: key.clone(),
                trigger_type: kind.into(),
                due_at,
                revision: task_revision(task),
                payload: json!({
                    "task": task,
                    "admissionError": error,
                }),
                requires_confirmation: false,
                now: now(),
            })?;
            // Duplicate or coalesced admission observes existing work. A later
            // configuration failure must not terminate that occurrence.
            if !admission.created {
                return Ok(Admission::Queued(admission.occurrence));
            }
            Ok(Admission::Failed {
                occurrence: admission.occurrence,
                task: task.clone(),
                error,
            })
        };
        if let Err(error) = wakeup::validate_execution_backend(task) {
            return failure(error);
        }
        let config = match task.local_execution.as_ref() {
            Some(config) => config,
            None => return failure("CODEX_LOCAL_CONFIG_REQUIRED".into()),
        };
        let runtime_revision = match environment::configuration_revision(config) {
            Ok(revision) => revision,
            Err(error) => return failure(error),
        };
        let account_revision = match account_revision(task) {
            Ok(revision) => revision,
            Err(error) => return failure(error),
        };
        let admission = store()?.enqueue(EnqueueRequest {
            task_id: task.id.clone(),
            trigger_key: key,
            trigger_type: kind.into(),
            due_at,
            revision: task_revision(task),
            payload: json!({"task":task,"runtimeRevision":runtime_revision,
                "accountRevision":account_revision}),
            requires_confirmation: !manual && task.execution_mode.as_deref() == Some("confirm"),
            now: now(),
        })?;
        Ok(Admission::Queued(admission.occurrence))
    })
    .await?;
    let (occurrence, prefinished, existing_item) = match occurrence {
        Admission::Queued(occurrence) => (occurrence, false, None),
        Admission::Failed {
            occurrence,
            task,
            error,
        } => {
            let terminal = !matches!(
                occurrence.state,
                State::Queued | State::PendingConfirmation | State::Preparing | State::Running
            );
            let existing_item = if terminal {
                fs::read(run_dir(&occurrence.id)?.join("outcome.json"))
                    .ok()
                    .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            } else {
                None
            };
            if existing_item.is_none() {
                finish(
                    app,
                    &occurrence,
                    &task,
                    task_result("failed", Some(error)),
                    None,
                    0,
                )?;
            }
            (
                store()?
                    .get(&occurrence.id)?
                    .ok_or("CODEX_LOCAL_RUN_MISSING")?,
                true,
                existing_item,
            )
        }
    };
    let occurrence = store()?
        .get(&occurrence.id)?
        .ok_or("CODEX_LOCAL_RUN_MISSING")?;
    let task = snapshot(&occurrence)?;
    let item = existing_item
        .or_else(|| {
            fs::read(run_dir(&occurrence.id).ok()?.join("outcome.json"))
                .ok()
                .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        })
        .unwrap_or_else(|| {
            record(
                &occurrence,
                &task,
                task_result(occurrence.state.as_str(), occurrence.reason.clone()),
            )
        });
    if !prefinished {
        persist(&occurrence, &item, false)?;
    }
    let terminal = !matches!(
        occurrence.state,
        State::Queued | State::PendingConfirmation | State::Preparing | State::Running
    );
    let batch = wakeup::CodexWakeupBatchResult {
        run_id: occurrence.id.clone(),
        runtime: wakeup::get_cli_status(),
        success_count: usize::from(terminal && item.success),
        failure_count: usize::from(terminal && !item.success),
        records: vec![item],
    };
    tick(app);
    Ok(batch)
}

/// Called under the existing task-state lock, before publishing configuration.
pub fn invalidate_changed_tasks(state: &CodexWakeupState) -> Result<(), String> {
    let store = store()?;
    for occurrence in store.list_unfinished()? {
        if valid_snapshot(state, &occurrence) {
            continue;
        }
        let changed = store.transition(
            &occurrence.id,
            &[
                State::Queued,
                State::PendingConfirmation,
                State::Preparing,
                State::Running,
            ],
            State::Invalidated,
            Some("CODEX_LOCAL_CONFIGURATION_CHANGED_OR_DISABLED"),
            now(),
        )?;
        wakeup::cancel_wakeup_scope(&scope(&occurrence.id))?;
        if changed && matches!(occurrence.state, State::Queued | State::PendingConfirmation) {
            tauri::async_runtime::spawn_blocking(move || {
                if let Ok(task) = snapshot(&occurrence) {
                    let _ = finish(
                        crate::get_app_handle(),
                        &occurrence,
                        &task,
                        task_result(
                            "invalidated",
                            Some("CODEX_LOCAL_CONFIGURATION_CHANGED_OR_DISABLED".into()),
                        ),
                        None,
                        0,
                    );
                }
            });
        }
    }
    Ok(())
}

fn confirm(app: Option<AppHandle>, occurrence: Occurrence) {
    let inserted = CONFIRMING
        .lock()
        .map(|mut ids| ids.insert(occurrence.id.clone()))
        .unwrap_or(false);
    if !inserted {
        return;
    }
    tauri::async_runtime::spawn(async move {
        let result = async {
            let Some(_lease) = lock(&run_dir(&occurrence.id)?.join("confirmation.lock"))? else {
                return Ok(());
            };
            let task = snapshot(&occurrence)?;
            let cancel = wakeup::resolve_cancel_flag(Some(&scope(&occurrence.id)))?
                .ok_or("CODEX_LOCAL_CANCEL_FLAG")?;
            crate::modules::codex_wakeup_confirmation::dispatch(
                app.as_ref(),
                &task,
                true,
                cancel,
                async {
                    let state = wakeup::load_state_for_scheduler()?;
                    if !valid_snapshot(&state, &occurrence) {
                        return Err("CODEX_LOCAL_CONFIRMATION_STALE".into());
                    }
                    let config = task
                        .local_execution
                        .as_ref()
                        .ok_or("CODEX_LOCAL_CONFIG_REQUIRED")?;
                    if environment::configuration_revision(config)?
                        != occurrence.payload["runtimeRevision"].as_str().unwrap_or("")
                    {
                        return Err("CODEX_LOCAL_RUNTIME_CONFIGURATION_CHANGED".into());
                    }
                    if !store()?.approve(&occurrence.id, &occurrence.revision, now())? {
                        return Err("CODEX_LOCAL_CONFIRMATION_STALE".into());
                    }
                    Ok(())
                },
            )
            .await
        }
        .await;
        if let Err(error) = result {
            if let Ok(store) = store() {
                let _ = store.cancel(&occurrence.id, &error, now());
            }
            if let Ok(task) = snapshot(&occurrence) {
                let _ = finish(
                    app.as_ref(),
                    &occurrence,
                    &task,
                    task_result("cancelled", Some(error)),
                    None,
                    0,
                );
            }
        }
        if let Ok(mut ids) = CONFIRMING.lock() {
            ids.remove(&occurrence.id);
        }
        // The scheduler tick will dispatch the newly approved run.
        let _ = wakeup::release_wakeup_scope(&scope(&occurrence.id));
    });
}

pub fn tick(app: Option<&AppHandle>) {
    if STOPPING.load(Ordering::SeqCst) {
        return;
    }
    let waiting = store().and_then(|store| store.list_waiting());
    match waiting {
        Ok(waiting) => {
            for occurrence in waiting
                .into_iter()
                .filter(|run| run.state == State::PendingConfirmation)
            {
                confirm(app.cloned(), occurrence);
            }
        }
        Err(error) => logger::log_warn(&format!("[CodexLocalTask] Queue: {error}")),
    }
    if WORKING.swap(true, Ordering::SeqCst) {
        return;
    }
    let app = app.cloned();
    tauri::async_runtime::spawn(async move {
        struct Working;
        impl Drop for Working {
            fn drop(&mut self) {
                WORKING.store(false, Ordering::SeqCst);
            }
        }
        let _working = Working;
        if let Err(error) = work(app.as_ref()).await {
            logger::log_warn(&format!("[CodexLocalTask] Worker: {error}"));
        }
    });
}

async fn work(app: Option<&AppHandle>) -> Result<(), String> {
    let Some(_worker) = lock(&root()?.join("codex_local_worker.lock"))? else {
        return Ok(());
    };
    let store = store()?;
    // An orphaned supervisor can outlive its host's flock during cleanup. It
    // still consumes the single local worker even if its occurrence was cancelled.
    for occurrence in store.list_unfinished()? {
        if runner::owned_supervisor_alive(&run_dir(&occurrence.id)?) {
            return Ok(());
        }
    }
    for (id, outcome) in store.pending_outcomes()? {
        let occurrence = store.get(&id)?.ok_or("CODEX_LOCAL_RUN_MISSING")?;
        let item = serde_json::from_value(outcome).map_err(|error| error.to_string())?;
        publish(app, &occurrence, &item)?;
    }
    // No other worker exists. Recover missing results, including a crash after
    // cancellation closed admission but before the worker saved its outcome.
    // Never replay started work or clear its external-effect review hold.
    for occurrence in store.list_recoverable()? {
        if runner::owned_supervisor_alive(&run_dir(&occurrence.id)?) {
            continue;
        }
        let task = snapshot(&occurrence)?;
        let was_started = matches!(occurrence.state, State::Preparing | State::Running);
        let needs_review = was_started || occurrence.reconciliation_required;
        finish(
            app,
            &occurrence,
            &task,
            LocalTaskResult {
                execution_status: if was_started {
                    "interrupted"
                } else {
                    occurrence.state.as_str()
                }
                .into(),
                business_status: if needs_review {
                    "unknown"
                } else {
                    "not_evaluated"
                }
                .into(),
                evidence_level: "none".into(),
                tool_count: 0,
                blocked_reason: occurrence.reason.clone().or_else(|| {
                    needs_review
                        .then(|| "CODEX_LOCAL_RUN_INTERRUPTED_RECONCILIATION_REQUIRED".into())
                }),
            },
            None,
            0,
        )?;
    }
    loop {
        if STOPPING.load(Ordering::SeqCst) {
            return Ok(());
        }
        let mut selected = None;
        for occurrence in store.list_dispatchable()? {
            let state = wakeup::load_state_for_scheduler()?;
            if !valid_snapshot(&state, &occurrence) {
                let task = snapshot(&occurrence)?;
                finish(
                    app,
                    &occurrence,
                    &task,
                    task_result(
                        "invalidated",
                        Some("CODEX_LOCAL_CONFIGURATION_CHANGED_OR_DISABLED".into()),
                    ),
                    None,
                    0,
                )?;
                continue;
            }
            let task = snapshot(&occurrence)?;
            let Some(task_lease) = wakeup::try_task_run_lease(&task.id)? else {
                continue;
            };
            let account_lease = match identity::acquire(&task) {
                Ok(Some(lease)) => lease,
                Ok(None) => continue,
                Err(error) => {
                    finish(
                        app,
                        &occurrence,
                        &task,
                        task_result("failed", Some(error)),
                        None,
                        0,
                    )?;
                    continue;
                }
            };
            if !store.transition(
                &occurrence.id,
                &[State::Queued],
                State::Preparing,
                None,
                now(),
            )? {
                continue;
            }
            selected = Some((occurrence, task, task_lease, account_lease));
            break;
        }
        let Some((occurrence, task, _task_lease, account_lease)) = selected else {
            return Ok(());
        };
        let directory = run_dir(&occurrence.id)?;
        fs::create_dir_all(&directory).map_err(|error| error.to_string())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))
                .map_err(|error| error.to_string())?;
        }
        account_lease.bind_run_directory(&directory)?;
        let cancel = wakeup::resolve_cancel_flag(Some(&scope(&occurrence.id)))?
            .ok_or("CODEX_LOCAL_CANCEL_FLAG")?;
        let started = tokio::time::Instant::now();
        let config = task
            .local_execution
            .as_ref()
            .ok_or("CODEX_LOCAL_CONFIG_REQUIRED")?;
        let deadline = started + Duration::from_secs(config.timeout_seconds);
        let preparing = record(&occurrence, &task, task_result("preparing", None));
        persist(&occurrence, &preparing, false)?;
        emit(app, &occurrence, &preparing, "account_started", false);
        let execution = execute(
            &store,
            &occurrence,
            &task,
            &directory,
            cancel.clone(),
            deadline,
            app,
        )
        .await;
        let (mut result, reply, interrupted) = match execution {
            Ok(output) => (output.result, Some(output.reply), output.interrupted),
            Err(error) => {
                let interrupted = directory.join("process.json").exists()
                    || error.contains("RECONCILE")
                    || error.contains("AUTH_SYNC");
                (
                    LocalTaskResult {
                        execution_status: if cancel.load(Ordering::SeqCst) {
                            "cancelled"
                        } else if tokio::time::Instant::now() >= deadline {
                            "timed_out"
                        } else {
                            "failed"
                        }
                        .into(),
                        business_status: if interrupted { "unknown" } else { "blocked" }.into(),
                        evidence_level: "none".into(),
                        tool_count: 0,
                        blocked_reason: Some(error),
                    },
                    None,
                    interrupted,
                )
            }
        };
        let current = store
            .get(&occurrence.id)?
            .ok_or("CODEX_LOCAL_RUN_MISSING")?;
        if matches!(
            current.state,
            State::Invalidated | State::Cancelled | State::TimedOut
        ) {
            result.execution_status = current.state.as_str().into();
        }
        if interrupted {
            if !matches!(
                result.execution_status.as_str(),
                "cancelled" | "timed_out" | "invalidated"
            ) {
                result.execution_status = "interrupted".into();
            }
        }
        finish(
            app,
            &occurrence,
            &task,
            result,
            reply,
            started.elapsed().as_millis() as u64,
        )?;
        let known_not_started = fs::read(directory.join("process.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
            .is_some_and(|record| {
                record["state"] == "not_started" && record["cleanup_complete"] == true
            });
        if (!directory.join("launch.json").exists() || known_not_started)
            && !store
                .operations_for_run(&occurrence.id)?
                .iter()
                .any(|operation| {
                    matches!(
                        operation.state,
                        crate::modules::codex_local_task_store::OperationState::Prepared
                            | crate::modules::codex_local_task_store::OperationState::Sending
                            | crate::modules::codex_local_task_store::OperationState::Unknown
                    )
                })
        {
            // Preparation cancelled before any child or external operation,
            // with no credential-sync failure, has no business effect to replay.
            let outcome: wakeup::CodexWakeupHistoryItem = serde_json::from_slice(
                &fs::read(directory.join("outcome.json")).map_err(|error| error.to_string())?,
            )
            .map_err(|error| error.to_string())?;
            if !outcome
                .error
                .as_deref()
                .is_some_and(|error| error.contains("RECONCILE") || error.contains("AUTH_SYNC"))
            {
                store.resolve_interruption(&occurrence.id, now())?;
            }
        }
        let _ = wakeup::release_wakeup_scope(&scope(&occurrence.id));
        drop(account_lease);
    }
}

async fn settle_credential_preparation<T>(
    preparation: impl std::future::Future<Output = Result<T, String>>,
    cancel: Arc<AtomicBool>,
    deadline: tokio::time::Instant,
) -> Result<T, String> {
    tokio::pin!(preparation);
    let result = tokio::select! {
        biased;
        result = &mut preparation => result,
        _ = tokio::time::sleep_until(deadline) => {
            // Lock waiting observes cancellation. Once refresh has started,
            // retain its locks and await credential persistence before cleanup.
            cancel.store(true, Ordering::SeqCst);
            preparation.await
        },
    };
    // A ready preparation can win the biased select at an already expired
    // deadline. Its credentials are valid, but no subsequent CLI may start.
    if tokio::time::Instant::now() >= deadline {
        cancel.store(true, Ordering::SeqCst);
    }
    result
}

async fn execute(
    store: &Store,
    occurrence: &Occurrence,
    task: &Task,
    directory: &Path,
    cancel: Arc<AtomicBool>,
    deadline: tokio::time::Instant,
    app: Option<&AppHandle>,
) -> Result<runner::ExecutionOutput, String> {
    // Recheck legacy queued snapshots too, before starting any preparation.
    wakeup::validate_execution_backend(task)?;
    let config = task
        .local_execution
        .as_ref()
        .ok_or("CODEX_LOCAL_CONFIG_REQUIRED")?;
    if cancel.load(Ordering::SeqCst) {
        return Err("CODEX_LOCAL_CANCELLED_BEFORE_PREPARATION".into());
    }
    struct DeadlineWatch(tokio::task::JoinHandle<()>);
    impl Drop for DeadlineWatch {
        fn drop(&mut self) {
            self.0.abort();
        }
    }
    let watch_store = store.clone();
    let watch_id = occurrence.id.clone();
    let watch_cancel = cancel.clone();
    let watch = DeadlineWatch(tokio::spawn(async move {
        tokio::time::sleep_until(deadline).await;
        if watch_store
            .transition(
                &watch_id,
                &[State::Preparing, State::Running],
                State::TimedOut,
                Some("CODEX_LOCAL_WORK_DEADLINE_EXCEEDED"),
                now(),
            )
            .unwrap_or(false)
        {
            watch_cancel.store(true, Ordering::SeqCst);
        }
    }));
    wakeup::validate_local_working_directory(&config.working_directory)?;
    let readiness = environment::readiness(config);
    if !readiness.ready {
        return Err(format!(
            "CODEX_LOCAL_NOT_READY:{}",
            readiness
                .checks
                .into_iter()
                .filter(|check| !check.ready)
                .map(|check| check.name)
                .collect::<Vec<_>>()
                .join(",")
        ));
    }
    validate_runtime_snapshot(task, occurrence)?;
    let managed_home = root()?
        .join("codex_local_task_homes")
        .join(format!("{:x}", Sha256::digest(task.id.as_bytes())));
    let account = identity::selected_account(task)
        .map(|id| codex_account::load_account(id).ok_or("CODEX_LOCAL_ACCOUNT_MISSING"))
        .transpose()?;
    let mut projection = None;
    let mut account_model = None;
    let mut native_auth_owner = None;
    let mut invocation = match &config.model_source {
        Some(ModelSource::LocalConfig) => identity::Invocation::native(config),
        Some(ModelSource::ApiServicePool { api_key_id }) => {
            let (url, key, models) =
                crate::modules::codex_local_access::local_task_model_connection(
                    api_key_id.as_deref(),
                )
                .await?;
            if models.is_empty() {
                return Err("CODEX_LOCAL_POOL_MODEL_UNAVAILABLE".into());
            }
            if task
                .model
                .as_ref()
                .is_some_and(|model| !models.contains(model))
            {
                return Err("CODEX_LOCAL_POOL_MODEL_UNAVAILABLE".into());
            }
            let native = environment::read_config(config)?
                .get("model")
                .and_then(toml_edit::Item::as_str)
                .map(str::to_owned);
            let mut invocation =
                identity::Invocation::model_connection(config, &url, key, "bearer")?;
            invocation.default_model =
                native.filter(|model| models.contains(model)).or_else(|| {
                    models
                        .into_iter()
                        .find(|model| !model.contains("image") && !model.starts_with("sora"))
                });
            invocation
        }
        _ => {
            let account = account.as_ref().ok_or("CODEX_LOCAL_ACCOUNT_MISSING")?;
            let legacy_projection = config.model_source.is_none()
                && (config.profile_name.is_some()
                    || workflow::uses_managed_identity(config.workflow.as_deref()));
            if account.is_api_key_auth()
                && !legacy_projection
                && account
                    .api_wire_api
                    .as_deref()
                    .is_none_or(|wire| wire == "responses")
                && account.egress_proxy_url.is_none()
            {
                identity::Invocation::account(config, account)?
            } else if !legacy_projection {
                if !account.is_api_key_auth()
                    && codex_account::local_task_profile_account_id(&config.source_home())
                        .as_deref()
                        == Some(&account.id)
                {
                    native_auth_owner = Some(account.id.clone());
                    identity::Invocation::native_oauth(config)
                } else {
                    let model = crate::modules::codex_local_access::local_task_account_model(
                        &account.id,
                        directory,
                    )
                    .await?;
                    let mut invocation = identity::Invocation::model_connection(
                        config,
                        &model.url,
                        model.key.clone(),
                        "bearer",
                    )?;
                    invocation.default_model = account.api_model_catalog.first().cloned();
                    account_model = Some(model);
                    invocation
                }
            } else {
                environment::prepare_home(config, &managed_home)?;
                projection = Some(
                    settle_credential_preparation(
                        codex_account::prepare_local_task_projection(
                            &account.id,
                            &managed_home,
                            &cancel,
                        ),
                        cancel.clone(),
                        deadline,
                    )
                    .await?,
                );
                identity::Invocation::managed(&managed_home)
            }
        }
    };
    let home = invocation.home.clone();
    let body = async {
        if cancel.load(Ordering::SeqCst)
            || !valid_snapshot(&wakeup::load_state_for_scheduler()?, occurrence)
        {
            return Err("CODEX_LOCAL_CANCELLED_BEFORE_START".into());
        }
        if !store.transition(
            &occurrence.id,
            &[State::Preparing],
            State::Running,
            None,
            now(),
        )? {
            return Err("CODEX_LOCAL_START_INVALIDATED".into());
        }
        let adapter = tokio::time::timeout_at(
            deadline,
            workflow::start_for(
                config.workflow.as_deref(),
                store.clone(),
                occurrence.id.clone(),
                occurrence.revision.clone(),
                home.clone(),
                directory.to_path_buf(),
                PathBuf::from(&config.working_directory),
                cancel.clone(),
                config.tool_write_authorizations.clone(),
            ),
        )
        .await
        .map_err(|_| "CODEX_LOCAL_WORKFLOW_PREPARATION_TIMEOUT")??;
        if let Some(adapter) = &adapter {
            let entry = adapter.mcp_config();
            let mut table = toml_edit::InlineTable::new();
            table.insert(
                "command",
                entry["command"]
                    .as_str()
                    .ok_or("CODEX_LOCAL_WORKFLOW_COMMAND")?
                    .into(),
            );
            let mut args = toml_edit::Array::new();
            for arg in entry["args"]
                .as_array()
                .ok_or("CODEX_LOCAL_WORKFLOW_ARGS")?
            {
                args.push(arg.as_str().ok_or("CODEX_LOCAL_WORKFLOW_ARG")?);
            }
            table.insert("args", args.into());
            table.insert("required", true.into());
            table.insert("tool_timeout_sec", 140.into());
            invocation
                .overrides
                .push(format!("mcp_servers.cockpit_approval={table}"));
        }
        if cancel.load(Ordering::SeqCst)
            || !valid_snapshot(&wakeup::load_state_for_scheduler()?, occurrence)
        {
            if let Some(adapter) = adapter {
                let _ = adapter.shutdown().await;
            }
            return Err("CODEX_LOCAL_CANCELLED_BEFORE_START".into());
        }
        if let Err(error) = validate_runtime_snapshot(task, occurrence) {
            if let Some(adapter) = adapter {
                let _ = adapter.shutdown().await;
            }
            return Err(error);
        }
        let running = record(occurrence, task, task_result("running", None));
        persist(occurrence, &running, false)?;
        emit(app, occurrence, &running, "account_started", false);
        // Workflow adapters expose their own typed tools and receipt checks.
        // Business targets, decisions and completion criteria belong to the
        // saved task prompt so the local runner stays reusable.
        let prompt = task
            .prompt
            .as_deref()
            .unwrap_or(wakeup::DEFAULT_PROMPT)
            .to_string();
        let mut result = runner::execute(
            config,
            &invocation,
            directory,
            &prompt,
            task.model.as_deref(),
            task.model_reasoning_effort.as_deref(),
            cancel.clone(),
            deadline,
        )
        .await;
        if let Some(adapter) = adapter {
            let summary = adapter.shutdown().await?;
            if let Ok(output) = &mut result {
                apply_workflow_summary(output, &summary);
            }
        }
        result
    }
    .await;
    drop(watch);
    if let Some(model) = &mut account_model {
        model
            .shutdown()
            .await
            .map_err(|e| format!("CODEX_LOCAL_MODEL_TRANSPORT_CLEANUP_FAILED:{e}"))?;
    }
    // Credential reconciliation has a separate bounded cleanup allowance.
    let reconcile = tokio::time::timeout(Duration::from_secs(8), async {
        if let Some(projection) = &projection {
            codex_account::reconcile_local_task_projection(projection, &home).await
        } else if matches!(config.model_source, Some(ModelSource::LocalConfig))
            || native_auth_owner.is_some()
        {
            if let Some(id) = codex_account::local_task_profile_account_id(&home) {
                codex_account::reconcile_native_local_task(&home, &id).await?;
            }
            Ok(())
        } else {
            Ok(())
        }
    })
    .await;
    match reconcile {
        Ok(Ok(())) => {
            let cleanup_allowed = body.as_ref().is_ok_and(|output| !output.interrupted);
            if cleanup_allowed && projection.is_some() {
                if managed_home.exists() {
                    fs::remove_dir_all(&managed_home).map_err(|error| {
                        format!("CODEX_LOCAL_MANAGED_HOME_CLEANUP_FAILED:{error}")
                    })?;
                }
            }
            body
        }
        Ok(Err(error)) => Err(error),
        Err(_) => Err("CODEX_LOCAL_ACCOUNT_RECONCILE_TIMEOUT".into()),
    }
}

fn apply_workflow_summary(
    output: &mut runner::ExecutionOutput,
    summary: &workflow::WorkflowSummary,
) {
    output.result.tool_count = output.result.tool_count.max(summary.tool_count);
    if summary.unknown_operations > 0 {
        output.interrupted = true;
        output.result.business_status = "unknown".into();
    } else if summary.needs_attention {
        output.result.business_status = if summary.verified_writes > 0 {
            "partial"
        } else {
            "blocked"
        }
        .into();
    }
    if let Some(reason) = &summary.blocked_reason {
        output.result.blocked_reason = Some(reason.clone());
    }
    if summary.verified_writes > 0 {
        output.result.evidence_level = "target_verified".into();
    } else if summary.accepted_writes > 0 {
        output.result.evidence_level = "service_accepted".into();
    } else if summary.attempted_writes > 0 {
        output.result.evidence_level = "tool_observed".into();
    }
    // Full-inbox coverage is diagnostic only. Task scope comes from its
    // instructions; observing unrelated pending tasks cannot expand that scope.
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalRunReconciliation {
    pub resolved: bool,
    pub process_clear: bool,
    pub unknown_operations: u32,
    pub requires_manual_review: bool,
    pub artifact_directory: String,
    pub message: String,
}

pub async fn reconcile_run(
    run_id: String,
    effects_reviewed: bool,
) -> Result<LocalRunReconciliation, String> {
    let store = store()?;
    let occurrence = store.get(&run_id)?.ok_or("CODEX_LOCAL_RUN_MISSING")?;
    let directory = run_dir(&run_id)?;
    let mut result = LocalRunReconciliation {
        resolved: false,
        process_clear: false,
        unknown_operations: 0,
        requires_manual_review: false,
        artifact_directory: directory.to_string_lossy().into(),
        message: "正在检查本次执行的进程和操作回执。".into(),
    };
    let Some(_worker) = lock(&root()?.join("codex_local_worker.lock"))? else {
        result.message = "本地任务仍在运行，请等待其收尾后再核对。".into();
        return Ok(result);
    };
    if matches!(
        occurrence.state,
        State::Queued | State::PendingConfirmation | State::Preparing | State::Running
    ) || runner::owned_supervisor_alive(&directory)
    {
        result.message = "本次任务的进程仍在运行，或进程归属尚无法确认；暂不能恢复调度。".into();
        return Ok(result);
    }
    result.process_clear = true;
    let task = snapshot(&occurrence)?;
    let Some(_account) = identity::acquire(&task)? else {
        result.message = "该模型账号仍被另一次执行占用，请稍后核对。".into();
        return Ok(result);
    };
    let config = task
        .local_execution
        .as_ref()
        .ok_or("CODEX_LOCAL_CONFIG_REQUIRED")?;
    let managed_home = root()?
        .join("codex_local_task_homes")
        .join(format!("{:x}", Sha256::digest(task.id.as_bytes())));
    let home = if let Some(id) = identity::selected_account(&task) {
        let managed = config.model_source.is_none()
            && (config.profile_name.is_some()
                || workflow::uses_managed_identity(config.workflow.as_deref()));
        if managed {
            tokio::time::timeout(
                Duration::from_secs(8),
                codex_account::reconcile_interrupted_local_task_projection(id, &managed_home),
            )
            .await
            .map_err(|_| "CODEX_LOCAL_ACCOUNT_RECONCILE_TIMEOUT")??;
        } else if codex_account::local_task_profile_account_id(&config.source_home()).as_deref()
            == Some(id)
        {
            codex_account::reconcile_native_local_task(&config.source_home(), id).await?;
        }
        if managed {
            managed_home
        } else {
            config.source_home()
        }
    } else {
        if matches!(config.model_source, Some(ModelSource::LocalConfig)) {
            if let Some(id) = codex_account::local_task_profile_account_id(&config.source_home()) {
                codex_account::reconcile_native_local_task(&config.source_home(), &id).await?;
            }
        }
        config.source_home()
    };
    if !store.operations_for_run(&run_id)?.is_empty() {
        let summary = workflow::reconcile_for(
            config.workflow.as_deref(),
            store.clone(),
            run_id.clone(),
            home,
            PathBuf::from(&config.working_directory),
        )
        .await?;
        let Some(summary) = summary else {
            result.unknown_operations = store
                .operations_for_run(&run_id)?
                .iter()
                .filter(|operation| {
                    matches!(
                        operation.state,
                        crate::modules::codex_local_task_store::OperationState::Prepared
                            | crate::modules::codex_local_task_store::OperationState::Sending
                            | crate::modules::codex_local_task_store::OperationState::Unknown
                    )
                })
                .count() as u32;
            if result.unknown_operations > 0 {
                result.message =
                    "本地任务存在未完成的外部操作回执，当前工作流没有对应核对适配器。".into();
                return Ok(result);
            }
            return Ok(result);
        };
        result.unknown_operations = summary.unknown_operations
            + summary
                .accepted_writes
                .saturating_sub(summary.verified_writes);
        if result.unknown_operations > 0 {
            result.message = summary.blocked_reason.unwrap_or_else(|| {
                "仍有审批动作或评论缺少可核验的结果；已保留记录，不会重复提交。".into()
            });
            return Ok(result);
        }
    } else {
        result.unknown_operations = store
            .operations_for_run(&run_id)?
            .iter()
            .filter(|operation| {
                matches!(
                    operation.state,
                    crate::modules::codex_local_task_store::OperationState::Prepared
                        | crate::modules::codex_local_task_store::OperationState::Sending
                        | crate::modules::codex_local_task_store::OperationState::Unknown
                )
            })
            .count() as u32;
        if result.unknown_operations > 0 {
            result.message =
                "仍有结果不明的业务操作，需要先核对对应服务，不能解除调度暂停。".into();
            return Ok(result);
        }
    }
    if !occurrence.reconciliation_required {
        result.resolved = true;
        result.message = "本次执行无需继续核对；历史结果保持原样。".into();
        return Ok(result);
    }
    if !effects_reviewed {
        result.requires_manual_review = true;
        result.message = "进程已退出，已记录的业务操作没有未决回执。请检查此目录的 events.jsonl、result.json 和操作记录，确认实际外部动作后再恢复后续调度。终端及其他外部工具的动作需要人工核对。".into();
        return Ok(result);
    }
    crate::modules::atomic_write::write_string_atomic(
        &directory.join("reconciliation.json"),
        &json!({"runId":run_id,"effectsReviewed":true,"reviewedAt":now(),
            "method":"explicit_user_confirmation","processClear":true,"unknownOperations":0})
        .to_string(),
    )?;
    result.resolved = store.resolve_interruption(&run_id, now())?;
    result.message = if result.resolved {
        "已记录人工核对并解除后续调度暂停；本次历史结果保持原样。"
    } else {
        "执行状态已经变化，未解除暂停；请重新核对。"
    }
    .into();
    Ok(result)
}

pub fn has_active_runs() -> bool {
    WORKING.load(Ordering::SeqCst)
        || store()
            .and_then(|store| store.list_unfinished())
            .is_ok_and(|runs| {
                runs.iter().any(|run| {
                    matches!(
                        run.state,
                        State::Queued
                            | State::PendingConfirmation
                            | State::Preparing
                            | State::Running
                    )
                })
            })
}
pub fn cancel_scope(value: &str) -> Result<(), String> {
    let Some(id) = value.strip_prefix("codex-local-task:") else {
        return Ok(());
    };
    uuid::Uuid::parse_str(id).map_err(|_| "CODEX_LOCAL_RUN_ID_INVALID")?;
    let store = store()?;
    let occurrence = store.get(id)?;
    let changed = store.cancel(id, "CODEX_LOCAL_USER_CANCELLED", now())?;
    if changed {
        if let Some(occurrence) =
            occurrence.filter(|run| matches!(run.state, State::Queued | State::PendingConfirmation))
        {
            tauri::async_runtime::spawn_blocking(move || {
                if let Ok(task) = snapshot(&occurrence) {
                    let _ = finish(
                        crate::get_app_handle(),
                        &occurrence,
                        &task,
                        task_result("cancelled", Some("CODEX_LOCAL_USER_CANCELLED".into())),
                        None,
                        0,
                    );
                }
            });
        }
    }
    Ok(())
}
pub(crate) fn shutdown_timeout() -> Duration {
    crate::modules::codex_oauth::TOKEN_REFRESH_TIMEOUT + Duration::from_secs(12)
}

pub async fn shutdown() {
    STOPPING.store(true, Ordering::SeqCst);
    if let Ok(store) = store() {
        if let Ok(runs) = store.list_unfinished() {
            for run in runs {
                let _ = wakeup::cancel_wakeup_scope(&scope(&run.id));
            }
        }
    }
    // A refresh that has already reached the service must settle before the
    // normal process/credential cleanup allowance, including during app exit.
    let deadline = tokio::time::Instant::now() + shutdown_timeout();
    while WORKING.load(Ordering::SeqCst) && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn tool_admitted_without_completion_keeps_possible_effects_on_cli_failure() {
        use std::os::unix::fs::PermissionsExt;
        let _environment = crate::modules::test_support::env_lock().lock().unwrap();
        let fixture = Fixture::new();
        let cli = fixture._temporary.path().join("fixture-cli");
        fs::write(
            &cli,
            r#"#!/bin/sh
for arg in "$@"; do
  if [ "$arg" = "--version" ]; then echo 'codex-cli 0.170.0'; exit 0; fi
done
echo '{"type":"turn.started"}'
echo '{"type":"item.started","item":{"id":"command","type":"command_execution"}}'
echo 'fixture effect' > started-effect
echo 'Error: fixture CLI failed after admitting a command' >&2
exit 17
"#,
        )
        .unwrap();
        fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();
        wakeup::save_runtime_config(&wakeup::CodexWakeupRuntimeConfig {
            codex_cli_path: Some(cli.to_string_lossy().into()),
            node_path: Some(
                environment::find_command("node")
                    .unwrap()
                    .to_string_lossy()
                    .into(),
            ),
        })
        .unwrap();
        let config = fixture.task.local_execution.as_ref().unwrap();
        let output = runner::execute(
            config,
            &identity::Invocation::native(config),
            &fixture._temporary.path().join("run"),
            "Harmless failure-boundary fixture",
            None,
            None,
            Arc::new(AtomicBool::new(false)),
            tokio::time::Instant::now() + Duration::from_secs(10),
        )
        .await
        .unwrap();
        assert!(fixture._temporary.path().join("started-effect").exists());
        assert_eq!(
            output.result.tool_count, 0,
            "The command never reported completion"
        );
        assert_eq!(output.result.business_status, "unknown");
        assert!(
            output.interrupted,
            "An admitted command may have acted before its completion event"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn failed_tool_calls_cannot_substantiate_a_completed_report() {
        let _environment = crate::modules::test_support::env_lock().lock().unwrap();
        for (item, expected_business) in [
            (
                json!({"type":"command_execution","status":"completed","exit_code":9}),
                "unknown",
            ),
            (
                json!({"type":"command_execution","status":"failed","exit_code":0}),
                "unknown",
            ),
            (
                json!({"type":"mcp_tool_call","status":"failed","error":{"message":"fixture failure"}}),
                "unknown",
            ),
            (
                json!({"type":"mcp_tool_call","status":"completed","result":{"isError":true,"content":[]}}),
                "unknown",
            ),
            (
                json!({"type":"command_execution","status":"completed","exit_code":0}),
                "completed",
            ),
            (
                json!({"type":"mcp_tool_call","status":"completed","error":null,"result":{"content":[]}}),
                "completed",
            ),
        ] {
            let fixture = Fixture::new();
            let event = json!({"type":"item.completed","item":item});
            let report = json!({
                "business_status":"completed","summary":"Fixture reported completion",
                "completed":["fixture command"],"remaining":[],"blocked_reason":""
            });
            let message = json!({"type":"item.completed","item":{"type":"agent_message","text":report.to_string()}});
            fixture.configure_cli(&format!("echo '{event}'\necho '{message}'"));
            let config = fixture.task.local_execution.as_ref().unwrap();
            let output = runner::execute(
                config,
                &identity::Invocation::native(config),
                &fixture._temporary.path().join("run"),
                "Controlled tool result fixture",
                None,
                None,
                Arc::new(AtomicBool::new(false)),
                tokio::time::Instant::now() + Duration::from_secs(10),
            )
            .await
            .unwrap();
            assert_eq!(output.result.tool_count, 1);
            assert_eq!(output.result.business_status, expected_business, "{item}");
            if expected_business == "unknown" {
                assert_eq!(
                    output.result.blocked_reason.as_deref(),
                    Some("CODEX_LOCAL_TOOL_SUCCESS_UNVERIFIED")
                );
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn compatibility_data_alias_resolves_before_cli_output_paths() {
        let _environment = crate::modules::test_support::env_lock().lock().unwrap();
        let fixture = Fixture::new();
        let actual = root().unwrap().canonicalize().unwrap();
        let alias = fixture._temporary.path().join("compatibility alias");
        std::os::unix::fs::symlink(&actual, &alias).unwrap();
        std::env::set_var("COCKPIT_TOOLS_TEST_DATA_DIR", &alias);
        let run = run_dir(&uuid::Uuid::new_v4().to_string()).unwrap();
        assert!(
            run.starts_with(&actual),
            "CLI paths must not contain the data alias: {run:?}"
        );
        assert!(!run.starts_with(alias));
    }

    #[test]
    fn native_source_survives_account_pruning_and_excludes_profile_mutations() {
        let _environment = crate::modules::test_support::env_lock().lock().unwrap();
        let fixture = Fixture::new();
        let mut native = fixture.task.clone();
        native.account_ids.clear();
        native.local_execution.as_mut().unwrap().model_source = Some(ModelSource::LocalConfig);
        wakeup::save_state(&CodexWakeupState {
            enabled: true,
            tasks: vec![native.clone()],
            model_presets: vec![],
            model_preset_migrations: vec![],
        })
        .unwrap();
        let saved = wakeup::get_task(&native.id).unwrap().unwrap();
        assert!(saved.account_ids.is_empty());
        assert!(account_revision(&saved).is_ok());
        let source = saved.local_execution.as_ref().unwrap().source_home();
        let before = fs::read(source.join("config.toml")).unwrap();
        let lease = identity::acquire(&saved).unwrap().unwrap();
        assert!(
            codex_account::try_acquire_profile_mutation_lease(&source, "fixture-switch").is_err()
        );
        drop(lease);
        assert!(
            codex_account::try_acquire_profile_mutation_lease(&source, "fixture-switch").is_ok()
        );
        let lease = identity::acquire(&saved).unwrap().unwrap();
        let run = fixture._temporary.path().join("uncertain-native-run");
        fs::create_dir(&run).unwrap();
        fs::write(run.join("launch.json"), "{}").unwrap();
        lease.bind_run_directory(&run).unwrap();
        drop(lease);
        assert!(
            codex_account::try_acquire_profile_mutation_lease(&source, "fixture-switch").is_err()
        );
        fs::remove_file(run.join("launch.json")).unwrap();
        assert!(
            codex_account::try_acquire_profile_mutation_lease(&source, "fixture-switch").is_ok()
        );
        assert_eq!(fs::read(source.join("config.toml")).unwrap(), before);
    }

    #[tokio::test]
    async fn ready_preparation_after_expiry_still_closes_execution_admission() {
        let cancel = Arc::new(AtomicBool::new(false));
        let result = settle_credential_preparation(
            async { Ok::<_, String>("saved") },
            cancel.clone(),
            tokio::time::Instant::now() - Duration::from_millis(1),
        )
        .await
        .unwrap();
        assert_eq!(result, "saved");
        assert!(cancel.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn task_deadline_keeps_inflight_refresh_and_credential_lock_until_commit() {
        let cancel = Arc::new(AtomicBool::new(false));
        let committed = Arc::new(AtomicBool::new(false));
        let lease = Arc::new(tokio::sync::Mutex::new(()));
        let held = lease.clone().lock_owned().await;
        let (started, waiting) = tokio::sync::oneshot::channel();
        let (release, response) = tokio::sync::oneshot::channel();
        let saved = committed.clone();
        let preparation = async move {
            let _held = held;
            started.send(()).unwrap();
            response.await.unwrap();
            saved.store(true, Ordering::SeqCst);
            Ok::<_, String>("rotated credentials committed")
        };
        let flag = cancel.clone();
        let task = tokio::spawn(async move {
            settle_credential_preparation(
                preparation,
                flag,
                tokio::time::Instant::now() + Duration::from_millis(10),
            )
            .await
        });
        waiting.await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while !cancel.load(Ordering::SeqCst) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(
            !task.is_finished(),
            "expiry must not drop an in-flight refresh"
        );
        assert!(
            lease.try_lock().is_err(),
            "refresh ownership must remain held"
        );
        assert!(!committed.load(Ordering::SeqCst));
        release.send(()).unwrap();
        assert_eq!(
            task.await.unwrap().unwrap(),
            "rotated credentials committed"
        );
        assert!(committed.load(Ordering::SeqCst));
        assert!(lease.try_lock().is_ok());
    }

    #[test]
    fn unrelated_inbox_items_do_not_override_a_completed_scoped_task() {
        let mut output = runner::ExecutionOutput {
            reply: "requested target completed".into(),
            interrupted: false,
            result: LocalTaskResult {
                execution_status: "completed".into(),
                business_status: "completed".into(),
                evidence_level: "tool_observed".into(),
                tool_count: 2,
                blocked_reason: None,
            },
        };
        apply_workflow_summary(
            &mut output,
            &workflow::WorkflowSummary {
                attempted_writes: 2,
                accepted_writes: 2,
                verified_writes: 2,
                coverage_verified: false,
                ..workflow::WorkflowSummary::default()
            },
        );
        assert_eq!(output.result.business_status, "completed");
        assert_eq!(output.result.evidence_level, "target_verified");
        assert!(!output.interrupted);
        assert!(output.result.blocked_reason.is_none());
    }

    #[test]
    fn unverified_workflow_receipts_cannot_report_completed() {
        let mut output = runner::ExecutionOutput {
            reply: "approval action returned".into(),
            interrupted: false,
            result: LocalTaskResult {
                execution_status: "completed".into(),
                business_status: "completed".into(),
                evidence_level: "target_verified".into(),
                tool_count: 2,
                blocked_reason: None,
            },
        };
        apply_workflow_summary(
            &mut output,
            &workflow::WorkflowSummary {
                attempted_writes: 1,
                accepted_writes: 1,
                verified_writes: 0,
                coverage_verified: false,
                needs_attention: true,
                ..workflow::WorkflowSummary::default()
            },
        );
        assert_eq!(output.result.business_status, "blocked");
        assert_eq!(output.result.evidence_level, "service_accepted");
        assert!(!output.interrupted);
    }

    struct Fixture {
        _temporary: tempfile::TempDir,
        previous: Option<std::ffi::OsString>,
        task: Task,
    }
    impl Fixture {
        fn new() -> Self {
            let temporary = tempfile::tempdir().unwrap();
            let previous = std::env::var_os("COCKPIT_TOOLS_TEST_DATA_DIR");
            std::env::set_var("COCKPIT_TOOLS_TEST_DATA_DIR", temporary.path().join("data"));
            let account = codex_account::upsert_api_key_account(
                "sk-local-task-fixture".into(),
                None,
                None,
                None,
                None,
                vec![],
                Some(false),
                None,
                false,
                false,
                std::collections::HashMap::new(),
                None,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let mut task = task();
            task.account_ids = vec![account.id];
            task.local_execution.as_mut().unwrap().working_directory =
                temporary.path().to_string_lossy().into();
            let source = temporary.path().join("source");
            fs::create_dir(&source).unwrap();
            fs::write(source.join("config.toml"), "model='fixture'\n").unwrap();
            task.local_execution.as_mut().unwrap().config_source_home =
                Some(source.to_string_lossy().into());
            wakeup::save_state(&CodexWakeupState {
                enabled: true,
                tasks: vec![task.clone()],
                model_presets: vec![],
                model_preset_migrations: vec![],
            })
            .unwrap();
            let task = wakeup::get_task(&task.id).unwrap().unwrap();
            Self {
                _temporary: temporary,
                previous,
                task,
            }
        }
        fn occurrence(&self) -> Occurrence {
            store().unwrap().enqueue(EnqueueRequest {
                task_id: self.task.id.clone(), trigger_key: format!("manual:{}", uuid::Uuid::new_v4()),
                trigger_type: "manual".into(), due_at: now(), revision: task_revision(&self.task),
                payload: json!({"task":self.task,
                    "runtimeRevision":environment::configuration_revision(self.task.local_execution.as_ref().unwrap()).unwrap(),
                    "accountRevision":account_revision(&self.task).unwrap()}), requires_confirmation: false, now: now(),
            }).unwrap().occurrence
        }
        fn running(&self, occurrence: &Occurrence) {
            let store = store().unwrap();
            assert!(store
                .transition(
                    &occurrence.id,
                    &[State::Queued],
                    State::Preparing,
                    None,
                    now()
                )
                .unwrap());
            assert!(store
                .transition(
                    &occurrence.id,
                    &[State::Preparing],
                    State::Running,
                    None,
                    now()
                )
                .unwrap());
        }
        #[cfg(unix)]
        fn configure_cli(&self, body: &str) {
            use std::os::unix::fs::PermissionsExt;
            let cli = self._temporary.path().join("fixture-cli");
            fs::write(
                &cli,
                format!(
                    "#!/bin/sh\nfor arg in \"$@\"; do\n\
                     if [ \"$arg\" = \"--version\" ]; then echo 'codex-cli 0.170.0'; exit 0; fi\n\
                     done\n{body}\n"
                ),
            )
            .unwrap();
            fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();
            wakeup::save_runtime_config(&wakeup::CodexWakeupRuntimeConfig {
                codex_cli_path: Some(cli.to_string_lossy().into()),
                node_path: Some(
                    environment::find_command("node")
                        .unwrap()
                        .to_string_lossy()
                        .into(),
                ),
            })
            .unwrap();
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            match &self.previous {
                Some(value) => std::env::set_var("COCKPIT_TOOLS_TEST_DATA_DIR", value),
                None => std::env::remove_var("COCKPIT_TOOLS_TEST_DATA_DIR"),
            }
        }
    }
    fn task() -> Task {
        serde_json::from_value(json!({
            "id":"fixture", "name":"name", "enabled":true, "accountIds":["a"],
            "executionBackend":"codex_exec", "createdAt":1,"updatedAt":1,
            "localExecution":{"workingDirectory":"/tmp/fixture"},
            "schedule":{"kind":"daily","dailyTime":"09:00","weeklyDays":[]}
        }))
        .unwrap()
    }

    #[test]
    fn account_snapshot_binds_proxy_url_and_policy_without_exposing_credentials() {
        let _environment = crate::modules::test_support::env_lock().lock().unwrap();
        let fixture = Fixture::new();
        let mut account = codex_account::load_account(&fixture.task.account_ids[0]).unwrap();
        let initial = account_revision(&fixture.task).unwrap();
        let mut previous = initial.clone();
        for proxy in [
            "http://fixture:secret@first.invalid:8080",
            "http://fixture:secret@second.invalid:8081",
        ] {
            account.egress_proxy_url = Some(proxy.into());
            codex_account::save_account(&account).unwrap();
            let changed = account_revision(&fixture.task).unwrap();
            assert_ne!(changed, previous);
            previous = changed;
        }
        let with_proxy = account_revision(&fixture.task).unwrap();
        account.egress_proxy_disabled = true;
        codex_account::save_account(&account).unwrap();
        assert_ne!(account_revision(&fixture.task).unwrap(), with_proxy);
        account.egress_proxy_disabled = false;
        account.egress_proxy_client_defaults = true;
        codex_account::save_account(&account).unwrap();
        let client_defaults = account_revision(&fixture.task).unwrap();
        assert_ne!(client_defaults, with_proxy);
        assert_eq!(client_defaults.len(), 64);
        assert!(!client_defaults.contains("secret"));
    }

    #[test]
    fn api_results_do_not_become_results_of_a_new_local_execution_context() {
        let _environment = crate::modules::test_support::env_lock().lock().unwrap();
        let fixture = Fixture::new();
        let mut state = wakeup::load_state().unwrap();
        state.tasks[0].execution_backend = Some("api_direct".into());
        wakeup::save_state(&state).unwrap();
        let database =
            rusqlite::Connection::open(root().unwrap().join("codex_wakeup_state.sqlite")).unwrap();
        database
            .execute(
                "UPDATE task_runs SET payload=?2 WHERE task_id=?1",
                rusqlite::params![fixture.task.id, json!({
                "lastRunAt":123,"lastStatus":"success","lastSuccessCount":1,"lastDurationMs":10,
            }).to_string()],
            )
            .unwrap();
        let mut state = wakeup::load_state().unwrap();
        assert_eq!(state.tasks[0].last_success_count, Some(1));
        state.tasks[0].execution_backend = Some("codex_exec".into());
        let saved = wakeup::save_state(&state).unwrap();
        assert!(saved.tasks[0].last_success_count.is_none());
        let reloaded = wakeup::load_state().unwrap();
        assert!(reloaded.tasks[0].last_success_count.is_none());
        assert!(reloaded.tasks[0].last_status.is_none());
        assert_eq!(reloaded.tasks[0].last_run_at, Some(123));
    }

    #[test]
    fn a_missing_workspace_does_not_block_unrelated_edits_or_pauses() {
        let _environment = crate::modules::test_support::env_lock().lock().unwrap();
        let fixture = Fixture::new();
        let workspace = fixture._temporary.path().join("second-workspace");
        fs::create_dir(&workspace).unwrap();
        let mut second = fixture.task.clone();
        second.id = "missing-workspace".into();
        second.local_execution.as_mut().unwrap().working_directory =
            workspace.to_string_lossy().into();
        let mut state = wakeup::save_state(&CodexWakeupState {
            enabled: true,
            tasks: vec![fixture.task.clone(), second],
            model_presets: vec![],
            model_preset_migrations: vec![],
        })
        .unwrap();
        fs::rename(
            &workspace,
            fixture._temporary.path().join("moved-workspace"),
        )
        .unwrap();
        state.tasks[0].enabled = false;
        state.tasks[0].name = "Paused while another workspace is missing".into();
        state = wakeup::save_state(&state).unwrap();
        assert!(!wakeup::get_task(&fixture.task.id).unwrap().unwrap().enabled);
        // Editing the invalid task's execution settings still requires a valid directory.
        state.tasks[1]
            .local_execution
            .as_mut()
            .unwrap()
            .timeout_seconds += 1;
        assert!(wakeup::save_state(&state).is_err());
        state.tasks[1].enabled = false;
        state = wakeup::save_state(&state).unwrap();
        state.tasks[1].enabled = true;
        assert!(wakeup::save_state(&state).is_err());
    }

    #[test]
    fn edited_local_results_stay_invalid_after_reload_including_legacy_rows() {
        let _environment = crate::modules::test_support::env_lock().lock().unwrap();
        for legacy in [false, true] {
            let fixture = Fixture::new();
            let run = fixture.occurrence();
            fixture.running(&run);
            finish(
                None,
                &run,
                &fixture.task,
                LocalTaskResult {
                    execution_status: "completed".into(),
                    business_status: "completed".into(),
                    evidence_level: "target_verified".into(),
                    tool_count: 1,
                    blocked_reason: None,
                },
                Some("Original configuration completed".into()),
                1,
            )
            .unwrap();
            if legacy {
                let database =
                    rusqlite::Connection::open(root().unwrap().join("codex_wakeup_state.sqlite"))
                        .unwrap();
                let payload: String = database
                    .query_row(
                        "SELECT payload FROM task_runs WHERE task_id=?1",
                        [&fixture.task.id],
                        |row| row.get(0),
                    )
                    .unwrap();
                let mut payload: serde_json::Value = serde_json::from_str(&payload).unwrap();
                payload.as_object_mut().unwrap().remove("localTaskRevision");
                database
                    .execute(
                        "UPDATE task_runs SET payload=?2 WHERE task_id=?1",
                        rusqlite::params![fixture.task.id, payload.to_string()],
                    )
                    .unwrap();
            }
            let mut state = wakeup::load_state().unwrap();
            let last_run = state.tasks[0].last_run_at;
            state.tasks[0].prompt = Some("Different task instructions".into());
            let saved = wakeup::save_state(&state).unwrap();
            assert!(saved.tasks[0].local_result.is_none());
            let reloaded = wakeup::load_state().unwrap();
            let task = &reloaded.tasks[0];
            assert!(task.local_result.is_none());
            assert!(task.last_status.is_none());
            assert!(task.last_success_count.is_none());
            assert!(task.last_failure_count.is_none());
            assert!(task.last_duration_ms.is_none());
            assert_eq!(task.last_run_at, last_run);
            assert!(store().unwrap().outcome(&run.id).unwrap().is_some());
        }
    }

    #[tokio::test]
    async fn invalid_saved_execution_modes_fail_once_without_becoming_automatic() {
        let _environment = crate::modules::test_support::env_lock().lock().unwrap();
        let mut fixture = Fixture::new();
        fixture.task.execution_mode = Some("invalid-mode".into());
        assert_eq!(
            wakeup::validate_execution_backend(&fixture.task).unwrap_err(),
            "CODEX_CONFIRMATION_MODE_INVALID"
        );
        let rules = root().unwrap().join("codex_wakeup_tasks.rules.json");
        let mut document: serde_json::Value =
            serde_json::from_slice(&fs::read(&rules).unwrap()).unwrap();
        document["tasks"][0]["executionMode"] = json!("invalid-mode");
        fs::write(rules, document.to_string()).unwrap();
        let _worker = lock(&root().unwrap().join("codex_local_worker.lock"))
            .unwrap()
            .unwrap();
        let due = now() - 1;
        let batch = enqueue(None, &fixture.task.id, "scheduled", None, Some(due))
            .await
            .unwrap();
        assert_eq!(batch.failure_count, 1);
        assert_eq!(
            batch.records[0].error.as_deref(),
            Some("CODEX_CONFIRMATION_MODE_INVALID")
        );
        assert_eq!(
            enqueue(None, &fixture.task.id, "scheduled", None, Some(due))
                .await
                .unwrap()
                .run_id,
            batch.run_id
        );
    }

    #[tokio::test]
    async fn invalid_execution_mode_in_an_existing_queue_never_starts_a_cli() {
        let _environment = crate::modules::test_support::env_lock().lock().unwrap();
        let mut fixture = Fixture::new();
        fixture.task.execution_mode = Some("invalid-mode".into());
        let rules = root().unwrap().join("codex_wakeup_tasks.rules.json");
        let mut document: serde_json::Value =
            serde_json::from_slice(&fs::read(&rules).unwrap()).unwrap();
        document["tasks"][0]["executionMode"] = json!("invalid-mode");
        fs::write(rules, document.to_string()).unwrap();
        let run = fixture.occurrence();
        work(None).await.unwrap();
        let outcome = store().unwrap().outcome(&run.id).unwrap().unwrap();
        assert_eq!(outcome["error"], "CODEX_CONFIRMATION_MODE_INVALID");
        assert!(!run_dir(&run.id).unwrap().join("launch.json").exists());
    }

    #[tokio::test]
    async fn automatic_configuration_failure_is_recorded_once_for_a_due_event() {
        let _environment = crate::modules::test_support::env_lock().lock().unwrap();
        let fixture = Fixture::new();
        let mut invalid = fixture.task.clone();
        let workspace = fixture._temporary.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        invalid.local_execution.as_mut().unwrap().working_directory = fixture
            ._temporary
            .path()
            .join("workspace")
            .to_string_lossy()
            .into();
        wakeup::save_state(&CodexWakeupState {
            enabled: true,
            tasks: vec![invalid.clone()],
            model_presets: vec![],
            model_preset_migrations: vec![],
        })
        .unwrap();
        fs::rename(workspace, fixture._temporary.path().join("moved-workspace")).unwrap();
        let due = now();
        let first = enqueue(None, &invalid.id, "scheduled", None, Some(due))
            .await
            .unwrap();
        let second = enqueue(None, &invalid.id, "scheduled", None, Some(due))
            .await
            .unwrap();
        assert_eq!(first.run_id, second.run_id);
        assert_eq!(first.failure_count, 1);
        assert_eq!(
            first.records[0]
                .local_result
                .as_ref()
                .unwrap()
                .execution_status,
            "failed"
        );
        assert_eq!(store().unwrap().watermark(&invalid.id).unwrap(), Some(due));
        let saved = wakeup::get_task(&invalid.id).unwrap().unwrap();
        assert_eq!(saved.last_status.as_deref(), Some("error"));
        assert!(saved.last_message.as_deref().is_some_and(
            |message| message.starts_with("CODEX_LOCAL_WORKING_DIRECTORY_UNAVAILABLE")
        ));
    }

    #[tokio::test]
    async fn repeated_admission_failure_preserves_existing_running_or_confirming_work() {
        let _environment = crate::modules::test_support::env_lock().lock().unwrap();
        for state in [
            State::Queued,
            State::PendingConfirmation,
            State::Preparing,
            State::Running,
        ] {
            let fixture = Fixture::new();
            let _worker = lock(&root().unwrap().join("codex_local_worker.lock"))
                .unwrap()
                .unwrap();
            let due = now() - 2;
            let run = store()
                .unwrap()
                .enqueue(EnqueueRequest {
                    task_id: fixture.task.id.clone(),
                    trigger_key: format!("scheduled:{due}"),
                    trigger_type: "scheduled".into(),
                    due_at: due,
                    revision: task_revision(&fixture.task),
                    payload: json!({"task":fixture.task}),
                    requires_confirmation: state == State::PendingConfirmation,
                    now: due,
                })
                .unwrap()
                .occurrence;
            if matches!(state, State::Preparing | State::Running) {
                assert!(store()
                    .unwrap()
                    .transition(&run.id, &[State::Queued], State::Preparing, None, due)
                    .unwrap());
            }
            if state == State::Running {
                assert!(store()
                    .unwrap()
                    .transition(&run.id, &[State::Preparing], State::Running, None, due)
                    .unwrap());
            }
            // A held confirmation lock avoids presenting or rejecting a UI request.
            let _confirmation = lock(&run_dir(&run.id).unwrap().join("confirmation.lock"))
                .unwrap()
                .unwrap();
            let source = fixture.task.local_execution.as_ref().unwrap().source_home();
            fs::write(source.join("config.toml"), "invalid = [").unwrap();
            for event_due in [due, due + 1] {
                let batch = enqueue(None, &fixture.task.id, "scheduled", None, Some(event_due))
                    .await
                    .unwrap();
                if event_due == due || matches!(state, State::Queued | State::PendingConfirmation) {
                    assert_eq!(batch.run_id, run.id);
                }
                assert_eq!(store().unwrap().get(&run.id).unwrap().unwrap().state, state);
                assert!(store().unwrap().outcome(&run.id).unwrap().is_none());
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn one_unavailable_profile_does_not_block_the_following_task() {
        let _environment = crate::modules::test_support::env_lock().lock().unwrap();
        let mut fixture = Fixture::new();
        fixture.configure_cli(r#"echo '{"type":"item.completed","item":{"type":"command_execution","status":"completed","exit_code":0}}'
echo '{"type":"item.completed","item":{"type":"agent_message","text":"{\"business_status\":\"completed\",\"summary\":\"Fixture completed\",\"completed\":[\"fixture command\"],\"remaining\":[],\"blocked_reason\":\"\"}"}}'"#);
        fixture.task = wakeup::get_task(&fixture.task.id).unwrap().unwrap();
        let mut invalid = fixture.task.clone();
        invalid.id = "unavailable-profile".into();
        invalid.account_ids.clear();
        invalid.local_execution.as_mut().unwrap().model_source = Some(ModelSource::LocalConfig);
        let invalid_source = fixture._temporary.path().join("invalid-source");
        fs::create_dir(&invalid_source).unwrap();
        fs::write(invalid_source.join("config.toml"), "model='fixture'\n").unwrap();
        invalid.local_execution.as_mut().unwrap().config_source_home =
            Some(invalid_source.to_string_lossy().into());
        let mut following = fixture.task.clone();
        following.id = "following".into();
        let saved = wakeup::save_state(&CodexWakeupState {
            enabled: true,
            tasks: vec![invalid.clone(), following.clone()],
            model_presets: vec![],
            model_preset_migrations: vec![],
        })
        .unwrap();
        let invalid = saved
            .tasks
            .iter()
            .find(|task| task.id == invalid.id)
            .unwrap()
            .clone();
        let following = saved
            .tasks
            .iter()
            .find(|task| task.id == following.id)
            .unwrap()
            .clone();
        let invalid_run = store()
            .unwrap()
            .enqueue(EnqueueRequest {
                task_id: invalid.id.clone(),
                trigger_key: "scheduled:1".into(),
                trigger_type: "scheduled".into(),
                due_at: 1,
                revision: task_revision(&invalid),
                payload: json!({"task":invalid}),
                requires_confirmation: false,
                now: 1,
            })
            .unwrap()
            .occurrence;
        // The source was available at save/admission and disappeared while queued.
        fs::rename(
            &invalid_source,
            fixture._temporary.path().join("moved-source"),
        )
        .unwrap();
        let healthy_run = store().unwrap().enqueue(EnqueueRequest {
            task_id: following.id.clone(), trigger_key: "scheduled:2".into(),
            trigger_type: "scheduled".into(), due_at: 2, revision: task_revision(&following),
            payload: json!({"task":following,
                "runtimeRevision":environment::configuration_revision(following.local_execution.as_ref().unwrap()).unwrap(),
                "accountRevision":account_revision(&following).unwrap()}),
            requires_confirmation: false, now: 2,
        }).unwrap().occurrence;
        work(None).await.unwrap();
        assert_eq!(
            store()
                .unwrap()
                .get(&invalid_run.id)
                .unwrap()
                .unwrap()
                .state,
            State::Failed
        );
        assert_eq!(
            store()
                .unwrap()
                .get(&healthy_run.id)
                .unwrap()
                .unwrap()
                .state,
            State::Completed
        );
        let failed = store().unwrap().outcome(&invalid_run.id).unwrap().unwrap();
        assert!(failed["error"]
            .as_str()
            .unwrap()
            .starts_with("CODEX_LOCAL_SOURCE_HOME_INVALID"));
        let healthy = store().unwrap().outcome(&healthy_run.id).unwrap().unwrap();
        assert_eq!(healthy["success"], true);
    }

    #[test]
    fn revision_ignores_display_and_run_metadata_but_binds_authority() {
        let original = task();
        let revision = task_revision(&original);
        let mut edited = original.clone();
        edited.name = "renamed".into();
        edited.last_run_at = Some(now());
        edited.updated_at = now();
        assert_eq!(revision, task_revision(&edited));
        edited.local_execution.as_mut().unwrap().network_access = false;
        assert_ne!(revision, task_revision(&edited));
        let mut authorized = original;
        authorized
            .local_execution
            .as_mut()
            .unwrap()
            .tool_write_authorizations
            .push("feishu_approval.approve".into());
        assert_ne!(revision, task_revision(&authorized));
    }
    #[test]
    fn imported_task_ids_never_become_run_paths() {
        assert!(run_dir("../elsewhere").is_err());
    }
    #[test]
    fn manual_completion_does_not_shift_interval_admission_or_repeat_coalescing() {
        use chrono::TimeZone;
        let mut task = task();
        task.schedule.kind = "interval".into();
        task.schedule.interval_hours = Some(1);
        task.created_at = 12 * 3600;
        task.last_run_at = Some(12 * 3600 + 1800);
        let at = chrono::Local.timestamp_opt(13 * 3600, 0).unwrap();
        assert_eq!(due_with_watermark(&task, at, None), Some(13 * 3600));
        assert_eq!(due_with_watermark(&task, at, Some(13 * 3600)), None);
        let later = chrono::Local.timestamp_opt(16 * 3600 + 100, 0).unwrap();
        assert_eq!(
            due_with_watermark(&task, later, Some(13 * 3600)),
            Some(16 * 3600)
        );
    }
    #[test]
    fn unresolved_service_effect_stays_unknown_even_with_other_verified_actions() {
        let mut output = runner::ExecutionOutput {
            reply: "agent reports completion".into(),
            interrupted: false,
            result: LocalTaskResult {
                execution_status: "completed".into(),
                business_status: "completed".into(),
                evidence_level: "tool_observed".into(),
                tool_count: 2,
                blocked_reason: None,
            },
        };
        apply_workflow_summary(
            &mut output,
            &workflow::WorkflowSummary {
                unknown_operations: 1,
                verified_writes: 1,
                needs_attention: true,
                ..workflow::WorkflowSummary::default()
            },
        );
        assert_eq!(output.result.business_status, "unknown");
        assert!(output.interrupted);
        assert_eq!(output.result.evidence_level, "target_verified");
    }
    #[test]
    fn delayed_queue_publication_cannot_erase_a_completed_outcome() {
        let _environment = crate::modules::test_support::env_lock().lock().unwrap();
        let fixture = Fixture::new();
        let occurrence = fixture.occurrence();
        let stale = record(&occurrence, &fixture.task, task_result("queued", None));
        fixture.running(&occurrence);
        finish(
            None,
            &occurrence,
            &fixture.task,
            LocalTaskResult {
                execution_status: "completed".into(),
                business_status: "completed".into(),
                evidence_level: "tool_observed".into(),
                tool_count: 1,
                blocked_reason: None,
            },
            Some("actual fixture result".into()),
            12,
        )
        .unwrap();
        persist(&occurrence, &stale, false).unwrap();
        let task = wakeup::get_task(&fixture.task.id).unwrap().unwrap();
        assert_eq!(task.local_result.unwrap().business_status, "completed");
        assert_eq!(task.last_success_count, Some(1));
        assert_eq!(task.last_duration_ms, Some(12));
    }
    #[tokio::test]
    async fn result_publication_retries_after_state_lock_failure_without_starting_cli() {
        let _environment = crate::modules::test_support::env_lock().lock().unwrap();
        let fixture = Fixture::new();
        let occurrence = fixture.occurrence();
        fixture.running(&occurrence);
        let held = lock(&root().unwrap().join("codex_wakeup_tasks.json.lock"))
            .unwrap()
            .unwrap();
        let result = finish(
            None,
            &occurrence,
            &fixture.task,
            LocalTaskResult {
                execution_status: "completed".into(),
                business_status: "completed".into(),
                evidence_level: "tool_observed".into(),
                tool_count: 1,
                blocked_reason: None,
            },
            Some("observed completion".into()),
            20,
        );
        assert!(result.is_err());
        assert_eq!(
            store().unwrap().get(&occurrence.id).unwrap().unwrap().state,
            State::Completed
        );
        assert_eq!(store().unwrap().pending_outcomes().unwrap().len(), 1);
        drop(held);
        work(None).await.unwrap();
        assert!(store().unwrap().pending_outcomes().unwrap().is_empty());
        assert_eq!(
            wakeup::get_task(&fixture.task.id)
                .unwrap()
                .unwrap()
                .local_result
                .unwrap()
                .business_status,
            "completed"
        );
        assert!(!run_dir(&occurrence.id)
            .unwrap()
            .join("launch.json")
            .exists());
        assert_eq!(
            wakeup::load_history(false)
                .unwrap()
                .records
                .iter()
                .filter(|record| record.run_id == occurrence.id)
                .count(),
            1
        );
    }
    #[test]
    fn published_database_outcome_rebuilds_a_missing_artifact_without_conflict() {
        let _environment = crate::modules::test_support::env_lock().lock().unwrap();
        let fixture = Fixture::new();
        let occurrence = fixture.occurrence();
        fixture.running(&occurrence);
        finish(
            None,
            &occurrence,
            &fixture.task,
            LocalTaskResult {
                execution_status: "failed".into(),
                business_status: "blocked".into(),
                evidence_level: "none".into(),
                tool_count: 0,
                blocked_reason: Some("original admission failure".into()),
            },
            None,
            1,
        )
        .unwrap();
        let artifact = run_dir(&occurrence.id).unwrap().join("outcome.json");
        fs::remove_file(&artifact).unwrap();
        finish(
            None,
            &occurrence,
            &fixture.task,
            LocalTaskResult {
                execution_status: "failed".into(),
                business_status: "blocked".into(),
                evidence_level: "none".into(),
                tool_count: 0,
                blocked_reason: Some("different retry failure".into()),
            },
            None,
            2,
        )
        .unwrap();
        let restored: wakeup::CodexWakeupHistoryItem =
            serde_json::from_slice(&fs::read(artifact).unwrap()).unwrap();
        assert_eq!(
            restored
                .local_result
                .as_ref()
                .and_then(|result| result.blocked_reason.as_deref()),
            Some("original admission failure")
        );
    }
    #[test]
    fn preparation_cannot_use_changed_source_or_account_settings() {
        let _environment = crate::modules::test_support::env_lock().lock().unwrap();
        let fixture = Fixture::new();
        let occurrence = fixture.occurrence();
        assert!(validate_runtime_snapshot(&fixture.task, &occurrence).is_ok());
        let source = fixture.task.local_execution.as_ref().unwrap().source_home();
        fs::write(source.join("config.toml"), "model='different-fixture'\n").unwrap();
        assert_eq!(
            validate_runtime_snapshot(&fixture.task, &occurrence).unwrap_err(),
            "CODEX_LOCAL_RUNTIME_CONFIGURATION_CHANGED"
        );
        assert!(!run_dir(&occurrence.id)
            .unwrap()
            .join("launch.json")
            .exists());
    }

    #[tokio::test]
    async fn restart_recovers_missing_terminal_outcomes_without_replaying_actions() {
        let _environment = crate::modules::test_support::env_lock().lock().unwrap();
        for (terminal, started) in [
            (State::Cancelled, true),
            (State::TimedOut, true),
            (State::Invalidated, true),
            (State::Cancelled, false),
            (State::Invalidated, false),
        ] {
            let fixture = Fixture::new();
            let occurrence = fixture.occurrence();
            if started {
                fixture.running(&occurrence);
            }
            let store = store().unwrap();
            assert!(store
                .transition(
                    &occurrence.id,
                    &[if started {
                        State::Running
                    } else {
                        State::Queued
                    }],
                    terminal,
                    Some("persisted before host crash"),
                    now(),
                )
                .unwrap());
            assert!(store.pending_outcomes().unwrap().is_empty());
            work(None).await.unwrap();
            let directory = run_dir(&occurrence.id).unwrap();
            let outcome: wakeup::CodexWakeupHistoryItem = serde_json::from_slice(
                &fs::read(directory.join("outcome.json"))
                    .expect("restart must publish the missing result"),
            )
            .unwrap();
            let result = outcome.local_result.unwrap();
            assert_eq!(result.execution_status, terminal.as_str());
            assert_eq!(
                result.business_status,
                if started { "unknown" } else { "not_evaluated" }
            );
            assert_eq!(result.evidence_level, "none");
            assert!(!outcome.success);
            assert!(
                !directory.join("launch.json").exists(),
                "recovery must never start a CLI"
            );
            assert_eq!(
                store
                    .get(&occurrence.id)
                    .unwrap()
                    .unwrap()
                    .reconciliation_required,
                started,
                "started work must retain its effect-review hold",
            );
            work(None).await.unwrap();
            assert!(store.pending_outcomes().unwrap().is_empty());
            assert_eq!(
                wakeup::load_history(false)
                    .unwrap()
                    .records
                    .iter()
                    .filter(|record| record.run_id == occurrence.id)
                    .count(),
                1
            );
            let following = fixture.occurrence();
            assert_eq!(following.state, State::Queued);
            assert_eq!(
                store
                    .list_dispatchable()
                    .unwrap()
                    .iter()
                    .any(|run| run.id == following.id),
                !started,
                "a new occurrence must not bypass unresolved effects",
            );
        }
    }
    #[tokio::test]
    async fn interrupted_generic_run_requires_explicit_effect_review_and_blocks_unknown_processes()
    {
        let _environment = crate::modules::test_support::env_lock().lock().unwrap();
        let fixture = Fixture::new();
        let occurrence = fixture.occurrence();
        fixture.running(&occurrence);
        store()
            .unwrap()
            .mark_interrupted(&occurrence.id, "fixture interruption", now())
            .unwrap();
        let directory = run_dir(&occurrence.id).unwrap();
        fs::create_dir_all(&directory).unwrap();
        fs::write(directory.join("launch.json"), "{}").unwrap();
        let unsafe_to_resume = reconcile_run(occurrence.id.clone(), true).await.unwrap();
        assert!(!unsafe_to_resume.resolved && !unsafe_to_resume.process_clear);
        fs::remove_file(directory.join("launch.json")).unwrap();
        let inspection = reconcile_run(occurrence.id.clone(), false).await.unwrap();
        assert!(
            inspection.process_clear && inspection.requires_manual_review && !inspection.resolved
        );
        assert!(
            store()
                .unwrap()
                .get(&occurrence.id)
                .unwrap()
                .unwrap()
                .reconciliation_required
        );
        let resolved = reconcile_run(occurrence.id.clone(), true).await.unwrap();
        assert!(resolved.resolved);
        assert!(
            !store()
                .unwrap()
                .get(&occurrence.id)
                .unwrap()
                .unwrap()
                .reconciliation_required
        );
        assert_eq!(
            store().unwrap().get(&occurrence.id).unwrap().unwrap().state,
            State::Interrupted
        );
        assert!(directory.join("reconciliation.json").is_file());
    }

    #[tokio::test]
    async fn local_ownership_preserves_cached_api_key_requests_without_refreshing() {
        let _environment = crate::modules::test_support::env_lock().lock().unwrap();
        let fixture = Fixture::new();
        let account_id = &fixture.task.account_ids[0];
        let _lease = codex_local_account_lease::try_acquire(account_id)
            .unwrap()
            .unwrap();
        let snapshot = codex_account::CodexQuotaRuntimeSnapshot::capture_blocking();
        let cached = codex_account::prepare_account_for_quota_query_with_runtime_snapshot(
            account_id, &snapshot,
        )
        .await
        .unwrap();
        assert_eq!(&cached.id, account_id);
        assert!(cached.is_api_key_auth());
        assert!(codex_local_account_lease::mutation_lease(account_id).is_err());
    }

    #[tokio::test]
    async fn stale_queue_and_late_cancellation_both_publish_terminal_history_without_cli() {
        let _environment = crate::modules::test_support::env_lock().lock().unwrap();
        let fixture = Fixture::new();
        // Simulate admission racing a save: the old snapshot is inserted only
        // after the save's invalidation fence has already passed.
        let mut saved = wakeup::load_state_for_scheduler().unwrap();
        saved.tasks[0].prompt = Some("updated authority".into());
        wakeup::save_state(&saved).unwrap();
        let stale = fixture.occurrence();
        work(None).await.unwrap();
        let stale_state = store().unwrap().get(&stale.id).unwrap().unwrap();
        assert_eq!(stale_state.state, State::Invalidated);
        assert!(run_dir(&stale.id).unwrap().join("outcome.json").is_file());
        // An occurrence can also be cancelled after its business action finished.
        let updated = wakeup::get_task(&fixture.task.id).unwrap().unwrap();
        let run = store()
            .unwrap()
            .enqueue(EnqueueRequest {
                task_id: updated.id.clone(),
                trigger_key: format!("manual:{}", uuid::Uuid::new_v4()),
                trigger_type: "manual".into(),
                due_at: now(),
                revision: task_revision(&updated),
                payload: json!({"task":updated}),
                requires_confirmation: false,
                now: now(),
            })
            .unwrap()
            .occurrence;
        fixture.running(&run);
        store()
            .unwrap()
            .cancel(&run.id, "late cancellation", now())
            .unwrap();
        finish(
            None,
            &run,
            &updated,
            LocalTaskResult {
                execution_status: "completed".into(),
                business_status: "completed".into(),
                evidence_level: "target_verified".into(),
                tool_count: 1,
                blocked_reason: None,
            },
            Some("recorded action completed".into()),
            10,
        )
        .unwrap();
        let outcome: wakeup::CodexWakeupHistoryItem = serde_json::from_slice(
            &fs::read(run_dir(&run.id).unwrap().join("outcome.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            outcome.local_result.as_ref().unwrap().execution_status,
            "cancelled"
        );
        assert_eq!(
            outcome.local_result.as_ref().unwrap().business_status,
            "completed"
        );
        assert!(!outcome.success);
        assert!(!run_dir(&run.id).unwrap().join("launch.json").exists());
    }

    #[tokio::test]
    #[ignore = "Explicit configured task probe using existing API-key runtime; may perform the supplied authorized actions"]
    async fn installed_cli_configured_task_probe() {
        let specification = std::env::var("COCKPIT_LOCAL_TASK_PROBE_SPEC")
            .expect("Provide an explicitly authorized task specification");
        let spec: serde_json::Value =
            serde_json::from_slice(&fs::read(specification).unwrap()).unwrap();
        let output_directory = PathBuf::from(spec["outputDirectory"].as_str().unwrap());
        assert!(output_directory.is_dir());
        let fixture = tempfile::tempdir().unwrap();
        std::env::set_var("COCKPIT_TOOLS_TEST_DATA_DIR", fixture.path().join("data"));
        let config: super::super::LocalTaskConfig =
            serde_json::from_value(spec["localExecution"].clone()).unwrap();
        config.validate(true).unwrap();
        let source = config.source_home();
        let source_config = fs::read(source.join("config.toml")).unwrap();
        let source_auth = fs::read(source.join("auth.json")).unwrap();
        let auth: serde_json::Value = serde_json::from_slice(&source_auth).unwrap();
        assert_eq!(
            auth["auth_mode"], "apikey",
            "Never clone an OAuth refresh chain for this probe"
        );
        let account = codex_account::import_from_local_at(&source).unwrap();
        let mut task = task();
        task.id = uuid::Uuid::new_v4().to_string();
        task.account_ids = vec![account.id];
        task.name = spec["name"]
            .as_str()
            .unwrap_or("Configured task probe")
            .into();
        task.prompt = Some(spec["prompt"].as_str().unwrap().into());
        let document: toml_edit::Document = String::from_utf8(source_config.clone())
            .unwrap()
            .parse()
            .unwrap();
        task.model = document["model"].as_str().map(str::to_owned);
        let timeout = config.timeout_seconds;
        task.local_execution = Some(config);
        wakeup::save_state(&CodexWakeupState {
            enabled: true,
            tasks: vec![task.clone()],
            model_presets: vec![],
            model_preset_migrations: vec![],
        })
        .unwrap();
        let batch =
            crate::modules::codex_wakeup_scheduler::run_task_now(None, &task.id, "scheduled", None)
                .await
                .unwrap();
        let directory = run_dir(&batch.run_id).unwrap();
        fs::write(
            output_directory.join("admission.json"),
            serde_json::to_vec_pretty(&batch).unwrap(),
        )
        .unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout + 30);
        loop {
            if directory.join("outcome.json").exists() && !WORKING.load(Ordering::SeqCst) {
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                shutdown().await;
                panic!("Configured task probe exceeded its deadline");
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
            if !directory.join("outcome.json").exists() {
                tick(None);
            }
        }
        for name in [
            "outcome.json",
            "events.jsonl",
            "stderr.txt",
            "process.json",
            "prompt.txt",
        ] {
            if directory.join(name).is_file() {
                fs::copy(directory.join(name), output_directory.join(name)).unwrap();
            }
        }
        let outcome: wakeup::CodexWakeupHistoryItem =
            serde_json::from_slice(&fs::read(directory.join("outcome.json")).unwrap()).unwrap();
        let result = outcome.local_result.as_ref().unwrap();
        assert_eq!(outcome.trigger_type, "scheduled");
        assert_eq!(result.execution_status, "completed", "{:?}", outcome.error);
        assert_eq!(
            result.business_status,
            spec["expectedBusinessStatus"]
                .as_str()
                .unwrap_or("completed"),
            "{:?}",
            outcome.reply
        );
        assert!(result.tool_count > 0);
        assert!(!runner::owned_supervisor_alive(&directory));
        assert_eq!(fs::read(source.join("config.toml")).unwrap(), source_config);
        assert_eq!(fs::read(source.join("auth.json")).unwrap(), source_auth);
        assert!(store().unwrap().pending_outcomes().unwrap().is_empty());
        std::env::remove_var("COCKPIT_TOOLS_TEST_DATA_DIR");
    }

    #[tokio::test]
    #[ignore = "Explicit read-only installed CLI probe using existing API-key runtime; consumes model usage"]
    async fn installed_cli_projection_queue_and_local_tools_readonly_probe() {
        assert_eq!(
            std::env::var("COCKPIT_LOCAL_RUNTIME_PROBE").as_deref(),
            Ok("1")
        );
        let fixture = tempfile::tempdir().unwrap();
        std::env::set_var("COCKPIT_TOOLS_TEST_DATA_DIR", fixture.path().join("data"));
        let source = dirs::home_dir().unwrap().join(".codex");
        let source_config = fs::read(source.join("config.toml")).unwrap();
        let source_auth = fs::read(source.join("auth.json")).unwrap();
        let auth: serde_json::Value = serde_json::from_slice(&source_auth).unwrap();
        assert_eq!(
            auth["auth_mode"], "apikey",
            "Never clone an OAuth refresh chain for this probe"
        );
        let account = codex_account::import_from_local_at(&source).unwrap();
        let workspace = fixture.path().join("workspace");
        let skill = workspace.join(".agents/skills/cockpit-local-proof");
        fs::create_dir_all(&skill).unwrap();
        fs::write(skill.join("SKILL.md"),
            "---\nname: cockpit-local-proof\ndescription: Local command proof fixture.\n---\nRead reference.txt and execute its exact harmless command. Use the observed output.\n").unwrap();
        let marker = format!(
            "COCKPIT_RUST_LOCAL_TOOL_PROOF_{}",
            uuid::Uuid::new_v4().simple()
        );
        fs::write(
            skill.join("reference.txt"),
            format!("printf '%s\\n' '{marker}'\n"),
        )
        .unwrap();
        let mut task = task();
        task.account_ids = vec![account.id];
        let document: toml_edit::Document = String::from_utf8(source_config.clone())
            .unwrap()
            .parse()
            .unwrap();
        task.model = document["model"].as_str().map(str::to_owned);
        task.local_execution = Some(super::super::LocalTaskConfig {
            working_directory: workspace.to_string_lossy().into(),
            config_source_home: Some(source.to_string_lossy().into()),
            timeout_seconds: 240,
            required_dependencies: super::super::RequiredDependencies {
                commands: vec!["lark-cli".into()],
                skills: vec!["cockpit-local-proof".into(), "lark-shared".into()],
                mcp_servers: vec![],
            },
            ..super::super::LocalTaskConfig::default()
        });
        task.prompt = Some(
            "Run only this read-only runtime proof. Read the cockpit-local-proof skill and its reference.txt, \
             then execute its harmless command. Read the installed lark-shared skill and identity/output references. \
             Run lark-cli auth status --json --verify with CLI notifiers disabled. \
             Do not read approvals, send messages, login, edit files, or perform business writes. Do not spawn agents. \
             Include the observed skill-reference marker, active identity and validity in the final summary. \
             Report completed only when the marker was in actual command output and user login is verified valid."
            .to_owned());
        wakeup::save_state(&CodexWakeupState {
            enabled: true,
            tasks: vec![task.clone()],
            model_presets: vec![],
            model_preset_migrations: vec![],
        })
        .unwrap();
        let batch = enqueue(None, &task.id, "manual_task", None, None)
            .await
            .unwrap();
        let run_id = batch.run_id;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(260);
        let outcome: wakeup::CodexWakeupHistoryItem = loop {
            if let Ok(bytes) =
                fs::read(run_dir(&run_id).unwrap().join("outcome.json")).and_then(|bytes| {
                    if WORKING.load(Ordering::SeqCst) {
                        Err(std::io::Error::new(
                            std::io::ErrorKind::WouldBlock,
                            "worker finishing",
                        ))
                    } else {
                        Ok(bytes)
                    }
                })
            {
                break serde_json::from_slice(&bytes).unwrap();
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "Local probe did not finish"
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
            if !run_dir(&run_id).unwrap().join("outcome.json").exists() {
                tick(None);
            }
        };
        let result = outcome.local_result.unwrap();
        assert_eq!(result.execution_status, "completed", "{:?}", outcome.error);
        assert_eq!(result.business_status, "completed", "{:?}", outcome.reply);
        assert_eq!(result.evidence_level, "tool_observed");
        assert!(result.tool_count > 0);
        let events = fs::read_to_string(run_dir(&run_id).unwrap().join("events.jsonl")).unwrap();
        assert!(events
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .any(|event| event["type"] == "item.completed"
                && event["item"]["type"] == "command_execution"
                && event["item"]["aggregated_output"]
                    .as_str()
                    .is_some_and(|output| output.contains(&marker))));
        assert!(
            events
                .lines()
                .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
                .filter(|event| event["type"] == "item.completed"
                    && event["item"]["type"] == "command_execution")
                .filter_map(|event| event["item"]["aggregated_output"]
                    .as_str()
                    .and_then(|output| serde_json::from_str::<serde_json::Value>(output).ok()))
                .any(|output| output["verified"] == true
                    && output["identities"]["user"]["status"] == "ready"
                    && output["identities"]["user"]["tokenStatus"] == "valid"),
            "Verified user authentication must be in actual tool output"
        );
        assert_eq!(fs::read(source.join("config.toml")).unwrap(), source_config);
        assert_eq!(fs::read(source.join("auth.json")).unwrap(), source_auth);
        assert!(!runner::owned_supervisor_alive(&run_dir(&run_id).unwrap()));
        assert_eq!(
            wakeup::get_task(&task.id)
                .unwrap()
                .unwrap()
                .local_result
                .unwrap()
                .execution_status,
            "completed"
        );
        let replay = enqueue(None, &task.id, "manual_task", Some(run_id.clone()), None)
            .await
            .unwrap();
        assert_eq!(replay.run_id, run_id);
        assert_eq!(
            replay.records[0]
                .local_result
                .as_ref()
                .unwrap()
                .business_status,
            "completed"
        );
        assert!(store().unwrap().pending_outcomes().unwrap().is_empty());
        std::env::remove_var("COCKPIT_TOOLS_TEST_DATA_DIR");
    }
}
