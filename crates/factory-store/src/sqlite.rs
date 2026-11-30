//! Durable SQLite store (Milestone 2): the transactional append log plus the
//! task projection, leases, plans, runs, escalations, and stop IPC, per
//! docs/specs/12A. Same record semantics as `MemoryLog`: dedup at insert,
//! projection update in the SAME transaction, rejected transition stores
//! nothing.

use std::fmt;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};

use chrono::{DateTime, TimeDelta, Utc};
use rusqlite::{params, Connection, ErrorCode, OptionalExtension};
use serde::de::DeserializeOwned;
use serde::Serialize;

use factory_core::budget::Usage;
use factory_core::event::{Recorded, TaskEvent};
use factory_core::state::{apply, Task, TaskState};
use factory_core::tier::RiskTier;

use crate::StoreError;
use crate::DDL_TASK_EVENTS;

/// Task projection + lease row. `pr_updates` backs the budget counter
/// (`add_pr_update`); `tier` is set at `PlanGenerated` (a reviewer raise or a
/// human `set_tier` overwrite it later). The `task_events` DDL is stored
/// verbatim — `DDL_TASK_EVENTS` is the append-only contract.
const DDL_TASKS: &str = "
CREATE TABLE IF NOT EXISTS tasks (
    id               INTEGER PRIMARY KEY,
    prompt           TEXT    NOT NULL,
    repo             TEXT    NOT NULL,
    state            TEXT    NOT NULL,
    asked_from       TEXT,
    pre_escalation   TEXT,
    pre_takeover     TEXT,
    review_round     INTEGER NOT NULL DEFAULT 0,
    tier             TEXT,
    lease_owner      TEXT,
    lease_expires_at TEXT,
    pr_number        INTEGER,
    pr_url           TEXT,
    pr_updates       INTEGER NOT NULL DEFAULT 0,
    created_at       TEXT    NOT NULL
);";

const DDL_PLAN_VERSIONS: &str = "
CREATE TABLE IF NOT EXISTS plan_versions (
    id                  INTEGER PRIMARY KEY,
    task_id             INTEGER NOT NULL,
    hash                TEXT    NOT NULL,
    body                TEXT    NOT NULL,
    tier                TEXT    NOT NULL,
    scope_paths         TEXT    NOT NULL,
    acceptance_criteria TEXT    NOT NULL,
    created_at          TEXT    NOT NULL
);";

const DDL_APPROVALS: &str = "
CREATE TABLE IF NOT EXISTS approvals (
    plan_version_id INTEGER PRIMARY KEY,
    task_id         INTEGER NOT NULL,
    actor           TEXT    NOT NULL,
    at              TEXT    NOT NULL
);";

const DDL_AGENT_RUNS: &str = "
CREATE TABLE IF NOT EXISTS agent_runs (
    run_id       TEXT    PRIMARY KEY,
    task_id      INTEGER NOT NULL,
    attempt      INTEGER NOT NULL,
    role         TEXT    NOT NULL,
    status       TEXT    NOT NULL,
    detail       TEXT,
    trace_path   TEXT,
    tokens       INTEGER,
    tool_calls   INTEGER,
    started_at   TEXT    NOT NULL,
    finished_at  TEXT
);";

const DDL_ESCALATIONS: &str = "
CREATE TABLE IF NOT EXISTS escalations (
    id       INTEGER PRIMARY KEY,
    task_id  INTEGER NOT NULL,
    reason   TEXT    NOT NULL,
    summary  TEXT    NOT NULL,
    at       TEXT    NOT NULL
);";

const DDL_DAEMON_CONTROL: &str = "
CREATE TABLE IF NOT EXISTS daemon_control (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);";

/// Terminal projection states (`TaskState::is_terminal`): excluded from
/// `open_tasks`.
const TERMINAL_NAMES: [TaskState; 3] =
    [TaskState::Merged, TaskState::Cancelled, TaskState::Rejected];

/// Persisted run status names (the `agent_runs.status` domain).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunStatusName {
    Running,
    Completed,
    Interrupted,
    Failed,
}

impl RunStatusName {
    pub fn as_str(self) -> &'static str {
        match self {
            RunStatusName::Running => "running",
            RunStatusName::Completed => "completed",
            RunStatusName::Interrupted => "interrupted",
            RunStatusName::Failed => "failed",
        }
    }
}

/// One `plan_versions` row. `tier` is the serde name of `RiskTier` as stored
/// (parsed back on read).
#[derive(Debug, Clone)]
pub struct PlanRow {
    pub id: u64,
    pub hash: String,
    pub body: String,
    pub tier: String,
    pub scope_paths: Vec<String>,
}

/// One `tasks` row for `factory status`.
#[derive(Debug, Clone)]
pub struct TaskRow {
    pub id: u64,
    pub repo: String,
    pub state: TaskState,
    pub pr_url: Option<String>,
    pub tier: Option<String>,
    pub lease_owner: Option<String>,
    pub lease_expires_at: Option<String>,
}

/// One `agent_runs` row (`status` is the raw stored name).
#[derive(Debug, Clone)]
pub struct RunRow {
    pub run_id: String,
    pub task_id: u64,
    pub attempt: u64,
    pub role: String,
    pub status: String,
    pub detail: Option<String>,
    pub trace_path: Option<String>,
    pub tokens: Option<i64>,
    pub tool_calls: Option<i64>,
    pub started_at: String,
    pub finished_at: Option<String>,
}

/// Durable store over one SQLite connection. `Clone` shares the same DB:
/// the connection lives behind `Arc<Mutex<..>>` because rusqlite
/// `Connection` is `!Sync` (heartbeat threads and the daemon clone this
/// handle, 12A §4). WAL + `busy_timeout` keep concurrent readers and the
/// occasional cross-process CLI writer livelock-free.
#[derive(Clone)]
pub struct Store {
    conn: Arc<Mutex<Connection>>,
}

impl fmt::Debug for Store {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Store").finish_non_exhaustive()
    }
}

impl Store {
    /// Open (create if missing), enable WAL, and apply the schema
    /// idempotently (`CREATE TABLE IF NOT EXISTS` everywhere).
    pub fn open(path: &Path) -> Result<Self, StoreError> {
        let conn = Connection::open(path)?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=NORMAL;
             PRAGMA busy_timeout=5000;",
        )?;
        conn.execute_batch(&format!(
            "{DDL_TASKS}{DDL_TASK_EVENTS}{DDL_PLAN_VERSIONS}{DDL_APPROVALS}{DDL_AGENT_RUNS}{DDL_ESCALATIONS}{DDL_DAEMON_CONTROL}"
        ))?;
        Ok(Store {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    fn conn(&self) -> Result<MutexGuard<'_, Connection>, StoreError> {
        self.conn
            .lock()
            .map_err(|e| StoreError::Sql(format!("store mutex poisoned: {e}")))
    }

    /// Genesis: tasks row at `Received` + the seed `TaskCreated` event in one
    /// transaction, dedup `task:{id}:created` (same key `MemoryLog::new` seeds).
    pub fn create_task(&self, prompt: &str, repo: &str) -> Result<u64, StoreError> {
        let mut conn = self.conn()?;
        let tx = conn.transaction()?;
        let now = Utc::now().to_rfc3339();
        tx.execute(
            "INSERT INTO tasks (prompt, repo, state, created_at) VALUES (?1, ?2, ?3, ?4)",
            params![prompt, repo, enc(&TaskState::Received)?, now],
        )?;
        let id = tx.last_insert_rowid().max(0) as u64;
        tx.execute(
            "INSERT INTO task_events (task_id, dedup_key, at, event) VALUES (?1, ?2, ?3, ?4)",
            params![
                id as i64,
                format!("task:{id}:created"),
                now,
                serde_json::to_string(&TaskEvent::TaskCreated {
                    prompt: prompt.to_string(),
                    repo: repo.to_string(),
                })?,
            ],
        )?;
        tx.commit()?;
        Ok(id)
    }

    /// The transactional core: UNIQUE dedup insert first (collision ⇒
    /// `Ok(false)`, nothing written, projection untouched), then
    /// `state::apply` — a `Transition` error rolls the event back too —
    /// then the projection `UPDATE` (sets `tier` on `PlanGenerated`,
    /// `pr_number` on `PrCreated`). `TaskCreated` after genesis is
    /// appended as a state no-op, exactly like `MemoryLog::record`.
    pub fn record(
        &self,
        task_id: u64,
        event: &TaskEvent,
        dedup_key: &str,
    ) -> Result<bool, StoreError> {
        let mut conn = self.conn()?;
        let tx = conn.transaction()?;
        let appended = record_in(&tx, task_id, event, dedup_key)?;
        tx.commit()?;
        Ok(appended)
    }

    /// The whole log for a task, oldest first (`seq` = AUTOINCREMENT).
    pub fn replay(&self, task_id: u64) -> Result<Vec<Recorded>, StoreError> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT seq, task_id, dedup_key, at, event FROM task_events \
             WHERE task_id = ?1 ORDER BY seq",
        )?;
        let rows = stmt
            .query_map(params![task_id as i64], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        let mut out = Vec::with_capacity(rows.len());
        for (seq, dedup_key, at, event) in rows {
            out.push(Recorded {
                seq,
                task_id,
                dedup_key,
                at: parse_ts(&at)?,
                event: serde_json::from_str(&event)?,
            });
        }
        Ok(out)
    }

    /// The stored projection (`tasks` row), not the replay.
    pub fn project(&self, task_id: u64) -> Result<Task, StoreError> {
        let conn = self.conn()?;
        load_task(&conn, task_id)
    }

    /// Replay == stored projection: the integrity check `status` surfaces.
    pub fn verify_projection(&self, task_id: u64) -> Result<bool, StoreError> {
        let replayed = self
            .replay(task_id)?
            .into_iter()
            .try_fold(Task::new(), |task, rec| {
                match rec.event {
                    // Genesis and its after-genesis restatements are no-ops.
                    TaskEvent::TaskCreated { .. } => Ok(task),
                    ev => apply(&task, &ev).map_err(StoreError::from),
                }
            })?;
        Ok(replayed == self.project(task_id)?)
    }

    pub fn set_pr_url(&self, task_id: u64, url: &str) -> Result<(), StoreError> {
        let conn = self.conn()?;
        conn.execute(
            "UPDATE tasks SET pr_url = ?2 WHERE id = ?1",
            params![task_id as i64, url],
        )?;
        Ok(())
    }

    pub fn set_tier(&self, task_id: u64, tier: RiskTier) -> Result<(), StoreError> {
        let conn = self.conn()?;
        conn.execute(
            "UPDATE tasks SET tier = ?2 WHERE id = ?1",
            params![task_id as i64, enc(&tier)?],
        )?;
        Ok(())
    }

    /// Tasks the daemon may still act on: every non-terminal state.
    pub fn open_tasks(&self) -> Result<Vec<u64>, StoreError> {
        let conn = self.conn()?;
        let names: Vec<String> = TERMINAL_NAMES.iter().map(enc).collect::<Result<_, _>>()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT id FROM tasks WHERE state NOT IN ('{}') ORDER BY id",
            names.join("','")
        ))?;
        let ids = stmt
            .query_map(params![], |row| row.get::<_, i64>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(ids.into_iter().map(|id| id.max(0) as u64).collect())
    }

    /// Every task for `factory status`.
    pub fn all_tasks(&self) -> Result<Vec<TaskRow>, StoreError> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT id, repo, state, pr_url, tier, lease_owner, lease_expires_at \
             FROM tasks ORDER BY id",
        )?;
        let rows = stmt
            .query_map(params![], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, Option<String>>(6)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        rows.into_iter()
            .map(
                |(id, repo, state, pr_url, tier, lease_owner, lease_expires_at)| {
                    Ok(TaskRow {
                        id: id.max(0) as u64,
                        repo,
                        state: dec(&state)?,
                        pr_url,
                        tier,
                        lease_owner,
                        lease_expires_at,
                    })
                },
            )
            .collect()
    }

    /// Execution lease, one statement (12A §5): steal a free or expired
    /// lease, or refresh this owner's own unexpired one. `ttl_secs` may be
    /// negative to plant an already-expired lease (tests/recovery).
    pub fn claim(&self, task_id: u64, owner: &str, ttl_secs: i64) -> Result<bool, StoreError> {
        let conn = self.conn()?;
        let expiry = expiry_ts(ttl_secs)?;
        let changed = conn.execute(
            "UPDATE tasks SET lease_owner = ?1, lease_expires_at = ?2 \
             WHERE id = ?3 \
               AND (lease_owner IS NULL OR lease_expires_at < ?4 OR lease_owner = ?1)",
            params![owner, expiry, task_id as i64, Utc::now().to_rfc3339()],
        )?;
        Ok(changed == 1)
    }

    /// Extend this owner's lease; a lost lease is a no-op — the next
    /// `claim` re-wins it (12A §4 heartbeat note).
    pub fn heartbeat(&self, task_id: u64, owner: &str, ttl_secs: i64) -> Result<(), StoreError> {
        let conn = self.conn()?;
        let expiry = expiry_ts(ttl_secs)?;
        conn.execute(
            "UPDATE tasks SET lease_expires_at = ?2 WHERE id = ?1 AND lease_owner = ?3",
            params![task_id as i64, expiry, owner],
        )?;
        Ok(())
    }

    /// Drop the lease, own holder only (never steal-release).
    pub fn release(&self, task_id: u64, owner: &str) -> Result<(), StoreError> {
        let conn = self.conn()?;
        conn.execute(
            "UPDATE tasks SET lease_owner = NULL, lease_expires_at = NULL \
             WHERE id = ?1 AND lease_owner = ?2",
            params![task_id as i64, owner],
        )?;
        Ok(())
    }

    /// Store a plan version (tier/scope/acceptance beside the events, never
    /// only on the branch); returns its id for `PlanGenerated`/`PlanApproved`.
    pub fn insert_plan_version(
        &self,
        task_id: u64,
        hash: &str,
        body: &str,
        tier: RiskTier,
        scope_paths: &[String],
        acceptance: &[String],
    ) -> Result<u64, StoreError> {
        let conn = self.conn()?;
        conn.execute(
            "INSERT INTO plan_versions \
             (task_id, hash, body, tier, scope_paths, acceptance_criteria, created_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                task_id as i64,
                hash,
                body,
                enc(&tier)?,
                serde_json::to_string(scope_paths)?,
                serde_json::to_string(acceptance)?,
                Utc::now().to_rfc3339(),
            ],
        )?;
        Ok(conn.last_insert_rowid().max(0) as u64)
    }

    pub fn latest_plan_version(&self, task_id: u64) -> Result<Option<PlanRow>, StoreError> {
        let conn = self.conn()?;
        latest_plan(&conn, task_id, false)
    }

    /// The plan awaiting a human: the task's newest `plan_versions` row,
    /// present only while that newest row has no `approvals` row. Once the
    /// newest is approved nothing is pending — a stale older version
    /// (superseded, e.g., by scope drift) is not pending work.
    pub fn latest_unapproved_plan(&self, task_id: u64) -> Result<Option<PlanRow>, StoreError> {
        let conn = self.conn()?;
        latest_plan(&conn, task_id, true)
    }

    /// Bind the latest unapproved plan version: approvals row +
    /// `PlanApproved` event (dedup `plan_approved:{task}:{version}`) in ONE
    /// transaction; `false` if nothing pending (or already approved — the
    /// dedup rolls the approvals insert back).
    pub fn approve_plan(&self, task_id: u64, actor: &str) -> Result<bool, StoreError> {
        let mut conn = self.conn()?;
        let tx = conn.transaction()?;
        let pending = latest_plan(&tx, task_id, true)?;
        let Some(plan) = pending else {
            return Ok(false); // tx drop rolls back the (empty) read
        };
        tx.execute(
            "INSERT INTO approvals (plan_version_id, task_id, actor, at) VALUES (?1, ?2, ?3, ?4)",
            params![
                plan.id as i64,
                task_id as i64,
                actor,
                Utc::now().to_rfc3339()
            ],
        )?;
        let approved = record_in(
            &tx,
            task_id,
            &TaskEvent::PlanApproved {
                plan_version_id: plan.id,
                actor: actor.to_string(),
            },
            &format!("plan_approved:{task_id}:{}", plan.id),
        )?;
        if !approved {
            // dedup collision: drop the tx uncommitted, approvals row undone
            return Ok(false);
        }
        tx.commit()?;
        Ok(true)
    }

    /// Open the run row BEFORE launching the container (12A §7).
    pub fn start_run(
        &self,
        task_id: u64,
        run_id: &str,
        attempt: u64,
        role: &str,
    ) -> Result<(), StoreError> {
        let conn = self.conn()?;
        conn.execute(
            "INSERT INTO agent_runs (run_id, task_id, attempt, role, status, started_at) \
             VALUES (?1, ?2, ?3, ?4, 'running', ?5)",
            params![
                run_id,
                task_id as i64,
                attempt as i64,
                role,
                Utc::now().to_rfc3339()
            ],
        )?;
        Ok(())
    }

    /// Close a run row with its outcome; `detail` carries the
    /// InterruptReason/FailureKind JSON when set.
    #[allow(clippy::too_many_arguments)]
    pub fn finish_run(
        &self,
        run_id: &str,
        status: RunStatusName,
        detail: Option<&str>,
        trace_path: Option<&str>,
        tokens: Option<i64>,
        tool_calls: Option<i64>,
    ) -> Result<(), StoreError> {
        let conn = self.conn()?;
        conn.execute(
            "UPDATE agent_runs SET status = ?2, detail = ?3, trace_path = ?4, tokens = ?5, \
             tool_calls = ?6, finished_at = ?7 WHERE run_id = ?1",
            params![
                run_id,
                status.as_str(),
                detail,
                trace_path,
                tokens,
                tool_calls,
                Utc::now().to_rfc3339(),
            ],
        )?;
        Ok(())
    }

    /// Runs still `running` — the orphans a restart must mark interrupted.
    pub fn unfinished_runs(&self, task_id: u64) -> Result<Vec<RunRow>, StoreError> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT run_id, task_id, attempt, role, status, detail, trace_path, tokens, \
             tool_calls, started_at, finished_at \
             FROM agent_runs WHERE task_id = ?1 AND status = 'running' ORDER BY started_at, run_id",
        )?;
        let rows = stmt
            .query_map(params![task_id as i64], map_run_row)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// `count(*)+1` over this task+role: attempts are identity across a
    /// restart — the Nth attempt runs as `factory-task{id}-{role}-{N}`.
    pub fn next_attempt(&self, task_id: u64, role: &str) -> Result<u64, StoreError> {
        let conn = self.conn()?;
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM agent_runs WHERE task_id = ?1 AND role = ?2",
            params![task_id as i64, role],
            |row| row.get(0),
        )?;
        Ok(n.max(0) as u64 + 1)
    }

    /// Budget ledger: run sums + task counters (`ci_reruns`/`dollars_cents`
    /// are M3 concerns, not persisted in M2).
    pub fn usage(&self, task_id: u64) -> Result<Usage, StoreError> {
        let conn = self.conn()?;
        let (tokens, tool_calls): (i64, i64) = conn.query_row(
            "SELECT COALESCE(SUM(tokens), 0), COALESCE(SUM(tool_calls), 0) \
             FROM agent_runs WHERE task_id = ?1",
            params![task_id as i64],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let invocations: i64 = conn.query_row(
            "SELECT COUNT(*) FROM agent_runs WHERE task_id = ?1",
            params![task_id as i64],
            |row| row.get(0),
        )?;
        let (pr_updates, review_round, created_at): (i64, i64, String) = conn
            .query_row(
                "SELECT pr_updates, review_round, created_at FROM tasks WHERE id = ?1",
                params![task_id as i64],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?
            .ok_or_else(|| StoreError::Sql(format!("no such task: {task_id}")))?;
        let created = parse_ts(&created_at)?;
        let wall = (Utc::now() - created).num_seconds().max(0) as u64;
        Ok(Usage {
            tokens: tokens.max(0) as u64,
            wall_clock_secs: wall,
            agent_invocations: invocations.max(0) as u64,
            tool_calls: tool_calls.max(0) as u64,
            ci_reruns: 0,
            pr_updates: pr_updates.max(0) as u64,
            review_rounds: review_round.max(0) as u32,
            dollars_cents: 0,
        })
    }

    /// Count one PR update (push to an open PR) against the budget.
    pub fn add_pr_update(&self, task_id: u64) -> Result<(), StoreError> {
        let conn = self.conn()?;
        conn.execute(
            "UPDATE tasks SET pr_updates = pr_updates + 1 WHERE id = ?1",
            params![task_id as i64],
        )?;
        Ok(())
    }

    /// Full escalation summary row (status display; PR-comment posting is M3).
    pub fn write_escalation(
        &self,
        task_id: u64,
        reason: &str,
        summary: &str,
    ) -> Result<(), StoreError> {
        let conn = self.conn()?;
        conn.execute(
            "INSERT INTO escalations (task_id, reason, summary, at) VALUES (?1, ?2, ?3, ?4)",
            params![task_id as i64, reason, summary, Utc::now().to_rfc3339()],
        )?;
        Ok(())
    }

    pub fn latest_escalation(&self, task_id: u64) -> Result<Option<String>, StoreError> {
        let conn = self.conn()?;
        let summary = conn
            .query_row(
                "SELECT summary FROM escalations WHERE task_id = ?1 ORDER BY id DESC LIMIT 1",
                params![task_id as i64],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        Ok(summary)
    }

    /// Stop IPC: CLI writes, daemon consumes (12A §9).
    pub fn request_stop(&self, force: bool) -> Result<(), StoreError> {
        let conn = self.conn()?;
        conn.execute(
            "INSERT OR REPLACE INTO daemon_control (key, value) VALUES ('stop', ?1)",
            params![if force { "force" } else { "graceful" }],
        )?;
        Ok(())
    }

    /// Read + delete in one transaction: the stop request is consumed once.
    pub fn take_stop(&self) -> Result<Option<bool>, StoreError> {
        let mut conn = self.conn()?;
        let tx = conn.transaction()?;
        let value = tx
            .query_row(
                "SELECT value FROM daemon_control WHERE key = 'stop'",
                params![],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        tx.execute("DELETE FROM daemon_control WHERE key = 'stop'", params![])?;
        tx.commit()?;
        Ok(value.map(|v| v == "force"))
    }
}

// ---- row helpers (take &Connection so they run inside a transaction, too) ----

fn load_task(conn: &Connection, task_id: u64) -> Result<Task, StoreError> {
    let raw = conn
        .query_row(
            "SELECT state, asked_from, pre_escalation, pre_takeover, review_round \
             FROM tasks WHERE id = ?1",
            params![task_id as i64],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, i64>(4)?,
                ))
            },
        )
        .optional()?
        .ok_or_else(|| StoreError::Sql(format!("no such task: {task_id}")))?;
    let (state, asked_from, pre_escalation, pre_takeover, review_round) = raw;
    Ok(Task {
        state: dec(&state)?,
        asked_from: asked_from.as_deref().map(dec).transpose()?,
        pre_escalation: pre_escalation.as_deref().map(dec).transpose()?,
        pre_takeover: pre_takeover.as_deref().map(dec).transpose()?,
        review_round: review_round.max(0) as u32,
    })
}

fn map_run_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<RunRow> {
    Ok(RunRow {
        run_id: row.get(0)?,
        task_id: row.get::<_, i64>(1)?.max(0) as u64,
        attempt: row.get::<_, i64>(2)?.max(0) as u64,
        role: row.get(3)?,
        status: row.get(4)?,
        detail: row.get(5)?,
        trace_path: row.get(6)?,
        tokens: row.get(7)?,
        tool_calls: row.get(8)?,
        started_at: row.get(9)?,
        finished_at: row.get(10)?,
    })
}

/// `record` body against an arbitrary connection/transaction handle.
/// Order is the contract: dedup UNIQUE insert first, projection read,
/// apply, projection update — all inside the caller's transaction, so a
/// collision or a rejected transition leaves the caller to roll back with
/// nothing written.
fn record_in(
    conn: &Connection,
    task_id: u64,
    event: &TaskEvent,
    dedup_key: &str,
) -> Result<bool, StoreError> {
    let inserted = conn.execute(
        "INSERT INTO task_events (task_id, dedup_key, at, event) VALUES (?1, ?2, ?3, ?4)",
        params![
            task_id as i64,
            dedup_key,
            Utc::now().to_rfc3339(),
            serde_json::to_string(event)?,
        ],
    );
    if let Err(e) = inserted {
        if matches!(
            &e,
            rusqlite::Error::SqliteFailure(fe, _) if fe.code == ErrorCode::ConstraintViolation
        ) {
            return Ok(false); // UNIQUE(dedup_key) collision, nothing stored
        }
        return Err(e.into());
    }
    let task = load_task(conn, task_id)?;
    // Genesis restatements append as state no-ops (MemoryLog semantics):
    // the flow re-recording TaskCreated with the real prompt is data, not
    // a transition.
    let next = match event {
        TaskEvent::TaskCreated { .. } => task,
        _ => apply(&task, event)?,
    };
    conn.execute(
        "UPDATE tasks SET state = ?1, asked_from = ?2, pre_escalation = ?3, \
         pre_takeover = ?4, review_round = ?5 WHERE id = ?6",
        params![
            enc(&next.state)?,
            next.asked_from.as_ref().map(enc).transpose()?,
            next.pre_escalation.as_ref().map(enc).transpose()?,
            next.pre_takeover.as_ref().map(enc).transpose()?,
            i64::from(next.review_round),
            task_id as i64,
        ],
    )?;
    match event {
        TaskEvent::PlanGenerated { tier, .. } => conn.execute(
            "UPDATE tasks SET tier = ?1 WHERE id = ?2",
            params![enc(tier)?, task_id as i64],
        )?,
        TaskEvent::PrCreated { pr_number, .. } => conn.execute(
            "UPDATE tasks SET pr_number = ?1 WHERE id = ?2",
            params![*pr_number as i64, task_id as i64],
        )?,
        _ => 0,
    };
    Ok(true)
}

/// Newest `plan_versions` row for a task; `unapproved_only` yields `None`
/// when that newest row already carries an `approvals` row.
fn latest_plan(
    conn: &Connection,
    task_id: u64,
    unapproved_only: bool,
) -> Result<Option<PlanRow>, StoreError> {
    let raw = conn
        .query_row(
            "SELECT p.id, p.hash, p.body, p.tier, p.scope_paths, \
             (SELECT COUNT(*) FROM approvals a WHERE a.plan_version_id = p.id) \
             FROM plan_versions p WHERE p.task_id = ?1 ORDER BY p.id DESC LIMIT 1",
            params![task_id as i64],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, i64>(5)?,
                ))
            },
        )
        .optional()?;
    let Some((id, hash, body, tier, scope_json, approvals)) = raw else {
        return Ok(None);
    };
    if unapproved_only && approvals > 0 {
        return Ok(None);
    }
    Ok(Some(PlanRow {
        id: id.max(0) as u64,
        hash,
        body,
        tier,
        scope_paths: serde_json::from_str(&scope_json)?,
    }))
}

/// Serde name of a unit enum variant (stored without JSON quotes).
fn enc<T: Serialize>(v: &T) -> Result<String, StoreError> {
    let s = serde_json::to_string(v)?;
    Ok(s.trim_matches('"').to_string())
}

/// Inverse of `enc` (re-quote for the enum's JSON representation).
fn dec<T: DeserializeOwned>(raw: &str) -> Result<T, StoreError> {
    serde_json::from_str(&format!("\"{raw}\""))
        .map_err(|e| StoreError::Sql(format!("cannot parse stored value {raw:?}: {e}")))
}

fn parse_ts(raw: &str) -> Result<DateTime<Utc>, StoreError> {
    DateTime::parse_from_rfc3339(raw)
        .map(|dt| dt.with_timezone(&Utc))
        .map_err(|e| StoreError::Sql(format!("bad timestamp {raw:?}: {e}")))
}

fn expiry_ts(ttl_secs: i64) -> Result<String, StoreError> {
    let ttl = TimeDelta::try_seconds(ttl_secs)
        .ok_or_else(|| StoreError::Sql(format!("lease ttl out of range: {ttl_secs}")))?;
    Ok((Utc::now() + ttl).to_rfc3339())
}

#[cfg(test)]
mod tests {
    use super::*;
    use factory_core::event::TaskEvent::*;
    use factory_core::state::TransitionError;
    use std::path::PathBuf;

    /// Throwaway db with a unique name; no state shared between tests.
    struct TempDb(PathBuf);

    impl TempDb {
        fn new(tag: &str) -> Self {
            use std::sync::atomic::{AtomicU64, Ordering};
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let path = std::env::temp_dir().join(format!(
                "factory-store-sqlite-test-{tag}-{}-{nanos}-{}.sqlite3",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_file(&path);
            TempDb(path)
        }
        fn open(&self) -> Store {
            Store::open(&self.0).expect("open store")
        }
    }

    impl Drop for TempDb {
        fn drop(&mut self) {
            for suffix in ["", "-wal", "-shm"] {
                let _ = std::fs::remove_file(format!("{}{suffix}", self.0.display()));
            }
        }
    }

    /// Received → AwaitingPlanApproval with plan v1 stored + recorded.
    fn plan_v1(store: &Store, id: u64) -> u64 {
        store
            .record(
                id,
                &PlanningStarted {
                    run_id: "plan-1".into(),
                },
                "m1:plan",
            )
            .unwrap();
        let v1 = store
            .insert_plan_version(
                id,
                "h1",
                "## Plan v1\n",
                RiskTier::Tier2,
                &["src/a.rs".into()],
                &["tests pass".into()],
            )
            .unwrap();
        store
            .record(
                id,
                &PlanGenerated {
                    plan_version_id: v1,
                    hash: "h1".into(),
                    tier: RiskTier::Tier2,
                },
                "plan_generated:1:1",
            )
            .unwrap();
        v1
    }

    #[test]
    fn record_commits_event_and_projection_together() {
        let db = TempDb::new("commit");
        let store = db.open();
        let id = store.create_task("fix the mod", "discordmod").unwrap();
        // Genesis seeded exactly once: dedup key task:{id}:created.
        assert_eq!(store.replay(id).unwrap().len(), 1);
        assert_eq!(store.project(id).unwrap().state, TaskState::Received);
        assert!(store
            .record(
                id,
                &PlanningStarted {
                    run_id: "p1".into()
                },
                "m1:plan"
            )
            .unwrap());
        // Event + projection moved together.
        assert_eq!(store.replay(id).unwrap().len(), 2);
        assert_eq!(store.project(id).unwrap().state, TaskState::Planning);
        assert!(store.verify_projection(id).unwrap());
    }

    #[test]
    fn task_created_after_genesis_is_a_state_noop() {
        let db = TempDb::new("genesis-noop");
        let store = db.open();
        let id = store.create_task("p", "r").unwrap();
        store
            .record(
                id,
                &PlanningStarted {
                    run_id: "p1".into(),
                },
                "m1:plan",
            )
            .unwrap();
        // The real-prompt restatement is data, not a transition: recorded,
        // state unchanged — same projection `MemoryLog` keeps.
        assert!(store
            .record(
                id,
                &TaskCreated {
                    prompt: "p".into(),
                    repo: "r".into()
                },
                "m1:create",
            )
            .unwrap());
        assert_eq!(store.project(id).unwrap().state, TaskState::Planning);
        assert_eq!(store.replay(id).unwrap().len(), 3);
        assert!(store.verify_projection(id).unwrap());
    }

    #[test]
    fn rejected_transition_stores_nothing() {
        let db = TempDb::new("rejected");
        let store = db.open();
        let id = store.create_task("p", "r").unwrap();
        let err = store
            .record(
                id,
                &PlanApproved {
                    plan_version_id: 1,
                    actor: "human".into(),
                },
                "approve:1",
            )
            .expect_err("illegal transition must Err");
        assert!(
            matches!(
                err,
                StoreError::Transition(TransitionError::Invalid(
                    TaskState::Received,
                    "PlanApproved"
                ))
            ),
            "{err}"
        );
        // The event was NOT written and the dedup key was NOT consumed.
        assert_eq!(store.replay(id).unwrap().len(), 1);
        assert_eq!(store.project(id).unwrap().state, TaskState::Received);
        store
            .record(
                id,
                &PlanningStarted {
                    run_id: "p1".into(),
                },
                "m1:plan",
            )
            .unwrap();
        store
            .record(
                id,
                &PlanGenerated {
                    plan_version_id: 1,
                    hash: "h1".into(),
                    tier: RiskTier::Tier2,
                },
                "m1:gen",
            )
            .unwrap();
        // Same key the rejection left behind now appends for real.
        assert!(store
            .record(
                id,
                &PlanApproved {
                    plan_version_id: 1,
                    actor: "human".into()
                },
                "approve:1"
            )
            .unwrap());
        assert_eq!(store.project(id).unwrap().state, TaskState::Approved);
    }

    #[test]
    fn dedup_key_collision_returns_false_writes_nothing() {
        let db = TempDb::new("dedup");
        let store = db.open();
        let id = store.create_task("p", "r").unwrap();
        let ev = PlanningStarted {
            run_id: "p1".into(),
        };
        assert!(store.record(id, &ev, "m1:plan").unwrap());
        // Redelivered observation: dropped at insert.
        assert!(!store.record(id, &ev, "m1:plan").unwrap());
        assert_eq!(store.replay(id).unwrap().len(), 2); // seed + one
        assert_eq!(store.project(id).unwrap().state, TaskState::Planning);
        // A distinct key appends (legal distinct event, not a replay).
        assert!(store
            .record(
                id,
                &AskPending {
                    run_id: "p1".into()
                },
                "m1:ask"
            )
            .unwrap());
        assert_eq!(store.project(id).unwrap().state, TaskState::AwaitingAnswer);
    }

    #[test]
    fn lease_claim_heartbeat_release_matrix() {
        let db = TempDb::new("lease");
        let store = db.open();
        let id = store.create_task("p", "r").unwrap();
        assert!(
            store.claim(id, "daemon-a", 120).unwrap(),
            "free lease claimable"
        );
        assert!(
            !store.claim(id, "daemon-b", 120).unwrap(),
            "live lease is held"
        );
        assert!(
            store.claim(id, "daemon-a", 120).unwrap(),
            "same-owner reclaim"
        );
        store.heartbeat(id, "daemon-a", 120).unwrap();
        store.heartbeat(id, "daemon-b", 120).unwrap(); // lost lease: no-op
        let row = store
            .all_tasks()
            .unwrap()
            .into_iter()
            .find(|t| t.id == id)
            .unwrap();
        assert_eq!(row.lease_owner.as_deref(), Some("daemon-a"));
        // release is own-holder only.
        store.release(id, "daemon-b").unwrap();
        assert!(store.claim(id, "daemon-a", 120).unwrap());
        store.release(id, "daemon-a").unwrap();
        assert!(
            store.claim(id, "daemon-b", 120).unwrap(),
            "released lease is free"
        );
        // Expired lease (negative ttl plants a past expiry) is stealable.
        store.release(id, "daemon-b").unwrap();
        assert!(
            store.claim(id, "daemon-c", -1).unwrap(),
            "expired lease planted"
        );
        assert!(
            store.claim(id, "daemon-b", 120).unwrap(),
            "expired lease claimable"
        );
        assert!(
            !store.claim(id, "daemon-c", 120).unwrap(),
            "owner changed by expiry"
        );
    }

    #[test]
    fn replay_equals_stored_projection_after_scripted_sequence() {
        let db = TempDb::new("replay");
        let store = db.open();
        let id = store.create_task("fix the mod", "discordmod").unwrap();
        let hash = "h1";
        let steps: Vec<TaskEvent> = vec![
            PlanningStarted {
                run_id: "plan-1".into(),
            },
            PlanGenerated {
                plan_version_id: 1,
                hash: hash.into(),
                tier: RiskTier::Tier2,
            },
            PlanApproved {
                plan_version_id: 1,
                actor: "human".into(),
            },
            WorktreeCreated {
                path: "/worktrees/task-1".into(),
            },
            ImplementationStarted {
                run_id: "impl-1".into(),
            },
            PrCreated {
                pr_number: 7,
                head_sha: "abc123".into(),
            },
        ];
        for (i, ev) in steps.iter().enumerate() {
            assert!(
                store.record(id, ev, &format!("step-{i}")).unwrap(),
                "step {i}"
            );
        }
        assert_eq!(store.project(id).unwrap().state, TaskState::PrOpen);
        let row = store
            .all_tasks()
            .unwrap()
            .into_iter()
            .find(|t| t.id == id)
            .unwrap();
        assert_eq!(
            row.tier.as_deref(),
            Some(enc(&RiskTier::Tier2).unwrap().as_str())
        );
        assert!(store.verify_projection(id).unwrap(), "replay == stored");
        assert!(
            store.open_tasks().unwrap().contains(&id),
            "PrOpen is open work"
        );
        // Terminal states drop out of open_tasks.
        for (i, ev) in [
            CiStarted {
                head_sha: "abc123".into(),
            },
            ReviewStarted {
                head_sha: "abc123".into(),
            },
            FindingsConsolidated {
                head_sha: "abc123".into(),
                blocking: 0,
            },
            Merged {
                sha: "abc123".into(),
            },
        ]
        .into_iter()
        .enumerate()
        {
            store.record(id, &ev, &format!("tail-{i}")).unwrap();
        }
        assert!(store.verify_projection(id).unwrap());
        assert!(!store.open_tasks().unwrap().contains(&id));
        // A hand-corrupted projection row is caught by verify_projection.
        let conn = store.conn().unwrap();
        conn.execute(
            "UPDATE tasks SET state = ?1 WHERE id = ?2",
            params![enc(&TaskState::Approved).unwrap(), id as i64],
        )
        .unwrap();
        drop(conn);
        assert!(
            !store.verify_projection(id).unwrap(),
            "anomaly must be visible"
        );
        // A fresh handle on the same db sees the same durable state.
        let store2 = Store::open(&db.0).unwrap();
        assert_eq!(store2.project(id).unwrap().state, TaskState::Approved);
    }

    #[test]
    fn approve_plan_binds_latest_unapproved_once() {
        let db = TempDb::new("approve");
        let store = db.open();
        let id = store.create_task("p", "r").unwrap();
        plan_v1(&store, id);
        // Drift while AwaitingPlanApproval: v2 replaces the pending version.
        let v2 = store
            .insert_plan_version(
                id,
                "h2",
                "## Plan v2 extended\n",
                RiskTier::Tier2,
                &["src/a.rs".into(), "src/b.rs".into()],
                &["tests pass".into()],
            )
            .unwrap();
        store
            .record(
                id,
                &PlanGenerated {
                    plan_version_id: v2,
                    hash: "h2".into(),
                    tier: RiskTier::Tier2,
                },
                "plan_generated:1:2",
            )
            .unwrap();
        assert_eq!(
            store.latest_unapproved_plan(id).unwrap().map(|p| p.id),
            Some(v2),
            "pending = newest unapproved"
        );
        assert_eq!(
            store.latest_plan_version(id).unwrap().map(|p| p.hash),
            Some("h2".to_string())
        );
        assert!(store.approve_plan(id, "human").unwrap());
        assert_eq!(store.project(id).unwrap().state, TaskState::Approved);
        assert_eq!(
            store.latest_unapproved_plan(id).unwrap().map(|p| p.id),
            None,
            "newest approved => nothing pending"
        );
        assert!(
            !store.approve_plan(id, "human").unwrap(),
            "re-call returns false"
        );
        // Exactly one approvals row, bound to the newest version; superseded
        // v1 got none, and the PlanApproved event was written exactly once.
        let (approval_rows, bound_rows) = {
            let conn = store.conn().unwrap();
            let rows: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM approvals WHERE task_id = ?1",
                    params![id as i64],
                    |r| r.get(0),
                )
                .unwrap();
            let bound: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM approvals WHERE plan_version_id = ?1",
                    params![v2 as i64],
                    |r| r.get(0),
                )
                .unwrap();
            drop(conn);
            (rows, bound)
        };
        assert_eq!(
            (approval_rows, bound_rows),
            (1, 1),
            "bound once, to the newest"
        );
        let approved_events = store
            .replay(id)
            .unwrap()
            .into_iter()
            .filter(|r| matches!(r.event, PlanApproved { plan_version_id, ref actor } if plan_version_id == v2 && actor == "human"))
            .count();
        assert_eq!(approved_events, 1, "one PlanApproved for v2");
        assert!(store.verify_projection(id).unwrap());
        // Scope drift after approval reopens pending work on v3.
        store
            .record(id, &WorktreeCreated { path: "/w".into() }, "m1:worktree")
            .unwrap();
        store
            .record(
                id,
                &ImplementationStarted {
                    run_id: "impl-1".into(),
                },
                "impl:1",
            )
            .unwrap();
        store
            .record(
                id,
                &ScopeDriftDetected {
                    paths: vec!["src/c.rs".into()],
                },
                "m1:drift",
            )
            .unwrap();
        assert_eq!(
            store.project(id).unwrap().state,
            TaskState::AwaitingPlanApproval
        );
        let v3 = store
            .insert_plan_version(id, "h3", "## Plan v3\n", RiskTier::Tier2, &[], &[])
            .unwrap();
        store
            .record(
                id,
                &PlanGenerated {
                    plan_version_id: v3,
                    hash: "h3".into(),
                    tier: RiskTier::Tier2,
                },
                "plan_generated:1:3",
            )
            .unwrap();
        assert_eq!(
            store.latest_unapproved_plan(id).unwrap().map(|p| p.id),
            Some(v3)
        );
        assert!(store.approve_plan(id, "human").unwrap());
        assert!(!store.approve_plan(id, "human").unwrap());
        assert!(store.verify_projection(id).unwrap());
    }

    #[test]
    fn approve_plan_rejected_transition_rolls_back_approval_row() {
        let db = TempDb::new("approve-rollback");
        let store = db.open();
        let id = store.create_task("p", "r").unwrap();
        // Plan stored while the task is still Received: PlanApproved is illegal.
        store
            .insert_plan_version(id, "h1", "body", RiskTier::Tier2, &[], &[])
            .unwrap();
        let err = store
            .approve_plan(id, "human")
            .expect_err("illegal transition must Err");
        assert!(matches!(err, StoreError::Transition(_)), "{err}");
        // Nothing committed: no approvals row, no PlanApproved event.
        let conn = store.conn().unwrap();
        let rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM approvals", params![], |r| r.get(0))
            .unwrap();
        drop(conn);
        assert_eq!(rows, 0, "approvals insert rolled back with the event");
        assert_eq!(store.replay(id).unwrap().len(), 1, "only genesis");
    }

    #[test]
    fn take_stop_consumes_once() {
        let db = TempDb::new("stop");
        let store = db.open();
        assert_eq!(store.take_stop().unwrap(), None, "nothing requested");
        store.request_stop(false).unwrap();
        store.request_stop(true).unwrap(); // INSERT OR REPLACE: last write wins
        assert_eq!(store.take_stop().unwrap(), Some(true), "force consumed");
        assert_eq!(store.take_stop().unwrap(), None, "consumed once");
        store.request_stop(false).unwrap();
        assert_eq!(store.take_stop().unwrap(), Some(false), "graceful");
        assert_eq!(store.take_stop().unwrap(), None);
    }

    #[test]
    fn run_rows_attempts_usage_and_escalations() {
        let db = TempDb::new("runs");
        let store = db.open();
        let id = store.create_task("p", "r").unwrap();
        assert_eq!(store.next_attempt(id, "implementer").unwrap(), 1);
        store
            .start_run(id, "factory-task1-implementer-1", 1, "implementer")
            .unwrap();
        assert_eq!(
            store.next_attempt(id, "implementer").unwrap(),
            2,
            "attempt = count+1"
        );
        assert_eq!(store.next_attempt(id, "reviewer").unwrap(), 1, "per-role");
        assert_eq!(store.unfinished_runs(id).unwrap().len(), 1);
        store
            .finish_run(
                "factory-task1-implementer-1",
                RunStatusName::Interrupted,
                Some("process_exit"),
                Some("/tmp/trace.jsonl"),
                Some(1200),
                Some(40),
            )
            .unwrap();
        assert!(store.unfinished_runs(id).unwrap().is_empty());
        let closed = {
            let conn = store.conn().unwrap();
            conn.query_row(
                "SELECT status, detail FROM agent_runs WHERE run_id = ?1",
                params!["factory-task1-implementer-1"],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)),
            )
            .unwrap()
        };
        assert_eq!(
            closed,
            ("interrupted".to_string(), Some("process_exit".to_string()))
        );
        store
            .start_run(id, "factory-task1-implementer-2", 2, "implementer")
            .unwrap();
        store
            .finish_run(
                "factory-task1-implementer-2",
                RunStatusName::Completed,
                None,
                None,
                Some(3000),
                Some(60),
            )
            .unwrap();
        let u = store.usage(id).unwrap();
        assert_eq!(u.tokens, 4200, "sum over finished runs");
        assert_eq!(u.tool_calls, 100);
        assert_eq!(u.agent_invocations, 2, "attempts ledger");
        assert_eq!(u.pr_updates, 0);
        store.add_pr_update(id).unwrap();
        store.add_pr_update(id).unwrap();
        assert_eq!(store.usage(id).unwrap().pr_updates, 2);
        assert_eq!(store.latest_escalation(id).unwrap(), None);
        store
            .write_escalation(id, "loop_cap", "## what\nsecond red")
            .unwrap();
        store
            .write_escalation(id, "budget", "## tokens\nspent")
            .unwrap();
        assert_eq!(
            store.latest_escalation(id).unwrap().unwrap(),
            "## tokens\nspent"
        );
    }
}
