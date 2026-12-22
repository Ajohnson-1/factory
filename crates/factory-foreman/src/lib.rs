//! Foreman service (docs/specs/15A) — P0 watch + P1 diagnosis + P2 Q&A +
//! P3 bounded acts.
//!
//! The watcher loop (15A §3.2) ticks every poll period: the `parked` +
//! `stalled` trigger sweeps (15A §4) into deduped `foreman_observations`,
//! the pause flag read (carried for status output and the act gating
//! P3), then the P1 diagnosis stage: observations cluster into candidate
//! episodes, one bounded read-only omp investigation per candidate runs
//! within the §10 budget, and diagnosed clusters packet to the
//! `foreman_cluster` outbox kind (15A §6).
//!
//! P3 (15A §5) runs in the same tick, after Q&A: the act engine reads
//! each `packeted` episode's verdict and executes only the acts whose
//! codified §5.1 preconditions all hold (resume, split, cancel, infra
//! healing), auditing every act — executed or deferred — to
//! `foreman_acts` (plans/foreman-plan-2026-12-18.md).
//!
//! §5.2 (15A §5.2, unit J) runs in the same tick, after the P3 act
//! stage: the PR-confirm packet — a ResultsGate-parked task in a
//! packeted episode whose verdict recommends `open_pr` gets one
//! `foreman_pr_confirm` outbox row after a read-only, foreman-side
//! branch-completeness pre-check (the bridge renders the Open PR
//! button; the CLI records the confirm; the foreman never pushes).
//!
//! P2 (15A §7) runs in the same tick: the Q&A answer path — pending
//! `foreman_questions` rows answered cheap-first (deterministic store
//! reads) or by one bounded agent run, sharing the §10 budget.
//! The foreman is beside the daemon, not inside it (15A §12): it holds no
//! task leases, never writes task projections, and mutates only its own
//! tables — the task event log stays the single history of what happened
//! to a task (15A §8). The heartbeat write lives on a dedicated thread
//! (15A §9): a diagnosis run can take minutes and must not gap the
//! heartbeat or the daemon alerts falsely.

pub mod acts;
pub mod clustering;
pub mod diagnosis;
pub mod packet;
pub mod pr_confirm;
pub mod qa;
pub mod verdict;
pub mod watcher;

pub use acts::{
    exact_task_name, run_act_stage, ActStageReport, DockerHealer, HealRunner, RESUME_CAP_PER_TASK,
    SPLIT_CAP_PER_TASK,
};
pub use clustering::{
    candidate_title, cluster_observations, latest_packeted_overlap, merge_task_ids, packets_today,
    process_candidate, provisional_key, reescalation_due, run_diagnosis_stage, utc_midnight,
    Candidate, CandidateOutcome, Deferred, StageReport, TickBudget, CLUSTER_PACKETS_PER_DAY,
    DIAGNOSIS_KIND_CLUSTER, DIAGNOSIS_RUNS_PER_DAY, EPISODE_DIAGNOSED, EPISODE_OPEN,
    EPISODE_OVER_CAP, EPISODE_PACKETED, OBSERVATION_WINDOW_ALL, RE_ESCALATION_HOURS,
    TOKEN_CAP_PER_RUN,
};
pub use diagnosis::{
    build_diagnosis_context, diagnosis_spec, DiagnosisContext, DiagnosisFailure, DiagnosisOutcome,
    DiagnosisRunner, OmpDiagnosisRunner, CONTEXT_CHAR_CAP, DEFAULT_DIAG_TIMEOUT_SECS,
    DEFAULT_RUNNER_IMAGE, EVENT_LOG_BOUND,
};
pub use pr_confirm::{
    run_pr_confirm_stage, BranchChecker, BranchFacts, GitBranchChecker, PrConfirmStageReport,
    PR_BODY_DRAFT_CHARS, RESULTS_REASON,
};
pub use qa::{
    build_qa_context, is_state_question, mentioned_task_id, run_qa_stage, store_first_answer,
    store_first_candidate, OmpQaRunner, QaContext, QaFailure, QaOutcome, QaRecord, QaRunner,
    QaStageReport, ANSWER_SOURCE_AGENT, ANSWER_SOURCE_STORE, DIAGNOSIS_KIND_QA,
    QA_ESCALATION_EXCERPT, QA_QUESTIONS_PER_TICK, STATE_QUESTION_TRIGGERS,
};
pub use verdict::{
    parse_foreman, usage_row_json, DiagnosisRecord, ForemanConfidence, ForemanOption, ForemanVerb,
    ForemanVerdict,
};
pub use watcher::{
    is_paused, set_pause, spawn_heartbeat_thread, status, tick_once, ForemanError, TickReport,
    CONTROL_PAUSED, HEARTBEAT_INTERVAL_SECS, MOVING_STATES,
};
