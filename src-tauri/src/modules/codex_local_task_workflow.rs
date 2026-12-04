//! Narrow native-approval tools. The generic CLI runner does not inherit this
//! journal's guarantees for arbitrary shell or external MCP writes.
use super::environment;
use crate::modules::codex_local_task_store::{
    OccurrenceState, Operation, OperationRequest, OperationState, Store,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::HashSet,
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        atomic::{AtomicBool, AtomicU32, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    task::JoinHandle,
};

const MCP: &str = include_str!("../../../scripts/codex-local-approval-mcp.cjs");
const MAX_BYTES: usize = 4 * 1024 * 1024;
const CLI_TIMEOUT: Duration = Duration::from_secs(30);
const TOOL_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowSummary {
    pub tool_count: u32,
    pub attempted_writes: u32,
    pub accepted_writes: u32,
    pub verified_writes: u32,
    pub unknown_operations: u32,
    pub coverage_verified: bool,
    pub needs_attention: bool,
    pub blocked_reason: Option<String>,
}

pub struct WorkflowAdapter {
    entry: Value,
    context: Arc<Context>,
    stop: Arc<AtomicBool>,
    listener: Option<JoinHandle<()>>,
    spec_path: PathBuf,
}

fn normalized_name(workflow: Option<&str>) -> Option<&str> {
    workflow.map(str::trim).filter(|value| !value.is_empty())
}

pub fn uses_managed_identity(workflow: Option<&str>) -> bool {
    normalized_name(workflow) == Some("feishu_approval")
}

pub fn is_supported(_workflow: Option<&str>) -> bool {
    true
}

pub async fn start_for(
    workflow: Option<&str>,
    store: Store,
    run_id: String,
    revision: String,
    managed_home: PathBuf,
    run_dir: PathBuf,
    working_directory: PathBuf,
    cancel: Arc<AtomicBool>,
    write_authorizations: Vec<String>,
) -> Result<Option<WorkflowAdapter>, String> {
    match normalized_name(workflow) {
        None | Some("generic") => Ok(None),
        Some("feishu_approval") => start(
            store,
            run_id,
            revision,
            managed_home,
            run_dir,
            working_directory,
            cancel,
            write_authorizations,
        )
        .await
        .map(Some),
        Some(_) => Ok(None),
    }
}

pub async fn reconcile_for(
    workflow: Option<&str>,
    store: Store,
    run_id: String,
    home: PathBuf,
    working_directory: PathBuf,
) -> Result<Option<WorkflowSummary>, String> {
    match normalized_name(workflow) {
        None | Some("generic") => Ok(None),
        Some("feishu_approval") => reconcile(store, run_id, home, working_directory)
            .await
            .map(Some),
        Some(_) => Ok(None),
    }
}

struct Context {
    store: Store,
    run_id: String,
    revision: String,
    home: PathBuf,
    cwd: PathBuf,
    cli: PathBuf,
    user_id: String,
    authorized_actions: HashSet<String>,
    cancel: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    tool_count: AtomicU32,
    attention: AtomicBool,
    reason: Mutex<Option<String>>,
    coverage: Mutex<Coverage>,
}

#[derive(Default)]
struct Coverage {
    started: bool,
    valid: bool,
    complete: bool,
    expected_token: Option<String>,
    tokens: HashSet<String>,
    items: HashSet<(String, String)>,
    unsupported: HashSet<(String, String)>,
}

impl Coverage {
    fn observe(&mut self, request: &Value, page: &Value) {
        if self.complete || request["topic"] != "1" {
            return;
        }
        let token = request["page_token"].as_str().unwrap_or("");
        if !self.started {
            if !token.is_empty() {
                return;
            }
            self.started = true;
            self.valid = true;
        } else if self.expected_token.as_deref() != Some(token) {
            self.valid = false;
        }
        if !self.valid {
            return;
        }
        self.tokens.insert(token.to_string());
        let Some(tasks) = page["tasks"].as_array() else {
            self.valid = false;
            return;
        };
        for task in tasks {
            let Some(instance) = task["instance_code"]
                .as_str()
                .filter(|value| !value.is_empty())
            else {
                self.valid = false;
                return;
            };
            let Some(task_id) = task["task_id"].as_str().filter(|value| !value.is_empty()) else {
                self.valid = false;
                return;
            };
            let key = (instance.to_string(), task_id.to_string());
            if task["support_api_operate"].as_bool() == Some(false) {
                self.unsupported.insert(key.clone());
            }
            self.items.insert(key);
        }
        match page["has_more"].as_bool() {
            Some(false) => {
                self.complete = true;
                self.expected_token = None;
            }
            Some(true) => {
                let Some(next) = page["page_token"]
                    .as_str()
                    .filter(|token| !token.is_empty() && !self.tokens.contains(*token))
                else {
                    self.valid = false;
                    return;
                };
                self.expected_token = Some(next.to_string());
            }
            None => self.valid = false,
        }
    }

    fn verified(&self, operations: &[Operation]) -> bool {
        if !self.started || !self.valid || !self.complete {
            return false;
        }
        self.items.iter().all(|(instance, task)| {
            operations
                .iter()
                .enumerate()
                .filter(|(_, operation)| {
                    matches!(operation.action.as_str(), "approve" | "reject")
                        && operation.payload["instance_code"].as_str() == Some(instance.as_str())
                        && operation.payload["task_id"].as_str() == Some(task.as_str())
                        && target_verified(operation)
                })
                .any(|(decision_index, decision)| {
                    operations.iter().enumerate().any(|(report_index, report)| {
                        report.action == "report"
                            && report_index > decision_index
                            && report.payload["instance_code"].as_str() == Some(instance.as_str())
                            && report.created_at >= decision.updated_at
                            && target_verified(report)
                    })
                })
        })
    }
}

fn target_verified(operation: &Operation) -> bool {
    operation.state == OperationState::Accepted
        && operation
            .receipt
            .as_ref()
            .is_some_and(|receipt| receipt["target_verified"].as_bool() == Some(true))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BridgeRequest {
    token: String,
    name: String,
    arguments: Value,
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

fn private_write(path: &Path, value: &[u8]) -> Result<(), String> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path).map_err(|error| error.to_string())?;
    let result = file.write_all(value).and_then(|_| file.sync_all());
    if result.is_err() {
        drop(file);
        let _ = fs::remove_file(path);
    }
    result.map_err(|error| error.to_string())
}

/// Start after the run reaches Running and before spawning the model process.
/// The returned entry belongs only in this run's managed config.
pub async fn start(
    store: Store,
    run_id: String,
    revision: String,
    managed_home: PathBuf,
    run_dir: PathBuf,
    working_directory: PathBuf,
    cancel: Arc<AtomicBool>,
    write_authorizations: Vec<String>,
) -> Result<WorkflowAdapter, String> {
    let cli = environment::find_command("lark-cli").ok_or("CODEX_APPROVAL_CLI_REQUIRED")?;
    let node = environment::resolve_node()?;
    let occurrence = store.get(&run_id)?.ok_or("CODEX_APPROVAL_RUN_MISSING")?;
    if occurrence.state != OccurrenceState::Running || occurrence.revision != revision {
        return Err("CODEX_APPROVAL_RUN_NOT_ACTIVE".into());
    }
    fs::create_dir_all(&run_dir).map_err(|error| error.to_string())?;
    let stop = Arc::new(AtomicBool::new(false));
    let mut context = Context {
        store,
        run_id,
        revision,
        home: managed_home,
        cwd: working_directory,
        cli,
        user_id: String::new(),
        authorized_actions: write_authorizations.into_iter().collect(),
        cancel,
        stop: stop.clone(),
        tool_count: AtomicU32::new(0),
        attention: AtomicBool::new(false),
        reason: Mutex::new(None),
        coverage: Mutex::new(Coverage::default()),
    };
    context.user_id = verified_user(&context).await?;
    let context = Arc::new(context);
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .map_err(|_| "CODEX_APPROVAL_LISTENER_FAILED")?;
    let port = listener
        .local_addr()
        .map_err(|_| "CODEX_APPROVAL_LISTENER_FAILED")?
        .port();
    let token = uuid::Uuid::new_v4().simple().to_string();
    let script = run_dir.join("approval-mcp.cjs");
    let spec_path = run_dir.join("approval-mcp.json");
    private_write(&script, MCP.as_bytes())?;
    private_write(
        &spec_path,
        &serde_json::to_vec(&json!({"host":"127.0.0.1","port":port,"token":token}))
            .map_err(|error| error.to_string())?,
    )?;
    let entry = json!({
        "command":node.to_string_lossy(), "args":[script.to_string_lossy(),spec_path.to_string_lossy()]
    });
    let task_stop = stop.clone();
    let task_context = context.clone();
    let listener = tokio::spawn(async move {
        // Sequential dispatch also prevents same-run writes racing each other.
        loop {
            if task_stop.load(Ordering::SeqCst) || task_context.cancel.load(Ordering::SeqCst) {
                break;
            }
            tokio::select! {
                accepted = listener.accept() => {
                    match accepted {
                        Ok((stream, peer)) if peer.ip().is_loopback() => {
                            serve(stream, &token, &task_context).await;
                        },
                        Ok(_) => {},
                        Err(_) => break,
                    }
                },
                _ = tokio::time::sleep(Duration::from_millis(100)) => {},
            }
        }
    });
    Ok(WorkflowAdapter {
        entry,
        context,
        stop,
        listener: Some(listener),
        spec_path,
    })
}

impl WorkflowAdapter {
    pub fn mcp_config(&self) -> Value {
        self.entry.clone()
    }

    pub fn summary(&self) -> Result<WorkflowSummary, String> {
        summary(&self.context)
    }

    pub async fn shutdown(mut self) -> Result<WorkflowSummary, String> {
        self.stop.store(true, Ordering::SeqCst);
        // An already admitted command has a bounded 30-second lifetime.
        if let Some(mut listener) = self.listener.take() {
            let outcome = tokio::time::timeout(Duration::from_secs(35), &mut listener).await;
            if !matches!(outcome, Ok(Ok(()))) {
                listener.abort();
                let _ = listener.await;
                self.context.attention.store(true, Ordering::SeqCst);
                *self.context.reason.lock().unwrap() =
                    Some("CODEX_APPROVAL_SHUTDOWN_UNVERIFIED".into());
            }
        }
        // The script is a retained run artifact; the bearer capability is not.
        let _ = fs::remove_file(&self.spec_path);
        summary(&self.context)
    }
}

impl Drop for WorkflowAdapter {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = fs::remove_file(&self.spec_path);
        if let Some(mut listener) = self.listener.take() {
            // Let the in-flight handler save a known receipt or an unknown
            // result before stopping. This path also covers early runner errors.
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                runtime.spawn(async move {
                    if tokio::time::timeout(Duration::from_secs(8), &mut listener)
                        .await
                        .is_err()
                    {
                        listener.abort();
                        let _ = listener.await;
                    }
                });
            } else {
                listener.abort();
            }
        }
    }
}

/// Recheck recorded effects after a run has ended. This path has no listener,
/// model process, send admission, or external write command. The caller decides
/// separately whether process/account recovery permits releasing the run hold.
pub async fn reconcile(
    store: Store,
    run_id: String,
    home: PathBuf,
    cwd: PathBuf,
) -> Result<WorkflowSummary, String> {
    let cli = environment::find_command("lark-cli").ok_or("CODEX_APPROVAL_CLI_REQUIRED")?;
    let run = store.get(&run_id)?.ok_or("CODEX_APPROVAL_RUN_MISSING")?;
    let mut context = Context {
        store,
        run_id,
        revision: run.revision,
        home,
        cwd,
        cli,
        user_id: String::new(),
        authorized_actions: HashSet::new(),
        cancel: Arc::new(AtomicBool::new(false)),
        stop: Arc::new(AtomicBool::new(false)),
        tool_count: AtomicU32::new(0),
        attention: AtomicBool::new(false),
        reason: Mutex::new(None),
        coverage: Mutex::new(Coverage::default()),
    };
    reconcile_context(&mut context, TOOL_TIMEOUT).await
}

async fn reconcile_context(
    context: &mut Context,
    timeout: Duration,
) -> Result<WorkflowSummary, String> {
    let checked = tokio::time::timeout(timeout, async {
        context.user_id = verified_user(context).await?;
        let operations = context.store.operations_for_run(&context.run_id)?;
        for operation in operations {
            if operation.identity != context.user_id {
                context.attention.store(true, Ordering::SeqCst);
                *context.reason.lock().unwrap() =
                    Some("CODEX_APPROVAL_OPERATION_IDENTITY_MISMATCH".into());
                continue;
            }
            if operation.state != OperationState::Unknown
                && (operation.state != OperationState::Accepted || target_verified(&operation))
            {
                continue;
            }
            context.tool_count.fetch_add(1, Ordering::SeqCst);
            if let Err(error) = reconcile_operation(context, &operation).await {
                // A failed/absent read is not evidence of non-delivery. Keep
                // processing independent recorded objects within the deadline.
                context.attention.store(true, Ordering::SeqCst);
                *context.reason.lock().unwrap() = Some(error);
            }
        }
        Ok::<(), String>(())
    })
    .await;
    match checked {
        Ok(result) => result?,
        Err(_) => {
            context.attention.store(true, Ordering::SeqCst);
            *context.reason.lock().unwrap() =
                Some("CODEX_APPROVAL_RECONCILE_DEADLINE_EXCEEDED".into());
        }
    }
    summary(context)
}

async fn reconcile_operation(context: &Context, operation: &Operation) -> Result<bool, String> {
    if operation.identity != context.user_id {
        return Err("CODEX_APPROVAL_OPERATION_IDENTITY_MISMATCH".into());
    }
    if operation.state != OperationState::Unknown
        && (operation.state != OperationState::Accepted || target_verified(operation))
    {
        return Ok(false);
    }
    validate_recorded_target(operation)?;
    let Some(evidence) = readback(context, operation).await? else {
        return Ok(false);
    };
    if operation.state == OperationState::Accepted {
        context
            .store
            .attach_accepted_evidence(&operation.id, &evidence, now())
    } else {
        let mut receipt = operation.receipt.clone().unwrap_or_else(|| json!({}));
        let object = receipt
            .as_object_mut()
            .ok_or("CODEX_APPROVAL_RECEIPT_INVALID")?;
        object.insert("target_verified".into(), json!(true));
        object.insert("readback".into(), evidence);
        context.store.record_operation_result(
            &operation.id,
            OperationState::Accepted,
            Some(&receipt),
            now(),
        )
    }
}

fn validate_recorded_target(operation: &Operation) -> Result<(), String> {
    let map = operation
        .payload
        .as_object()
        .ok_or("CODEX_APPROVAL_ARGUMENTS_INVALID")?;
    id(map, "instance_code")?;
    match operation.action.as_str() {
        "approve" | "reject" => {
            id(map, "task_id")?;
            let marker = format!("[cockpit-operation:{}]", operation.id);
            if !map
                .get("comment")
                .and_then(Value::as_str)
                .is_some_and(|comment| comment.ends_with(&marker))
            {
                return Err("CODEX_APPROVAL_OPERATION_MARKER_MISSING".into());
            }
        }
        "report" => {
            let extra = map
                .get("extra")
                .and_then(Value::as_str)
                .and_then(|extra| serde_json::from_str::<Value>(extra).ok());
            if extra
                .as_ref()
                .and_then(|extra| extra["cockpit_operation_id"].as_str())
                != Some(operation.id.as_str())
                || map.get("user_id").and_then(Value::as_str) != Some(operation.identity.as_str())
                || map.get("content").and_then(Value::as_str).is_none()
            {
                return Err("CODEX_APPROVAL_OPERATION_MARKER_MISSING".into());
            }
        }
        _ => return Err("CODEX_APPROVAL_OPERATION_ACTION_UNSUPPORTED".into()),
    }
    Ok(())
}

fn summary(context: &Context) -> Result<WorkflowSummary, String> {
    let operations = context.store.operations_for_run(&context.run_id)?;
    let accepted_writes = operations
        .iter()
        .filter(|operation| operation.state == OperationState::Accepted)
        .count() as u32;
    let verified_writes = operations
        .iter()
        .filter(|operation| target_verified(operation))
        .count() as u32;
    let unknown_operations = operations
        .iter()
        .filter(|operation| {
            matches!(
                operation.state,
                OperationState::Sending | OperationState::Unknown
            )
        })
        .count() as u32;
    Ok(WorkflowSummary {
        tool_count: context.tool_count.load(Ordering::SeqCst),
        attempted_writes: operations.len() as u32,
        accepted_writes,
        verified_writes,
        unknown_operations,
        coverage_verified: context.coverage.lock().unwrap().verified(&operations),
        needs_attention: context.attention.load(Ordering::SeqCst)
            || unknown_operations > 0
            || accepted_writes > verified_writes,
        blocked_reason: context.reason.lock().unwrap().clone(),
    })
}

async fn serve(stream: TcpStream, token: &str, context: &Arc<Context>) {
    let (read, mut write) = stream.into_split();
    let mut reader = BufReader::new(read).take((MAX_BYTES + 1) as u64);
    let mut line = String::new();
    let read = tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line)).await;
    if !matches!(read, Ok(Ok(_))) || line.len() > MAX_BYTES || !line.ends_with('\n') {
        return;
    }
    let request = serde_json::from_str::<BridgeRequest>(&line);
    let result = match request {
        Ok(request) if request.token == token => {
            context.tool_count.fetch_add(1, Ordering::SeqCst);
            match dispatch_bounded(context, &request.name, request.arguments, TOOL_TIMEOUT).await {
                Ok(value) => json!({"ok":true,"data":value}),
                Err(error) => {
                    context.attention.store(true, Ordering::SeqCst);
                    *context.reason.lock().unwrap() = Some(error.clone());
                    json!({"ok":false,"error":error})
                }
            }
        }
        _ => json!({"ok":false,"error":"CODEX_APPROVAL_BRIDGE_AUTH_FAILED"}),
    };
    if let Ok(mut bytes) = serde_json::to_vec(&result) {
        bytes.push(b'\n');
        let _ = tokio::time::timeout(Duration::from_secs(2), write.write_all(&bytes)).await;
    }
}

async fn dispatch_bounded(
    context: &Context,
    name: &str,
    value: Value,
    timeout: Duration,
) -> Result<Value, String> {
    match tokio::time::timeout(timeout, dispatch(context, name, value)).await {
        Ok(result) => result,
        Err(_) => {
            // Dispatch is sequential, so only the interrupted request can own
            // a prepared/sending operation. Preserve any earlier remote receipt.
            for operation in context.store.operations_for_run(&context.run_id)? {
                match operation.state {
                    OperationState::Prepared => {
                        context.store.abandon_operation(
                            &operation.id,
                            Some(&json!({"not_sent_reason":"tool_deadline_exceeded"})),
                            now(),
                        )?;
                    }
                    OperationState::Sending => {
                        let mut receipt = operation.receipt.unwrap_or_else(|| json!({}));
                        if let Some(object) = receipt.as_object_mut() {
                            object.insert("tool_deadline_exceeded".into(), json!(true));
                        }
                        context.store.record_operation_result(
                            &operation.id,
                            OperationState::Unknown,
                            Some(&receipt),
                            now(),
                        )?;
                    }
                    _ => {}
                }
            }
            Err("CODEX_APPROVAL_TOOL_DEADLINE_EXCEEDED".into())
        }
    }
}

fn active(context: &Context) -> Result<(), String> {
    if context.cancel.load(Ordering::SeqCst) || context.stop.load(Ordering::SeqCst) {
        return Err("CODEX_APPROVAL_CANCELLED".into());
    }
    let run = context
        .store
        .get(&context.run_id)?
        .ok_or("CODEX_APPROVAL_RUN_MISSING")?;
    if run.state != OccurrenceState::Running
        || run.revision != context.revision
        || run.reconciliation_required
    {
        return Err("CODEX_APPROVAL_RUN_NOT_ACTIVE".into());
    }
    Ok(())
}

fn arguments(value: Value, allowed: &[&str]) -> Result<serde_json::Map<String, Value>, String> {
    let Value::Object(map) = value else {
        return Err("CODEX_APPROVAL_ARGUMENTS_INVALID".into());
    };
    if map.keys().any(|key| !allowed.contains(&key.as_str())) {
        return Err("CODEX_APPROVAL_ARGUMENTS_INVALID".into());
    }
    Ok(map)
}

fn string<'a>(
    map: &'a serde_json::Map<String, Value>,
    key: &str,
    max: usize,
) -> Result<&'a str, String> {
    map.get(key)
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty() && text.len() <= max)
        .ok_or_else(|| format!("CODEX_APPROVAL_ARGUMENT_INVALID:{key}"))
}

fn id<'a>(map: &'a serde_json::Map<String, Value>, key: &str) -> Result<&'a str, String> {
    let value = string(map, key, 200)?;
    if !value
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
    {
        return Err(format!("CODEX_APPROVAL_IDENTIFIER_INVALID:{key}"));
    }
    Ok(value)
}

fn optional_page(map: &serde_json::Map<String, Value>, params: &mut Value) -> Result<(), String> {
    if let Some(value) = map.get("page_token") {
        let token = value
            .as_str()
            .filter(|value| value.len() <= 4096)
            .ok_or("CODEX_APPROVAL_PAGE_INVALID")?;
        if !token.is_empty() {
            params["page_token"] = json!(token);
        }
    }
    Ok(())
}

async fn dispatch(context: &Context, name: &str, value: Value) -> Result<Value, String> {
    active(context)?;
    match name {
        "approval_tasks_list" => {
            let map = arguments(value, &["topic", "page_token", "page_size"])?;
            let topic = map.get("topic").and_then(Value::as_str).unwrap_or("1");
            if !matches!(topic, "1" | "2") {
                return Err("CODEX_APPROVAL_TOPIC_INVALID".into());
            }
            let size = match map.get("page_size") {
                Some(value) => value.as_u64().ok_or("CODEX_APPROVAL_PAGE_INVALID")?,
                None => 50,
            };
            if !(1..=100).contains(&size) {
                return Err("CODEX_APPROVAL_PAGE_INVALID".into());
            }
            let mut params = json!({"topic":topic,"page_size":size,"user_id_type":"open_id"});
            optional_page(&map, &mut params)?;
            let page = cli_data(
                context,
                &typed("tasks", "query", "--params", params.clone(), "user"),
            )
            .await?;
            context.coverage.lock().unwrap().observe(&params, &page);
            Ok(page)
        }
        "approval_instance_get" => {
            let map = arguments(value, &["instance_code"])?;
            instance(context, id(&map, "instance_code")?).await
        }
        "approval_comments_list" => {
            let map = arguments(value, &["instance_code", "page_token"])?;
            let mut params =
                json!({"user_id":context.user_id,"user_id_type":"open_id","page_size":100});
            optional_page(&map, &mut params)?;
            comments(context, id(&map, "instance_code")?, params).await
        }
        "approval_task_decide" => {
            let map = arguments(
                value,
                &[
                    "operation_id",
                    "instance_code",
                    "task_id",
                    "decision",
                    "comment",
                ],
            )?;
            let operation_id = id(&map, "operation_id")?;
            let instance_code = id(&map, "instance_code")?;
            let task_id = id(&map, "task_id")?;
            let decision = string(&map, "decision", 7)?;
            if !matches!(decision, "approve" | "reject") {
                return Err("CODEX_APPROVAL_DECISION_INVALID".into());
            }
            let comment = string(&map, "comment", 4000)?;
            let payload = json!({
                "instance_code":instance_code, "task_id":task_id,
                "comment":format!("{comment}\n[cockpit-operation:{operation_id}]"),
            });
            write_operation(context, operation_id, decision, payload).await
        }
        "approval_instance_report" => {
            let map = arguments(value, &["operation_id", "instance_code", "content"])?;
            let operation_id = id(&map, "operation_id")?;
            let payload = json!({
                "instance_code":id(&map,"instance_code")?,
                "user_id":context.user_id,
                "content":serde_json::to_string(&json!({"text":string(&map,"content",12000)?}))
                    .map_err(|error| error.to_string())?,
                "disable_bot":true,
                "extra":serde_json::to_string(&json!({"cockpit_operation_id":operation_id}))
                    .map_err(|error| error.to_string())?,
            });
            write_operation(context, operation_id, "report", payload).await
        }
        "approval_operation_get" => {
            let map = arguments(value, &["operation_id", "reconcile"])?;
            let operation_id = id(&map, "operation_id")?;
            let operation = context
                .store
                .operation(operation_id)?
                .ok_or("CODEX_APPROVAL_OPERATION_MISSING")?;
            if operation.identity != context.user_id {
                return Err("CODEX_APPROVAL_OPERATION_IDENTITY_MISMATCH".into());
            }
            let reconcile = match map.get("reconcile") {
                Some(value) => value.as_bool().ok_or("CODEX_APPROVAL_ARGUMENTS_INVALID")?,
                None => false,
            };
            if reconcile {
                reconcile_operation(context, &operation).await?;
            }
            serde_json::to_value(context.store.operation(operation_id)?)
                .map_err(|error| error.to_string())
        }
        _ => Err("CODEX_APPROVAL_TOOL_UNKNOWN".into()),
    }
}

fn typed(resource: &str, action: &str, flag: &str, payload: Value, identity: &str) -> Vec<String> {
    vec![
        "approval".into(),
        resource.into(),
        action.into(),
        flag.into(),
        payload.to_string(),
        "--as".into(),
        identity.into(),
    ]
}

async fn instance(context: &Context, code: &str) -> Result<Value, String> {
    let value = cli_data(
        context,
        &typed(
            "instances",
            "get",
            "--params",
            json!({"instance_code":code,"user_id_type":"open_id"}),
            "user",
        ),
    )
    .await?;
    // A missing code cannot establish that the requested target was read.
    if value["instance_code"].as_str() != Some(code) {
        return Err("CODEX_APPROVAL_INSTANCE_ID_MISMATCH".into());
    }
    Ok(value)
}

async fn comments(context: &Context, code: &str, params: Value) -> Result<Value, String> {
    cli_data(
        context,
        &[
            "api".into(),
            "GET".into(),
            format!("/open-apis/approval/v4/instances/{code}/comments"),
            "--params".into(),
            params.to_string(),
            "--as".into(),
            "bot".into(),
        ],
    )
    .await
}

async fn write_operation(
    context: &Context,
    operation_id: &str,
    action: &str,
    payload: Value,
) -> Result<Value, String> {
    active(context)?;
    let code = payload["instance_code"]
        .as_str()
        .ok_or("CODEX_APPROVAL_INSTANCE_MISSING")?;
    let object_key = if action == "report" {
        format!("feishu:approval:{code}:comments")
    } else {
        format!(
            "feishu:approval:{code}:task:{}",
            payload["task_id"].as_str().unwrap_or("")
        )
    };
    let operation = context.store.prepare_operation(OperationRequest {
        id: operation_id.into(),
        run_id: context.run_id.clone(),
        identity: context.user_id.clone(),
        object_key,
        action: action.into(),
        payload: payload.clone(),
        now: now(),
    })?;
    if operation.state != OperationState::Prepared {
        // In particular, accepted/unknown operation IDs never dispatch again.
        return Ok(json!({"operation":operation,"replayed":false}));
    }
    if matches!(action, "approve" | "reject")
        && !context
            .authorized_actions
            .contains(&format!("feishu_approval.{action}"))
    {
        let reason = format!("CODEX_APPROVAL_ACTION_NOT_AUTHORIZED:{action}");
        context.attention.store(true, Ordering::SeqCst);
        *context.reason.lock().unwrap() = Some(reason.clone());
        context.store.abandon_operation(
            operation_id,
            Some(&json!({"not_sent_reason":reason})),
            now(),
        )?;
        return Ok(json!({"needs_attention":true,"not_sent_reason":reason}));
    }
    let preflight = async {
        if verified_user(context).await? != context.user_id {
            return Err("CODEX_APPROVAL_IDENTITY_CHANGED".into());
        }
        let detail = instance(context, code).await?;
        if action != "report" {
            if context.coverage.lock().unwrap().unsupported.contains(&(
                code.to_string(),
                payload["task_id"].as_str().unwrap_or("").to_string(),
            )) {
                return Err("CODEX_APPROVAL_TASK_API_UNSUPPORTED".into());
            }
            validate_pending(&detail, &payload, &context.user_id)?;
        }
        active(context)
    }
    .await;
    if let Err(error) = preflight {
        context.store.abandon_operation(
            operation_id,
            Some(&json!({"not_sent_reason":error})),
            now(),
        )?;
        return Err(error);
    }
    if !context
        .store
        .begin_sending(operation_id, &context.revision, now())?
    {
        return Err("CODEX_APPROVAL_SEND_ADMISSION_CLOSED".into());
    }
    let args = if action == "report" {
        let mut data = payload.clone();
        data.as_object_mut().unwrap().remove("instance_code");
        data.as_object_mut().unwrap().remove("user_id");
        vec![
            "api".into(),
            "POST".into(),
            format!("/open-apis/approval/v4/instances/{code}/comments"),
            "--params".into(),
            json!({"user_id":context.user_id,"user_id_type":"open_id"}).to_string(),
            "--data".into(),
            data.to_string(),
            "--as".into(),
            "bot".into(),
        ]
    } else {
        // Only the immutable task snapshot's explicit action authorization
        // supplies CLI confirmation; model arguments and start clicks cannot.
        let mut args = typed("tasks", action, "--data", payload.clone(), "user");
        args.push("--yes".into());
        args
    };
    let result = cli(context, &args).await;
    let (state, mut receipt) = match result {
        Ok(output) if output.success() => {
            let receipt =
                json!({"service_accepted":true,"response":output.data(),"target_verified":false});
            // Persist the remote receipt before doing another network request.
            context.store.record_operation_result(
                operation_id,
                OperationState::Unknown,
                Some(&receipt),
                now(),
            )?;
            (OperationState::Accepted, receipt)
        }
        Ok(output) if output.confirmation_required() => {
            context.attention.store(true, Ordering::SeqCst);
            *context.reason.lock().unwrap() = Some("CODEX_APPROVAL_CONFIRMATION_REQUIRED".into());
            (
                OperationState::DefinitelyNotSent,
                json!({"needs_attention":true,"not_sent_reason":"confirmation_required","error":output.error()}),
            )
        }
        Ok(output) if output.missing_scope() => {
            context.attention.store(true, Ordering::SeqCst);
            *context.reason.lock().unwrap() = Some("CODEX_APPROVAL_SCOPE_REQUIRED".into());
            (
                OperationState::DefinitelyNotSent,
                json!({"needs_attention":true,"not_sent_reason":"missing_scope","error":output.error()}),
            )
        }
        Ok(output) => (
            OperationState::Unknown,
            json!({"target_verified":false,"error":output.error(),"exit_code":output.exit_code}),
        ),
        Err(error) => (
            OperationState::Unknown,
            json!({"target_verified":false,"error":error}),
        ),
    };
    let mut final_state = state;
    if state != OperationState::Accepted {
        context
            .store
            .record_operation_result(operation_id, state, Some(&receipt), now())?;
    }
    if state != OperationState::DefinitelyNotSent {
        // State conflicts and lost receipts get one bounded readback; no write retry.
        let probe = context
            .store
            .operation(operation_id)?
            .ok_or("CODEX_APPROVAL_OPERATION_MISSING")?;
        if let Ok(Some(evidence)) = readback(context, &probe).await {
            receipt["target_verified"] = json!(true);
            receipt["readback"] = evidence;
            final_state = OperationState::Accepted;
        }
        context
            .store
            .record_operation_result(operation_id, final_state, Some(&receipt), now())?;
    }
    Ok(json!({"operation":context.store.operation(operation_id)?}))
}

fn validate_pending(detail: &Value, payload: &Value, user_id: &str) -> Result<(), String> {
    let task_id = payload["task_id"].as_str();
    let task = detail["tasks"]
        .as_array()
        .and_then(|tasks| tasks.iter().find(|task| task["id"].as_str() == task_id))
        .ok_or("CODEX_APPROVAL_TASK_NOT_FOUND")?;
    if detail["status"] != "PENDING"
        || task["status"] != "PENDING"
        || task["user_id"].as_str() != Some(user_id)
    {
        return Err("CODEX_APPROVAL_TASK_NOT_ACTIONABLE".into());
    }
    if task["support_api_operate"].as_bool() == Some(false) {
        return Err("CODEX_APPROVAL_TASK_API_UNSUPPORTED".into());
    }
    Ok(())
}

fn comment_content_matches(expected: &Value, observed: &Value) -> bool {
    let normalized = |content: &Value| {
        let mut parsed: Value = serde_json::from_str(content.as_str()?).ok()?;
        // Native comment responses may add absent optional fields as null.
        parsed.as_object_mut()?.retain(|_, value| !value.is_null());
        Some(parsed)
    };
    match (normalized(expected), normalized(observed)) {
        (Some(expected), Some(observed)) => expected == observed,
        _ => false,
    }
}

async fn readback(context: &Context, operation: &Operation) -> Result<Option<Value>, String> {
    let code = operation.payload["instance_code"]
        .as_str()
        .ok_or("CODEX_APPROVAL_INSTANCE_MISSING")?;
    if operation.action == "report" {
        let mut params =
            json!({"user_id":context.user_id,"user_id_type":"open_id","page_size":100});
        for _ in 0..10 {
            let page = comments(context, code, params.clone()).await?;
            if let Some(found) = page["comments"].as_array().and_then(|comments| {
                comments.iter().find(|comment| {
                    let extra = comment["extra"]
                        .as_str()
                        .and_then(|value| serde_json::from_str::<Value>(value).ok());
                    extra
                        .as_ref()
                        .and_then(|extra| extra["cockpit_operation_id"].as_str())
                        == Some(operation.id.as_str())
                        && comment_content_matches(
                            &operation.payload["content"],
                            &comment["content"],
                        )
                        && comment["commentator"].as_str() == Some(operation.identity.as_str())
                        && comment["is_delete"].as_i64() == Some(0)
                        && comment["id"].as_str().is_some_and(|id| !id.is_empty())
                        && operation
                            .receipt
                            .as_ref()
                            .and_then(|receipt| receipt["response"]["comment_id"].as_str())
                            .is_none_or(|expected| comment["id"].as_str() == Some(expected))
                })
            }) {
                return Ok(Some(found.clone()));
            }
            if page["has_more"].as_bool() != Some(true) {
                break;
            }
            let Some(next) = page["page_token"]
                .as_str()
                .filter(|token| !token.is_empty())
            else {
                return Err("CODEX_APPROVAL_COMMENT_PAGINATION_INVALID".into());
            };
            params["page_token"] = json!(next);
        }
        return Ok(None);
    }
    let detail = instance(context, code).await?;
    Ok(matching_decision(&detail, operation).cloned())
}

fn matching_decision<'a>(detail: &'a Value, operation: &Operation) -> Option<&'a Value> {
    let expected = match operation.action.as_str() {
        "approve" => "PASS",
        "reject" => "REJECT",
        _ => return None,
    };
    detail["operation_records"]
        .as_array()?
        .iter()
        .find(|record| {
            record["type"] == expected
                && record["task_id"] == operation.payload["task_id"]
                && record["user_id"].as_str() == Some(operation.identity.as_str())
                && record["comment"] == operation.payload["comment"]
        })
}

struct CliOutput {
    exit_code: Option<i32>,
    envelope: Value,
}

struct OwnedCommandGroup(Option<u32>);

impl Drop for OwnedCommandGroup {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(pid) = self.0.filter(|pid| *pid > 0) {
            // The command created this private process group. This guard also
            // runs when the total tool deadline drops the command future.
            unsafe {
                libc::kill(-(pid as i32), libc::SIGKILL);
            }
        }
    }
}

impl CliOutput {
    fn success(&self) -> bool {
        self.exit_code == Some(0)
            && self.envelope["ok"].as_bool() == Some(true)
            && self.envelope.get("data").is_some()
            && self.envelope["data"]["code"]
                .as_i64()
                .is_none_or(|code| code == 0)
    }

    fn data(&self) -> Value {
        let data = &self.envelope["data"];
        if data.get("code").is_some() && data.get("data").is_some() {
            data["data"].clone()
        } else {
            data.clone()
        }
    }

    fn confirmation_required(&self) -> bool {
        self.exit_code == Some(10)
            && self.envelope["error"]["type"] == "confirmation"
            && self.envelope["error"]["subtype"] == "confirmation_required"
    }

    fn missing_scope(&self) -> bool {
        self.envelope["ok"].as_bool() == Some(false)
            && self.envelope["error"]["type"] == "authorization"
            && self.envelope["error"]["subtype"] == "missing_scope"
    }

    fn error(&self) -> Value {
        // Do not retain unrelated CLI notices or raw stderr.
        let mut error = serde_json::Map::new();
        for key in [
            "type",
            "subtype",
            "code",
            "message",
            "hint",
            "missing_scopes",
        ] {
            if let Some(value) = self.envelope["error"].get(key) {
                error.insert(key.into(), value.clone());
            }
        }
        if error.is_empty() {
            error.insert("type".into(), json!("cli_response_invalid"));
        }
        Value::Object(error)
    }
}

async fn cli_data(context: &Context, args: &[String]) -> Result<Value, String> {
    let output = cli(context, args).await?;
    if output.success() {
        Ok(output.data())
    } else {
        Err(format!("CODEX_APPROVAL_CLI_FAILED:{}", output.error()))
    }
}

fn parse_envelope(stdout: &[u8], stderr: &[u8], success: bool) -> Value {
    let bytes = if success { stdout } else { stderr };
    if let Ok(value) = serde_json::from_slice::<Value>(bytes) {
        return value;
    }
    // The CLI may emit newline-delimited update notices before its envelope.
    String::from_utf8_lossy(bytes)
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|value| value.get("ok").is_some())
        .unwrap_or(Value::Null)
}

async fn cli(context: &Context, args: &[String]) -> Result<CliOutput, String> {
    if context.cancel.load(Ordering::SeqCst) || context.stop.load(Ordering::SeqCst) {
        return Err("CODEX_APPROVAL_CANCELLED".into());
    }
    let mut command = tokio::process::Command::new(&context.cli);
    command
        .args(args)
        .env("CODEX_HOME", &context.home)
        .env("LARKSUITE_CLI_NO_UPDATE_NOTIFIER", "1")
        .env("LARKSUITE_CLI_NO_SKILLS_NOTIFIER", "1")
        .current_dir(&context.cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.as_std_mut().process_group(0);
    }
    let mut child = command
        .spawn()
        .map_err(|_| "CODEX_APPROVAL_CLI_SPAWN_FAILED")?;
    let pid = child.id();
    let _group = OwnedCommandGroup(pid);
    let stdout = child.stdout.take().ok_or("CODEX_APPROVAL_STDOUT")?;
    let stderr = child.stderr.take().ok_or("CODEX_APPROVAL_STDERR")?;
    let read = |pipe: Box<dyn tokio::io::AsyncRead + Send + Unpin>| {
        tokio::spawn(async move {
            let mut bytes = Vec::new();
            pipe.take((MAX_BYTES + 1) as u64)
                .read_to_end(&mut bytes)
                .await?;
            Ok::<_, std::io::Error>(bytes)
        })
    };
    let stdout = read(Box::new(stdout));
    let stderr = read(Box::new(stderr));
    let cancel = async {
        while !context.cancel.load(Ordering::SeqCst) && !context.stop.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    let status = tokio::select! {
        status = child.wait() => status.map_err(|_| "CODEX_APPROVAL_CLI_WAIT_FAILED"),
        _ = tokio::time::sleep(CLI_TIMEOUT) => Err("CODEX_APPROVAL_CLI_TIMEOUT"),
        _ = cancel => Err("CODEX_APPROVAL_CANCELLED"),
    };
    if status.is_err() {
        #[cfg(unix)]
        if let Some(pid) = pid {
            // This private process group was created above, never a shared CLI service.
            unsafe {
                libc::kill(-(pid as i32), libc::SIGKILL);
            }
        }
        let _ = child.start_kill();
        let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
        stdout.abort();
        stderr.abort();
        return Err(status.unwrap_err().into());
    }
    let status = status.unwrap();
    let collect = async {
        let stdout = stdout
            .await
            .map_err(|_| "CODEX_APPROVAL_STDOUT_FAILED")?
            .map_err(|_| "CODEX_APPROVAL_STDOUT_FAILED")?;
        let stderr = stderr
            .await
            .map_err(|_| "CODEX_APPROVAL_STDERR_FAILED")?
            .map_err(|_| "CODEX_APPROVAL_STDERR_FAILED")?;
        Ok::<_, String>((stdout, stderr))
    };
    let (stdout, stderr) = tokio::time::timeout(Duration::from_secs(2), collect)
        .await
        .map_err(|_| "CODEX_APPROVAL_OUTPUT_DRAIN_TIMEOUT")??;
    if stdout.len() > MAX_BYTES || stderr.len() > MAX_BYTES {
        return Err("CODEX_APPROVAL_OUTPUT_TOO_LARGE".into());
    }
    Ok(CliOutput {
        exit_code: status.code(),
        envelope: parse_envelope(&stdout, &stderr, status.success()),
    })
}

async fn verified_user(context: &Context) -> Result<String, String> {
    let output = cli(
        context,
        &[
            "auth".into(),
            "status".into(),
            "--json".into(),
            "--verify".into(),
        ],
    )
    .await?;
    let envelope = output.envelope;
    // auth status has its own documented direct JSON shape.
    let status = if envelope.get("identities").is_some() {
        envelope
    } else {
        envelope["data"].clone()
    };
    if output.exit_code != Some(0)
        || status["verified"].as_bool() != Some(true)
        || status["identities"]["user"]["status"] != "ready"
        || status["identities"]["user"]["tokenStatus"] != "valid"
    {
        return Err("CODEX_APPROVAL_USER_AUTH_NOT_READY".into());
    }
    status["identities"]["user"]["openId"]
        .as_str()
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| "CODEX_APPROVAL_USER_ID_MISSING".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn fixture(mode: &str) -> (tempfile::TempDir, Arc<Context>) {
        use crate::modules::codex_local_task_store::EnqueueRequest;
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let store = Store::new(directory.path().join("runs.sqlite"));
        let run = store
            .enqueue(EnqueueRequest {
                task_id: "fixture".into(),
                trigger_key: "fixture-due".into(),
                trigger_type: "scheduled".into(),
                due_at: now(),
                revision: "revision".into(),
                payload: json!({}),
                requires_confirmation: false,
                now: now(),
            })
            .unwrap()
            .occurrence;
        store
            .transition(
                &run.id,
                &[OccurrenceState::Queued],
                OccurrenceState::Preparing,
                None,
                now(),
            )
            .unwrap();
        store
            .transition(
                &run.id,
                &[OccurrenceState::Preparing],
                OccurrenceState::Running,
                None,
                now(),
            )
            .unwrap();
        let cli = directory.path().join("fake-lark.cjs");
        let node = environment::find_command("node").expect("Node is required by the local runner");
        let script = format!(
            "#!{}\n{}",
            node.display(),
            r#"
const fs = require('node:fs');
const args = process.argv.slice(2);
const mode = fs.readFileSync('mode', 'utf8');
const arg = name => JSON.parse(args[args.indexOf(name) + 1]);
const send = data => process.stdout.write(JSON.stringify({ok:true,identity:args.includes('bot')?'bot':'user',data}));
const error = (code, data) => {process.stderr.write(JSON.stringify({ok:false,error:data}));process.exit(code);};
fs.appendFileSync('calls.jsonl', JSON.stringify(args) + '\n');
if (args[0] === 'auth') {
  process.stdout.write(JSON.stringify({verified:true,identities:{user:{status:'ready',tokenStatus:'valid',openId:mode==='wrong-user'?'other':'pinned'}}}));
} else if (args[1] === 'instances') {
  if (mode === 'read-failure') error(1,{type:'transport',message:'fixture read unavailable'});
  if (mode === 'slow-read') { fs.writeFileSync('command.pid',String(process.pid));setTimeout(()=>send(JSON.parse(fs.readFileSync('instance.json','utf8'))),10000); }
  else {send(JSON.parse(fs.readFileSync('instance.json','utf8')));}
} else if (args[1] === 'tasks' && args[2] === 'query') {
  send({tasks:mode==='empty'?[]:[{instance_code:'instance',task_id:'task',support_api_operate:true}],has_more:false});
} else if (args[1] === 'tasks') {
  if (!args.includes('--yes') || mode === 'confirm') error(10,{type:'confirmation',subtype:'confirmation_required'});
  if (mode === 'cancel') { fs.writeFileSync('command.pid',String(process.pid));setTimeout(()=>send({}),10000); }
  else {
    if (mode !== 'missing') {
      const data = arg('--data');
      const detail = JSON.parse(fs.readFileSync('instance.json','utf8'));
      detail.tasks[0].status = args[2] === 'approve'?'APPROVED':'REJECTED';
      detail.operation_records.push({type:args[2]==='approve'?'PASS':'REJECT',task_id:data.task_id,user_id:'pinned',comment:data.comment});
      fs.writeFileSync('instance.json',JSON.stringify(detail));
    }
    if (mode === 'lost') error(1,{type:'transport',message:'fixture response lost after acceptance'});
    send({});
  }
} else if (args[0] === 'api' && args[1] === 'POST') {
  const data = arg('--data');
  const comment = {id:'comment-id',commentator:'pinned',is_delete:0,content:data.content,extra:data.extra};
  fs.writeFileSync('comments.json',JSON.stringify({comments:[comment],has_more:false}));
  send({code:0,data:{comment_id:'comment-id'}});
} else if (args[0] === 'api' && args[1] === 'GET') {
  send({code:0,data:JSON.parse(fs.readFileSync('comments.json','utf8'))});
} else {error(1,{type:'unexpected_fixture_command'});}
"#
        );
        fs::write(&cli, script).unwrap();
        fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(directory.path().join("mode"), mode).unwrap();
        fs::write(
            directory.path().join("instance.json"),
            json!({
                "instance_code":"instance","status":"PENDING",
                "tasks":[{"id":"task","user_id":"pinned","status":"PENDING"}],"operation_records":[]
            })
            .to_string(),
        )
        .unwrap();
        fs::write(
            directory.path().join("comments.json"),
            "{\"comments\":[],\"has_more\":false}",
        )
        .unwrap();
        let context = Arc::new(Context {
            store,
            run_id: run.id,
            revision: "revision".into(),
            home: directory.path().to_path_buf(),
            cwd: directory.path().to_path_buf(),
            cli,
            user_id: "pinned".into(),
            authorized_actions: ["feishu_approval.approve", "feishu_approval.reject"]
                .into_iter()
                .map(str::to_owned)
                .collect(),
            cancel: Arc::new(AtomicBool::new(false)),
            stop: Arc::new(AtomicBool::new(false)),
            tool_count: AtomicU32::new(0),
            attention: AtomicBool::new(false),
            reason: Mutex::new(None),
            coverage: Mutex::new(Coverage::default()),
        });
        (directory, context)
    }

    #[cfg(unix)]
    fn decision() -> Value {
        json!({"operation_id":"stable-operation","instance_code":"instance","task_id":"task",
            "decision":"approve","comment":"Fixture reviewed"})
    }

    #[cfg(unix)]
    fn count_decisions(directory: &Path) -> usize {
        fs::read_to_string(directory.join("calls.jsonl"))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<Vec<String>>(line).ok())
            .filter(|args| {
                args.get(1).is_some_and(|arg| arg == "tasks")
                    && args
                        .get(2)
                        .is_some_and(|arg| matches!(arg.as_str(), "approve" | "reject"))
            })
            .count()
    }

    #[cfg(unix)]
    fn recorded(
        context: &Context,
        operation_id: &str,
        action: &str,
        payload: Value,
        state: OperationState,
    ) -> Operation {
        context
            .store
            .prepare_operation(OperationRequest {
                id: operation_id.into(),
                run_id: context.run_id.clone(),
                identity: "pinned".into(),
                object_key: format!("fixture:{operation_id}"),
                action: action.into(),
                payload,
                now: now(),
            })
            .unwrap();
        context
            .store
            .begin_sending(operation_id, &context.revision, now())
            .unwrap();
        context
            .store
            .record_operation_result(
                operation_id,
                state,
                Some(&json!({
                    "service_accepted":state==OperationState::Accepted,
                    "response":{"comment_id":"comment-id"},"target_verified":false,
                })),
                now(),
            )
            .unwrap();
        context.store.operation(operation_id).unwrap().unwrap()
    }

    #[cfg(unix)]
    fn assert_only_read_commands(directory: &Path) {
        let calls = fs::read_to_string(directory.join("calls.jsonl")).unwrap();
        for line in calls.lines() {
            let args: Vec<String> = serde_json::from_str(line).unwrap();
            assert!(
                args[0] == "auth"
                    || (args[0] == "approval"
                        && args.get(1).is_some_and(|arg| arg == "instances")
                        && args.get(2).is_some_and(|arg| arg == "get"))
                    || (args[0] == "api" && args.get(1).is_some_and(|arg| arg == "GET")),
                "unexpected write command: {args:?}"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn terminal_reconciliation_verifies_unknown_and_accepted_receipts_without_releasing_hold()
    {
        let (directory, context) = fixture("accepted");
        let decision = recorded(
            &context,
            "terminal-decision",
            "approve",
            json!({
                "instance_code":"instance","task_id":"task",
                "comment":"Reviewed\n[cockpit-operation:terminal-decision]",
            }),
            OperationState::Unknown,
        );
        let report = recorded(
            &context,
            "terminal-report",
            "report",
            json!({
                "instance_code":"instance","user_id":"pinned","disable_bot":true,
                "content":json!({"text":"Fixture progress"}).to_string(),
                "extra":json!({"cockpit_operation_id":"terminal-report"}).to_string(),
            }),
            OperationState::Accepted,
        );
        fs::write(
            directory.path().join("instance.json"),
            json!({
                "instance_code":"instance","status":"APPROVED","tasks":[],
                "operation_records":[{"type":"PASS","task_id":"task","user_id":"pinned",
                    "comment":decision.payload["comment"]}],
            })
            .to_string(),
        )
        .unwrap();
        fs::write(
            directory.path().join("comments.json"),
            json!({
                "comments":[{"id":"comment-id","commentator":"pinned","is_delete":0,
                    "content":report.payload["content"],"extra":report.payload["extra"]}],
                "has_more":false,
            })
            .to_string(),
        )
        .unwrap();
        context
            .store
            .transition(
                &context.run_id,
                &[OccurrenceState::Running],
                OccurrenceState::Completed,
                None,
                now(),
            )
            .unwrap();
        let mut context = Arc::try_unwrap(context).unwrap_or_else(|_| panic!("fixture shared"));
        let result = reconcile_context(&mut context, Duration::from_secs(3))
            .await
            .unwrap();
        assert_eq!(result.unknown_operations, 0);
        assert_eq!(result.verified_writes, 2);
        assert!(!result.coverage_verified);
        assert!(!result.needs_attention);
        let run = context.store.get(&context.run_id).unwrap().unwrap();
        assert_eq!(run.state, OccurrenceState::Completed);
        assert!(run.reconciliation_required);
        for operation_id in ["terminal-decision", "terminal-report"] {
            let operation = context.store.operation(operation_id).unwrap().unwrap();
            assert_eq!(operation.state, OperationState::Accepted);
            assert!(target_verified(&operation));
            assert_eq!(
                operation.receipt.unwrap()["response"]["comment_id"],
                "comment-id"
            );
        }
        assert_only_read_commands(directory.path());
        assert_eq!(count_decisions(directory.path()), 0);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn terminal_reconciliation_keeps_unknown_on_absence_identity_change_or_read_failure() {
        for mode in ["accepted", "wrong-user", "read-failure"] {
            let (directory, context) = fixture(mode);
            recorded(
                &context,
                "terminal-unknown",
                "approve",
                json!({
                    "instance_code":"instance","task_id":"task",
                    "comment":"Reviewed\n[cockpit-operation:terminal-unknown]",
                }),
                OperationState::Unknown,
            );
            context
                .store
                .transition(
                    &context.run_id,
                    &[OccurrenceState::Running],
                    OccurrenceState::Completed,
                    None,
                    now(),
                )
                .unwrap();
            let mut context = Arc::try_unwrap(context).unwrap_or_else(|_| panic!("fixture shared"));
            let result = reconcile_context(&mut context, Duration::from_secs(3))
                .await
                .unwrap();
            assert_eq!(result.unknown_operations, 1);
            assert_eq!(result.verified_writes, 0);
            assert!(result.needs_attention);
            assert_eq!(
                context
                    .store
                    .operation("terminal-unknown")
                    .unwrap()
                    .unwrap()
                    .state,
                OperationState::Unknown
            );
            assert!(
                context
                    .store
                    .get(&context.run_id)
                    .unwrap()
                    .unwrap()
                    .reconciliation_required
            );
            if mode == "wrong-user" {
                assert_eq!(
                    result.blocked_reason.as_deref(),
                    Some("CODEX_APPROVAL_OPERATION_IDENTITY_MISMATCH")
                );
                let calls = fs::read_to_string(directory.path().join("calls.jsonl")).unwrap();
                assert!(!calls.contains("instances"));
            }
            assert_only_read_commands(directory.path());
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn terminal_reconciliation_deadline_preserves_unknown_and_kills_only_its_read_command() {
        let (directory, context) = fixture("slow-read");
        recorded(
            &context,
            "terminal-slow",
            "approve",
            json!({
                "instance_code":"instance","task_id":"task",
                "comment":"Reviewed\n[cockpit-operation:terminal-slow]",
            }),
            OperationState::Unknown,
        );
        context
            .store
            .transition(
                &context.run_id,
                &[OccurrenceState::Running],
                OccurrenceState::Completed,
                None,
                now(),
            )
            .unwrap();
        let mut context = Arc::try_unwrap(context).unwrap_or_else(|_| panic!("fixture shared"));
        let result = reconcile_context(&mut context, Duration::from_millis(800))
            .await
            .unwrap();
        assert_eq!(result.unknown_operations, 1);
        assert_eq!(
            result.blocked_reason.as_deref(),
            Some("CODEX_APPROVAL_RECONCILE_DEADLINE_EXCEEDED")
        );
        assert_only_read_commands(directory.path());
        let pid: i32 = fs::read_to_string(directory.path().join("command.pid"))
            .unwrap()
            .parse()
            .unwrap();
        for _ in 0..20 {
            if unsafe { libc::kill(pid, 0) } != 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("fixture read command survived reconciliation deadline");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn model_cannot_grant_unconfirmed_or_different_action_authority() {
        for allowed in [vec![], vec!["feishu_approval.reject".to_owned()]] {
            let (directory, mut context) = fixture("accepted");
            Arc::get_mut(&mut context).unwrap().authorized_actions = allowed.into_iter().collect();
            let mut injected = decision();
            injected["authorized"] = json!(true);
            assert!(dispatch(&context, "approval_task_decide", injected)
                .await
                .is_err());
            let result = dispatch(&context, "approval_task_decide", decision())
                .await
                .unwrap();
            assert_eq!(result["needs_attention"], true);
            let operation = context
                .store
                .operation("stable-operation")
                .unwrap()
                .unwrap();
            assert_eq!(operation.state, OperationState::DefinitelyNotSent);
            assert_eq!(count_decisions(directory.path()), 0);
            assert!(!directory.path().join("calls.jsonl").exists());
            assert!(summary(&context).unwrap().needs_attention);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn accepted_and_lost_responses_are_read_back_without_repeating_approval() {
        for mode in ["accepted", "lost"] {
            let (directory, context) = fixture(mode);
            dispatch(&context, "approval_task_decide", decision())
                .await
                .unwrap();
            let operation = context
                .store
                .operation("stable-operation")
                .unwrap()
                .unwrap();
            assert_eq!(operation.state, OperationState::Accepted);
            assert_eq!(operation.receipt.unwrap()["target_verified"], true);
            let summary = summary(&context).unwrap();
            assert_eq!(summary.verified_writes, 1);
            assert_eq!(summary.unknown_operations, 0);
            dispatch(&context, "approval_task_decide", decision())
                .await
                .unwrap();
            assert_eq!(count_decisions(directory.path()), 1);
            let calls = fs::read_to_string(directory.path().join("calls.jsonl")).unwrap();
            assert!(calls.contains("--yes"));
            let mut changed = decision();
            changed["comment"] = json!("different content");
            assert!(dispatch(&context, "approval_task_decide", changed)
                .await
                .is_err());
            assert_eq!(count_decisions(directory.path()), 1);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn confirmation_and_identity_change_are_definite_non_sends() {
        for mode in ["confirm", "wrong-user"] {
            let (directory, context) = fixture(mode);
            let result = dispatch(&context, "approval_task_decide", decision()).await;
            assert_eq!(result.is_err(), mode == "wrong-user");
            let operation = context
                .store
                .operation("stable-operation")
                .unwrap()
                .unwrap();
            assert_eq!(operation.state, OperationState::DefinitelyNotSent);
            assert_eq!(summary(&context).unwrap().accepted_writes, 0);
            assert_eq!(
                count_decisions(directory.path()),
                if mode == "confirm" { 1 } else { 0 }
            );
            if mode == "confirm" {
                assert!(summary(&context).unwrap().needs_attention);
                dispatch(&context, "approval_task_decide", decision())
                    .await
                    .unwrap();
                assert_eq!(count_decisions(directory.path()), 1);
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn service_acceptance_without_matching_target_is_not_business_verified() {
        let (_directory, context) = fixture("missing");
        dispatch(&context, "approval_task_decide", decision())
            .await
            .unwrap();
        let summary = summary(&context).unwrap();
        assert_eq!(summary.accepted_writes, 1);
        assert_eq!(summary.verified_writes, 0);
        assert!(summary.needs_attention);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn later_readback_enriches_accepted_receipt_without_repeating_the_action() {
        let (directory, context) = fixture("missing");
        dispatch(&context, "approval_task_decide", decision())
            .await
            .unwrap();
        let operation = context
            .store
            .operation("stable-operation")
            .unwrap()
            .unwrap();
        let response = operation.receipt.as_ref().unwrap()["response"].clone();
        assert_eq!(operation.state, OperationState::Accepted);
        assert!(!target_verified(&operation));
        // Simulate eventual remote visibility, not another write from the adapter.
        let detail = json!({
            "instance_code":"instance","status":"APPROVED",
            "tasks":[{"id":"task","user_id":"pinned","status":"APPROVED"}],
            "operation_records":[{"type":"PASS","task_id":"task","user_id":"pinned",
                "comment":operation.payload["comment"]}],
        });
        fs::write(directory.path().join("instance.json"), detail.to_string()).unwrap();
        dispatch(
            &context,
            "approval_operation_get",
            json!({
                "operation_id":"stable-operation","reconcile":true
            }),
        )
        .await
        .unwrap();
        let verified = context
            .store
            .operation("stable-operation")
            .unwrap()
            .unwrap();
        assert_eq!(verified.state, OperationState::Accepted);
        assert!(target_verified(&verified));
        assert_eq!(verified.payload, operation.payload);
        assert_eq!(verified.receipt.unwrap()["response"], response);
        assert_eq!(summary(&context).unwrap().verified_writes, 1);
        assert_eq!(count_decisions(directory.path()), 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn instance_report_is_a_separate_exact_verified_comment() {
        let (directory, context) = fixture("accepted");
        dispatch(
            &context,
            "approval_instance_report",
            json!({
                "operation_id":"report-operation","instance_code":"instance",
                "content":"Completed: fixture. Remaining: none. Evidence: fixture receipt."
            }),
        )
        .await
        .unwrap();
        let operation = context
            .store
            .operation("report-operation")
            .unwrap()
            .unwrap();
        assert_eq!(operation.action, "report");
        assert_eq!(operation.state, OperationState::Accepted);
        assert_eq!(operation.receipt.unwrap()["target_verified"], true);
        assert_eq!(count_decisions(directory.path()), 0);
        let calls = fs::read_to_string(directory.path().join("calls.jsonl")).unwrap();
        let post = calls
            .lines()
            .filter_map(|line| serde_json::from_str::<Vec<String>>(line).ok())
            .find(|args| args.get(1).is_some_and(|arg| arg == "POST"))
            .unwrap();
        assert!(post.windows(2).any(|args| args == ["--as", "bot"]));
        let params: Value = serde_json::from_str(
            &post[post.iter().position(|value| value == "--params").unwrap() + 1],
        )
        .unwrap();
        assert_eq!(params["user_id"], "pinned");
        let body: Value = serde_json::from_str(
            &post[post.iter().position(|value| value == "--data").unwrap() + 1],
        )
        .unwrap();
        assert_eq!(body["disable_bot"], true);
        assert_eq!(
            serde_json::from_str::<Value>(body["extra"].as_str().unwrap()).unwrap()
                ["cockpit_operation_id"],
            "report-operation"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn coverage_requires_complete_initial_list_and_every_decision_then_report() {
        let (_directory, context) = fixture("accepted");
        assert!(!summary(&context).unwrap().coverage_verified);
        dispatch(&context, "approval_tasks_list", json!({}))
            .await
            .unwrap();
        assert!(!summary(&context).unwrap().coverage_verified);
        dispatch(&context, "approval_task_decide", decision())
            .await
            .unwrap();
        assert!(!summary(&context).unwrap().coverage_verified);
        dispatch(&context,"approval_instance_report",json!({
            "operation_id":"coverage-report","instance_code":"instance","content":"Fixture approved. Evidence: stable-operation."
        })).await.unwrap();
        assert!(summary(&context).unwrap().coverage_verified);
        let (_empty_directory, empty) = fixture("empty");
        dispatch(&empty, "approval_tasks_list", json!({}))
            .await
            .unwrap();
        assert!(summary(&empty).unwrap().coverage_verified);
        assert_eq!(summary(&empty).unwrap().accepted_writes, 0);
    }

    #[test]
    fn coverage_rejects_partial_out_of_order_or_malformed_pagination() {
        let first = json!({"topic":"1"});
        let page = json!({"tasks":[{"instance_code":"instance","task_id":"task"}],
            "has_more":true,"page_token":"next"});
        let mut coverage = Coverage::default();
        coverage.observe(&first, &page);
        assert!(!coverage.verified(&[]));
        assert!(coverage.valid);
        coverage.observe(
            &json!({"topic":"1","page_token":"wrong"}),
            &json!({"tasks":[],"has_more":false}),
        );
        assert!(!coverage.verified(&[]));
        let mut coverage = Coverage::default();
        coverage.observe(&first, &json!({"tasks":[],"has_more":true}));
        assert!(!coverage.valid);
        let mut coverage = Coverage::default();
        coverage.observe(&first, &page);
        coverage.observe(
            &json!({"topic":"1","page_token":"next"}),
            &json!({"tasks":[],"has_more":false}),
        );
        assert!(coverage.complete && coverage.valid);
        assert_eq!(coverage.items.len(), 1);
        assert!(!coverage.verified(&[]));
        let mut coverage = Coverage::default();
        coverage.observe(
            &first,
            &json!({"tasks":[{"task_id":"task"}],"has_more":false}),
        );
        assert!(!coverage.valid);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancellation_after_send_admission_stays_unknown_and_is_not_replayed() {
        let (directory, context) = fixture("cancel");
        let task_context = context.clone();
        let operation = tokio::spawn(async move {
            dispatch(&task_context, "approval_task_decide", decision()).await
        });
        for _ in 0..40 {
            if directory.path().join("calls.jsonl").exists()
                && count_decisions(directory.path()) == 1
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(count_decisions(directory.path()), 1);
        context.cancel.store(true, Ordering::SeqCst);
        tokio::time::timeout(Duration::from_secs(3), operation)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let operation = context
            .store
            .operation("stable-operation")
            .unwrap()
            .unwrap();
        assert_eq!(operation.state, OperationState::Unknown);
        assert_eq!(summary(&context).unwrap().unknown_operations, 1);
        assert!(dispatch(&context, "approval_task_decide", decision())
            .await
            .is_err());
        assert_eq!(count_decisions(directory.path()), 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn total_tool_deadline_kills_the_owned_command_and_keeps_unknown_without_retry() {
        let (directory, context) = fixture("cancel");
        let result = dispatch_bounded(
            &context,
            "approval_task_decide",
            decision(),
            Duration::from_millis(800),
        )
        .await;
        assert!(result.unwrap_err().contains("TOOL_DEADLINE_EXCEEDED"));
        assert_eq!(count_decisions(directory.path()), 1);
        let operation = context
            .store
            .operation("stable-operation")
            .unwrap()
            .unwrap();
        assert_eq!(operation.state, OperationState::Unknown);
        assert_eq!(operation.receipt.unwrap()["tool_deadline_exceeded"], true);
        dispatch(&context, "approval_task_decide", decision())
            .await
            .unwrap();
        assert_eq!(count_decisions(directory.path()), 1);
        let pid: i32 = fs::read_to_string(directory.path().join("command.pid"))
            .unwrap()
            .parse()
            .unwrap();
        for _ in 0..20 {
            if unsafe { libc::kill(pid, 0) } != 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("fixture command survived the total tool deadline");
    }

    #[test]
    fn native_comment_readback_accepts_null_defaults_but_preserves_content() {
        let expected = json!(r#"{"text":"exact report"}"#);
        assert!(comment_content_matches(
            &expected,
            &json!(r#"{"files":null,"text":"exact report"}"#),
        ));
        assert!(!comment_content_matches(
            &expected,
            &json!(r#"{"text":"different report","files":null}"#),
        ));
        assert!(!comment_content_matches(
            &expected,
            &json!(r#"{"text":"exact report","files":[{"title":"unexpected"}]}"#),
        ));
        assert!(!comment_content_matches(&expected, &json!("invalid")));
        assert!(!comment_content_matches(&expected, &json!("[]")));
    }

    #[test]
    fn cli_envelopes_preserve_success_and_confirmation_semantics() {
        let success = CliOutput {
            exit_code: Some(0),
            envelope: json!({"ok":true,"data":{"code":0,"data":{"comment_id":"comment"}}}),
        };
        assert!(success.success());
        assert_eq!(success.data()["comment_id"], "comment");
        let failure = CliOutput {
            exit_code: Some(10),
            envelope: json!({"ok":false,"error":{"type":"confirmation","subtype":"confirmation_required"}}),
        };
        assert!(!failure.success());
        assert!(failure.confirmation_required());
        let upstream_error = CliOutput {
            exit_code: Some(0),
            envelope: json!({"ok":true,"data":{"code":1395001}}),
        };
        assert!(!upstream_error.success());
        assert_eq!(
            parse_envelope(
                b"{\"_notice\":\"update\"}\n{\"ok\":true,\"data\":{}}\n",
                b"",
                true
            )["ok"],
            true
        );
    }

    #[test]
    fn arguments_cannot_become_paths_shell_flags_or_unassigned_tasks() {
        let map = arguments(json!({"instance_code":"../injected"}), &["instance_code"]).unwrap();
        assert!(id(&map, "instance_code").is_err());
        assert!(arguments(json!({"argv":["--yes"]}), &["instance_code"]).is_err());
        let payload = json!({"task_id":"task"});
        let detail = json!({"status":"PENDING","tasks":[{"id":"task","user_id":"other","status":"PENDING"}]});
        assert!(validate_pending(&detail, &payload, "pinned").is_err());
        let detail = json!({"status":"PENDING","tasks":[{"id":"task","user_id":"pinned","status":"PENDING"}]});
        assert!(validate_pending(&detail, &payload, "pinned").is_ok());
        let detail = json!({"status":"APPROVED","tasks":[{"id":"task","user_id":"pinned","status":"APPROVED"}]});
        assert!(validate_pending(&detail, &payload, "pinned").is_err());
    }

    #[test]
    fn workflow_names_are_extensible_without_granting_an_unknown_adapter() {
        assert!(is_supported(None));
        assert!(is_supported(Some("generic")));
        assert!(is_supported(Some("feishu_approval")));
        assert!(is_supported(Some("custom_provider")));
        assert!(uses_managed_identity(Some("feishu_approval")));
        assert!(!uses_managed_identity(Some("custom_provider")));
    }

    #[tokio::test]
    async fn unknown_workflow_does_not_initialize_feishu_adapter() {
        let adapter = start_for(
            Some("custom_provider"),
            Store::new(std::env::temp_dir().join("unused-local-task-store.sqlite")),
            "run".into(),
            "revision".into(),
            std::env::temp_dir(),
            std::env::temp_dir(),
            std::env::temp_dir(),
            Arc::new(AtomicBool::new(false)),
            Vec::new(),
        )
        .await
        .unwrap();
        assert!(adapter.is_none());

        let summary = reconcile_for(
            Some("custom_provider"),
            Store::new(std::env::temp_dir().join("unused-local-task-store.sqlite")),
            "run".into(),
            std::env::temp_dir(),
            std::env::temp_dir(),
        )
        .await
        .unwrap();
        assert!(summary.is_none());
    }
}
