//! Isolated package verification using the final executable and real scheduler.
//! Runs before GUI startup, singleton forwarding, migrations or live workers.
use crate::modules::{
    account, codex_account, codex_local_access, codex_local_tasks, codex_wakeup as wakeup,
    codex_wakeup_scheduler,
};
use serde_json::{json, Value};
use std::{
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

const FLAG: &str = "--local-task-runtime-smoke";
const MARKER: &str = "cockpit-local-task-runtime-v1";

pub(crate) fn try_run() -> bool {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() != Some(std::ffi::OsStr::new(FLAG)) {
        return false;
    }
    let result = match (args.next(), args.next()) {
        (Some(spec), None) => run(PathBuf::from(spec)),
        _ => Err("Expected --local-task-runtime-smoke <fixture specification>".into()),
    };
    if let Err(error) = result {
        eprintln!("Local runtime verification: {error}");
        std::process::exit(2);
    }
    true
}

fn run(spec_path: PathBuf) -> Result<(), String> {
    let spec: Value = serde_json::from_slice(&fs::read(&spec_path).map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())?;
    if spec["marker"] != MARKER {
        return Err("Missing isolated verification marker".into());
    }
    let root = PathBuf::from(spec["root"].as_str().ok_or("Missing fixture root")?)
        .canonicalize()
        .map_err(|e| e.to_string())?;
    if !spec_path
        .canonicalize()
        .map_err(|e| e.to_string())?
        .starts_with(&root)
        || fs::read_to_string(root.join("smoke.allowed"))
            .map_err(|e| e.to_string())?
            .trim()
            != MARKER
    {
        return Err("Specification must be inside its marked fixture root".into());
    }
    let source = root.join("codex");
    let data = root.join("data");
    for path in [&source, &data] {
        if !path
            .canonicalize()
            .map_err(|e| e.to_string())?
            .starts_with(&root)
        {
            return Err("Fixture paths must resolve inside their root".into());
        }
    }
    let url = spec["baseUrl"]
        .as_str()
        .ok_or("Missing loopback model URL")?;
    let parsed = url::Url::parse(url).map_err(|e| e.to_string())?;
    if parsed.scheme() != "http" || parsed.host_str() != Some("127.0.0.1") {
        return Err("Verification models must use loopback HTTP".into());
    }
    // This early path does not launch any ordinary app worker or migration.
    std::env::set_var("COCKPIT_TOOLS_TEST_DATA_DIR", &data);
    std::env::set_var("COCKPIT_TOOLS_DATA_DIR", &data);
    std::env::set_var("CODEX_HOME", &source);
    let source_config = fs::read(source.join("config.toml")).map_err(|e| e.to_string())?;
    let source_auth = fs::read(source.join("auth.json")).map_err(|e| e.to_string())?;
    wakeup::save_runtime_config(&wakeup::CodexWakeupRuntimeConfig {
        codex_cli_path: spec["cliPath"].as_str().map(str::to_owned),
        node_path: spec["nodePath"].as_str().map(str::to_owned),
    })?;
    let runtime = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    runtime.block_on(async {
        let result = exercise(&spec, &root, &source, url).await;
        codex_local_tasks::shutdown().await;
        codex_local_access::shutdown_local_access_gateway_for_app_exit().await;
        result
    })?;
    if fs::read(source.join("config.toml")).map_err(|e| e.to_string())? != source_config
        || fs::read(source.join("auth.json")).map_err(|e| e.to_string())? != source_auth
    {
        return Err("Native source config/auth changed".into());
    }
    Ok(())
}

fn fixture_account(key: &str, url: &str) -> Result<crate::models::codex::CodexAccount, String> {
    codex_account::upsert_api_key_account(
        key.into(),
        Some(url.into()),
        Some(crate::models::codex::CodexApiProviderMode::Custom),
        Some("runtime_fixture".into()),
        Some("Runtime fixture".into()),
        vec!["gpt-5.3-codex".into()],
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
}

async fn exercise(spec: &Value, root: &Path, source: &Path, url: &str) -> Result<(), String> {
    let selected = fixture_account("cockpit-fixture-account", url)?;
    let mut gateway_account = fixture_account("cockpit-fixture-account-gateway", url)?;
    gateway_account.egress_proxy_url = Some(
        url::Url::parse(url)
            .map_err(|e| e.to_string())?
            .origin()
            .ascii_serialization(),
    );
    gateway_account.egress_proxy_disabled = false;
    codex_account::save_account(&gateway_account)?;
    let mut pool_a = fixture_account("cockpit-fixture-pool-a", url)?;
    let mut pool_b = fixture_account("cockpit-fixture-pool-b", url)?;
    // Shared pools expose only models the account opted into that service.
    for account in [&mut pool_a, &mut pool_b] {
        account.api_sync_model_catalog_to_api_service = true;
        codex_account::save_account(account)?;
    }
    let mut evidence = json!({
        "status":"running", "executable":std::env::current_exe().map_err(|e| e.to_string())?,
        "pid":std::process::id(), "version":env!("CARGO_PKG_VERSION"), "cases":[],
        "dataDirectory":account::get_data_dir()?.canonicalize().map_err(|e| e.to_string())?,
    });
    for kind in [
        "local_config",
        "account",
        "account_gateway",
        "api_service_pool",
    ] {
        let mut pool_key_id = None;
        if kind == "api_service_pool" {
            codex_local_access::save_local_access_accounts(
                vec![selected.id.clone(), pool_a.id.clone(), pool_b.id.clone()],
                false,
                None,
                None,
                Some(true),
                None,
                None,
            )
            .await?;
            let state =
                codex_local_access::create_local_access_api_key(Some("Runtime scoped pool".into()))
                    .await?;
            let key_id = state
                .collection
                .as_ref()
                .and_then(|collection| {
                    collection
                        .api_keys
                        .iter()
                        .find(|key| key.label == "Runtime scoped pool")
                })
                .ok_or("Scoped fixture key missing")?
                .id
                .clone();
            codex_local_access::update_local_access_api_key(
                key_id.clone(),
                None,
                None,
                None,
                Some(vec!["gpt-5.3-codex".into()]),
                None,
                None,
                Some(vec![pool_a.id.clone(), pool_b.id.clone()]),
                Some(false),
            )
            .await?;
            pool_key_id = Some(key_id);
            let state = codex_local_access::set_local_access_enabled(true).await?;
            if !state.running {
                return Err(format!(
                    "Fixture pool did not start: {:?}",
                    state.last_error
                ));
            }
        }
        let cwd = root.join(kind);
        let config: codex_local_tasks::LocalTaskConfig = serde_json::from_value(json!({
            "workingDirectory":cwd, "configSourceHome":source,
            "modelSource":{"kind":if kind == "account_gateway" { "account" } else { kind }, "apiKeyId":pool_key_id}, "networkPolicy":"off",
            "sandboxMode":"workspace-write", "timeoutSeconds":60,
        })).map_err(|e| e.to_string())?;
        let id = uuid::Uuid::new_v4().to_string();
        let now = chrono::Utc::now().timestamp();
        let task: wakeup::CodexWakeupTask = serde_json::from_value(json!({
            "id":id, "name":format!("Isolated runtime {kind}"), "enabled":true,
            "accountIds":match kind { "account" => vec![selected.id.clone()], "account_gateway" => vec![gateway_account.id.clone()], _ => vec![] },
            "executionBackend":"codex_exec", "localExecution":config,
            "prompt":"Use the runtime-fixture skill and fixture MCP tool to perform the harmless local verification, then return its observed result.",
            "schedule":{"kind":"interval","intervalHours":1},
            "createdAt":now-3601, "updatedAt":now,
        })).map_err(|e| e.to_string())?;
        wakeup::save_state(&wakeup::CodexWakeupState {
            enabled: true,
            tasks: vec![task],
            model_presets: vec![],
            model_preset_migrations: vec![],
        })?;
        let request_id = uuid::Uuid::new_v4().to_string();
        if kind == "api_service_pool" {
            codex_wakeup_scheduler::run_scheduler_once(None).await;
        } else {
            codex_wakeup_scheduler::run_task_now(
                None,
                &id,
                "manual_task",
                Some(request_id.clone()),
            )
            .await?;
        }
        let runs = account::get_data_dir()?.join("codex_task_runs");
        let outcome = tokio::time::timeout(Duration::from_secs(75), async {
            loop {
                codex_local_tasks::tick(None);
                if let Ok(entries) = fs::read_dir(&runs) {
                    for entry in entries.flatten() {
                        let path = entry.path().join("outcome.json");
                        if let Ok(bytes) = fs::read(path) {
                            if let Ok(record) =
                                serde_json::from_slice::<wakeup::CodexWakeupHistoryItem>(&bytes)
                            {
                                if record.task_id.as_deref() == Some(&id) {
                                    return record;
                                }
                            }
                        }
                    }
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .map_err(|_| format!("{kind}: no terminal outcome"))?;
        let local = outcome
            .local_result
            .as_ref()
            .ok_or("Missing local result")?;
        tokio::time::timeout(Duration::from_secs(5), async {
            while codex_local_tasks::has_active_runs() {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .map_err(|_| "Worker did not release its run ownership")?;
        evidence["cases"].as_array_mut().unwrap().push(json!({
            "source":kind,"runId":outcome.run_id,"trigger":outcome.trigger_type,"result":local,
            "error":outcome.error,"reply":outcome.reply,
        }));
        fs::write(
            root.join("runtime-evidence.json"),
            serde_json::to_vec_pretty(&evidence).unwrap(),
        )
        .map_err(|e| e.to_string())?;
        if local.execution_status != "completed"
            || local.business_status != "completed"
            || local.tool_count == 0
        {
            return Err(format!("{kind}: {:?}", outcome.error));
        }
        let manifest: Value = serde_json::from_slice(
            &fs::read(runs.join(&outcome.run_id).join("process.json"))
                .map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;
        if manifest["cleanup_complete"] != true {
            return Err(format!("{kind}: cleanup not verified"));
        }
        if kind != "api_service_pool" {
            let replay =
                codex_wakeup_scheduler::run_task_now(None, &id, "manual_task", Some(request_id))
                    .await?;
            if replay.run_id != outcome.run_id {
                return Err("Manual deduplication failed".into());
            }
        } else {
            codex_wakeup_scheduler::run_scheduler_once(None).await;
        }
        let output: Value = serde_json::from_slice(
            &fs::read(cwd.join("fixture-output.json")).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;
        if output["count"] != 1
            || output["outsideWriteBlocked"] != true
            || output["marker"] != spec["proofMarker"]
        {
            return Err(format!("{kind}: fixture readback failed: {output}"));
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let failing_cli = root.join("startup-failure-cli");
        fs::write(&failing_cli, "#!/bin/sh\nfor arg in \"$@\"; do\n if [ \"$arg\" = '--version' ]; then echo 'codex-cli 0.170.0'; exit 0; fi\ndone\necho 'Error: fixture startup blocked before model execution' >&2\nexit 17\n").map_err(|e| e.to_string())?;
        fs::set_permissions(&failing_cli, fs::Permissions::from_mode(0o700))
            .map_err(|e| e.to_string())?;
        wakeup::save_runtime_config(&wakeup::CodexWakeupRuntimeConfig {
            codex_cli_path: Some(failing_cli.to_string_lossy().into()),
            node_path: spec["nodePath"].as_str().map(str::to_owned),
        })?;
        let mut state = wakeup::load_state_for_scheduler()?;
        let failed = &mut state.tasks[0];
        failed.id = uuid::Uuid::new_v4().to_string();
        failed.local_execution.as_mut().unwrap().model_source =
            Some(codex_local_tasks::ModelSource::LocalConfig);
        let id = failed.id.clone();
        wakeup::save_state(&state)?;
        let run = codex_wakeup_scheduler::run_task_now(None, &id, "manual_task", None).await?;
        let directory = account::get_data_dir()?
            .join("codex_task_runs")
            .join(&run.run_id);
        let outcome = tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                if let Ok(bytes) = fs::read(directory.join("outcome.json")) {
                    if let Ok(record) =
                        serde_json::from_slice::<wakeup::CodexWakeupHistoryItem>(&bytes)
                    {
                        return record;
                    }
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .map_err(|_| "Startup failure outcome missing")?;
        let local = outcome
            .local_result
            .as_ref()
            .ok_or("Startup failure local result missing")?;
        if local.execution_status != "failed"
            || local.business_status != "not_evaluated"
            || !local.blocked_reason.as_deref().is_some_and(|reason| {
                reason.starts_with("CODEX_LOCAL_CLI_FAILED:")
                    && reason.contains("fixture startup blocked")
            })
        {
            return Err(format!("Startup diagnostic was concealed: {local:?}"));
        }
        evidence["startupFailure"] = serde_json::to_value(local).map_err(|e| e.to_string())?;
    }
    evidence["status"] = json!("passed");
    fs::write(
        root.join("runtime-evidence.json"),
        serde_json::to_vec_pretty(&evidence).unwrap(),
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    #[ignore = "Requires the isolated loopback fixture from verify-local-task-runtime.cjs"]
    fn installed_cli_runtime_fixture() {
        let spec =
            std::env::var_os("COCKPIT_LOCAL_RUNTIME_VERIFY_SPEC").expect("Isolated specification");
        super::run(spec.into()).unwrap();
    }
}
