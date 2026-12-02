//! The task event vocabulary. Events are the source of truth; task state is a
//! projection (`crate::state::apply`). Names are stable wire format: they are
//! stored in the SQLite `task_events` table and exported to the Laya dataset.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::tier::RiskTier;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TaskEvent {
    TaskCreated {
        prompt: String,
        repo: String,
    },
    PlanningStarted {
        run_id: String,
    },
    /// An agent needs human input; the task parks in AwaitingAnswer.
    AskPending {
        run_id: String,
    },
    Answered {
        actor: String,
    },
    PlanGenerated {
        plan_version_id: u64,
        hash: String,
        tier: RiskTier,
    },
    PlanApproved {
        plan_version_id: u64,
        actor: String,
    },
    PlanRejected {
        plan_version_id: u64,
        actor: String,
    },
    ChangesRequested {
        plan_version_id: u64,
    },
    WorktreeCreated {
        path: String,
    },
    ImplementationStarted {
        run_id: String,
    },
    /// Implementation touched paths outside the approved plan's declared
    /// scope: approval binding broken, back to plan approval (docs/specs/8A).
    ScopeDriftDetected {
        paths: Vec<String>,
    },
    /// Implementation touched protected paths the approved plan version did
    /// not declare (docs/specs/11A §3, 8A §4): the approval binding is
    /// revoked for the undeclared delta and the task re-parks for plan
    /// approval BEFORE any push — no PR is ever opened for the touch. The
    /// machine judge is the registry's protected_paths vs the approved
    /// version's protected_path_decls, never an agent verdict.
    ProtectedPathsUndeclared {
        paths: Vec<String>,
    },
    PrCreated {
        pr_number: u64,
        head_sha: String,
    },
    PrUpdated {
        head_sha: String,
    },
    CiStarted {
        head_sha: String,
    },
    CiCompleted {
        head_sha: String,
        green: bool,
    },
    ReviewStarted {
        head_sha: String,
    },
    FindingsConsolidated {
        head_sha: String,
        blocking: usize,
    },
    /// An agent run that died WITHOUT the task failing: daemon restart, kill,
    /// timeout. `apply` keeps the state unchanged; the orchestrator re-leases
    /// and retries. Interrupted must never be recorded as failure
    /// (docs/specs/12A).
    AgentRunInterrupted {
        run_id: String,
        reason: InterruptReason,
    },
    /// The task lease expired without heartbeat; state unchanged, resumable.
    LeaseExpired {
        previous_owner: String,
    },
    /// A run that genuinely failed, with the review's failure taxonomy.
    AgentRunFailed {
        run_id: String,
        kind: FailureKind,
    },
    BudgetExhausted {
        budget: String,
    },
    Escalated {
        reason: EscalationReason,
    },
    /// Human resolves an escalation by continuing where it stopped.
    EscalationResume,
    /// Human resolves an escalation by abandoning the task.
    EscalationAbandon,
    /// First-class human takeover (docs/specs/12A).
    HumanTakeover,
    /// Hand back to the agent after a takeover.
    AgentResume,
    Merged {
        sha: String,
    },
    /// Legal from every non-terminal state.
    CancelRequested,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InterruptReason {
    ProcessExit { code: Option<i32> },
    Signaled { signal: String },
    Timeout,
}

/// Failure taxonomy (review §5): not every failure means "try implementing
/// again"; the kind decides retry-vs-escalate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureKind {
    Agent,
    Infrastructure,
    Ci,
    Test,
    ReviewerDisagreement,
    SecurityEscalation,
    HumanRejection,
    BudgetExhaustion,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EscalationReason {
    LoopCap,
    BudgetCap,
    SecurityFinding,
    ScopeDriftUnresolved,
    ReviewerDisagreement,
    /// The infrastructure-fault bound (M4-review defect 8): persistent
    /// launch/egress/git faults retried in place forever is a silent spin —
    /// this parks the task with a packet when the streak crosses the bound.
    InfraFault,
}

/// The stored form of an event. `dedup_key` carries a UNIQUE index so
/// duplicate external observations (webhook redeliveries, retried pollers)
/// are dropped at insert time, not at handling time (docs/specs/12A).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Recorded {
    pub seq: i64,
    pub task_id: u64,
    pub dedup_key: String,
    pub at: DateTime<Utc>,
    pub event: TaskEvent,
}
