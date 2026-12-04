//! Durable local-task admission and workflow operation records.
//!
//! The scheduler owns process/account leases. This sidecar owns due-event
//! deduplication and the cancellation fence before a recorded external write.
//! No method here executes a command or makes a service request.
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{fs, path::PathBuf, time::Duration};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OccurrenceState {
    Queued,
    PendingConfirmation,
    Preparing,
    Running,
    Completed,
    Failed,
    Cancelled,
    TimedOut,
    Interrupted,
    Invalidated,
}

impl OccurrenceState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::PendingConfirmation => "pending_confirmation",
            Self::Preparing => "preparing",
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::TimedOut => "timed_out",
            Self::Interrupted => "interrupted",
            Self::Invalidated => "invalidated",
        }
    }

    fn is_started(self) -> bool {
        matches!(self, Self::Preparing | Self::Running)
    }

    fn is_terminal(self) -> bool {
        !matches!(
            self,
            Self::Queued | Self::PendingConfirmation | Self::Preparing | Self::Running
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Occurrence {
    /// Also the run ID: queue, subprocess and journal refer to the same run.
    pub id: String,
    pub task_id: String,
    pub trigger_key: String,
    pub trigger_type: String,
    /// Original due event, not recomputed when the queue crosses midnight.
    pub due_at: i64,
    pub last_due_at: i64,
    pub revision: String,
    pub payload: Value,
    pub state: OccurrenceState,
    pub requires_confirmation: bool,
    pub approved_at: Option<i64>,
    /// Number of additional distinct events merged into this pending run.
    pub coalesced_count: u64,
    pub reconciliation_required: bool,
    pub reason: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

pub struct EnqueueRequest {
    pub task_id: String,
    pub trigger_key: String,
    pub trigger_type: String,
    pub due_at: i64,
    pub revision: String,
    pub payload: Value,
    pub requires_confirmation: bool,
    pub now: i64,
}

#[derive(Debug)]
pub struct EnqueueOutcome {
    pub occurrence: Occurrence,
    pub created: bool,
    pub coalesced: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperationState {
    Prepared,
    Sending,
    Accepted,
    DefinitelyNotSent,
    Unknown,
}

impl OperationState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Prepared => "prepared",
            Self::Sending => "sending",
            Self::Accepted => "accepted",
            Self::DefinitelyNotSent => "definitely_not_sent",
            Self::Unknown => "unknown",
        }
    }
}

pub struct OperationRequest {
    /// Stable for a particular request; changing its contents is an error.
    pub id: String,
    pub run_id: String,
    pub identity: String,
    /// Include service/tenant and the actual business object in this key.
    pub object_key: String,
    pub action: String,
    /// Exact noncredential request. Never store bearer tokens in this journal.
    pub payload: Value,
    pub now: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Operation {
    pub id: String,
    pub run_id: String,
    pub identity: String,
    pub object_key: String,
    pub action: String,
    pub payload: Value,
    pub payload_digest: String,
    pub state: OperationState,
    pub receipt: Option<Value>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Clone)]
pub struct Store {
    path: PathBuf,
}

const OCCURRENCE_COLUMNS: &str = "id,task_id,trigger_key,trigger_type,due_at,last_due_at,
    revision,payload,state,requires_confirmation,approved_at,coalesced_count,
    reconciliation_required,reason,created_at,updated_at";
const OPERATION_COLUMNS: &str = "id,run_id,identity,object_key,action,payload,payload_digest,
    state,receipt,created_at,updated_at";

impl Store {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    fn open(&self) -> Result<Connection, String> {
        if let Some(parent) = self.path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent).map_err(error)?;
        }
        // SQLite inherits the database's permissions for WAL/journal files.
        // This file can contain approval payloads, though never credentials.
        let mut options = fs::OpenOptions::new();
        options.read(true).write(true).create(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options.open(&self.path).map_err(error)?;
        let conn = Connection::open(&self.path).map_err(error)?;
        conn.busy_timeout(Duration::from_secs(2)).map_err(error)?;
        conn.execute_batch("PRAGMA foreign_keys=ON; PRAGMA synchronous=FULL;")
            .map_err(error)?;
        let version: u32 = conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .map_err(error)?;
        match version {
            1 | 2 => {}
            0 => conn
                .execute_batch(
                    "BEGIN IMMEDIATE;
                     CREATE TABLE IF NOT EXISTS occurrences (
                       id TEXT PRIMARY KEY, task_id TEXT NOT NULL,
                       trigger_key TEXT NOT NULL, trigger_type TEXT NOT NULL,
                       due_at INTEGER NOT NULL, last_due_at INTEGER NOT NULL,
                       revision TEXT NOT NULL, payload TEXT NOT NULL,
                       state TEXT NOT NULL, requires_confirmation INTEGER NOT NULL,
                       approved_at INTEGER, coalesced_count INTEGER NOT NULL DEFAULT 0,
                       reconciliation_required INTEGER NOT NULL DEFAULT 0,
                       reason TEXT, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL
                     );
                     CREATE UNIQUE INDEX IF NOT EXISTS one_waiting_per_task
                       ON occurrences(task_id) WHERE state IN ('queued','pending_confirmation');
                     CREATE UNIQUE INDEX IF NOT EXISTS one_started_per_task
                       ON occurrences(task_id) WHERE state IN ('preparing','running');
                     CREATE INDEX IF NOT EXISTS local_queue_order
                       ON occurrences(state,created_at,id);
                     CREATE TABLE IF NOT EXISTS admission_events (
                       task_id TEXT NOT NULL, trigger_key TEXT NOT NULL,
                       trigger_type TEXT NOT NULL, due_at INTEGER NOT NULL,
                       occurrence_id TEXT NOT NULL REFERENCES occurrences(id),
                       PRIMARY KEY(task_id,trigger_key)
                     );
                     CREATE UNIQUE INDEX IF NOT EXISTS one_scheduled_due_event
                       ON admission_events(task_id,due_at) WHERE trigger_type='scheduled';
                     CREATE TABLE IF NOT EXISTS admission_watermarks (
                       task_id TEXT PRIMARY KEY, due_at INTEGER NOT NULL
                     );
                     CREATE TABLE IF NOT EXISTS operations (
                       id TEXT PRIMARY KEY, run_id TEXT NOT NULL REFERENCES occurrences(id),
                       identity TEXT NOT NULL, object_key TEXT NOT NULL, action TEXT NOT NULL,
                       payload TEXT NOT NULL, payload_digest TEXT NOT NULL,
                       state TEXT NOT NULL, receipt TEXT,
                       created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL
                     );
                     CREATE UNIQUE INDEX IF NOT EXISTS one_unresolved_object
                       ON operations(object_key) WHERE state IN ('prepared','sending','unknown');
                     PRAGMA user_version=1;
                     COMMIT;",
                )
                .map_err(error)?,
            _ => return Err("CODEX_LOCAL_STORE_VERSION_UNSUPPORTED".into()),
        }
        if version < 2 {
            conn.execute_batch(
                "BEGIN IMMEDIATE;
                 CREATE TABLE IF NOT EXISTS run_outcomes (
                   run_id TEXT PRIMARY KEY REFERENCES occurrences(id),
                   outcome TEXT NOT NULL, created_at INTEGER NOT NULL,
                   published_at INTEGER
                 );
                 CREATE INDEX IF NOT EXISTS pending_run_outcomes
                   ON run_outcomes(created_at) WHERE published_at IS NULL;
                 PRAGMA user_version=2;
                 COMMIT;",
            )
            .map_err(error)?;
        }
        Ok(conn)
    }

    pub fn get(&self, id: &str) -> Result<Option<Occurrence>, String> {
        get_occurrence(&self.open()?, id)
    }

    pub fn watermark(&self, task_id: &str) -> Result<Option<i64>, String> {
        self.open()?
            .query_row(
                "SELECT due_at FROM admission_watermarks WHERE task_id=?1",
                [task_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(error)
    }

    pub fn enqueue(&self, request: EnqueueRequest) -> Result<EnqueueOutcome, String> {
        if request.task_id.trim().is_empty()
            || request.trigger_key.trim().is_empty()
            || request.revision.trim().is_empty()
            || !matches!(
                request.trigger_type.as_str(),
                "scheduled" | "startup" | "manual"
            )
        {
            return Err("CODEX_LOCAL_ADMISSION_INVALID".into());
        }
        if request.trigger_type == "scheduled" && request.due_at > request.now {
            return Err("CODEX_LOCAL_ADMISSION_NOT_DUE".into());
        }
        let mut conn = self.open()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(error)?;
        if let Some(id) = tx
            .query_row(
                "SELECT occurrence_id FROM admission_events WHERE task_id=?1
                 AND (trigger_key=?2 OR (trigger_type='scheduled' AND ?3='scheduled' AND due_at=?4))",
                params![request.task_id, request.trigger_key, request.trigger_type, request.due_at],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(error)?
        {
            return Ok(EnqueueOutcome {
                occurrence: get_occurrence(&tx, &id)?.ok_or("CODEX_LOCAL_ADMISSION_MISSING")?,
                created: false,
                coalesced: false,
            });
        }

        // Manual run-now during an existing run observes that run. It does not
        // schedule another write task behind it just because the click is new.
        let states = if request.trigger_type == "manual" {
            "('queued','pending_confirmation','preparing','running')"
        } else {
            "('queued','pending_confirmation')"
        };
        let waiting_id: Option<String> = tx
            .query_row(
                &format!(
                    "SELECT id FROM occurrences WHERE task_id=?1 AND state IN {states}
                     ORDER BY created_at,id LIMIT 1"
                ),
                [&request.task_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(error)?;
        let mut created = true;
        let mut coalesced = false;
        let id = if let Some(id) = waiting_id {
            let previous = get_occurrence(&tx, &id)?.ok_or("CODEX_LOCAL_ADMISSION_MISSING")?;
            if request.trigger_type == "manual" {
                created = false;
                id
            } else if previous.revision == request.revision {
                tx.execute(
                    "UPDATE occurrences SET coalesced_count=coalesced_count+1,
                       last_due_at=MAX(last_due_at,?2),updated_at=?3 WHERE id=?1",
                    params![id, request.due_at, request.now],
                )
                .map_err(error)?;
                created = false;
                coalesced = true;
                id
            } else {
                // An earlier approval cannot authorize a different snapshot.
                tx.execute(
                    "UPDATE occurrences SET state='invalidated',reason='configuration_changed',
                       updated_at=?2 WHERE id=?1",
                    params![id, request.now],
                )
                .map_err(error)?;
                insert_occurrence(&tx, &request)?
            }
        } else {
            insert_occurrence(&tx, &request)?
        };
        tx.execute(
            "INSERT INTO admission_events(task_id,trigger_key,trigger_type,due_at,occurrence_id)
             VALUES (?1,?2,?3,?4,?5)",
            params![
                request.task_id,
                request.trigger_key,
                request.trigger_type,
                request.due_at,
                id
            ],
        )
        .map_err(error)?;
        // Startup/manual events never advance the interval scheduler's clock.
        if request.trigger_type == "scheduled" {
            tx.execute(
                "INSERT INTO admission_watermarks(task_id,due_at) VALUES (?1,?2)
                 ON CONFLICT(task_id) DO UPDATE SET due_at=MAX(due_at,excluded.due_at)",
                params![request.task_id, request.due_at],
            )
            .map_err(error)?;
        }
        let occurrence = get_occurrence(&tx, &id)?.ok_or("CODEX_LOCAL_ADMISSION_MISSING")?;
        tx.commit().map_err(error)?;
        Ok(EnqueueOutcome {
            occurrence,
            created,
            coalesced,
        })
    }

    pub fn list_waiting(&self) -> Result<Vec<Occurrence>, String> {
        self.list("state IN ('queued','pending_confirmation')")
    }

    /// Returns all eligible entries in enqueue order. The worker can skip an
    /// account-busy entry and attempt another without consuming either event.
    pub fn list_dispatchable(&self) -> Result<Vec<Occurrence>, String> {
        self.list(
            "state='queued' AND (requires_confirmation=0 OR approved_at IS NOT NULL)
             AND NOT EXISTS (
               SELECT 1 FROM occurrences held WHERE held.task_id=occurrences.task_id
               AND (held.reconciliation_required=1 OR held.state IN ('preparing','running'))
             )
             AND NOT EXISTS (
               SELECT 1 FROM operations op JOIN occurrences owner ON owner.id=op.run_id
               WHERE owner.task_id=occurrences.task_id AND op.state IN ('sending','unknown')
             )",
        )
    }

    pub fn list_unfinished(&self) -> Result<Vec<Occurrence>, String> {
        self.list(
            "state IN ('queued','pending_confirmation','preparing','running')
             OR reconciliation_required=1",
        )
    }

    /// Completed/failed outcomes are committed with their state. Cancellation,
    /// timeout and invalidation can close admission before the worker saves its
    /// outcome, including for a queued occurrence that never acquired a worker.
    pub fn list_recoverable(&self) -> Result<Vec<Occurrence>, String> {
        self.list(
            "state IN ('preparing','running','cancelled','timed_out','invalidated','interrupted')
             AND NOT EXISTS (SELECT 1 FROM run_outcomes WHERE run_id=occurrences.id)",
        )
    }

    fn list(&self, condition: &str) -> Result<Vec<Occurrence>, String> {
        let conn = self.open()?;
        let mut statement = conn
            .prepare(&format!(
                "SELECT {OCCURRENCE_COLUMNS} FROM occurrences WHERE {condition}
                 ORDER BY created_at,rowid"
            ))
            .map_err(error)?;
        let result = statement
            .query_map([], read_occurrence)
            .map_err(error)?
            .collect::<Result<_, _>>()
            .map_err(error);
        result
    }

    pub fn approve(&self, id: &str, expected_revision: &str, now: i64) -> Result<bool, String> {
        self.open()?
            .execute(
                "UPDATE occurrences SET state='queued',approved_at=?3,updated_at=?3,reason=NULL
                 WHERE id=?1 AND revision=?2 AND state='pending_confirmation'",
                params![id, expected_revision, now],
            )
            .map(|count| count == 1)
            .map_err(error)
    }

    pub fn transition(
        &self,
        id: &str,
        expected: &[OccurrenceState],
        next: OccurrenceState,
        reason: Option<&str>,
        now: i64,
    ) -> Result<bool, String> {
        let mut conn = self.open()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(error)?;
        let changed = transition_in_transaction(&tx, id, expected, next, reason, now)?;
        tx.commit().map_err(error)?;
        Ok(changed)
    }

    /// Atomically finish the occurrence and retain its noncredential result for
    /// publication. A crash cannot leave a terminal run without its outcome.
    pub fn finish_with_outcome(
        &self,
        id: &str,
        expected: &[OccurrenceState],
        next: OccurrenceState,
        reason: Option<&str>,
        outcome: &Value,
        now: i64,
    ) -> Result<bool, String> {
        if !next.is_terminal() {
            return Err("CODEX_LOCAL_OUTCOME_REQUIRES_TERMINAL_STATE".into());
        }
        let mut conn = self.open()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(error)?;
        if !transition_in_transaction(&tx, id, expected, next, reason, now)? {
            return Ok(false);
        }
        save_outcome_in_transaction(&tx, id, outcome, now)?;
        tx.commit().map_err(error)?;
        Ok(true)
    }

    /// The caller supplies only a noncredential public run result. Repeated
    /// identical saves never replace the original result or undo publication.
    pub fn save_outcome(&self, run_id: &str, outcome: &Value, now: i64) -> Result<(), String> {
        let mut conn = self.open()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(error)?;
        save_outcome_in_transaction(&tx, run_id, outcome, now)?;
        tx.commit().map_err(error)
    }

    /// Read the durable outcome regardless of whether publication has already
    /// been acknowledged. This lets a retry rebuild its public artifact from
    /// the database when the filesystem artifact was lost after publication.
    pub fn outcome(&self, run_id: &str) -> Result<Option<Value>, String> {
        self.open()?
            .query_row(
                "SELECT outcome FROM run_outcomes WHERE run_id=?1",
                [run_id],
                |row| decode(row.get(0)?, 0),
            )
            .optional()
            .map_err(error)
    }

    /// Results remain pending across process restarts and terminal transitions.
    pub fn pending_outcomes(&self) -> Result<Vec<(String, Value)>, String> {
        let conn = self.open()?;
        let mut statement = conn
            .prepare(
                "SELECT run_id,outcome FROM run_outcomes WHERE published_at IS NULL
             ORDER BY created_at,rowid",
            )
            .map_err(error)?;
        let result = statement
            .query_map([], |row| Ok((row.get(0)?, decode(row.get(1)?, 1)?)))
            .map_err(error)?
            .collect::<Result<_, _>>()
            .map_err(error);
        result
    }

    pub fn mark_outcome_published(&self, run_id: &str, now: i64) -> Result<bool, String> {
        self.open()?
            .execute(
                "UPDATE run_outcomes SET published_at=?2 WHERE run_id=?1 AND published_at IS NULL",
                params![run_id, now],
            )
            .map(|count| count == 1)
            .map_err(error)
    }

    pub fn cancel(&self, id: &str, reason: &str, now: i64) -> Result<bool, String> {
        self.transition(
            id,
            &[
                OccurrenceState::Queued,
                OccurrenceState::PendingConfirmation,
                OccurrenceState::Preparing,
                OccurrenceState::Running,
            ],
            OccurrenceState::Cancelled,
            Some(reason),
            now,
        )
    }

    pub fn mark_interrupted(&self, id: &str, reason: &str, now: i64) -> Result<bool, String> {
        self.transition(
            id,
            &[OccurrenceState::Preparing, OccurrenceState::Running],
            OccurrenceState::Interrupted,
            Some(reason),
            now,
        )
    }

    /// Call before publishing a changed/disabled task configuration. Closing
    /// dispatch first is conservative if the subsequent settings write fails.
    /// None means disabled/deleted; Some(revision) retains matching snapshots.
    pub fn invalidate_task(
        &self,
        task_id: &str,
        current_revision: Option<&str>,
        now: i64,
    ) -> Result<usize, String> {
        let mut conn = self.open()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(error)?;
        let ids: Vec<String> = {
            let mut statement = tx
                .prepare(
                    "SELECT id FROM occurrences WHERE task_id=?1
                     AND state IN ('queued','pending_confirmation','preparing','running')
                     AND (?2 IS NULL OR revision<>?2)",
                )
                .map_err(error)?;
            let rows = statement
                .query_map(params![task_id, current_revision], |row| row.get(0))
                .map_err(error)?;
            rows.collect::<Result<_, _>>().map_err(error)?
        };
        for id in &ids {
            tx.execute(
                "UPDATE occurrences SET reconciliation_required=
                   CASE WHEN state IN ('preparing','running') THEN 1 ELSE reconciliation_required END,
                   state='invalidated',reason='configuration_changed',updated_at=?2 WHERE id=?1",
                params![id, now],
            )
            .map_err(error)?;
            close_operation_admission(&tx, id, now)?;
        }
        tx.commit().map_err(error)?;
        Ok(ids.len())
    }

    /// The caller must first verify process/account ownership and external
    /// effects. The store additionally refuses unresolved recorded sends.
    pub fn resolve_interruption(&self, id: &str, now: i64) -> Result<bool, String> {
        self.open()?
            .execute(
                "UPDATE occurrences SET reconciliation_required=0,updated_at=?2 WHERE id=?1
                 AND reconciliation_required=1
                 AND state NOT IN ('queued','pending_confirmation','preparing','running')
                 AND NOT EXISTS (SELECT 1 FROM operations WHERE run_id=?1
                     AND state IN ('prepared','sending','unknown'))",
                params![id, now],
            )
            .map(|count| count == 1)
            .map_err(error)
    }

    pub fn prepare_operation(&self, request: OperationRequest) -> Result<Operation, String> {
        if [
            &request.id,
            &request.run_id,
            &request.identity,
            &request.object_key,
            &request.action,
        ]
        .iter()
        .any(|value| value.trim().is_empty())
        {
            return Err("CODEX_LOCAL_OPERATION_INVALID".into());
        }
        let payload = serde_json::to_string(&request.payload).map_err(error)?;
        let digest = format!("{:x}", Sha256::digest(payload.as_bytes()));
        let mut conn = self.open()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(error)?;
        if let Some(operation) = get_operation(&tx, &request.id)? {
            if operation.run_id != request.run_id
                || operation.identity != request.identity
                || operation.object_key != request.object_key
                || operation.action != request.action
                || operation.payload_digest != digest
                || operation.payload != request.payload
            {
                return Err("CODEX_LOCAL_OPERATION_ID_CONTENT_CONFLICT".into());
            }
            // Returning a prior accepted record never changes it to prepared.
            return Ok(operation);
        }
        if !run_is_active(&tx, &request.run_id, None)? {
            return Err("CODEX_LOCAL_OPERATION_RUN_NOT_ACTIVE".into());
        }
        let blocking_state: Option<String> = tx
            .query_row(
                "SELECT state FROM operations WHERE object_key=?1
                 AND state IN ('prepared','sending','unknown')",
                [&request.object_key],
                |row| row.get(0),
            )
            .optional()
            .map_err(error)?;
        if let Some(state) = blocking_state {
            return Err(if state == "unknown" {
                "CODEX_LOCAL_OBJECT_RECONCILIATION_REQUIRED"
            } else {
                "CODEX_LOCAL_OBJECT_BUSY"
            }
            .into());
        }
        tx.execute(
            "INSERT INTO operations(id,run_id,identity,object_key,action,payload,payload_digest,
             state,created_at,updated_at) VALUES (?1,?2,?3,?4,?5,?6,?7,'prepared',?8,?8)",
            params![
                request.id,
                request.run_id,
                request.identity,
                request.object_key,
                request.action,
                payload,
                digest,
                request.now
            ],
        )
        .map_err(error)?;
        let operation = get_operation(&tx, &request.id)?.ok_or("CODEX_LOCAL_OPERATION_MISSING")?;
        tx.commit().map_err(error)?;
        Ok(operation)
    }

    /// Atomic with cancellation/invalidation. This is the one send-admission
    /// point, not remote idempotency. An admitted send may still be unknown.
    pub fn begin_sending(
        &self,
        operation_id: &str,
        expected_revision: &str,
        now: i64,
    ) -> Result<bool, String> {
        let mut conn = self.open()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(error)?;
        let Some(operation) = get_operation(&tx, operation_id)? else {
            return Ok(false);
        };
        if operation.state != OperationState::Prepared {
            return Ok(false);
        }
        if !run_is_active(&tx, &operation.run_id, Some(expected_revision))? {
            return Ok(false);
        }
        let changed = tx
            .execute(
                "UPDATE operations SET state='sending',updated_at=?2
                 WHERE id=?1 AND state='prepared'",
                params![operation_id, now],
            )
            .map_err(error)?
            == 1;
        tx.commit().map_err(error)?;
        Ok(changed)
    }

    /// A fresh state check or user confirmation can reject an operation before
    /// send admission. Release only that prepared object, not the whole run.
    pub fn abandon_operation(
        &self,
        operation_id: &str,
        receipt: Option<&Value>,
        now: i64,
    ) -> Result<bool, String> {
        let receipt = receipt
            .map(serde_json::to_string)
            .transpose()
            .map_err(error)?;
        self.open()?
            .execute(
                "UPDATE operations SET state='definitely_not_sent',receipt=?2,updated_at=?3
                 WHERE id=?1 AND state='prepared'",
                params![operation_id, receipt, now],
            )
            .map(|count| count == 1)
            .map_err(error)
    }

    /// Persist actual evidence even after the owning run was canceled. Unknown
    /// can later resolve to acceptance/non-effect, but accepted is final.
    pub fn record_operation_result(
        &self,
        operation_id: &str,
        state: OperationState,
        receipt: Option<&Value>,
        now: i64,
    ) -> Result<bool, String> {
        if !matches!(
            state,
            OperationState::Accepted | OperationState::DefinitelyNotSent | OperationState::Unknown
        ) {
            return Err("CODEX_LOCAL_OPERATION_RESULT_INVALID".into());
        }
        let receipt = receipt
            .map(serde_json::to_string)
            .transpose()
            .map_err(error)?;
        self.open()?
            .execute(
                "UPDATE operations SET state=?2,receipt=?3,updated_at=?4
                 WHERE id=?1 AND state IN ('sending','unknown')",
                params![operation_id, state.as_str(), receipt, now],
            )
            .map(|count| count == 1)
            .map_err(error)
    }

    /// The caller has obtained matching remote readback. Add only that evidence
    /// to an accepted receipt; never reopen the send or replace its response.
    pub fn attach_accepted_evidence(
        &self,
        operation_id: &str,
        evidence: &Value,
        now: i64,
    ) -> Result<bool, String> {
        if evidence.is_null() {
            return Err("CODEX_LOCAL_OPERATION_EVIDENCE_INVALID".into());
        }
        let mut conn = self.open()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(error)?;
        let Some(operation) = get_operation(&tx, operation_id)? else {
            return Ok(false);
        };
        if operation.state != OperationState::Accepted {
            return Ok(false);
        }
        let mut receipt = operation.receipt.unwrap_or_else(|| serde_json::json!({}));
        let object = receipt
            .as_object_mut()
            .ok_or("CODEX_LOCAL_OPERATION_RECEIPT_INVALID")?;
        if object.get("target_verified").and_then(Value::as_bool) == Some(true) {
            return Ok(false);
        }
        object.insert("target_verified".into(), Value::Bool(true));
        object.insert("readback".into(), evidence.clone());
        let changed = tx
            .execute(
                "UPDATE operations SET receipt=?2,updated_at=?3 WHERE id=?1 AND state='accepted'",
                params![
                    operation_id,
                    serde_json::to_string(&receipt).map_err(error)?,
                    now
                ],
            )
            .map_err(error)?
            == 1;
        tx.commit().map_err(error)?;
        Ok(changed)
    }

    pub fn operation(&self, id: &str) -> Result<Option<Operation>, String> {
        get_operation(&self.open()?, id)
    }

    pub fn operations_for_run(&self, run_id: &str) -> Result<Vec<Operation>, String> {
        let conn = self.open()?;
        let mut statement = conn
            .prepare(&format!(
                "SELECT {OPERATION_COLUMNS} FROM operations WHERE run_id=?1 ORDER BY created_at,rowid"
            ))
            .map_err(error)?;
        let result = statement
            .query_map([run_id], read_operation)
            .map_err(error)?
            .collect::<Result<_, _>>()
            .map_err(error);
        result
    }
}

fn insert_occurrence(conn: &Connection, request: &EnqueueRequest) -> Result<String, String> {
    let id = if request.trigger_type == "manual" {
        request
            .trigger_key
            .strip_prefix("manual:")
            .and_then(|value| uuid::Uuid::parse_str(value).ok())
            .unwrap_or_else(uuid::Uuid::new_v4)
            .to_string()
    } else {
        uuid::Uuid::new_v4().to_string()
    };
    let state = if request.requires_confirmation {
        OccurrenceState::PendingConfirmation
    } else {
        OccurrenceState::Queued
    };
    conn.execute(
        "INSERT INTO occurrences(id,task_id,trigger_key,trigger_type,due_at,last_due_at,
         revision,payload,state,requires_confirmation,created_at,updated_at)
         VALUES (?1,?2,?3,?4,?5,?5,?6,?7,?8,?9,?10,?10)",
        params![
            id,
            request.task_id,
            request.trigger_key,
            request.trigger_type,
            request.due_at,
            request.revision,
            serde_json::to_string(&request.payload).map_err(error)?,
            state.as_str(),
            request.requires_confirmation,
            request.now
        ],
    )
    .map_err(error)?;
    Ok(id)
}

fn get_occurrence(conn: &Connection, id: &str) -> Result<Option<Occurrence>, String> {
    conn.query_row(
        &format!("SELECT {OCCURRENCE_COLUMNS} FROM occurrences WHERE id=?1"),
        [id],
        read_occurrence,
    )
    .optional()
    .map_err(error)
}

fn get_operation(conn: &Connection, id: &str) -> Result<Option<Operation>, String> {
    conn.query_row(
        &format!("SELECT {OPERATION_COLUMNS} FROM operations WHERE id=?1"),
        [id],
        read_operation,
    )
    .optional()
    .map_err(error)
}

fn read_occurrence(row: &rusqlite::Row<'_>) -> rusqlite::Result<Occurrence> {
    Ok(Occurrence {
        id: row.get(0)?,
        task_id: row.get(1)?,
        trigger_key: row.get(2)?,
        trigger_type: row.get(3)?,
        due_at: row.get(4)?,
        last_due_at: row.get(5)?,
        revision: row.get(6)?,
        payload: decode(row.get(7)?, 7)?,
        state: decode(serde_json::to_string(&row.get::<_, String>(8)?).unwrap(), 8)?,
        requires_confirmation: row.get(9)?,
        approved_at: row.get(10)?,
        coalesced_count: row.get(11)?,
        reconciliation_required: row.get(12)?,
        reason: row.get(13)?,
        created_at: row.get(14)?,
        updated_at: row.get(15)?,
    })
}

fn read_operation(row: &rusqlite::Row<'_>) -> rusqlite::Result<Operation> {
    Ok(Operation {
        id: row.get(0)?,
        run_id: row.get(1)?,
        identity: row.get(2)?,
        object_key: row.get(3)?,
        action: row.get(4)?,
        payload: decode(row.get(5)?, 5)?,
        payload_digest: row.get(6)?,
        state: decode(serde_json::to_string(&row.get::<_, String>(7)?).unwrap(), 7)?,
        receipt: row
            .get::<_, Option<String>>(8)?
            .map(|text| decode(text, 8))
            .transpose()?,
        created_at: row.get(9)?,
        updated_at: row.get(10)?,
    })
}

fn run_is_active(conn: &Connection, id: &str, revision: Option<&str>) -> Result<bool, String> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM occurrences WHERE id=?1 AND state='running'
             AND reconciliation_required=0 AND (?2 IS NULL OR revision=?2))",
        params![id, revision],
        |row| row.get(0),
    )
    .map_err(error)
}

fn save_outcome_in_transaction(
    conn: &Connection,
    run_id: &str,
    outcome: &Value,
    now: i64,
) -> Result<(), String> {
    let existing: Option<String> = conn
        .query_row(
            "SELECT outcome FROM run_outcomes WHERE run_id=?1",
            [run_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(error)?;
    if let Some(existing) = existing {
        let existing: Value = serde_json::from_str(&existing).map_err(error)?;
        if existing != *outcome {
            return Err("CODEX_LOCAL_OUTCOME_CONTENT_CONFLICT".into());
        }
        return Ok(());
    }
    conn.execute(
        "INSERT INTO run_outcomes(run_id,outcome,created_at) VALUES (?1,?2,?3)",
        params![run_id, serde_json::to_string(outcome).map_err(error)?, now],
    )
    .map_err(error)?;
    Ok(())
}

fn transition_in_transaction(
    conn: &Connection,
    id: &str,
    expected: &[OccurrenceState],
    next: OccurrenceState,
    reason: Option<&str>,
    now: i64,
) -> Result<bool, String> {
    let Some(current) = get_occurrence(conn, id)? else {
        return Ok(false);
    };
    if !expected.contains(&current.state) {
        return Ok(false);
    }
    if !valid_transition(current.state, next) {
        return Err("CODEX_LOCAL_TRANSITION_INVALID".into());
    }
    if next.is_started() {
        if current.requires_confirmation && current.approved_at.is_none() {
            return Ok(false);
        }
        let blocked: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM occurrences WHERE task_id=?1
                 AND id<>?2 AND (reconciliation_required=1 OR state IN ('preparing','running')))",
                params![current.task_id, id],
                |row| row.get(0),
            )
            .map_err(error)?;
        if blocked {
            return Ok(false);
        }
        let unresolved: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM operations op JOIN occurrences owner
                 ON owner.id=op.run_id WHERE owner.task_id=?1 AND op.run_id<>?2
                 AND op.state IN ('sending','unknown'))",
                params![current.task_id, id],
                |row| row.get(0),
            )
            .map_err(error)?;
        if unresolved {
            return Ok(false);
        }
    }
    let reconciliation = next == OccurrenceState::Interrupted
        || current.reconciliation_required
        || (current.state.is_started()
            && matches!(
                next,
                OccurrenceState::Cancelled
                    | OccurrenceState::TimedOut
                    | OccurrenceState::Invalidated
            ));
    conn.execute(
        "UPDATE occurrences SET state=?2,reason=?3,reconciliation_required=?4,updated_at=?5
         WHERE id=?1",
        params![id, next.as_str(), reason, reconciliation, now],
    )
    .map_err(error)?;
    if next.is_terminal() {
        close_operation_admission(conn, id, now)?;
        conn.execute(
            "UPDATE occurrences SET reconciliation_required=1 WHERE id=?1
             AND EXISTS(SELECT 1 FROM operations WHERE run_id=?1 AND state IN ('sending','unknown'))",
            [id],
        )
        .map_err(error)?;
    }
    Ok(true)
}

fn close_operation_admission(conn: &Connection, run_id: &str, now: i64) -> Result<(), String> {
    conn.execute(
        "UPDATE operations SET state=CASE state WHEN 'prepared' THEN 'definitely_not_sent'
         ELSE 'unknown' END,updated_at=?2 WHERE run_id=?1 AND state IN ('prepared','sending')",
        params![run_id, now],
    )
    .map_err(error)?;
    Ok(())
}

fn valid_transition(from: OccurrenceState, to: OccurrenceState) -> bool {
    use OccurrenceState::*;
    match from {
        Queued => matches!(to, Preparing | Cancelled | Invalidated | Failed),
        PendingConfirmation => matches!(to, Cancelled | Invalidated | TimedOut),
        Preparing => matches!(
            to,
            Queued | Running | Failed | Cancelled | TimedOut | Interrupted | Invalidated
        ),
        Running => matches!(
            to,
            Completed | Failed | Cancelled | TimedOut | Interrupted | Invalidated
        ),
        _ => false,
    }
}

fn decode<T: serde::de::DeserializeOwned>(text: String, index: usize) -> rusqlite::Result<T> {
    serde_json::from_str(&text).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            index,
            rusqlite::types::Type::Text,
            Box::new(error),
        )
    })
}

fn error(error: impl std::fmt::Display) -> String {
    format!("Codex 本地任务存储失败: {error}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn store() -> (tempfile::TempDir, Store) {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::new(directory.path().join("local-runs.sqlite"));
        (directory, store)
    }

    fn enqueue(store: &Store, task: &str, event: &str, due: i64) -> Occurrence {
        store
            .enqueue(EnqueueRequest {
                task_id: task.into(),
                trigger_key: event.into(),
                trigger_type: "scheduled".into(),
                due_at: due,
                revision: "revision-one".into(),
                payload: json!({"prompt": "fixture", "workingDirectory": "/tmp/with space"}),
                requires_confirmation: false,
                now: due,
            })
            .unwrap()
            .occurrence
    }

    fn start(store: &Store, occurrence: &Occurrence) {
        assert!(store
            .transition(
                &occurrence.id,
                &[OccurrenceState::Queued],
                OccurrenceState::Preparing,
                None,
                occurrence.due_at,
            )
            .unwrap());
        assert!(store
            .transition(
                &occurrence.id,
                &[OccurrenceState::Preparing],
                OccurrenceState::Running,
                None,
                occurrence.due_at,
            )
            .unwrap());
    }

    fn operation(run_id: &str, id: &str, object: &str) -> OperationRequest {
        OperationRequest {
            id: id.into(),
            run_id: run_id.into(),
            identity: "user:fixture".into(),
            object_key: object.into(),
            action: "approve".into(),
            payload: json!({"instance_code": "instance", "task_id": "task", "comment": "fixture"}),
            now: 100,
        }
    }

    #[test]
    fn duplicate_ticks_coalesce_once_and_survive_reopen_and_cancellation() {
        let (dir, store) = store();
        let first = enqueue(&store, "task", "due:100", 100);
        let duplicate = enqueue(&store, "task", "due:100", 100);
        assert_eq!(first.id, duplicate.id);
        assert_eq!(duplicate.coalesced_count, 0);
        let alternate_key = enqueue(&store, "task", "alternate-key-for-same-due", 100);
        assert_eq!(alternate_key.id, first.id);
        assert_eq!(alternate_key.coalesced_count, 0);
        let second = enqueue(&store, "task", "due:200", 200);
        assert_eq!(first.id, second.id);
        assert_eq!(second.coalesced_count, 1);
        assert_eq!(second.due_at, 100);
        assert_eq!(second.last_due_at, 200);
        assert_eq!(enqueue(&store, "task", "due:200", 200).coalesced_count, 1);
        assert_eq!(store.watermark("task").unwrap(), Some(200));
        assert!(store.cancel(&first.id, "user_cancelled", 300).unwrap());
        let reopened = Store::new(dir.path().join("local-runs.sqlite"));
        assert_eq!(reopened.watermark("task").unwrap(), Some(200));
        assert_eq!(
            enqueue(&reopened, "task", "due:200", 200).state,
            OccurrenceState::Cancelled
        );
        assert!(reopened.list_dispatchable().unwrap().is_empty());
    }

    #[test]
    fn busy_task_does_not_drop_another_or_block_queue_across_midnight() {
        let (_dir, store) = store();
        let first = enqueue(&store, "a", "day-one", 86_390);
        let second = enqueue(&store, "b", "day-one", 86_390);
        start(&store, &first);
        assert_eq!(store.list_dispatchable().unwrap()[0].id, second.id);
        let queued = enqueue(&store, "a", "day-two", 172_790);
        assert_ne!(queued.id, first.id);
        assert_eq!(store.list_dispatchable().unwrap().len(), 1);
        assert!(store
            .transition(
                &second.id,
                &[OccurrenceState::Queued],
                OccurrenceState::Preparing,
                None,
                86_500,
            )
            .unwrap());
        assert_eq!(store.get(&second.id).unwrap().unwrap().due_at, 86_390);
    }

    #[test]
    fn started_interruption_holds_later_occurrence_until_explicit_reconciliation() {
        let (_dir, store) = store();
        let first = enqueue(&store, "task", "one", 100);
        start(&store, &first);
        let second = enqueue(&store, "task", "two", 200);
        assert!(store.mark_interrupted(&first.id, "host_exit", 201).unwrap());
        assert!(store.list_dispatchable().unwrap().is_empty());
        assert!(!store
            .transition(
                &second.id,
                &[OccurrenceState::Queued],
                OccurrenceState::Preparing,
                None,
                202,
            )
            .unwrap());
        assert!(store.resolve_interruption(&first.id, 203).unwrap());
        assert_eq!(store.list_dispatchable().unwrap()[0].id, second.id);
    }

    #[test]
    fn confirmation_is_single_snapshot_and_does_not_occupy_started_slot() {
        let (_dir, store) = store();
        let occurrence = store
            .enqueue(EnqueueRequest {
                task_id: "task".into(),
                trigger_key: "one".into(),
                trigger_type: "scheduled".into(),
                due_at: 100,
                revision: "one".into(),
                payload: json!({}),
                requires_confirmation: true,
                now: 100,
            })
            .unwrap()
            .occurrence;
        assert!(store.list_dispatchable().unwrap().is_empty());
        assert!(!store.approve(&occurrence.id, "other", 101).unwrap());
        assert!(store.approve(&occurrence.id, "one", 101).unwrap());
        assert!(!store.approve(&occurrence.id, "one", 102).unwrap());
        assert_eq!(store.list_dispatchable().unwrap().len(), 1);
        assert_eq!(store.invalidate_task("task", Some("new"), 103).unwrap(), 1);
        assert!(store.list_dispatchable().unwrap().is_empty());
    }

    #[test]
    fn prepared_payload_is_exact_and_cancellation_fences_send() {
        let (_dir, store) = store();
        let occurrence = enqueue(&store, "task", "one", 100);
        start(&store, &occurrence);
        let request = operation(&occurrence.id, "op", "tenant:instance:task");
        let exact = request.payload.clone();
        let prepared = store.prepare_operation(request).unwrap();
        assert_eq!(prepared.payload, exact);
        assert_eq!(prepared.state, OperationState::Prepared);
        assert!(store.cancel(&occurrence.id, "stop", 101).unwrap());
        assert!(!store.begin_sending("op", "revision-one", 102).unwrap());
        assert_eq!(
            store.operation("op").unwrap().unwrap().state,
            OperationState::DefinitelyNotSent
        );
    }

    #[test]
    fn sending_after_crash_is_unresolved_across_tasks_and_preserves_receipt_resolution() {
        let (dir, store) = store();
        let first = enqueue(&store, "a", "one", 100);
        start(&store, &first);
        store
            .prepare_operation(operation(&first.id, "op", "object"))
            .unwrap();
        assert!(store.begin_sending("op", "revision-one", 101).unwrap());
        assert!(!store.begin_sending("op", "revision-one", 102).unwrap());
        let reopened = Store::new(dir.path().join("local-runs.sqlite"));
        assert_eq!(
            reopened.operation("op").unwrap().unwrap().state,
            OperationState::Sending
        );
        assert!(reopened.mark_interrupted(&first.id, "crash", 103).unwrap());
        assert_eq!(
            reopened.operation("op").unwrap().unwrap().state,
            OperationState::Unknown
        );
        assert!(!reopened.resolve_interruption(&first.id, 104).unwrap());
        let second = enqueue(&reopened, "b", "two", 200);
        start(&reopened, &second);
        assert!(reopened
            .prepare_operation(operation(&second.id, "another", "object"))
            .unwrap_err()
            .contains("RECONCILIATION_REQUIRED"));
        assert!(reopened
            .record_operation_result(
                "op",
                OperationState::Accepted,
                Some(&json!({"comment_id": "receipt"})),
                201,
            )
            .unwrap());
        assert!(reopened.resolve_interruption(&first.id, 202).unwrap());
        assert_eq!(
            reopened.operation("op").unwrap().unwrap().receipt,
            Some(json!({"comment_id": "receipt"}))
        );
        assert!(!reopened.begin_sending("op", "revision-one", 203).unwrap());
    }

    #[test]
    fn operation_id_cannot_change_target_or_content_and_manual_run_does_not_advance_watermark() {
        let (_dir, store) = store();
        let first = enqueue(&store, "a", "due:100", 100);
        start(&store, &first);
        store
            .prepare_operation(operation(&first.id, "op", "object"))
            .unwrap();
        let mut changed = operation(&first.id, "op", "object");
        changed.payload = json!({"comment": "different"});
        assert!(store
            .prepare_operation(changed)
            .unwrap_err()
            .contains("CONTENT_CONFLICT"));
        let observed = store
            .enqueue(EnqueueRequest {
                task_id: "a".into(),
                trigger_key: "manual-click".into(),
                trigger_type: "manual".into(),
                due_at: 999,
                revision: "revision-one".into(),
                payload: json!({}),
                requires_confirmation: false,
                now: 999,
            })
            .unwrap();
        assert_eq!(observed.occurrence.id, first.id);
        assert_eq!(store.watermark("a").unwrap(), Some(100));
    }

    #[test]
    fn invalidation_closes_write_admission_before_settings_are_published() {
        let (_dir, store) = store();
        let first = enqueue(&store, "task", "one", 100);
        start(&store, &first);
        store
            .prepare_operation(operation(&first.id, "op", "object"))
            .unwrap();
        assert_eq!(store.invalidate_task("task", None, 101).unwrap(), 1);
        assert!(!store.begin_sending("op", "revision-one", 102).unwrap());
        assert_eq!(
            store.get(&first.id).unwrap().unwrap().state,
            OccurrenceState::Invalidated
        );
        assert!(
            store
                .get(&first.id)
                .unwrap()
                .unwrap()
                .reconciliation_required
        );
    }

    #[test]
    fn two_connections_cannot_start_two_occurrences_or_admit_the_same_event_twice() {
        let (dir, store) = store();
        let other = Store::new(dir.path().join("local-runs.sqlite"));
        let first = enqueue(&store, "task", "one", 100);
        assert_eq!(enqueue(&other, "task", "one", 100).id, first.id);
        start(&store, &first);
        let second = enqueue(&other, "task", "two", 200);
        assert!(!other
            .transition(
                &second.id,
                &[OccurrenceState::Queued],
                OccurrenceState::Preparing,
                None,
                201,
            )
            .unwrap());
    }

    #[test]
    fn terminal_run_with_unknown_send_is_discoverable_until_receipt_reconciliation() {
        let (_dir, store) = store();
        let first = enqueue(&store, "task", "one", 100);
        start(&store, &first);
        store
            .prepare_operation(operation(&first.id, "op", "object"))
            .unwrap();
        assert!(store.begin_sending("op", "revision-one", 101).unwrap());
        assert!(store
            .transition(
                &first.id,
                &[OccurrenceState::Running],
                OccurrenceState::Completed,
                None,
                102,
            )
            .unwrap());
        assert_eq!(store.list_unfinished().unwrap()[0].id, first.id);
        assert!(
            store
                .get(&first.id)
                .unwrap()
                .unwrap()
                .reconciliation_required
        );
        assert!(!store
            .transition(
                &first.id,
                &[OccurrenceState::Queued],
                OccurrenceState::Preparing,
                None,
                103,
            )
            .unwrap());
        assert!(store
            .transition(
                &first.id,
                &[OccurrenceState::Completed],
                OccurrenceState::Running,
                None,
                103,
            )
            .is_err());
    }

    #[test]
    fn competing_connections_admit_a_due_event_once() {
        use std::sync::{Arc, Barrier};
        let (_dir, store) = store();
        // Bootstrap independently of the contention under test.
        store.open().unwrap();
        let barrier = Arc::new(Barrier::new(2));
        let mut workers = Vec::new();
        for _ in 0..2 {
            let store = store.clone();
            let barrier = barrier.clone();
            workers.push(std::thread::spawn(move || {
                barrier.wait();
                store
                    .enqueue(EnqueueRequest {
                        task_id: "task".into(),
                        trigger_key: "same-due".into(),
                        trigger_type: "scheduled".into(),
                        due_at: 100,
                        revision: "one".into(),
                        payload: json!({}),
                        requires_confirmation: false,
                        now: 100,
                    })
                    .unwrap()
            }));
        }
        let outcomes: Vec<_> = workers
            .into_iter()
            .map(|worker| worker.join().unwrap())
            .collect();
        assert_eq!(outcomes.iter().filter(|outcome| outcome.created).count(), 1);
        assert_eq!(outcomes[0].occurrence.id, outcomes[1].occurrence.id);
        assert_eq!(store.list_waiting().unwrap().len(), 1);
    }

    #[test]
    fn cancellation_and_send_admission_are_serialized_across_connections() {
        use std::sync::{Arc, Barrier};
        let (_dir, store) = store();
        let first = enqueue(&store, "task", "one", 100);
        start(&store, &first);
        store
            .prepare_operation(operation(&first.id, "op", "object"))
            .unwrap();
        let barrier = Arc::new(Barrier::new(2));
        let sender = {
            let store = store.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                store.begin_sending("op", "revision-one", 101).unwrap()
            })
        };
        let canceler = {
            let store = store.clone();
            let barrier = barrier.clone();
            let id = first.id.clone();
            std::thread::spawn(move || {
                barrier.wait();
                store.cancel(&id, "stop", 101).unwrap()
            })
        };
        let send_was_admitted = sender.join().unwrap();
        assert!(canceler.join().unwrap());
        let state = store.operation("op").unwrap().unwrap().state;
        assert_eq!(
            state,
            if send_was_admitted {
                OperationState::Unknown
            } else {
                OperationState::DefinitelyNotSent
            }
        );
        assert!(!store.begin_sending("op", "revision-one", 102).unwrap());
    }

    #[test]
    fn fresh_precondition_failure_releases_only_the_prepared_object() {
        let (_dir, store) = store();
        let first = enqueue(&store, "task", "one", 100);
        start(&store, &first);
        store
            .prepare_operation(operation(&first.id, "op", "object"))
            .unwrap();
        assert!(store
            .prepare_operation(operation(&first.id, "competing", "object"))
            .unwrap_err()
            .contains("OBJECT_BUSY"));
        assert!(store
            .abandon_operation("op", Some(&json!({"reason": "node_changed"})), 101)
            .unwrap());
        assert!(!store.begin_sending("op", "revision-one", 102).unwrap());
        assert_eq!(
            store.get(&first.id).unwrap().unwrap().state,
            OccurrenceState::Running
        );
        store
            .prepare_operation(operation(&first.id, "new-authorization", "object"))
            .unwrap();
        assert!(store
            .begin_sending("new-authorization", "revision-one", 103)
            .unwrap());
        assert!(!store
            .abandon_operation("new-authorization", None, 104)
            .unwrap());
    }

    #[test]
    fn terminal_outcome_survives_reopen_until_publication_is_acknowledged() {
        let (_dir, store) = store();
        let run = enqueue(&store, "task", "outcome-event", 100);
        start(&store, &run);
        let outcome = json!({
            "executionStatus":"completed","businessStatus":"partial",
            "summary":"Fixture completed; report requires attention.",
            "receipts":["operation-fixture"]
        });
        assert!(store
            .finish_with_outcome(
                &run.id,
                &[OccurrenceState::Running],
                OccurrenceState::Completed,
                None,
                &outcome,
                101,
            )
            .unwrap());
        // Simulate process exit after the terminal commit, before publication.
        let reopened = Store::new(store.path.clone());
        assert_eq!(
            reopened.get(&run.id).unwrap().unwrap().state,
            OccurrenceState::Completed
        );
        assert_eq!(
            reopened.pending_outcomes().unwrap(),
            vec![(run.id.clone(), outcome.clone())]
        );
        assert!(!reopened
            .finish_with_outcome(
                &run.id,
                &[OccurrenceState::Running],
                OccurrenceState::Completed,
                None,
                &outcome,
                102,
            )
            .unwrap());
        assert_eq!(reopened.pending_outcomes().unwrap().len(), 1);
        assert!(reopened.mark_outcome_published(&run.id, 103).unwrap());
        assert!(!reopened.mark_outcome_published(&run.id, 104).unwrap());
        assert_eq!(reopened.outcome(&run.id).unwrap(), Some(outcome.clone()));
        reopened.save_outcome(&run.id, &outcome, 105).unwrap();
        assert!(Store::new(store.path.clone())
            .pending_outcomes()
            .unwrap()
            .is_empty());
        assert!(reopened
            .save_outcome(&run.id, &json!({"summary":"different"}), 106)
            .unwrap_err()
            .contains("OUTCOME_CONTENT_CONFLICT"));
        assert!(reopened.pending_outcomes().unwrap().is_empty());
    }

    #[test]
    fn outcome_conflict_rolls_back_terminal_transition_and_send_fence() {
        let (_dir, store) = store();
        let run = enqueue(&store, "task", "conflict-event", 100);
        start(&store, &run);
        store
            .prepare_operation(operation(&run.id, "pending-send", "object"))
            .unwrap();
        assert!(store
            .begin_sending("pending-send", "revision-one", 101)
            .unwrap());
        let outcome = json!({"summary":"original fixture"});
        store.save_outcome(&run.id, &outcome, 102).unwrap();
        assert!(store
            .finish_with_outcome(
                &run.id,
                &[OccurrenceState::Running],
                OccurrenceState::Completed,
                None,
                &json!({"summary":"conflicting fixture"}),
                103,
            )
            .unwrap_err()
            .contains("OUTCOME_CONTENT_CONFLICT"));
        assert_eq!(
            store.get(&run.id).unwrap().unwrap().state,
            OccurrenceState::Running
        );
        assert_eq!(
            store.operation("pending-send").unwrap().unwrap().state,
            OperationState::Sending
        );
        assert!(store
            .finish_with_outcome(
                &run.id,
                &[OccurrenceState::Running],
                OccurrenceState::Completed,
                None,
                &outcome,
                104,
            )
            .unwrap());
        let terminal = store.get(&run.id).unwrap().unwrap();
        assert_eq!(terminal.state, OccurrenceState::Completed);
        assert!(terminal.reconciliation_required);
        assert_eq!(
            store.operation("pending-send").unwrap().unwrap().state,
            OperationState::Unknown
        );
        assert_eq!(store.pending_outcomes().unwrap(), vec![(run.id, outcome)]);
    }

    #[test]
    fn outcome_migration_preserves_existing_occurrences_and_rejects_future_schema() {
        let (_dir, store) = store();
        let run = enqueue(&store, "task", "migration-event", 100);
        {
            let conn = store.open().unwrap();
            // Recreate the immediately preceding sidecar schema.
            conn.execute_batch("DROP TABLE run_outcomes; PRAGMA user_version=1;")
                .unwrap();
        }
        let reopened = Store::new(store.path.clone());
        assert_eq!(
            reopened.get(&run.id).unwrap().unwrap().trigger_key,
            "migration-event"
        );
        reopened
            .save_outcome(&run.id, &json!({"summary":"retained fixture"}), 101)
            .unwrap();
        assert_eq!(reopened.pending_outcomes().unwrap().len(), 1);
        let conn = reopened.open().unwrap();
        let version: u32 = conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, 2);
        conn.execute_batch("PRAGMA user_version=3;").unwrap();
        assert!(reopened
            .get(&run.id)
            .unwrap_err()
            .contains("STORE_VERSION_UNSUPPORTED"));
    }

    #[test]
    fn unsuccessful_finish_never_creates_an_outcome_or_resurrects_a_run() {
        let (_dir, store) = store();
        let run = enqueue(&store, "task", "cas-event", 100);
        start(&store, &run);
        let outcome = json!({"summary":"fixture"});
        assert!(!store
            .finish_with_outcome(
                &run.id,
                &[OccurrenceState::Queued],
                OccurrenceState::Failed,
                None,
                &outcome,
                101,
            )
            .unwrap());
        assert!(store.pending_outcomes().unwrap().is_empty());
        assert!(store
            .finish_with_outcome(
                &run.id,
                &[OccurrenceState::Running],
                OccurrenceState::Running,
                None,
                &outcome,
                101,
            )
            .unwrap_err()
            .contains("OUTCOME_REQUIRES_TERMINAL_STATE"));
        assert!(store.save_outcome("missing-run", &outcome, 101).is_err());
        assert_eq!(
            store.get(&run.id).unwrap().unwrap().state,
            OccurrenceState::Running
        );
        assert!(!store.mark_outcome_published("missing-run", 102).unwrap());
    }

    #[test]
    fn accepted_readback_only_enriches_evidence_and_preserves_request_and_response() {
        let (_dir, store) = store();
        let run = enqueue(&store, "task", "evidence-event", 100);
        start(&store, &run);
        let prepared = store
            .prepare_operation(operation(&run.id, "accepted", "object"))
            .unwrap();
        assert!(store
            .begin_sending("accepted", "revision-one", 101)
            .unwrap());
        let receipt = json!({"service_accepted":true,"response":{"comment_id":"comment"},
            "target_verified":false,"other_evidence":"preserved"});
        store
            .record_operation_result("accepted", OperationState::Accepted, Some(&receipt), 102)
            .unwrap();
        let readback = json!({"id":"comment","commentator":"pinned","content":"fixture"});
        assert!(store
            .attach_accepted_evidence("accepted", &readback, 103)
            .unwrap());
        let enriched = store.operation("accepted").unwrap().unwrap();
        assert_eq!(enriched.state, OperationState::Accepted);
        assert_eq!(enriched.payload, prepared.payload);
        assert_eq!(enriched.payload_digest, prepared.payload_digest);
        let evidence = enriched.receipt.unwrap();
        assert_eq!(evidence["target_verified"], true);
        assert_eq!(evidence["readback"], readback);
        assert_eq!(evidence["response"], receipt["response"]);
        assert_eq!(evidence["service_accepted"], true);
        assert_eq!(evidence["other_evidence"], "preserved");
        assert!(!store
            .begin_sending("accepted", "revision-one", 104)
            .unwrap());
        assert!(!store
            .attach_accepted_evidence("accepted", &json!({"id":"replacement"}), 104)
            .unwrap());
        assert_eq!(
            store
                .operation("accepted")
                .unwrap()
                .unwrap()
                .receipt
                .unwrap(),
            evidence
        );
        store
            .prepare_operation(operation(&run.id, "unknown", "another-object"))
            .unwrap();
        store.begin_sending("unknown", "revision-one", 105).unwrap();
        store
            .record_operation_result("unknown", OperationState::Unknown, None, 106)
            .unwrap();
        assert!(!store
            .attach_accepted_evidence("unknown", &readback, 107)
            .unwrap());
        assert_eq!(
            store.operation("unknown").unwrap().unwrap().state,
            OperationState::Unknown
        );
    }
}
