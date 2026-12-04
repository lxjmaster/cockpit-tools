use super::{environment, identity::Invocation, LocalTaskConfig, LocalTaskResult};
use serde_json::{json, Value};
use std::{
    fs,
    path::Path,
    process::Stdio,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader};

const SUPERVISOR: &str = include_str!("../../../scripts/codex-local-task-supervisor.cjs");
const MAX_LOG_BYTES: usize = 8 * 1024 * 1024;
const MAX_EVENT_BYTES: usize = 512 * 1024;

pub struct ExecutionOutput {
    pub reply: String,
    pub result: LocalTaskResult,
    pub interrupted: bool,
}

async fn cancelled(flag: Arc<AtomicBool>) {
    loop {
        if flag.load(Ordering::SeqCst) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn process_identity(pid: u32) -> Option<String> {
    let output = std::process::Command::new("/bin/ps")
        .args(["-p", &pid.to_string(), "-o", "lstart=", "-o", "comm="])
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn process_may_exist(pid: i32) -> bool {
    #[cfg(unix)]
    {
        (unsafe { libc::kill(pid, 0) }) == 0
            || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        true
    }
}

fn recorded_process_alive(record: &Value) -> Option<bool> {
    let pid = record["pid"]
        .as_u64()
        .and_then(|pid| i32::try_from(pid).ok())
        .filter(|pid| *pid > 0)?;
    let expected = record["identity"]
        .as_str()
        .filter(|value| !value.is_empty())?;
    if !process_may_exist(pid) {
        return Some(false);
    }
    // If ps is unavailable, lack of evidence must not permit a replay.
    Some(process_identity(pid as u32).is_none_or(|identity| identity == expected))
}

fn recorded_group_alive(record: &Value) -> Option<bool> {
    let pid = record["pid"]
        .as_u64()
        .and_then(|pid| i32::try_from(pid).ok())
        .filter(|pid| *pid > 0)?;
    record["identity"]
        .as_str()
        .filter(|value| !value.is_empty())?;
    if !process_may_exist(-pid) {
        return Some(false);
    }
    // The group leader can exit while its descendants are still working.
    // Inspect only process state/PGID, never other processes' command lines.
    let Ok(output) = std::process::Command::new("/bin/ps")
        .args(["-axo", "pid=,pgid=,stat="])
        .output()
    else {
        return Some(true);
    };
    if !output.status.success() {
        return Some(true);
    }
    let mut observed = false;
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let columns: Vec<_> = line.split_whitespace().collect();
        if columns.len() >= 3 && columns[1].parse::<i32>().ok() == Some(pid) {
            observed = true;
            if !columns[2].starts_with('Z') {
                return Some(true);
            }
        }
    }
    Some(!observed)
}

/// `true` includes unknown ownership state: recovery must not replay work whose
/// private CLI group could still be running after the supervisor disappeared.
pub fn owned_supervisor_alive(run_directory: &Path) -> bool {
    let bytes = match fs::read(run_directory.join("process.json")) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return run_directory.join("launch.json").exists();
        }
        Err(_) => return true,
    };
    let Ok(record) = serde_json::from_slice::<Value>(&bytes) else {
        return true;
    };
    if record["state"] == "not_started" && record["cleanup_complete"] == true {
        return false;
    }
    // Older supervisor-only records cannot prove that their detached CLI group
    // stopped when the supervisor disappeared.
    if record.get("supervisor").is_none() {
        return true;
    }
    let Some(supervisor) = recorded_process_alive(&record["supervisor"]) else {
        return true;
    };
    let group = if record["group"].is_null() {
        if !matches!(record["state"].as_str(), Some("starting" | "finished")) {
            return true;
        }
        false
    } else {
        recorded_group_alive(&record["group"]).unwrap_or(true)
    };
    supervisor || group
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct FinalReport {
    business_status: String,
    summary: String,
    completed: Vec<String>,
    remaining: Vec<String>,
    blocked_reason: String,
}

fn validated_report(bytes: &[u8]) -> Option<FinalReport> {
    serde_json::from_slice::<FinalReport>(bytes)
        .ok()
        .filter(|report| {
            matches!(
                report.business_status.as_str(),
                "completed" | "partial" | "blocked" | "unknown"
            ) && (report.business_status != "completed" || report.remaining.is_empty())
        })
}

fn report_from_text(text: &str) -> Option<FinalReport> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    if let Some(report) = validated_report(text.as_bytes()) {
        return Some(report);
    }
    let fenced = text
        .strip_prefix("```json")
        .or_else(|| text.strip_prefix("```JSON"))
        .and_then(|value| value.strip_suffix("```"))
        .map(str::trim);
    if let Some(report) = fenced.and_then(|value| validated_report(value.as_bytes())) {
        return Some(report);
    }
    if let (Some(start), Some(end)) = (text.find('{'), text.rfind('}')) {
        if start < end {
            if let Some(report) = validated_report(text[start..=end].as_bytes()) {
                return Some(report);
            }
        }
    }
    report_from_progress_text(text)
}

fn report_from_progress_text(text: &str) -> Option<FinalReport> {
    const HEADINGS: &[(&str, &[&str])] = &[
        (
            "completed",
            &[
                "今日已完成事项及凭证：",
                "今日已完成事项及凭证:",
                "Completed today and evidence:",
            ],
        ),
        (
            "remaining",
            &["未完成事项：", "未完成事项:", "Remaining items:"],
        ),
        (
            "blocked",
            &[
                "当日无法执行的具体原因：",
                "当日无法执行的具体原因:",
                "Specific reason it could not be executed today:",
            ],
        ),
        (
            "measures",
            &["已采取的处理措施：", "已采取的处理措施:", "Measures taken:"],
        ),
    ];
    let mut sections: [Vec<String>; 4] = std::array::from_fn(|_| Vec::new());
    let mut current = None;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let normalized = line.trim_start_matches(['-', '*', ' ', '•']).trim();
        let candidate = normalized.strip_prefix("**").unwrap_or(normalized);
        if let Some((index, heading)) =
            HEADINGS
                .iter()
                .enumerate()
                .find_map(|(index, (_, headings))| {
                    headings
                        .iter()
                        .find(|heading| {
                            candidate
                                .get(..heading.len())
                                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(heading))
                        })
                        .map(|heading| (index, *heading))
                })
        {
            current = Some(index);
            let remainder = candidate[heading.len()..]
                .trim()
                .trim_matches('*')
                .trim()
                .trim_start_matches(['-', ' ']);
            if !remainder.is_empty() {
                sections[index].push(remainder.to_owned());
            }
            continue;
        }
        if let Some(index) = current {
            sections[index].push(
                line.trim_start_matches(['-', '*', ' ', '•'])
                    .trim()
                    .trim_matches('*')
                    .trim()
                    .to_owned(),
            );
        }
    }
    if sections.iter().all(Vec::is_empty) {
        return None;
    }
    let empty_marker = |value: &str| {
        matches!(
            value.trim().trim_end_matches(['。', '.']),
            "" | "无" | "没有" | "暂无" | "none" | "n/a" | "nil"
        )
    };
    let values = |section: &[String]| {
        section
            .iter()
            .map(String::as_str)
            .filter(|value| !empty_marker(value))
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    let completed = values(&sections[0]);
    let remaining = values(&sections[1]);
    let blocked = values(&sections[2]);
    let measures = values(&sections[3]);
    let business_status = if !blocked.is_empty() {
        "blocked"
    } else if !remaining.is_empty() {
        "partial"
    } else if !completed.is_empty() {
        "completed"
    } else {
        "unknown"
    };
    let summary = completed
        .first()
        .or_else(|| blocked.first())
        .or_else(|| remaining.first())
        .or_else(|| measures.first())
        .cloned()
        .unwrap_or_else(|| "Local agent returned a progress report".into());
    Some(FinalReport {
        business_status: business_status.into(),
        summary,
        completed,
        remaining,
        blocked_reason: blocked
            .first()
            .cloned()
            .or_else(|| (business_status == "blocked").then(|| "The task was blocked".into()))
            .unwrap_or_default(),
    })
}

fn normalize_identity_document(
    document: &mut toml_edit::Document,
    auth: &Value,
) -> Result<(), String> {
    let api_key = if auth["auth_mode"] == "apikey" {
        Some(
            auth["OPENAI_API_KEY"]
                .as_str()
                .filter(|value| !value.trim().is_empty())
                .ok_or("CODEX_LOCAL_PROJECTED_API_KEY_MISSING")?,
        )
    } else {
        None
    };
    let selected = document
        .get("model_provider")
        .and_then(toml_edit::Item::as_str)
        .unwrap_or("openai")
        .to_owned();
    let Some(provider) = document
        .get_mut("model_providers")
        .and_then(|providers| providers.get_mut(&selected))
        .and_then(toml_edit::Item::as_table_like_mut)
    else {
        return Ok(());
    };
    provider.remove("env_key");
    // Only the selected account's projection may supply the provider credential.
    // Source-home tokens and inherited auth headers must never win precedence.
    if let Some(key) = api_key {
        provider.insert("experimental_bearer_token", toml_edit::value(key));
    } else {
        provider.remove("experimental_bearer_token");
    }
    for name in ["http_headers", "env_http_headers"] {
        if let Some(headers) = provider
            .get_mut(name)
            .and_then(toml_edit::Item::as_table_like_mut)
        {
            let auth_headers: Vec<_> = headers
                .iter()
                .map(|(name, _)| name.to_owned())
                .filter(|name| {
                    ["authorization", "api-key", "x-api-key"]
                        .iter()
                        .any(|auth| name.eq_ignore_ascii_case(auth))
                })
                .collect();
            for header in auth_headers {
                headers.remove(&header);
            }
        }
    }
    Ok(())
}

fn normalize_managed_identity(home: &Path) -> Result<(), String> {
    let path = home.join("config.toml");
    let mut document = fs::read_to_string(&path)
        .map_err(|_| "CODEX_LOCAL_MANAGED_CONFIG_UNREADABLE")?
        .parse::<toml_edit::Document>()
        .map_err(|_| "CODEX_LOCAL_MANAGED_CONFIG_INVALID")?;
    let auth = crate::modules::codex_account::read_configured_codex_auth_value(home)?
        .ok_or("CODEX_LOCAL_PROJECTED_AUTH_MISSING")?;
    normalize_identity_document(&mut document, &auth)?;
    crate::modules::atomic_write::write_string_atomic(&path, &document.to_string())
}

const TOOL_EVENT_KINDS: &[&str] = &[
    "function_call",
    "command_execution",
    "local_shell_call",
    "custom_tool_call",
    "tool_call",
    "mcp_tool_call",
];

fn tool_kind(value: Option<&str>) -> Option<&str> {
    let value = value?;
    let base = value
        .strip_suffix(".completed")
        .or_else(|| value.strip_suffix("_completed"))
        .or_else(|| value.strip_suffix(":completed"))
        .unwrap_or(value);
    TOOL_EVENT_KINDS.iter().copied().find(|kind| *kind == base)
}

fn tool_event_status(event: &Value) -> (bool, bool) {
    let event_type = event["type"].as_str().unwrap_or_default();
    if matches!(
        event_type,
        "item.started" | "item.updated" | "item.completed"
    ) {
        let is_tool = tool_kind(event["item"]["type"].as_str()).is_some();
        return (is_tool, is_tool && event_type == "item.completed");
    }
    if tool_kind(Some(event_type)).is_some() {
        return (true, true);
    }
    (false, false)
}

fn tool_event_succeeded(event: &Value) -> bool {
    let item = if event["type"] == "item.completed" {
        &event["item"]
    } else {
        event
    };
    if !item["error"].is_null() {
        return false;
    }
    match tool_kind(item["type"].as_str()) {
        Some("command_execution" | "local_shell_call") => {
            item["exit_code"].as_i64() == Some(0)
                && matches!(item["status"].as_str(), None | Some("completed"))
        }
        Some("mcp_tool_call") => {
            item["status"] == "completed"
                && !item["result"].is_null()
                && item["result"]["isError"].as_bool() != Some(true)
                && item["result"]["is_error"].as_bool() != Some(true)
        }
        _ => false,
    }
}

fn event_error_message(event: &Value) -> Option<String> {
    event["message"]
        .as_str()
        .or_else(|| event["error"].as_str())
        .or_else(|| event["error"]["message"].as_str())
        .or_else(|| event["error"]["detail"].as_str())
        .or_else(|| event["reason"].as_str())
        .or_else(|| event["code"].as_str())
        .filter(|message| !message.trim().is_empty())
        .map(str::to_owned)
}

fn report_from_events(bytes: &[u8]) -> Option<FinalReport> {
    let mut found = None;
    for line in bytes.split(|byte| *byte == b'\n') {
        let Ok(event) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        let event_type = event["type"].as_str().unwrap_or_default();
        let item_type = event["item"]["type"].as_str().unwrap_or_default();
        let message_event = event_type == "item.completed"
            && matches!(
                item_type,
                "agent_message" | "assistant_message" | "message" | "assistant"
            );
        if !message_event {
            continue;
        }
        let candidates = [
            event["item"]["text"].as_str(),
            event["item"]["content"].as_str(),
        ]
        .into_iter()
        .flatten()
        .chain(
            event["item"]["content"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|content| content["text"].as_str()),
        );
        for candidate in candidates {
            if let Some(report) = report_from_text(candidate) {
                found = Some(report);
            }
        }
    }
    found
}

fn invalid_report_diagnostic(event_error: Option<String>, cli_error: Option<String>) -> String {
    let detail = event_error
        .or(cli_error)
        .filter(|message| !message.trim().is_empty());
    match detail {
        Some(detail) => format!("CODEX_LOCAL_REPORT_INVALID:{}", detail.trim()),
        None => "CODEX_LOCAL_REPORT_INVALID".into(),
    }
}

async fn stop_and_wait(child: &mut tokio::process::Child) {
    // Never kill the supervisor on drop: EOF gives it time to clean its private
    // group. If cleanup exceeds its bound, its manifest continues to block reuse.
    drop(child.stdin.take());
    if tokio::time::timeout(Duration::from_secs(8), child.wait())
        .await
        .is_err()
    {
        let _ = child.start_kill();
        let _ = child.wait().await;
    }
}

async fn bounded_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    line: &mut Vec<u8>,
) -> Result<Option<bool>, std::io::Error> {
    line.clear();
    let mut oversized = false;
    let mut observed = false;
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(observed.then_some(!oversized));
        }
        observed = true;
        let end = available
            .iter()
            .position(|byte| *byte == b'\n')
            .map(|index| index + 1);
        let count = end.unwrap_or(available.len());
        if !oversized {
            if line.len() + count <= MAX_EVENT_BYTES {
                line.extend_from_slice(&available[..count]);
            } else {
                oversized = true;
                line.clear();
            }
        }
        reader.consume(count);
        if end.is_some() {
            return Ok(Some(!oversized));
        }
    }
}

#[derive(Default)]
struct CapturedLog {
    tools: u32,
    successful_tools: u32,
    cleanup: bool,
    agent_started: bool,
    tool_started: bool,
    last_error: Option<String>,
}

async fn capture_log<R: tokio::io::AsyncRead + Unpin>(
    stream: R,
    path: std::path::PathBuf,
    parse_events: bool,
) -> Result<CapturedLog, String> {
    let mut reader = BufReader::new(stream);
    let mut file = tokio::fs::File::create(path)
        .await
        .map_err(|e| e.to_string())?;
    let mut total = 0usize;
    let mut captured = CapturedLog::default();
    let mut line = Vec::new();
    while let Some(complete) = bounded_line(&mut reader, &mut line)
        .await
        .map_err(|e| e.to_string())?
    {
        if !complete {
            continue;
        }
        if parse_events {
            if let Ok(event) = serde_json::from_slice::<Value>(&line) {
                if matches!(
                    event["type"].as_str(),
                    Some("error" | "turn.failed" | "cockpit.process.error")
                ) {
                    captured.last_error = event_error_message(&event).or(captured.last_error);
                }
                captured.agent_started |= matches!(
                    event["type"].as_str(),
                    Some("thread.started" | "turn.started" | "item.started" | "item.completed")
                );
                let (started, completed) = tool_event_status(&event);
                captured.tool_started |= started;
                if completed {
                    captured.tools = captured.tools.saturating_add(1);
                    if tool_event_succeeded(&event) {
                        captured.successful_tools = captured.successful_tools.saturating_add(1);
                    }
                }
                if event["type"] == "cockpit.process.exited" {
                    captured.cleanup = event["cleanup_complete"].as_bool() == Some(true);
                }
            }
        } else if let Ok(message) = std::str::from_utf8(&line) {
            let message = message.trim();
            if !message.is_empty() {
                captured.last_error = Some(message.to_owned());
            }
        }
        if total + line.len() <= MAX_LOG_BYTES {
            file.write_all(&line).await.map_err(|e| e.to_string())?;
            total += line.len();
        }
    }
    file.sync_all().await.map_err(|e| e.to_string())?;
    Ok(captured)
}

pub async fn execute(
    config: &LocalTaskConfig,
    invocation: &Invocation,
    run_directory: &Path,
    prompt: &str,
    model: Option<&str>,
    effort: Option<&str>,
    cancel: Arc<AtomicBool>,
    deadline: tokio::time::Instant,
) -> Result<ExecutionOutput, String> {
    fs::create_dir_all(run_directory).map_err(|e| e.to_string())?;
    let run_directory = run_directory.canonicalize().map_err(|e| e.to_string())?;
    let run_directory = run_directory.as_path();
    let config = &config.normalized()?;
    let home = &invocation.home;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(run_directory, fs::Permissions::from_mode(0o700))
            .map_err(|e| e.to_string())?;
    }
    let node = environment::resolve_node()?;
    if invocation.managed {
        normalize_managed_identity(home)?;
    }
    let base = crate::modules::codex_wakeup::build_resolved_cli_command()?;
    let mut args: Vec<String> = base
        .get_args()
        .map(|value| value.to_string_lossy().into())
        .collect();
    args.extend([
        "--no-daemon".into(),
        "exec".into(),
        "--json".into(),
        "--color".into(),
        "never".into(),
        "--skip-git-repo-check".into(),
        "--sandbox".into(),
        config.sandbox_mode.clone(),
        "-c".into(),
        "approval_policy=\"never\"".into(),
        "-C".into(),
        config.working_directory.clone(),
    ]);
    // The task owns command-write grants, even when native config is wider.
    args.extend([
        "-c".into(),
        "sandbox_workspace_write.writable_roots=[]".into(),
    ]);
    if !invocation.managed {
        if let Some(profile) = &config.profile_name {
            args.extend(["--profile".into(), profile.clone()]);
        }
    }
    for value in &invocation.overrides {
        args.extend(["-c".into(), value.clone()]);
    }
    if config.sandbox_mode == "workspace-write" {
        let network = match config.network_policy.as_deref() {
            Some("inherit") => None,
            Some("on") => Some(true),
            Some("off") => Some(false),
            _ => Some(config.network_access),
        };
        if let Some(network) = network {
            args.extend([
                "-c".into(),
                format!("sandbox_workspace_write.network_access={network}"),
            ]);
        }
    }
    for path in &config.additional_writable_directories {
        args.extend(["--add-dir".into(), path.clone()]);
    }
    if let Some(model) = model.or(invocation.default_model.as_deref()) {
        args.extend(["--model".into(), model.to_string()]);
    }
    if let Some(effort) = effort {
        // Value serialization provides TOML quoting rather than shell interpolation.
        args.extend([
            "-c".into(),
            format!("model_reasoning_effort={}", toml_edit::Value::from(effort)),
        ]);
    }
    let schema_path = run_directory.join("result-schema.json");
    let final_path = run_directory.join("result.json");
    let schema = json!({
        "type":"object", "properties":{
            "business_status":{"type":"string","enum":["completed","partial","blocked","unknown"]},
            "summary":{"type":"string"},
            "completed":{"type":"array","items":{"type":"string"}},
            "remaining":{"type":"array","items":{"type":"string"}},
            "blocked_reason":{"type":"string"}
        },
        "required":["business_status","summary","completed","remaining","blocked_reason"],
        "additionalProperties":false
    });
    fs::write(
        &schema_path,
        serde_json::to_vec(&schema).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    args.extend([
        "--output-schema".into(),
        schema_path.to_string_lossy().into(),
        "--output-last-message".into(),
        final_path.to_string_lossy().into(),
        "-".into(),
    ]);
    let prompt_path = run_directory.join("prompt.txt");
    fs::write(
        &prompt_path,
        format!(
        "{prompt}\n\nExecution reporting: distinguish actual actions and receipts from analysis. \
         Report required actions that failed or could not be verified. \
         Never invent successful tool calls. Return the supplied structured final report."
    ),
    )
    .map_err(|e| e.to_string())?;
    let specification = json!({
        "program":base.get_program().to_string_lossy(), "args":args,
        "cwd":config.working_directory, "promptFile":prompt_path.to_string_lossy(),
        "processFile":run_directory.join("process.json").to_string_lossy(),
    });
    let spec_path = run_directory.join("launch.json");
    let mut command = tokio::process::Command::new(node);
    command
        .arg("-e")
        .arg(SUPERVISOR)
        .arg("--")
        .arg(&spec_path)
        .current_dir(&config.working_directory)
        .env("CODEX_HOME", home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(false);
    let path = std::env::join_paths(crate::modules::codex_wakeup::collect_runtime_search_dirs())
        .map_err(|e| e.to_string())?;
    command.env("PATH", path);
    for (name, value) in base.get_envs() {
        match value {
            Some(value) => {
                command.env(name, value);
            }
            None => {
                command.env_remove(name);
            }
        }
    }
    for name in [
        "CODEX_THREAD_ID",
        "CODEX_SESSION_ID",
        "CODEX_TOOL_CALL_ID",
        "CODEX_CI",
    ] {
        command.env_remove(name);
    }
    if invocation.managed || invocation.has_model_override() {
        for name in [
            "CODEX_API_KEY",
            "OPENAI_API_KEY",
            "OPENAI_BASE_URL",
            "CODEX_ACCESS_TOKEN",
        ] {
            command.env_remove(name);
        }
    }
    for (name, value) in &invocation.environment {
        command.env(name, value);
    }
    command.env("CODEX_HOME", home);
    crate::modules::atomic_write::write_string_atomic(&spec_path, &specification.to_string())?;
    let mut child = command.spawn().map_err(|e| {
        // OS spawn failure guarantees no supervisor exists. Preserve that
        // evidence so the prepared launch specification does not retain a lease.
        let _ = crate::modules::atomic_write::write_string_atomic(
            &run_directory.join("process.json"),
            &json!({"state":"not_started","cleanup_complete":true}).to_string(),
        );
        format!("CODEX_LOCAL_SPAWN_FAILED:{e}")
    })?;
    // Keeping this pipe open is the host-lifetime signal. Dropping it stops the CLI group.
    let Some(mut lifetime) = child.stdin.take() else {
        stop_and_wait(&mut child).await;
        return Err("CODEX_LOCAL_SUPERVISOR_INPUT".into());
    };
    let Some(stdout) = child.stdout.take() else {
        drop(lifetime);
        stop_and_wait(&mut child).await;
        return Err("CODEX_LOCAL_STDOUT".into());
    };
    let Some(stderr) = child.stderr.take() else {
        drop(lifetime);
        stop_and_wait(&mut child).await;
        return Err("CODEX_LOCAL_STDERR".into());
    };
    let event_path = run_directory.join("events.jsonl");
    let error_path = run_directory.join("stderr.txt");
    let mut events = tokio::spawn(capture_log(stdout, event_path.clone(), true));
    let mut errors = tokio::spawn(capture_log(stderr, error_path.clone(), false));
    let mut execution = "completed";
    let status = tokio::select! {
        biased;
        _ = cancelled(cancel.clone()) => { execution = "cancelled"; None },
        _ = tokio::time::sleep_until(deadline) => {
            cancel.store(true, Ordering::SeqCst);
            execution = "timed_out";
            None
        },
        status = child.wait() => Some(status),
    };
    if status.is_none() {
        let _ = lifetime.write_all(b"cancel\n").await;
        drop(lifetime);
        stop_and_wait(&mut child).await;
    } else {
        drop(lifetime);
        if !matches!(status, Some(Ok(status)) if status.success()) {
            execution = "failed";
        }
        if matches!(status, Some(Err(_))) {
            stop_and_wait(&mut child).await;
        }
    }
    let (event_result, error_result) = tokio::join!(
        tokio::time::timeout(Duration::from_secs(2), &mut events),
        tokio::time::timeout(Duration::from_secs(2), &mut errors),
    );
    events.abort();
    errors.abort();
    let captured = event_result
        .map_err(|_| "CODEX_LOCAL_EVENT_DRAIN_TIMEOUT")?
        .map_err(|e| e.to_string())??;
    let cli_error = error_result
        .map_err(|_| "CODEX_LOCAL_STDERR_DRAIN_TIMEOUT")?
        .map_err(|e| e.to_string())??
        .last_error;
    let manifest_cleanup = fs::read(run_directory.join("process.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .is_some_and(|record| record["state"] == "finished" && record["cleanup_complete"] == true);
    let cleanup_complete =
        captured.cleanup && manifest_cleanup && !owned_supervisor_alive(run_directory);
    let event_bytes = fs::read(&event_path).ok();
    let report = fs::read(&final_path)
        .ok()
        .and_then(|bytes| std::str::from_utf8(&bytes).ok().and_then(report_from_text))
        .or_else(|| event_bytes.as_deref().and_then(report_from_events));
    let business = report
        .as_ref()
        .map(|value| value.business_status.as_str())
        .unwrap_or("unknown");
    let report_completed_without_tools = report
        .as_ref()
        .is_some_and(|value| value.business_status == "completed" && captured.tools == 0);
    let report_completed_without_success = report.as_ref().is_some_and(|value| {
        value.business_status == "completed" && captured.successful_tools == 0
    });
    let business = if report_completed_without_success {
        "unknown"
    } else {
        business
    };
    let reason = report
        .as_ref()
        .map(|value| value.blocked_reason.as_str())
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let diagnostic = if execution == "failed" {
        let mut detail = fs::read_to_string(&error_path).unwrap_or_default();
        if detail.trim().is_empty() {
            detail = captured.last_error.or(cli_error).unwrap_or_else(|| {
                "CLI exited unsuccessfully; see process.json for its exit status".into()
            });
        }
        for (_, secret) in &invocation.environment {
            if !secret.is_empty() {
                detail = detail.replace(secret, "[REDACTED]");
            }
        }
        let detail: String = detail
            .chars()
            .filter(|c| !c.is_control() || *c == '\n')
            .take(2048)
            .collect();
        Some(format!("CODEX_LOCAL_CLI_FAILED:{}", detail.trim()))
    } else if report.is_none() {
        let mut detail = invalid_report_diagnostic(captured.last_error, cli_error);
        for (_, secret) in &invocation.environment {
            if !secret.is_empty() {
                detail = detail.replace(secret, "[REDACTED]");
            }
        }
        Some(detail)
    } else {
        None
    };
    let interrupted = !cleanup_complete
        || matches!(execution, "cancelled" | "timed_out")
        || (captured.tool_started
            && (execution != "completed" || business == "unknown" || report.is_none()));
    Ok(ExecutionOutput {
        reply: report
            .as_ref()
            .map(|value| value.summary.as_str())
            .map(str::to_owned)
            .or_else(|| diagnostic.clone())
            .unwrap_or_else(|| "Local agent returned no validated report".into()),
        result: LocalTaskResult {
            execution_status: execution.into(),
            business_status: if execution == "completed" && cleanup_complete {
                business.into()
            } else if execution == "failed" && !captured.agent_started && cleanup_complete {
                "not_evaluated".into()
            } else {
                "unknown".into()
            },
            evidence_level: if captured.tools > 0 {
                "tool_observed"
            } else if report.is_some() {
                "agent_report"
            } else {
                "none"
            }
            .into(),
            tool_count: captured.tools,
            blocked_reason: if !cleanup_complete {
                diagnostic.as_ref().map_or_else(
                    || Some("CODEX_LOCAL_PROCESS_CLEANUP_UNVERIFIED".into()),
                    |detail| Some(format!("CODEX_LOCAL_PROCESS_CLEANUP_UNVERIFIED:{detail}")),
                )
            } else if diagnostic.is_some() {
                diagnostic
            } else if report_completed_without_tools {
                Some("CODEX_LOCAL_TOOL_EVIDENCE_MISSING".into())
            } else if report_completed_without_success {
                Some("CODEX_LOCAL_TOOL_SUCCESS_UNVERIFIED".into())
            } else if report.is_none() {
                Some("CODEX_LOCAL_REPORT_INVALID".into())
            } else {
                reason
            },
        },
        interrupted,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cli_json_error_survives_when_stderr_is_empty() {
        let directory = tempfile::tempdir().unwrap();
        let input = b"{\"type\":\"turn.started\"}\n{\"type\":\"turn.failed\",\"error\":{\"message\":\"Model route unavailable\"}}\n";
        let captured = capture_log(&input[..], directory.path().join("events.jsonl"), true)
            .await
            .unwrap();
        assert_eq!(captured.tools, 0);
        assert!(!captured.cleanup);
        assert!(captured.agent_started);
        assert!(!captured.tool_started);
        assert_eq!(
            captured.last_error.as_deref(),
            Some("Model route unavailable")
        );
    }

    #[tokio::test]
    async fn tool_event_families_count_as_observations_without_proving_success() {
        let directory = tempfile::tempdir().unwrap();
        let mut input = Vec::new();
        for kind in TOOL_EVENT_KINDS {
            input.extend_from_slice(
                serde_json::to_string(&json!({
                    "type":"item.started", "item":{"type":kind}
                }))
                .unwrap()
                .as_bytes(),
            );
            input.push(b'\n');
            input.extend_from_slice(
                serde_json::to_string(&json!({
                    "type":"item.completed", "item":{"type":kind}
                }))
                .unwrap()
                .as_bytes(),
            );
            input.push(b'\n');
            input.extend_from_slice(
                serde_json::to_string(&json!({"type":format!("{kind}.completed")}))
                    .unwrap()
                    .as_bytes(),
            );
            input.push(b'\n');
        }
        let captured = capture_log(&input[..], directory.path().join("events.jsonl"), true)
            .await
            .unwrap();
        assert_eq!(captured.tools, TOOL_EVENT_KINDS.len() as u32 * 2);
        assert_eq!(captured.successful_tools, 0);
        assert!(captured.tool_started);
        for kind in TOOL_EVENT_KINDS {
            assert_eq!(
                tool_event_status(&json!({"type":format!("{kind}_completed")})),
                (true, true)
            );
            assert_eq!(
                tool_event_status(&json!({
                    "type":"item.completed", "item":{"type":kind}
                })),
                (true, true)
            );
        }
    }

    #[tokio::test]
    async fn tool_success_requires_a_result_and_allows_a_successful_retry() {
        let directory = tempfile::tempdir().unwrap();
        let mut input = Vec::new();
        for (item, expected) in [
            (
                json!({"type":"command_execution","exit_code":1,"status":"completed"}),
                false,
            ),
            (
                json!({"type":"command_execution","exit_code":0,"status":"failed"}),
                false,
            ),
            (
                json!({"type":"command_execution","exit_code":0,"status":"in_progress"}),
                false,
            ),
            (
                json!({"type":"command_execution","status":"completed"}),
                false,
            ),
            (
                json!({"type":"mcp_tool_call","status":"completed","error":{"message":"failed"},"result":{}}),
                false,
            ),
            (
                json!({"type":"mcp_tool_call","status":"completed","result":{"isError":true}}),
                false,
            ),
            (
                json!({"type":"mcp_tool_call","status":"completed","result":{"is_error":true}}),
                false,
            ),
            (json!({"type":"mcp_tool_call","status":"completed"}), false),
            (json!({"type":"function_call","status":"completed"}), false),
            (
                json!({"type":"command_execution","exit_code":0,"status":"completed"}),
                true,
            ),
            (
                json!({"type":"mcp_tool_call","status":"completed","result":{"content":[]}}),
                true,
            ),
        ] {
            let event = json!({"type":"item.completed","item":item});
            assert_eq!(tool_event_succeeded(&event), expected, "{event}");
            input.extend(serde_json::to_vec(&event).unwrap());
            input.push(b'\n');
        }
        let captured = capture_log(&input[..], directory.path().join("events.jsonl"), true)
            .await
            .unwrap();
        assert_eq!(captured.tools, 11);
        assert_eq!(captured.successful_tools, 2);
    }

    #[tokio::test]
    async fn invalid_report_keeps_last_cli_error_for_blocking_diagnostic() {
        let directory = tempfile::tempdir().unwrap();
        let cli_error = capture_log(
            &b"warning: retrying\nCLI route unavailable\n"[..],
            directory.path().join("stderr.txt"),
            false,
        )
        .await
        .unwrap()
        .last_error;
        assert_eq!(cli_error.as_deref(), Some("CLI route unavailable"));
        assert_eq!(
            invalid_report_diagnostic(Some("structured event failed".into()), cli_error.clone(),),
            "CODEX_LOCAL_REPORT_INVALID:structured event failed"
        );
        assert_eq!(
            invalid_report_diagnostic(None, cli_error),
            "CODEX_LOCAL_REPORT_INVALID:CLI route unavailable"
        );
        assert_eq!(
            invalid_report_diagnostic(None, None),
            "CODEX_LOCAL_REPORT_INVALID"
        );
        assert_eq!(
            event_error_message(&json!({
                "type":"cockpit.process.error", "code":"EXECUTABLE_NOT_FOUND"
            })),
            Some("EXECUTABLE_NOT_FOUND".into())
        );
    }

    #[test]
    fn final_report_can_be_recovered_from_a_completed_message_event() {
        let report = json!({
            "business_status":"blocked", "summary":"fixture",
            "completed":[], "remaining":["fixture"], "blocked_reason":"fixture"
        });
        let events = serde_json::to_vec(&json!({
            "type":"item.completed",
            "item":{"type":"agent_message","content":[{"type":"output_text","text":report.to_string()}]}
        })).unwrap();
        let parsed = report_from_events(&events).expect("message event report");
        assert_eq!(parsed.business_status, "blocked");
        assert_eq!(parsed.remaining, vec!["fixture"]);
    }

    #[test]
    fn progress_report_text_is_accepted_as_a_blocked_business_report() {
        let report = report_from_text(
            "- **今日已完成事项及凭证：** 无\n- **未完成事项：** 获取审批待办\n- **当日无法执行的具体原因：** 当前会话未接入本地终端\n- **已采取的处理措施：** 已报告工具接入阻塞",
        )
        .expect("progress report");
        assert_eq!(report.business_status, "blocked");
        assert!(report.completed.is_empty());
        assert_eq!(report.remaining, vec!["获取审批待办"]);
        assert_eq!(report.blocked_reason, "当前会话未接入本地终端");
    }

    #[test]
    fn event_report_ignores_tool_json_and_keeps_the_last_assistant_report() {
        let first = json!({
            "business_status":"partial", "summary":"first",
            "completed":["one"], "remaining":["two"], "blocked_reason":""
        });
        let last = json!({
            "business_status":"completed", "summary":"last",
            "completed":["one", "two"], "remaining":[], "blocked_reason":""
        });
        let events = [
            json!({
                "type":"item.completed",
                "item":{"type":"function_call","content":[{"type":"output_text","text":first.to_string()}]}
            }),
            json!({
                "type":"item.completed",
                "item":{"type":"agent_message","content":[{"type":"output_text","text":first.to_string()}]}
            }),
            json!({
                "type":"item.completed",
                "item":{"type":"agent_message","content":[{"type":"output_text","text":last.to_string()}]}
            }),
        ]
        .into_iter()
        .map(|event| serde_json::to_string(&event).unwrap())
        .collect::<Vec<_>>()
        .join("\n");
        let parsed = report_from_events(events.as_bytes()).expect("assistant report");
        assert_eq!(parsed.summary, "last");
        assert_eq!(parsed.business_status, "completed");
    }

    #[test]
    fn report_requires_the_entire_schema_and_rejects_extra_or_mistyped_fields() {
        let valid = json!({
            "business_status":"completed", "summary":"fixture",
            "completed":["observed action"], "remaining":[], "blocked_reason":""
        });
        assert!(validated_report(&serde_json::to_vec(&valid).unwrap()).is_some());
        for field in ["summary", "completed", "remaining", "blocked_reason"] {
            let mut missing = valid.clone();
            missing.as_object_mut().unwrap().remove(field);
            assert!(
                validated_report(&serde_json::to_vec(&missing).unwrap()).is_none(),
                "{field}"
            );
        }
        let mut invalid = valid.clone();
        invalid["completed"] = json!([true]);
        assert!(validated_report(&serde_json::to_vec(&invalid).unwrap()).is_none());
        invalid = valid;
        invalid["unrecognized"] = json!(true);
        assert!(validated_report(&serde_json::to_vec(&invalid).unwrap()).is_none());
        invalid.as_object_mut().unwrap().remove("unrecognized");
        invalid["remaining"] = json!(["unfinished required work"]);
        assert!(validated_report(&serde_json::to_vec(&invalid).unwrap()).is_none());
    }

    #[test]
    fn selected_account_replaces_source_auth_overrides_and_preserves_other_headers_and_providers() {
        let mut document: toml_edit::Document = r#"
model_provider = "selected"
[model_providers.selected]
base_url = "https://fixture.invalid/v1"
env_key = "SOURCE_API_KEY"
experimental_bearer_token = "stale-source-key"
http_headers = { Authorization = "stale", API-Key = "stale", X-API-Key = "stale", X-Project = "keep" }
[model_providers.selected.env_http_headers]
authorization = "SOURCE_TOKEN"
X-API-Key = "SOURCE_KEY"
X-Workspace = "KEEP_WORKSPACE"
[model_providers.other]
env_key = "KEEP_OTHER_KEY"
experimental_bearer_token = "keep-other-provider"
"#.parse().unwrap();
        normalize_identity_document(
            &mut document,
            &json!({
                "auth_mode":"apikey", "OPENAI_API_KEY":"selected-account-fixture-key"
            }),
        )
        .unwrap();
        let provider = &document["model_providers"]["selected"];
        assert!(provider.get("env_key").is_none());
        assert_eq!(
            provider["experimental_bearer_token"].as_str(),
            Some("selected-account-fixture-key")
        );
        for name in ["Authorization", "API-Key", "X-API-Key"] {
            assert!(provider["http_headers"].get(name).is_none());
        }
        assert_eq!(provider["http_headers"]["X-Project"].as_str(), Some("keep"));
        assert!(provider["env_http_headers"].get("authorization").is_none());
        assert!(provider["env_http_headers"].get("X-API-Key").is_none());
        assert_eq!(
            provider["env_http_headers"]["X-Workspace"].as_str(),
            Some("KEEP_WORKSPACE")
        );
        assert_eq!(
            document["model_providers"]["other"]["env_key"].as_str(),
            Some("KEEP_OTHER_KEY")
        );
        normalize_identity_document(
            &mut document,
            &json!({"tokens":{"access_token":"oauth-fixture"}}),
        )
        .unwrap();
        assert!(document["model_providers"]["selected"]
            .get("experimental_bearer_token")
            .is_none());
        assert_eq!(
            document["model_providers"]["selected"]["base_url"].as_str(),
            Some("https://fixture.invalid/v1")
        );
        assert_eq!(
            document["model_providers"]["selected"]["http_headers"]["X-Project"].as_str(),
            Some("keep")
        );
    }

    #[test]
    fn recovery_treats_unreadable_or_missing_launched_ownership_as_unknown() {
        let temp = tempfile::tempdir().unwrap();
        assert!(!owned_supervisor_alive(temp.path()));
        fs::write(temp.path().join("launch.json"), "{}").unwrap();
        assert!(owned_supervisor_alive(temp.path()));
        fs::write(temp.path().join("process.json"), "{invalid").unwrap();
        assert!(owned_supervisor_alive(temp.path()));
        fs::write(
            temp.path().join("process.json"),
            json!({"pid":i32::MAX, "identity":"old supervisor only"}).to_string(),
        )
        .unwrap();
        assert!(owned_supervisor_alive(temp.path()));
        fs::write(
            temp.path().join("process.json"),
            json!({"state":"not_started","cleanup_complete":true}).to_string(),
        )
        .unwrap();
        assert!(!owned_supervisor_alive(temp.path()));
    }

    #[test]
    fn recovery_recognizes_a_live_supervisor_even_before_group_release() {
        let temp = tempfile::tempdir().unwrap();
        let pid = std::process::id();
        let identity = process_identity(pid).unwrap();
        fs::write(
            temp.path().join("process.json"),
            json!({
                "state":"starting", "supervisor":{"pid":pid, "identity":identity},
                "group":null
            })
            .to_string(),
        )
        .unwrap();
        assert!(owned_supervisor_alive(temp.path()));
    }

    #[cfg(unix)]
    #[test]
    fn recovery_recognizes_a_live_cli_group_when_the_supervisor_is_gone() {
        use std::os::unix::process::CommandExt;
        let temp = tempfile::tempdir().unwrap();
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .unwrap();
        let pid = child.id();
        let identity = process_identity(pid).unwrap();
        fs::write(
            temp.path().join("process.json"),
            json!({
                "state":"running",
                "supervisor":{"pid":i32::MAX, "identity":"gone"},
                "group":{"pid":pid, "identity":identity}
            })
            .to_string(),
        )
        .unwrap();
        let alive = owned_supervisor_alive(temp.path());
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(alive);
        assert!(!owned_supervisor_alive(temp.path()));
    }

    #[tokio::test]
    async fn oversized_lines_are_drained_without_unbounded_allocation() {
        let mut input = vec![b'x'; MAX_EVENT_BYTES + 100];
        input.extend_from_slice(b"\n{\"next\":true}\n");
        let mut reader = BufReader::new(input.as_slice());
        let mut line = Vec::new();
        assert_eq!(
            bounded_line(&mut reader, &mut line).await.unwrap(),
            Some(false)
        );
        assert!(line.is_empty());
        assert!(line.capacity() <= MAX_EVENT_BYTES);
        assert_eq!(
            bounded_line(&mut reader, &mut line).await.unwrap(),
            Some(true)
        );
        assert_eq!(line, b"{\"next\":true}\n");
        assert_eq!(bounded_line(&mut reader, &mut line).await.unwrap(), None);
    }
}
