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
    /// Human asked for plan changes: the daemon re-plans with these
    /// notes. `notes` is `serde(default)` so pre-14A rows (which carry
    /// only the version id) still replay.
    ChangesRequested {
        plan_version_id: u64,
        #[serde(default)]
        notes: String,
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
    /// The human "open the missing PR" confirm (15A §5.2): a
    /// ResultsGate-parked row whose branch already carries the
    /// implementer's committed work is confirmed by a human, and the
    /// daemon pushes it + opens the PR through the unchanged gate tail
    /// — no agent re-dispatch, no gate bypass. Escalated-ONLY: `apply`
    /// refuses it from any other state (a stray click is an anomaly
    /// note, never a transition). Mirrors the `Answered { actor }`
    /// shape; the confirm is consumed by the `PrCreated` it produces.
    PrOpenConfirmed {
        actor: String,
    },
    /// The human "the PR is merged; reconcile this row" confirm. Legal
    /// from every non-terminal state: the row enters the poll-only merge
    /// lane, and the observer verifies the recorded head before closing it.
    PrMergedConfirmed {
        actor: String,
    },
    /// First-class human takeover (docs/specs/12A).
    HumanTakeover,
    /// Hand back to the agent after a takeover.
    AgentResume,
    Merged {
        sha: String,
    },
    /// Post-merge outcome sensing (docs/specs/12A §2, M5 P2): a revert,
    /// follow-up fix, or CI regression on the PR's touched files, observed
    /// within the repo's `outcome_watch_days` window. One of the two
    /// Merged-only no-ops (with [`FollowUpProposed`]): a no-op
    /// self-transition from `Merged` — it feeds the Laya outcome labels and
    /// never un-closes the task. Dedup: [`outcome_dedup_key`], one
    /// observation per observed SHA.
    OutcomeRegression {
        observed_sha: String,
        summary: String,
        /// The structured classification (P3 of the modulation plan,
        /// `plans/pi-modulator-modulation-plan-2026-12-23.md` §9.7):
        /// [`OutcomeRegressionKind::Revert`] when the offending commit
        /// reverts landed work, [`OutcomeRegressionKind::FollowUpFix`]
        /// otherwise. `#[serde(default)]` + `Option` keep pre-P3 stored
        /// rows (which carry only the free-text `summary`) replayable;
        /// every observation the outcome observer records from P3 on sets
        /// it. The P3 behavior harvest reads THIS field, never the summary
        /// string — the summary's `revert`/`follow-up fix` prefix is prose,
        /// not a contract.
        #[serde(default)]
        kind: Option<OutcomeRegressionKind>,
    },
    /// The outcome loop's actuator record (gap 11's first closed loop): a
    /// human ran `factory followup` on this regressed task and the drafted
    /// proposal became task `followup_task_id`. Like `OutcomeRegression`, a
    /// Merged-only no-op self-transition — the regressed row stays terminal,
    /// never un-closed; the follow-up rides as its own task through the
    /// existing pipeline. Dedup `followup:{task_id}` (one proposal per
    /// regressed task), enforced by the existing UNIQUE(dedup_key) index.
    FollowUpProposed {
        followup_task_id: u64,
    },
    /// Modulation profile resolution (P1 of the modulation plan,
    /// `plans/pi-modulator-modulation-plan-2026-12-23.md`): the
    /// orchestrator resolved a behavioral-policy profile for this run's
    /// `(role, model)` and recorded what it would inject. P1 ships
    /// shadow-only — `injected` is false (the block is recorded, never
    /// injected); the P2+ `shadow = false` flip sets it true. An
    /// observation: a no-op self-transition from any NON-terminal state
    /// (terminal states reject it — a resolution is only meaningful for a
    /// live run), and the record P3 harvests to quantify "would
    /// modulation have changed anything."
    ModulationResolved {
        run_id: String,
        profile_id: String,
        /// The section ids the render included (the block's composition).
        sections: Vec<String>,
        /// Estimated tokens of the rendered block (the cap-bounded size).
        estimated_tokens: u32,
        /// False in P1 (shadow: recorded, not injected); true once the
        /// owner flips `shadow = false` and the block rides the prompt.
        injected: bool,
    },
    /// An evidence gate refused a verdict (P2 of the modulation plan,
    /// `plans/pi-modulator-modulation-plan-2026-12-23.md` §3): the
    /// orchestrator cross-checked the run's verdict against the run trace
    /// and the diff — never the verdict's self-report — and found the
    /// evidence missing (unbacked `checks_run` claims, a runtime-defect
    /// claim with no verification, test-only findings against a production
    /// diff, a blocking→limitation demotion, or a complex plan with no
    /// `REQ-*` → check matrix). `reason` is the refusal message: it cites
    /// the specific missing locus (the pi-modulator `{{missing_…}}` pattern
    /// — models cannot find their own errors, only correct them when told
    /// where) and rides into the re-dispatch prompt. `refused` is false in
    /// shadow mode (the gate fired and recorded, the verdict still binds)
    /// and false once the per-role refusal budget is spent (recorded for
    /// the P3 harvest, the verdict binds and the existing round machinery
    /// decides). Like `ModulationResolved` an OBSERVATION: a no-op
    /// self-transition from any NON-terminal state; terminal states reject
    /// it. Enforcement — the re-dispatch, the non-binding, the park — is
    /// the orchestrator's reaction to this event, never a state transition
    /// of its own (AGENTS.md non-negotiable #2: the event enum is the only
    /// channel).
    VerdictGateRefused {
        run_id: String,
        /// Which gate fired: `implementer_evidence`, `reviewer_evidence`,
        /// or `plan_matrix` (the `gates` module's constants).
        gate: String,
        /// The refusal message — the specific missing loci, one per line.
        reason: String,
        /// False = recorded without refusing (shadow mode, or the refusal
        /// budget is spent); true = the verdict did not bind.
        refused: bool,
    },
    /// Legal from every non-terminal state.
    CancelRequested,
}

/// The structured classification of a [`TaskEvent::OutcomeRegression`]
/// (P3 of the modulation plan §9.7): the offending post-merge commit
/// reverts landed work (`Revert`) versus a follow-up fix that merely
/// touches the PR's files (`FollowUpFix`). The detector derives it from the
/// commit's title + revert trailer; the P3 behavior harvest splits the
/// approved-then-patched rate on it instead of parsing the summary prose.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutcomeRegressionKind {
    Revert,
    FollowUpFix,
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
    /// The results-based spend gate (12A §10, gap P1.2): cumulative spend
    /// crossed the tier's large-spend token threshold with no PR open —
    /// spend must produce a result, not loop. Parks at the next
    /// implementer dispatch; resume without a result re-parks.
    ResultsGate,
    SecurityFinding,
    ScopeDriftUnresolved,
    ReviewerDisagreement,
    /// A human merged a factory-owned PR on GitHub. The daemon does not
    /// auto-apply factory-master closeouts; a human must confirm the merge.
    FactoryMergeGuard,
    /// The infrastructure-fault bound (M4-review defect 8): persistent
    /// launch/egress/git faults retried in place forever is a silent spin —
    /// this parks the task with a packet when the streak crosses the bound.
    InfraFault,
    /// The watched PR was closed on GitHub without merging (12A §9): the
    /// factory never merges and a closed PR carries no closeout, so the
    /// watch parks — resume continues only once the PR is open again
    /// (reopened or replaced on the task branch), abandon rejects.
    PrClosedUnmerged,
    /// The implementer evidence gate refused the run's `done` verdict and
    /// the one-refusal budget is already spent (P2 of the modulation
    /// plan): the re-dispatch produced a second gate-failing verdict, so
    /// the task parks for a human instead of looping the model against the
    /// gate (the budget-gate precedent, 12A §10). The refusal message
    /// rides the escalation packet — it names the missing loci.
    VerdictGate,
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

/// Dedup key for outcome observations: task-scoped, one observation per
/// observed SHA, so the UNIQUE index drops redelivered polls at insert
/// (docs/specs/12A §6) — the same discipline as the `m3:`/`infra_failed:`
/// watcher keys. The outcome observer calls this at record time.
pub fn outcome_dedup_key(task_id: u64, observed_sha: &str) -> String {
    format!("outcome:{task_id}:{observed_sha}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outcome_regression_serde_roundtrip() {
        let e = TaskEvent::OutcomeRegression {
            observed_sha: "cafe1234".into(),
            summary: "reverted by follow-up commit".into(),
            kind: Some(OutcomeRegressionKind::Revert),
        };
        let json = serde_json::to_value(&e).expect("serializes");
        assert_eq!(json["type"], "outcome_regression");
        assert_eq!(json["observed_sha"], "cafe1234");
        assert_eq!(json["summary"], "reverted by follow-up commit");
        // P3 §9.7: the structured classification is stable wire format —
        // the snake_case tag is the contract the harvest joins on, so the
        // test fails (no `kind` key) until the field exists.
        assert_eq!(json["kind"], "revert");
        let back: TaskEvent = serde_json::from_value(json).expect("deserializes");
        assert_eq!(back, e);
    }

    #[test]
    fn outcome_regression_pre_p3_row_without_kind_replays_as_none() {
        // A stored row written before P3 carries only observed_sha +
        // summary; serde(default) must replay it as kind: None, never a
        // parse failure (the event log is immutable history).
        let legacy = serde_json::json!({
            "type": "outcome_regression",
            "observed_sha": "cafe1234",
            "summary": "follow-up fix cafe1234: fix touching 1 of the PR's files",
        });
        let e: TaskEvent = serde_json::from_value(legacy).expect("legacy row replays");
        match e {
            TaskEvent::OutcomeRegression { kind, .. } => assert_eq!(kind, None),
            other => panic!("expected OutcomeRegression, got {other:?}"),
        }
    }

    #[test]
    fn outcome_dedup_key_is_task_scoped_per_observed_sha() {
        assert_eq!(outcome_dedup_key(42, "cafe1234"), "outcome:42:cafe1234");
    }

    #[test]
    fn pr_open_confirmed_serde_roundtrip() {
        let e = TaskEvent::PrOpenConfirmed {
            actor: "discord:123".into(),
        };
        let json = serde_json::to_value(&e).expect("serializes");
        assert_eq!(json["type"], "pr_open_confirmed");
        assert_eq!(json["actor"], "discord:123");
        let back: TaskEvent = serde_json::from_value(json).expect("deserializes");
        assert_eq!(back, e);
    }

    #[test]
    fn follow_up_proposed_serde_roundtrip() {
        let e = TaskEvent::FollowUpProposed {
            followup_task_id: 99,
        };
        let json = serde_json::to_value(&e).expect("serializes");
        assert_eq!(json["type"], "follow_up_proposed");
        assert_eq!(json["followup_task_id"], 99);
        let back: TaskEvent = serde_json::from_value(json).expect("deserializes");
        assert_eq!(back, e);
    }

    #[test]
    fn verdict_gate_refused_serde_roundtrip() {
        // P2 evidence gate: the event is stable wire format (task_events
        // table + Laya export) — the field names and the snake_case tag
        // are the contract P3's harvest joins on.
        let e = TaskEvent::VerdictGateRefused {
            run_id: "factory-task7-implementer-1".into(),
            gate: "implementer_evidence".into(),
            reason: "no test file in the diff".into(),
            refused: true,
        };
        let json = serde_json::to_value(&e).expect("serializes");
        assert_eq!(json["type"], "verdict_gate_refused");
        assert_eq!(json["run_id"], "factory-task7-implementer-1");
        assert_eq!(json["gate"], "implementer_evidence");
        assert_eq!(json["refused"], true);
        let back: TaskEvent = serde_json::from_value(json).expect("deserializes");
        assert_eq!(back, e);
    }
}
