//! The pure task state machine (docs/specs/12A). `apply` is total over
//! (projection, event), never IO: the orchestrator appends the event to SQLite
//! and this projection update in ONE transaction, then dispatches side effects
//! (spawn run, create worktree, open PR). Agents never call this; deterministic
//! code owns every transition.

use serde::{Deserialize, Serialize};

use crate::event::{FailureKind, TaskEvent};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TaskState {
    Received,
    Planning,
    AwaitingAnswer,
    AwaitingPlanApproval,
    Approved,
    Implementing,
    PrOpen,
    ChecksAndReview,
    AwaitingMerge,
    Escalated,
    HumanTakeover,
    Merged,
    Cancelled,
    Rejected,
}

/// Hard loop cap (v0 §8): the Nth round with blocking findings escalates.
pub const MAX_REVIEW_ROUNDS: u32 = 3;

impl TaskState {
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Merged | Self::Cancelled | Self::Rejected)
    }
}

/// Transactional projection of the event log. The full merge-readiness
/// projection (CI outcomes, reviewer approvals per SHA) lives beside it in
/// the store; this struct carries only what transitions need.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Task {
    pub state: TaskState,
    /// Which state parked the task with `AskPending`; `Answered` returns there.
    pub asked_from: Option<TaskState>,
    /// Which state the escalation froze; `EscalationResume` and
    /// `PrOpenConfirmed` (15A §5.2) return there.
    pub pre_escalation: Option<TaskState>,
    /// Which state the takeover froze; `AgentResume` returns there.
    pub pre_takeover: Option<TaskState>,
    /// Review rounds begun (`ReviewStarted` increments; each round is one
    /// frozen head SHA, docs/specs/8A).
    pub review_round: u32,
}

impl Task {
    pub fn new() -> Task {
        Task {
            state: TaskState::Received,
            asked_from: None,
            pre_escalation: None,
            pre_takeover: None,
            review_round: 0,
        }
    }
}

impl Default for Task {
    fn default() -> Self {
        Self::new()
    }
}

/// The reconciliation verbs a human can ACTUALLY act on from `task` —
/// derived from the same transition matrix `apply` enforces, so a message
/// can never suggest a dead end (issue #35: the stale-head defer used to
/// print a fixed "(takeover/resume/cancel)" list, but `PrOpen` refuses
/// both `HumanTakeover` and any resume — the only legal verb there is the
/// terminal `cancel`). Verb names match the CLI: `takeover`, `resume`,
/// `abandon`, `cancel`, `open-pr`, `merge-confirm`.
pub fn reconciliation_verbs(task: &Task) -> Vec<&'static str> {
    let mut verbs = Vec::new();
    // `HumanTakeover`'s legal sources (the matrix arm below).
    if matches!(
        task.state,
        TaskState::Planning
            | TaskState::AwaitingAnswer
            | TaskState::Implementing
            | TaskState::ChecksAndReview
            | TaskState::AwaitingMerge
    ) {
        verbs.push("takeover");
    }
    match task.state {
        // `Escalated` parks always carry their origin (`pre_escalation` is
        // set by every transition into it); resume returns there.
        TaskState::Escalated => {
            if task.pre_escalation.is_some() {
                verbs.push("resume");
                // 15A §5.2: the human "open the missing PR" confirm —
                // needs the same recorded origin (`apply` refuses it
                // without one, exactly like resume).
                verbs.push("open-pr");
            }
            verbs.push("abandon");
            // The merge confirm needs no origin: it moves any non-terminal
            // row into the poll-only merge lane for head verification.
            verbs.push("merge-confirm");
        }
        // `AgentResume` returns to `pre_takeover` (always set entering it).
        TaskState::HumanTakeover => {
            verbs.push("resume");
            verbs.push("merge-confirm");
        }
        _ => {}
    }
    // `CancelRequested` is legal from every non-terminal state. Terminal
    // rows have no legal reconciliation verbs.
    if !task.state.is_terminal() {
        verbs.push("cancel");
    }
    verbs
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum TransitionError {
    #[error("terminal state {0:?} accepts no events; record a new task")]
    Terminal(TaskState),
    #[error("{0:?} cannot handle {1}")]
    Invalid(TaskState, &'static str),
    #[error("{0:?} got {1} with no recorded origin state")]
    MissingOrigin(TaskState, &'static str),
}

fn event_name(event: &TaskEvent) -> &'static str {
    use TaskEvent::*;
    match event {
        TaskCreated { .. } => "TaskCreated",
        PlanningStarted { .. } => "PlanningStarted",
        AskPending { .. } => "AskPending",
        Answered { .. } => "Answered",
        PlanGenerated { .. } => "PlanGenerated",
        PlanApproved { .. } => "PlanApproved",
        PlanRejected { .. } => "PlanRejected",
        ChangesRequested { .. } => "ChangesRequested",
        WorktreeCreated { .. } => "WorktreeCreated",
        ImplementationStarted { .. } => "ImplementationStarted",
        ScopeDriftDetected { .. } => "ScopeDriftDetected",
        ProtectedPathsUndeclared { .. } => "ProtectedPathsUndeclared",
        PrCreated { .. } => "PrCreated",
        PrUpdated { .. } => "PrUpdated",
        CiStarted { .. } => "CiStarted",
        CiCompleted { .. } => "CiCompleted",
        ReviewStarted { .. } => "ReviewStarted",
        FindingsConsolidated { .. } => "FindingsConsolidated",
        AgentRunInterrupted { .. } => "AgentRunInterrupted",
        LeaseExpired { .. } => "LeaseExpired",
        AgentRunFailed { .. } => "AgentRunFailed",
        BudgetExhausted { .. } => "BudgetExhausted",
        Escalated { .. } => "Escalated",
        EscalationResume => "EscalationResume",
        EscalationAbandon => "EscalationAbandon",
        PrOpenConfirmed { .. } => "PrOpenConfirmed",
        PrMergedConfirmed { .. } => "PrMergedConfirmed",
        HumanTakeover => "HumanTakeover",
        AgentResume => "AgentResume",
        Merged { .. } => "Merged",
        OutcomeRegression { .. } => "OutcomeRegression",
        FollowUpProposed { .. } => "FollowUpProposed",
        ModulationResolved { .. } => "ModulationResolved",
        VerdictGateRefused { .. } => "VerdictGateRefused",
        CancelRequested => "CancelRequested",
    }
}

pub fn apply(task: &Task, event: &TaskEvent) -> Result<Task, TransitionError> {
    // `Merged` is closed but not deaf: the two outcome-loop events append
    // as no-op self-transitions (12A §2 `outcome_regression` /
    // `follow_up_proposed` rows) — the task stays closed, it is never
    // un-closed. These guards are the only legal transitions out of a
    // terminal state; every other event from any terminal state still hits
    // the terminal guard below, and every non-terminal state rejects them
    // through the matrix's catch-all `Invalid` arm.
    if task.state == TaskState::Merged
        && matches!(
            event,
            TaskEvent::OutcomeRegression { .. } | TaskEvent::FollowUpProposed { .. }
        )
    {
        return Ok(task.clone());
    }
    if task.state.is_terminal() {
        return Err(TransitionError::Terminal(task.state));
    }
    // Modulation resolution is an observation (P1 shadow telemetry): from
    // any NON-terminal state it records which profile matched and never
    // transitions. Placed after the terminal guard, so terminal states
    // still reject it — a resolution is only meaningful for a live run.
    if matches!(event, TaskEvent::ModulationResolved { .. }) {
        return Ok(task.clone());
    }
    // The evidence-gate refusal is an observation too (P2 of the modulation
    // plan): from any NON-terminal state it records that a gate fired and
    // never transitions — the enforcement (re-dispatch, non-binding, park)
    // is the orchestrator's reaction to the record, and the park itself is
    // the separate `Escalated { VerdictGate }` event with its own arm
    // below. Same placement after the terminal guard: a refusal is only
    // meaningful for a live run.
    if matches!(event, TaskEvent::VerdictGateRefused { .. }) {
        return Ok(task.clone());
    }
    let mut t = task.clone();

    // Cancellation is legal from every non-terminal state.
    if matches!(event, TaskEvent::CancelRequested) {
        t.state = TaskState::Cancelled;
        t.asked_from = None;
        t.pre_escalation = None;
        t.pre_takeover = None;
        return Ok(t);
    }

    use TaskEvent::*;
    match (task.state, event) {
        (TaskState::Received, PlanningStarted { .. }) => t.state = TaskState::Planning,

        (
            s @ (TaskState::Planning
            | TaskState::Implementing
            | TaskState::PrOpen
            | TaskState::ChecksAndReview),
            AskPending { .. },
        ) => {
            t.asked_from = Some(s);
            t.state = TaskState::AwaitingAnswer;
        }
        (TaskState::AwaitingAnswer, Answered { .. }) => {
            t.state = t
                .asked_from
                .take()
                .ok_or(TransitionError::MissingOrigin(task.state, "Answered"))?;
        }

        (TaskState::Planning, PlanGenerated { .. }) => t.state = TaskState::AwaitingPlanApproval,
        // After scope drift the planner regenerates: vN+1 replaces the stale
        // pending version inside AwaitingPlanApproval.
        (TaskState::AwaitingPlanApproval, PlanGenerated { .. }) => {}
        (TaskState::AwaitingPlanApproval, PlanApproved { .. }) => t.state = TaskState::Approved,
        (TaskState::AwaitingPlanApproval, ChangesRequested { .. }) => t.state = TaskState::Planning,
        (TaskState::AwaitingPlanApproval, PlanRejected { .. }) => t.state = TaskState::Rejected,

        (TaskState::Approved, WorktreeCreated { .. }) => t.state = TaskState::Approved,
        (TaskState::Approved, ImplementationStarted { .. }) => t.state = TaskState::Implementing,
        // Fix batches and retries start new implementation RUNS without
        // passing through approval again; the state is already Implementing.
        (TaskState::Implementing, ImplementationStarted { .. }) => {}

        // Material deviation revokes the approval binding (docs/specs/8A).
        (TaskState::Implementing, ScopeDriftDetected { .. }) => {
            t.state = TaskState::AwaitingPlanApproval
        }
        // A protected-path touch absent from the approved plan version's
        // declarations: same approval-binding revocation as scope drift
        // (docs/specs/11A §3, 8A §4), but the gate fires pre-push so no PR
        // exists for the delta. `pre_takeover`/`asked_from`/
        // `pre_escalation` stay untouched — this is not an escalation.
        (TaskState::Implementing, ProtectedPathsUndeclared { .. }) => {
            t.state = TaskState::AwaitingPlanApproval
        }
        // `PrCreated` from `Approved` is the watch ADOPTING a human-opened
        // PR on a row that never drove an implementation (12A §10
        // results-gate resolution); the edge is the `Implementing` one —
        // the row watches the PR from here.
        (TaskState::Implementing | TaskState::Approved, PrCreated { .. }) => {
            t.state = TaskState::PrOpen
        }
        // A fix/CI batch push re-enters the watch loop (12A PrUpdated row:
        // from `Implementing` the pushed head is watched again).
        (TaskState::Implementing, PrUpdated { .. }) => t.state = TaskState::PrOpen,

        (TaskState::PrOpen, CiStarted { .. }) | (TaskState::PrOpen, ReviewStarted { .. }) => {
            t.state = TaskState::ChecksAndReview
        }
        // A human/reconcile push onto an already-watched head: state
        // unchanged (the head moved; SHA-bound verdict staleness is decided
        // by the binding, not the state — 8A §1).
        (TaskState::PrOpen, PrUpdated { .. }) => {}
        (TaskState::ChecksAndReview, CiCompleted { .. })
        | (TaskState::ChecksAndReview, PrUpdated { .. }) => {}
        (TaskState::ChecksAndReview, ReviewStarted { .. }) => t.review_round += 1,
        (TaskState::ChecksAndReview, FindingsConsolidated { blocking, .. }) => {
            if *blocking == 0 {
                t.state = TaskState::AwaitingMerge;
            } else if t.review_round >= MAX_REVIEW_ROUNDS {
                t.pre_escalation = Some(task.state);
                t.state = TaskState::Escalated;
            } else {
                t.state = TaskState::Implementing;
            }
        }

        // `Escalated` is the human-park event: budget/reviewer paths fire
        // it from `Implementing`/`ChecksAndReview`, and the factory merge
        // guard (13A §5, round-2 item 1) fires it from the WATCH states —
        // a factory PR merged by a human while the row still watches must
        // park WITHOUT closing (owner-gated master). `Approved` joins the
        // sources for the guard/closed-PR parks (issue #36, task-26
        // shape): the catch-all drive arm observes from `Approved` too,
        // and a park refused there was swallowed as an anomaly EVERY tick
        // while the row drove on. `BudgetExhausted` keeps its narrower
        // origins: nothing budget-related fires from `Approved`/`PrOpen`/
        // `AwaitingMerge`.
        (
            s @ (TaskState::Approved
            | TaskState::Implementing
            | TaskState::ChecksAndReview
            | TaskState::PrOpen
            | TaskState::AwaitingMerge),
            Escalated { .. },
        )
        | (s @ (TaskState::Implementing | TaskState::ChecksAndReview), BudgetExhausted { .. }) => {
            t.pre_escalation = Some(s);
            t.state = TaskState::Escalated;
        }
        // 8A §1.7: `FindingsConsolidated` already parked the task; a
        // follow-up `Escalated { reason }` append records the reason
        // after the fact — state stays `Escalated`, `pre_escalation`
        // untouched (12A Escalated row).
        (TaskState::Escalated, Escalated { .. }) => {}
        (TaskState::Escalated, EscalationResume) => {
            t.state = t
                .pre_escalation
                .take()
                .ok_or(TransitionError::MissingOrigin(
                    task.state,
                    "EscalationResume",
                ))?;
        }
        (TaskState::Escalated, EscalationAbandon) => t.state = TaskState::Rejected,
        // 15A §5.2 "Open the missing PR": the human confirm resolving a
        // ResultsGate park — the row returns to the state the escalation
        // froze, consuming `pre_escalation` exactly like `EscalationResume`
        // (the daemon's confirm path then drives the committed work to a
        // PR with the agent dispatch skipped). Escalated-ONLY: a stray
        // confirm from any other state is refused by the catch-all below.
        (TaskState::Escalated, PrOpenConfirmed { .. }) => {
            t.state = t
                .pre_escalation
                .take()
                .ok_or(TransitionError::MissingOrigin(
                    task.state,
                    "PrOpenConfirmed",
                ))?;
        }
        // Human confirms an already-merged PR. The terminal guard above
        // still rejects this event from Merged/Cancelled/Rejected; every
        // non-terminal row enters the poll-only merge lane. Bookkeeping
        // origins are deliberately left untouched for replay fidelity.
        (_, PrMergedConfirmed { .. }) => t.state = TaskState::AwaitingMerge,

        (
            s @ (TaskState::Planning
            | TaskState::AwaitingAnswer
            | TaskState::Implementing
            | TaskState::ChecksAndReview
            | TaskState::AwaitingMerge),
            HumanTakeover,
        ) => {
            t.pre_takeover = Some(s);
            t.state = TaskState::HumanTakeover;
        }
        (TaskState::HumanTakeover, AgentResume) => {
            t.state = t
                .pre_takeover
                .take()
                .ok_or(TransitionError::MissingOrigin(task.state, "AgentResume"))?;
        }

        (TaskState::AwaitingMerge, Merged { .. }) => t.state = TaskState::Merged,

        // Crash/restart is NOT failure: interrupted runs and expired leases
        // leave the state untouched so recovery resumes the same step (12A).
        (_, AgentRunInterrupted { .. }) | (_, LeaseExpired { .. }) => {}
        (cur, AgentRunFailed { kind, .. }) => match kind {
            // Retried in place by the orchestrator.
            FailureKind::Agent | FailureKind::Infrastructure => {}
            // Red CI/tests route back to a fix implementation, counted as
            // budget (v0 §8), not as an escalation.
            FailureKind::Ci | FailureKind::Test => t.state = TaskState::Implementing,
            // Everything else needs the human.
            _ => {
                t.pre_escalation = Some(cur);
                t.state = TaskState::Escalated;
            }
        },

        (cur, _) => return Err(TransitionError::Invalid(cur, event_name(event))),
    }
    Ok(t)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::EscalationReason;
    use crate::event::TaskEvent::*;
    use crate::tier::RiskTier;

    fn ev(task: &Task, e: &TaskEvent) -> Task {
        apply(task, e).unwrap_or_else(|err| panic!("{e:?}: {err}"))
    }
    fn through(task: Task, events: &[TaskEvent]) -> Task {
        events.iter().fold(task, |t, e| ev(&t, e))
    }

    fn to_plan_approval() -> Task {
        through(
            Task::new(),
            &[
                PlanningStarted {
                    run_id: "r1".into(),
                },
                PlanGenerated {
                    plan_version_id: 1,
                    hash: "h1".into(),
                    tier: RiskTier::Tier2,
                },
            ],
        )
    }

    fn to_pr_open() -> Task {
        through(
            to_plan_approval(),
            &[
                PlanApproved {
                    plan_version_id: 1,
                    actor: "human".into(),
                },
                WorktreeCreated { path: "/w".into() },
                ImplementationStarted {
                    run_id: "r2".into(),
                },
                PrCreated {
                    pr_number: 7,
                    head_sha: "sha1".into(),
                },
            ],
        )
    }

    #[test]
    fn happy_path_reaches_merge() {
        let t = through(
            to_pr_open(),
            &[
                CiStarted {
                    head_sha: "sha1".into(),
                },
                ReviewStarted {
                    head_sha: "sha1".into(),
                },
                FindingsConsolidated {
                    head_sha: "sha1".into(),
                    blocking: 0,
                },
                Merged { sha: "sha1".into() },
            ],
        );
        assert_eq!(t.state, TaskState::Merged);
        assert_eq!(t.review_round, 1);
    }

    #[test]
    fn interrupted_and_lease_keep_the_task_resumable() {
        let t = to_pr_open();
        let t = ev(
            &t,
            &AgentRunInterrupted {
                run_id: "r2".into(),
                reason: crate::event::InterruptReason::Signaled {
                    signal: "TERM".into(),
                },
            },
        );
        assert_eq!(t.state, TaskState::PrOpen);
        let t = ev(
            &t,
            &LeaseExpired {
                previous_owner: "worker-1".into(),
            },
        );
        assert_eq!(t.state, TaskState::PrOpen);
    }

    #[test]
    fn interrupted_is_not_failure_but_reviewer_disagreement_is() {
        let t = to_pr_open();
        let t = ev(
            &t,
            &AgentRunFailed {
                run_id: "r2".into(),
                kind: FailureKind::Agent,
            },
        );
        assert_eq!(t.state, TaskState::PrOpen);
        let t = ev(
            &t,
            &AgentRunFailed {
                run_id: "r3".into(),
                kind: FailureKind::ReviewerDisagreement,
            },
        );
        assert_eq!(t.state, TaskState::Escalated);
        assert_eq!(t.pre_escalation, Some(TaskState::PrOpen));
    }

    #[test]
    fn red_ci_routes_to_fix_loop_not_escalation() {
        let t = through(
            to_pr_open(),
            &[
                CiStarted {
                    head_sha: "sha1".into(),
                },
                CiCompleted {
                    head_sha: "sha1".into(),
                    green: false,
                },
            ],
        );
        let t = ev(
            &t,
            &AgentRunFailed {
                run_id: "r9".into(),
                kind: FailureKind::Ci,
            },
        );
        assert_eq!(t.state, TaskState::Implementing);
    }

    #[test]
    fn scope_drift_revokes_approval_binding() {
        let t = ev(
            &through(
                to_plan_approval(),
                &[
                    PlanApproved {
                        plan_version_id: 1,
                        actor: "human".into(),
                    },
                    WorktreeCreated { path: "/w".into() },
                    ImplementationStarted {
                        run_id: "r2".into(),
                    },
                ],
            ),
            &ScopeDriftDetected {
                paths: vec!["migrations/0002.sql".into()],
            },
        );
        assert_eq!(t.state, TaskState::AwaitingPlanApproval);
        // v2 of the plan gets approved, implementation restarts.
        let t = through(
            t,
            &[
                PlanGenerated {
                    plan_version_id: 2,
                    hash: "h2".into(),
                    tier: RiskTier::Tier3,
                },
                PlanApproved {
                    plan_version_id: 2,
                    actor: "human".into(),
                },
                ImplementationStarted {
                    run_id: "r3".into(),
                },
            ],
        );
        assert_eq!(t.state, TaskState::Implementing);
    }

    #[test]
    fn protected_undeclared_revokes_approval_binding() {
        // 11A §3 / 8A §4: an undeclared protected touch parks the task for
        // plan approval from Implementing only — the same binding revoke as
        // scope drift, no escalation bookkeeping.
        let t = ev(
            &through(
                to_plan_approval(),
                &[
                    PlanApproved {
                        plan_version_id: 1,
                        actor: "human".into(),
                    },
                    WorktreeCreated { path: "/w".into() },
                    ImplementationStarted {
                        run_id: "r2".into(),
                    },
                ],
            ),
            &ProtectedPathsUndeclared {
                paths: vec!["Makefile".into()],
            },
        );
        assert_eq!(t.state, TaskState::AwaitingPlanApproval);
        assert_eq!(t.pre_escalation, None);
        assert_eq!(t.pre_takeover, None);
        assert_eq!(t.asked_from, None);
        // The extended version gets approved, implementation restarts.
        let t = through(
            t,
            &[
                PlanGenerated {
                    plan_version_id: 2,
                    hash: "h2".into(),
                    tier: RiskTier::Tier3,
                },
                PlanApproved {
                    plan_version_id: 2,
                    actor: "human".into(),
                },
                ImplementationStarted {
                    run_id: "r3".into(),
                },
            ],
        );
        assert_eq!(t.state, TaskState::Implementing);
    }

    #[test]
    fn protected_undeclared_is_legal_only_from_implementing() {
        // Every other non-terminal state rejects it: the gate fires only on
        // a committed implementation delta, never on a watched PR or a
        // parked review.
        let open = to_pr_open();
        for t in [
            Task::new(),
            to_plan_approval(),
            through(
                to_plan_approval(),
                &[PlanApproved {
                    plan_version_id: 1,
                    actor: "human".into(),
                }],
            ),
            open.clone(),
            ev(
                &open,
                &CiStarted {
                    head_sha: "sha1".into(),
                },
            ),
        ] {
            let err = apply(
                &t,
                &ProtectedPathsUndeclared {
                    paths: vec!["Makefile".into()],
                },
            )
            .unwrap_err();
            assert!(
                matches!(err, TransitionError::Invalid(s, "ProtectedPathsUndeclared") if s == t.state),
                "legal from {:?}",
                t.state
            );
        }
        // Terminal states reject it outright (frozen projection).
        let merged = through(
            to_pr_open(),
            &[
                CiStarted {
                    head_sha: "sha1".into(),
                },
                ReviewStarted {
                    head_sha: "sha1".into(),
                },
                FindingsConsolidated {
                    head_sha: "sha1".into(),
                    blocking: 0,
                },
                Merged { sha: "sha1".into() },
            ],
        );
        let err = apply(
            &merged,
            &ProtectedPathsUndeclared {
                paths: vec!["Makefile".into()],
            },
        )
        .unwrap_err();
        assert_eq!(err, TransitionError::Terminal(TaskState::Merged));
    }

    #[test]
    fn answers_return_to_the_asking_state() {
        let t = to_pr_open();
        let t = ev(
            &t,
            &AskPending {
                run_id: "r2".into(),
            },
        );
        assert_eq!(t.state, TaskState::AwaitingAnswer);
        let t = ev(
            &t,
            &Answered {
                actor: "human".into(),
            },
        );
        assert_eq!(t.state, TaskState::PrOpen);
    }

    #[test]
    fn loop_cap_escalates_at_third_round() {
        let mut t = through(
            to_pr_open(),
            &[CiStarted {
                head_sha: "sha1".into(),
            }],
        );
        for i in 1..=2 {
            let sha = format!("sha{i}");
            t = through(
                t,
                &[
                    ReviewStarted {
                        head_sha: sha.clone(),
                    },
                    FindingsConsolidated {
                        head_sha: sha.clone(),
                        blocking: 1,
                    },
                    ImplementationStarted {
                        run_id: format!("fix{i}"),
                    },
                    PrCreated {
                        pr_number: 7,
                        head_sha: sha.clone(),
                    },
                    CiStarted { head_sha: sha },
                ],
            );
        }
        assert_eq!(t.state, TaskState::ChecksAndReview);
        assert_eq!(t.review_round, 2);
        t = through(
            t,
            &[
                ReviewStarted {
                    head_sha: "sha3".into(),
                },
                FindingsConsolidated {
                    head_sha: "sha3".into(),
                    blocking: 1,
                },
            ],
        );
        assert_eq!(t.state, TaskState::Escalated);
        assert_eq!(t.review_round, MAX_REVIEW_ROUNDS);
    }

    #[test]
    fn guard_park_from_watch_states_preserves_origin_for_resume() {
        // Round-2 item 1 (13A §5): the factory merge guard fires
        // `Escalated` from `PrOpen` and `AwaitingMerge` — the states a
        // merged-but-still-watched row is actually in. Before this edge
        // the append died as `Invalid` and the row never parked.
        // `pre_escalation` must carry the watch state so
        // `EscalationResume` returns exactly there.
        for origin in [TaskState::PrOpen, TaskState::AwaitingMerge] {
            let mut t = to_pr_open();
            if origin == TaskState::AwaitingMerge {
                t = through(
                    t,
                    &[
                        CiStarted {
                            head_sha: "s".into(),
                        },
                        ReviewStarted {
                            head_sha: "s".into(),
                        },
                        FindingsConsolidated {
                            head_sha: "s".into(),
                            blocking: 0,
                        },
                    ],
                );
                assert_eq!(t.state, TaskState::AwaitingMerge);
            }
            let t = ev(
                &t,
                &Escalated {
                    reason: EscalationReason::ReviewerDisagreement,
                },
            );
            assert_eq!(t.state, TaskState::Escalated, "park from {origin:?}");
            assert_eq!(t.pre_escalation, Some(origin));
            let r = ev(&t, &EscalationResume);
            assert_eq!(r.state, origin, "resume returns to {origin:?}");
            assert_eq!(r.pre_escalation, None);
            let a = ev(&t, &EscalationAbandon);
            assert_eq!(a.state, TaskState::Rejected);
        }
    }

    #[test]
    fn escalation_resume_takeover_and_abandon() {
        let t = through(
            to_pr_open(),
            &[
                CiStarted {
                    head_sha: "sha1".into(),
                },
                Escalated {
                    reason: EscalationReason::SecurityFinding,
                },
            ],
        );
        assert_eq!(t.state, TaskState::Escalated);
        let t = ev(&t, &EscalationResume);
        assert_eq!(t.state, TaskState::ChecksAndReview);

        let t = ev(&t, &HumanTakeover);
        assert_eq!(t.state, TaskState::HumanTakeover);
        let t = ev(&t, &AgentResume);
        assert_eq!(t.state, TaskState::ChecksAndReview);

        let t = ev(
            &through(
                to_pr_open(),
                &[
                    CiStarted {
                        head_sha: "s".into(),
                    },
                    Escalated {
                        reason: EscalationReason::BudgetCap,
                    },
                ],
            ),
            &EscalationAbandon,
        );
        assert_eq!(t.state, TaskState::Rejected);
    }

    #[test]
    fn cancel_is_legal_anywhere_and_terminals_are_frozen() {
        let t = ev(&to_pr_open(), &CancelRequested);
        assert_eq!(t.state, TaskState::Cancelled);
        let err = apply(&t, &PlanningStarted { run_id: "x".into() }).unwrap_err();
        assert_eq!(err, TransitionError::Terminal(TaskState::Cancelled));
    }

    #[test]
    fn fix_batch_push_reenters_the_watch_loop() {
        // M3 (contract §6.1): a round with blocking findings parks the task
        // in Implementing; the fix-batch push (PrUpdated) must re-enter the
        // watch loop as PrOpen, not stay parked.
        let t = through(
            to_pr_open(),
            &[
                CiStarted {
                    head_sha: "sha1".into(),
                },
                ReviewStarted {
                    head_sha: "sha1".into(),
                },
                FindingsConsolidated {
                    head_sha: "sha1".into(),
                    blocking: 1,
                },
            ],
        );
        assert_eq!(t.state, TaskState::Implementing);
        let t = ev(
            &t,
            &PrUpdated {
                head_sha: "sha2".into(),
            },
        );
        assert_eq!(t.state, TaskState::PrOpen);
        // The watch then proceeds on the NEW head exactly like the first.
        let t = ev(
            &t,
            &CiStarted {
                head_sha: "sha2".into(),
            },
        );
        assert_eq!(t.state, TaskState::ChecksAndReview);
    }

    #[test]
    fn push_onto_a_watched_head_is_a_state_identity() {
        // M3 (contract §6.2): the `PrUpdated` row always promised this arm;
        // a human/reconcile push while the head is watched changes nothing.
        let t = ev(
            &to_pr_open(),
            &PrUpdated {
                head_sha: "sha9".into(),
            },
        );
        assert_eq!(t.state, TaskState::PrOpen);
        let t = through(
            t,
            &[
                CiStarted {
                    head_sha: "sha9".into(),
                },
                PrUpdated {
                    head_sha: "sha10".into(),
                },
            ],
        );
        assert_eq!(t.state, TaskState::ChecksAndReview);
    }

    #[test]
    fn escalated_after_the_fact_records_the_reason_and_parks() {
        // M3 (contract §6.3, 8A §1.7): `FindingsConsolidated` parked the
        // task at the loop cap; the `Escalated { LoopCap }` label lands as
        // an identity — state stays Escalated, `pre_escalation` untouched.
        let mut t = through(
            to_pr_open(),
            &[
                CiStarted {
                    head_sha: "sha1".into(),
                },
                ReviewStarted {
                    head_sha: "sha1".into(),
                },
                FindingsConsolidated {
                    head_sha: "sha1".into(),
                    blocking: 1,
                },
                ImplementationStarted {
                    run_id: "fix1".into(),
                },
                PrCreated {
                    pr_number: 7,
                    head_sha: "sha2".into(),
                },
                CiStarted {
                    head_sha: "sha2".into(),
                },
                ReviewStarted {
                    head_sha: "sha2".into(),
                },
                FindingsConsolidated {
                    head_sha: "sha2".into(),
                    blocking: 1,
                },
            ],
        );
        // Two rounds done; drive to the third cap: round 2 already
        // incremented to 2, cap fires on the next consolidation only when
        // review_round >= 3 — construct it explicitly.
        t = through(
            t,
            &[
                ImplementationStarted {
                    run_id: "fix2".into(),
                },
                PrCreated {
                    pr_number: 7,
                    head_sha: "sha3".into(),
                },
                CiStarted {
                    head_sha: "sha3".into(),
                },
                ReviewStarted {
                    head_sha: "sha3".into(),
                },
                FindingsConsolidated {
                    head_sha: "sha3".into(),
                    blocking: 1,
                },
            ],
        );
        assert_eq!(t.state, TaskState::Escalated);
        assert_eq!(t.pre_escalation, Some(TaskState::ChecksAndReview));
        let t = ev(
            &t,
            &Escalated {
                reason: EscalationReason::LoopCap,
            },
        );
        assert_eq!(t.state, TaskState::Escalated);
        assert_eq!(t.pre_escalation, Some(TaskState::ChecksAndReview));
        // Resume still works: the identity append consumed nothing.
        let t = ev(&t, &EscalationResume);
        assert_eq!(t.state, TaskState::ChecksAndReview);
    }

    #[test]
    fn outcome_regression_is_a_merged_self_loop_only() {
        // M5 P2 (12A §2): post-merge outcome sensing is legal ONLY from
        // `Merged`, as a no-op self-transition — the observation feeds the
        // Laya outcome labels, it never un-closes the task.
        let merged = through(
            to_pr_open(),
            &[
                CiStarted {
                    head_sha: "sha1".into(),
                },
                ReviewStarted {
                    head_sha: "sha1".into(),
                },
                FindingsConsolidated {
                    head_sha: "sha1".into(),
                    blocking: 0,
                },
                Merged { sha: "sha1".into() },
            ],
        );
        let observation = || OutcomeRegression {
            observed_sha: "deadbeef".into(),
            summary: "reverted by follow-up commit".into(),
            kind: None,
        };
        let t = ev(&merged, &observation());
        assert_eq!(t, merged, "self-transition: nothing moves");
        // Repeated observations stay a no-op (each carries its own dedup
        // key at record time; apply is pure).
        let t = ev(&t, &observation());
        assert_eq!(t.state, TaskState::Merged);
        assert!(t.state.is_terminal(), "the task stays closed");
        // Every other non-terminal state rejects it as a matrix violation.
        let open = to_pr_open();
        for t in [
            Task::new(),
            to_plan_approval(),
            open.clone(),
            ev(
                &open,
                &CiStarted {
                    head_sha: "sha1".into(),
                },
            ),
        ] {
            let err = apply(&t, &observation()).unwrap_err();
            assert!(
                matches!(err, TransitionError::Invalid(s, "OutcomeRegression") if s == t.state),
                "legal from {:?}",
                t.state
            );
        }
        // The other terminal states stay frozen: only `Merged` listens.
        let cancelled = ev(&open, &CancelRequested);
        let err = apply(&cancelled, &observation()).unwrap_err();
        assert_eq!(err, TransitionError::Terminal(TaskState::Cancelled));
    }

    #[test]
    fn follow_up_proposed_is_a_merged_self_loop_only() {
        // Gap 11's actuator record: `factory followup` appends this on the
        // regressed row — legal ONLY from `Merged`, as a no-op
        // self-transition; the row stays terminal, the follow-up rides on
        // as its own task through the existing pipeline.
        let merged = through(
            to_pr_open(),
            &[
                CiStarted {
                    head_sha: "sha1".into(),
                },
                ReviewStarted {
                    head_sha: "sha1".into(),
                },
                FindingsConsolidated {
                    head_sha: "sha1".into(),
                    blocking: 0,
                },
                Merged { sha: "sha1".into() },
            ],
        );
        let proposal = || FollowUpProposed {
            followup_task_id: 99,
        };
        let t = ev(&merged, &proposal());
        assert_eq!(t, merged, "self-transition: nothing moves");
        // Repeated proposals stay a no-op (the `followup:{task}` dedup key
        // drops the second record at insert; apply is pure).
        let t = ev(&t, &proposal());
        assert_eq!(t.state, TaskState::Merged);
        assert!(t.state.is_terminal(), "the task stays closed");
        // Every other non-terminal state rejects it as a matrix violation.
        let open = to_pr_open();
        for t in [
            Task::new(),
            to_plan_approval(),
            open.clone(),
            ev(
                &open,
                &CiStarted {
                    head_sha: "sha1".into(),
                },
            ),
        ] {
            let err = apply(&t, &proposal()).unwrap_err();
            assert!(
                matches!(err, TransitionError::Invalid(s, "FollowUpProposed") if s == t.state),
                "legal from {:?}",
                t.state
            );
        }
        // The other terminal states stay frozen: only `Merged` listens.
        let cancelled = ev(&open, &CancelRequested);
        let err = apply(&cancelled, &proposal()).unwrap_err();
        assert_eq!(err, TransitionError::Terminal(TaskState::Cancelled));
    }

    #[test]
    fn modulation_resolved_is_a_noop_from_any_non_terminal_state() {
        // P1 shadow telemetry (the modulation plan): the resolution
        // observation records which profile matched and NEVER transitions.
        // Unlike the Merged-only outcome events, it is legal from EVERY
        // non-terminal state (a run resolves a profile mid-drive), and
        // terminal states reject it — a resolution is only meaningful for
        // a live run.
        let observation = || ModulationResolved {
            run_id: "factory-task1-implementer-1".into(),
            profile_id: "factory-structural-v1".into(),
            sections: vec!["evidence-contract".into()],
            estimated_tokens: 42,
            injected: false,
        };
        // No-op self-transition from non-terminal states: nothing moves.
        let open = to_pr_open();
        for t in [
            Task::new(),
            to_plan_approval(),
            open.clone(),
            ev(
                &open,
                &CiStarted {
                    head_sha: "sha1".into(),
                },
            ),
        ] {
            let before = t.state;
            let t = ev(&t, &observation());
            assert_eq!(t.state, before, "no-op from {:?}", before);
            assert!(!t.state.is_terminal());
        }
        // Terminal states reject it.
        let merged = through(
            to_pr_open(),
            &[
                CiStarted {
                    head_sha: "sha1".into(),
                },
                ReviewStarted {
                    head_sha: "sha1".into(),
                },
                FindingsConsolidated {
                    head_sha: "sha1".into(),
                    blocking: 0,
                },
                Merged { sha: "sha1".into() },
            ],
        );
        let err = apply(&merged, &observation()).unwrap_err();
        assert_eq!(err, TransitionError::Terminal(TaskState::Merged));
        let cancelled = ev(&open, &CancelRequested);
        let err = apply(&cancelled, &observation()).unwrap_err();
        assert_eq!(err, TransitionError::Terminal(TaskState::Cancelled));
    }

    #[test]
    fn verdict_gate_refused_is_a_noop_from_any_non_terminal_state() {
        // P2 evidence gate (the modulation plan): the refusal record is an
        // OBSERVATION — it never transitions. Enforcement is the
        // orchestrator's reaction (re-dispatch / non-binding / the separate
        // `Escalated { VerdictGate }` park), so the state machine only has
        // to keep the record legal from live states and reject it from
        // terminal ones — the exact `ModulationResolved` shape.
        let observation = || VerdictGateRefused {
            run_id: "factory-task1-implementer-1".into(),
            gate: "implementer_evidence".into(),
            reason: "no test file in the diff".into(),
            refused: true,
        };
        let open = to_pr_open();
        for t in [
            Task::new(),
            to_plan_approval(),
            open.clone(),
            ev(
                &open,
                &CiStarted {
                    head_sha: "sha1".into(),
                },
            ),
        ] {
            let before = t.state;
            let t = ev(&t, &observation());
            assert_eq!(t.state, before, "no-op from {:?}", before);
            assert!(!t.state.is_terminal());
        }
        // Terminal states reject it.
        let merged = through(
            to_pr_open(),
            &[
                CiStarted {
                    head_sha: "sha1".into(),
                },
                ReviewStarted {
                    head_sha: "sha1".into(),
                },
                FindingsConsolidated {
                    head_sha: "sha1".into(),
                    blocking: 0,
                },
                Merged { sha: "sha1".into() },
            ],
        );
        let err = apply(&merged, &observation()).unwrap_err();
        assert_eq!(err, TransitionError::Terminal(TaskState::Merged));
        let cancelled = ev(&open, &CancelRequested);
        let err = apply(&cancelled, &observation()).unwrap_err();
        assert_eq!(err, TransitionError::Terminal(TaskState::Cancelled));
    }

    #[test]
    fn invalid_transitions_are_rejected() {
        let err = apply(
            &Task::new(),
            &PlanApproved {
                plan_version_id: 1,
                actor: "h".into(),
            },
        )
        .unwrap_err();
        assert!(matches!(
            err,
            TransitionError::Invalid(TaskState::Received, "PlanApproved")
        ));
    }

    #[test]
    fn escalated_is_legal_from_approved_and_resumes_back() {
        // Issue #36 (task-26 shape): the catch-all drive arm observes from
        // `Approved`; a factory merge guard (or closed-PR) park refused
        // there was swallowed as an anomaly every tick while the row kept
        // driving. The park must land.
        let t = Task {
            state: TaskState::Approved,
            ..Task::new()
        };
        let parked = ev(
            &t,
            &Escalated {
                reason: EscalationReason::ReviewerDisagreement,
            },
        );
        assert_eq!(parked.state, TaskState::Escalated);
        assert_eq!(parked.pre_escalation, Some(TaskState::Approved));
        // The resume path returns the row to the state the guard parked
        // from, so the next observe can apply the merged closeout.
        assert_eq!(ev(&parked, &EscalationResume).state, TaskState::Approved);
        // `BudgetExhausted` keeps its narrow origins — not from `Approved`.
        let err = apply(
            &t,
            &BudgetExhausted {
                budget: "tokens".into(),
            },
        )
        .unwrap_err();
        assert!(matches!(
            err,
            TransitionError::Invalid(TaskState::Approved, "BudgetExhausted")
        ));
    }

    #[test]
    fn reconciliation_verbs_match_the_matrix() {
        // Issue #35: the suggested verbs must be exactly the ones `apply`
        // accepts from the state. `PrOpen` is the incident pin — the
        // machine refuses `HumanTakeover` and every resume there; the old
        // fixed "(takeover/resume/cancel)" message sent operators down two
        // dead ends.
        let task = |state: TaskState| Task {
            state,
            ..Task::new()
        };
        assert_eq!(
            reconciliation_verbs(&task(TaskState::PrOpen)),
            vec!["cancel"],
            "PrOpen refuses takeover and resume — cancel is the only verb"
        );
        assert_eq!(
            reconciliation_verbs(&task(TaskState::Approved)),
            vec!["cancel"],
            "Approved is not a HumanTakeover source"
        );
        assert_eq!(
            reconciliation_verbs(&task(TaskState::ChecksAndReview)),
            vec!["takeover", "cancel"]
        );
        assert_eq!(
            reconciliation_verbs(&task(TaskState::AwaitingMerge)),
            vec!["takeover", "cancel"]
        );
        assert_eq!(
            reconciliation_verbs(&task(TaskState::Implementing)),
            vec!["takeover", "cancel"]
        );
        assert_eq!(
            reconciliation_verbs(&task(TaskState::Escalated)),
            vec!["abandon", "merge-confirm", "cancel"],
            "no origin recorded — resume has nowhere to return, but merge-confirm is origin-independent"
        );
        let mut escalated = task(TaskState::Escalated);
        escalated.pre_escalation = Some(TaskState::Implementing);
        assert_eq!(
            reconciliation_verbs(&escalated),
            vec!["resume", "open-pr", "abandon", "merge-confirm", "cancel"],
            "the 15A §5.2 confirm rides the same recorded origin as resume"
        );
        let mut takeover = task(TaskState::HumanTakeover);
        takeover.pre_takeover = Some(TaskState::Implementing);
        assert_eq!(
            reconciliation_verbs(&takeover),
            vec!["resume", "merge-confirm", "cancel"]
        );
        for state in [
            TaskState::Received,
            TaskState::Planning,
            TaskState::AwaitingAnswer,
            TaskState::AwaitingPlanApproval,
        ] {
            let verbs = reconciliation_verbs(&task(state));
            assert!(verbs.contains(&"cancel"), "{state:?} can cancel");
        }

        // The consistency property: every suggested verb has a legal
        // transition from the state (with the origin the state carries).
        let check = |t: &Task| {
            for verb in reconciliation_verbs(t) {
                let result = match verb {
                    "takeover" => apply(t, &HumanTakeover),
                    "resume" => match t.state {
                        TaskState::Escalated => apply(t, &EscalationResume),
                        TaskState::HumanTakeover => apply(t, &AgentResume),
                        _ => panic!("resume suggested from {:?}", t.state),
                    },
                    "abandon" => apply(t, &EscalationAbandon),
                    "cancel" => apply(t, &CancelRequested),
                    "open-pr" => apply(
                        t,
                        &PrOpenConfirmed {
                            actor: "test".into(),
                        },
                    ),
                    "merge-confirm" => apply(
                        t,
                        &PrMergedConfirmed {
                            actor: "test".into(),
                        },
                    ),
                    other => panic!("unknown verb {other}"),
                };
                assert!(
                    result.is_ok(),
                    "{:?} suggests {verb} but the machine refuses it: {:?}",
                    t.state,
                    result.err()
                );
            }
        };
        for state in [
            TaskState::Received,
            TaskState::Planning,
            TaskState::AwaitingAnswer,
            TaskState::AwaitingPlanApproval,
            TaskState::Approved,
            TaskState::Implementing,
            TaskState::PrOpen,
            TaskState::ChecksAndReview,
            TaskState::AwaitingMerge,
            TaskState::Escalated,
            TaskState::HumanTakeover,
        ] {
            let mut t = task(state);
            t.pre_escalation = Some(TaskState::Implementing);
            t.pre_takeover = Some(TaskState::Implementing);
            check(&t);
        }
        let mut escalated = task(TaskState::Escalated);
        escalated.pre_escalation = Some(TaskState::Approved);
        check(&escalated);
        for state in [TaskState::Merged, TaskState::Cancelled, TaskState::Rejected] {
            assert!(
                reconciliation_verbs(&task(state)).is_empty(),
                "terminal {state:?} has no legal reconciliation verbs"
            );
        }
    }

    #[test]
    fn pr_merged_confirmed_moves_every_non_terminal_state_to_awaiting_merge() {
        let confirm = PrMergedConfirmed {
            actor: "cli:test".into(),
        };
        for state in [
            TaskState::Received,
            TaskState::Planning,
            TaskState::AwaitingAnswer,
            TaskState::AwaitingPlanApproval,
            TaskState::Approved,
            TaskState::Implementing,
            TaskState::PrOpen,
            TaskState::ChecksAndReview,
            TaskState::AwaitingMerge,
            TaskState::Escalated,
            TaskState::HumanTakeover,
        ] {
            let task = Task {
                state,
                ..Task::new()
            };
            let next = apply(&task, &confirm)
                .unwrap_or_else(|e| panic!("{state:?} must accept merge confirmation: {e}"));
            assert_eq!(next.state, TaskState::AwaitingMerge, "{state:?}");
        }
        for state in [TaskState::Merged, TaskState::Cancelled, TaskState::Rejected] {
            let task = Task {
                state,
                ..Task::new()
            };
            assert!(
                matches!(apply(&task, &confirm), Err(TransitionError::Terminal(s)) if s == state),
                "terminal {state:?} must refuse merge confirmation"
            );
        }
    }

    #[test]
    fn results_gate_parks_from_every_dispatch_state_and_resumes() {
        // The results-based spend gate (12A §10) parks through
        // `Escalated { ResultsGate }`. The park arm is already legal
        // from all three dispatch states (Approved/Implementing/
        // ChecksAndReview), so the gate needed NO state-machine
        // change; this test pins that contract plus the resume
        // round-trip.
        let approved = through(
            Task::new(),
            &[
                PlanningStarted {
                    run_id: "r1".into(),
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
            ],
        );
        let implementing = through(
            approved.clone(),
            &[
                WorktreeCreated { path: "/w".into() },
                ImplementationStarted {
                    run_id: "r2".into(),
                },
            ],
        );
        let checks = through(
            implementing.clone(),
            &[
                PrCreated {
                    pr_number: 7,
                    head_sha: "sha1".into(),
                },
                CiStarted {
                    head_sha: "sha1".into(),
                },
            ],
        );
        assert_eq!(approved.state, TaskState::Approved);
        assert_eq!(implementing.state, TaskState::Implementing);
        assert_eq!(checks.state, TaskState::ChecksAndReview);
        for (origin, t) in [
            (TaskState::Approved, approved),
            (TaskState::Implementing, implementing),
            (TaskState::ChecksAndReview, checks),
        ] {
            let parked = ev(
                &t,
                &Escalated {
                    reason: EscalationReason::ResultsGate,
                },
            );
            assert_eq!(parked.state, TaskState::Escalated, "park from {origin:?}");
            assert_eq!(parked.pre_escalation, Some(origin));
            let resumed = ev(&parked, &EscalationResume);
            assert_eq!(resumed.state, origin, "resume returns to {origin:?}");
            assert_eq!(resumed.pre_escalation, None);
        }
    }

    #[test]
    fn pr_created_adopts_a_human_opened_pr_from_approved() {
        // The results-gate resolution (12A §10: "open the PR, then
        // resume") needs the watch to RECORD a human-opened PR: the
        // adoption append is `PrCreated` under the drive's canonical
        // key, and a parked row sits `Approved` (it never drove an
        // implementation) or `Implementing`. The `Implementing` edge
        // pre-exists; from `Approved` the same edge applies — the row
        // watches the PR from here (`pr_created_is_superseded` then
        // treats the drive's own append as the watch's).
        let approved = through(
            Task::new(),
            &[
                PlanningStarted {
                    run_id: "r1".into(),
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
            ],
        );
        assert_eq!(approved.state, TaskState::Approved);
        let adopted = ev(
            &approved,
            &PrCreated {
                pr_number: 42,
                head_sha: "sha1".into(),
            },
        );
        assert_eq!(adopted.state, TaskState::PrOpen);
    }

    #[test]
    fn pr_open_confirmed_resolves_an_escalation_to_its_origin() {
        // 15A §5.2 "Open the missing PR": the human confirm resolving a
        // ResultsGate park — the row returns to the state the escalation
        // froze (the daemon's confirm path drives it from there),
        // consuming `pre_escalation` exactly like `EscalationResume`.
        let approved = through(
            Task::new(),
            &[
                PlanningStarted {
                    run_id: "r1".into(),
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
            ],
        );
        let parked = ev(
            &approved,
            &Escalated {
                reason: EscalationReason::ResultsGate,
            },
        );
        assert_eq!(parked.pre_escalation, Some(TaskState::Approved));
        let confirmed = ev(
            &parked,
            &PrOpenConfirmed {
                actor: "discord:1".into(),
            },
        );
        assert_eq!(confirmed.state, TaskState::Approved);
        assert_eq!(confirmed.pre_escalation, None);
        // A second confirm has no origin left: refused, nothing moves.
        let err = apply(
            &confirmed,
            &PrOpenConfirmed {
                actor: "discord:1".into(),
            },
        )
        .unwrap_err();
        assert!(
            matches!(
                err,
                TransitionError::Invalid(TaskState::Approved, "PrOpenConfirmed")
            ),
            "{err}"
        );
    }

    #[test]
    fn pr_open_confirmed_needs_an_origin_and_only_an_escalated_row() {
        // Missing origin: `Escalated` without `pre_escalation` refuses.
        let orphan = Task {
            state: TaskState::Escalated,
            ..Task::new()
        };
        let err = apply(
            &orphan,
            &PrOpenConfirmed {
                actor: "cli:x".into(),
            },
        )
        .unwrap_err();
        assert_eq!(
            err,
            TransitionError::MissingOrigin(TaskState::Escalated, "PrOpenConfirmed")
        );
        // Non-Escalated states refuse (the matrix catch-all): a stray
        // click is an anomaly note, never a transition.
        for state in [
            TaskState::Received,
            TaskState::Approved,
            TaskState::Implementing,
            TaskState::PrOpen,
            TaskState::AwaitingAnswer,
        ] {
            let err = apply(
                &Task {
                    state,
                    ..Task::new()
                },
                &PrOpenConfirmed {
                    actor: "cli:x".into(),
                },
            )
            .unwrap_err();
            assert_eq!(
                err,
                TransitionError::Invalid(state, "PrOpenConfirmed"),
                "{state:?} refuses the confirm"
            );
        }
        // Terminal states are frozen.
        let err = apply(
            &Task {
                state: TaskState::Cancelled,
                ..Task::new()
            },
            &PrOpenConfirmed {
                actor: "cli:x".into(),
            },
        )
        .unwrap_err();
        assert_eq!(err, TransitionError::Terminal(TaskState::Cancelled));
    }
}
