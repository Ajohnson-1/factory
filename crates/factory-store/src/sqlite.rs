//! Durable SQLite store (Milestone 2): the transactional append log plus the
//! task projection, leases, plans, runs, escalations, and stop IPC, per
//! docs/specs/12A. Same record semantics as `MemoryLog`: dedup at insert,
//! projection update in the SAME transaction, rejected transition stores
//! nothing.

use std::fmt;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use chrono::{DateTime, TimeDelta, Utc};
use rusqlite::{params, Connection, ErrorCode, OptionalExtension};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use factory_core::budget::Usage;
use factory_core::event::{Recorded, TaskEvent};
use factory_core::finding::{Finding, FindingClass};
use factory_core::state::{apply, Task, TaskState};
use factory_core::tier::RiskTier;

use crate::StoreError;
use crate::DDL_TASK_EVENTS;

/// Task projection + lease row. `pr_updates` / `ci_reruns` back the budget
/// counters (`add_pr_update` / `add_ci_rerun`); `ready_posted_sha` and
/// `escalation_commented_id` are the M3 PR-comment dedup markers; `tier` is
/// set at `PlanGenerated` (a reviewer raise or a human `set_tier` overwrite
/// it later); `priority` orders the claim walk (higher claimed first, FIFO
/// by id within equal priority); `origin_task_id` marks an auto follow-up
/// (the outcome-regression loop, 12A §2) and its partial UNIQUE index keeps
/// at most ONE auto follow-up per source task — the loop guard. The
/// `task_events` DDL is stored verbatim — `DDL_TASK_EVENTS` is the
/// append-only contract.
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
    ci_reruns        INTEGER NOT NULL DEFAULT 0,
    ready_posted_sha TEXT,
    escalation_commented_id INTEGER,
    created_at       TEXT    NOT NULL,
    priority         INTEGER NOT NULL DEFAULT 0,
    origin_task_id   INTEGER
);";
// NOTE: the `tasks.origin_task_id` partial UNIQUE index (the outcome
// follow-up loop guard) is deliberately NOT in this batch. `Store::open`
// runs `DDL_TASKS` BEFORE `migrate_tasks`, so on a pre-change DB the
// `origin_task_id` column does not exist yet and an index statement here
// would fail. `migrate_tasks` creates the index idempotently after the
// `ALTER TABLE`s land — fresh DBs included (they match the DDL and the
// `IF NOT EXISTS` makes the index creation a no-op on re-open).

const DDL_PLAN_VERSIONS: &str = "
CREATE TABLE IF NOT EXISTS plan_versions (
    id                  INTEGER PRIMARY KEY,
    task_id             INTEGER NOT NULL,
    hash                TEXT    NOT NULL,
    body                TEXT    NOT NULL,
    tier                TEXT    NOT NULL,
    scope_paths         TEXT    NOT NULL,
    acceptance_criteria TEXT    NOT NULL,
    protected_path_decls TEXT   NOT NULL DEFAULT '[]',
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
    finished_at  TEXT,
    duration_secs INTEGER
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

/// Latest observed state of every GitHub check-run, keyed per head: the
/// poller overwrites, so the table always reflects the newest observation
/// for the head the task's PR is on (8A §3).
const DDL_CHECK_STATES: &str = "
CREATE TABLE IF NOT EXISTS check_states (
    task_id INTEGER NOT NULL, head_sha TEXT NOT NULL, name TEXT NOT NULL,
    status TEXT NOT NULL, conclusion TEXT, details_url TEXT, observed_at TEXT NOT NULL,
    PRIMARY KEY (task_id, head_sha, name));";

/// Criterion-check results (8A §3, criterion evidence record): the bound
/// checks the orchestrator executed, per (task, head, criterion).
/// Latest-wins upsert — a re-driven drive re-runs and overwrites (the
/// `check_states` pattern). An observation, never a merge predicate:
/// `merge_ready` does not consume this record in this slice.
const DDL_CRITERION_CHECKS: &str = "
CREATE TABLE IF NOT EXISTS criterion_checks (
    task_id     INTEGER NOT NULL,
    head_sha    TEXT    NOT NULL,
    criterion   TEXT    NOT NULL,
    command     TEXT    NOT NULL,
    status      TEXT    NOT NULL,
    exit_code   INTEGER,
    output_tail TEXT    NOT NULL DEFAULT '',
    ran_at      TEXT    NOT NULL,
    PRIMARY KEY (task_id, head_sha, criterion));";
/// Reviewer findings, SHA-bound and deduplicated by site: three reviewers
/// filing the same defect at the same file+line+class on the same head
/// collapse to one row (8A §2). `severity`/`class` carry the serde
/// snake_case names; `reclassified_by` marks a human overwrite.
const DDL_FINDINGS: &str = "
CREATE TABLE IF NOT EXISTS findings (
    id INTEGER PRIMARY KEY AUTOINCREMENT, task_id INTEGER NOT NULL, run_id TEXT NOT NULL,
    reviewer TEXT NOT NULL, head_sha TEXT NOT NULL, file TEXT NOT NULL, line INTEGER NOT NULL,
    severity TEXT NOT NULL, class TEXT NOT NULL, rationale TEXT NOT NULL, suggested_fix TEXT,
    reclassified_by TEXT, created_at TEXT NOT NULL,
    UNIQUE (task_id, head_sha, file, line, class));";

/// Reviewer verdicts, one row per run: `run_id` UNIQUE makes the append
/// replay-safe, `reviewers_approved` reads only rows bound to THIS head.
const DDL_REVIEW_VERDICTS: &str = "
CREATE TABLE IF NOT EXISTS review_verdicts (
    id INTEGER PRIMARY KEY AUTOINCREMENT, task_id INTEGER NOT NULL, run_id TEXT NOT NULL UNIQUE,
    reviewer TEXT NOT NULL, head_sha TEXT NOT NULL, approved INTEGER NOT NULL, created_at TEXT NOT NULL);";

/// Security escalations needing a human (8A §5): UNIQUE per
/// (task, head, trigger) so a re-poll never spams the gate; acked rows
/// unblock the task.
const DDL_SECURITY_ESCALATIONS: &str = "
CREATE TABLE IF NOT EXISTS security_escalations (
    id INTEGER PRIMARY KEY AUTOINCREMENT, task_id INTEGER NOT NULL, head_sha TEXT NOT NULL,
    trigger TEXT NOT NULL, finding_id INTEGER, acked_by TEXT, acked_at TEXT, created_at TEXT NOT NULL,
    UNIQUE (task_id, head_sha, trigger));";
/// Discord notification outbox + packet (14A): written by the worker at
/// every human-park (see `enqueue_notification` in `record_in`, and
/// `raise_security_escalation`), drained by the `factory-discord` bridge
/// sidecar. `dedup_key` UNIQUE is the exactly-one-thread guarantee: a
/// bridge restart re-drains `pending` rows and can never double-post an
/// episode. The packet (title/body/pr_url/plan_version_id) is a stored
/// projection built where the data exists — never trace excerpts (14A §3).
const DDL_NOTIFICATIONS: &str = "
CREATE TABLE IF NOT EXISTS notifications (
    id                INTEGER PRIMARY KEY AUTOINCREMENT,
    task_id           INTEGER NOT NULL,
    repo              TEXT    NOT NULL,
    kind              TEXT    NOT NULL,
    dedup_key         TEXT    NOT NULL UNIQUE,
    title             TEXT    NOT NULL,
    body              TEXT    NOT NULL,
    pr_url            TEXT,
    plan_version_id   INTEGER,
    status            TEXT    NOT NULL DEFAULT 'pending',
    attempts          INTEGER NOT NULL DEFAULT 0,
    next_attempt_at   TEXT,
    discord_message_id TEXT,
    discord_thread_id  TEXT,
    created_at        TEXT    NOT NULL,
    sent_at           TEXT,
    resolved_at       TEXT
);";

/// Human answers to agent questions, persisted (14A): the `Answered`
/// event carries only the actor, and the interactive `factory run` Q&A
/// transcript lived in process memory — a daemon-mode answer (CLI or
/// Discord) with nowhere stored made the re-driven planner re-ask the
/// same question. `plan_and_approve` seeds its transcript from here.
const DDL_TASK_ANSWERS: &str = "
CREATE TABLE IF NOT EXISTS task_answers (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    task_id    INTEGER NOT NULL,
    question   TEXT    NOT NULL,
    answer     TEXT    NOT NULL,
    actor      TEXT    NOT NULL,
    at         TEXT    NOT NULL
);";

/// Foreman tables (15A §9): the foreman service's own state — heartbeat,
/// deduped observations, control knobs, episodes, diagnoses, Q&A, and the
/// §5 act audit. Foreman-owned; the task event log stays the source of
/// truth (15A §8). Timestamps are raw rfc3339 strings like the rest of
/// this file; `foreman_diagnoses.usage` holds the serde JSON of
/// `factory_core::budget::Usage` (its `tokens` field feeds the §10
/// budget counters).
const DDL_FOREMAN_HEARTBEAT: &str = "
CREATE TABLE IF NOT EXISTS foreman_heartbeat (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    ts TEXT NOT NULL
);";

const DDL_FOREMAN_OBSERVATIONS: &str = "
CREATE TABLE IF NOT EXISTS foreman_observations (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    trigger TEXT NOT NULL,
    task_id INTEGER,
    signature TEXT NOT NULL,
    detail TEXT NOT NULL,
    at TEXT NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS foreman_observations_dedup
    ON foreman_observations (trigger, COALESCE(task_id, 0), signature);";

const DDL_FOREMAN_CONTROL: &str = "
CREATE TABLE IF NOT EXISTS foreman_control (
    k TEXT PRIMARY KEY,
    v TEXT NOT NULL
);";

const DDL_FOREMAN_EPISODES: &str = "
CREATE TABLE IF NOT EXISTS foreman_episodes (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    cluster_key TEXT NOT NULL,
    title TEXT NOT NULL,
    task_ids TEXT NOT NULL,
    status TEXT NOT NULL,
    packet_msg_id TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS foreman_episodes_cluster
    ON foreman_episodes (cluster_key);";

const DDL_FOREMAN_DIAGNOSES: &str = "
CREATE TABLE IF NOT EXISTS foreman_diagnoses (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    episode_id INTEGER,
    question_id INTEGER,
    kind TEXT NOT NULL,
    verdict TEXT NOT NULL,
    usage TEXT NOT NULL,
    trace_path TEXT,
    at TEXT NOT NULL
);";

const DDL_FOREMAN_QUESTIONS: &str = "
CREATE TABLE IF NOT EXISTS foreman_questions (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    actor TEXT NOT NULL,
    surface TEXT NOT NULL,
    task_id INTEGER,
    text TEXT NOT NULL,
    ctx TEXT NOT NULL,
    status TEXT NOT NULL,
    at TEXT NOT NULL
);";

const DDL_FOREMAN_ANSWERS: &str = "
CREATE TABLE IF NOT EXISTS foreman_answers (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    question_id INTEGER NOT NULL,
    text TEXT NOT NULL,
    source TEXT NOT NULL,
    at TEXT NOT NULL
);";

const DDL_FOREMAN_ACTS: &str = "
CREATE TABLE IF NOT EXISTS foreman_acts (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    episode_id INTEGER,
    task_id INTEGER NOT NULL,
    act TEXT NOT NULL,
    verdict_excerpt TEXT NOT NULL,
    event_dedup TEXT NOT NULL,
    at TEXT NOT NULL
);";

/// Web UI settings store (plans/web-ui-spec-2026-12-16 Q2/Q3): the seed
/// baseline, the pending desired state, the audit trail, and the daemon's
/// boot snapshot (crate::settings owns the semantics; the tables are
/// additive like every other schema here). `settings_effective` is the
/// single latest row (`slot = 1`): what the daemon actually loaded at boot,
/// the honest "effective" source for the UI.
const DDL_SETTINGS: &str = "
CREATE TABLE IF NOT EXISTS settings_seed (
    category TEXT    NOT NULL,
    key      TEXT    NOT NULL,
    value    TEXT    NOT NULL,
    PRIMARY KEY (category, key));
CREATE TABLE IF NOT EXISTS settings_values (
    category   TEXT    NOT NULL,
    key        TEXT    NOT NULL,
    value      TEXT    NOT NULL,
    updated_at TEXT    NOT NULL,
    updated_by TEXT    NOT NULL,
    PRIMARY KEY (category, key));
CREATE TABLE IF NOT EXISTS settings_audit (
    id        INTEGER PRIMARY KEY AUTOINCREMENT,
    at        TEXT    NOT NULL,
    actor     TEXT    NOT NULL,
    category  TEXT    NOT NULL,
    key       TEXT    NOT NULL,
    old_value TEXT,
    new_value TEXT);
CREATE TABLE IF NOT EXISTS settings_effective (
    slot         INTEGER PRIMARY KEY CHECK (slot = 1),
    applied_at   TEXT    NOT NULL,
    payload_json TEXT    NOT NULL);";

/// Columns added to the M2 `tasks` shape (M3 budget markers, then the
/// outcome-follow-up `priority` / `origin_task_id`). Fresh DBs get them
/// from `DDL_TASKS`; production DBs (created before this change) get them
/// via idempotent `ALTER TABLE` in `Store::open` (12A: a restart must never
/// strand an existing task over a schema bump).
const TASK_ADDED_COLUMNS: [(&str, &str); 5] = [
    (
        "ci_reruns",
        "ALTER TABLE tasks ADD COLUMN ci_reruns INTEGER NOT NULL DEFAULT 0",
    ),
    (
        "ready_posted_sha",
        "ALTER TABLE tasks ADD COLUMN ready_posted_sha TEXT",
    ),
    (
        "escalation_commented_id",
        "ALTER TABLE tasks ADD COLUMN escalation_commented_id INTEGER",
    ),
    (
        "priority",
        "ALTER TABLE tasks ADD COLUMN priority INTEGER NOT NULL DEFAULT 0",
    ),
    (
        "origin_task_id",
        "ALTER TABLE tasks ADD COLUMN origin_task_id INTEGER",
    ),
];

/// M4 column added to the pre-M4 `plan_versions` shape: the JSON array of
/// protected-path patterns the planner declared (docs/specs/11A §3). Fresh
/// DBs get it from `DDL_PLAN_VERSIONS`; older DBs via idempotent `ALTER
/// TABLE` in `Store::open`, backfilling `'[]'` so an un-migrated pre-M4 row
/// declares nothing (a protected touch against it fires the gate).
const PLAN_ADDED_COLUMNS: [(&str, &str); 1] = [(
    "protected_path_decls",
    "ALTER TABLE plan_versions ADD COLUMN protected_path_decls TEXT NOT NULL DEFAULT '[]'",
)];

/// G12 column added to the pre-G12 `agent_runs` shape: per-run wall-clock
/// duration (seconds) recorded at finish. Fresh DBs get it from
/// `DDL_AGENT_RUNS` — deliberately the LAST column there, because
/// `ALTER TABLE ADD COLUMN` appends at the end on migrated DBs and
/// `map_run_row` reads the positional SELECTs by index (the `tasks`
/// DDL-vs-append position mismatch is the trap this avoids). Older DBs
/// get it via idempotent `ALTER TABLE` in `Store::open`; old rows read
/// NULL (unknown, never zero).
const RUN_ADDED_COLUMNS: [(&str, &str); 1] = [(
    "duration_secs",
    "ALTER TABLE agent_runs ADD COLUMN duration_secs INTEGER",
)];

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
/// (parsed back on read). `protected_path_decls` is the planner's declared
/// protected-path patterns (docs/specs/11A §3): the approved row's decls are
/// the pre-PR gate's judge, stored OUTSIDE the worktree so the
/// implementation cannot relax them. `Serialize` so the Laya export embeds
/// rows verbatim (M5, docs/specs/12A §2).
#[derive(Debug, Clone, Serialize)]
pub struct PlanRow {
    pub id: u64,
    pub hash: String,
    pub body: String,
    pub tier: String,
    pub scope_paths: Vec<String>,
    pub protected_path_decls: Vec<String>,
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

/// Notification kinds (14A), stored as the `notifications.kind` strings.
/// Each kind maps to the parked state that created it and the bridge verbs
/// its embed offers; the bridge owns that mapping, the store only carries
/// the packet.
pub const NOTIFY_ANSWER: &str = "awaiting_answer";
pub const NOTIFY_PLAN: &str = "awaiting_plan_approval";
pub const NOTIFY_ESCALATED: &str = "escalated";
pub const NOTIFY_MERGE_CONFIRM: &str = "merge_confirm";
pub const NOTIFY_SECURITY: &str = "security_escalation";

/// Foreman notification kinds (15A §6): cluster packets, the human-confirm
/// PR packet, the §9 liveness alert, and Q&A delivery. Same contract as
/// the task-bound kinds above — the bridge owns the channel/verb mapping,
/// the store only carries the packet.
pub const NOTIFY_FOREMAN_CLUSTER: &str = "foreman_cluster";
pub const NOTIFY_FOREMAN_PR_CONFIRM: &str = "foreman_pr_confirm";
pub const NOTIFY_FOREMAN_SILENT: &str = "foreman_silent";
pub const NOTIFY_FOREMAN_ANSWER: &str = "foreman_answer";

/// The foreman close-out note (15A §5, P3 act engine): the cancel act's
/// "what was concluded, why" post. One-shot like the P0 foreman kinds —
/// the bridge's `_` episode arm resolves it after posting (no bridge
/// change needed); in-thread posting beside the cluster packet is P4.
pub const NOTIFY_FOREMAN_CLOSEOUT: &str = "foreman_closeout";

/// Notification lifecycle: `pending` (in outbox, bridge drains) → `sent`
/// (posted to Discord, thread mapped) → `resolved` (resolved message
/// posted, buttons stripped — terminal).
pub const NOTIFY_PENDING: &str = "pending";
pub const NOTIFY_SENT: &str = "sent";
pub const NOTIFY_RESOLVED: &str = "resolved";

/// One `notifications` row: the outbox entry the Discord bridge drains,
/// carrying the park-time packet (title/body) built where the data lived.
/// Body and title are truncated at enqueue time to embed-safe sizes.
#[derive(Debug, Clone)]
pub struct NotificationRow {
    pub id: u64,
    pub task_id: u64,
    pub repo: String,
    pub kind: String,
    pub dedup_key: String,
    pub title: String,
    pub body: String,
    pub pr_url: Option<String>,
    pub plan_version_id: Option<u64>,
    pub status: String,
    pub attempts: u64,
    pub discord_message_id: Option<String>,
    pub discord_thread_id: Option<String>,
}

/// One `foreman_observations` row (15A §9): the watcher's deduped
/// observation log. `(trigger, task_id, signature)` is the dedup key — a
/// re-observation refreshes `detail`/`at` in place instead of appending
/// (`task_id` NULL and 0 are the same key: the index coalesces them).
#[derive(Debug, Clone)]
pub struct ForemanObservation {
    pub id: u64,
    pub trigger: String,
    pub task_id: Option<u64>,
    pub signature: String,
    pub detail: String,
    pub at: String,
}

/// One `foreman_questions` row (15A §7): a Q&A request — Discord
/// (`surface` = the bridge surface, `ctx` = channel/thread context) or
/// CLI (`actor` = `cli:<actor>`). `status` is `pending` until
/// `foreman_answer_question` flips it to `answered`.
#[derive(Debug, Clone)]
pub struct ForemanQuestion {
    pub id: u64,
    pub actor: String,
    pub surface: String,
    pub task_id: Option<u64>,
    pub text: String,
    pub ctx: String,
    pub status: String,
    pub at: String,
}

/// One `foreman_answers` row (15A §7): a delivered answer. `source`
/// names the answer path (`store` = the deterministic store read,
/// `agent` = an omp Q&A run). The pinned cross-unit read is
/// [`Store::foreman_answers_for`] (the CLI's `factory ask` poll).
#[derive(Debug, Clone)]
pub struct ForemanAnswer {
    pub id: u64,
    pub question_id: u64,
    pub text: String,
    pub source: String,
    pub at: String,
}

/// One `foreman_episodes` row (15A §6/§9): a task cluster the foreman
/// watches as one episode. `task_ids` is the stored JSON array; `status`
/// is the lifecycle stage (`open` at creation); `packet_msg_id` is the
/// Discord message carrying the cluster packet, once posted.
#[derive(Debug, Clone)]
pub struct ForemanEpisode {
    pub id: u64,
    pub cluster_key: String,
    pub title: String,
    pub task_ids: Vec<u64>,
    pub status: String,
    pub packet_msg_id: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

/// One `foreman_diagnoses` row for the act engine's verdict lookup
/// (15A §5, P3): the diagnosis rows live under the PROVISIONAL episode
/// (`obs:<signature>`), the packeted episode is keyed by the verdict
/// `cluster_key`, so the act engine joins on the key itself (see
/// [`Store::foreman_diagnoses_for_cluster_key`]). `verdict` is the raw
/// stored envelope — the caller parses it (the act engine picks the
/// first `{"ok":true,...}` whose `verdict.cluster_key` matches).
#[derive(Debug, Clone)]
pub struct ForemanDiagnosisRow {
    pub id: u64,
    pub episode_id: Option<u64>,
    pub question_id: Option<u64>,
    pub kind: String,
    pub verdict: String,
    pub usage: String,
    pub trace_path: Option<String>,
    pub at: String,
}

/// One `foreman_acts` audit row (15A §5, P3 act engine): `act` is the
/// engine's JSON shape (`{"verb":"<wire>","outcome":"executed|deferred",
/// "reason":"…","detail":"…"}`, plus `"restarted":N` for executed
/// `heal_env` acts); rows seeded by other paths (human/CLI) may carry a
/// bare verb instead. `verdict_excerpt` is the root-cause head;
/// `event_dedup` is the task-event dedup key when the act appended an
/// event, else "".
#[derive(Debug, Clone)]
pub struct ForemanActRow {
    pub id: u64,
    pub episode_id: Option<u64>,
    pub task_id: u64,
    pub act: String,
    pub verdict_excerpt: String,
    pub event_dedup: String,
    pub at: String,
}

/// One `agent_runs` row (`status` is the raw stored name). `Serialize` so
/// the Laya export embeds rows verbatim (M5, docs/specs/12A §2).
#[derive(Debug, Clone, Serialize)]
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
    /// Wall-clock seconds from `started_at` to `finished_at`, recorded by
    /// `finish_run` (G12). `None` for a run never finished and for rows
    /// finished before the column existed — unknown, never zero.
    pub duration_secs: Option<i64>,
}

/// One GitHub check-run observation for the current head, as the poller
/// saw it (`status`/`conclusion` are the raw GitHub names; `conclusion` is
/// only meaningful once `status == "completed"`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckObservation {
    pub name: String,
    pub status: String,
    pub conclusion: Option<String>,
    pub details_url: Option<String>,
}

/// One recorded criterion-check result for one head (8A §3, criterion
/// evidence record): the row the reviewer prompt and `factory status`
/// consume. `status` is `pass`/`fail`/`error`; `exit_code` is `None` for
/// launch/exec errors (no exit code exists there). `ran_at` is stamped by
/// the caller that ran the check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CriterionResult {
    pub criterion: String,
    pub command: String,
    pub status: String,
    pub exit_code: Option<i32>,
    pub output_tail: String,
    pub ran_at: String,
}
/// A required check that completed without success; `url` is the
/// details-URL to click (CI-fix packet content, 8A §3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailedCheck {
    pub name: String,
    pub conclusion: Option<String>,
    pub url: Option<String>,
}

/// Rollup of the required checks for one head (8A §3): `green` = every
/// required name observed `completed` + `success`; `failed` = completed
/// without success; `pending` = some required name still queued/in_progress
/// OR not observed yet (missing counts as pending — a check that never
/// started is not green).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CiRollup {
    pub green: bool,
    pub pending: bool,
    pub failed: Vec<FailedCheck>,
    pub missing: Vec<String>,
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
    /// idempotently (`CREATE TABLE IF NOT EXISTS` everywhere), then migrate
    /// an existing M2 `tasks` table to the M3 shape (ADD COLUMN for whatever
    /// `PRAGMA table_info` says is missing).
    pub fn open(path: &Path) -> Result<Self, StoreError> {
        let conn = Connection::open(path)?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=NORMAL;
             PRAGMA busy_timeout=5000;",
        )?;
        conn.execute_batch(&format!(
"{DDL_TASKS}{DDL_TASK_EVENTS}{DDL_PLAN_VERSIONS}{DDL_APPROVALS}{DDL_AGENT_RUNS}{DDL_ESCALATIONS}{DDL_DAEMON_CONTROL}{DDL_CHECK_STATES}{DDL_CRITERION_CHECKS}{DDL_FINDINGS}{DDL_REVIEW_VERDICTS}{DDL_SECURITY_ESCALATIONS}{DDL_NOTIFICATIONS}{DDL_TASK_ANSWERS}{DDL_SETTINGS}{DDL_FOREMAN_HEARTBEAT}{DDL_FOREMAN_OBSERVATIONS}{DDL_FOREMAN_CONTROL}{DDL_FOREMAN_EPISODES}{DDL_FOREMAN_DIAGNOSES}{DDL_FOREMAN_QUESTIONS}{DDL_FOREMAN_ANSWERS}{DDL_FOREMAN_ACTS}"
        ))?;
        migrate_tasks(&conn)?;
        migrate_plan_versions(&conn)?;
        migrate_agent_runs(&conn)?;
        cleanup_legacy_token_mints(&conn)?;
        Ok(Store {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    /// Shared connection handle. `pub(crate)` so the redaction/retention
    /// methods (crate::redaction) run on the SAME pooled connection — the
    /// WAL busy_timeout and the single-writer discipline stay intact.
    pub(crate) fn conn(&self) -> Result<MutexGuard<'_, Connection>, StoreError> {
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

    /// Auto follow-up creation (the outcome-regression loop, 12A §2): a
    /// genesis-shaped `Received` row at `priority = 1` (claimed before the
    /// priority-0 backlog) plus its seed `TaskCreated` event in ONE
    /// transaction. The loop guard is the partial UNIQUE index on
    /// `origin_task_id`: a second follow-up for the same source collides
    /// at insert, rolls the transaction back, and returns `Ok(None)` with
    /// nothing written — duplicates die at insert (12A §6 discipline), not
    /// at handling time. `dedup_key` is the caller's deterministic
    /// `followup:{source_task}:{observed_sha}` (event identity, 12A §6);
    /// the guard is the origin, not the key.
    pub fn create_followup_task(
        &self,
        prompt: &str,
        repo: &str,
        origin_task_id: u64,
        dedup_key: &str,
    ) -> Result<Option<u64>, StoreError> {
        let mut conn = self.conn()?;
        let tx = conn.transaction()?;
        let now = Utc::now().to_rfc3339();
        let inserted = tx.execute(
            "INSERT INTO tasks (prompt, repo, state, priority, origin_task_id, created_at) \
             VALUES (?1, ?2, ?3, 1, ?4, ?5)",
            params![
                prompt,
                repo,
                enc(&TaskState::Received)?,
                origin_task_id as i64,
                now
            ],
        );
        match inserted {
            Ok(_) => {}
            // The loop guard: this source task already has its one
            // auto follow-up — the observation is history, not new work.
            Err(e) if is_unique_collision(&e) => return Ok(None),
            Err(e) => return Err(e.into()),
        }
        let id = tx.last_insert_rowid().max(0) as u64;
        tx.execute(
            "INSERT INTO task_events (task_id, dedup_key, at, event) VALUES (?1, ?2, ?3, ?4)",
            params![
                id as i64,
                dedup_key,
                now,
                serde_json::to_string(&TaskEvent::TaskCreated {
                    prompt: prompt.to_string(),
                    repo: repo.to_string(),
                })?,
            ],
        )?;
        tx.commit()?;
        Ok(Some(id))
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
    /// Claim order is `priority DESC, id`: auto follow-ups (priority 1)
    /// are claimed before the priority-0 backlog, and within equal
    /// priority the walk stays FIFO by id (the owner's 2026-12-10
    /// "finish in-flight first" decision is untouched — ordering only
    /// allocates leftover claim-cap credit at the claim boundary).
    pub fn open_tasks(&self) -> Result<Vec<u64>, StoreError> {
        let conn = self.conn()?;
        let names: Vec<String> = TERMINAL_NAMES.iter().map(enc).collect::<Result<_, _>>()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT id FROM tasks WHERE state NOT IN ('{}') ORDER BY priority DESC, id",
            names.join("','")
        ))?;
        let ids = stmt
            .query_map(params![], |row| row.get::<_, i64>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(ids.into_iter().map(|id| id.max(0) as u64).collect())
    }

    /// Open-PR projection for a repo's PR cap (backpressure): tasks whose
    /// PR is recorded (`pr_number` set) and not confirmed merged/cancelled/
    /// rejected, PLUS tasks currently `Implementing` (their PR is in flight,
    /// `pr_number` not yet set). Counting in-flight implementations is what
    /// makes the cap a true ceiling — without them, N launches under the cap
    /// would each open a PR and overshoot it. Merged/cancelled/rejected PRs
    /// have drained and drop out of the count.
    pub fn open_pr_count(&self, repo: &str) -> Result<u64, StoreError> {
        let conn = self.conn()?;
        let terminal = TERMINAL_NAMES
            .iter()
            .map(enc)
            .collect::<Result<Vec<_>, _>>()?
            .join("','");
        let implementing = enc(&TaskState::Implementing)?;
        let n: i64 = conn.query_row(
            &format!(
                "SELECT COUNT(*) FROM tasks WHERE repo = ?1 \
                 AND (state = '{implementing}' \
                      OR (pr_number IS NOT NULL AND state NOT IN ('{terminal}')))"
            ),
            params![repo],
            |row| row.get(0),
        )?;
        Ok(n.max(0) as u64)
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

    /// Drop a task's lease unconditionally (owner and expiry both NULL),
    /// regardless of who holds it (docs/specs/12A §9). The worker calls this
    /// for a task that has projected `HumanTakeover` under THIS owner: the
    /// daemon releases its claim so the taken-over task is not leased while a
    /// human drives it. Unlike `release`, no owner predicate — the caller has
    /// already confirmed the holder.
    pub fn release_lease(&self, task_id: u64) -> Result<(), StoreError> {
        let conn = self.conn()?;
        conn.execute(
            "UPDATE tasks SET lease_owner = NULL, lease_expires_at = NULL WHERE id = ?1",
            params![task_id as i64],
        )?;
        Ok(())
    }

    /// Store a plan version (tier/scope/acceptance beside the events, never
    /// only on the branch); returns its id for `PlanGenerated`/`PlanApproved`.
    /// `decls` is the planner's protected-path declarations (docs/specs/11A
    /// §3): stored as a JSON array so the pre-PR gate judges against the
    /// APPROVED row, outside anything the worktree can touch.
    // The plan version is one flat record; splitting a 7-field row into a
    // builder would add a type without adding a check.
    #[allow(clippy::too_many_arguments)]
    pub fn insert_plan_version(
        &self,
        task_id: u64,
        hash: &str,
        body: &str,
        tier: RiskTier,
        scope_paths: &[String],
        acceptance: &[String],
        decls: &[String],
    ) -> Result<u64, StoreError> {
        let conn = self.conn()?;
        conn.execute(
            "INSERT INTO plan_versions \
             (task_id, hash, body, tier, scope_paths, acceptance_criteria, \
              protected_path_decls, created_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                task_id as i64,
                hash,
                body,
                enc(&tier)?,
                serde_json::to_string(scope_paths)?,
                serde_json::to_string(acceptance)?,
                serde_json::to_string(decls)?,
                Utc::now().to_rfc3339(),
            ],
        )?;
        Ok(conn.last_insert_rowid().max(0) as u64)
    }

    pub fn latest_plan_version(&self, task_id: u64) -> Result<Option<PlanRow>, StoreError> {
        let conn = self.conn()?;
        latest_plan(&conn, task_id, false)
    }

    /// The newest `plan_versions` row that carries an `approvals` row: the
    /// binding the running implementation is under. Distinct from
    /// `latest_plan_version` (newest overall): while a drift/extension row
    /// sits pending the newest is NOT approved, and the pre-PR
    /// protected-path gate must judge against what the human approved
    /// (`approvals` join, 11A §3) — never against the unapproved delta.
    pub fn approved_plan_version(&self, task_id: u64) -> Result<Option<PlanRow>, StoreError> {
        let conn = self.conn()?;
        let raw = conn
            .query_row(
                "SELECT p.id, p.hash, p.body, p.tier, p.scope_paths, \
                 p.protected_path_decls \
                 FROM plan_versions p WHERE p.task_id = ?1 \
                   AND EXISTS (SELECT 1 FROM approvals a WHERE a.plan_version_id = p.id) \
                 ORDER BY p.id DESC LIMIT 1",
                params![task_id as i64],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, String>(5)?,
                    ))
                },
            )
            .optional()?;
        let Some((id, hash, body, tier, scope_json, decls_json)) = raw else {
            return Ok(None);
        };
        Ok(Some(PlanRow {
            id: id.max(0) as u64,
            hash,
            body,
            tier,
            scope_paths: serde_json::from_str(&scope_json)
                .map_err(|e| StoreError::Sql(format!("bad scope_paths for plan {id}: {e}")))?,
            protected_path_decls: serde_json::from_str(&decls_json).map_err(|e| {
                StoreError::Sql(format!("bad protected_path_decls for plan {id}: {e}"))
            })?,
        }))
    }

    /// The plan awaiting a human: the task's newest `plan_versions` row,
    /// present only while that newest row has no `approvals` row. Once the
    /// newest is approved nothing is pending — a stale older version
    /// (superseded, e.g., by scope drift) is not pending work.
    pub fn latest_unapproved_plan(&self, task_id: u64) -> Result<Option<PlanRow>, StoreError> {
        let conn = self.conn()?;
        latest_plan(&conn, task_id, true)
    }

    /// The UNION of `protected_path_decls` over every approved plan version
    /// (version order, deduped). Approval is cumulative: the protected-touch
    /// story of a task is the set of files a human has ever authorized, not
    /// just the newest authorized row. Judging against the newest row alone
    /// oscillates: touched {A,B}; drift parks B (its delta declares B),
    /// approved; the gate then flags A — whose declaration lived in the
    /// earlier approved row — and parks again; approving that parks B again,
    /// alternating forever (M4-review defect 1).
    pub fn approved_protected_decls(&self, task_id: u64) -> Result<Vec<String>, StoreError> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT p.protected_path_decls FROM plan_versions p \
             WHERE p.task_id = ?1 \
               AND EXISTS (SELECT 1 FROM approvals a WHERE a.plan_version_id = p.id) \
             ORDER BY p.id",
        )?;
        let rows = stmt
            .query_map(params![task_id as i64], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        drop(stmt);
        let mut union: Vec<String> = Vec::new();
        for raw in rows {
            let decls: Vec<String> = serde_json::from_str(&raw).map_err(|e| {
                StoreError::Sql(format!("bad protected_path_decls for task {task_id}: {e}"))
            })?;
            for d in decls {
                if !union.contains(&d) {
                    union.push(d);
                }
            }
        }
        Ok(union)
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
    /// InterruptReason/FailureKind JSON when set. Also records the run's
    /// wall-clock duration (`duration_secs`, G12) from `started_at` to
    /// now — missing run or unparseable `started_at` degrades to a NULL
    /// duration: accounting never fails a run.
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
        // Wall-clock at finish (G12): computed Rust-side like usage()'s
        // task-age wall clock (no julianday/SQL-time precedent in the
        // store). Row lifetime = dispatch→close: factory-observed
        // wall-clock, orchestration overhead included.
        let started: Option<String> = conn
            .query_row(
                "SELECT started_at FROM agent_runs WHERE run_id = ?1",
                params![run_id],
                |row| row.get(0),
            )
            .optional()?;
        let duration_secs = started
            .as_deref()
            .and_then(|s| parse_ts(s).ok())
            .map(|started| (Utc::now() - started).num_seconds().max(0));
        conn.execute(
            "UPDATE agent_runs SET status = ?2, detail = ?3, trace_path = ?4, tokens = ?5, \
             tool_calls = ?6, finished_at = ?7, duration_secs = ?8 WHERE run_id = ?1",
            params![
                run_id,
                status.as_str(),
                detail,
                trace_path,
                tokens,
                tool_calls,
                Utc::now().to_rfc3339(),
                duration_secs,
            ],
        )?;
        Ok(())
    }

    /// Runs still `running` — the orphans a restart must mark interrupted.
    pub fn unfinished_runs(&self, task_id: u64) -> Result<Vec<RunRow>, StoreError> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT run_id, task_id, attempt, role, status, detail, trace_path, tokens, \
             tool_calls, started_at, finished_at, duration_secs \
             FROM agent_runs WHERE task_id = ?1 AND status = 'running' ORDER BY started_at, run_id",
        )?;
        let rows = stmt
            .query_map(params![task_id as i64], map_run_row)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Does a run row exist for this id, whatever its status — the
    /// check-exists-before-create probe for advisory one-shot passes
    /// (M3 §10: a finished pr-agent pass is never re-run).
    pub fn run_exists(&self, run_id: &str) -> Result<bool, StoreError> {
        let conn = self.conn()?;
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM agent_runs WHERE run_id = ?1",
            params![run_id],
            |row| row.get(0),
        )?;
        Ok(n > 0)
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

    /// Budget ledger: run sums + task counters (`dollars_cents` is not
    /// persisted; `ci_reruns`/`pr_updates`/`review_round` are real columns).
    pub fn usage(&self, task_id: u64) -> Result<Usage, StoreError> {
        let conn = self.conn()?;
        let (tokens, tool_calls, run_wall): (i64, i64, i64) = conn.query_row(
            "SELECT COALESCE(SUM(tokens), 0), COALESCE(SUM(tool_calls), 0), \
             COALESCE(SUM(duration_secs), 0) \
             FROM agent_runs WHERE task_id = ?1",
            params![task_id as i64],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        let invocations: i64 = conn.query_row(
            "SELECT COUNT(*) FROM agent_runs WHERE task_id = ?1",
            params![task_id as i64],
            |row| row.get(0),
        )?;
        let (pr_updates, ci_reruns, review_round, created_at): (i64, i64, i64, String) = conn
            .query_row(
                "SELECT pr_updates, ci_reruns, review_round, created_at FROM tasks WHERE id = ?1",
                params![task_id as i64],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?
            .ok_or_else(|| StoreError::Sql(format!("no such task: {task_id}")))?;
        let created = parse_ts(&created_at)?;
        let wall = (Utc::now() - created).num_seconds().max(0) as u64;
        Ok(Usage {
            tokens: tokens.max(0) as u64,
            wall_clock_secs: wall,
            run_wall_clock_secs: run_wall.max(0) as u64,
            agent_invocations: invocations.max(0) as u64,
            tool_calls: tool_calls.max(0) as u64,
            ci_reruns: ci_reruns.max(0) as u64,
            pr_updates: pr_updates.max(0) as u64,
            review_rounds: review_round.max(0) as u32,
            dollars_cents: 0,
        })
    }

    /// Per-stage token/tool-call/wall-clock breakdown for one task — the
    /// "usage by stage" view: planner vs implementer vs each reviewer vs
    /// pr-agent, the separation `usage()`'s single aggregate hides.
    /// Unfinished runs (NULL tokens, NULL duration) contribute zero, never
    /// vanish. Ordered by tokens descending. Returns
    /// `(role, tokens, tool_calls, duration_secs, run_count)`.
    // The 5-tuple is the plan's per-role view shape (G12); a named struct
    // would be churn for a test-only consumer.
    #[allow(clippy::type_complexity)]
    pub fn token_breakdown(
        &self,
        task_id: u64,
    ) -> Result<Vec<(String, i64, i64, i64, i64)>, StoreError> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT role, COALESCE(SUM(tokens), 0), COALESCE(SUM(tool_calls), 0), \
             COALESCE(SUM(duration_secs), 0), COUNT(*) \
             FROM agent_runs WHERE task_id = ?1 \
             GROUP BY role ORDER BY COALESCE(SUM(tokens), 0) DESC",
        )?;
        let rows = stmt
            .query_map(params![task_id as i64], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, i64>(4)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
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

    /// Count one CI re-run (push-for-CI-fix, budget 12A §8) against the
    /// budget; same shape as `add_pr_update`.
    pub fn add_ci_rerun(&self, task_id: u64) -> Result<(), StoreError> {
        let conn = self.conn()?;
        conn.execute(
            "UPDATE tasks SET ci_reruns = ci_reruns + 1 WHERE id = ?1",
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

    // ---- M5: Laya dataset export reads + outcome aggregate (12A §2) ----

    /// Every `plan_versions` row for a task, version order (`id` ASC):
    /// `latest_plan_version` answers newest-only for the flow; the export
    /// needs the whole approval story.
    pub fn plan_versions(&self, task_id: u64) -> Result<Vec<PlanRow>, StoreError> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT id, hash, body, tier, scope_paths, protected_path_decls \
             FROM plan_versions WHERE task_id = ?1 ORDER BY id",
        )?;
        let rows = stmt
            .query_map(params![task_id as i64], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        rows.into_iter()
            .map(|(id, hash, body, tier, scope_json, decls_json)| {
                Ok(PlanRow {
                    id: id.max(0) as u64,
                    hash,
                    body,
                    tier,
                    scope_paths: serde_json::from_str(&scope_json)?,
                    protected_path_decls: serde_json::from_str(&decls_json)?,
                })
            })
            .collect()
    }

    /// Every `agent_runs` row for a task in attempt order — the full launch
    /// history, finished or not, with role/usage/trace columns (the
    /// `unfinished_runs`/`run_exists` probes never surface the whole set).
    pub fn runs_for(&self, task_id: u64) -> Result<Vec<RunRow>, StoreError> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT run_id, task_id, attempt, role, status, detail, trace_path, tokens, \
             tool_calls, started_at, finished_at, duration_secs \
             FROM agent_runs WHERE task_id = ?1 ORDER BY attempt, run_id",
        )?;
        let rows = stmt
            .query_map(params![task_id as i64], map_run_row)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Every findings row for a task across all heads, insertion order:
    /// `(id, head_sha, finding)`. Unlike `findings_for` this applies NO
    /// false-positive filter — the human-reclassification record is part
    /// of the reviewer-accuracy dataset, so the export reads all rows.
    pub fn findings_all(&self, task_id: u64) -> Result<Vec<(i64, String, Finding)>, StoreError> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT id, head_sha, reviewer, file, line, severity, class, rationale, \
             suggested_fix FROM findings WHERE task_id = ?1 ORDER BY id",
        )?;
        let rows = stmt
            .query_map(params![task_id as i64], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, String>(7)?,
                    row.get::<_, Option<String>>(8)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        rows.into_iter()
            .map(
                |(
                    id,
                    head_sha,
                    reviewer,
                    file,
                    line,
                    severity,
                    class,
                    rationale,
                    suggested_fix,
                )| {
                    Ok((
                        id,
                        head_sha.clone(),
                        Finding {
                            reviewer,
                            head_sha,
                            file,
                            line: line.max(0) as u32,
                            severity: dec(&severity)?,
                            class: dec(&class)?,
                            rationale,
                            suggested_fix,
                        },
                    ))
                },
            )
            .collect()
    }

    /// Like [`Store::findings_all`] but each row also carries its
    /// `reclassified_by` stamp: `(id, head_sha, finding, reclassified_by)`.
    /// `Finding` itself has no reclassification field and a reclassification
    /// overwrites `class` in place, so WITHOUT this column an export cannot
    /// tell a human FP reclassification (8A §2 — a human label) from a
    /// reviewer-self-filed `false_positive` (no human acted). The alignment
    /// seed reads this method; `findings_all` keeps its signature so the TUI
    /// (protected) is untouched.
    // The 4-tuple is the plan's shape (id, head, finding, stamp); the
    // named-struct alternative would churn the export reader for one
    // consumer. Targeted allow — the repo carries no blanket one.
    #[allow(clippy::type_complexity)]
    pub fn findings_all_with_reclass(
        &self,
        task_id: u64,
    ) -> Result<Vec<(i64, String, Finding, Option<String>)>, StoreError> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT id, head_sha, reviewer, file, line, severity, class, rationale, \
             suggested_fix, reclassified_by FROM findings WHERE task_id = ?1 ORDER BY id",
        )?;
        let rows = stmt
            .query_map(params![task_id as i64], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, String>(7)?,
                    row.get::<_, Option<String>>(8)?,
                    row.get::<_, Option<String>>(9)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        rows.into_iter()
            .map(
                |(
                    id,
                    head_sha,
                    reviewer,
                    file,
                    line,
                    severity,
                    class,
                    rationale,
                    suggested_fix,
                    reclassified_by,
                )| {
                    Ok((
                        id,
                        head_sha.clone(),
                        Finding {
                            reviewer,
                            head_sha,
                            file,
                            line: line.max(0) as u32,
                            severity: dec(&severity)?,
                            class: dec(&class)?,
                            rationale,
                            suggested_fix,
                        },
                        reclassified_by,
                    ))
                },
            )
            .collect()
    }

    /// Every reviewer verdict for a task, insertion order:
    /// `(reviewer, head_sha, approved)`.
    pub fn verdicts_for(&self, task_id: u64) -> Result<Vec<(String, String, bool)>, StoreError> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT reviewer, head_sha, approved FROM review_verdicts \
             WHERE task_id = ?1 ORDER BY id",
        )?;
        let rows = stmt
            .query_map(params![task_id as i64], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)? != 0,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Every escalation packet for a task in insertion order:
    /// `(reason, summary)`. `latest_escalation` answers newest-only.
    pub fn escalations_for(&self, task_id: u64) -> Result<Vec<(String, String)>, StoreError> {
        let conn = self.conn()?;
        let mut stmt =
            conn.prepare("SELECT reason, summary FROM escalations WHERE task_id = ?1 ORDER BY id")?;
        let rows = stmt
            .query_map(params![task_id as i64], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// The `status` outcome aggregate (M5 P2): `(merged task count, tasks
    /// with at least one outcome_regression event)`. The event match is a
    /// LIKE over the stored serde JSON: `record_in` writes
    /// `serde_json::to_string` output, whose internally-tagged struct
    /// variants always begin `"type":"<name>"` with no whitespace — the
    /// compact form is a store-write fact, not an assumption. The state
    /// match reuses the `enc` serde-name convention rather than a name
    /// re-derived by hand.
    pub fn outcome_stats(&self) -> Result<(usize, usize), StoreError> {
        let conn = self.conn()?;
        let merged: i64 = conn.query_row(
            "SELECT COUNT(*) FROM tasks WHERE state = ?1",
            params![enc(&TaskState::Merged)?],
            |row| row.get(0),
        )?;
        let regressed: i64 = conn.query_row(
            "SELECT COUNT(DISTINCT task_id) FROM task_events WHERE event LIKE ?1",
            params!["%\"type\":\"outcome_regression\"%"],
            |row| row.get(0),
        )?;
        Ok((merged.max(0) as usize, regressed.max(0) as usize))
    }

    /// The A2 scope-drift aggregate: per `tasks.repo`,
    /// `(tasks with at least one ScopeDriftDetected event, total tasks)`.
    /// The event match reuses [`Store::outcome_stats`]'s compact-JSON
    /// convention (`"type":"scope_drift_detected"`); the DISTINCT-task_id
    /// subquery counts a drifted task once however many drift rounds it
    /// took. Drift rate is the planner-quality lever (docs/specs/12A §4):
    /// every drifted task burns a full re-plan cycle the scope gate could
    /// have tightened away at `approve`. Repos with tasks always appear
    /// (the LEFT JOIN keeps zero-drift repos — `0/t` is the honest good
    /// reading); a repo with no tasks has no row at all.
    pub fn drift_stats(&self) -> Result<Vec<(String, usize, usize)>, StoreError> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT t.repo, \
             COUNT(DISTINCT CASE WHEN d.task_id IS NOT NULL THEN t.id END), \
             COUNT(DISTINCT t.id) \
             FROM tasks t \
             LEFT JOIN ( \
               SELECT DISTINCT task_id FROM task_events WHERE event LIKE ?1 \
             ) d ON d.task_id = t.id \
             GROUP BY t.repo ORDER BY t.repo",
        )?;
        let rows = stmt
            .query_map(params!["%\"type\":\"scope_drift_detected\"%"], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?.max(0) as usize,
                    row.get::<_, i64>(2)?.max(0) as usize,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// The M6 exit-criterion instrument: per `tasks.repo`, how many
    /// DISTINCT tasks have a `Merged` event recorded at or after `since` —
    /// the weekly merge rate the milestone target is read against, from the
    /// same timestamped fact [`Store::outcome_stats`] counts cumulatively.
    /// Event match reuses the compact-JSON `"type":"merged"` convention
    /// (see [`Store::outcome_stats`]); DISTINCT task_id means a row counted
    /// once however many merge-shaped events its log carries.
    ///
    /// The window is applied in Rust, not in SQL: `at` is `to_rfc3339`, whose
    /// fractional digits depend on the clock's sub-second value, so a lexical
    /// `>=` would decide a boundary row by how many digits it happened to
    /// print. Rows are merge events — a handful per repo — so parsing them
    /// costs nothing and the comparison is exact. An `at` that will not parse
    /// (a foreign row) is skipped rather than guessed into the window.
    pub fn merged_counts_since(
        &self,
        since: DateTime<Utc>,
    ) -> Result<Vec<(String, usize)>, StoreError> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT t.repo, e.task_id, e.at FROM task_events e \
             JOIN tasks t ON t.id = e.task_id WHERE e.event LIKE ?1",
        )?;
        let rows = stmt
            .query_map(params!["%\"type\":\"merged\"%"], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)? as u64,
                    row.get::<_, String>(2)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        let mut per_repo: std::collections::BTreeMap<String, std::collections::BTreeSet<u64>> =
            Default::default();
        for (repo, task_id, at) in rows {
            let Ok(at) = DateTime::parse_from_rfc3339(&at) else {
                continue;
            };
            if at.with_timezone(&Utc) >= since {
                per_repo.entry(repo).or_default().insert(task_id);
            }
        }
        Ok(per_repo
            .into_iter()
            .map(|(repo, ids)| (repo, ids.len()))
            .collect())
    }

    /// The A8 verification-overhead aggregate: per `tasks.tier` (the serde
    /// names: `Tier1`/`Tier2`/`Tier3`), `(verification tokens,
    /// implementation tokens)` as `SUM(COALESCE(agent_runs.tokens, 0))` —
    /// an unfinished run (NULL usage) contributes zero, never vanishes.
    /// Classification is by the EXACT role strings `start_run` writes in
    /// production:
    ///
    /// | role string                                | bucket         | production site |
    /// |---|---|---|
    /// | `correctness` / `security` / `maintainability` | verification | reviewer names flow into `start_run(task_id, run_id, attempt, &name)` (factory-orchestrator review.rs `dispatch_round`), names validated against `AgentRole::from_name` (factory-agent lib.rs) |
    /// | `user-testing`                                 | verification | black-box user-testing validator (P1.3 slice): a reviewer name in the registry `reviewers` list, dispatched through the SAME `start_run(task_id, run_id, attempt, &name)` as the other reviewers (review.rs `dispatch_round` via `role_launch_and_prompt`) |
    /// | `pr-agent`                                   | verification | advisory PR-review pass, `start_run(task_id, run_id, 1, "pr-agent")` (review.rs) |
    /// | `reviewer`                                   | verification | fallback identity when the registry's `reviewers` list is EMPTY: the watch arm dispatches `cfg.reviewers.first().unwrap_or("reviewer")` (flow.rs), so an unreviewable repo's poll-launched role string is this literal — SQL classifies it, the table owed the row (round-1 finding D3) |
    /// | `planner`                                    | verification | planning/re-plan identity: `run_id factory-task<id>-planner-<seq>` + spec role `"planner"` (flow.rs planning loop / `effective_spec`) — re-plans are what drift burns |
    /// | `implementer`                                | implementation | `start_run(task_id, run_id, attempt, "implementer")` (flow.rs). Fix batches run under the SAME role: red CI moves the task back to `Implementing` (review.rs) and the round is "exactly ONE implementer run" (flow.rs M3 §7) — CI-fix tokens are implementation tokens by grep, not a separate bucket |
    ///
    /// LOUDLY: any role string not in the verification column counts as
    /// implementation — the SQL's ELSE arm is the implementation sum, so a
    /// new role NEVER silently vanishes from the ratio; it lands on the
    /// cheap side until this table classifies it. Rows whose task has no
    /// projected tier (`tasks.tier IS NULL`; tier arrives with
    /// `PlanGenerated`, before any dispatch ever ran) cannot attribute to
    /// a tier and form no row here.
    pub fn overhead_stats(&self) -> Result<Vec<(String, i64, i64)>, StoreError> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
             "SELECT t.tier, \
             SUM(CASE WHEN r.role IN \
               ('planner','correctness','security','maintainability','user-testing','reviewer','pr-agent') \
               THEN COALESCE(r.tokens, 0) ELSE 0 END), \
             SUM(CASE WHEN r.role IN \
               ('planner','correctness','security','maintainability','user-testing','reviewer','pr-agent') \
               THEN 0 ELSE COALESCE(r.tokens, 0) END) \
             FROM agent_runs r JOIN tasks t ON t.id = r.task_id \
             WHERE t.tier IS NOT NULL \
             GROUP BY t.tier ORDER BY t.tier",
        )?;
        let rows = stmt
            .query_map(params![], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    // ---- M3: CI check states (8A §3) ----

    /// Record this poll's check observations for one head: UPSERT keyed
    /// (task, head, name), latest wins — a re-poll replaces stale status,
    /// never duplicates it.
    pub fn record_check_states(
        &self,
        task_id: u64,
        head_sha: &str,
        obs: &[CheckObservation],
    ) -> Result<(), StoreError> {
        let conn = self.conn()?;
        let now = Utc::now().to_rfc3339();
        for ob in obs {
            conn.execute(
                "INSERT INTO check_states \
                 (task_id, head_sha, name, status, conclusion, details_url, observed_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) \
                 ON CONFLICT(task_id, head_sha, name) DO UPDATE SET \
                 status = excluded.status, conclusion = excluded.conclusion, \
                 details_url = excluded.details_url, observed_at = excluded.observed_at",
                params![
                    task_id as i64,
                    head_sha,
                    ob.name,
                    ob.status,
                    ob.conclusion,
                    ob.details_url,
                    now,
                ],
            )?;
        }
        Ok(())
    }

    /// Roll up the required checks for one head against the last recorded
    /// observations (8A §3). `green` iff every required name completed with
    /// `success`; anything else is `failed` (completed + not success) or
    /// `pending` (unfinished or never observed).
    pub fn ci_rollup(
        &self,
        task_id: u64,
        head_sha: &str,
        required: &[String],
    ) -> Result<CiRollup, StoreError> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT name, status, conclusion, details_url FROM check_states \
             WHERE task_id = ?1 AND head_sha = ?2",
        )?;
        let rows = stmt
            .query_map(params![task_id as i64, head_sha], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        drop(stmt);
        let mut rollup = CiRollup::default();
        for name in required {
            match rows.iter().find(|(n, ..)| n == name) {
                // unobserved = pending, not green (8A §3: gate on facts)
                None => {
                    rollup.pending = true;
                    rollup.missing.push(name.clone());
                }
                Some((_, status, conclusion, url)) => {
                    if status != "completed" {
                        rollup.pending = true; // queued / in_progress
                    } else if conclusion.as_deref() != Some("success") {
                        rollup.failed.push(FailedCheck {
                            name: name.clone(),
                            conclusion: conclusion.clone(),
                            url: url.clone(),
                        });
                    }
                }
            }
        }
        rollup.green = rollup.failed.is_empty() && !rollup.pending;
        Ok(rollup)
    }

    // ---- Criterion evidence record (8A §3) ----

    /// Record one bound criterion check's result for one head: UPSERT keyed
    /// (task, head, criterion), latest wins — a re-driven drive re-runs the
    /// checks and overwrites, never duplicates (the `record_check_states`
    /// pattern; 12A recovery). Duplicate criterion text collapses to one row
    /// (the PK); planner guidance already forbids duplicates.
    pub fn record_criterion_check(
        &self,
        task_id: u64,
        head_sha: &str,
        result: &CriterionResult,
    ) -> Result<(), StoreError> {
        let conn = self.conn()?;
        conn.execute(
            "INSERT INTO criterion_checks \
             (task_id, head_sha, criterion, command, status, exit_code, output_tail, ran_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8) \
             ON CONFLICT(task_id, head_sha, criterion) DO UPDATE SET \
             command = excluded.command, status = excluded.status, \
             exit_code = excluded.exit_code, output_tail = excluded.output_tail, \
             ran_at = excluded.ran_at",
            params![
                task_id as i64,
                head_sha,
                result.criterion,
                result.command,
                result.status,
                result.exit_code,
                result.output_tail,
                result.ran_at,
            ],
        )?;
        Ok(())
    }

    /// The recorded criterion checks for one head, in recording order
    /// (insertion order — the drive's execution order; upserts keep the
    /// original row position). Consumed by the reviewer prompt and
    /// `factory status`; `merge_ready` does not consume this record in
    /// this slice (8A §3).
    pub fn criterion_results(
        &self,
        task_id: u64,
        head_sha: &str,
    ) -> Result<Vec<CriterionResult>, StoreError> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT criterion, command, status, exit_code, output_tail, ran_at \
             FROM criterion_checks WHERE task_id = ?1 AND head_sha = ?2 ORDER BY rowid",
        )?;
        let rows = stmt
            .query_map(params![task_id as i64, head_sha], |row| {
                Ok(CriterionResult {
                    criterion: row.get(0)?,
                    command: row.get(1)?,
                    status: row.get(2)?,
                    exit_code: row.get(3)?,
                    output_tail: row.get(4)?,
                    ran_at: row.get(5)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    // ---- M3: reviewer findings (8A §2) ----

    /// Store one finding of a consolidated round; `false` = UNIQUE
    /// (task, head, file, line, class) collision — the dedup that makes
    /// three reviewers reporting one defect produce one work item.
    pub fn insert_finding(
        &self,
        task_id: u64,
        run_id: &str,
        f: &Finding,
    ) -> Result<bool, StoreError> {
        let conn = self.conn()?;
        match conn.execute(
            "INSERT INTO findings \
             (task_id, run_id, reviewer, head_sha, file, line, severity, class, \
              rationale, suggested_fix, created_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                task_id as i64,
                run_id,
                f.reviewer,
                f.head_sha,
                f.file,
                i64::from(f.line),
                enc(&f.severity)?,
                enc(&f.class)?,
                f.rationale,
                f.suggested_fix,
                Utc::now().to_rfc3339(),
            ],
        ) {
            Ok(1) => Ok(true),
            Ok(_) => Ok(false), // single-row insert: unreachable
            Err(e) if is_unique_collision(&e) => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    /// Live findings for one head, oldest first. Rows a human reclassified
    /// to `false_positive` are excluded (the reviewer-accuracy record stays;
    /// the work item goes). Severity/class travel as their serde snake_case
    /// names and are decoded back here, never re-implemented in SQL.
    pub fn findings_for(&self, task_id: u64, head_sha: &str) -> Result<Vec<Finding>, StoreError> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT reviewer, head_sha, file, line, severity, class, rationale, suggested_fix \
             FROM findings \
             WHERE task_id = ?1 AND head_sha = ?2 \
               AND NOT (class = 'false_positive' AND reclassified_by IS NOT NULL) \
             ORDER BY id",
        )?;
        let rows = stmt
            .query_map(params![task_id as i64, head_sha], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, Option<String>>(7)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        rows.into_iter()
            .map(
                |(reviewer, head, file, line, severity, class, rationale, suggested_fix)| {
                    Ok(Finding {
                        reviewer,
                        head_sha: head,
                        file,
                        line: line.max(0) as u32,
                        severity: dec(&severity)?,
                        class: dec(&class)?,
                        rationale,
                        suggested_fix,
                    })
                },
            )
            .collect()
    }

    /// Findings still holding the round open for this head: `Finding::blocks`
    /// runs in Rust over `findings_for` — the blocking predicate lives ONLY
    /// in factory-core (single source of truth, never duplicated in SQL).
    pub fn open_blocking_count(&self, task_id: u64, head_sha: &str) -> Result<usize, StoreError> {
        Ok(self
            .findings_for(task_id, head_sha)?
            .iter()
            .filter(|f| f.blocks())
            .count())
    }

    /// Human reclassification of one finding (e.g. to `false_positive`,
    /// 8A §2): rewrites `class` and stamps `reclassified_by`; `false` = no
    /// such id.
    pub fn reclassify_finding(
        &self,
        finding_id: i64,
        class: FindingClass,
        actor: &str,
    ) -> Result<bool, StoreError> {
        let conn = self.conn()?;
        let changed = conn.execute(
            "UPDATE findings SET class = ?2, reclassified_by = ?3 WHERE id = ?1",
            params![finding_id, enc(&class)?, actor],
        )?;
        Ok(changed == 1)
    }

    // ---- M3: verdicts + security gate (8A §3/§5) ----

    /// Bind one reviewer verdict to its run; `false` = run_id already
    /// recorded (UNIQUE) — replaying a crashed round re-records safely.
    pub fn record_verdict(
        &self,
        task_id: u64,
        run_id: &str,
        reviewer: &str,
        head_sha: &str,
        approved: bool,
    ) -> Result<bool, StoreError> {
        let conn = self.conn()?;
        match conn.execute(
            "INSERT INTO review_verdicts \
             (task_id, run_id, reviewer, head_sha, approved, created_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                task_id as i64,
                run_id,
                reviewer,
                head_sha,
                i64::from(approved),
                Utc::now().to_rfc3339(),
            ],
        ) {
            Ok(1) => Ok(true),
            Ok(_) => Ok(false), // single-row insert: unreachable
            Err(e) if is_unique_collision(&e) => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    /// Every required reviewer's LATEST verdict on THIS head is an approval:
    /// a missing verdict is not an approval (8A §3 — the gate never advances
    /// on silence), an approval for an older head does not carry over, and a
    /// later `changes` verdict from the same reviewer clears its earlier
    /// approval for the same head (the reviewer's last word is its word).
    pub fn reviewers_approved(
        &self,
        task_id: u64,
        head_sha: &str,
        reviewers: &[String],
    ) -> Result<bool, StoreError> {
        let conn = self.conn()?;
        for name in reviewers {
            let approved: Option<i64> = conn
                .query_row(
                    "SELECT approved FROM review_verdicts \
                     WHERE task_id = ?1 AND head_sha = ?2 AND reviewer = ?3 \
                     ORDER BY id DESC LIMIT 1",
                    params![task_id as i64, head_sha, name],
                    |row| row.get(0),
                )
                .optional()?;
            if approved != Some(1) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Raise a security escalation awaiting a human (8A §5); `false` =
    /// duplicate (task, head, trigger) — re-polls never spam the gate.
    pub fn raise_security_escalation(
        &self,
        task_id: u64,
        head_sha: &str,
        trigger: &str,
        finding_id: Option<i64>,
    ) -> Result<bool, StoreError> {
        let conn = self.conn()?;
        match conn.execute(
            "INSERT INTO security_escalations \
             (task_id, head_sha, trigger, finding_id, created_at) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                task_id as i64,
                head_sha,
                trigger,
                finding_id,
                Utc::now().to_rfc3339()
            ],
        ) {
            Ok(1) => Ok(true),
            Ok(_) => Ok(false), // single-row insert: unreachable
            Err(e) if is_unique_collision(&e) => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    /// One aggregated Discord packet per (task, head) security scan
    /// (14A v2.1): a scan raises one escalation row PER trigger, but a
    /// human gets ONE message — the body lists every unacked trigger at
    /// this head, what each trigger class means, and how to ack. Called
    /// once after a scan loop, never inside it. Re-running for the same
    /// head refreshes a still-`pending` row in place; a row already
    /// posted/resolved is left alone (its message is history).
    pub fn notify_security_scan(&self, task_id: u64, head_sha: &str) -> Result<(), StoreError> {
        let conn = self.conn()?;
        let (repo, pr_url, prompt): (String, Option<String>, String) = conn.query_row(
            "SELECT repo, pr_url, prompt FROM tasks WHERE id = ?1",
            params![task_id as i64],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        let mut stmt = conn.prepare(
            "SELECT DISTINCT trigger FROM security_escalations \
             WHERE task_id = ?1 AND head_sha = ?2 AND acked_by IS NULL ORDER BY id",
        )?;
        let triggers: Vec<String> = stmt
            .query_map(params![task_id as i64, head_sha], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        if triggers.is_empty() {
            // Fully acked (or never raised): nothing to say — and a
            // packet that was queued but never posted must not post now.
            conn.execute(
                "UPDATE notifications SET status = 'resolved', resolved_at = ?2 \
                 WHERE task_id = ?1 AND kind = ?3 \
                   AND dedup_key = ?4 AND status = 'pending'",
                params![
                    task_id as i64,
                    Utc::now().to_rfc3339(),
                    NOTIFY_SECURITY,
                    format!("notify:{task_id}:sec:{head_sha}")
                ],
            )?;
            return Ok(());
        }
        let (sentence, rollup_lines) = trigger_rollup(&triggers);
        let body = format!(
            "**Problem:** {sentence} — merge blocked until acked.\n\
             {rollup_lines}\n\
             Task: {}\n\
             **Solution:** Ack (button above, reply `ack`, or `factory ack {task_id}`) \
             → triggers closed, task resumes. Ignore → stays blocked.",
            trunc_chars(first_line(&prompt), 120)
        );
        conn.execute(
            "INSERT INTO notifications \
             (task_id, repo, kind, dedup_key, title, body, pr_url, created_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8) \
             ON CONFLICT(dedup_key) DO UPDATE SET \
               title = excluded.title, body = excluded.body \
               WHERE notifications.status = 'pending'",
            params![
                task_id as i64,
                repo,
                NOTIFY_SECURITY,
                format!("notify:{task_id}:sec:{head_sha}"),
                trunc_chars(&format!("Ack security? Task {task_id}: {sentence}"), 256),
                trunc_chars(&body, 3500),
                pr_url,
                Utc::now().to_rfc3339(),
            ],
        )?;
        // One message per security episode, order-independent: if an
        // escalated packet for this episode is somehow already queued
        // (the funnel suppresses the notify-first order), retire it
        // unposted — the aggregated security packet above is the single
        // ack surface. Only PENDING rows retire; a posted packet is
        // history and stays.
        conn.execute(
            "UPDATE notifications SET status = ?2, resolved_at = ?3 \
             WHERE task_id = ?1 AND kind = ?4 AND status = ?5",
            params![
                task_id as i64,
                NOTIFY_RESOLVED,
                Utc::now().to_rfc3339(),
                NOTIFY_ESCALATED,
                NOTIFY_PENDING,
            ],
        )?;
        Ok(())
    }

    /// Security escalations still unacked for this task (any head): the
    /// merge gate counts these first (8A §5).
    pub fn pending_security_escalations(&self, task_id: u64) -> Result<usize, StoreError> {
        let conn = self.conn()?;
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM security_escalations WHERE task_id = ?1 AND acked_by IS NULL",
            params![task_id as i64],
            |row| row.get(0),
        )?;
        Ok(n.max(0) as usize)
    }
    /// Unacked security triggers for a task (any head), oldest first —
    /// the bridge counts these into the packet diagram.
    pub fn unacked_security_triggers(&self, task_id: u64) -> Result<Vec<String>, StoreError> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT trigger FROM security_escalations \
             WHERE task_id = ?1 AND acked_by IS NULL ORDER BY id",
        )?;
        let rows = stmt.query_map(params![task_id as i64], |r| r.get(0))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Human ack (`factory ack <task>`, §8): close every unacked security
    /// escalation of THIS task, stamping the acker and time; returns how
    /// many rows were unblocked.
    pub fn ack_security_escalations(&self, task_id: u64, actor: &str) -> Result<usize, StoreError> {
        let conn = self.conn()?;
        let changed = conn.execute(
            "UPDATE security_escalations SET acked_by = ?1, acked_at = ?2 \
             WHERE task_id = ?3 AND acked_by IS NULL",
            params![actor, Utc::now().to_rfc3339(), task_id as i64],
        )?;
        Ok(changed)
    }

    /// The task's original prompt (14A v2 daemon planning drive): the
    /// `tasks` row carries it from genesis; the planner prompt is built
    /// from storage, never from a caller's memory.
    pub fn task_prompt(&self, task_id: u64) -> Result<String, StoreError> {
        let conn = self.conn()?;
        conn.query_row(
            "SELECT prompt FROM tasks WHERE id = ?1",
            params![task_id as i64],
            |row| row.get(0),
        )
        .map_err(StoreError::from)
    }

    // ---- Discord bridge outbox + answers (14A) ----

    /// `factory ack` semantics shared by CLI and bridge (14A §5): ack all
    /// pending security escalations; if the task sits `Escalated`, resume
    /// it with the same `m3:resume:` dedup ladder the CLI has always used.
    /// Returns the number acked (0 = nothing was pending, no resume).
    pub fn ack_security_and_resume(&self, task_id: u64, actor: &str) -> Result<usize, StoreError> {
        let acked = self.ack_security_escalations(task_id, actor)?;
        if acked == 0 {
            return Ok(0);
        }
        if self.project(task_id)?.state != TaskState::Escalated {
            return Ok(acked);
        }
        let resumes = self
            .replay(task_id)?
            .iter()
            .filter(|r| matches!(r.event, TaskEvent::EscalationResume))
            .count();
        self.record(
            task_id,
            &TaskEvent::EscalationResume,
            &format!("m3:resume:{task_id}:{}", resumes + 1),
        )?;
        Ok(acked)
    }

    /// Due outbox rows for the bridge drain, oldest first. A row is due
    /// when it is `pending` and its backoff has elapsed (or it never ran).
    pub fn pending_notifications(&self, limit: usize) -> Result<Vec<NotificationRow>, StoreError> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT {NOTIFICATION_COLS} FROM notifications \
             WHERE status = ?1 AND (next_attempt_at IS NULL OR next_attempt_at <= ?2) \
             ORDER BY id LIMIT ?3"
        ))?;
        let rows = stmt
            .query_map(
                params![NOTIFY_PENDING, Utc::now().to_rfc3339(), limit as i64],
                map_notification_row,
            )?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Posted notifications awaiting a resolution sweep (bridge checks the
    /// task's current state against each row's kind, 14A §5).
    pub fn sent_notifications(&self) -> Result<Vec<NotificationRow>, StoreError> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT {NOTIFICATION_COLS} FROM notifications WHERE status = ?1 ORDER BY id"
        ))?;
        let rows = stmt
            .query_map(params![NOTIFY_SENT], map_notification_row)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Notifications of one kind for one task, ANY status, oldest first —
    /// the PR-confirm stage's one-shot marker (15A §5.2): a
    /// `foreman_pr_confirm` row (pending, sent, or resolved) means the
    /// task already carries its packet; the stage never re-packets. No
    /// status filter: a resolved packet still marks the task.
    pub fn foreman_notifications_for(
        &self,
        kind: &str,
        task_id: u64,
    ) -> Result<Vec<NotificationRow>, StoreError> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT {NOTIFICATION_COLS} FROM notifications \
             WHERE kind = ?1 AND task_id = ?2 ORDER BY id"
        ))?;
        let rows = stmt
            .query_map(params![kind, task_id as i64], map_notification_row)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Reply routing: the `sent` notification a Discord thread belongs to.
    pub fn notification_by_thread(
        &self,
        thread_id: &str,
    ) -> Result<Option<NotificationRow>, StoreError> {
        let conn = self.conn()?;
        conn.query_row(
            &format!(
                "SELECT {NOTIFICATION_COLS} FROM notifications \
                 WHERE discord_thread_id = ?1 ORDER BY id DESC LIMIT 1"
            ),
            params![thread_id],
            map_notification_row,
        )
        .optional()
        .map_err(StoreError::from)
    }

    /// Button routing: the notification a Discord message carries
    /// (buttons live on the parent-channel message, replies in its
    /// thread — two lookups, one row).
    pub fn notification_by_message(
        &self,
        message_id: &str,
    ) -> Result<Option<NotificationRow>, StoreError> {
        let conn = self.conn()?;
        conn.query_row(
            &format!(
                "SELECT {NOTIFICATION_COLS} FROM notifications \
                 WHERE discord_message_id = ?1 ORDER BY id DESC LIMIT 1"
            ),
            params![message_id],
            map_notification_row,
        )
        .optional()
        .map_err(StoreError::from)
    }

    /// Record a successful post: message + thread IDs land in the same
    /// write, so a crash between post and record re-drains as `pending`
    /// and the UNIQUE dedup is the only guard against a duplicate thread
    /// (accepted: Discord has no idempotency key here; see 14A §6).
    pub fn mark_notification_sent(
        &self,
        id: u64,
        message_id: &str,
        thread_id: &str,
    ) -> Result<(), StoreError> {
        let conn = self.conn()?;
        conn.execute(
            "UPDATE notifications SET status = ?1, discord_message_id = ?2, \
             discord_thread_id = ?3, sent_at = ?4 WHERE id = ?5",
            params![
                NOTIFY_SENT,
                message_id,
                thread_id,
                Utc::now().to_rfc3339(),
                id as i64
            ],
        )?;
        Ok(())
    }

    /// Back a failed drain attempt off (bridge-owned schedule): attempts
    /// are counted, `next_attempt_at` gates the next due poll. The row
    /// stays `pending` forever — an unconfigured repo channel is loud in
    /// the bridge log, never a silent drop (14A §4).
    pub fn bump_notification_attempt(&self, id: u64, delay_secs: i64) -> Result<(), StoreError> {
        let conn = self.conn()?;
        let next = (Utc::now() + TimeDelta::seconds(delay_secs)).to_rfc3339();
        conn.execute(
            "UPDATE notifications SET attempts = attempts + 1, next_attempt_at = ?1 \
             WHERE id = ?2",
            params![next, id as i64],
        )?;
        Ok(())
    }

    /// Terminal bridge state: resolved message posted (or attempted) and
    /// buttons stripped. Reply routing still resolves the thread so late
    /// replies get the already-resolved notice instead of a fresh append.
    pub fn mark_notification_resolved(&self, id: u64) -> Result<(), StoreError> {
        let conn = self.conn()?;
        conn.execute(
            "UPDATE notifications SET status = ?1, resolved_at = ?2 WHERE id = ?3",
            params![NOTIFY_RESOLVED, Utc::now().to_rfc3339(), id as i64],
        )?;
        Ok(())
    }

    /// Persist a human answer (CLI text or Discord thread reply) beside
    /// the log: the planner transcript seed reads these rows (14A §4).
    pub fn record_task_answer(
        &self,
        task_id: u64,
        question: &str,
        answer: &str,
        actor: &str,
    ) -> Result<(), StoreError> {
        let conn = self.conn()?;
        conn.execute(
            "INSERT INTO task_answers (task_id, question, answer, actor, at) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                task_id as i64,
                trunc_chars(question, 2000),
                trunc_chars(answer, 8000),
                actor,
                Utc::now().to_rfc3339()
            ],
        )?;
        Ok(())
    }

    /// All stored Q&A for a task, oldest first — the planner transcript.
    pub fn task_answers(&self, task_id: u64) -> Result<Vec<(String, String)>, StoreError> {
        let conn = self.conn()?;
        let mut stmt = conn
            .prepare("SELECT question, answer FROM task_answers WHERE task_id = ?1 ORDER BY id")?;
        let rows = stmt
            .query_map(params![task_id as i64], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// The flow site that parsed the planner verdict holds the real
    /// questions; `record_in` only saw `AskPending { run_id }`. Enrich the
    /// newest still-pending answer packet for the task with that text
    /// before the bridge drains it (14A §3). Returns rows updated.
    pub fn enrich_answer_packet(
        &self,
        task_id: u64,
        title: &str,
        body: &str,
    ) -> Result<usize, StoreError> {
        let conn = self.conn()?;
        let id: Option<i64> = conn
            .query_row(
                "SELECT id FROM notifications WHERE task_id = ?1 AND kind = ?2 \
                 AND status = ?3 ORDER BY id DESC LIMIT 1",
                params![task_id as i64, NOTIFY_ANSWER, NOTIFY_PENDING],
                |row| row.get(0),
            )
            .optional()?;
        let Some(id) = id else {
            return Ok(0);
        };
        let changed = conn.execute(
            "UPDATE notifications SET body = ?1, title = ?2 WHERE id = ?3",
            params![trunc_chars(body, 3500), trunc_chars(title, 256), id],
        )?;
        Ok(changed)
    }

    // ---- M3: head reconciliation + side-effect markers ----

    /// Current PR head: `tasks.pr_number` + the LAST `PrCreated`/`PrUpdated`
    /// in the task log (the log is the head's source of truth, contract §0).
    /// `None` pre-PR.
    pub fn latest_head(&self, task_id: u64) -> Result<Option<(u64, String)>, StoreError> {
        let conn = self.conn()?;
        let pr_number: Option<i64> = conn
            .query_row(
                "SELECT pr_number FROM tasks WHERE id = ?1",
                params![task_id as i64],
                |row| row.get::<_, Option<i64>>(0),
            )
            .optional()?
            .flatten();
        let Some(pr_number) = pr_number else {
            return Ok(None); // no PR yet => no head to watch
        };
        let mut stmt =
            conn.prepare("SELECT event FROM task_events WHERE task_id = ?1 ORDER BY seq DESC")?;
        let raws = stmt
            .query_map(params![task_id as i64], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        drop(stmt);
        for raw in raws {
            match serde_json::from_str::<TaskEvent>(&raw)? {
                TaskEvent::PrCreated { head_sha, .. } | TaskEvent::PrUpdated { head_sha } => {
                    return Ok(Some((pr_number.max(0) as u64, head_sha)));
                }
                _ => continue,
            }
        }
        Ok(None)
    }

    /// Mark the merge-ready PR comment posted for this head (check-exists
    /// before create: a crash after posting must not re-post on restart).
    pub fn set_ready_posted(&self, task_id: u64, head_sha: &str) -> Result<(), StoreError> {
        let conn = self.conn()?;
        conn.execute(
            "UPDATE tasks SET ready_posted_sha = ?2 WHERE id = ?1",
            params![task_id as i64, head_sha],
        )?;
        Ok(())
    }

    /// The head the merge-ready comment was last posted for (`None` = never).
    pub fn ready_posted_sha(&self, task_id: u64) -> Result<Option<String>, StoreError> {
        let conn = self.conn()?;
        conn.query_row(
            "SELECT ready_posted_sha FROM tasks WHERE id = ?1",
            params![task_id as i64],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()?
        .ok_or_else(|| StoreError::Sql(format!("no such task: {task_id}")))
    }

    /// Newest `escalations` row id for this task (`None` = never escalated).
    pub fn latest_escalation_id(&self, task_id: u64) -> Result<Option<i64>, StoreError> {
        let conn = self.conn()?;
        let id: Option<i64> = conn
            .query_row(
                "SELECT MAX(id) FROM escalations WHERE task_id = ?1",
                params![task_id as i64],
                |row| row.get::<_, Option<i64>>(0),
            )
            .optional()?
            .flatten();
        Ok(id)
    }

    /// The escalation whose packet was already posted as a PR comment
    /// (`None` = nothing posted — post the newest instead).
    pub fn escalation_commented_id(&self, task_id: u64) -> Result<Option<i64>, StoreError> {
        let conn = self.conn()?;
        conn.query_row(
            "SELECT escalation_commented_id FROM tasks WHERE id = ?1",
            params![task_id as i64],
            |row| row.get::<_, Option<i64>>(0),
        )
        .optional()?
        .ok_or_else(|| StoreError::Sql(format!("no such task: {task_id}")))
    }

    /// Mark an escalation's packet posted (dedup memory for the comment
    /// side effect).
    pub fn set_escalation_commented(
        &self,
        task_id: u64,
        escalation_id: i64,
    ) -> Result<(), StoreError> {
        let conn = self.conn()?;
        conn.execute(
            "UPDATE tasks SET escalation_commented_id = ?2 WHERE id = ?1",
            params![task_id as i64, escalation_id],
        )?;
        Ok(())
    }

    /// Test support: overwrite the stored projection `state` directly.
    /// Production code NEVER calls this; tests use it to exercise the
    /// drift shapes where the stored row and the replay disagree (the
    /// board bug under repair) without driving a full lifecycle.
    /// `#[doc(hidden)]` (round-2 item 13): this is an apply-bypassing
    /// UPDATE on a protected crate — public only so sibling-crate tests
    /// can reach it; it is deliberately absent from the documented API
    /// surface a new caller would discover.
    #[doc(hidden)]
    pub fn forge_task_state(&self, id: u64, state: &TaskState) -> Result<(), StoreError> {
        let conn = self.conn()?;
        let n = conn.execute(
            "UPDATE tasks SET state = ?1 WHERE id = ?2",
            params![enc(state)?, id as i64],
        )?;
        if n == 0 {
            return Err(StoreError::Sql(format!("no task #{id}")));
        }
        Ok(())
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

    // ---- Foreman (15A): heartbeat, observations, control, episodes,
    // diagnoses, Q&A, acts ----

    /// Liveness stamp (15A §9): the foreman writes this each tick; the
    /// daemon compares the newest stamp against 3× the foreman tick and
    /// enqueues one `foreman_silent` per staleness episode. Single row
    /// (id = 1), upserted — never a growing history.
    pub fn foreman_heartbeat_write(&self) -> Result<(), StoreError> {
        let conn = self.conn()?;
        conn.execute(
            "INSERT INTO foreman_heartbeat (id, ts) VALUES (1, ?1) \
             ON CONFLICT(id) DO UPDATE SET ts = excluded.ts",
            params![Utc::now().to_rfc3339()],
        )?;
        Ok(())
    }

    /// Newest heartbeat stamp — the raw rfc3339 string the accessor wrote
    /// (the file's stored-timestamp convention), `None` before the first
    /// tick.
    pub fn foreman_heartbeat_latest(&self) -> Result<Option<String>, StoreError> {
        let conn = self.conn()?;
        conn.query_row(
            "SELECT ts FROM foreman_heartbeat WHERE id = 1",
            params![],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(StoreError::from)
    }

    /// Observation upsert: a NEW `(trigger, task_id, signature)` key
    /// inserts and returns `true`; a re-observation refreshes `detail`+`at`
    /// and returns `false`. The watcher re-derives every tick (15A §9), so
    /// the row always reflects the newest observation — and the refreshed
    /// `at` keeps it inside `foreman_observations_since` windows.
    pub fn foreman_record_observation(
        &self,
        trigger: &str,
        task_id: Option<u64>,
        signature: &str,
        detail: &str,
    ) -> Result<bool, StoreError> {
        let conn = self.conn()?;
        let now = Utc::now().to_rfc3339();
        match conn.execute(
            "INSERT INTO foreman_observations (trigger, task_id, signature, detail, at) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![trigger, task_id.map(|v| v as i64), signature, detail, now],
        ) {
            Ok(_) => Ok(true),
            Err(e) if is_unique_collision(&e) => {
                conn.execute(
                    "UPDATE foreman_observations SET detail = ?1, at = ?2 \
                     WHERE trigger = ?3 AND COALESCE(task_id, 0) = COALESCE(?4, 0) \
                       AND signature = ?5",
                    params![detail, now, trigger, task_id.map(|v| v as i64), signature],
                )?;
                Ok(false)
            }
            Err(e) => Err(e.into()),
        }
    }

    /// Observations at or after the raw rfc3339 cutoff `since`, oldest
    /// first (`to_rfc3339` stamps compare chronologically as strings).
    pub fn foreman_observations_since(
        &self,
        since: &str,
    ) -> Result<Vec<ForemanObservation>, StoreError> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT id, trigger, task_id, signature, detail, at FROM foreman_observations \
             WHERE at >= ?1 ORDER BY at, id",
        )?;
        let rows = stmt
            .query_map(params![since], map_foreman_observation)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Foreman control knob (15A §10 budget overrides and service flags),
    /// upserted by key.
    pub fn foreman_set_control(&self, k: &str, v: &str) -> Result<(), StoreError> {
        let conn = self.conn()?;
        conn.execute(
            "INSERT INTO foreman_control (k, v) VALUES (?1, ?2) \
             ON CONFLICT(k) DO UPDATE SET v = excluded.v",
            params![k, v],
        )?;
        Ok(())
    }

    /// Current value of a control knob, `None` when never set.
    pub fn foreman_get_control(&self, k: &str) -> Result<Option<String>, StoreError> {
        let conn = self.conn()?;
        conn.query_row(
            "SELECT v FROM foreman_control WHERE k = ?1",
            params![k],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(StoreError::from)
    }

    /// Open an episode for a cluster — idempotent: an existing
    /// `cluster_key` returns its id and keeps the stored title/task_ids
    /// (the watcher re-derives clusters every tick, 15A §9; re-opening
    /// must never duplicate or reset). `task_ids` stores as a JSON array
    /// (the file's list-column convention). New episodes start `open`.
    pub fn foreman_open_episode(
        &self,
        cluster_key: &str,
        title: &str,
        task_ids: &[u64],
    ) -> Result<u64, StoreError> {
        let conn = self.conn()?;
        let now = Utc::now().to_rfc3339();
        conn.execute(
            "INSERT INTO foreman_episodes \
             (cluster_key, title, task_ids, status, created_at, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6) \
             ON CONFLICT(cluster_key) DO NOTHING",
            params![
                cluster_key,
                title,
                serde_json::to_string(task_ids)?,
                "open",
                now.clone(),
                now
            ],
        )?;
        let id: i64 = conn.query_row(
            "SELECT id FROM foreman_episodes WHERE cluster_key = ?1",
            params![cluster_key],
            |row| row.get(0),
        )?;
        Ok(id.max(0) as u64)
    }

    /// One episode row, `None` when the id is unknown.
    pub fn foreman_get_episode(&self, id: u64) -> Result<Option<ForemanEpisode>, StoreError> {
        let conn = self.conn()?;
        let raw = conn
            .query_row(
                "SELECT id, cluster_key, title, task_ids, status, packet_msg_id, \
                 created_at, updated_at FROM foreman_episodes WHERE id = ?1",
                params![id as i64],
                map_foreman_episode_raw,
            )
            .optional()?;
        raw.map(foreman_episode_from_row).transpose()
    }

    /// Episodes in `status`, insertion order — the watcher's per-stage
    /// worklist.
    pub fn foreman_episodes_by_status(
        &self,
        status: &str,
    ) -> Result<Vec<ForemanEpisode>, StoreError> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT id, cluster_key, title, task_ids, status, packet_msg_id, \
             created_at, updated_at FROM foreman_episodes WHERE status = ?1 ORDER BY id",
        )?;
        let rows = stmt
            .query_map(params![status], map_foreman_episode_raw)?
            .collect::<Result<Vec<_>, _>>()?;
        rows.into_iter().map(foreman_episode_from_row).collect()
    }

    /// Lifecycle transition; stamps `updated_at` so staleness reads off
    /// the row itself.
    pub fn foreman_update_episode_status(&self, id: u64, status: &str) -> Result<(), StoreError> {
        let conn = self.conn()?;
        conn.execute(
            "UPDATE foreman_episodes SET status = ?1, updated_at = ?2 WHERE id = ?3",
            params![status, Utc::now().to_rfc3339(), id as i64],
        )?;
        Ok(())
    }

    /// The Discord message id carrying this episode's cluster packet
    /// (15A §6), once the bridge has posted it.
    pub fn foreman_set_episode_packet(&self, id: u64, msg_id: &str) -> Result<(), StoreError> {
        let conn = self.conn()?;
        conn.execute(
            "UPDATE foreman_episodes SET packet_msg_id = ?1 WHERE id = ?2",
            params![msg_id, id as i64],
        )?;
        Ok(())
    }

    /// One diagnosis run's record (15A §3.3/§9): `verdict` and `usage` are
    /// stored JSON as given — `usage` follows `factory_core::budget::Usage`
    ///'s serialized shape, which `foreman_tokens_spent_since` sums;
    /// `trace_path` points at the (redacted) run trace.
    #[allow(clippy::too_many_arguments)]
    pub fn foreman_record_diagnosis(
        &self,
        episode_id: Option<u64>,
        question_id: Option<u64>,
        kind: &str,
        verdict: &str,
        usage: &str,
        trace_path: Option<&str>,
    ) -> Result<u64, StoreError> {
        let conn = self.conn()?;
        conn.execute(
            "INSERT INTO foreman_diagnoses \
             (episode_id, question_id, kind, verdict, usage, trace_path, at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                episode_id.map(|v| v as i64),
                question_id.map(|v| v as i64),
                kind,
                verdict,
                usage,
                trace_path,
                Utc::now().to_rfc3339()
            ],
        )?;
        Ok(conn.last_insert_rowid().max(0) as u64)
    }

    /// Diagnoses recorded at or after `since` — the §10 daily diagnosis
    /// budget counts these per window.
    pub fn foreman_diagnosis_count_since(&self, since: &str) -> Result<u64, StoreError> {
        let conn = self.conn()?;
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM foreman_diagnoses WHERE at >= ?1",
            params![since],
            |row| row.get(0),
        )?;
        Ok(n.max(0) as u64)
    }

    /// Tokens spent by diagnoses at or after `since`: each row's `usage`
    /// JSON contributes its `tokens` (the `factory_core::budget::Usage`
    /// shape the record accessor stores).
    pub fn foreman_tokens_spent_since(&self, since: &str) -> Result<u64, StoreError> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare("SELECT usage FROM foreman_diagnoses WHERE at >= ?1")?;
        let raws = stmt
            .query_map(params![since], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        let mut total: u64 = 0;
        for raw in raws {
            let usage: Usage = serde_json::from_str(&raw)
                .map_err(|e| StoreError::Sql(format!("bad foreman_diagnoses.usage JSON: {e}")))?;
            total = total.saturating_add(usage.tokens);
        }
        Ok(total)
    }

    /// Diagnosis rows whose stored `verdict` JSON CONTAINS `key`,
    /// newest-first — the act engine's (15A §5) verdict lookup. The
    /// `foreman_diagnoses` table has no verdict-key column (the envelope
    /// IS the row's payload), so the lookup is a LIKE against the row's
    /// OWN serialization: `verdict LIKE '%' || ?1 || '%'`. That is a
    /// coarse prefilter with a pinned caveat: a key that is a substring
    /// of another row's JSON over-matches, and a key containing LIKE
    /// wildcards (`%`/`_`) over-matches too — the caller re-parses the
    /// envelope and matches `verdict.cluster_key` EXACTLY (mismatch =
    /// skip), so over-matches are filtered in Rust, never acted on.
    /// Verdict keys are kebab-case by contract (`prompts/foreman.md`),
    /// so the wildcard case is tamper-only. Only `kind = 'cluster'` rows
    /// are candidates (Q&A rows never carry a cluster verdict).
    pub fn foreman_diagnoses_for_cluster_key(
        &self,
        key: &str,
        limit: i64,
    ) -> Result<Vec<ForemanDiagnosisRow>, StoreError> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT id, episode_id, question_id, kind, verdict, usage, trace_path, at \
             FROM foreman_diagnoses \
             WHERE kind = 'cluster' AND verdict LIKE '%' || ?1 || '%' \
             ORDER BY id DESC LIMIT ?2",
        )?;
        let rows = stmt
            .query_map(params![key, limit], |row| {
                Ok(ForemanDiagnosisRow {
                    id: row.get::<_, i64>(0)?.max(0) as u64,
                    episode_id: row.get::<_, Option<i64>>(1)?.map(|v| v.max(0) as u64),
                    question_id: row.get::<_, Option<i64>>(2)?.map(|v| v.max(0) as u64),
                    kind: row.get(3)?,
                    verdict: row.get(4)?,
                    usage: row.get(5)?,
                    trace_path: row.get(6)?,
                    at: row.get(7)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Audit rows for one episode — the act stage's replay-idempotency
    /// marker (15A §5): count > 0 = the episode has been through the act
    /// stage, skip. No new episode status is written; the audit trail
    /// IS the marker.
    pub fn foreman_acts_count_for_episode(&self, episode_id: u64) -> Result<i64, StoreError> {
        let conn = self.conn()?;
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM foreman_acts WHERE episode_id = ?1",
            params![episode_id as i64],
            |row| row.get(0),
        )?;
        Ok(n.max(0))
    }

    /// Audit rows of this verb on this task, all-time, in the act
    /// engine's JSON form: `act LIKE '%"verb":"<verb>"%'`. The §5.4 caps
    /// must count the engine's OWN executed acts, whose `act` column is
    /// the pinned JSON (`{"verb":"resume",…}`) — the exact-match
    /// [`Store::foreman_acts_count`] cannot see them (it answers bare
    /// verb rows, the human/CLI form). The two forms are disjoint, so a
    /// cap sums both. Verbs are the fixed `ForemanVerb` wire names
    /// (never user input), so the LIKE pattern is injection-free; the
    /// closing quote keeps `resume` from matching a longer verb name.
    pub fn foreman_acts_count_for_verb(&self, task_id: u64, verb: &str) -> Result<u64, StoreError> {
        let conn = self.conn()?;
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM foreman_acts \
             WHERE task_id = ?1 AND act LIKE '%\"verb\":\"' || ?2 || '\"%'",
            params![task_id as i64, verb],
            |row| row.get(0),
        )?;
        Ok(n.max(0) as u64)
    }

    /// Every audit row for one episode, oldest-first — the audit read
    /// (tests, status tooling): engine rows carry the JSON `act` shape,
    /// `verdict_excerpt` the root-cause head, `event_dedup` "" when the
    /// act appended no task event (infra healing).
    pub fn foreman_acts_for_episode(
        &self,
        episode_id: u64,
    ) -> Result<Vec<ForemanActRow>, StoreError> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT id, episode_id, task_id, act, verdict_excerpt, event_dedup, at \
             FROM foreman_acts WHERE episode_id = ?1 ORDER BY id",
        )?;
        let rows = stmt
            .query_map(params![episode_id as i64], |row| {
                Ok(ForemanActRow {
                    id: row.get::<_, i64>(0)?.max(0) as u64,
                    episode_id: row.get::<_, Option<i64>>(1)?.map(|v| v.max(0) as u64),
                    task_id: row.get::<_, i64>(2)?.max(0) as u64,
                    act: row.get(3)?,
                    verdict_excerpt: row.get(4)?,
                    event_dedup: row.get(5)?,
                    at: row.get(6)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Act audit totals for `factory foreman status` (15A §5):
    /// `(executed, deferred)` rows in `foreman_acts`, ALL-TIME — the
    /// §5.4 caps and the audit trail are all-time by design, so the
    /// status line is too. The outcome is read from the engine's JSON
    /// `act` column (LIKE against the row's own serialization — the same
    /// discipline as [`Store::foreman_diagnoses_for_cluster_key`]);
    /// bare-verb rows carry no outcome marker and count in neither arm.
    pub fn foreman_acts_counts(&self) -> Result<(u64, u64), StoreError> {
        let conn = self.conn()?;
        let (executed, deferred): (i64, i64) = conn.query_row(
            "SELECT \
               COALESCE(SUM(CASE WHEN act LIKE '%\"outcome\":\"executed\"%' THEN 1 ELSE 0 END), 0), \
               COALESCE(SUM(CASE WHEN act LIKE '%\"outcome\":\"deferred\"%' THEN 1 ELSE 0 END), 0) \
             FROM foreman_acts",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        Ok((executed.max(0) as u64, deferred.max(0) as u64))
    }

    /// A Q&A request (15A §7): Discord Q&A writes `surface` = the bridge
    /// surface with the channel/thread `ctx`; `factory ask` writes actor
    /// `cli:<actor>`. Starts `pending` for the watcher's next tick.
    pub fn foreman_record_question(
        &self,
        actor: &str,
        surface: &str,
        task_id: Option<u64>,
        text: &str,
        ctx: &str,
    ) -> Result<u64, StoreError> {
        let conn = self.conn()?;
        conn.execute(
            "INSERT INTO foreman_questions (actor, surface, task_id, text, ctx, status, at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                actor,
                surface,
                task_id.map(|v| v as i64),
                text,
                ctx,
                "pending",
                Utc::now().to_rfc3339()
            ],
        )?;
        Ok(conn.last_insert_rowid().max(0) as u64)
    }

    /// Pending questions, oldest first — the watcher's Q&A worklist
    /// (15A §7).
    pub fn foreman_pending_questions(
        &self,
        limit: i64,
    ) -> Result<Vec<ForemanQuestion>, StoreError> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT id, actor, surface, task_id, text, ctx, status, at \
             FROM foreman_questions WHERE status = 'pending' ORDER BY id LIMIT ?1",
        )?;
        let rows = stmt
            .query_map(params![limit], map_foreman_question)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Record the answer and flip the question to `answered` in one call:
    /// the bridge posts it to the originating thread (the question's
    /// `ctx`), the CLI prints it (15A §7).
    pub fn foreman_answer_question(
        &self,
        question_id: u64,
        text: &str,
        source: &str,
    ) -> Result<(), StoreError> {
        let conn = self.conn()?;
        conn.execute(
            "INSERT INTO foreman_answers (question_id, text, source, at) \
             VALUES (?1, ?2, ?3, ?4)",
            params![question_id as i64, text, source, Utc::now().to_rfc3339()],
        )?;
        conn.execute(
            "UPDATE foreman_questions SET status = 'answered' WHERE id = ?1",
            params![question_id as i64],
        )?;
        Ok(())
    }

    /// The answers for one question, insertion order (`id` asc) — the
    /// CLI's `factory ask` poll read (15A §7): the pinned cross-unit
    /// shape the answer path and its consumers code against.
    pub fn foreman_answers_for(&self, question_id: u64) -> Result<Vec<ForemanAnswer>, StoreError> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT id, question_id, text, source, at FROM foreman_answers \
             WHERE question_id = ?1 ORDER BY id",
        )?;
        let rows = stmt
            .query_map(params![question_id as i64], map_foreman_answer)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Answers recorded at or after the raw rfc3339 cutoff `since` —
    /// the status line's "answered today" counter (the same
    /// UTC-midnight window boundary the §10 diagnosis budget reads).
    pub fn foreman_answers_count_since(&self, since: &str) -> Result<u64, StoreError> {
        let conn = self.conn()?;
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM foreman_answers WHERE at >= ?1",
            params![since],
            |row| row.get(0),
        )?;
        Ok(n.max(0) as u64)
    }

    /// The §5 audit trail: one row per act, with the verdict excerpt that
    /// justified it and the `task_events` dedup key the act was appended
    /// under (`foreman:`-prefixed, idempotent under replay).
    pub fn foreman_record_act(
        &self,
        episode_id: Option<u64>,
        task_id: u64,
        act: &str,
        verdict_excerpt: &str,
        event_dedup: &str,
    ) -> Result<u64, StoreError> {
        let conn = self.conn()?;
        conn.execute(
            "INSERT INTO foreman_acts \
             (episode_id, task_id, act, verdict_excerpt, event_dedup, at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                episode_id.map(|v| v as i64),
                task_id as i64,
                act,
                verdict_excerpt,
                event_dedup,
                Utc::now().to_rfc3339()
            ],
        )?;
        Ok(conn.last_insert_rowid().max(0) as u64)
    }

    /// Acts of this kind on this task, all-time — the §5.4 anti-loop caps
    /// (resumes/task, splits/task) count these.
    pub fn foreman_acts_count(&self, task_id: u64, act: &str) -> Result<u64, StoreError> {
        let conn = self.conn()?;
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM foreman_acts WHERE task_id = ?1 AND act = ?2",
            params![task_id as i64, act],
            |row| row.get(0),
        )?;
        Ok(n.max(0) as u64)
    }

    /// Standalone outbox enqueue for foreman notifications (15A §6): the
    /// foreman and the daemon's liveness watchdog post packets no task
    /// transition creates, so `record_in`'s private enqueue never sees
    /// them. Row shape matches `enqueue_notification` exactly (status
    /// defaults `pending`, packet text truncated embed-safe). `task_id`
    /// `None` stores 0 — the column is NOT NULL and no task owns id 0.
    /// `repo` — the bridge's channel-routing key — resolves from the task
    /// when `task_id` names one, else falls back to `ctx` (the caller's
    /// routing context; a repo with no configured channel stays pending in
    /// the bridge, loudly). `dedup_key` is unique per call: packet-level
    /// dedup belongs to the caller (episodes, liveness episodes).
    pub fn foreman_enqueue_notification(
        &self,
        kind: &str,
        task_id: Option<u64>,
        body: &str,
        ctx: &str,
    ) -> Result<u64, StoreError> {
        let conn = self.conn()?;
        let repo: String = match task_id {
            Some(id) => conn
                .query_row(
                    "SELECT repo FROM tasks WHERE id = ?1",
                    params![id as i64],
                    |row| row.get::<_, String>(0),
                )
                .optional()?
                .unwrap_or_else(|| ctx.to_string()),
            None => ctx.to_string(),
        };
        let title = match kind {
            NOTIFY_FOREMAN_CLUSTER => "Foreman cluster packet",
            NOTIFY_FOREMAN_PR_CONFIRM => "Foreman: PR confirmation needed",
            NOTIFY_MERGE_CONFIRM => "Merge confirmation needed",
            NOTIFY_FOREMAN_SILENT => "Foreman liveness alert",
            NOTIFY_FOREMAN_ANSWER => "Foreman answer",
            NOTIFY_FOREMAN_CLOSEOUT => "Foreman close-out",
            _ => "Foreman notification",
        };
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let nanos = Utc::now().timestamp_nanos_opt().unwrap_or(0);
        let dedup_key = format!(
            "foreman:{kind}:{}:{nanos}:{}",
            task_id.unwrap_or(0),
            SEQ.fetch_add(1, Ordering::Relaxed)
        );
        conn.execute(
            "INSERT INTO notifications \
             (task_id, repo, kind, dedup_key, title, body, pr_url, plan_version_id, created_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                task_id.unwrap_or(0) as i64,
                repo,
                kind,
                dedup_key,
                trunc_chars(title, 256),
                trunc_chars(body, 3500),
                Option::<String>::None,
                Option::<i64>::None,
                Utc::now().to_rfc3339()
            ],
        )?;
        Ok(conn.last_insert_rowid().max(0) as u64)
    }

    /// Resolve a foreman notification (episode closed, liveness recovered,
    /// answer delivered): mirrors `mark_notification_resolved` — terminal
    /// status + stamp, thread routing still resolves.
    pub fn foreman_resolve_notification(&self, id: u64) -> Result<(), StoreError> {
        self.mark_notification_resolved(id)
    }
}

// ---- foreman row helpers ----

fn map_foreman_observation(row: &rusqlite::Row<'_>) -> rusqlite::Result<ForemanObservation> {
    Ok(ForemanObservation {
        id: row.get::<_, i64>(0)?.max(0) as u64,
        trigger: row.get(1)?,
        task_id: row.get::<_, Option<i64>>(2)?.map(|v| v.max(0) as u64),
        signature: row.get(3)?,
        detail: row.get(4)?,
        at: row.get(5)?,
    })
}

fn map_foreman_question(row: &rusqlite::Row<'_>) -> rusqlite::Result<ForemanQuestion> {
    Ok(ForemanQuestion {
        id: row.get::<_, i64>(0)?.max(0) as u64,
        actor: row.get(1)?,
        surface: row.get(2)?,
        task_id: row.get::<_, Option<i64>>(3)?.map(|v| v.max(0) as u64),
        text: row.get(4)?,
        ctx: row.get(5)?,
        status: row.get(6)?,
        at: row.get(7)?,
    })
}

fn map_foreman_answer(row: &rusqlite::Row<'_>) -> rusqlite::Result<ForemanAnswer> {
    Ok(ForemanAnswer {
        id: row.get::<_, i64>(0)?.max(0) as u64,
        question_id: row.get::<_, i64>(1)?.max(0) as u64,
        text: row.get(2)?,
        source: row.get(3)?,
        at: row.get(4)?,
    })
}

/// Raw column tuple for `foreman_episodes` (id, cluster_key, title,
/// task_ids_json, status, packet_msg_id, created_at, updated_at); the
/// alias keeps the map/from-row signatures under clippy's complexity lint.
type ForemanEpisodeRaw = (
    i64,
    String,
    String,
    String,
    String,
    Option<String>,
    String,
    String,
);

/// Raw `foreman_episodes` column tuple — the JSON `task_ids` is parsed out
/// of band, the file's pattern for JSON columns (collect raw, parse in
/// `StoreError` context, as `findings_all` and `latest_plan` do).
fn map_foreman_episode_raw(row: &rusqlite::Row<'_>) -> rusqlite::Result<ForemanEpisodeRaw> {
    Ok((
        row.get::<_, i64>(0)?,
        row.get::<_, String>(1)?,
        row.get::<_, String>(2)?,
        row.get::<_, String>(3)?,
        row.get::<_, String>(4)?,
        row.get::<_, Option<String>>(5)?,
        row.get::<_, String>(6)?,
        row.get::<_, String>(7)?,
    ))
}

fn foreman_episode_from_row(
    (id, cluster_key, title, task_ids_json, status, packet_msg_id, created_at, updated_at):
        ForemanEpisodeRaw,
) -> Result<ForemanEpisode, StoreError> {
    Ok(ForemanEpisode {
        id: id.max(0) as u64,
        cluster_key,
        title,
        task_ids: serde_json::from_str(&task_ids_json)?,
        status,
        packet_msg_id,
        created_at,
        updated_at,
    })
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
        duration_secs: row.get(11)?,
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
        if is_unique_collision(&e) {
            return Ok(false); // UNIQUE(dedup_key) collision, nothing stored
        }
        return Err(e.into());
    }
    let task = load_task(conn, task_id)?;
    let prev_state = task.state;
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
    enqueue_notification(conn, task_id, prev_state, &next, event)?;
    Ok(true)
}

/// Char-bound truncation for packet text: embed bodies cap at 4096 chars,
/// and a park packet is a decision aid, not a dump — the full artifact
/// (plan row, PR) stays one link away (14A §3).
fn trunc_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let head: String = s.chars().take(max.saturating_sub(1)).collect();
        format!("{head}…")
    }
}

/// First non-empty line, trimmed — the one-line task context every
/// packet carries instead of a prompt dump.
fn first_line(s: &str) -> &str {
    s.lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim()
}

/// Plan subject for packet titles: the body's `# heading` (mirrors the
/// orchestrator's plan_title semantics), else its first prose line.
fn packet_subject(body: &str) -> String {
    if let Some(line) = body.lines().find(|l| l.starts_with("# ")) {
        let t = line[2..].trim();
        if !t.is_empty() && t != "Plan" {
            return trunc_chars(t, 110);
        }
    }
    let prose = body
        .lines()
        .find(|l| !l.trim().is_empty() && !l.trim_start().starts_with('#'))
        .unwrap_or("");
    trunc_chars(prose.trim(), 110)
}

/// First `keep` string items of a JSON string array, joined, plus the
/// hidden remainder count for a `+N more` tail.
fn json_array_head(raw: &str, keep: usize) -> (String, usize) {
    let v: serde_json::Value = serde_json::from_str(raw).unwrap_or(serde_json::Value::Null);
    let serde_json::Value::Array(a) = &v else {
        return (String::new(), 0);
    };
    let mut shown = String::new();
    let mut n = 0usize;
    for item in a {
        if n >= keep {
            break;
        }
        if let Some(s) = item.as_str() {
            if !shown.is_empty() {
                shown.push_str(", ");
            }
            shown.push_str(s);
            n += 1;
        }
    }
    (shown, a.len().saturating_sub(n))
}

/// Human one-liners for an escalated packet, keyed on the Debug name the
/// funnel stored. Unknown reasons fall back to the raw name.
fn escalation_short(raw: &str) -> String {
    match raw {
        "LoopCap" => "review loop cap".into(),
        "BudgetCap" => "budget exhausted".into(),
        "ResultsGate" => "spend gate".into(),
        "SecurityFinding" => "security finding".into(),
        "ScopeDriftUnresolved" => "scope drift".into(),
        "ReviewerDisagreement" => "reviewer disagreement".into(),
        "InfraFault" => "infra faults".into(),
        "PrClosedUnmerged" => "PR closed unmerged".into(),
        "FactoryMergeGuard" => "factory merge guard".into(),
        other => other.to_string(),
    }
}

fn escalation_problem(raw: &str) -> String {
    match raw {
        "LoopCap" => "Review loop hit the 3-round cap with blocking findings still open.".into(),
        "BudgetCap" => "Budget exhausted before the task finished.".into(),
        "ResultsGate" => {
            "Spend crossed the tier threshold with no PR open — large spend must produce a result."
                .into()
        }
        "SecurityFinding" => "Security findings are blocking merge until acked.".into(),
        "ScopeDriftUnresolved" => {
            "Implementation drifted outside the approved plan and the delta was not approved."
                .into()
        }
        "ReviewerDisagreement" => "Reviewers could not converge on a verdict.".into(),
        "InfraFault" => "Infrastructure faults exhausted the retry bound.".into(),
        "PrClosedUnmerged" => "The watched PR was closed without merging.".into(),
        "FactoryMergeGuard" => {
            "The PR was merged on the factory's own repo; merge closeout requires human confirmation.".into()
        }
        other => format!("Escalated ({other})."),
    }
}

fn escalation_solution(raw: &str, task_id: u64) -> String {
    match raw {
        "ResultsGate" => {
            "Open the PR for the task branch, then Resume (resume without a result re-parks). Or Abandon to resubmit smaller.".into()
        }
        "SecurityFinding" => format!(
            "Ack the security escalations (button on the security packet, reply `ack`, or `factory ack {task_id}`), or Abandon."
        ),
        "PrClosedUnmerged" => "Reopen or replace the PR, then Resume. Or Abandon.".into(),
        "FactoryMergeGuard" => format!(
            "Confirm merge (`factory merge-confirm {task_id}` or button), Resume to apply the closeout, or Abandon to leave the row."
        ),
        _ => "Resume → daemon retries from the parked state. Abandon → task ends. `factory takeover` drives it by hand.".into(),
    }
}

/// Directory pattern for a touched file: first two path segments plus
/// the recursive wildcard, or the file itself when shallower.
fn path_pattern(path: &str) -> String {
    let mut segs = path.split('/');
    let first = segs.next().unwrap_or("");
    match segs.next() {
        Some(second) if !second.is_empty() => format!("{first}/{second}/**"),
        _ => path.to_string(),
    }
}

/// Roll a scan's per-file triggers into a one-sentence count plus grouped
/// lines: path triggers collapse by directory pattern (never per file),
/// secrets/findings/escalations stay individual because they are the
/// actionable specifics. Returns (sentence, lines).
fn trigger_rollup(triggers: &[String]) -> (String, String) {
    let mut secret_lines = Vec::new();
    let mut finding_lines = Vec::new();
    let mut escalate_lines = Vec::new();
    let mut other_lines = Vec::new();
    let mut path_groups = std::collections::BTreeMap::new();
    let (mut n_secret, mut n_path, mut n_auth, mut n_finding, mut n_escalate, mut n_other) =
        (0usize, 0usize, 0usize, 0usize, 0usize, 0usize);
    for t in triggers {
        if let Some(rest) = t.strip_prefix("secret_in_diff:") {
            n_secret += 1;
            secret_lines.push(format!("- secret-shaped line `{rest}` in diff"));
        } else if let Some(path) = t.strip_prefix("protected_path:") {
            n_path += 1;
            let label = format!("protected path `{}`", path_pattern(path));
            *path_groups.entry(label).or_insert(0usize) += 1;
        } else if let Some(path) = t.strip_prefix("auth_crypto_path:") {
            n_auth += 1;
            let label = format!("auth/crypto path `{}`", path_pattern(path));
            *path_groups.entry(label).or_insert(0usize) += 1;
        } else if let Some(rest) = t.strip_prefix("finding:") {
            n_finding += 1;
            finding_lines.push(format!("- reviewer finding `{rest}`"));
        } else if let Some(role) = t.strip_prefix("escalate:") {
            n_escalate += 1;
            escalate_lines.push(format!("- reviewer escalated: {role}"));
        } else {
            n_other += 1;
            other_lines.push(format!("- `{t}`"));
        }
    }
    let mut parts = Vec::new();
    if n_secret > 0 {
        parts.push(format!("{n_secret} secret-shaped line(s)"));
    }
    if n_path > 0 {
        parts.push(format!("{n_path} protected-path touch(es)"));
    }
    if n_auth > 0 {
        parts.push(format!("{n_auth} auth/crypto-path touch(es)"));
    }
    if n_finding > 0 {
        parts.push(format!("{n_finding} reviewer finding(s)"));
    }
    if n_escalate > 0 {
        parts.push(format!("{n_escalate} reviewer escalation(s)"));
    }
    if n_other > 0 {
        parts.push(format!("{n_other} other trigger(s)"));
    }
    let sentence = parts.join(", ");
    let mut lines = Vec::new();
    lines.extend(secret_lines);
    lines.extend(finding_lines);
    lines.extend(escalate_lines);
    for (label, n) in &path_groups {
        lines.push(format!("- {label} ×{n} file(s)"));
    }
    lines.extend(other_lines);
    if lines.len() > 10 {
        let extra = lines.len() - 10;
        lines.truncate(10);
        lines.push(format!("+{extra} more trigger(s)"));
    }
    (sentence, lines.join("\n"))
}

/// Park-time packet enqueue (14A §2): called inside `record_in`'s
/// transaction AFTER the projection update, so a rejected transition or a
/// dedup collision writes no packet and a committed park always has one.
/// Only three events park a task with packet data available in-store:
/// `AskPending` (questions themselves are enriched later by the flow site
/// that holds the verdict — see `enrich_answer_packet`), `PlanGenerated`
/// into `AwaitingPlanApproval` (the plan row is the packet), and
/// `Escalated`. Scope-drift/protected-path re-parks ride the
/// `PlanGenerated` that immediately follows them in the same drive.
fn enqueue_notification(
    conn: &Connection,
    task_id: u64,
    prev: TaskState,
    next: &Task,
    event: &TaskEvent,
) -> Result<(), StoreError> {
    let (kind, dedup_key, plan_version_id, escalated_reason) = match event {
        TaskEvent::AskPending { .. }
            if next.state == TaskState::AwaitingAnswer && prev != TaskState::AwaitingAnswer =>
        {
            let seq: i64 = conn.query_row(
                "SELECT COALESCE(MAX(seq), 0) FROM task_events WHERE task_id = ?1",
                params![task_id as i64],
                |row| row.get(0),
            )?;
            (
                NOTIFY_ANSWER,
                format!("notify:{task_id}:answer:{seq}"),
                None,
                None,
            )
        }
        TaskEvent::PlanGenerated {
            plan_version_id, ..
        } if next.state == TaskState::AwaitingPlanApproval => (
            NOTIFY_PLAN,
            format!("notify:{task_id}:plan:{plan_version_id}"),
            Some(*plan_version_id),
            None,
        ),
        TaskEvent::Escalated { reason }
            if next.state == TaskState::Escalated && prev != TaskState::Escalated =>
        {
            // One message per security episode: both call sites enqueue
            // the aggregated security packet (notify_security_scan)
            // BEFORE appending Escalated{SecurityFinding}, so a live
            // (pending/sent, unresolved) security packet for this task
            // already is the ack surface — a second generic escalated
            // packet would post a duplicate thread for the same decision
            // (task 45: messages 1582598710079000597 + 1582598712394522685
            // for one ack). Other reasons, and a SecurityFinding whose
            // security packet already resolved (acked), keep theirs.
            if *reason == factory_core::event::EscalationReason::SecurityFinding {
                let has_live_security: bool = conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM notifications \
                     WHERE task_id = ?1 AND kind = ?2 AND status IN (?3, ?4))",
                    params![task_id as i64, NOTIFY_SECURITY, NOTIFY_PENDING, NOTIFY_SENT],
                    |row| row.get(0),
                )?;
                if has_live_security {
                    return Ok(());
                }
            }
            let seq: i64 = conn.query_row(
                "SELECT COALESCE(MAX(seq), 0) FROM task_events WHERE task_id = ?1",
                params![task_id as i64],
                |row| row.get(0),
            )?;
            let (kind, prefix) =
                if *reason == factory_core::event::EscalationReason::FactoryMergeGuard {
                    (NOTIFY_MERGE_CONFIRM, "merge_confirm")
                } else {
                    (NOTIFY_ESCALATED, "escalated")
                };
            (
                kind,
                format!("notify:{task_id}:{prefix}:{seq}"),
                None,
                Some(format!("{reason:?}")),
            )
        }
        _ => return Ok(()),
    };
    let (repo, prompt, pr_url, pr_number): (String, String, Option<String>, Option<i64>) = conn
        .query_row(
            "SELECT repo, prompt, pr_url, pr_number FROM tasks WHERE id = ?1",
            params![task_id as i64],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )?;
    let (title, body) = match kind {
        NOTIFY_ANSWER => (
            format!("Answer needed? Task {task_id}"),
            "**Problem:** Planner asked questions before it can plan.\n\
             **Solution:** Reply in this thread — the daemon re-plans with your answers."
                .to_string(),
        ),
        NOTIFY_PLAN => {
            let plan_id = plan_version_id.unwrap_or(0);
            struct PlanBits {
                body: String,
                tier: String,
                scope: String,
                decls: String,
            }
            let bits = conn
                .query_row(
                    "SELECT body, tier, scope_paths, protected_path_decls \
                     FROM plan_versions WHERE id = ?1",
                    params![plan_id as i64],
                    |row| {
                        Ok(PlanBits {
                            body: row.get(0)?,
                            tier: row.get(1)?,
                            scope: row.get(2)?,
                            decls: row.get(3)?,
                        })
                    },
                )
                .optional()?
                .unwrap_or(PlanBits {
                    body: String::new(),
                    tier: String::new(),
                    scope: String::new(),
                    decls: String::new(),
                });
            let subject = packet_subject(&bits.body);
            let (scope_shown, scope_more) = json_array_head(&bits.scope, 3);
            let (decl_shown, decl_more) = json_array_head(&bits.decls, 2);
            let scope_txt = if scope_shown.is_empty() {
                "no scope paths recorded".to_string()
            } else if scope_more > 0 {
                format!("{scope_shown} (+{scope_more} more)")
            } else {
                scope_shown
            };
            let decl_txt = if decl_shown.is_empty() {
                "none".to_string()
            } else if decl_more > 0 {
                format!("{decl_shown} (+{decl_more} more)")
            } else {
                decl_shown
            };
            (
                format!("Approve plan v{plan_id}? {subject}"),
                format!(
                    "**Problem:** {subject} ({}) — scope: {scope_txt}; protected: {decl_txt}. Blocked on your approval.\n\
                     **Solution:** Approve → daemon implements. Reject → task ends. Reply `changes …` → re-plan with your notes.",
                    bits.tier
                ),
            )
        }
        NOTIFY_MERGE_CONFIRM => {
            let pr = pr_number
                .map(|n| n.to_string())
                .unwrap_or_else(|| "?".into());
            (
                format!("Confirm merge? Task {task_id} — PR #{pr}"),
                format!(
                    "**Problem:** PR #{pr} merged on the factory's own repo; the daemon cannot auto-apply the closeout.\n\
                     **Solution:** Confirm merge (`factory merge-confirm {task_id}` or button), Resume (applies the closeout), or Abandon (leaves the row)."
                ),
            )
        }
        _ => {
            let raw = escalated_reason.as_deref().unwrap_or("Escalated");
            (
                format!("Escalated: task {task_id} — {}", escalation_short(raw)),
                format!(
                    "**Problem:** {} Task: {}\n\
                     **Solution:** {}",
                    escalation_problem(raw),
                    trunc_chars(first_line(&prompt), 140),
                    escalation_solution(raw, task_id)
                ),
            )
        }
    };
    conn.execute(
        "INSERT INTO notifications \
         (task_id, repo, kind, dedup_key, title, body, pr_url, plan_version_id, created_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9) \
         ON CONFLICT(dedup_key) DO NOTHING",
        params![
            task_id as i64,
            repo,
            kind,
            dedup_key,
            trunc_chars(&title, 256),
            trunc_chars(&body, 3500),
            pr_url,
            plan_version_id.map(|v| v as i64),
            Utc::now().to_rfc3339(),
        ],
    )?;
    Ok(())
}

fn map_notification_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<NotificationRow> {
    Ok(NotificationRow {
        id: row.get::<_, i64>(0)?.max(0) as u64,
        task_id: row.get::<_, i64>(1)?.max(0) as u64,
        repo: row.get(2)?,
        kind: row.get(3)?,
        dedup_key: row.get(4)?,
        title: row.get(5)?,
        body: row.get(6)?,
        pr_url: row.get(7)?,
        plan_version_id: row.get::<_, Option<i64>>(8)?.map(|v| v.max(0) as u64),
        status: row.get(9)?,
        attempts: row.get::<_, i64>(10)?.max(0) as u64,
        discord_message_id: row.get(11)?,
        discord_thread_id: row.get(12)?,
    })
}

const NOTIFICATION_COLS: &str = "id, task_id, repo, kind, dedup_key, title, body, \
    pr_url, plan_version_id, status, attempts, discord_message_id, discord_thread_id";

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
             p.protected_path_decls, \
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
                    row.get::<_, String>(5)?,
                    row.get::<_, i64>(6)?,
                ))
            },
        )
        .optional()?;
    let Some((id, hash, body, tier, scope_json, decls_json, approvals)) = raw else {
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
        protected_path_decls: serde_json::from_str(&decls_json)?,
    }))
}

/// UNIQUE (or any PRIMARY KEY) insert collision, the shape dedup keys and
/// dedup constraints all take.
fn is_unique_collision(e: &rusqlite::Error) -> bool {
    matches!(&e,
        rusqlite::Error::SqliteFailure(fe, _) if fe.code == ErrorCode::ConstraintViolation
    )
}

/// Bring an M2-shaped `tasks` table up to date, idempotently:
/// `PRAGMA table_info(tasks)` says what exists, everything in
/// `TASK_ADDED_COLUMNS` that is missing gets its `ALTER TABLE`; the
/// outcome-follow-up loop guard (`tasks.origin_task_id` partial UNIQUE
/// index) is then created if absent. Fresh DBs match the DDL and migrate
/// zero columns; the production DB keeps every existing row (`ALTER TABLE
/// ADD COLUMN` backfills the declared default). Old DBs carry zero non-NULL
/// `origin_task_id` values, so the partial index builds cleanly.
fn migrate_tasks(conn: &Connection) -> Result<(), StoreError> {
    migrate_columns(conn, "tasks", &TASK_ADDED_COLUMNS)?;
    conn.execute_batch(
        "CREATE UNIQUE INDEX IF NOT EXISTS tasks_origin_task_id_uq \
         ON tasks(origin_task_id) WHERE origin_task_id IS NOT NULL",
    )?;
    Ok(())
}

/// Same idempotent `ADD COLUMN` pattern for the `plan_versions` table (M4:
/// `protected_path_decls`, docs/specs/11A §3).
fn migrate_plan_versions(conn: &Connection) -> Result<(), StoreError> {
    migrate_columns(conn, "plan_versions", &PLAN_ADDED_COLUMNS)
}

/// Same idempotent `ADD COLUMN` pattern for `agent_runs` (G12:
/// `duration_secs`, per-run wall-clock). Old rows keep the column's
/// implicit NULL default — unknown, never backfilled as zero.
fn migrate_agent_runs(conn: &Connection) -> Result<(), StoreError> {
    migrate_columns(conn, "agent_runs", &RUN_ADDED_COLUMNS)
}

/// `PRAGMA table_info(<table>)` says what exists; everything in `added` that
/// is missing gets its `ALTER TABLE` (which backfills existing rows with the
/// column's declared default). Idempotent: a fresh DB matches the DDL and
/// migrates zero columns.
fn migrate_columns(
    conn: &Connection,
    table: &str,
    added: &[(&str, &str)],
) -> Result<(), StoreError> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let have: Vec<String> = stmt
        .query_map([], |row| row.get(1))?
        .collect::<Result<_, _>>()?;
    drop(stmt);
    for (name, ddl) in added {
        if !have.iter().any(|c| c == name) {
            match conn.execute(ddl, []) {
                Ok(_) => {}
                // Concurrent first-open race (PR #34 review): another
                // opener added the column between our PRAGMA read and
                // the ALTER — that is success, not a boot failure.
                Err(e) if e.to_string().contains("duplicate column name") => {}
                Err(e) => return Err(e.into()),
            }
        }
    }
    Ok(())
}

/// One-time upgrade cleanup (PR #34 review): pre-2026-12-11 databases
/// carry a `token_mints` table naming per-launch 0400 copies of the
/// daemon PAT. The mint lifecycle is deleted, so an upgraded install
/// cleans up exactly once here: delete every listed credential file
/// (they remain server-side valid until deleted — file deletion is
/// the only revocation a copied PAT ever had), then DROP the table.
/// Fresh installs have no table and no-op.
fn cleanup_legacy_token_mints(conn: &Connection) -> Result<(), StoreError> {
    let exists: Option<String> = conn
        .query_row(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'token_mints'",
            [],
            |r| r.get(0),
        )
        .optional()?;
    if exists.is_none() {
        return Ok(());
    }
    let files: Vec<String> = {
        let mut stmt = conn.prepare("SELECT file FROM token_mints")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        rows.collect::<Result<_, _>>()?
    };
    let mut removed = 0usize;
    for f in &files {
        if std::fs::remove_file(f).is_ok() {
            removed += 1;
        }
    }
    conn.execute("DROP TABLE token_mints", [])?;
    eprintln!(
        "factory-store: legacy token_mints cleanup: deleted {removed}/{} credential file(s), dropped table",
        files.len()
    );
    Ok(())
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

    /// Raw-overwrite a run's `started_at` to `age` ago (the redaction.rs
    /// helper pattern): the duration `finish_run` records is then the
    /// run's own backdated lifetime.
    fn backdate_started(store: &Store, run_id: &str, age: TimeDelta) {
        let at = (Utc::now() - age).to_rfc3339();
        let conn = store.conn().unwrap();
        conn.execute(
            "UPDATE agent_runs SET started_at = ?1 WHERE run_id = ?2",
            params![at, run_id],
        )
        .unwrap();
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
                &[],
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
                &[],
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
            .insert_plan_version(id, "h3", "## Plan v3\n", RiskTier::Tier2, &[], &[], &[])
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
    fn approved_protected_decls_accumulate_across_approved_versions() {
        // M4-review defect 1 regression: judging against the NEWEST approved
        // row alone oscillates — v2 approves `deploy/**`, the next delta
        // carries only `Makefile`, and a still-touched `deploy/**` would
        // re-park forever. The union is the judge.
        let db = TempDb::new("decls-union");
        let store = db.open();
        let id = store.create_task("p", "r").unwrap();
        plan_v1(&store, id);
        store.approve_plan(id, "human").unwrap();
        // Drift round one happens where the real gate runs it: after
        // approval, in Implementing.
        store
            .record(id, &WorktreeCreated { path: "/w".into() }, "wt:1")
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
                    paths: vec!["deploy/run.sh".into()],
                },
                "drift:1",
            )
            .unwrap();
        let v2 = store
            .insert_plan_version(
                id,
                "h2",
                "## Plan v2\n",
                RiskTier::Tier3,
                &["src/a.rs".into(), "deploy/run.sh".into()],
                &["tests pass".into()],
                &["deploy/**".into()],
            )
            .unwrap();
        store
            .record(
                id,
                &PlanGenerated {
                    plan_version_id: v2,
                    hash: "h2".into(),
                    tier: RiskTier::Tier3,
                },
                "plan_generated:1:2",
            )
            .unwrap();
        assert!(store.approve_plan(id, "human").unwrap());
        // Drift round two from the real shape: approve v2, re-enter
        // Implementing, drift again — v3 approves a `Makefile` touch only;
        // WITHOUT the union fix its row alone drops `deploy/**`.
        store
            .record(id, &WorktreeCreated { path: "/w".into() }, "wt:round2")
            .unwrap();
        store
            .record(
                id,
                &ImplementationStarted {
                    run_id: "impl-2".into(),
                },
                "impl:2",
            )
            .unwrap();
        store
            .record(
                id,
                &ScopeDriftDetected {
                    paths: vec!["Makefile".into()],
                },
                "drift:2",
            )
            .unwrap();
        let v3 = store
            .insert_plan_version(
                id,
                "h3",
                "## Plan v3\n",
                RiskTier::Tier3,
                &["src/a.rs".into(), "deploy/run.sh".into(), "Makefile".into()],
                &["tests pass".into()],
                &["Makefile".into()],
            )
            .unwrap();
        store
            .record(
                id,
                &PlanGenerated {
                    plan_version_id: v3,
                    hash: "h3".into(),
                    tier: RiskTier::Tier3,
                },
                "plan_generated:1:3",
            )
            .unwrap();
        assert!(store.approve_plan(id, "human").unwrap());
        assert_eq!(
            store.approved_protected_decls(id).unwrap(),
            vec!["deploy/**".to_string(), "Makefile".to_string()],
            "cumulative union of approved decls, version order"
        );
    }

    #[test]
    fn approve_plan_rejected_transition_rolls_back_approval_row() {
        let db = TempDb::new("approve-rollback");
        let store = db.open();
        let id = store.create_task("p", "r").unwrap();
        // Plan stored while the task is still Received: PlanApproved is illegal.
        store
            .insert_plan_version(id, "h1", "body", RiskTier::Tier2, &[], &[], &[])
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

    #[test]
    fn token_breakdown_separates_per_stage_usage() {
        let db = TempDb::new("token-breakdown");
        let store = db.open();
        let id = store.create_task("p", "r").unwrap();
        // planner / implementer (one completed, one interrupted with NULL
        // usage) / security — the per-stage split `usage()`'s total hides.
        // `started_at` is backdated before each finish (the G12 duration is
        // then the run's own backdated lifetime, ± a second of test wall
        // time); implementer-2 finishes immediately with NULL usage, so it
        // contributes ~zero duration.
        store
            .start_run(id, "factory-task1-planner-1", 1, "planner")
            .unwrap();
        backdate_started(
            &store,
            "factory-task1-planner-1",
            TimeDelta::try_hours(2).unwrap(),
        );
        store
            .finish_run(
                "factory-task1-planner-1",
                RunStatusName::Completed,
                None,
                None,
                Some(1000),
                Some(5),
            )
            .unwrap();
        store
            .start_run(id, "factory-task1-implementer-1", 1, "implementer")
            .unwrap();
        backdate_started(
            &store,
            "factory-task1-implementer-1",
            TimeDelta::try_hours(1).unwrap(),
        );
        store
            .finish_run(
                "factory-task1-implementer-1",
                RunStatusName::Completed,
                None,
                None,
                Some(5000),
                Some(20),
            )
            .unwrap();
        store
            .start_run(id, "factory-task1-implementer-2", 2, "implementer")
            .unwrap();
        store
            .finish_run(
                "factory-task1-implementer-2",
                RunStatusName::Interrupted,
                None,
                None,
                None,
                None,
            )
            .unwrap();
        store
            .start_run(id, "factory-task1-security-1", 1, "security")
            .unwrap();
        backdate_started(
            &store,
            "factory-task1-security-1",
            TimeDelta::try_minutes(30).unwrap(),
        );
        store
            .finish_run(
                "factory-task1-security-1",
                RunStatusName::Completed,
                None,
                None,
                Some(800),
                Some(3),
            )
            .unwrap();
        // The aggregate sees one lump; the breakdown separates the stages.
        assert_eq!(store.usage(id).unwrap().tokens, 6800);
        let bd = store.token_breakdown(id).unwrap();
        assert_eq!(bd.len(), 3, "one row per role");
        // Tokens descending; the NULL-usage interrupted run adds zero tokens
        // and ~zero duration but still counts as an implementer run (2).
        assert_eq!(bd[0].0, "implementer");
        assert_eq!((bd[0].1, bd[0].2, bd[0].4), (5000, 20, 2));
        assert!(
            (3500..=3701).contains(&bd[0].3),
            "1 h backdate + an immediate finish: {}",
            bd[0].3
        );
        assert_eq!(bd[1].0, "planner");
        assert_eq!((bd[1].1, bd[1].2, bd[1].4), (1000, 5, 1));
        assert!(
            (7100..=7301).contains(&bd[1].3),
            "2 h backdate: {}",
            bd[1].3
        );
        assert_eq!(bd[2].0, "security");
        assert_eq!((bd[2].1, bd[2].2, bd[2].4), (800, 3, 1));
        assert!(
            (1700..=1901).contains(&bd[2].3),
            "30 m backdate: {}",
            bd[2].3
        );
        // The usage aggregate carries the same wall clock: the sum over the
        // finished runs (NULL durations coalesce to zero).
        let u = store.usage(id).unwrap();
        assert_eq!(
            u.run_wall_clock_secs as i64,
            bd[0].3 + bd[1].3 + bd[2].3,
            "run_wall_clock_secs is the sum of finished-run durations"
        );
    }

    // ---- M3: CI states, findings, verdicts, escalations, head ----

    use factory_core::finding::Severity;

    /// Scripted Approved → PrOpen with a PR at `head` (same legal sequence
    /// the replay test scripts).
    fn open_pr(store: &Store, id: u64, head: &str) {
        let steps: Vec<TaskEvent> = vec![
            PlanningStarted {
                run_id: "p1".into(),
            },
            PlanGenerated {
                plan_version_id: 1,
                hash: "h1".into(),
                tier: RiskTier::Tier2,
            },
            PlanApproved {
                plan_version_id: 1,
                actor: "human".into(),
            },
            WorktreeCreated { path: "/w".into() },
            ImplementationStarted {
                run_id: "i1".into(),
            },
            PrCreated {
                pr_number: 7,
                head_sha: head.into(),
            },
        ];
        for (i, ev) in steps.iter().enumerate() {
            assert!(
                store.record(id, ev, &format!("pr-step-{i}")).unwrap(),
                "step {i}"
            );
        }
        assert_eq!(store.project(id).unwrap().state, TaskState::PrOpen);
    }

    fn obs(name: &str, status: &str, conclusion: Option<&str>) -> CheckObservation {
        CheckObservation {
            name: name.into(),
            status: status.into(),
            conclusion: conclusion.map(str::to_string),
            details_url: None,
        }
    }

    fn req(names: &[&str]) -> Vec<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    fn finding_at(file: &str, line: u32, severity: Severity, class: FindingClass) -> Finding {
        Finding {
            reviewer: "correctness".into(),
            head_sha: "sha1".into(),
            file: file.into(),
            line,
            severity,
            class,
            rationale: "rationale".into(),
            suggested_fix: None,
        }
    }

    #[test]
    fn check_states_upsert_latest_wins() {
        let db = TempDb::new("check-upsert");
        let store = db.open();
        let id = store.create_task("p", "r").unwrap();
        store
            .record_check_states(
                id,
                "sha1",
                &[obs("fmt", "queued", None), obs("test", "in_progress", None)],
            )
            .unwrap();
        // Re-poll: same names, newer states — replaced, never duplicated.
        store
            .record_check_states(
                id,
                "sha1",
                &[
                    obs("fmt", "completed", Some("success")),
                    obs("test", "completed", Some("success")),
                ],
            )
            .unwrap();
        let rows: i64 = {
            let conn = store.conn().unwrap();
            conn.query_row(
                "SELECT COUNT(*) FROM check_states WHERE task_id = ?1 AND head_sha = 'sha1'",
                rusqlite::params![id as i64],
                |r| r.get(0),
            )
            .unwrap()
        };
        assert_eq!(rows, 2, "UPSERT on (task, head, name), latest wins");
        let rollup = store.ci_rollup(id, "sha1", &req(&["fmt", "test"])).unwrap();
        assert!(rollup.green, "the newer observations replaced the old ones");
    }

    #[test]
    fn ci_rollup_green_pending_red_missing() {
        let db = TempDb::new("rollup");
        let store = db.open();
        let id = store.create_task("p", "r").unwrap();
        let required = req(&["a", "b", "c"]);
        // Never observed => all missing, pending, not green.
        let r = store.ci_rollup(id, "sha1", &required).unwrap();
        assert!(!r.green && r.pending);
        assert_eq!(r.missing, required);
        assert!(r.failed.is_empty());
        // All green.
        store
            .record_check_states(
                id,
                "sha1",
                &[
                    obs("a", "completed", Some("success")),
                    obs("b", "completed", Some("success")),
                    obs("c", "completed", Some("success")),
                ],
            )
            .unwrap();
        let r = store.ci_rollup(id, "sha1", &required).unwrap();
        assert!(r.green && !r.pending && r.failed.is_empty(), "{r:?}");
        // One unfinished => pending, not green, not failed.
        store
            .record_check_states(id, "sha1", &[obs("b", "in_progress", None)])
            .unwrap();
        let r = store.ci_rollup(id, "sha1", &required).unwrap();
        assert!(!r.green && r.pending && r.failed.is_empty(), "{r:?}");
        // Completed without success => red.
        store
            .record_check_states(id, "sha1", &[obs("b", "completed", Some("cancelled"))])
            .unwrap();
        let r = store.ci_rollup(id, "sha1", &required).unwrap();
        assert!(!r.green && !r.pending && r.missing.is_empty(), "{r:?}");
        assert_eq!(r.failed.len(), 1);
        assert_eq!(r.failed[0].name, "b");
        assert_eq!(r.failed[0].conclusion.as_deref(), Some("cancelled"));
        // States recorded for a NEW head do not bless the old one (sha-keyed).
        store
            .record_check_states(id, "sha2", &[obs("a", "completed", Some("success"))])
            .unwrap();
        let r = store.ci_rollup(id, "sha1", &required).unwrap();
        assert!(!r.green, "rollup is per head");
    }

    #[test]
    fn criterion_checks_record_latest_wins_and_filter() {
        let db = TempDb::new("criterion");
        let store = db.open();
        let id = store.create_task("p", "r").unwrap();
        let other = store.create_task("p2", "r").unwrap();
        // No rows ⇒ empty.
        assert!(store.criterion_results(id, "sha1").unwrap().is_empty());
        let pass = CriterionResult {
            criterion: "cargo test green".into(),
            command: "cargo test --workspace".into(),
            status: "pass".into(),
            exit_code: Some(0),
            output_tail: "test result: ok".into(),
            ran_at: "t1".into(),
        };
        store.record_criterion_check(id, "sha1", &pass).unwrap();
        let rows = store.criterion_results(id, "sha1").unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status, "pass");
        assert_eq!(rows[0].exit_code, Some(0));
        assert_eq!(rows[0].ran_at, "t1");
        // Re-record the same (task, head, criterion): latest wins, one row
        // (the re-driven drive overwrites, never duplicates — 12A replay).
        let fail = CriterionResult {
            status: "fail".into(),
            exit_code: Some(1),
            output_tail: "red".into(),
            ran_at: "t2".into(),
            ..pass.clone()
        };
        store.record_criterion_check(id, "sha1", &fail).unwrap();
        let rows = store.criterion_results(id, "sha1").unwrap();
        assert_eq!(rows.len(), 1, "re-record collapses to one row");
        assert_eq!(rows[0].status, "fail");
        assert_eq!(rows[0].ran_at, "t2");
        // Error rows carry no exit code.
        let err = CriterionResult {
            criterion: "launch failed".into(),
            command: "true".into(),
            status: "error".into(),
            exit_code: None,
            output_tail: String::new(),
            ran_at: "t3".into(),
        };
        store.record_criterion_check(id, "sha1", &err).unwrap();
        // Filters by task + head.
        store.record_criterion_check(other, "sha1", &pass).unwrap();
        store.record_criterion_check(id, "sha2", &pass).unwrap();
        assert_eq!(store.criterion_results(id, "sha1").unwrap().len(), 2);
        assert_eq!(store.criterion_results(other, "sha1").unwrap().len(), 1);
        assert_eq!(store.criterion_results(id, "sha2").unwrap().len(), 1);
        assert!(store.criterion_results(other, "sha2").unwrap().is_empty());
    }

    #[test]
    fn findings_dedupe_by_site_and_sha() {
        let db = TempDb::new("finding-dedupe");
        let store = db.open();
        let id = store.create_task("p", "r").unwrap();
        let f = finding_at(
            "src/a.rs",
            10,
            Severity::Blocking,
            FindingClass::BlockingDefect,
        );
        assert!(
            store.insert_finding(id, "run-1", &f).unwrap(),
            "first filing"
        );
        assert!(
            !store.insert_finding(id, "run-2", &f).unwrap(),
            "second reviewer, same site+class+sha = dupe"
        );
        // Same site, different class => a distinct work item.
        let other = finding_at(
            "src/a.rs",
            10,
            Severity::Minor,
            FindingClass::NonBlockingSuggestion,
        );
        assert!(
            store.insert_finding(id, "run-2", &other).unwrap(),
            "class is part of the key"
        );
        // Same site+class on a different head => new row (SHA-bound).
        let mut new_head = f.clone();
        new_head.head_sha = "sha2".into();
        assert!(
            store.insert_finding(id, "run-3", &new_head).unwrap(),
            "head is part of the key"
        );
        assert_eq!(store.findings_for(id, "sha1").unwrap().len(), 2);
        assert_eq!(store.findings_for(id, "sha2").unwrap().len(), 1);
    }

    #[test]
    fn open_blocking_count_uses_finding_blocks() {
        let db = TempDb::new("blocking-count");
        let store = db.open();
        let id = store.create_task("p", "r").unwrap();
        assert_eq!(store.open_blocking_count(id, "sha1").unwrap(), 0);
        store
            .insert_finding(
                id,
                "run-1",
                &finding_at("src/a.rs", 1, Severity::Major, FindingClass::BlockingDefect),
            )
            .unwrap();
        store
            .insert_finding(
                id,
                "run-1",
                &finding_at(
                    "src/b.rs",
                    2,
                    Severity::Info,
                    FindingClass::NonBlockingSuggestion,
                ),
            )
            .unwrap();
        // Suggestion class but severity blocking => blocks via severity.
        store
            .insert_finding(
                id,
                "run-1",
                &finding_at(
                    "src/c.rs",
                    3,
                    Severity::Blocking,
                    FindingClass::NonBlockingSuggestion,
                ),
            )
            .unwrap();
        // Security severity blocks even in suggestion class (8A: security is mechanical).
        store
            .insert_finding(
                id,
                "run-2",
                &finding_at(
                    "src/d.rs",
                    4,
                    Severity::Security,
                    FindingClass::NonBlockingSuggestion,
                ),
            )
            .unwrap();
        // HumanQuestion and false_positive never hold the round open.
        store
            .insert_finding(
                id,
                "run-2",
                &finding_at("src/e.rs", 5, Severity::Major, FindingClass::HumanQuestion),
            )
            .unwrap();
        store
            .insert_finding(
                id,
                "run-2",
                &finding_at("src/f.rs", 6, Severity::Info, FindingClass::FalsePositive),
            )
            .unwrap();
        assert_eq!(
            store.open_blocking_count(id, "sha1").unwrap(),
            3,
            "class BlockingDefect + severity blocking/security, via Finding::blocks"
        );
        // findings_for round-trips severity/class through the serde names.
        let found = store.findings_for(id, "sha1").unwrap();
        assert!(found
            .iter()
            .any(|f| f.severity == Severity::Security && f.file == "src/d.rs"));
        assert_eq!(found.len(), 6, "live rows, oldest first");
    }

    #[test]
    fn reclassify_finding_routes_out_of_the_round() {
        let db = TempDb::new("reclassify");
        let store = db.open();
        let id = store.create_task("p", "r").unwrap();
        store
            .insert_finding(
                id,
                "run-1",
                &finding_at(
                    "src/a.rs",
                    1,
                    Severity::Blocking,
                    FindingClass::BlockingDefect,
                ),
            )
            .unwrap();
        assert_eq!(store.open_blocking_count(id, "sha1").unwrap(), 1);
        let fid: i64 = {
            let conn = store.conn().unwrap();
            conn.query_row(
                "SELECT id FROM findings WHERE task_id = ?1",
                params![id as i64],
                |r| r.get(0),
            )
            .unwrap()
        };
        // Route a false positive to the human record (8A §2): excluded from
        // findings_for, so the round can close.
        assert!(store
            .reclassify_finding(fid, FindingClass::FalsePositive, "human")
            .unwrap());
        assert_eq!(
            store.findings_for(id, "sha1").unwrap().len(),
            0,
            "reclassified-to-FP drops out"
        );
        assert_eq!(store.open_blocking_count(id, "sha1").unwrap(), 0);
        // Reclassify to another class stays live with the new class.
        assert!(store
            .reclassify_finding(fid, FindingClass::HumanQuestion, "human")
            .unwrap());
        let found = store.findings_for(id, "sha1").unwrap();
        assert_eq!(found.len(), 1, "only reclassified-to-FP rows are excluded");
        assert_eq!(found[0].class, FindingClass::HumanQuestion);
        // No such id => false.
        assert!(!store
            .reclassify_finding(fid + 999, FindingClass::FalsePositive, "human")
            .unwrap());
    }

    #[test]
    fn verdicts_replay_safe_and_sha_bound() {
        let db = TempDb::new("verdicts");
        let store = db.open();
        let id = store.create_task("p", "r").unwrap();
        let reviewers = req(&["correctness", "security"]);
        assert!(
            !store.reviewers_approved(id, "sha1", &reviewers).unwrap(),
            "no verdicts yet"
        );
        assert!(store
            .record_verdict(id, "run-c1", "correctness", "sha1", true)
            .unwrap());
        assert!(
            !store
                .record_verdict(id, "run-c1", "correctness", "sha1", true)
                .unwrap(),
            "UNIQUE run_id: replayed round records false"
        );
        assert!(
            !store.reviewers_approved(id, "sha1", &reviewers).unwrap(),
            "missing verdict != approved"
        );
        // Security approves a DIFFERENT head: approvals never carry over.
        assert!(store
            .record_verdict(id, "run-s1", "security", "sha2", true)
            .unwrap());
        assert!(
            !store.reviewers_approved(id, "sha1", &reviewers).unwrap(),
            "wrong head"
        );
        assert!(store
            .record_verdict(id, "run-s2", "security", "sha1", true)
            .unwrap());
        assert!(store.reviewers_approved(id, "sha1", &reviewers).unwrap());
        // A changes-requested verdict for the same reviewer clears approval.
        assert!(store
            .record_verdict(id, "run-c2", "correctness", "sha1", false)
            .unwrap());
        assert!(!store.reviewers_approved(id, "sha1", &reviewers).unwrap());
    }

    #[test]
    fn security_escalation_raise_pending_ack() {
        let db = TempDb::new("sec-esc");
        let store = db.open();
        let id = store.create_task("p", "r").unwrap();
        let other = store.create_task("q", "r").unwrap();
        assert_eq!(store.pending_security_escalations(id).unwrap(), 0);
        assert!(store
            .raise_security_escalation(id, "sha1", "secret_in_diff", Some(1))
            .unwrap());
        assert!(
            !store
                .raise_security_escalation(id, "sha1", "secret_in_diff", Some(1))
                .unwrap(),
            "same (task, head, trigger) is a dupe"
        );
        assert!(store
            .raise_security_escalation(id, "sha1", "protected_path", None)
            .unwrap());
        assert!(
            store
                .raise_security_escalation(id, "sha2", "secret_in_diff", None)
                .unwrap(),
            "new head is new news"
        );
        assert!(store
            .raise_security_escalation(other, "sha9", "auth_crypto_path", None)
            .unwrap());
        assert_eq!(
            store.pending_security_escalations(id).unwrap(),
            3,
            "any head"
        );
        assert_eq!(store.pending_security_escalations(other).unwrap(), 1);
        // `factory ack <task>` (§8): only THIS task's rows unblock.
        assert_eq!(store.ack_security_escalations(id, "human").unwrap(), 3);
        assert_eq!(store.pending_security_escalations(id).unwrap(), 0);
        assert_eq!(
            store.pending_security_escalations(other).unwrap(),
            1,
            "other task untouched"
        );
        assert_eq!(
            store.ack_security_escalations(id, "human").unwrap(),
            0,
            "already acked"
        );
        assert_eq!(store.ack_security_escalations(other, "human").unwrap(), 1);
        assert_eq!(store.pending_security_escalations(other).unwrap(), 0);
    }

    #[test]
    fn ask_pending_enqueues_answer_packet_once() {
        let db = TempDb::new("notify-answer");
        let store = db.open();
        let id = store.create_task("build the thing", "discordmod").unwrap();
        store
            .record(
                id,
                &TaskEvent::PlanningStarted {
                    run_id: "r1".into(),
                },
                "planning_started:r1",
            )
            .unwrap();
        assert!(store.pending_notifications(10).unwrap().is_empty());
        assert!(store
            .record(
                id,
                &TaskEvent::AskPending {
                    run_id: "r1".into()
                },
                "ask_pending:r1"
            )
            .unwrap());
        let pending = store.pending_notifications(10).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].kind, NOTIFY_ANSWER);
        assert_eq!(pending[0].repo, "discordmod");
        assert!(pending[0].body.contains("**Problem:** Planner asked"));
        // Dedup collision on the event appends nothing — and no packet.
        assert!(!store
            .record(
                id,
                &TaskEvent::AskPending {
                    run_id: "r1".into()
                },
                "ask_pending:r1"
            )
            .unwrap());
        assert_eq!(store.pending_notifications(10).unwrap().len(), 1);
        // Flow enrichment replaces the placeholder body with real questions.
        assert_eq!(
            store
                .enrich_answer_packet(
                    id,
                    "Answer needed? Task 7: 1 question(s)",
                    "Q: which cache?\nA: pending"
                )
                .unwrap(),
            1
        );
        let pending = store.pending_notifications(10).unwrap();
        assert!(pending[0].body.contains("which cache?"));
        assert!(
            pending[0].title.contains("Answer needed?"),
            "{}",
            pending[0].title
        );
    }

    #[test]
    fn plan_generated_enqueues_plan_packet_with_body() {
        let db = TempDb::new("notify-plan");
        let store = db.open();
        let id = store.create_task("p", "factory").unwrap();
        store
            .record(
                id,
                &TaskEvent::PlanningStarted {
                    run_id: "r1".into(),
                },
                "planning_started:r1",
            )
            .unwrap();
        let plan_id = store
            .insert_plan_version(
                id,
                "hash1",
                "# Plan\nDo the thing",
                RiskTier::Tier2,
                &["src/a.rs".into()],
                &["tests pass".into()],
                &[],
            )
            .unwrap();
        assert!(store
            .record(
                id,
                &TaskEvent::PlanGenerated {
                    plan_version_id: plan_id,
                    hash: "hash1".into(),
                    tier: RiskTier::Tier2,
                },
                &format!("plan_generated:{id}:{plan_id}")
            )
            .unwrap());
        let pending = store.pending_notifications(10).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].kind, NOTIFY_PLAN);
        assert_eq!(pending[0].plan_version_id, Some(plan_id));
        assert!(
            pending[0].body.contains("Do the thing"),
            "{}",
            pending[0].body
        );
        assert!(
            pending[0].title.contains("Approve plan v"),
            "{}",
            pending[0].title
        );
        assert!(
            pending[0].body.contains("**Problem:**"),
            "{}",
            pending[0].body
        );
        assert!(
            pending[0].body.contains("**Solution:**"),
            "{}",
            pending[0].body
        );
        assert!(pending[0].body.contains("src/a.rs"), "{}", pending[0].body);
    }

    #[test]
    fn factory_merge_guard_park_enqueues_the_merge_confirm_packet() {
        let db = TempDb::new("notify-merge-confirm");
        let store = db.open();
        let id = store.create_task("factory merge", "factory").unwrap();
        open_pr(&store, id, &"a".repeat(40));
        let park = TaskEvent::Escalated {
            reason: factory_core::event::EscalationReason::FactoryMergeGuard,
        };
        assert!(store.record(id, &park, "guard:merge").unwrap());
        let pending = store.pending_notifications(10).unwrap();
        let note = pending
            .iter()
            .find(|n| n.kind == NOTIFY_MERGE_CONFIRM)
            .expect("merge confirm packet");
        assert!(note
            .dedup_key
            .starts_with(&format!("notify:{id}:merge_confirm:")));
        assert!(note.title.contains("PR #7"), "{}", note.title);
        assert!(note.body.contains("PR #7"), "{}", note.body);
        assert!(
            note.body.contains(&format!("factory merge-confirm {id}")),
            "{}",
            note.body
        );
        assert!(note.body.contains("Resume"), "{}", note.body);
        assert!(note.body.contains("Abandon"), "{}", note.body);
        let packet_count = pending
            .iter()
            .filter(|n| n.kind == NOTIFY_MERGE_CONFIRM)
            .count();
        assert!(!store.record(id, &park, "guard:merge").unwrap());
        assert_eq!(
            store
                .pending_notifications(10)
                .unwrap()
                .iter()
                .filter(|n| n.kind == NOTIFY_MERGE_CONFIRM)
                .count(),
            packet_count,
            "a deduped park must not rewrite the packet"
        );

        // Other escalation reasons keep the original packet kind. Use a
        // separate DB because the test helper's dedup keys are not task-scoped.
        let other_db = TempDb::new("notify-merge-confirm-other");
        let other_store = other_db.open();
        let other = other_store.create_task("ordinary park", "factory").unwrap();
        open_pr(&other_store, other, &"b".repeat(40));
        other_store
            .record(
                other,
                &TaskEvent::Escalated {
                    reason: factory_core::event::EscalationReason::LoopCap,
                },
                "guard:loop",
            )
            .unwrap();
        let pending = other_store.pending_notifications(10).unwrap();
        assert!(pending
            .iter()
            .any(|n| n.task_id == other && n.kind == NOTIFY_ESCALATED));
        assert!(!pending
            .iter()
            .any(|n| n.task_id == other && n.kind == NOTIFY_MERGE_CONFIRM));
    }

    #[test]
    fn security_scan_enqueues_one_aggregated_packet_with_context() {
        let db = TempDb::new("notify-esc");
        let store = db.open();
        let id = store.create_task("ship it", "discordmod").unwrap();
        open_pr(&store, id, "aaa");
        // A scan raises one row PER trigger but must post ONE message:
        // raise alone enqueues nothing (v2.1 moved the packet to
        // notify_security_scan, called once after the loop).
        assert!(store
            .raise_security_escalation(id, "aaa", "secret_in_diff:a", None)
            .unwrap());
        assert!(!store
            .raise_security_escalation(id, "aaa", "secret_in_diff:a", None)
            .unwrap());
        assert!(store
            .raise_security_escalation(id, "aaa", "protected_path:x", None)
            .unwrap());
        assert_eq!(store.pending_notifications(10).unwrap().len(), 1);
        store.notify_security_scan(id, "aaa").unwrap();
        // Re-scanning the same head refreshes the pending row in place.
        store.notify_security_scan(id, "aaa").unwrap();
        let pending = store.pending_notifications(10).unwrap();
        assert_eq!(
            pending.len(),
            2,
            "plan (from open_pr) + ONE security: {pending:?}"
        );
        let sec = pending.iter().find(|n| n.kind == NOTIFY_SECURITY).unwrap();
        for needle in [
            "secret-shaped line `a`",
            "protected path `x`",
            "factory ack",
            "**Problem:**",
            "**Solution:**",
        ] {
            assert!(
                sec.body.contains(needle),
                "body lacks {needle}: {}",
                sec.body
            );
        }
        // Concise contract: task context is the prompt's first line only,
        // never a prompt dump.
        assert!(sec.body.contains("Task: ship it"), "{}", sec.body);
        assert!(sec.title.contains("Ack security?"), "{}", sec.title);
        // The escalated packet carries prompt + the human verbs too.
        assert!(store
            .record(
                id,
                &TaskEvent::Escalated {
                    reason: factory_core::event::EscalationReason::LoopCap,
                },
                "escalated:loop"
            )
            .unwrap());
        let esc = store
            .pending_notifications(10)
            .unwrap()
            .into_iter()
            .find(|n| n.kind == NOTIFY_ESCALATED)
            .unwrap();
        assert!(esc.body.contains("3-round cap"), "{}", esc.body);
        assert!(esc.body.contains("ship it"), "{}", esc.body);
        // ack_security_and_resume mirrors `factory ack`: resume from Escalated.
        assert_eq!(store.ack_security_and_resume(id, "discord:42").unwrap(), 2);
        assert_ne!(
            store.project(id).unwrap().state,
            TaskState::Escalated,
            "ack resumes the escalated task"
        );
        // Fully acked head: a later scan posts nothing.
        store.notify_security_scan(id, "aaa").unwrap();
        let after = store.pending_notifications(10).unwrap();
        assert!(!after.iter().any(|n| n.kind == NOTIFY_SECURITY));
    }

    #[test]
    fn security_finding_escalation_posts_one_packet_not_two() {
        let db = TempDb::new("notify-sec-one");
        let store = db.open();
        let id = store.create_task("ship it", "discordmod").unwrap();
        open_pr(&store, id, "aaa");
        // Notify-first (both production call sites): the escalated packet
        // for the same episode must NOT enqueue a second message.
        assert!(store
            .raise_security_escalation(id, "aaa", "secret_in_diff:a", None)
            .unwrap());
        store.notify_security_scan(id, "aaa").unwrap();
        assert!(store
            .record(
                id,
                &TaskEvent::Escalated {
                    reason: factory_core::event::EscalationReason::SecurityFinding,
                },
                "m3:sec:one"
            )
            .unwrap());
        let pending = store.pending_notifications(10).unwrap();
        assert!(
            pending.iter().any(|n| n.kind == NOTIFY_SECURITY),
            "security packet present: {pending:?}"
        );
        assert!(
            !pending.iter().any(|n| n.kind == NOTIFY_ESCALATED),
            "no second escalated packet for the same episode: {pending:?}"
        );
        // Ack + resume, then the head fully acks: notify retires the
        // pending security packet and a FRESH SecurityFinding escalation
        // gets its escalated packet back (no live security surface left).
        assert_eq!(store.ack_security_and_resume(id, "discord:42").unwrap(), 1);
        store.notify_security_scan(id, "aaa").unwrap();
        assert!(store
            .record(
                id,
                &TaskEvent::Escalated {
                    reason: factory_core::event::EscalationReason::SecurityFinding,
                },
                "m3:sec:two"
            )
            .unwrap());
        assert!(
            store
                .pending_notifications(10)
                .unwrap()
                .iter()
                .any(|n| n.kind == NOTIFY_ESCALATED),
            "acked episode re-escalated: escalated packet present"
        );
    }

    #[test]
    fn security_scan_retires_pending_escalated_packet() {
        let db = TempDb::new("notify-sec-reverse");
        let store = db.open();
        let id = store.create_task("ship it", "discordmod").unwrap();
        open_pr(&store, id, "aaa");
        // Reverse order (defense in depth): escalated packet queued first,
        // the scan that follows must retire it unposted.
        assert!(store
            .record(
                id,
                &TaskEvent::Escalated {
                    reason: factory_core::event::EscalationReason::SecurityFinding,
                },
                "m3:sec:rev"
            )
            .unwrap());
        assert!(store
            .raise_security_escalation(id, "aaa", "secret_in_diff:a", None)
            .unwrap());
        store.notify_security_scan(id, "aaa").unwrap();
        let pending = store.pending_notifications(10).unwrap();
        assert!(
            pending.iter().any(|n| n.kind == NOTIFY_SECURITY),
            "{pending:?}"
        );
        assert!(
            !pending.iter().any(|n| n.kind == NOTIFY_ESCALATED),
            "pending escalated packet retired by the scan: {pending:?}"
        );
    }

    #[test]
    fn task_answers_roundtrip_and_sent_lifecycle() {
        let db = TempDb::new("notify-answers");
        let store = db.open();
        let id = store.create_task("p", "r").unwrap();
        store
            .record_task_answer(id, "q1", "a1", "discord:42")
            .unwrap();
        store.record_task_answer(id, "q2", "a2", "cli").unwrap();
        assert_eq!(
            store.task_answers(id).unwrap(),
            vec![
                ("q1".to_string(), "a1".to_string()),
                ("q2".to_string(), "a2".to_string())
            ]
        );
        store
            .record(
                id,
                &TaskEvent::PlanningStarted {
                    run_id: "r1".into(),
                },
                "planning_started:r1",
            )
            .unwrap();
        store
            .record(
                id,
                &TaskEvent::AskPending {
                    run_id: "r1".into(),
                },
                "ask_pending:r1",
            )
            .unwrap();
        let row = store.pending_notifications(10).unwrap()[0].clone();
        store
            .mark_notification_sent(row.id, "msg1", "thread1")
            .unwrap();
        assert!(store.pending_notifications(10).unwrap().is_empty());
        let sent = store.sent_notifications().unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(
            store.notification_by_thread("thread1").unwrap().unwrap().id,
            row.id
        );
        store.mark_notification_resolved(row.id).unwrap();
        assert!(store.sent_notifications().unwrap().is_empty());
        // Thread routing still resolves after resolution (late-reply notice).
        assert_eq!(
            store
                .notification_by_thread("thread1")
                .unwrap()
                .unwrap()
                .status,
            NOTIFY_RESOLVED
        );
        // Backoff removes a row from the due set.
        let id2 = store.create_task("p2", "r").unwrap();
        store
            .record(
                id2,
                &TaskEvent::PlanningStarted {
                    run_id: "r9".into(),
                },
                "planning_started:r9",
            )
            .unwrap();
        store
            .record(
                id2,
                &TaskEvent::AskPending {
                    run_id: "r9".into(),
                },
                "ask_pending:r9",
            )
            .unwrap();
        let row2 = store.pending_notifications(10).unwrap()[0].clone();
        store.bump_notification_attempt(row2.id, 3600).unwrap();
        assert!(
            store.pending_notifications(10).unwrap().is_empty(),
            "backoff row is not due"
        );
    }

    #[test]
    fn latest_head_follows_pr_updated() {
        let db = TempDb::new("head");
        let store = db.open();
        let id = store.create_task("p", "r").unwrap();
        assert_eq!(store.latest_head(id).unwrap(), None, "no PR yet");
        open_pr(&store, id, "aaa");
        assert_eq!(store.latest_head(id).unwrap().unwrap(), (7, "aaa".into()));
        // A fix push moves the head; the log is the source of truth.
        store
            .record(
                id,
                &PrUpdated {
                    head_sha: "bbb".into(),
                },
                "pr-updated-1",
            )
            .unwrap();
        assert_eq!(store.latest_head(id).unwrap().unwrap(), (7, "bbb".into()));
    }

    #[test]
    fn ready_posted_and_escalation_comment_markers() {
        let db = TempDb::new("markers");
        let store = db.open();
        let id = store.create_task("p", "r").unwrap();
        assert_eq!(store.ready_posted_sha(id).unwrap(), None, "never posted");
        store.set_ready_posted(id, "aaa").unwrap();
        assert_eq!(store.ready_posted_sha(id).unwrap().as_deref(), Some("aaa"));
        store.set_ready_posted(id, "bbb").unwrap();
        assert_eq!(
            store.ready_posted_sha(id).unwrap().as_deref(),
            Some("bbb"),
            "head moves => post again"
        );
        // A head the marker does not carry means the comment must be (re)posted.
        assert_eq!(store.escalation_commented_id(id).unwrap(), None);
        assert_eq!(
            store.latest_escalation_id(id).unwrap(),
            None,
            "never escalated"
        );
        store.write_escalation(id, "loop_cap", "first").unwrap();
        let first = store.latest_escalation_id(id).unwrap().unwrap();
        store.write_escalation(id, "budget", "second").unwrap();
        let second = store.latest_escalation_id(id).unwrap().unwrap();
        assert!(second > first);
        store.set_escalation_commented(id, first).unwrap();
        assert_eq!(store.escalation_commented_id(id).unwrap(), Some(first));
        // Markers die with the row lookup: unknown task is an error.
        assert!(store.ready_posted_sha(first as u64 + 10_000).is_err());
    }

    #[test]
    fn add_ci_rerun_reflected_in_usage() {
        let db = TempDb::new("ci-reruns");
        let store = db.open();
        let id = store.create_task("p", "r").unwrap();
        assert_eq!(store.usage(id).unwrap().ci_reruns, 0);
        store.add_ci_rerun(id).unwrap();
        store.add_ci_rerun(id).unwrap();
        let u = store.usage(id).unwrap();
        assert_eq!(
            u.ci_reruns, 2,
            "budget counts CI re-runs, not a hardcoded 0"
        );
        assert_eq!(u.pr_updates, 0, "separate counter");
        store.add_pr_update(id).unwrap();
        let u = store.usage(id).unwrap();
        assert_eq!((u.ci_reruns, u.pr_updates), (2, 1));
    }

    #[test]
    fn open_migrates_the_m2_task_shape() {
        // The production DB exists: a `tasks` table in the exact M2 shape
        // (no ci_reruns / ready_posted_sha / escalation_commented_id) with
        // a live row must survive Store::open and gain the new columns.
        const OLD_TASKS: &str = "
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
        let db = TempDb::new("migrate");
        // The M4 pre-image of `plan_versions` (no protected_path_decls).
        const OLD_PLAN_VERSIONS: &str = "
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
        let now = Utc::now().to_rfc3339();
        {
            let conn = Connection::open(&db.0).unwrap();
            conn.execute_batch(&format!("{OLD_TASKS}{OLD_PLAN_VERSIONS}"))
                .unwrap();
            conn.execute(
                "INSERT INTO tasks (id, prompt, repo, state, review_round, pr_updates, created_at) \
                 VALUES (1, 'in flight', 'discordmod', 'Received', 0, 3, ?1)",
                params![now],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO plan_versions \
                 (id, task_id, hash, body, tier, scope_paths, acceptance_criteria, created_at) \
                 VALUES (1, 1, 'h1', '## Plan v1\n', 'tier2', '[\"src/a.rs\"]', '[\"tests pass\"]', ?1)",
                params![now],
            )
            .unwrap();
        }
        let store = Store::open(&db.0).expect("open migrates the old shape");
        // Columns exist after migration, with the declared default backfilled.
        let cols: Vec<String> = {
            let conn = store.conn().unwrap();
            let mut stmt = conn.prepare("PRAGMA table_info(tasks)").unwrap();
            stmt.query_map([], |r| r.get(1))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap()
        };
        for wanted in [
            "ci_reruns",
            "ready_posted_sha",
            "escalation_commented_id",
            "priority",
            "origin_task_id",
        ] {
            assert!(cols.iter().any(|c| c == wanted), "{wanted} migrated");
        }
        // The M4 plan_versions column migrates the same way: the old plan
        // row survives with the `'[]'` default backfilled — a pre-M4
        // approved version declares NOTHING, so the protected-path gate
        // fires against it (docs/specs/11A §3 fail-closed default).
        let plan = store
            .latest_plan_version(1)
            .unwrap()
            .expect("old plan row survives");
        assert_eq!(plan.hash, "h1");
        assert!(
            plan.protected_path_decls.is_empty(),
            "migrated pre-M4 plan declares no protected paths"
        );
        // The old row still projects and budgets.
        assert_eq!(store.project(1).unwrap().state, TaskState::Received);
        let u = store.usage(1).unwrap();
        assert_eq!((u.pr_updates, u.ci_reruns), (3, 0), "default 0 backfilled");
        store.add_ci_rerun(1).unwrap();
        assert_eq!(store.usage(1).unwrap().ci_reruns, 1);
        store.set_ready_posted(1, "aaa").unwrap();
        assert_eq!(store.ready_posted_sha(1).unwrap().as_deref(), Some("aaa"));
        // The outcome-follow-up columns backfill and the loop-guard index
        // builds: the old row is priority 0, origin NULL, and the partial
        // UNIQUE index on `origin_task_id` exists.
        assert_eq!(
            followup_columns(&store, 1),
            (0, None),
            "priority backfilled 0, origin NULL"
        );
        let index: Option<String> = {
            let conn = store.conn().unwrap();
            conn.query_row(
                "SELECT name FROM sqlite_master WHERE type = 'index' AND name = 'tasks_origin_task_id_uq'",
                [],
                |r| r.get(0),
            )
            .optional()
            .unwrap()
        };
        assert_eq!(
            index.as_deref(),
            Some("tasks_origin_task_id_uq"),
            "loop-guard index built on the migrated shape"
        );
        // Follow-ups work on the migrated DB: two different origins both
        // land; the second call for one origin returns None.
        let f1 = store
            .create_followup_task("first", "r", 1, "followup:1:aaa")
            .unwrap()
            .expect("first follow-up lands on the migrated DB");
        let f2 = store
            .create_followup_task("second", "r", 2, "followup:2:bbb")
            .unwrap()
            .expect("a different origin is a different guard slot");
        assert_ne!(f1, f2);
        assert_eq!(
            store
                .create_followup_task("third", "r", 1, "followup:1:ccc")
                .unwrap(),
            None,
            "the loop guard holds on the migrated shape"
        );
        assert_eq!(
            followup_columns(&store, f1),
            (1, Some(1)),
            "priority + origin stored post-migration"
        );
        // New tasks on the migrated DB work like on a fresh one.
        let fresh = store.create_task("p", "r").unwrap();
        assert!(store
            .record(
                fresh,
                &PlanningStarted {
                    run_id: "p1".into()
                },
                "m1:plan"
            )
            .unwrap());
        // Re-opening the migrated DB migrates zero columns (idempotent).
        drop(store);
        let again = Store::open(&db.0).expect("second open stays clean");
        assert_eq!(again.usage(1).unwrap().ci_reruns, 1, "migrated data intact");
    }

    /// G12 migration: a pre-change `agent_runs` table (no duration_secs)
    /// opens clean — old rows read duration NULL (unknown, never 0), a
    /// fresh finish on the migrated DB writes Some, and a second open is
    /// idempotent.
    #[test]
    fn agent_runs_migration_keeps_old_rows_unknown() {
        const OLD_TASKS: &str = "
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
        const OLD_AGENT_RUNS: &str = "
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
        let db = TempDb::new("run-migrate");
        let now = Utc::now().to_rfc3339();
        {
            let conn = Connection::open(&db.0).unwrap();
            conn.execute_batch(&format!("{OLD_TASKS}{OLD_AGENT_RUNS}"))
                .unwrap();
            conn.execute(
                "INSERT INTO tasks (id, prompt, repo, state, review_round, pr_updates, created_at) \
                 VALUES (1, 'old task', 'discordmod', 'Received', 0, 0, ?1)",
                params![now],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO agent_runs \
                 (run_id, task_id, attempt, role, status, tokens, tool_calls, started_at, finished_at) \
                 VALUES ('old-run', 1, 1, 'implementer', 'completed', 999, 7, ?1, ?1)",
                params![now],
            )
            .unwrap();
        }
        let store = Store::open(&db.0).expect("open migrates the old run shape");
        // The old row survives with its usage; its duration stays UNKNOWN.
        let runs = store.runs_for(1).unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].tokens, Some(999), "old usage intact");
        assert_eq!(runs[0].duration_secs, None, "old row stays unknown");
        assert_eq!(
            store.usage(1).unwrap().run_wall_clock_secs,
            0,
            "NULL durations coalesce to zero in the aggregate"
        );
        // A new run on the migrated DB records duration like on a fresh one.
        store.start_run(1, "new-run", 2, "implementer").unwrap();
        store
            .finish_run(
                "new-run",
                RunStatusName::Completed,
                None,
                None,
                Some(5),
                None,
            )
            .unwrap();
        let runs = store.runs_for(1).unwrap();
        assert!(runs[1].duration_secs.is_some_and(|d| d >= 0));
        // Re-opening the migrated DB migrates zero columns (idempotent).
        drop(store);
        let again = Store::open(&db.0).expect("second open stays clean");
        let runs = again.runs_for(1).unwrap();
        assert_eq!(runs[0].duration_secs, None, "unknown stays unknown");
        assert!(runs[1].duration_secs.is_some());
    }

    #[test]
    fn open_cleans_up_legacy_token_mints_table_and_files() {
        // PR #34 review (upgrade residue): a pre-2026-12-11 DB carries
        // token_mints rows naming still-valid PAT copies on disk.
        // Store::open must delete those files and drop the table once;
        // fresh DBs no-op (table never created by the new DDL batch).
        let db = TempDb::new("legacy-mints");
        let token_file = db.0.with_extension("legacy.token");
        std::fs::write(&token_file, "ghp_legacy\n").unwrap();
        {
            let conn = rusqlite::Connection::open(&db.0).unwrap();
            conn.execute_batch(
                "CREATE TABLE token_mints (launch TEXT PRIMARY KEY, task_id INTEGER NOT NULL, file TEXT NOT NULL, minted_at TEXT NOT NULL, expires_at TEXT NOT NULL, revoked_at TEXT);",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO token_mints (launch, task_id, file, minted_at, expires_at) VALUES (?1, 1, ?2, 't', 't')",
                rusqlite::params!["factory-task1-implementer-1", token_file.to_string_lossy()],
            )
            .unwrap();
        }
        assert!(token_file.exists());
        let store = db.open();
        assert!(
            !token_file.exists(),
            "legacy credential file deleted at open"
        );
        let conn = store.conn().unwrap();
        let tables: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'token_mints'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(tables, 0, "legacy table dropped");
        drop(conn);
        // Second open no-ops cleanly (idempotent).
        drop(store);
        let _again = db.open();
    }

    // ---- M4: plan-version protected-path declarations (11A §3) ----

    #[test]
    fn plan_version_decls_roundtrip_through_insert_and_read() {
        let db = TempDb::new("decls");
        let store = db.open();
        let id = store.create_task("p", "r").unwrap();
        let decls = vec!["Makefile".into(), ".github/workflows/**".into()];
        let v = store
            .insert_plan_version(
                id,
                "hd",
                "## Plan with decls\n",
                RiskTier::Tier3,
                &["src/a.rs".into()],
                &["tests pass".into()],
                &decls,
            )
            .unwrap();
        // Both readers carry the JSON array back, order preserved.
        let latest = store.latest_plan_version(id).unwrap().unwrap();
        assert_eq!(latest.id, v);
        assert_eq!(latest.protected_path_decls, decls);
        let pending = store.latest_unapproved_plan(id).unwrap().unwrap();
        assert_eq!(pending.protected_path_decls, decls);
        // A version stored with no decls reads back empty (not missing).
        let v2 = store
            .insert_plan_version(id, "hd2", "## v2\n", RiskTier::Tier2, &[], &[], &[])
            .unwrap();
        let latest2 = store.latest_plan_version(id).unwrap().unwrap();
        assert_eq!(latest2.id, v2);
        assert!(latest2.protected_path_decls.is_empty());
    }

    #[test]
    fn approved_plan_version_joins_approvals_not_latest() {
        // The gate's judge: with v2 pending on top of an approved v1,
        // `approved_plan_version` must still return v1 and its decls —
        // the implementation runs under the APPROVED words, never the
        // unapproved delta (docs/specs/11A §3).
        let db = TempDb::new("approved-plan");
        let store = db.open();
        let id = store.create_task("p", "r").unwrap();
        plan_v1(&store, id); // v1 stored + PlanGenerated recorded
        assert!(
            store.approved_plan_version(id).unwrap().is_none(),
            "no approvals row yet"
        );
        store.approve_plan(id, "human").unwrap();
        let approved = store.approved_plan_version(id).unwrap().unwrap();
        assert_eq!(approved.hash, "h1");
        // Drift adds a pending v2 with broader decls; approval stays v1's.
        store
            .insert_plan_version(
                id,
                "h2d",
                "## v2 extended\n",
                RiskTier::Tier3,
                &["src/b.rs".into()],
                &[],
                &["src/b.rs".into()],
            )
            .unwrap();
        let approved = store.approved_plan_version(id).unwrap().unwrap();
        assert_eq!(
            approved.id,
            store.latest_plan_version(id).unwrap().unwrap().id - 1
        );
        assert!(approved.protected_path_decls.is_empty(), "v1 declared none");
        assert_eq!(store.latest_plan_version(id).unwrap().unwrap().hash, "h2d");
    }

    // ---- M4: unconditional lease release for takeover (12A §9) ----

    #[test]
    fn release_lease_clears_both_columns_any_owner() {
        let db = TempDb::new("release-lease");
        let store = db.open();
        let id = store.create_task("p", "r").unwrap();
        assert!(store.claim(id, "daemon-a", 120).unwrap());
        // A non-holder may still release the lease of a taken-over task:
        // release_lease has no owner predicate (the caller checked the
        // projection, not the lease).
        store.release_lease(id).unwrap();
        let row = store
            .all_tasks()
            .unwrap()
            .into_iter()
            .find(|t| t.id == id)
            .unwrap();
        assert_eq!(row.lease_owner, None, "owner cleared");
        assert_eq!(row.lease_expires_at, None, "expiry cleared");
        // The task is claimable again by anyone.
        assert!(store.claim(id, "daemon-b", 120).unwrap());
        // Releasing a free lease is a harmless no-op (idempotent).
        store.release_lease(id).unwrap();
        store.release_lease(id).unwrap();
    }

    // ---- M5: Laya export reads + outcome aggregate (12A §2) ----

    use factory_core::event::outcome_dedup_key;

    /// PrOpen → Merged on `head` (the legal tail the replay test scripts).
    fn merge_pr(store: &Store, id: u64, head: &str) {
        let tail: Vec<TaskEvent> = vec![
            CiStarted {
                head_sha: head.into(),
            },
            ReviewStarted {
                head_sha: head.into(),
            },
            FindingsConsolidated {
                head_sha: head.into(),
                blocking: 0,
            },
            Merged { sha: head.into() },
        ];
        for (i, ev) in tail.iter().enumerate() {
            assert!(
                store.record(id, ev, &format!("merge-tail-{i}")).unwrap(),
                "tail {i}"
            );
        }
        assert_eq!(store.project(id).unwrap().state, TaskState::Merged);
    }

    /// Merged → still Merged after one outcome observation (the legal
    /// self-loop, deduped per observed sha).
    fn regress(store: &Store, id: u64, observed_sha: &str) {
        assert!(
            store
                .record(
                    id,
                    &OutcomeRegression {
                        observed_sha: observed_sha.into(),
                        summary: "reverted by follow-up commit".into(),
                        kind: None,
                    },
                    &outcome_dedup_key(id, observed_sha),
                )
                .unwrap(),
            "regression records on a merged task"
        );
        assert_eq!(store.project(id).unwrap().state, TaskState::Merged);
    }

    /// The aggregate counts each side exactly: (0,0) empty, a merged task
    /// alone is (1,0), an observation makes it (1,1), a second observation
    /// on the same task counts once (DISTINCT), and an open task with no
    /// regression contributes to neither count.
    #[test]
    fn outcome_stats_counts_merged_and_regressed_tasks() {
        let db = TempDb::new("outcome-stats");
        let store = db.open();
        assert_eq!(store.outcome_stats().unwrap(), (0, 0), "empty store");
        let a = store.create_task("merged probe", "r").unwrap();
        open_pr(&store, a, "abc123");
        merge_pr(&store, a, "abc123");
        assert_eq!(store.outcome_stats().unwrap(), (1, 0), "merged, unwatched");
        regress(&store, a, "def456");
        assert_eq!(store.outcome_stats().unwrap(), (1, 1), "one regressed");
        regress(&store, a, "789abc");
        store.create_task("still open", "r").unwrap();
        assert_eq!(
            store.outcome_stats().unwrap(),
            (1, 1),
            "distinct tasks counted; the open task is neither"
        );
        assert!(store.verify_projection(a).unwrap());
    }

    /// The stored `priority` / `origin_task_id` of one task row — the two
    /// follow-up columns are store-internal facts, not `TaskRow` fields
    /// (`factory status` never renders them).
    fn followup_columns(store: &Store, id: u64) -> (i64, Option<i64>) {
        let conn = store.conn().unwrap();
        conn.query_row(
            "SELECT priority, origin_task_id FROM tasks WHERE id = ?1",
            params![id as i64],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap()
    }

    /// Auto follow-up creation (the outcome-regression loop): a genesis
    /// `Received` row at priority 1 with the origin recorded, the seed
    /// `TaskCreated` event under the caller's dedup key, and the partial
    /// UNIQUE loop guard — a second call for the same origin (even under a
    /// DIFFERENT dedup key: the guard is the origin, not the event key)
    /// returns `None` with nothing written. A different origin is a
    /// different guard slot and lands.
    #[test]
    fn followup_task_is_one_per_source_at_priority_one() {
        let db = TempDb::new("followup");
        let store = db.open();
        let source = store.create_task("shipped thing", "r").unwrap();
        let sha = "b".repeat(40);
        let key = format!("followup:{source}:{sha}");
        let f = store
            .create_followup_task("investigate the regression", "r", source, &key)
            .unwrap()
            .expect("first follow-up lands");
        assert_eq!(
            store.project(f).unwrap().state,
            TaskState::Received,
            "the follow-up parks at the human-gated genesis state"
        );
        assert_eq!(
            followup_columns(&store, f),
            (1, Some(source as i64)),
            "priority 1 (claimed before the backlog), origin recorded"
        );
        let log = store.replay(f).unwrap();
        assert_eq!(log.len(), 1, "one seed event, exactly like genesis");
        assert_eq!(log[0].dedup_key, key, "the caller's dedup key rides");
        match &log[0].event {
            TaskCreated { prompt, repo } => {
                assert_eq!(prompt, "investigate the regression");
                assert_eq!(repo, "r");
            }
            other => panic!("expected TaskCreated, got {other:?}"),
        }
        assert!(store.verify_projection(f).unwrap(), "replay == projection");
        // The loop guard: same origin, different dedup key — the guard is
        // the origin, not the key.
        assert_eq!(
            store
                .create_followup_task("again", "r", source, &format!("followup:{source}:other"))
                .unwrap(),
            None,
            "the second follow-up for one source dies at insert"
        );
        let rows: i64 = {
            let conn = store.conn().unwrap();
            conn.query_row(
                "SELECT COUNT(*) FROM tasks WHERE origin_task_id = ?1",
                params![source as i64],
                |r| r.get(0),
            )
            .unwrap()
        };
        assert_eq!(rows, 1, "exactly ONE row carries the origin");
        // A different source is a different guard slot.
        let other_source = store.create_task("another thing", "r").unwrap();
        assert!(
            store
                .create_followup_task(
                    "its own follow-up",
                    "r",
                    other_source,
                    &format!("followup:{other_source}:{sha}")
                )
                .unwrap()
                .is_some(),
            "the guard is per source, not global"
        );
    }

    /// Claim order: `priority DESC, id` — a priority-1 follow-up precedes
    /// OLDER priority-0 rows, and within equal priority the walk stays
    /// FIFO by id (the pinned claim-cap invariant).
    #[test]
    fn open_tasks_orders_followups_before_the_backlog() {
        let db = TempDb::new("followup-order");
        let store = db.open();
        let a = store.create_task("backlog one", "r").unwrap();
        let b = store.create_task("backlog two", "r").unwrap();
        let f = store
            .create_followup_task("regression follow-up", "r", a, &format!("followup:{a}:x"))
            .unwrap()
            .expect("lands");
        assert_eq!(
            store.open_tasks().unwrap(),
            vec![f, a, b],
            "the follow-up claims first; equal priority stays id-ordered"
        );
    }

    /// Drive a task to `Implementing` with the same legal prefix as
    /// [`open_pr`], stopping before the PR — the state `ScopeDriftDetected`
    /// is legal from (state.rs), and `PlanGenerated` projects the tier.
    /// Dedup keys carry the task id (`dedup_key` is globally unique).
    fn to_implementing(store: &Store, id: u64, tier: RiskTier) {
        let steps: Vec<TaskEvent> = vec![
            PlanningStarted {
                run_id: format!("p{id}"),
            },
            PlanGenerated {
                plan_version_id: 1,
                hash: format!("h{id}"),
                tier,
            },
            PlanApproved {
                plan_version_id: 1,
                actor: "human".into(),
            },
            WorktreeCreated {
                path: format!("/w{id}"),
            },
            ImplementationStarted {
                run_id: format!("i{id}"),
            },
        ];
        for (i, ev) in steps.iter().enumerate() {
            assert!(
                store.record(id, ev, &format!("impl-{id}-{i}")).unwrap(),
                "step {i}"
            );
        }
        assert_eq!(store.project(id).unwrap().state, TaskState::Implementing);
    }

    /// Walk a task to `Merged` through the legal PR chain (`PrCreated` →
    /// `CiStarted` → `ReviewStarted` → `FindingsConsolidated` → `Merged`).
    /// Returns the merge SHA so a caller can pin the event's `at` afterwards.
    fn to_merged(store: &Store, id: u64, tier: RiskTier) -> String {
        to_implementing(store, id, tier);
        let sha = format!("sha{id}");
        let steps: Vec<TaskEvent> = vec![
            PrCreated {
                pr_number: 100 + id,
                head_sha: sha.clone(),
            },
            CiStarted {
                head_sha: sha.clone(),
            },
            ReviewStarted {
                head_sha: sha.clone(),
            },
            FindingsConsolidated {
                head_sha: sha,
                blocking: 0,
            },
            Merged {
                sha: format!("sha{id}"),
            },
        ];
        for (i, ev) in steps.iter().enumerate() {
            assert!(
                store.record(id, ev, &format!("mrg-{id}-{i}")).unwrap(),
                "merge step {i}"
            );
        }
        assert_eq!(store.project(id).unwrap().state, TaskState::Merged);
        format!("sha{id}")
    }

    /// Age a task's `Merged` event to an exact timestamp: `record` stamps
    /// `at` with the wall clock, and the window test needs an aged row the
    /// store itself wrote (the same pin the orchestrator's merged-outcome
    /// tests use).
    fn pin_merged_event_at(store: &Store, task_id: u64, at: DateTime<Utc>) {
        let conn = store.conn().expect("conn");
        let n = conn
            .execute(
                "UPDATE task_events SET at = ?1 WHERE task_id = ?2 AND event LIKE ?3",
                params![at.to_rfc3339(), task_id as i64, "%\"type\":\"merged\"%"],
            )
            .expect("age the merged event");
        assert_eq!(n, 1, "exactly one merged event per task");
    }

    /// The M6 weekly-merge instrument: the window is applied to the merge
    /// event's timestamp, not to the row's terminal state — an aged merge
    /// leaves the count while the row stays `Merged`; two tasks in one repo
    /// count separately; a repo whose only merge aged out drops out of the
    /// list (the window has no merges to report from it, unlike `drift_stats`
    /// which keeps a zero row because its denominator is still meaningful);
    /// a task with an open PR contributes nothing.
    #[test]
    fn merged_counts_since_windows_by_merge_event_time_per_repo() {
        let db = TempDb::new("merged-since");
        let store = db.open();
        let week = TimeDelta::try_days(7).expect("7 days");
        let since = Utc::now() - week;
        assert!(
            store.merged_counts_since(since).unwrap().is_empty(),
            "an empty board counts no merges"
        );

        let aged = store.create_task("aged merge", "alpha").unwrap();
        to_merged(&store, aged, RiskTier::Tier1);
        pin_merged_event_at(&store, aged, since - TimeDelta::try_seconds(1).expect("1s"));
        let fresh = store.create_task("fresh merge", "alpha").unwrap();
        to_merged(&store, fresh, RiskTier::Tier2);
        let other = store.create_task("fresh merge elsewhere", "beta").unwrap();
        to_merged(&store, other, RiskTier::Tier1);
        let open_pr = store.create_task("pr not merged", "beta").unwrap();
        to_implementing(&store, open_pr, RiskTier::Tier1);
        store
            .record(
                open_pr,
                &PrCreated {
                    pr_number: 7,
                    head_sha: "deadbeef".into(),
                },
                &format!("open-{open_pr}"),
            )
            .unwrap();
        // A second repo whose only merge aged out: absent from the window.
        let quiet = store.create_task("aged merge elsewhere", "gamma").unwrap();
        to_merged(&store, quiet, RiskTier::Tier1);
        pin_merged_event_at(&store, quiet, since - week);

        assert_eq!(
            store.merged_counts_since(since).unwrap(),
            vec![("alpha".to_string(), 1), ("beta".to_string(), 1)],
            "one merge per repo inside the window; aged ones out; repo order stable"
        );
        // The whole-history read is the same query with a window that starts
        // before the fixtures: every merged task counts, once each.
        assert_eq!(
            store.merged_counts_since(since - week).unwrap(),
            vec![
                ("alpha".to_string(), 2),
                ("beta".to_string(), 1),
                ("gamma".to_string(), 1),
            ],
            "widening the window adds the aged merges and nothing else"
        );
    }

    /// The PR-cap projection counts, per repo: tasks whose PR is recorded
    /// and not yet drained (`pr_number` set, state non-terminal) plus tasks
    /// currently `Implementing` (PR in flight). Merged/cancelled/rejected
    /// drop out; another repo's tasks never mix in.
    #[test]
    fn open_pr_count_projects_open_and_inflight_per_repo() {
        let db = TempDb::new("open-pr-count");
        let store = db.open();
        assert_eq!(store.open_pr_count("factory").unwrap(), 0, "empty board");
        // Implementing: PR in flight, pr_number not set yet — still counted
        // (this is what keeps the cap a true ceiling under simultaneous launches).
        let inflight = store.create_task("in flight", "factory").unwrap();
        to_implementing(&store, inflight, RiskTier::Tier2);
        assert_eq!(store.open_pr_count("factory").unwrap(), 1);
        // Open PR: PrCreated records pr_number and moves the row off
        // Implementing into a non-terminal PR state.
        let open = store.create_task("open pr", "factory").unwrap();
        to_implementing(&store, open, RiskTier::Tier2);
        assert!(store
            .record(
                open,
                &TaskEvent::PrCreated {
                    pr_number: 42,
                    head_sha: "sha-open".to_string(),
                },
                "pr-open",
            )
            .unwrap());
        assert_eq!(
            store.open_pr_count("factory").unwrap(),
            2,
            "in-flight + open PR"
        );
        // Merged drains out of the count.
        let merged = store.create_task("merged", "factory").unwrap();
        to_merged(&store, merged, RiskTier::Tier2);
        assert_eq!(
            store.open_pr_count("factory").unwrap(),
            2,
            "merged drops out"
        );
        // Another repo never mixes in.
        let other = store.create_task("other repo", "discordmod").unwrap();
        to_implementing(&store, other, RiskTier::Tier2);
        assert_eq!(store.open_pr_count("discordmod").unwrap(), 1);
        assert_eq!(
            store.open_pr_count("factory").unwrap(),
            2,
            "factory unaffected"
        );
        assert_eq!(store.open_pr_count("nosuchrepo").unwrap(), 0);
    }

    /// Drift rate reads zero for a clean repo (the honest `0/t` row),
    /// counts one drifted task of two per repo, and stays absent for a
    /// store with no tasks at all.
    #[test]
    fn drift_stats_counts_tasks_once_per_repo_with_zero_rows() {
        let db = TempDb::new("drift-stats");
        let store = db.open();
        assert!(store.drift_stats().unwrap().is_empty(), "no tasks, no rows");
        let clean = store.create_task("clean probe", "alpha").unwrap();
        to_implementing(&store, clean, RiskTier::Tier2);
        assert_eq!(
            store.drift_stats().unwrap(),
            vec![("alpha".to_string(), 0, 1)],
            "a clean repo still reports its total"
        );
        let a = store.create_task("drift probe", "beta").unwrap();
        let b = store.create_task("clean probe", "beta").unwrap();
        to_implementing(&store, a, RiskTier::Tier2);
        to_implementing(&store, b, RiskTier::Tier1);
        store
            .record(
                a,
                &ScopeDriftDetected {
                    paths: vec!["src/outside.rs".into()],
                },
                &format!("drift-{a}"),
            )
            .unwrap();
        assert_eq!(
            store.drift_stats().unwrap(),
            vec![("alpha".to_string(), 0, 1), ("beta".to_string(), 1, 2),],
            "one drifted of two; repo order stable"
        );
    }

    /// Role classification against the EXACT production role strings:
    /// planner/reviewer/pr-agent tokens land on the verification side,
    /// implementer (initial round AND fix-batch rounds) on the
    /// implementation side, an unknown role falls to implementation
    /// (never silently dropped), an unfinished run (NULL tokens) counts
    /// as zero, and a tierless task forms no row.
    #[test]
    fn overhead_stats_buckets_roles_by_exact_production_names() {
        let db = TempDb::new("overhead-stats");
        let store = db.open();
        assert!(
            store.overhead_stats().unwrap().is_empty(),
            "no runs, no rows"
        );
        let id = store.create_task("overhead probe", "r").unwrap();
        // A tierless run row attributes to no tier and forms no row.
        store
            .start_run(
                id,
                &format!("factory-task{id}-untiered-1"),
                1,
                "implementer",
            )
            .unwrap();
        store
            .finish_run(
                &format!("factory-task{id}-untiered-1"),
                RunStatusName::Completed,
                None,
                None,
                Some(999),
                None,
            )
            .unwrap();
        assert!(
            store.overhead_stats().unwrap().is_empty(),
            "tierless task forms no tier row"
        );
        to_implementing(&store, id, RiskTier::Tier2);
        let finish = |role: &str, tokens: Option<i64>| {
            let run_id = format!("factory-task{id}-{role}-1");
            store.start_run(id, &run_id, 1, role).unwrap();
            store
                .finish_run(&run_id, RunStatusName::Completed, None, None, tokens, None)
                .unwrap();
        };
        finish("planner", Some(400));
        finish("correctness", Some(300));
        finish("security", Some(200));
        finish("maintainability", Some(100));
        finish("user-testing", Some(75));
        finish("pr-agent", Some(50));
        finish("implementer", Some(500));
        finish("implementer-fix", Some(25)); // unknown role -> implementation
                                             // An unfinished run (never finished => tokens stay NULL) counts 0.
        store
            .start_run(
                id,
                &format!("factory-task{id}-implementer-2"),
                2,
                "implementer",
            )
            .unwrap();
        // A Tier3 task with implementation-only usage proves the GROUP BY.
        let t3 = store.create_task("tier3 probe", "r").unwrap();
        store
            .record(
                t3,
                &PlanningStarted {
                    run_id: format!("p{t3}"),
                },
                &format!("impl-{t3}-0"),
            )
            .unwrap();
        store
            .record(
                t3,
                &PlanGenerated {
                    plan_version_id: 1,
                    hash: format!("h{t3}"),
                    tier: RiskTier::Tier3,
                },
                &format!("impl-{t3}-1"),
            )
            .unwrap();
        store
            .start_run(
                t3,
                &format!("factory-task{t3}-implementer-1"),
                1,
                "implementer",
            )
            .unwrap();
        store
            .finish_run(
                &format!("factory-task{t3}-implementer-1"),
                RunStatusName::Completed,
                None,
                None,
                Some(700),
                None,
            )
            .unwrap();
        assert_eq!(
            store.overhead_stats().unwrap(),
            vec![
                // Tier2 carries the earlier 999-token run too: it formed
                // no row while the task was tierless and lands on the
                // implementation side once `PlanGenerated` projects the tier.
                (
                    "Tier2".to_string(),
                    400 + 300 + 200 + 100 + 75 + 50,
                    999 + 500 + 25
                ),
                ("Tier3".to_string(), 0, 700),
            ],
            "review-side roles sum to verification; implementer, unknown, \
             and NULL-usage runs to implementation"
        );
    }

    /// The full launch history reads back — role, tokens, tool_calls,
    /// trace_path, status — in attempt order, unfinished runs included.
    #[test]
    fn runs_for_reads_every_attempt_with_role_and_usage() {
        let db = TempDb::new("runs-for");
        let store = db.open();
        let id = store.create_task("p", "r").unwrap();
        assert!(store.runs_for(id).unwrap().is_empty(), "no runs yet");
        store
            .start_run(id, "factory-task1-planner-1", 1, "planner")
            .unwrap();
        store
            .finish_run(
                "factory-task1-planner-1",
                RunStatusName::Completed,
                Some("done"),
                Some("/tmp/plan-trace.jsonl"),
                Some(1200),
                Some(30),
            )
            .unwrap();
        store
            .start_run(id, "factory-task1-implementer-2", 2, "implementer")
            .unwrap();
        let runs = store.runs_for(id).unwrap();
        assert_eq!(runs.len(), 2, "finished AND running rows export");
        assert_eq!(runs[0].attempt, 1, "attempt order");
        assert_eq!(runs[0].role, "planner");
        assert_eq!(runs[0].status, "completed");
        assert_eq!(runs[0].detail.as_deref(), Some("done"));
        assert_eq!(runs[0].tokens, Some(1200));
        assert_eq!(runs[0].tool_calls, Some(30));
        assert_eq!(runs[0].trace_path.as_deref(), Some("/tmp/plan-trace.jsonl"));
        assert!(
            runs[0].finished_at.is_some(),
            "closed row carries its close"
        );
        assert_eq!(runs[1].attempt, 2);
        assert_eq!(runs[1].role, "implementer", "role survives the row");
        assert_eq!(runs[1].status, "running");
        assert_eq!(runs[1].tokens, None, "unfinished run has no usage yet");
        assert!(runs[1].finished_at.is_none());
        // Scoped per task: a fresh task sees none of these rows.
        let other = store.create_task("other", "r").unwrap();
        assert!(store.runs_for(other).unwrap().is_empty());
    }

    /// G12: a finished run records its wall clock — started_at backdated
    /// 1 h comes out ≈3600 s; an immediate finish is Some(≥0); a run never
    /// finished keeps NULL (unknown, never zero).
    #[test]
    fn finish_run_records_wall_clock_duration() {
        let db = TempDb::new("run-duration");
        let store = db.open();
        let id = store.create_task("p", "r").unwrap();
        store
            .start_run(id, "factory-task1-implementer-1", 1, "implementer")
            .unwrap();
        backdate_started(
            &store,
            "factory-task1-implementer-1",
            TimeDelta::try_hours(1).unwrap(),
        );
        store
            .finish_run(
                "factory-task1-implementer-1",
                RunStatusName::Completed,
                None,
                None,
                Some(10),
                Some(1),
            )
            .unwrap();
        let runs = store.runs_for(id).unwrap();
        let d = runs[0]
            .duration_secs
            .expect("finished run records duration");
        assert!(
            (3500..=3700).contains(&d),
            "started 1 h ago, duration {d} is the row's own lifetime"
        );
        // An immediate finish: small, non-negative, known.
        store
            .start_run(id, "factory-task1-implementer-2", 2, "implementer")
            .unwrap();
        store
            .finish_run(
                "factory-task1-implementer-2",
                RunStatusName::Completed,
                None,
                None,
                None,
                None,
            )
            .unwrap();
        let runs = store.runs_for(id).unwrap();
        assert!(
            runs[1].duration_secs.is_some_and(|d| d >= 0),
            "immediate finish: {:?}",
            runs[1].duration_secs
        );
        // A run never finished keeps NULL — unknown, never zero.
        store
            .start_run(id, "factory-task1-implementer-3", 3, "implementer")
            .unwrap();
        let runs = store.runs_for(id).unwrap();
        assert_eq!(runs[2].duration_secs, None);
    }

    /// Every version in version order — `latest_plan_version` answers
    /// newest-only; the dataset needs the whole approval story.
    #[test]
    fn plan_versions_returns_all_versions_ascending() {
        let db = TempDb::new("plan-versions-all");
        let store = db.open();
        let id = store.create_task("p", "r").unwrap();
        assert!(store.plan_versions(id).unwrap().is_empty(), "no plans yet");
        let v1 = plan_v1(&store, id);
        let v2 = store
            .insert_plan_version(
                id,
                "h2d",
                "## v2 extended\n",
                RiskTier::Tier3,
                &["src/b.rs".into()],
                &["tests pass".into()],
                &["src/b.rs".into()],
            )
            .unwrap();
        let all = store.plan_versions(id).unwrap();
        assert_eq!(all.len(), 2, "both versions, not just the latest");
        assert_eq!([all[0].id, all[1].id], [v1, v2], "ascending id order");
        assert_eq!(all[0].hash, "h1");
        assert_eq!(all[0].body, "## Plan v1\n");
        assert_eq!(all[0].tier, enc(&RiskTier::Tier2).unwrap());
        assert!(all[0].protected_path_decls.is_empty());
        assert_eq!(all[1].tier, enc(&RiskTier::Tier3).unwrap());
        assert_eq!(all[1].scope_paths, vec!["src/b.rs".to_string()]);
        assert_eq!(all[1].protected_path_decls, vec!["src/b.rs".to_string()]);
    }

    /// Export reads across every head and every kind: findings with their
    /// ids (false positives included), verdicts with the approve flag,
    /// escalation packets in insertion order.
    #[test]
    fn findings_all_verdicts_for_escalations_for_roundtrip() {
        let db = TempDb::new("export-reads");
        let store = db.open();
        let id = store.create_task("p", "r").unwrap();
        open_pr(&store, id, "sha1");
        assert!(store
            .insert_finding(
                id,
                "rev-1",
                &finding_at(
                    "src/a.rs",
                    3,
                    Severity::Blocking,
                    FindingClass::BlockingDefect
                ),
            )
            .unwrap());
        assert!(store
            .insert_finding(
                id,
                "rev-2",
                &finding_at("src/b.rs", 9, Severity::Minor, FindingClass::FalsePositive),
            )
            .unwrap());
        let found = store.findings_all(id).unwrap();
        assert_eq!(found.len(), 2);
        assert!(found[0].0 < found[1].0, "row ids ascend (insertion order)");
        assert_eq!(found[0].1, "sha1");
        assert_eq!(found[0].2.file, "src/a.rs");
        assert_eq!(found[0].2.line, 3);
        assert_eq!(found[0].2.severity, Severity::Blocking);
        assert_eq!(found[0].2.class, FindingClass::BlockingDefect);
        assert_eq!(
            found[1].2.class,
            FindingClass::FalsePositive,
            "the false-positive row exports — the accuracy record is dataset"
        );
        assert_eq!(found[1].2.head_sha, "sha1", "the finding's own sha intact");
        assert!(store
            .record_verdict(id, "v-1", "correctness", "sha1", true)
            .unwrap());
        assert!(store
            .record_verdict(id, "v-2", "security", "sha1", false)
            .unwrap());
        assert_eq!(
            store.verdicts_for(id).unwrap(),
            vec![
                ("correctness".to_string(), "sha1".to_string(), true),
                ("security".to_string(), "sha1".to_string(), false),
            ]
        );
        store
            .write_escalation(id, "loop_cap", "## loop\nsecond red")
            .unwrap();
        store
            .write_escalation(id, "budget", "## tokens\nspent")
            .unwrap();
        assert_eq!(
            store.escalations_for(id).unwrap(),
            vec![
                ("loop_cap".to_string(), "## loop\nsecond red".to_string()),
                ("budget".to_string(), "## tokens\nspent".to_string()),
            ],
            "insertion order, every packet — not just the latest"
        );
        // Scoped per task: a fresh task reads none of this.
        let other = store.create_task("other", "r").unwrap();
        assert!(store.findings_all(other).unwrap().is_empty());
        assert!(store.verdicts_for(other).unwrap().is_empty());
        assert!(store.escalations_for(other).unwrap().is_empty());
    }

    #[test]
    fn foreman_heartbeat_write_is_a_single_upserted_row() {
        let db = TempDb::new("foreman-hb");
        let store = db.open();
        assert!(store.foreman_heartbeat_latest().unwrap().is_none());
        store.foreman_heartbeat_write().unwrap();
        let first = store.foreman_heartbeat_latest().unwrap().expect("stamped");
        parse_ts(&first).expect("rfc3339");
        store.foreman_heartbeat_write().unwrap();
        let second = store.foreman_heartbeat_latest().unwrap().expect("stamped");
        assert!(
            second >= first,
            "re-stamp moves the ts forward, never resets"
        );
        // Still exactly one row: the id = 1 upsert never appends.
        let conn = store.conn().unwrap();
        let n: i64 = conn
            .query_row("SELECT COUNT(*) FROM foreman_heartbeat", params![], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(n, 1);
    }

    #[test]
    fn foreman_observations_dedup_refreshes_detail_and_at() {
        let db = TempDb::new("foreman-obs");
        let store = db.open();
        // New (trigger, task_id, signature) key: true.
        assert!(store
            .foreman_record_observation("poll", Some(7), "blocked:sig", "first detail")
            .unwrap());
        // Same key: false, the row refreshed in place.
        assert!(!store
            .foreman_record_observation("poll", Some(7), "blocked:sig", "second detail")
            .unwrap());
        let obs = store.foreman_observations_since("0").unwrap();
        assert_eq!(obs.len(), 1, "re-observation refreshes, never appends");
        assert_eq!(obs[0].detail, "second detail");
        assert_eq!(obs[0].trigger, "poll");
        assert_eq!(obs[0].task_id, Some(7));
        assert_eq!(obs[0].signature, "blocked:sig");
        parse_ts(&obs[0].at).expect("rfc3339");
        // A different signature is a new observation.
        assert!(store
            .foreman_record_observation("poll", Some(7), "other:sig", "x")
            .unwrap());
        // task_id NULL and 0 are the same dedup key (the index coalesces).
        assert!(store
            .foreman_record_observation("tick", None, "loop:sig", "a")
            .unwrap());
        assert!(!store
            .foreman_record_observation("tick", Some(0), "loop:sig", "b")
            .unwrap());
        let all = store.foreman_observations_since("0").unwrap();
        assert_eq!(all.len(), 3);
        assert!(all.windows(2).all(|w| w[0].at <= w[1].at), "ordered by at");
        // The since filter is a raw rfc3339 cutoff: rows at or after it.
        let last = all.last().unwrap().at.clone();
        let since = store.foreman_observations_since(&last).unwrap();
        assert!(!since.is_empty());
        assert!(since.iter().all(|o| o.at >= last));
        assert!(store
            .foreman_observations_since("2999-01-01T00:00:00Z")
            .unwrap()
            .is_empty());
    }

    #[test]
    fn foreman_control_roundtrips_and_overwrites() {
        let db = TempDb::new("foreman-ctl");
        let store = db.open();
        assert!(store
            .foreman_get_control("diagnoses_per_day")
            .unwrap()
            .is_none());
        store
            .foreman_set_control("diagnoses_per_day", "20")
            .unwrap();
        assert_eq!(
            store
                .foreman_get_control("diagnoses_per_day")
                .unwrap()
                .as_deref(),
            Some("20")
        );
        store.foreman_set_control("diagnoses_per_day", "5").unwrap();
        assert_eq!(
            store
                .foreman_get_control("diagnoses_per_day")
                .unwrap()
                .as_deref(),
            Some("5")
        );
        assert!(store.foreman_get_control("other").unwrap().is_none());
    }

    #[test]
    fn foreman_episode_open_is_idempotent_and_lifecycle_moves() {
        let db = TempDb::new("foreman-ep");
        let store = db.open();
        let id = store
            .foreman_open_episode("repo-a:build-failure", "Build failure cluster", &[1, 2, 3])
            .unwrap();
        assert!(id > 0);
        // Re-opening the same cluster: same id, original content kept.
        let again = store
            .foreman_open_episode("repo-a:build-failure", "renamed", &[9])
            .unwrap();
        assert_eq!(again, id);
        let ep = store.foreman_get_episode(id).unwrap().expect("episode row");
        assert_eq!(ep.cluster_key, "repo-a:build-failure");
        assert_eq!(ep.title, "Build failure cluster");
        assert_eq!(ep.task_ids, vec![1, 2, 3]);
        assert_eq!(ep.status, "open");
        assert!(ep.packet_msg_id.is_none());
        assert_eq!(ep.created_at, ep.updated_at, "stamped together at open");
        // Status update bumps updated_at.
        std::thread::sleep(std::time::Duration::from_millis(5));
        store
            .foreman_update_episode_status(id, "diagnosing")
            .unwrap();
        let moved = store.foreman_get_episode(id).unwrap().unwrap();
        assert_eq!(moved.status, "diagnosing");
        assert!(moved.updated_at > ep.updated_at, "updated_at bumps");
        // Packet marker set.
        store.foreman_set_episode_packet(id, "msg-42").unwrap();
        let packed = store.foreman_get_episode(id).unwrap().unwrap();
        assert_eq!(packed.packet_msg_id.as_deref(), Some("msg-42"));
        // By status: the moved episode left 'open'; a second cluster is open.
        let other = store
            .foreman_open_episode("repo-b:loop", "Loop cluster", &[7])
            .unwrap();
        assert_ne!(other, id);
        let open = store.foreman_episodes_by_status("open").unwrap();
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].id, other);
        assert_eq!(open[0].task_ids, vec![7]);
        assert!(store
            .foreman_episodes_by_status("diagnosing")
            .unwrap()
            .iter()
            .any(|e| e.id == id));
        assert!(store.foreman_get_episode(999_999).unwrap().is_none());
    }

    #[test]
    fn foreman_diagnoses_count_and_tokens_since() {
        let db = TempDb::new("foreman-diag");
        let store = db.open();
        let ep = store.foreman_open_episode("c1", "T", &[1]).unwrap();
        let usage = |tokens: u64| Usage {
            tokens,
            wall_clock_secs: 30,
            run_wall_clock_secs: 30,
            agent_invocations: 1,
            tool_calls: 4,
            ci_reruns: 0,
            pr_updates: 0,
            review_rounds: 0,
            dollars_cents: 0,
        };
        let d1 = store
            .foreman_record_diagnosis(
                Some(ep),
                None,
                "cluster",
                r#"{"confidence":"low"}"#,
                &serde_json::to_string(&usage(1500)).unwrap(),
                Some("/traces/d1.jsonl"),
            )
            .unwrap();
        let d2 = store
            .foreman_record_diagnosis(
                None,
                Some(5),
                "qa",
                "v2",
                &serde_json::to_string(&usage(500)).unwrap(),
                None,
            )
            .unwrap();
        assert!(d2 > d1);
        assert_eq!(store.foreman_diagnosis_count_since("0").unwrap(), 2);
        assert_eq!(store.foreman_tokens_spent_since("0").unwrap(), 2000);
        assert_eq!(
            store
                .foreman_diagnosis_count_since("2999-01-01T00:00:00Z")
                .unwrap(),
            0
        );
        assert_eq!(
            store
                .foreman_tokens_spent_since("2999-01-01T00:00:00Z")
                .unwrap(),
            0
        );
        // A diagnosis recorded strictly after the cutoff lands in the window.
        std::thread::sleep(std::time::Duration::from_millis(5));
        let cutoff = Utc::now().to_rfc3339();
        std::thread::sleep(std::time::Duration::from_millis(5));
        store
            .foreman_record_diagnosis(
                None,
                None,
                "cluster",
                "v3",
                &serde_json::to_string(&usage(250)).unwrap(),
                None,
            )
            .unwrap();
        assert_eq!(store.foreman_diagnosis_count_since(&cutoff).unwrap(), 1);
        assert_eq!(store.foreman_tokens_spent_since(&cutoff).unwrap(), 250);
    }

    #[test]
    fn foreman_question_pending_answer_flow() {
        let db = TempDb::new("foreman-qa");
        let store = db.open();
        let q = store
            .foreman_record_question(
                "discord:42",
                "discord",
                Some(7),
                "what state is task 7 in",
                "channel:99/thread:100",
            )
            .unwrap();
        assert!(q > 0);
        let pending = store.foreman_pending_questions(10).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].id, q);
        assert_eq!(pending[0].actor, "discord:42");
        assert_eq!(pending[0].surface, "discord");
        assert_eq!(pending[0].task_id, Some(7));
        assert_eq!(pending[0].text, "what state is task 7 in");
        assert_eq!(pending[0].ctx, "channel:99/thread:100");
        assert_eq!(pending[0].status, "pending");
        store
            .foreman_answer_question(q, "It is Planning.", "foreman")
            .unwrap();
        assert!(
            store.foreman_pending_questions(10).unwrap().is_empty(),
            "answered questions leave the pending list"
        );
        // The answer row + the flipped status are both stored. The conn
        // guard is block-scoped: the store's mutex is not reentrant, so it
        // must not outlive the raw reads.
        let (answer_text, source, status): (String, String, String) = {
            let conn = store.conn().unwrap();
            let (answer_text, source): (String, String) = conn
                .query_row(
                    "SELECT text, source FROM foreman_answers WHERE question_id = ?1",
                    params![q as i64],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            let status: String = conn
                .query_row(
                    "SELECT status FROM foreman_questions WHERE id = ?1",
                    params![q as i64],
                    |r| r.get(0),
                )
                .unwrap();
            (answer_text, source, status)
        };
        assert_eq!(answer_text, "It is Planning.");
        assert_eq!(source, "foreman");
        assert_eq!(status, "answered");
        // The limit binds, oldest first.
        store
            .foreman_record_question("cli:ops", "cli", None, "q1", "")
            .unwrap();
        store
            .foreman_record_question("cli:ops", "cli", None, "q2", "")
            .unwrap();
        let limited = store.foreman_pending_questions(1).unwrap();
        assert_eq!(limited.len(), 1);
        assert_eq!(limited[0].text, "q1", "oldest first");
    }

    #[test]
    fn foreman_answers_for_reads_by_question_in_order() {
        let db = TempDb::new("foreman-answers");
        let store = db.open();
        // Empty: a question with no answers, and an unknown id.
        let q0 = store
            .foreman_record_question("cli:ops", "cli", None, "q0", "")
            .unwrap();
        assert!(store.foreman_answers_for(q0).unwrap().is_empty());
        assert!(store.foreman_answers_for(q0 + 999).unwrap().is_empty());
        // Two answers on one question + one on another: insertion
        // order, every row's shape, no cross-question leak.
        let q1 = store
            .foreman_record_question("cli:ops", "cli", None, "q1", "")
            .unwrap();
        store.foreman_answer_question(q1, "first", "store").unwrap();
        store
            .foreman_answer_question(q1, "second", "agent")
            .unwrap();
        store
            .foreman_answer_question(q0, "other question", "store")
            .unwrap();
        let answers = store.foreman_answers_for(q1).unwrap();
        assert_eq!(answers.len(), 2);
        assert_eq!(answers[0].text, "first");
        assert_eq!(answers[0].source, "store");
        assert_eq!(answers[1].text, "second");
        assert_eq!(answers[1].source, "agent");
        assert!(answers[1].id > answers[0].id, "ordered by id");
        for a in &answers {
            assert_eq!(a.question_id, q1);
            assert!(a.id > 0);
            assert!(!a.at.is_empty());
        }
        let other = store.foreman_answers_for(q0).unwrap();
        assert_eq!(other.len(), 1);
        assert_eq!(other[0].text, "other question");
    }

    #[test]
    fn foreman_answers_count_since_windows() {
        let db = TempDb::new("foreman-answers-count");
        let store = db.open();
        let q = store
            .foreman_record_question("cli:ops", "cli", None, "q", "")
            .unwrap();
        store.foreman_answer_question(q, "a1", "store").unwrap();
        store.foreman_answer_question(q, "a2", "agent").unwrap();
        // The epoch cutoff counts everything; a future cutoff nothing
        // (rfc3339 stamps compare chronologically as strings — the
        // file's window convention).
        assert_eq!(
            store
                .foreman_answers_count_since("1970-01-01T00:00:00Z")
                .unwrap(),
            2
        );
        assert_eq!(
            store
                .foreman_answers_count_since("2999-01-01T00:00:00Z")
                .unwrap(),
            0
        );
    }

    #[test]
    fn foreman_acts_audit_trail_counts() {
        let db = TempDb::new("foreman-acts");
        let store = db.open();
        let ep = store.foreman_open_episode("c", "T", &[7]).unwrap();
        let a1 = store
            .foreman_record_act(
                Some(ep),
                7,
                "resume",
                "verdict: safe to resume",
                "foreman:ev:1",
            )
            .unwrap();
        let a2 = store
            .foreman_record_act(None, 7, "resume", "second resume", "foreman:ev:2")
            .unwrap();
        assert!(a2 > a1);
        assert_eq!(store.foreman_acts_count(7, "resume").unwrap(), 2);
        store
            .foreman_record_act(None, 7, "split", "split the task", "foreman:ev:3")
            .unwrap();
        assert_eq!(store.foreman_acts_count(7, "split").unwrap(), 1);
        assert_eq!(store.foreman_acts_count(7, "other").unwrap(), 0);
        assert_eq!(
            store.foreman_acts_count(8, "resume").unwrap(),
            0,
            "scoped per task"
        );
    }

    #[test]
    fn foreman_diagnoses_for_cluster_key_prefilters_by_kind_and_key() {
        let db = TempDb::new("foreman-diag-key");
        let store = db.open();
        let usage = "{\"tokens\":5,\"wall_clock_secs\":1,\"run_wall_clock_secs\":1,\"agent_invocations\":1,\"tool_calls\":0,\"ci_reruns\":0,\"pr_updates\":0,\"review_rounds\":0,\"dollars_cents\":0}";
        // A clean cluster row carrying the key.
        store
            .foreman_record_diagnosis(
                Some(1),
                None,
                "cluster",
                "{\"ok\":true,\"over_cap\":false,\"verdict\":{\"cluster_key\":\"git-provisioning\",\"root_cause\":\"provisioning\",\"confidence\":\"medium\",\"evidence\":[],\"options\":[],\"autonomous_ok\":true}}",
                usage,
                None,
            )
            .unwrap();
        // A cluster row NOT carrying the key: the LIKE must exclude it.
        store
            .foreman_record_diagnosis(
                Some(1),
                None,
                "cluster",
                "{\"ok\":true,\"over_cap\":false,\"verdict\":{\"cluster_key\":\"reviewer-loop\",\"root_cause\":\"loop\",\"confidence\":\"low\",\"evidence\":[],\"options\":[],\"autonomous_ok\":false}}",
                usage,
                None,
            )
            .unwrap();
        // A Q&A row carrying the key: the kind filter excludes it.
        store
            .foreman_record_diagnosis(
                None,
                Some(2),
                "qa",
                "{\"answer\":\"git-provisioning is a known blocker\"}",
                usage,
                None,
            )
            .unwrap();
        let rows = store
            .foreman_diagnoses_for_cluster_key("git-provisioning", 20)
            .unwrap();
        assert_eq!(rows.len(), 1, "kind + key filter: {rows:?}");
        assert_eq!(rows[0].kind, "cluster");
        assert_eq!(rows[0].episode_id, Some(1));
        assert!(rows[0].verdict.contains("git-provisioning"));
        // Newest-first + the limit: a second row whose key CONTAINS the
        // first (the LIKE over-match caveat — the caller's exact
        // cluster_key check filters it, the accessor only pre-filters).
        store
            .foreman_record_diagnosis(
                Some(1),
                None,
                "cluster",
                "{\"ok\":true,\"over_cap\":false,\"verdict\":{\"cluster_key\":\"git-provisioning-2\",\"root_cause\":\"provisioning\",\"confidence\":\"medium\",\"evidence\":[],\"options\":[],\"autonomous_ok\":true}}",
                usage,
                None,
            )
            .unwrap();
        let rows = store
            .foreman_diagnoses_for_cluster_key("git-provisioning", 20)
            .unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows[0].id > rows[1].id, "newest-first");
        let limited = store
            .foreman_diagnoses_for_cluster_key("git-provisioning", 1)
            .unwrap();
        assert_eq!(limited.len(), 1);
        assert_eq!(limited[0].id, rows[0].id);
    }

    #[test]
    fn foreman_acts_episode_marker_and_row_reader() {
        let db = TempDb::new("foreman-acts-ep");
        let store = db.open();
        let ep = store.foreman_open_episode("c-ep", "T", &[7]).unwrap();
        assert_eq!(store.foreman_acts_count_for_episode(ep).unwrap(), 0);
        store
            .foreman_record_act(
                Some(ep),
                7,
                "{\"verb\":\"resume\",\"outcome\":\"executed\"}",
                "excerpt",
                "foreman:resume:7:1",
            )
            .unwrap();
        // An episode-less row (human/CLI form): not the marker.
        store
            .foreman_record_act(None, 7, "resume", "excerpt2", "")
            .unwrap();
        assert_eq!(store.foreman_acts_count_for_episode(ep).unwrap(), 1);
        let rows = store.foreman_acts_for_episode(ep).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].episode_id, Some(ep));
        assert_eq!(rows[0].task_id, 7);
        assert_eq!(
            rows[0].act,
            "{\"verb\":\"resume\",\"outcome\":\"executed\"}"
        );
        assert_eq!(rows[0].event_dedup, "foreman:resume:7:1");
        assert!(!rows[0].at.is_empty());
    }

    #[test]
    fn foreman_acts_verb_counts_and_status_totals() {
        let db = TempDb::new("foreman-acts-verb");
        let store = db.open();
        let json = |verb: &str, outcome: &str| {
            format!("{{\"verb\":\"{verb}\",\"outcome\":\"{outcome}\",\"reason\":\"\",\"detail\":\"d\"}}")
        };
        store
            .foreman_record_act(None, 7, &json("resume", "executed"), "e", "k1")
            .unwrap();
        store
            .foreman_record_act(None, 7, &json("resume", "executed"), "e", "k2")
            .unwrap();
        store
            .foreman_record_act(None, 7, &json("split", "deferred"), "e", "")
            .unwrap();
        // The bare form (human/CLI): disjoint from the JSON rows.
        store
            .foreman_record_act(None, 7, "resume", "e", "")
            .unwrap();
        assert_eq!(
            store.foreman_acts_count_for_verb(7, "resume").unwrap(),
            2,
            "JSON rows only"
        );
        assert_eq!(store.foreman_acts_count_for_verb(7, "split").unwrap(), 1);
        assert_eq!(store.foreman_acts_count_for_verb(7, "cancel").unwrap(), 0);
        assert_eq!(
            store.foreman_acts_count(7, "resume").unwrap(),
            1,
            "bare form: disjoint from the JSON count"
        );
        assert_eq!(
            store.foreman_acts_counts().unwrap(),
            (2, 1),
            "(executed, deferred)"
        );
    }

    #[test]
    fn foreman_closeout_kind_and_synthesized_title() {
        let db = TempDb::new("foreman-closeout");
        let store = db.open();
        assert_eq!(NOTIFY_FOREMAN_CLOSEOUT, "foreman_closeout");
        let task = store.create_task("parked work", "factory").unwrap();
        let id = store
            .foreman_enqueue_notification(
                NOTIFY_FOREMAN_CLOSEOUT,
                Some(task),
                "Close-out — episode k, task 7\n\ncause\n\ndetail",
                "factory",
            )
            .unwrap();
        let notes = store.pending_notifications(10).unwrap();
        let row = notes.iter().find(|n| n.id == id).expect("closeout row");
        assert_eq!(row.kind, NOTIFY_FOREMAN_CLOSEOUT);
        assert_eq!(row.title, "Foreman close-out");
        assert_eq!(row.repo, "factory");
    }

    #[test]
    fn foreman_notifications_for_filters_kind_and_task_any_status() {
        let db = TempDb::new("foreman-notify-for");
        let store = db.open();
        let task = store.create_task("parked work", "factory").unwrap();
        let other = store.create_task("other work", "discordmod").unwrap();
        // Two pr_confirm rows on one task (one resolved), one of another
        // kind on the same task, one pr_confirm row on another task.
        let a = store
            .foreman_enqueue_notification(
                NOTIFY_FOREMAN_PR_CONFIRM,
                Some(task),
                "PR confirm — task a",
                "factory",
            )
            .unwrap();
        let b = store
            .foreman_enqueue_notification(
                NOTIFY_FOREMAN_PR_CONFIRM,
                Some(task),
                "PR confirm — task a again",
                "factory",
            )
            .unwrap();
        store.mark_notification_resolved(b).unwrap();
        store
            .foreman_enqueue_notification(
                NOTIFY_FOREMAN_CLUSTER,
                Some(task),
                "cluster packet",
                "factory",
            )
            .unwrap();
        store
            .foreman_enqueue_notification(
                NOTIFY_FOREMAN_PR_CONFIRM,
                Some(other),
                "PR confirm — task b",
                "discordmod",
            )
            .unwrap();
        let rows = store
            .foreman_notifications_for(NOTIFY_FOREMAN_PR_CONFIRM, task)
            .unwrap();
        assert_eq!(rows.len(), 2, "kind + task filter, ANY status");
        assert_eq!(rows[0].id, a);
        assert_eq!(rows[1].id, b);
        assert_eq!(rows[1].status, NOTIFY_RESOLVED);
        assert!(rows
            .iter()
            .all(|r| r.kind == NOTIFY_FOREMAN_PR_CONFIRM && r.task_id == task));
        // The other task's row is its own; an unknown task has none.
        assert_eq!(
            store
                .foreman_notifications_for(NOTIFY_FOREMAN_PR_CONFIRM, other)
                .unwrap()
                .len(),
            1
        );
        assert!(store
            .foreman_notifications_for(NOTIFY_FOREMAN_PR_CONFIRM, 999)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn foreman_notification_enqueue_drains_and_resolves() {
        let db = TempDb::new("foreman-notify");
        let store = db.open();
        let task = store.create_task("fix the mod", "discordmod").unwrap();
        // Task-bound packet: repo resolves from the task row.
        let id = store
            .foreman_enqueue_notification(
                NOTIFY_FOREMAN_CLUSTER,
                Some(task),
                "## Foreman packet body",
                "discordmod",
            )
            .unwrap();
        assert!(id > 0);
        // Task-less packet: task_id 0 sentinel, repo from ctx.
        let silent = store
            .foreman_enqueue_notification(
                NOTIFY_FOREMAN_SILENT,
                None,
                "foreman has not ticked",
                "opsrepo",
            )
            .unwrap();
        assert_ne!(silent, id);
        let pending = store.pending_notifications(10).unwrap();
        assert_eq!(pending.len(), 2);
        let cluster = pending.iter().find(|r| r.id == id).unwrap();
        assert_eq!(cluster.kind, NOTIFY_FOREMAN_CLUSTER);
        assert_eq!(cluster.status, NOTIFY_PENDING);
        assert_eq!(cluster.task_id, task);
        assert_eq!(cluster.repo, "discordmod");
        assert_eq!(cluster.body, "## Foreman packet body");
        assert_eq!(cluster.title, "Foreman cluster packet");
        assert!(cluster.pr_url.is_none());
        assert!(cluster.plan_version_id.is_none());
        assert_eq!(cluster.attempts, 0);
        let quiet = pending.iter().find(|r| r.id == silent).unwrap();
        assert_eq!(quiet.kind, NOTIFY_FOREMAN_SILENT);
        assert_eq!(quiet.task_id, 0, "None task_id stores the 0 sentinel");
        assert_eq!(quiet.repo, "opsrepo", "task-less packets route by ctx");
        // Same kind enqueued again: distinct dedup key, distinct row.
        let again = store
            .foreman_enqueue_notification(
                NOTIFY_FOREMAN_CLUSTER,
                Some(task),
                "second packet",
                "discordmod",
            )
            .unwrap();
        assert_ne!(again, id);
        assert_eq!(store.pending_notifications(10).unwrap().len(), 3);
        // Resolve mirrors mark_notification_resolved: terminal, out of the drain.
        store.foreman_resolve_notification(id).unwrap();
        let after = store.pending_notifications(10).unwrap();
        assert!(after.iter().all(|r| r.id != id));
        assert!(store
            .sent_notifications()
            .unwrap()
            .iter()
            .all(|r| r.id != id));
        let conn = store.conn().unwrap();
        let resolved: String = conn
            .query_row(
                "SELECT status FROM notifications WHERE id = ?1",
                params![id as i64],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(resolved, NOTIFY_RESOLVED);
    }

    /// The alignment export prerequisite: `findings_all_with_reclass`
    /// round-trips the human reclassification stamp. `Finding` carries no
    /// reclassification field and reclassifying overwrites `class` in place,
    /// so without this column an export cannot tell a human FP reclassification
    /// (8A §2 — a human label) from a reviewer-self-filed false positive.
    #[test]
    fn findings_all_with_reclass_roundtrips_the_actor_stamp() {
        let db = TempDb::new("reclass-exports");
        let store = db.open();
        let id = store.create_task("p", "r").unwrap();
        open_pr(&store, id, "sha1");
        assert!(store
            .insert_finding(
                id,
                "rev-1",
                &finding_at(
                    "src/a.rs",
                    3,
                    Severity::Blocking,
                    FindingClass::BlockingDefect
                ),
            )
            .unwrap());
        assert!(store
            .insert_finding(
                id,
                "rev-2",
                &finding_at(
                    "src/b.rs",
                    9,
                    Severity::Minor,
                    FindingClass::NonBlockingSuggestion
                ),
            )
            .unwrap());
        // No reclassification yet: every row stamps None.
        let found = store.findings_all_with_reclass(id).unwrap();
        assert_eq!(found.len(), 2);
        assert!(found.iter().all(|(_, _, _, reclass)| reclass.is_none()));
        // Reclassify the second row to false_positive as a human actor.
        let second_id = found[1].0;
        assert!(store
            .reclassify_finding(second_id, FindingClass::FalsePositive, "stirmmy")
            .unwrap());
        let found = store.findings_all_with_reclass(id).unwrap();
        assert!(found[0].3.is_none(), "untouched row still stamps None");
        assert_eq!(
            found[1].3.as_deref(),
            Some("stirmmy"),
            "the human actor round-trips"
        );
        assert_eq!(found[1].2.class, FindingClass::FalsePositive);
        // The legacy reader is unchanged: same rows, no stamp column.
        let plain = store.findings_all(id).unwrap();
        assert_eq!(plain.len(), 2);
        assert_eq!(plain[1].2.class, FindingClass::FalsePositive);
    }
}
