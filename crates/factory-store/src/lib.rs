//! SQLite persistence (wired in Milestone 2). The contract is pinned now so
//! the schema review happens once:
//!
//! - `task_events` is APPEND-ONLY, `UNIQUE(dedup_key)` — duplicate external
//!   observations (webhook redeliveries, retried pollers) die at insert, not
//!   at handling time.
//! - The projection update (`factory_core::state::apply`) runs in the SAME
//!   transaction as the event append.
//! - `tasks.lease_owner` / `tasks.lease_expires_at` implement the execution
//!   lease: claim is `UPDATE tasks SET ... WHERE id = ? AND (lease_owner IS
//!   NULL OR lease_expires_at < now)`, one statement, no lock file.
//! - Agent run records carry `attempt`; `AgentRunInterrupted` vs
//!   `AgentRunFailed` are distinct rows — recovery re-attempts, failure
//!   classifies.
//! - `agent_runs.trace_path` points at traces whose secrets are redacted
//!   before insert via [`redact`] (docs/specs/11A §6: the redactor lives
//!   here, the orchestrator/agent slices wire it ahead of every trace
//!   write); 30-day retention for Interrupted/Cancelled traces is
//!   `Store::purge_expired_traces` + `clear_trace_paths` (crate::redaction).
//! - Full-text artifacts (plan bodies, escalation summaries) are rows beside
//!   the events, never only on the branch.

/// Schema contract (applied with migrations in M2).
pub const DDL_TASK_EVENTS: &str = "
CREATE TABLE IF NOT EXISTS task_events (
    seq        INTEGER PRIMARY KEY AUTOINCREMENT,
    task_id    INTEGER NOT NULL,
    dedup_key  TEXT    NOT NULL UNIQUE,
    at         TEXT    NOT NULL,
    event      TEXT    NOT NULL
);";

use chrono::Utc;
use factory_core::event::{Recorded, TaskEvent};
use factory_core::state::{apply, Task, TaskState, TransitionError};

/// Trace redaction + retention (docs/specs/11A §6): the pure secret
/// scrubber and the purge selection SQL, wired by the orchestrator/agent
/// slices ahead of every trace write.
pub mod redaction;

/// The shared status aggregate (the one source of the `factory status`
/// numbers, web dashboard included) + the additive dashboard reads.
pub mod metrics;

/// DB-persisted settings (web UI, plans/web-ui-spec-2026-12-16 Q2/Q3):
/// seed baseline, pending desired state, audit trail, boot snapshot.
pub mod settings;

mod sqlite;

pub use redaction::redact;
pub use sqlite::{
    CheckObservation, CiRollup, CriterionResult, FailedCheck, ForemanActRow, ForemanAnswer,
    ForemanDiagnosisRow, ForemanEpisode, ForemanObservation, ForemanQuestion, NotificationRow,
    PlanRow, RunRow, RunStatusName, Store, TaskRow, NOTIFY_ANSWER, NOTIFY_ESCALATED,
    NOTIFY_FOREMAN_ANSWER, NOTIFY_FOREMAN_CLOSEOUT, NOTIFY_FOREMAN_CLUSTER,
    NOTIFY_FOREMAN_PR_CONFIRM, NOTIFY_FOREMAN_SILENT, NOTIFY_MERGE_CONFIRM, NOTIFY_PENDING,
    NOTIFY_PLAN, NOTIFY_RESOLVED, NOTIFY_SECURITY, NOTIFY_SENT,
};

/// The audit actor for a human action (approve/answer/ack/reclassify):
/// the kernel loginuid where the platform exposes one (`uid:<n>` —
/// indistinguishable-proof, not spoofable via env), else a sanitized
/// `$USER`, else `operator`. One helper for every human-action site
/// (PR #34 review): the audit trail must name who actually acted.
pub fn actor_id() -> String {
    if let Ok(raw) = std::fs::read_to_string("/proc/self/loginuid") {
        if let Ok(uid) = raw.trim().parse::<u32>() {
            if uid != u32::MAX {
                return format!("uid:{uid}");
            }
        }
    }
    let cleaned: String = std::env::var("USER")
        .unwrap_or_default()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
        .take(64)
        .collect();
    if cleaned.is_empty() {
        "operator".to_string()
    } else {
        cleaned
    }
}

/// M1's event log: in-memory, same transactional surface the SQLite store
/// will have in M2 (append + projection update in one step, dedup at insert).
/// Swapping the backend must not change the flow code, so nothing here leaks
/// storage detail — dedup is the `UNIQUE(dedup_key)` index, rejection is the
/// rollback, `seq` is the AUTOINCREMENT.
#[derive(Debug, Clone)]
pub struct MemoryLog {
    pub events: Vec<Recorded>,
    pub task: Task,
    next_seq: i64,
}

impl MemoryLog {
    /// A fresh task: the log opens at `TaskCreated`, whose projection IS
    /// `Task::new()` — `state::apply` has no arm for it (there is no
    /// pre-Received state), so genesis is seeded here, not applied.
    pub fn new(task_id: u64) -> Self {
        let created = Recorded {
            seq: 1,
            task_id,
            dedup_key: format!("task:{task_id}:created"),
            at: Utc::now(),
            event: TaskEvent::TaskCreated {
                prompt: String::new(),
                repo: String::new(),
            },
        };
        MemoryLog {
            events: vec![created],
            task: Task::new(),
            next_seq: 2,
        }
    }

    /// Dedup (`dedup_key` collision ⇒ `Ok(false)`, nothing appended), then
    /// append + `state::apply` in one step. A rejected transition means the
    /// event was never written: project first, mutate only on success —
    /// the M2 transaction's all-or-nothing, simulated without a rollback log.
    /// `TaskCreated` records after the seed are appended as state no-ops
    /// (same projection); the flow re-recording it with the real prompt is
    /// data, not a transition.
    pub fn record(
        &mut self,
        task_id: u64,
        event: TaskEvent,
        dedup_key: &str,
    ) -> Result<bool, StoreError> {
        if self.events.iter().any(|r| r.dedup_key == dedup_key) {
            return Ok(false);
        }
        let next = match event {
            TaskEvent::TaskCreated { .. } => self.task.clone(),
            _ => apply(&self.task, &event)?,
        };
        self.events.push(Recorded {
            seq: self.next_seq,
            task_id,
            dedup_key: dedup_key.to_string(),
            at: Utc::now(),
            event,
        });
        self.next_seq += 1;
        self.task = next;
        Ok(true)
    }

    /// The projected state after the whole log (the store's `tasks.state`).
    pub fn state(&self) -> TaskState {
        self.task.state
    }
}

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("duplicate event: {0}")]
    Duplicate(String),
    #[error("transition rejected: {0}")]
    Transition(#[from] TransitionError),
    /// SQLite/JSON storage failure (`SqliteFailure` message or a codec
    /// error on stored columns). Workers match this arm apart from
    /// `Transition` (docs/specs/12A: rejected transition vs storage fault).
    #[error("sqlite: {0}")]
    Sql(String),
}

impl From<rusqlite::Error> for StoreError {
    fn from(e: rusqlite::Error) -> Self {
        Self::Sql(e.to_string())
    }
}

impl From<serde_json::Error> for StoreError {
    fn from(e: serde_json::Error) -> Self {
        Self::Sql(format!("json codec: {e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use factory_core::event::TaskEvent::*;
    use factory_core::tier::RiskTier;

    #[test]
    fn new_seeds_taskcreated_at_received() {
        let log = MemoryLog::new(1);
        assert_eq!(log.events.len(), 1);
        assert_eq!(log.events[0].seq, 1);
        assert!(matches!(log.events[0].event, TaskCreated { .. }));
        assert_eq!(log.state(), TaskState::Received);
    }

    #[test]
    fn dedup_key_collision_appends_nothing() {
        let mut log = MemoryLog::new(1);
        let ev = || PlanningStarted {
            run_id: "r1".into(),
        };
        assert!(log.record(1, ev(), "planning:r1").unwrap());
        // Redelivered observation: dropped at insert, log untouched.
        assert!(!log.record(1, ev(), "planning:r1").unwrap());
        assert_eq!(log.events.len(), 2);
        assert_eq!(log.state(), TaskState::Planning);
        // A distinct key appends (legal distinct event, not a replay).
        assert!(log
            .record(
                1,
                AskPending {
                    run_id: "r1".into()
                },
                "ask:r1"
            )
            .unwrap());
        assert_eq!(log.events.len(), 3);
        assert_eq!(log.state(), TaskState::AwaitingAnswer);
    }

    #[test]
    fn rejected_transition_leaves_log_unchanged() {
        let mut log = MemoryLog::new(1);
        // Approval out of nowhere: Received has no PlanApproved arm.
        let err = log
            .record(
                1,
                PlanApproved {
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
        assert_eq!(log.events.len(), 1);
        assert_eq!(log.state(), TaskState::Received);
        // The rejected insert consumed no seq: the next legal event follows
        // the seed directly.
        log.record(
            1,
            PlanningStarted {
                run_id: "r1".into(),
            },
            "planning:r1",
        )
        .unwrap();
        assert_eq!(log.events[1].seq, 2);
    }

    #[test]
    fn m1_happy_path_projection_walk_to_pr_created() {
        let mut log = MemoryLog::new(1);
        let hash = factory_core::plan::hash_body("## Plan\n\nDo the thing.\n");
        let steps: Vec<(TaskEvent, TaskState)> = vec![
            (
                TaskCreated {
                    prompt: "fix the mod".into(),
                    repo: "discordmod".into(),
                },
                TaskState::Received,
            ),
            (
                PlanningStarted {
                    run_id: "plan-1".into(),
                },
                TaskState::Planning,
            ),
            (
                PlanGenerated {
                    plan_version_id: 1,
                    hash: hash.clone(),
                    tier: RiskTier::Tier2,
                },
                TaskState::AwaitingPlanApproval,
            ),
            (
                PlanApproved {
                    plan_version_id: 1,
                    actor: "human".into(),
                },
                TaskState::Approved,
            ),
            (
                WorktreeCreated {
                    path: "/worktrees/task-1".into(),
                },
                TaskState::Approved,
            ),
            (
                ImplementationStarted {
                    run_id: "impl-1".into(),
                },
                TaskState::Implementing,
            ),
            (
                PrCreated {
                    pr_number: 7,
                    head_sha: "abc123".into(),
                },
                TaskState::PrOpen,
            ),
        ];
        for (i, (event, want)) in steps.into_iter().enumerate() {
            let name = format!("step-{i}");
            assert!(log.record(1, event, &name).unwrap(), "step {i} must append");
            assert_eq!(log.state(), want, "step {i}");
            assert_eq!(log.events[i + 1].seq, (i as i64) + 2);
            assert_eq!(log.events[i + 1].task_id, 1);
        }
        assert_eq!(log.events.len(), 8);
    }
}
