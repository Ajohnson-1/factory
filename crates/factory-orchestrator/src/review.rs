//! The M3 watch loop (contract §7): CI poll → SHA-frozen review rounds →
//! consolidation → merge-ready presentation → merge observation. The pure
//! decision core (`plan_review_step`) is unit-tested over plain data; the
//! IO drivers below do nothing a decision core could not replay — every
//! step is dedup-keyed, so a crashed watcher converges on re-watch
//! (12A §5/§6), and every event append precedes its side effect.
//!
//! Reviewer policy lives here, not in prompts: reviewers see ONE frozen
//! SHA in a READ-ONLY worktree, their runs are budget-gated before launch,
//! an interrupted reviewer is re-dispatched inside the SAME round against
//! the SAME sha (interrupted ≠ failed, 12A §4), and `merge_ready` stays the
//! 8A predicate over store verdicts — the pr-agent advisory pass (contract
//! §10) posts on GitHub but never writes a verdict or a finding.

use std::io::Write;
use std::thread::JoinHandle;

use factory_agent::pr_agent::{run_pr_agent_review, PrAgentCfg};
use factory_agent::{
    extract_run_usage, parse_reviewer, reviewer_findings, AgentRole, OmpAdapter, OmpLaunch,
    RunStatus,
};
use factory_core::event::{EscalationReason, FailureKind, InterruptReason, Recorded, TaskEvent};
use factory_core::finding::Severity;
use factory_core::plan::hash_body;
use factory_core::repo::RepoConfig;
use factory_core::state::TaskState;
use factory_core::tier::RiskTier;
use factory_exec::{DockerSandbox, NetworkPolicy};
use factory_github::{GitHub, PrState};
use factory_store::{CheckObservation, PlanRow, RunStatusName, Store, StoreError};
use factory_verify::{consolidate, readiness, security_triggers, SecurityTrigger};

use crate::flow::{
    agent_env, agent_mounts, allowlisted_egress, budget_exhausted, cargo_caches,
    checkout_store_mounts, criterion_evidence_block, escalate_budget, finding_line, llm_egress,
    parse_acceptance_criteria, read_prompt_file, registry_egress, review_guide_mount,
    stage_tool_disclosure, AGENT_TIMEOUT_SECS,
};
use crate::flow::{Deps, FlowError, StepOutcome};
use crate::gates;
use crate::worker::escalation_summary;

// ---------------------------------------------------------------- decision

/// What CI is doing for the watched head, as the last poll saw it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CiFacts {
    /// Nothing observed yet for this head (every required name is
    /// therefore "pending" in the rollup, 8A §3).
    Unknown,
    /// Queued / in progress / never started — not green, not red.
    Pending,
    /// Every required check completed `success` (empty required set ⇒
    /// green: nothing to wait for).
    Green,
    /// Some required check completed without success; payload: names.
    Red { failed: Vec<String> },
}

/// The review round's relation to the watched head (replay scan of the log).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoundFacts {
    /// No `ReviewStarted` for this head yet.
    None,
    /// A round is open for this head (verdict rows may be partial).
    Open,
    /// The round for this head closed (`FindingsConsolidated` recorded).
    ClosedForHead,
}

/// Everything one watch decision reads — plain facts, no IO.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchFacts {
    /// The task log carries a head (`latest_head` is `Some`).
    pub head_known: bool,
    /// The approval binding is intact (same rule as the M2 drive: a state
    /// past `AwaitingPlanApproval` means the latest plan row is approved).
    pub plan_approved: bool,
    pub ci: CiFacts,
    pub round: RoundFacts,
    /// Unacked security escalations exist (8A §5): the watcher waits for
    /// the human, it does not keep burning reviewers against a parked gate.
    pub escalation_pending: bool,
}

/// The one next step of the watch loop for these facts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReviewStep {
    /// Re-poll the check runs; nothing else can proceed.
    PollCi,
    /// CI is red: record the failure events and hand off — the fix batch
    /// runs next tick as the `Implementing` drive (payload: failed names).
    FixCi { failed: Vec<String> },
    /// CI green with no round for this head: append `ReviewStarted` (the
    /// round begins here and only here — dedup makes replays exact).
    StartRound,
    /// The driver-side sub-step: dispatch these reviewer roles against the
    /// frozen head (the pure core never returns it — it lives inside
    /// `StartRound`/`AwaitVerdicts` execution, run rows decide re-dispatch).
    DispatchReviewers { roles: Vec<String> },
    /// A round is open: make sure every required role has a verdict row
    /// (re-dispatch of interrupted reviewers happens inside
    /// `DispatchReviewers` by run-row state), then consolidate when whole.
    AwaitVerdicts,
    /// The round already closed: consolidate and present (crash between
    /// the verdict rows and the consolidation replay lands here).
    Consolidate,
    /// Nothing to watch (no head, binding revoked, gate parked).
    Done,
}

/// Decide exactly one step (contract §7): `(PrOpen, ci known)` polls (the
/// driver records `CiStarted` first when runs exist, which is what moves
/// `PrOpen → ChecksAndReview`); `(CAR, Green, round None)` starts the
/// round; `(CAR, Green, round Open)` awaits verdicts; a closed round
/// consolidates. Gates (no head, no approval, pending escalations) park.
pub fn plan_review_step(state: TaskState, facts: &WatchFacts) -> ReviewStep {
    if !facts.head_known || !facts.plan_approved || facts.escalation_pending {
        return ReviewStep::Done;
    }
    match &facts.ci {
        CiFacts::Red { failed } => ReviewStep::FixCi {
            failed: failed.clone(),
        },
        CiFacts::Unknown | CiFacts::Pending => ReviewStep::PollCi,
        CiFacts::Green => match (state, facts.round) {
            (TaskState::ChecksAndReview, RoundFacts::None) => ReviewStep::StartRound,
            (TaskState::ChecksAndReview, RoundFacts::Open) => ReviewStep::AwaitVerdicts,
            (TaskState::ChecksAndReview, RoundFacts::ClosedForHead) => ReviewStep::Consolidate,
            // `PrOpen` with green CI: `CiStarted` (recorded by the driver on
            // the same poll) is what moves the watch forward.
            _ => ReviewStep::PollCi,
        },
    }
}

// -------------------------------------------------------------------- io

/// One reviewer thread's ending, already written to `agent_runs` (+ verdict/
/// finding rows where one was produced); `tick` maps these to events.
enum RoleEnd {
    /// Died without a verdict (launch fault, kill, timeout): the row closed
    /// as `Interrupted`; the next tick re-dispatches the SAME role against
    /// the SAME sha inside the SAME round (no new `ReviewStarted`, no round
    /// cost — contract §7 step 4).
    Interrupted(String),
    /// Exited but produced no usable verdict (or the run itself failed):
    /// the row closed as `Failed`; retried in place via
    /// `AgentRunFailed { kind: Agent }`.
    Failed(String),
    /// Verdict parsed, findings + verdict row recorded.
    Verdict {
        run_id: String,
        role: String,
        escalate: bool,
        tier_raise: Option<RiskTier>,
        /// P2: the evidence gate fired but did NOT refuse (shadow mode, or
        /// the role's refusal budget is spent) — the verdict binds as
        /// usual; `dispatch_round` records the firing as
        /// `VerdictGateRefused { refused: false }` for the P3 harvest.
        gate_refusal: Option<(String, String)>,
    },
    /// P2: the evidence gate refused the verdict (live, budget available):
    /// NOTHING binds — no finding rows, no verdict row — so the round
    /// stays open and the next tick re-dispatches the role, whose prompt
    /// carries the refusal message (the model cannot find its own errors:
    /// the message tells it where).
    Refused {
        run_id: String,
        role: String,
        gate: String,
        reason: String,
    },
}

/// What one dispatch pass ended in.
enum Dispatched {
    /// The pre-dispatch budget gate spent the task (event + summary
    /// recorded, nothing launched — mirrors `run_implementer_attempt`).
    Escalated,
    /// Every required role has a verdict row for this head: consolidate.
    Complete { escalate_roles: Vec<String> },
    /// Some required role is still without a verdict row: waiting.
    Incomplete,
}

/// One pass of the review loop for the watched head (contract §7 steps
/// 1-6). Every append is anomaly-tolerant: a rejected transition prints,
/// it never aborts the watch (12A §2).
pub fn drive_review_cycle(
    cfg: &RepoConfig,
    deps: &mut Deps,
    pr_agent: Option<(&PrAgentCfg, &str)>,
    out: &mut dyn Write,
) -> Result<StepOutcome, FlowError> {
    let Deps {
        store,
        task_id,
        omp: _,
        gh,
        ssh_key,
        known_hosts,
        prompts_dir,
        traces_dir,
        llm_endpoint,
        gh_credential,
        ..
    } = deps;
    let task_id = *task_id;
    // Same registration as the implementation drive, from registry
    // cfg — consolidation diffs run before any reviewer launch.
    factory_git::register_worktree_common(
        &factory_git::worktree_path(&cfg.worktrees_root.to_string_lossy(), &cfg.name, task_id),
        &cfg.checkout,
    );
    // The trace-redaction inventory for this task's reviewer adapters
    // (11A §6): the repo's declared secret NAMES against this process's
    // env (values live only in the daemon env; an unset knob pairs empty —
    // never a wrong value), plus the daemon's GitHub credential content.
    // Mirrors the worker/CLI construction. Reviewer containers carry
    // no credential, so there is no per-launch pair to merge.
    let traces_redactions: Vec<(String, String)> = cfg
        .secrets
        .iter()
        .map(|name| (name.clone(), std::env::var(name).unwrap_or_default()))
        .chain(std::iter::once((
            "GITHUB_TOKEN".to_string(),
            gh_credential.clone(),
        )))
        .collect();

    // 1. The head is the log's, not memory's (contract §0): latest
    // `PrCreated`/`PrUpdated`. No PR yet is not a failure — just unwatchable.
    let Some((pr_number, sha)) = store.latest_head(task_id)? else {
        return Ok(StepOutcome::Waiting);
    };
    let plan = store
        .latest_plan_version(task_id)?
        .ok_or_else(|| FlowError::Plan(format!("task {task_id}: no plan version stored")))?;
    let tier = crate::flow::plan_tier(&plan);
    let mut state = store.project(task_id)?.state;
    // Same approval-binding rule as the M2 drive: a task past
    // `AwaitingPlanApproval` has its latest plan row approved.
    let plan_approved = state != TaskState::AwaitingPlanApproval;

    // 2. Poll the check runs and UPSERT the observations (latest wins,
    // 8A §3). Any observation on a `PrOpen` head is the fact that the
    // checks started — canonical key, so the replay never double-counts.
    let runs = gh.list_check_runs(&cfg.github.owner, &cfg.github.repo, &sha)?;
    let obs: Vec<CheckObservation> = runs
        .iter()
        .map(|r| CheckObservation {
            name: r.name.clone(),
            status: r.status.clone(),
            conclusion: r.conclusion.clone(),
            details_url: r.details_url.clone(),
        })
        .collect();
    store.record_check_states(task_id, &sha, &obs)?;
    if state == TaskState::PrOpen && !runs.is_empty() {
        watch_append(
            store,
            task_id,
            &TaskEvent::CiStarted {
                head_sha: sha.clone(),
            },
            &format!("m3:ci_started:{task_id}:{sha}"),
            out,
        )?;
        state = store.project(task_id)?.state;
    }

    // 3. Roll up the required checks (empty required set ⇒ green) and
    // fingerprint the observation set so a re-poll with identical facts
    // appends nothing new.
    let rollup = store.ci_rollup(task_id, &sha, &cfg.required_checks)?;
    let fp = ci_fingerprint(&runs);
    let ci = if !rollup.failed.is_empty() {
        CiFacts::Red {
            failed: rollup.failed.iter().map(|f| f.name.clone()).collect(),
        }
    } else if rollup.green {
        CiFacts::Green
    } else if runs.is_empty() {
        CiFacts::Unknown
    } else {
        CiFacts::Pending
    };
    let facts = WatchFacts {
        head_known: true,
        plan_approved,
        ci: ci.clone(),
        round: round_facts(store, task_id, &sha)?,
        escalation_pending: store.pending_security_escalations(task_id)? > 0,
    };
    match plan_review_step(state, &facts) {
        ReviewStep::Done | ReviewStep::PollCi => Ok(StepOutcome::Waiting),
        ReviewStep::FixCi { failed } => {
            watch_append(
                store,
                task_id,
                &TaskEvent::CiCompleted {
                    head_sha: sha.clone(),
                    green: false,
                },
                &format!("m3:ci_done:{task_id}:{sha}:{fp}"),
                out,
            )?;
            // Red CI is the taxonomy's `Ci` failure: `apply` routes
            // `ChecksAndReview → Implementing` for the fix batch (§7).
            watch_append(
                store,
                task_id,
                &TaskEvent::AgentRunFailed {
                    run_id: "ci".into(),
                    kind: FailureKind::Ci,
                },
                &format!("m3:ci_fail:{task_id}:{sha}:{fp}"),
                out,
            )?;
            writeln!(
                out,
                "task {task_id}: CI red at {sha} ({} failing check(s)) — fix batch next",
                failed.len()
            )?;
            Ok(StepOutcome::Waiting)
        }
        step @ (ReviewStep::StartRound | ReviewStep::AwaitVerdicts | ReviewStep::Consolidate) => {
            watch_append(
                store,
                task_id,
                &TaskEvent::CiCompleted {
                    head_sha: sha.clone(),
                    green: true,
                },
                &format!("m3:ci_done:{task_id}:{sha}:{fp}"),
                out,
            )?;
            let worktree = prepare_worktree(cfg, ssh_key, known_hosts, task_id, &sha)?;
            let dispatched = if facts.round == RoundFacts::ClosedForHead {
                Dispatched::Complete {
                    escalate_roles: Vec::new(),
                }
            } else {
                let fresh = step == ReviewStep::StartRound;
                if fresh {
                    // 4. One round per head, forever (`m3:review` dedup):
                    // this append is what increments `review_round`, and a
                    // replay lands on the same key so it never double-counts.
                    watch_append(
                        store,
                        task_id,
                        &TaskEvent::ReviewStarted {
                            head_sha: sha.clone(),
                        },
                        &format!("m3:review:{task_id}:{sha}"),
                        out,
                    )?;
                }
                dispatch_round(
                    cfg,
                    store,
                    prompts_dir,
                    traces_dir,
                    task_id,
                    pr_number,
                    &sha,
                    tier,
                    &plan,
                    &worktree,
                    pr_agent,
                    llm_endpoint.as_deref(),
                    &traces_redactions,
                    fresh,
                    out,
                )?
            };
            match dispatched {
                Dispatched::Escalated => Ok(StepOutcome::Escalated),
                Dispatched::Incomplete => Ok(StepOutcome::Waiting),
                Dispatched::Complete { escalate_roles } => {
                    // 5. Consolidation + security gate + comments.
                    consolidate_round(
                        cfg,
                        store,
                        gh,
                        task_id,
                        pr_number,
                        &sha,
                        &worktree,
                        &escalate_roles,
                        out,
                    )?;
                    // 6. Ready presentation, whatever closed the round.
                    let ci_green = store.ci_rollup(task_id, &sha, &cfg.required_checks)?.green;
                    present_ready(
                        cfg, store, gh, task_id, pr_number, &sha, ci_green, tier, out,
                    )?;
                    Ok(StepOutcome::Waiting)
                }
            }
        }
        ReviewStep::DispatchReviewers { roles } => {
            // The pure core never returns this; the driver executes it
            // inside `StartRound`/`AwaitVerdicts`. Reaching it means the
            // roles were computed elsewhere — poll instead of guessing.
            let _ = roles;
            Ok(StepOutcome::Waiting)
        }
    }
}

/// What GitHub's poll of the task branch said — the fact the drive arms
/// need beyond the `StepOutcome` (issue #36): a parked, deferred, or
/// stranded outcome on a MERGED (or closed) PR is never permission to
/// keep driving. `NoPr`/`Open` are the only observations that license an
/// implementation or review drive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrPoll {
    /// The branch has no PR on GitHub (not yet created, or the crash
    /// window between push and `PrCreated`).
    NoPr,
    /// An open PR (adopted when the row had no recorded head; the head
    /// was reconciled when it moved).
    Open,
    /// A merged PR — whatever the closeout/guard/defer did with it.
    Merged,
    /// A PR closed on GitHub without merging (parked `Escalated`).
    ClosedUnmerged,
}

/// The merge observer (contract §7 `observe_merge`): polls GitHub for the
/// branch's PR, then `apply_merge_observation` decides. For `AwaitingMerge`
/// — and for stale `PrOpen`/`ChecksAndReview` rows whose PR got merged —
/// reconcile the head, then close out. A merged PR whose log still watches
/// appends the observed facts in order under their CANONICAL keys so the
/// replay stays exact (12A §9 human merge; the exit-run closeout of tasks
/// 1 and 3).
///
/// Returns the step outcome PLUS the [`PrPoll`] fact: callers driving work
/// after the observation (the review cycle, the implementation drive) MUST
/// consult it — `StepOutcome::Waiting` alone covers both "no PR yet, keep
/// driving" and "merged but deferred/stranded, STOP driving" (issue #36:
/// the catch-all arm used to read any non-`Merged` outcome as license to
/// drive, re-running the implementer onto an already-merged head).
///
/// STALE-HEAD GATE (task-17 incident, 2026-12-08, discordmod PR #37):
/// the merged closeout certifies `Merged` ONLY when the head GitHub
/// reports equals the head the daemon last recorded/pushed
/// (`store.latest_head`). That day a fix batch pushed 77aed57 onto PR #37
/// at 22:01:08Z; the PR was merged moments later against the pre-fix head
/// b6bca65 (squash 7e16f0d), dropping the fix from master — recovered by
/// hand as 86df14d. A mismatch (or no recorded head) DEFERS: warn every
/// tick, write nothing, stay `AwaitingMerge` until a human acts.
pub fn observe_merge(
    cfg: &RepoConfig,
    deps: &mut Deps,
    out: &mut dyn Write,
) -> Result<(StepOutcome, PrPoll), FlowError> {
    let Deps {
        store, task_id, gh, ..
    } = deps;
    let task_id = *task_id;
    let branch = factory_git::branch_name(task_id);
    let Some(pr) = gh.pr_for_branch(&cfg.github.owner, &cfg.github.repo, &branch)? else {
        // No PR on GitHub: nothing to observe — the drive may proceed.
        return Ok((StepOutcome::Waiting, PrPoll::NoPr));
    };
    apply_merge_observation(cfg, store, task_id, &pr, out)
}

/// Everything `observe_merge` decides after the poll: the open-PR head
/// reconcile, the merged closeout behind the stale-head gate, and the
/// factory merge guard. The IO shell above does the one GitHub poll; this
/// half is the replayable decision (the module's own convention — "the IO
/// drivers below do nothing a decision core could not replay"), driven
/// directly by `mod tests` over a scripted `PrState`, the way the guard
/// tests drive the closeout.
fn apply_merge_observation(
    cfg: &RepoConfig,
    store: &Store,
    task_id: u64,
    pr: &PrState,
    out: &mut dyn Write,
) -> Result<(StepOutcome, PrPoll), FlowError> {
    if !pr.merged {
        // A PR closed without merge is dead: the factory never merges and
        // cannot apply a closeout to it. Park honestly instead of waiting
        // on a closed PR forever — task 4 watched PR #19 closed on GitHub
        // for 7 days while the board said merge_ready (12A §9).
        if pr.closed {
            return Ok((
                observe_pr_closed(store, task_id, pr.number, out)?,
                PrPoll::ClosedUnmerged,
            ));
        }
        // Open PR: adopt or reconcile. A row with NO recorded head whose
        // branch carries an open PR was opened by a human (or a drive
        // crashed between push and its `PrCreated` append): adopt it under
        // the drive's canonical `pr:{task}:{pr}` key — the results-gate
        // resolution (12A §10: "open the PR, then resume") for the rows the
        // gate parks at pr_number=None — and the watch owns the row from
        // here (`PrOpen`). A row WITH a recorded head reconciles a moved
        // head: the human may have pushed (12A §9).
        match store.latest_head(task_id)? {
            Some((_, recorded)) if recorded != pr.head_sha => {
                watch_append(
                    store,
                    task_id,
                    &TaskEvent::PrUpdated {
                        head_sha: pr.head_sha.clone(),
                    },
                    &format!("m3:prupd:{task_id}:{}", pr.head_sha),
                    out,
                )?;
                writeln!(
                    out,
                    "task {task_id}: head reconciled {} -> {} (human push)",
                    recorded, pr.head_sha
                )?;
            }
            None => {
                let appended = watch_append(
                    store,
                    task_id,
                    &TaskEvent::PrCreated {
                        pr_number: pr.number,
                        head_sha: pr.head_sha.clone(),
                    },
                    &format!("pr:{task_id}:{}", pr.number),
                    out,
                )?;
                if appended {
                    store.add_pr_update(task_id)?; // the PR counts against the budget (12A §10)
                }
                store.set_pr_url(
                    task_id,
                    &format!(
                        "https://github.com/{}/{}/pull/{}",
                        cfg.github.owner, cfg.github.repo, pr.number
                    ),
                )?;
                writeln!(
                    out,
                    "task {task_id}: adopting open PR #{} at {} — no recorded head; the row watches from PrOpen",
                    pr.number, pr.head_sha
                )?;
            }
            _ => {}
        }
        return Ok((StepOutcome::Waiting, PrPoll::Open));
    }
    let sha = pr.merge_sha.clone().unwrap_or_else(|| pr.head_sha.clone());
    // Stale-head gate (task-17 incident, 2026-12-08, discordmod PR #37):
    // the closeout below IS the daemon's merge — it certifies the row
    // `Merged` and revokes its mints — so it may only ever certify the
    // head the daemon last recorded/pushed (`store.latest_head`). That
    // day a fix batch pushed 77aed57 onto PR #37 at 22:01:08Z (recorded
    // as `PrUpdated`), and moments later the PR was merged against the
    // pre-fix head b6bca65 (squash 7e16f0d) — the fix left master, and
    // the pre-gate closeout certified the stale merge anyway. A mismatch
    // (or no recorded head at all) DEFERS: one loud warning, nothing
    // written, the row stays where it is. The warning repeats per tick
    // on purpose (15s poll — a stuck integrity anomaly must not go
    // quiet; the latched restart gate's keeps-printing precedent,
    // worker.rs): transient GitHub head lag converges on a later poll,
    // a permanent mismatch stays loud until a human acts (the verbs the
    // warning suggests are state-derived — issue #35). The gate runs
    // BEFORE the factory guard:
    // the guard's packet promises "merge-confirm or resume applies this closeout" — a lie
    // on a stale head — so a factory repo with a mismatched head defers
    // too, with no park.
    let recorded = store.latest_head(task_id)?;
    let verified = recorded
        .as_ref()
        .is_some_and(|(_, head)| *head == pr.head_sha);
    if !verified {
        let recorded_head = recorded
            .as_ref()
            .map(|(_, head)| head.as_str())
            .unwrap_or("<none recorded>");
        let projection = store.project(task_id)?;
        // Issue #35: suggest only the verbs the state machine actually
        // accepts from this state — the old fixed "(takeover/resume/
        // cancel)" list sent `PrOpen` rows down two dead ends.
        let verbs = factory_core::state::reconciliation_verbs(&projection);
        writeln!(
            out,
            "task {task_id}: PR #{} merged at head {}{} — STALE HEAD: the daemon last recorded/pushed {recorded_head}; the merged head is NOT the verified head, so the closeout is DEFERRED — no events written, the row stays {:?} until a human reconciles ({})",
            pr.number,
            pr.head_sha,
            pr.merge_sha
                .as_deref()
                .map(|m| format!(" (merge commit {m})"))
                .unwrap_or_default(),
            projection.state,
            verbs.join("/"),
        )?;
        return Ok((StepOutcome::Waiting, PrPoll::Merged));
    }
    // Observe-only on the factory's own repo (M4-review defect 9, owner
    // policy 2026-12-02): a human merged a factory PR on GitHub — do NOT
    // walk the row terminal. The task parks `Escalated { reason:
    // FactoryMergeGuard }` with a packet saying a merge happened that
    // the daemon is not authorized to apply; `factory merge-confirm` or
    // `factory resume` makes the next observe APPLY the closeout (the
    // `EscalationResume`); the resume itself returned the row to its watch
    // state; the following
    // observe appends the merged sequence — round-2 item 1),
    // `EscalationAbandon`/takeover leaves the row for the human. The
    // mechanical rule lives here, not in a reviewer verdict (AGENTS.md:
    // the code enforces).
    // One replay read serves both the factory guard's phase and the
    // closeout's bridge choice (issue #31).
    let replay = store.replay(task_id)?;
    if cfg.is_factory {
        match merge_guard_phase(&replay, task_id, pr.number) {
            GuardPhase::Resumed => {
                writeln!(
                    out,
                    "task {task_id}: factory merge guard resumed for PR #{} — applying the merged closeout",
                    pr.number
                )?;
                // fall through to the generic merged closeout below
            }
            phase => {
                if phase == GuardPhase::Fresh {
                    // The park append IS the packet gate: `record`'s bool
                    // says whether this tick created the park. The packet
                    // is written exactly there — a parked row used to
                    // rewrite it every tick (round-2 item 1).
                    let appended = watch_append(
                        store,
                        task_id,
                        &TaskEvent::Escalated {
                            reason: factory_core::event::EscalationReason::FactoryMergeGuard,
                        },
                        &format!("m3:factory_merge_guard:{task_id}:{}", pr.number),
                        out,
                    )?;
                    if appended {
                        let summary = crate::worker::escalation_summary(
                            factory_core::event::EscalationReason::FactoryMergeGuard,
                            &[format!(
                                "PR #{n} merged at {sha} on the factory's own repo; the daemon applies merges on other repos but factory master is owner-gated — merge-confirm or resume applies this closeout, abandon leaves the row",
                                n = pr.number
                            )],
                            &replay,
                        );
                        store.write_escalation(task_id, "factory_merge_guard", &summary)?;
                        writeln!(
                            out,
                            "task {task_id}: factory PR #{} merged at {sha} — merge NOT auto-applied (factory master is owner-gated); packet written; merge-confirm or resume to apply, abandon to leave the row",
                            pr.number
                        )?;
                    }
                }
                return Ok((StepOutcome::Escalated, PrPoll::Merged));
            }
        }
    }
    let state = store.project(task_id)?.state;
    // Issue #31: the closeout's synthetic `PrCreated` dedups against the
    // REAL creation event when it is already in the replay — and the walk
    // then strands from `Implementing` (task 28: the row could never
    // reach `Merged`). The replay decides which bridge the closeout uses.
    let pr_key = format!("pr:{task_id}:{}", pr.number);
    let pr_created_seen = replay.iter().any(|r| r.dedup_key == pr_key);
    // Stale-row closeout: append exactly the watch events this head would
    // have produced, under the watch's own dedup keys (12A §9). The pure
    // `merged_closeout` is the single source of that sequence — tested to
    // project to `Merged` from every non-terminal PR state, so a merged PR
    // closes cleanly instead of parking (never budget-escalated).
    for (event, key) in merged_closeout(state, task_id, pr.number, &sha, pr_created_seen) {
        watch_append(store, task_id, &event, &key, out)?;
    }
    if store.project(task_id)?.state == TaskState::Merged {
        // No credential dies here: task containers carry none
        // (2026-12-11 audit) — closeout is pure event bookkeeping.
        writeln!(out, "task {task_id}: PR merged at {sha} — task closed")?;
        return Ok((StepOutcome::Merged, PrPoll::Merged));
    }
    // The closeout did NOT land (a future stranding regression): the poll
    // fact still says the PR is merged — the drive arms must STOP here.
    Ok((StepOutcome::Waiting, PrPoll::Merged))
}

/// The closed-PR park phase, read PURELY from the replay (the merge
/// guard's shape, 12A §9): `Fresh` parks on this tick (append + packet,
/// exactly once); `Parked` waits quietly (no packet rewrite per tick);
/// `Resumed` is a human continue WHILE the PR is still closed — the park
/// repeats under the next cycle key, because a closed PR has no closeout
/// to apply and the watch must not pretend otherwise.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClosedPhase {
    Fresh,
    Parked,
    Resumed,
}

fn pr_closed_phase(replay: &[Recorded], task_id: u64, pr_number: u64) -> ClosedPhase {
    let prefix = format!("m3:pr_closed:{task_id}:{pr_number}:");
    let last = replay
        .iter()
        .filter(|r| r.dedup_key.starts_with(&prefix))
        .max_by_key(|r| r.seq);
    match last {
        None => ClosedPhase::Fresh,
        Some(last) => {
            if replay
                .iter()
                .any(|r| r.seq > last.seq && matches!(r.event, TaskEvent::EscalationResume))
            {
                ClosedPhase::Resumed
            } else {
                ClosedPhase::Parked
            }
        }
    }
}

/// The closed-PR park key for one cycle: `m3:pr_closed:{task}:{pr}:{cycle}`
/// with `cycle` = 1 + the parks already in the replay. The trailing
/// separator keeps task/PR numbers unambiguous (`:19:` never matches
/// `:190:`).
fn pr_closed_key(task_id: u64, pr_number: u64, replay: &[Recorded]) -> String {
    let prefix = format!("m3:pr_closed:{task_id}:{pr_number}:");
    let cycle = 1 + replay
        .iter()
        .filter(|r| r.dedup_key.starts_with(&prefix))
        .count();
    format!("{prefix}{cycle}")
}

/// Park a row whose watched PR was closed on GitHub without merging. The
/// park rides the existing `Escalated` edge (legal from every watch state,
/// origin preserved in `pre_escalation`): `escalate resume` continues only
/// once the PR is open again — the next observe re-parks while it is still
/// closed (cycle 2, 3, …); `escalate abandon` rejects terminally. The
/// packet gate is the append's bool, exactly the merge guard's rule.
fn observe_pr_closed(
    store: &Store,
    task_id: u64,
    pr_number: u64,
    out: &mut dyn Write,
) -> Result<StepOutcome, FlowError> {
    let replay = store.replay(task_id)?;
    let phase = pr_closed_phase(&replay, task_id, pr_number);
    if phase == ClosedPhase::Parked {
        // Already parked for this closure and no owner decision since:
        // quiet wait, no packet rewrite per tick.
        return Ok(StepOutcome::Escalated);
    }
    let key = pr_closed_key(task_id, pr_number, &replay);
    let mut failing = vec![format!(
        "PR #{n} was closed on GitHub without merging — the factory never \
         merges and a closed PR carries no closeout; the watch cannot \
         continue until the PR is open again.",
        n = pr_number
    )];
    if phase == ClosedPhase::Resumed {
        failing.push(format!(
            "resumed while the PR was still closed — reopening it (or \
             replacing it with a new PR on the task branch) is the \
             precondition; re-parked under {key}"
        ));
    }
    let appended = watch_append(
        store,
        task_id,
        &TaskEvent::Escalated {
            reason: factory_core::event::EscalationReason::PrClosedUnmerged,
        },
        &key,
        out,
    )?;
    if appended {
        let summary = crate::worker::escalation_summary(
            factory_core::event::EscalationReason::PrClosedUnmerged,
            &failing,
            &replay,
        );
        store.write_escalation(task_id, "pr_closed", &summary)?;
        writeln!(
            out,
            "task {task_id}: PR #{n} closed unmerged — parked Escalated; packet written; resume continues only once the PR is open again, abandon rejects",
            n = pr_number,
            task_id = task_id
        )?;
    }
    Ok(StepOutcome::Escalated)
}

/// The merge-guard phase, read PURELY from the replay (round-2 item 1).
/// The replay — not the state column — is the source of truth: the human's
/// `EscalationResume` event IS the owner decision to apply the merge, and
/// a state read cannot distinguish "parked, waiting" from "resumed, still
/// merged". Three honest answers, no anomalies swallowed:
/// `Fresh` park on this tick (append + packet, exactly once); `Parked`
/// wait quietly (no packet rewrite per tick); `Resumed` fall through to
/// the merged closeout. A resume recorded BEFORE the guard event (an
/// older, unrelated escalation resumed) is still `Parked`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GuardPhase {
    Fresh,
    Parked,
    Resumed,
}

fn merge_guard_phase(replay: &[Recorded], task_id: u64, pr_number: u64) -> GuardPhase {
    let key = format!("m3:factory_merge_guard:{task_id}:{pr_number}");
    let guard_seq = replay.iter().find(|r| r.dedup_key == key).map(|r| r.seq);
    let confirmed_after = |seq| {
        replay.iter().any(|r| {
            r.seq > seq
                && matches!(
                    r.event,
                    TaskEvent::EscalationResume | TaskEvent::PrMergedConfirmed { .. }
                )
        })
    };
    match guard_seq {
        // A confirm can arrive before any park (for example, a row in
        // HumanTakeover or another state the observer never schedules).
        None if replay
            .iter()
            .any(|r| matches!(r.event, TaskEvent::PrMergedConfirmed { .. })) =>
        {
            GuardPhase::Resumed
        }
        None => GuardPhase::Fresh,
        Some(seq) if confirmed_after(seq) => GuardPhase::Resumed,
        Some(_) => GuardPhase::Parked,
    }
}

/// The closeout event sequence a merged PR's row needs from `state`: exactly
/// the watch events this head would have produced, under the watch's own
/// dedup keys, ending in `Merged` (12A §9 human merge / stale-row closeout).
/// Pure and replayable; `state::apply` accepts the whole sequence for every
/// non-terminal PR state (verified in the tests), which is what lets a
/// `PrOpen`/`ChecksAndReview` row whose PR got merged close cleanly instead of
/// budget-parking on the review dispatch.
///
/// `pr_number` is the REAL number the observer read from GitHub (M4-review
/// finding 7): the synthetic `PrCreated` used to carry 0 under a key the
/// real event never used, and `Store::record` writes `tasks.pr_number`
/// unconditionally on `PrCreated` — so a stale-row closeout (task 9)
/// recorded PR #0 in the very row a human merged at #25. The event now
/// carries the observed number and lives under the flow's canonical key
/// `pr:{task_id}:{number}`, so if the real event is in the log this one is
/// the deduped no-op the doc always claimed, and if it is NOT (the crash
/// window this path exists for) the row keeps the true number anyway.
///
/// `pr_created_seen` says whether that canonical key is ALREADY in the
/// replay (issue #31, task 28): when it is, the synthetic `PrCreated`
/// dedups to a no-op and the walk strands from `Implementing` — every
/// following event is rejected illegal there and the row never reaches
/// `Merged`. The bridge then becomes a `PrUpdated` under a closeout-only
/// key: the existing legal edge `Implementing -> PrOpen` ("the pushed head
/// is watched again"). `Approved` — the guard-park shape (issue #36, task
/// 26) — first walks down to `Implementing` with a synthetic
/// `ImplementationStarted`: the only legal edge, and a consistent
/// `Approved` projection has no real one in the replay to dedup against.
fn merged_closeout(
    state: TaskState,
    task_id: u64,
    pr_number: u64,
    sha: &str,
    pr_created_seen: bool,
) -> Vec<(TaskEvent, String)> {
    let mut seq = Vec::new();
    // `Approved` — the guard-park shape (issue #36, task 26) — first walks
    // down to `Implementing` with a synthetic `ImplementationStarted`: the
    // only legal edge, and a consistent `Approved` projection has no real
    // one in the replay to dedup against. (A prefix step, NOT a recursion
    // into the `Implementing` arm: that arm's sequence ends in `Merged`,
    // and a second one would hit the terminal state.)
    let state = if state == TaskState::Approved {
        seq.push((
            TaskEvent::ImplementationStarted {
                run_id: format!("closeout-{task_id}-{pr_number}"),
            },
            format!("impl:closeout:{task_id}:{pr_number}"),
        ));
        TaskState::Implementing
    } else {
        state
    };
    match state {
        // A row parked BEFORE the PR watch ran (`Implementing`: escalation
        // origin after a fix-batch round, or a crash between push and
        // watch). The bridge is the one legal edge out of `Implementing`
        // toward the PR: the real `PrCreated` when the replay never
        // recorded one (the crash window this path exists for), else a
        // `PrUpdated` under a closeout-only key — the synthetic one would
        // dedup to a no-op and strand the walk (issue #31).
        TaskState::Implementing => {
            if pr_created_seen {
                seq.push((
                    TaskEvent::PrUpdated {
                        head_sha: sha.to_string(),
                    },
                    format!("m3:closeout_bridge:{task_id}:{pr_number}:{sha}"),
                ));
            } else {
                seq.push((
                    TaskEvent::PrCreated {
                        pr_number,
                        head_sha: sha.to_string(),
                    },
                    format!("pr:{task_id}:{pr_number}"),
                ));
            }
            seq.push((
                TaskEvent::CiStarted {
                    head_sha: sha.to_string(),
                },
                format!("m3:ci_started:{task_id}:{sha}"),
            ));
            seq.push((
                TaskEvent::ReviewStarted {
                    head_sha: sha.to_string(),
                },
                format!("m3:review:{task_id}:{sha}"),
            ));
            seq.push((
                TaskEvent::FindingsConsolidated {
                    head_sha: sha.to_string(),
                    blocking: 0,
                },
                format!("m3:consolidated:{task_id}:{sha}"),
            ));
        }
        TaskState::PrOpen => {
            seq.push((
                TaskEvent::CiStarted {
                    head_sha: sha.to_string(),
                },
                format!("m3:ci_started:{task_id}:{sha}"),
            ));
            seq.push((
                TaskEvent::ReviewStarted {
                    head_sha: sha.to_string(),
                },
                format!("m3:review:{task_id}:{sha}"),
            ));
            seq.push((
                TaskEvent::FindingsConsolidated {
                    head_sha: sha.to_string(),
                    blocking: 0,
                },
                format!("m3:consolidated:{task_id}:{sha}"),
            ));
        }
        TaskState::ChecksAndReview => {
            seq.push((
                TaskEvent::ReviewStarted {
                    head_sha: sha.to_string(),
                },
                format!("m3:review:{task_id}:{sha}"),
            ));
            seq.push((
                TaskEvent::FindingsConsolidated {
                    head_sha: sha.to_string(),
                    blocking: 0,
                },
                format!("m3:consolidated:{task_id}:{sha}"),
            ));
        }
        // `AwaitingMerge` — and anything already terminal — needs nothing
        // but the `Merged` event itself.
        _ => {}
    }
    seq.push((
        TaskEvent::Merged {
            sha: sha.to_string(),
        },
        format!("m3:merged:{task_id}:{sha}"),
    ));
    seq
}

// ------------------------------------------------------------- internals

/// Append one watch event; an illegal transition is an anomaly print (the
/// human or a parallel closeout already moved the task), never an abort —
/// `Recorder::record_keyed` semantics with 12A §2 tolerance. Returns
/// whether THIS call appended (fresh appends are the posting trigger for
/// the findings digest).
fn watch_append(
    store: &Store,
    task_id: u64,
    event: &TaskEvent,
    key: &str,
    out: &mut dyn Write,
) -> Result<bool, FlowError> {
    match store.record(task_id, event, key) {
        Ok(appended) => Ok(appended),
        Err(StoreError::Transition(t)) => {
            writeln!(out, "task {task_id}: anomaly, event {key} rejected — {t}")?;
            Ok(false)
        }
        Err(e) => Err(e.into()),
    }
}

/// Short fingerprint of the poll: sorted `name=status:conclusion` lines,
/// hashed, 16 hex chars. Two polls with the same facts produce the same
/// fp, so the `CiCompleted` dedup key makes the second poll append-free.
fn ci_fingerprint(runs: &[factory_github::CheckRun]) -> String {
    let mut lines: Vec<String> = runs
        .iter()
        .map(|r| {
            format!(
                "{}={}:{}",
                r.name,
                r.status,
                r.conclusion.as_deref().unwrap_or("-")
            )
        })
        .collect();
    lines.sort();
    hash_body(&lines.join("\n"))[..16].to_string()
}

/// The round's relation to this head, from the log (the events are the
/// source of truth, 12A §1).
fn round_facts(store: &Store, task_id: u64, sha: &str) -> Result<RoundFacts, FlowError> {
    let mut opened = false;
    let mut closed = false;
    for rec in store.replay(task_id)? {
        match &rec.event {
            TaskEvent::ReviewStarted { head_sha } if head_sha == sha => opened = true,
            TaskEvent::FindingsConsolidated { head_sha, .. } if head_sha == sha => closed = true,
            _ => {}
        }
    }
    Ok(if closed {
        RoundFacts::ClosedForHead
    } else if opened {
        RoundFacts::Open
    } else {
        RoundFacts::None
    })
}

/// The task worktree, ready for inspection at exactly `sha`: fetch (the
/// head may be newer than anything local), idempotent worktree creation
/// (a crashed watcher may have lost nothing, or everything pre-push),
/// then the detached freeze (contract §7 step 4).
fn prepare_worktree(
    cfg: &RepoConfig,
    default_key: &std::path::Path,
    known_hosts: &std::path::Path,
    task_id: u64,
    sha: &str,
) -> Result<std::path::PathBuf, FlowError> {
    let planned =
        factory_git::worktree_path(&cfg.worktrees_root.to_string_lossy(), &cfg.name, task_id);
    if !planned.exists() {
        factory_git::create_worktree(
            &cfg.checkout,
            &cfg.worktrees_root,
            &cfg.name,
            task_id,
            &cfg.base_branch,
        )?;
    }
    factory_git::fetch_ssh(
        &cfg.checkout,
        &cfg.github.ssh_url(),
        cfg.deploy_key_or(default_key),
        known_hosts,
    )?;
    factory_git::checkout_detached(&planned, sha)?;
    Ok(planned)
}

/// Required reviewer roles for the tier: the registry list mapped through
/// `AgentRole::from_name` (unknown names are a registry bug, skipped with a
/// line), tier 1 truncated to the first (8A §6 gates).
fn required_roles(
    cfg: &RepoConfig,
    tier: RiskTier,
    out: &mut dyn Write,
) -> Result<Vec<(String, AgentRole)>, FlowError> {
    let mut roles: Vec<(String, AgentRole)> = Vec::new();
    for name in &cfg.reviewers {
        match AgentRole::from_name(name) {
            Some(role) => roles.push((name.clone(), role)),
            None => writeln!(
                out,
                "task registry: reviewer {name:?} is not a known role; skipped"
            )?,
        }
    }
    if tier == RiskTier::Tier1 {
        roles.truncate(1);
    }
    Ok(roles)
}

/// Whether `reviewer` has a verdict row for `sha`. Approvals are the strong
/// signal; a `changes`/`escalate` verdict is identified through the findings
/// it filed. (8A §2: reviewers classify, not complain — a non-approval that
/// filed nothing gets re-dispatched, which is a wasted read-only run, never
/// a wrong gate.)
fn role_verdict_recorded(
    store: &Store,
    task_id: u64,
    sha: &str,
    reviewer: &str,
) -> Result<bool, StoreError> {
    if store.reviewers_approved(task_id, sha, &[reviewer.to_string()])? {
        return Ok(true);
    }
    Ok(store
        .findings_for(task_id, sha)?
        .iter()
        .any(|f| f.reviewer == reviewer))
}

/// Dispatch the roles still without verdict rows (one std::thread each,
/// joined here — consolidation NEVER runs on a half-joined round), plus the
/// concurrent pr-agent advisory pass when this drive opened the round
/// (contract §10). Run rows bookend every launch (12A §4).
#[allow(clippy::too_many_arguments)]
fn dispatch_round(
    cfg: &RepoConfig,
    store: &Store,
    prompts_dir: &std::path::Path,
    traces_dir: &std::path::Path,
    task_id: u64,
    pr_number: u64,
    sha: &str,
    tier: RiskTier,
    plan: &PlanRow,
    worktree: &std::path::Path,
    pr_agent: Option<(&PrAgentCfg, &str)>,
    llm_endpoint: Option<&str>,
    traces_redactions: &[(String, String)],
    fresh_round: bool,
    out: &mut dyn Write,
) -> Result<Dispatched, FlowError> {
    let roles = required_roles(cfg, tier, out)?;
    let pending: Vec<(String, AgentRole)> = roles
        .iter()
        .filter(|(name, _)| !role_verdict_recorded(store, task_id, sha, name).unwrap_or(false))
        .cloned()
        .collect();
    if pending.is_empty() {
        return Ok(Dispatched::Complete {
            escalate_roles: Vec::new(),
        });
    }

    // Budget gate BEFORE dispatch (12A §10), mirroring the implementer:
    // a spent budget launches nothing. DORMANT since 2026-12-09 (owner
    // directive): `budget_exhausted` returns None — caps removed, usage is
    // a tracked metric — so this gate never fires; the machinery stays.
    let first_run_id = format!(
        "factory-task{task_id}-{}-{}",
        pending[0].0,
        store.next_attempt(task_id, &pending[0].0)?
    );
    if let Some(name) = budget_exhausted(store, task_id, tier)? {
        escalate_budget(store, task_id, name, &first_run_id)?;
        writeln!(
            out,
            "task {task_id}: budget `{name}` exhausted before reviewer dispatch"
        )?;
        return Ok(Dispatched::Escalated);
    }

    let interrupt_detail = serde_json::to_string(&InterruptReason::ProcessExit { code: None })?;
    let failure_detail = serde_json::to_string(&FailureKind::Agent)?;
    // P2 evidence gate (policy-gated on `[repos.modulation]`): the round's
    // touched paths (the R2 production-diff condition) and each pending
    // role's unanswered refusal note (the re-dispatch prompt carries it —
    // the model cannot find its own errors, only correct them when told
    // where). Dark => no git call, no scan: the dispatch stays
    // byte-identical to the pre-feature shape.
    let gate_policy = gates::GatePolicy::of(cfg);
    let touched = if gate_policy.enabled {
        // A git failure degrades the gate input, never the dispatch: an
        // empty touched list makes the R2 condition unfireable (the safe
        // direction — a refused round is worse than an ungated one).
        factory_git::touched_paths(worktree, &cfg.base_branch).unwrap_or_default()
    } else {
        Vec::new()
    };
    let replay = if gate_policy.enabled {
        store.replay(task_id)?
    } else {
        Vec::new()
    };
    let mut handles: Vec<JoinHandle<Result<RoleEnd, StoreError>>> = Vec::new();
    let step = ReviewStep::DispatchReviewers {
        roles: pending.iter().map(|(n, _)| n.clone()).collect(),
    };
    writeln!(out, "task {task_id}: {step:?}")?;
    // Criterion evidence record (8A §3): the orchestrator-executed bound
    // checks for this exact SHA, rendered beside the acceptance criteria;
    // computed once per round (empty when the plan declares none — the
    // prompt stays byte-identical to the pre-feature shape).
    let criterion_evidence = criterion_evidence_block(store, task_id, sha, &plan.body)?;
    for (name, role) in pending {
        let attempt = store.next_attempt(task_id, &name)?;
        let run_id = format!("factory-task{task_id}-{name}-{attempt}");
        store.start_run(task_id, &run_id, attempt, &name)?;
        let (mut launch, mut prompt) = role_launch_and_prompt(
            cfg,
            prompts_dir,
            traces_dir,
            task_id,
            worktree,
            &name,
            role,
            attempt,
            plan,
            sha,
            tier,
            &criterion_evidence,
            llm_endpoint,
            // The SAME policy that enforces this round's verdicts shapes
            // the prompt: taught == enforced (a dark round is never told
            // of a refusal that cannot come).
            gate_policy,
        )?;
        // Progressive tool disclosure (gap 7): stage the pinned overlay
        // + block for this reviewer; catalog missing = None = baseline.
        launch.tool_disclosure = stage_tool_disclosure(prompts_dir, traces_dir, task_id);
        // P2: a refused verdict re-dispatches with its refusal message —
        // the role's most recent unanswered refusal (nothing has
        // consolidated over it) rides the prompt.
        if gate_policy.enabled {
            if let Some(note) = gates::latest_unanswered_refusal(
                &replay,
                &format!("factory-task{task_id}-{name}-"),
                |ev| matches!(ev, TaskEvent::FindingsConsolidated { .. }),
            ) {
                prompt.push_str(&format!(
                    "\n\n## Evidence-gate refusal (your previous verdict did not bind)\n\n\
                     {note}\n\nFix exactly what it names in this run — the verdict is \
                     cross-checked against the run trace and the round's diff before it \
                     binds.\n"
                ));
            }
        }
        let store = store.clone();
        let traces = traces_dir.to_path_buf();
        let sha = sha.to_string();
        let interrupt_detail = interrupt_detail.clone();
        let failure_detail = failure_detail.clone();
        let redactions = traces_redactions.to_vec();
        let touched = touched.clone();
        handles.push(std::thread::spawn(move || {
            reviewer_run(
                &store,
                &traces,
                task_id,
                &name,
                &run_id,
                &launch,
                &prompt,
                &sha,
                &interrupt_detail,
                &failure_detail,
                redactions,
                gate_policy,
                touched,
            )
        }));
    }

    // §10: the advisory pr-agent pass rides the fresh round, concurrent,
    // advisory bookkeeping only — NEVER an event, NEVER a state change.
    let mut agent_handle: Option<JoinHandle<Result<Option<String>, StoreError>>> = None;
    if fresh_round {
        if let Some((pa, token)) = pr_agent {
            let run_id = format!("factory-task{task_id}-pragent-{}", &sha[..7.min(sha.len())]);
            if store.run_exists(&run_id)? {
                writeln!(
                    out,
                    "task {task_id}: pr-agent pass for {run_id} already exists"
                )?;
            } else {
                store.start_run(task_id, &run_id, 1, "pr-agent")?;
                let pa = pa.clone();
                let token = token.to_string();
                let pr_url = format!(
                    "https://github.com/{}/{}/pull/{pr_number}",
                    cfg.github.owner, cfg.github.repo
                );
                let store = store.clone();
                // Narrowed advisory bind (finding 17): the checkout under
                // review, ro — never the host root.
                let checkout = cfg.checkout.clone();
                agent_handle = Some(std::thread::spawn(move || {
                    let res = run_pr_agent_review(
                        &pa,
                        &token,
                        &pr_url,
                        AGENT_TIMEOUT_SECS,
                        &run_id,
                        &checkout,
                    );
                    match res {
                        Ok(text) => {
                            let usage = extract_run_usage(&text);
                            store.finish_run(
                                &run_id,
                                RunStatusName::Completed,
                                None,
                                None,
                                Some(usage.tokens as i64),
                                Some(usage.tool_calls as i64),
                            )?;
                            Ok(None)
                        }
                        Err(e) => {
                            store.finish_run(
                                &run_id,
                                RunStatusName::Failed,
                                Some(&e.to_string()),
                                None,
                                None,
                                None,
                            )?;
                            Ok(Some(format!("pr-agent advisory pass failed: {e}")))
                        }
                    }
                }));
            }
        }
    }

    // Join everything before interpreting anything (the consolidation
    // below reads the verdict rows these threads wrote).
    let mut ends = Vec::new();
    for h in handles {
        ends.push(
            h.join()
                .map_err(|_| FlowError::Plan("reviewer thread panicked".into()))??,
        );
    }
    let advisory = if let Some(h) = agent_handle {
        h.join()
            .map_err(|_| FlowError::Plan("pr-agent thread panicked".into()))??
    } else {
        None
    };
    if let Some(line) = advisory {
        writeln!(
            out,
            "task {task_id}: {line} (advisory — no event, no state change)"
        )?;
    }

    let mut escalate_roles = Vec::new();
    let mut raise: Option<RiskTier> = None;
    for end in ends {
        match end {
            RoleEnd::Interrupted(run_id) => {
                watch_append(
                    store,
                    task_id,
                    &TaskEvent::AgentRunInterrupted {
                        run_id: run_id.clone(),
                        reason: InterruptReason::ProcessExit { code: None },
                    },
                    &format!("interrupt:{run_id}"),
                    out,
                )?;
                writeln!(
                    out,
                    "task {task_id}: reviewer run {run_id} interrupted (not failed)"
                )?;
            }
            RoleEnd::Failed(run_id) => {
                // Bad verdict on an exited run: genuinely failed, retried
                // in place (12A §4/§5) — no verdict row, so the round stays
                // open and the next tick re-dispatches.
                watch_append(
                    store,
                    task_id,
                    &TaskEvent::AgentRunFailed {
                        run_id: run_id.clone(),
                        kind: FailureKind::Agent,
                    },
                    &format!("failed:{run_id}"),
                    out,
                )?;
                writeln!(
                    out,
                    "task {task_id}: reviewer run {run_id} failed (bad verdict)"
                )?;
            }
            RoleEnd::Refused {
                run_id,
                role,
                gate,
                reason,
            } => {
                // P2: the evidence gate refused the verdict (live, budget
                // available) — nothing binds (no finding rows, no verdict
                // row), so the round stays open and the next tick
                // re-dispatches the role with this message in its prompt.
                watch_append(
                    store,
                    task_id,
                    &TaskEvent::VerdictGateRefused {
                        run_id: run_id.clone(),
                        gate,
                        reason,
                        refused: true,
                    },
                    &format!("verdict_gate:{run_id}"),
                    out,
                )?;
                writeln!(
                    out,
                    "task {task_id}: reviewer {role} run {run_id} verdict refused by the \
                     evidence gate — nothing binds; the round re-runs with the refusal message"
                )?;
            }
            RoleEnd::Verdict {
                run_id,
                role,
                escalate,
                tier_raise,
                gate_refusal,
            } => {
                // P2: the gate fired without refusing (shadow, or the
                // refusal budget is spent) — record the firing for the P3
                // harvest; the verdict binds as usual.
                if let Some((gate, reason)) = gate_refusal {
                    watch_append(
                        store,
                        task_id,
                        &TaskEvent::VerdictGateRefused {
                            run_id: run_id.clone(),
                            gate,
                            reason,
                            refused: false,
                        },
                        &format!("verdict_gate:{run_id}"),
                        out,
                    )?;
                }
                writeln!(
                    out,
                    "task {task_id}: reviewer run {run_id} verdict recorded"
                )?;
                if escalate {
                    // The ROLE names an escalation trigger, not the run:
                    // re-dispatching an `escalate` reviewer must not mint a
                    // second row under a new attempt number.
                    escalate_roles.push(role);
                }
                if let Some(t) = tier_raise {
                    raise = Some(match raise {
                        Some(cur) if cur >= t => cur,
                        _ => t,
                    });
                }
            }
        }
    }

    // Tier raises only ever raise (8A §6: only a human lowers).
    if let Some(t) = raise {
        if t > tier {
            store.set_tier(task_id, t)?;
            writeln!(out, "task {task_id}: reviewer raised the tier to {t:?}")?;
        }
    }

    let whole = {
        let mut all = true;
        for (name, _) in &roles {
            if !role_verdict_recorded(store, task_id, sha, name)? {
                all = false;
            }
        }
        all
    };
    Ok(if whole {
        Dispatched::Complete { escalate_roles }
    } else {
        Dispatched::Incomplete
    })
}

/// One reviewer run, executed on its thread: launch, close the run row with
/// its accounting, parse the verdict, bind findings + verdict rows. Store
/// errors travel back through the join; nothing here touches the event log
/// (`tick` maps events — 12A §5's error mapping stays single-owner).
#[allow(clippy::too_many_arguments)]
fn reviewer_run(
    store: &Store,
    traces_dir: &std::path::Path,
    task_id: u64,
    name: &str,
    run_id: &str,
    launch: &OmpLaunch,
    prompt: &str,
    sha: &str,
    interrupt_detail: &str,
    failure_detail: &str,
    traces_redactions: Vec<(String, String)>,
    policy: gates::GatePolicy,
    touched: Vec<String>,
) -> Result<RoleEnd, StoreError> {
    let omp = OmpAdapter::new(DockerSandbox, traces_dir.to_path_buf(), traces_redactions);
    let result = match omp.run_role(launch, prompt, AGENT_TIMEOUT_SECS) {
        Ok(r) => r,
        // Launch died before any verdict: interrupted, not failed — the row
        // closes and the next tick re-dispatches the same role+sha+round.
        Err(_) => {
            store.finish_run(
                run_id,
                RunStatusName::Interrupted,
                Some(interrupt_detail),
                None,
                None,
                None,
            )?;
            return Ok(RoleEnd::Interrupted(run_id.to_string()));
        }
    };
    let tokens = result.usage.tokens as i64;
    let tool_calls = result.usage.tool_calls as i64;
    let trace = result.tool_trace_path.as_str();
    match result.status {
        RunStatus::Completed => {
            store.finish_run(
                run_id,
                RunStatusName::Completed,
                None,
                Some(trace),
                Some(tokens),
                Some(tool_calls),
            )?;
            match parse_reviewer(&result.output, name, sha) {
                Ok(verdict) => {
                    // P2 evidence gate (policy-gated): the verdict is
                    // cross-checked against the run trace (verification
                    // evidence for runtime claims) and the round's diff
                    // (test-only findings, blocking consistency) BEFORE it
                    // binds. A refusal — live, budget available — binds
                    // NOTHING: no finding rows, no verdict row; the round
                    // stays open and the next tick re-dispatches with the
                    // refusal message in the prompt. Shadow or spent
                    // budget: the firing rides back as `gate_refusal`
                    // (recorded `refused: false`) and the verdict binds.
                    let gate_refusal = if policy.enabled {
                        // An unreadable trace reads as "nothing executed"
                        // — the gate's honest answer for a stream that
                        // shows no verification (write_trace failure
                        // already failed the run; this is defensive).
                        let trace_text = std::fs::read_to_string(trace).unwrap_or_default();
                        gates::reviewer_evidence_gate(&verdict, &trace_text, &touched).err()
                    } else {
                        None
                    };
                    if let Some(r) = &gate_refusal {
                        let spent = gates::refusal_budget_spent(
                            &store.replay(task_id)?,
                            &format!("factory-task{task_id}-{name}-"),
                        );
                        if gates::gate_decision(&policy, spent).refused {
                            return Ok(RoleEnd::Refused {
                                run_id: run_id.to_string(),
                                role: name.to_string(),
                                gate: r.gate.to_string(),
                                reason: r.reason.clone(),
                            });
                        }
                    }
                    for f in reviewer_findings(&verdict, name, sha) {
                        // UNIQUE (task, head, file, line, class): three
                        // reviewers, one work item (8A §2).
                        store.insert_finding(task_id, run_id, &f)?;
                    }
                    let approved = verdict.status == "approve";
                    // UNIQUE run_id: replaying a crashed round re-records
                    // the verdict safely.
                    store.record_verdict(task_id, run_id, name, sha, approved)?;
                    let tier_raise = match verdict.tier_raise.as_deref() {
                        Some("tier2") => Some(RiskTier::Tier2),
                        Some("tier3") => Some(RiskTier::Tier3),
                        _ => None,
                    };
                    Ok(RoleEnd::Verdict {
                        run_id: run_id.to_string(),
                        role: name.to_string(),
                        escalate: verdict.status == "escalate",
                        tier_raise,
                        gate_refusal: gate_refusal.map(|r| (r.gate.to_string(), r.reason)),
                    })
                }
                Err(_) => {
                    // Exited 0 with an unusable verdict: genuinely failed
                    // (12A §4), row closes WITH its accounting.
                    store.finish_run(
                        run_id,
                        RunStatusName::Failed,
                        Some(failure_detail),
                        Some(trace),
                        Some(tokens),
                        Some(tool_calls),
                    )?;
                    Ok(RoleEnd::Failed(run_id.to_string()))
                }
            }
        }
        RunStatus::Failed => {
            store.finish_run(
                run_id,
                RunStatusName::Failed,
                Some(failure_detail),
                Some(trace),
                Some(tokens),
                Some(tool_calls),
            )?;
            Ok(RoleEnd::Failed(run_id.to_string()))
        }
        RunStatus::Interrupted => {
            store.finish_run(
                run_id,
                RunStatusName::Interrupted,
                Some(interrupt_detail),
                Some(trace),
                Some(tokens),
                Some(tool_calls),
            )?;
            Ok(RoleEnd::Interrupted(run_id.to_string()))
        }
    }
}

/// A4 spot-audit reviewer pass: ONE registry reviewer role against a
/// frozen (already-merged) sha, dispatched OUTSIDE the round machinery.
/// Same freeze (`prepare_worktree`), launch shape, prompt, run-row
/// bookkeeping and finding/verdict binding as a gating round (8A §1/§4)
/// — and the SAME writes, nothing more: `agent_runs`, `findings`,
/// `review_verdicts`, all bound to this task + this sha. The event log
/// and the task state are untouched, which is what makes the audit
/// informational: `merge_ready` reads verdict/findings rows bound to the
/// LIVE head of the task under review, and this pass writes only to the
/// audited (merged, terminal) row under the merged sha — it can never
/// flip any readiness predicate. `run_id` is the caller's
/// (`spot-audit-{task}-{sha7}-{role}`), so the audit's rows are
/// identifiable and never collide with a round's run ids. A reviewer
/// that ends without a verdict (launch died, unusable output) is an
/// infrastructure fault for the caller's treatment, not an anomaly.
/// Returns `(approved, recorded findings)`.
#[allow(clippy::too_many_arguments)]
pub fn spot_audit_pass(
    cfg: &RepoConfig,
    store: &Store,
    ssh_key: &std::path::Path,
    known_hosts: &std::path::Path,
    prompts_dir: &std::path::Path,
    traces_dir: &std::path::Path,
    llm_endpoint: Option<&str>,
    gh_credential: &str,
    task_id: u64,
    run_id: &str,
    role_name: &str,
    sha: &str,
) -> Result<(bool, usize), FlowError> {
    let role = AgentRole::from_name(role_name).ok_or_else(|| {
        FlowError::Plan(format!(
            "spot audit: reviewer {role_name:?} is not a known role"
        ))
    })?;
    let worktree = prepare_worktree(cfg, ssh_key, known_hosts, task_id, sha)?;
    let attempt = store.next_attempt(task_id, role_name)?;
    store.start_run(task_id, run_id, attempt, role_name)?;
    // Prompt context: the task's latest plan version. A merged row always
    // has one in production (the flow inserts it at `PlanGenerated`); a
    // row without one still gets a full diff-based audit — the empty-plan
    // fallback only drops the plan section from the prompt, never the
    // review itself.
    let plan = store.latest_plan_version(task_id)?.unwrap_or(PlanRow {
        id: 0,
        hash: hash_body(""),
        body: String::new(),
        tier: "Tier2".into(),
        scope_paths: vec![],
        protected_path_decls: vec![],
    });
    let tier = crate::flow::plan_tier(&plan);
    let criterion_evidence = criterion_evidence_block(store, task_id, sha, &plan.body)?;
    let (mut launch, prompt) = role_launch_and_prompt(
        cfg,
        prompts_dir,
        traces_dir,
        task_id,
        &worktree,
        role_name,
        role,
        attempt,
        &plan,
        sha,
        tier,
        &criterion_evidence,
        llm_endpoint,
        // The spot audit is advisory (rows under a terminal sha the gate
        // never binds): it rides the dark policy for BOTH teaching and
        // enforcement, so its prompt never carries a refusal contract it
        // does not enforce.
        gates::GatePolicy::dark(),
    )?;
    // Progressive tool disclosure (gap 7): stage the pinned overlay +
    // block for this spot-audit reviewer; catalog missing = None.
    launch.tool_disclosure = stage_tool_disclosure(prompts_dir, traces_dir, task_id);
    let interrupt_detail = serde_json::to_string(&InterruptReason::ProcessExit { code: None })?;
    let failure_detail = serde_json::to_string(&FailureKind::Agent)?;
    // Trace-redaction inventory: the repo's declared secret NAMES against
    // this process's env, plus the daemon's GitHub credential — the same
    // inventory the claim walk hands its drives (11A §6).
    let redactions: Vec<(String, String)> = cfg
        .secrets
        .iter()
        .map(|name| (name.clone(), std::env::var(name).unwrap_or_default()))
        .chain(std::iter::once((
            "GITHUB_TOKEN".to_string(),
            gh_credential.to_string(),
        )))
        .collect();
    match reviewer_run(
        store,
        traces_dir,
        task_id,
        role_name,
        run_id,
        &launch,
        &prompt,
        sha,
        &interrupt_detail,
        &failure_detail,
        redactions,
        // P2: the spot audit is ADVISORY — it writes rows under a merged
        // (terminal) sha that no readiness predicate can read, so the
        // evidence gate never evaluates here: a refused audit verdict
        // would bind nothing anyway, and the audit's job is the record.
        gates::GatePolicy::dark(),
        Vec::new(),
    )? {
        RoleEnd::Verdict { .. } => {
            // The verdict row reviewer_run just wrote is the answer; the
            // finding count is this reviewer's rows on the audited sha.
            let approved = store.reviewers_approved(task_id, sha, &[role_name.to_string()])?;
            let n = store
                .findings_for(task_id, sha)?
                .into_iter()
                .filter(|f| f.reviewer == role_name)
                .count();
            Ok((approved, n))
        }
        RoleEnd::Interrupted(_) | RoleEnd::Failed(_) | RoleEnd::Refused { .. } => {
            Err(FlowError::Plan(format!(
                "spot audit {run_id}: reviewer {role_name} ended without a verdict"
            )))
        }
    }
}

/// Reviewer launch: the worktree READ-ONLY at `/work` (reviewers inspect,
/// change nothing), the primary checkout mounted read-only AT ITS HOST PATH
/// — the same gitdir-identity invariant as `implementer_launch`'s comment
/// records (live run 11: without it the agent invents a private store) —
/// the review guide read-only at `/review-guide`, GitHub egress + the one
/// `RuntimeLlm` destination (the daemon-config model endpoint, 11A §2/§3:
/// every networked omp launch needs it, and it is config, never
/// agent-chosen), NO credential of any kind (2026-12-11 audit),
/// and NO cache volumes (nothing compiles).
fn reviewer_launch(
    cfg: &RepoConfig,
    traces_dir: &std::path::Path,
    task_id: u64,
    worktree: &std::path::Path,
    role_name: &str,
    attempt: u64,
    llm_endpoint: Option<&str>,
) -> Result<OmpLaunch, FlowError> {
    let mut mounts = agent_mounts(traces_dir, task_id)?;
    // Shared helpers, not re-inlined literals (M4-review nit 23): the
    // status preview of this identity builds the exact same mounts from
    // the exact same functions.
    mounts.extend(checkout_store_mounts(cfg, task_id, false));
    mounts.push(review_guide_mount());
    Ok(OmpLaunch {
        runner_image: cfg.runner_image.clone(),
        worktree: worktree.to_path_buf(),
        worktree_readonly: true,
        mounts,
        env_assignments: agent_env(cfg.cargo),
        cache_volumes: Vec::new(),
        network: NetworkPolicy::GithubOnly,
        // The firewall baseline already carries GitHub; the one declared
        // extra is the daemon's model endpoint (11A §2: exactly one
        // `runtime_llm` host). `None` endpoint = unset knob = baseline
        // only, which fails the launch loudly at the model call, never
        // silently opens a hole. Same builder the flow uses everywhere
        // (M4-review nit 23), never a re-inlined EgressDest.
        egress: llm_egress(llm_endpoint)
            .into_iter()
            .chain(allowlisted_egress(cfg))
            .collect(),
        // No credential crosses into a reviewer container: read-only
        // identity, and no role carries one any more (11A §5).
        container_name: format!("factory-task{task_id}-{role_name}-{attempt}"),
        // Set by the launch call sites (gap 7): `dispatch_round` and the
        // spot audit stage the disclosure block + overlay; None = baseline.
        tool_disclosure: None,
        // Gap P1.1: the registry chain for THIS reviewer role (the wire
        // name from the `reviewers` list); empty vec = host default.
        models: cfg.model_chain_for_role(role_name),
    })
}

/// Role prompt + the orchestrator-owned constraint block: frozen sha,
/// base branch, diff instruction, plan body/hash + acceptance criteria,
/// tier, and the review-guide mount (contract §7 step 4). Constraints are
/// handed over; authority never is. `criterion_evidence` is the 8A §3
/// criterion-evidence block for this exact SHA (empty when the plan
/// declares no bound checks — the prompt then stays byte-identical to the
/// pre-feature shape).
#[allow(clippy::too_many_arguments)]
fn reviewer_prompt(
    cfg: &RepoConfig,
    prompts_dir: &std::path::Path,
    role: AgentRole,
    plan: &PlanRow,
    sha: &str,
    tier: RiskTier,
    criterion_evidence: &str,
    gate_policy: gates::GatePolicy,
) -> Result<String, FlowError> {
    let base = read_prompt_file(prompts_dir, role.prompt_file())?;
    let mut s = String::from("\n\n## Round constraints (orchestrator-owned)\n");
    s.push_str(&format!(
        "- frozen head SHA: `{sha}` — `/work` is checked out at exactly this commit.\n"
    ));
    s.push_str(&format!(
        "- judge `git diff {}...{sha}` plus full-file reads of every touched file.\n",
        cfg.base_branch
    ));
    s.push_str(&format!(
        "- the verdict MUST echo `head_sha` = `{sha}`; a verdict citing anything else is discarded (8A §1.4).\n"
    ));
    s.push_str("- `/work` is READ-ONLY: review changes nothing, commits nothing.\n");
    s.push_str("- the review guide is mounted read-only at `/review-guide`; apply its README path map and name the docs applied, or write `no area doc matched` in the summary.\n");
    s.push_str(&format!("- tier: `{tier:?}`.\n"));
    s.push_str(&format!(
        "\n## Approved plan (hash `{}`)\n\n{}\n",
        plan.hash, plan.body
    ));
    let criteria = parse_acceptance_criteria(&plan.body);
    if !criteria.is_empty() {
        s.push_str("\n## Acceptance criteria\n\n");
        for c in &criteria {
            s.push_str(&format!("- {c}\n"));
        }
    }
    // Criterion evidence record (8A §3): recorded results for this exact
    // SHA, beside the criteria they verify. Empty block ⇒ nothing
    // appended ⇒ the prompt is byte-identical to the pre-feature shape.
    if !criterion_evidence.is_empty() {
        s.push_str("\n## Criterion checks (orchestrator-executed evidence)\n");
        s.push_str(criterion_evidence);
    }
    // P2: the verdict evidence gates are part of the round contract — but
    // taught ONLY when they are enabled. A dark repo's prompt stays
    // byte-identical to the pre-P2 shape: telling a reviewer about a
    // refusal that never comes invites self-censorship, and prompt-induced
    // drift is exactly what P2 measures, never injects. Shadow teaches the
    // contract (firings are recorded); the orchestrator enforces it
    // mechanically (the `gates` module).
    if gate_policy.enabled {
        s.push_str(gates::REVIEWER_GATE_RULES);
    }
    Ok(format!("{base}{s}"))
}

/// User-testing validator launch (P1.3): reviewer-like — frozen-head
/// READ-ONLY worktree, the checkout identity mounts for `rev-parse`/`diff`
/// sanity, zero credential of any kind (the app runs with zero secrets,
/// 2026-12-11 audit: a start that fails on missing credentials is the
/// honest-block path, never a reason to smuggle a token in) — but
/// BUILD-CAPABLE: the cargo cache volumes ride (builds write only to the
/// target volume; `agent_env` pins `CARGO_TARGET_DIR=/tmp/omp-target` for
/// cargo repos) and the FULL registry egress rides (its fetches are the
/// implementer's fetches, not the reviewers' read-only ones). NO
/// review-guide mount: the black-box role has no guide to consult — the
/// guide is a code-doc map, not an operating manual. Single-source helpers
/// (M4-review nit 23): the exact functions the implementer launch rides.
fn user_tester_launch(
    cfg: &RepoConfig,
    traces_dir: &std::path::Path,
    task_id: u64,
    worktree: &std::path::Path,
    role_name: &str,
    attempt: u64,
    llm_endpoint: Option<&str>,
) -> Result<OmpLaunch, FlowError> {
    let mut mounts = agent_mounts(traces_dir, task_id)?;
    mounts.extend(checkout_store_mounts(cfg, task_id, false));
    Ok(OmpLaunch {
        runner_image: cfg.runner_image.clone(),
        worktree: worktree.to_path_buf(),
        worktree_readonly: true,
        mounts,
        env_assignments: agent_env(cfg.cargo),
        cache_volumes: cargo_caches(cfg, true),
        network: NetworkPolicy::GithubOnly,
        // The one declared extra is the daemon's model endpoint (11A §2),
        // same builder every networked launch rides; loopback app traffic
        // needs no egress at all.
        egress: llm_egress(llm_endpoint)
            .into_iter()
            .chain(registry_egress(cfg))
            .collect(),
        container_name: format!("factory-task{task_id}-{role_name}-{attempt}"),
        // Gap 7 disclosure stays off for the black-box role: no
        // user-test dispatch stages a block (None = baseline).
        tool_disclosure: None,
        // #48: registry model chain for this role (empty = host default).
        models: cfg.model_chain_for_role(role_name),
    })
}

/// User-testing validator prompt + the orchestrator-owned constraint block:
/// frozen sha, read-only worktree + build-target note, echo requirement,
/// tier, plan body + acceptance criteria. Deliberately NOT the diff-review
/// and review-guide lines `reviewer_prompt` adds: the black-box role has
/// neither a diff to review nor a guide to consult — its constraint block
/// is the round's plan, and nothing else.
fn user_tester_prompt(
    prompts_dir: &std::path::Path,
    role: AgentRole,
    plan: &PlanRow,
    sha: &str,
    tier: RiskTier,
    gate_policy: gates::GatePolicy,
) -> Result<String, FlowError> {
    let base = read_prompt_file(prompts_dir, role.prompt_file())?;
    let mut s = String::from("\n\n## Round constraints (orchestrator-owned)\n");
    s.push_str(&format!(
        "- frozen head SHA: `{sha}` — `/work` is checked out at exactly this commit.\n"
    ));
    s.push_str(&format!(
        "- the verdict MUST echo `head_sha` = `{sha}`; a verdict citing anything else is discarded (8A §1.4).\n"
    ));
    s.push_str("- `/work` is READ-ONLY: build artifacts land only in `CARGO_TARGET_DIR` (for cargo repos, `/tmp/omp-target`); the worktree stays untouched.\n");
    s.push_str(&format!("- tier: `{tier:?}`.\n"));
    s.push_str(&format!(
        "\n## Approved plan (hash `{}`)\n\n{}\n",
        plan.hash, plan.body
    ));
    let criteria = parse_acceptance_criteria(&plan.body);
    if !criteria.is_empty() {
        s.push_str("\n## Acceptance criteria\n\n");
        for c in &criteria {
            s.push_str(&format!("- {c}\n"));
        }
    }
    // P2: the same verdict evidence-gate contract as the code reviewers —
    // taught ONLY when the gates are enabled (a dark repo's prompt stays
    // byte-identical to the pre-P2 shape).
    if gate_policy.enabled {
        s.push_str(gates::REVIEWER_GATE_RULES);
    }
    Ok(format!("{base}{s}"))
}

/// Role → (launch, prompt) — the ONE branch point both the round dispatch
/// (`dispatch_round`) and the spot-audit walk (`spot_audit_pass`) route
/// every registry reviewer through, so the spot audit can never hand the
/// user tester a code-reviewer-shaped container (or vice versa).
/// `UserTester` gets the build-capable launch + black-box prompt; every
/// other role keeps today's `reviewer_launch`/`reviewer_prompt` pair
/// byte-for-byte.
#[allow(clippy::too_many_arguments)]
fn role_launch_and_prompt(
    cfg: &RepoConfig,
    prompts_dir: &std::path::Path,
    traces_dir: &std::path::Path,
    task_id: u64,
    worktree: &std::path::Path,
    role_name: &str,
    role: AgentRole,
    attempt: u64,
    plan: &PlanRow,
    sha: &str,
    tier: RiskTier,
    criterion_evidence: &str,
    llm_endpoint: Option<&str>,
    gate_policy: gates::GatePolicy,
) -> Result<(OmpLaunch, String), FlowError> {
    match role {
        AgentRole::UserTester => {
            let launch = user_tester_launch(
                cfg,
                traces_dir,
                task_id,
                worktree,
                role_name,
                attempt,
                llm_endpoint,
            )?;
            let prompt = user_tester_prompt(prompts_dir, role, plan, sha, tier, gate_policy)?;
            Ok((launch, prompt))
        }
        _ => {
            let launch = reviewer_launch(
                cfg,
                traces_dir,
                task_id,
                worktree,
                role_name,
                attempt,
                llm_endpoint,
            )?;
            let prompt = reviewer_prompt(
                cfg,
                prompts_dir,
                role,
                plan,
                sha,
                tier,
                criterion_evidence,
                gate_policy,
            )?;
            Ok((launch, prompt))
        }
    }
}

/// Consolidation (contract §7 step 5): dedupe + route, the round-closing
/// event FIRST, then the security gate, the human-question park, the
/// escalation packet, and the findings digest comment. `Escalated` is
/// appended only from states whose `apply` arm accepts it.
#[allow(clippy::too_many_arguments)]
fn consolidate_round(
    cfg: &RepoConfig,
    store: &Store,
    gh: &mut GitHub,
    task_id: u64,
    pr_number: u64,
    sha: &str,
    worktree: &std::path::Path,
    escalate_roles: &[String],
    out: &mut dyn Write,
) -> Result<(), FlowError> {
    let findings = store.findings_for(task_id, sha)?;
    let cons = consolidate(&findings);
    let fresh = watch_append(
        store,
        task_id,
        &TaskEvent::FindingsConsolidated {
            head_sha: sha.to_string(),
            blocking: cons.blocking,
        },
        &format!("m3:consolidated:{task_id}:{sha}"),
        out,
    )?;

    // Deterministic security triggers (8A §5 enforced subset): added diff
    // lines, protected-path touches, auth-class path segments — plus every
    // blocking/security finding and every `escalate`-status reviewer (rows
    // dedup on (task, head, trigger), so re-polls never spam the gate).
    let diff =
        factory_git::git_workdir(worktree, &["diff", &format!("{}...{sha}", cfg.base_branch)])
            .unwrap_or_default();
    let touched = factory_git::touched_paths(worktree, &cfg.base_branch).unwrap_or_default();
    let mut triggers: Vec<String> = security_triggers(&diff, &touched, &cfg.protected_paths)
        .iter()
        .map(trigger_key)
        .collect();
    for f in findings
        .iter()
        .filter(|f| matches!(f.severity, Severity::Blocking | Severity::Security))
    {
        triggers.push(format!("finding:{}:{}", f.file, f.line));
    }
    for run_id in escalate_roles {
        triggers.push(format!("escalate:{run_id}"));
    }
    let mut raised = 0usize;
    for t in &triggers {
        // `findings_for` does not expose row ids; the trigger string names
        // the finding site, the gate itself needs no pointer.
        if store.raise_security_escalation(task_id, sha, t, None)? {
            raised += 1;
        }
    }
    if raised > 0 {
        // One aggregated Discord packet per scan, after the whole trigger
        // loop: a 9-trigger scan must not post 9 messages (14A v2.1).
        store.notify_security_scan(task_id, sha)?;
        writeln!(
            out,
            "task {task_id}: {raised} security escalation(s) raised at {sha}"
        )?;
    }

    let mut escalated_reason: Option<EscalationReason> = None;
    let state = store.project(task_id)?.state;
    let securable = store.pending_security_escalations(task_id)? > 0
        && matches!(state, TaskState::Implementing | TaskState::ChecksAndReview);
    if securable
        && watch_append(
            store,
            task_id,
            &TaskEvent::Escalated {
                reason: EscalationReason::SecurityFinding,
            },
            &format!("m3:sec:{task_id}:{sha}"),
            out,
        )?
    {
        escalated_reason = Some(EscalationReason::SecurityFinding);
    }

    // HumanQuestion findings park the task for the human (8A §2) — from
    // states whose `apply` arm accepts `AskPending`; from `AwaitingMerge`
    // the questions ride the findings comment below (no arm there).
    if let Some(q) = cons.questions.first() {
        let state = store.project(task_id)?.state;
        if matches!(
            state,
            TaskState::Implementing | TaskState::ChecksAndReview | TaskState::PrOpen
        ) {
            watch_append(
                store,
                task_id,
                &TaskEvent::AskPending {
                    run_id: format!("factory-task{task_id}-{}", q.reviewer),
                },
                &format!("m3:ask:{task_id}:{sha}"),
                out,
            )?;
        }
    }

    // Escalation packet (12A §10 + §7): written whenever THIS drive appended
    // an `Escalated`; posted at most once per escalation row (marker column).
    if let Some(reason) = escalated_reason {
        let failing: Vec<String> = std::iter::once(format!(
            "security escalations pending for head `{sha}`: {}",
            triggers.join(", ")
        ))
        .collect();
        let events = store.replay(task_id)?;
        let packet = escalation_summary(reason, &failing, &events);
        store.write_escalation(task_id, "security_finding", &packet)?;
        let latest = store.latest_escalation_id(task_id)?;
        if latest.is_some() && latest != store.escalation_commented_id(task_id)? {
            gh.post_comment(&cfg.github.owner, &cfg.github.repo, pr_number, &packet)?;
            if let Some(id) = latest {
                store.set_escalation_commented(task_id, id)?;
            }
            writeln!(
                out,
                "task {task_id}: escalation packet posted on PR #{pr_number}"
            )?;
        }
    }

    // Findings digest comment: only on the FRESH consolidation append, so
    // each (task, sha) round posts exactly once (the event append dedupes).
    if fresh && !cons.unique.is_empty() {
        let mut body = format!(
            "## Review round at `{sha}`\n\n{} finding(s), {} blocking:\n\n",
            cons.unique.len(),
            cons.blocking
        );
        for f in &cons.unique {
            body.push_str(&finding_line(f));
        }
        if !cons.questions.is_empty() {
            body.push_str(
                "\nQuestions for the human (`factory status` parks this task until answered):\n\n",
            );
            for q in &cons.questions {
                body.push_str(&finding_line(q));
            }
        }
        gh.post_comment(&cfg.github.owner, &cfg.github.repo, pr_number, &body)?;
        writeln!(
            out,
            "task {task_id}: findings digest posted on PR #{pr_number}"
        )?;
    }
    Ok(())
}

/// Merge-ready presentation (contract §7 step 6): one construction point
/// (`factory_verify::readiness`) over store queries, the comment posted at
/// most once per head via the `ready_posted_sha` marker.
#[allow(clippy::too_many_arguments)]
fn present_ready(
    cfg: &RepoConfig,
    store: &Store,
    gh: &mut GitHub,
    task_id: u64,
    pr_number: u64,
    sha: &str,
    ci_green: bool,
    tier: RiskTier,
    out: &mut dyn Write,
) -> Result<(), FlowError> {
    if store.project(task_id)?.state != TaskState::AwaitingMerge {
        return Ok(());
    }
    // The required-reviewer set is TIER-AWARE (8A §6): Tier 1 = one agent
    // reviewer, Tier 2/3 = all registry reviewers. Gating `merge_ready` on
    // the full `cfg.reviewers` for a Tier 1 head would demand a security
    // verdict that was never dispatched (a docs/style head runs correctness
    // only), so the head could never present — and the readiness predicate
    // would disagree with the state machine, which already advanced to
    // `AwaitingMerge` on blocking==0. Same `required_roles` the round
    // dispatched against.
    let required: Vec<String> = required_roles(cfg, tier, out)?
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    let r = readiness(
        sha.to_string(),
        // Same binding rule as the drives: past `AwaitingPlanApproval`
        // means the latest plan row carries the approval for this head.
        true,
        ci_green,
        store.reviewers_approved(task_id, sha, &required)?,
        store.open_blocking_count(task_id, sha)?,
        store.pending_security_escalations(task_id)?,
    );
    if !r.ready() {
        // The failing field names are the CLI's job (`factory status`
        // prints the same predicate via `readiness`, contract §8).
        return Ok(());
    }
    if store.ready_posted_sha(task_id)?.as_deref() == Some(sha) {
        return Ok(()); // marker: posted for this head already
    }
    let body = format!(
        "merge-ready: head `{sha}` — CI green ({}), reviewers approved ({}), no open blocking findings, no pending security escalations. Awaiting human merge.",
        cfg.required_checks.join(", "),
        required.join(", "),
    );
    gh.post_comment(&cfg.github.owner, &cfg.github.repo, pr_number, &body)?;
    store.set_ready_posted(task_id, sha)?;
    writeln!(out, "task {task_id}: merge-ready comment posted for {sha}")?;
    Ok(())
}

/// Stable dedup key for a security trigger (the `security_escalations`
/// UNIQUE constraint makes re-polls no-ops).
fn trigger_key(t: &SecurityTrigger) -> String {
    match t {
        SecurityTrigger::SecretInDiff(m) => format!("secret_in_diff:{m}"),
        SecurityTrigger::ProtectedPath(p) => format!("protected_path:{p}"),
        SecurityTrigger::AuthCryptoPath(p) => format!("auth_crypto_path:{p}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts(ci: CiFacts, round: RoundFacts) -> WatchFacts {
        WatchFacts {
            head_known: true,
            plan_approved: true,
            ci,
            round,
            escalation_pending: false,
        }
    }

    #[test]
    fn no_head_or_no_approval_or_pending_escalation_parks_the_watch() {
        // Gate matrix: nothing burns a reviewer behind any of these.
        let mut f = facts(CiFacts::Green, RoundFacts::None);
        f.head_known = false;
        assert_eq!(
            plan_review_step(TaskState::ChecksAndReview, &f),
            ReviewStep::Done
        );
        let mut f = facts(CiFacts::Green, RoundFacts::None);
        f.plan_approved = false;
        assert_eq!(
            plan_review_step(TaskState::ChecksAndReview, &f),
            ReviewStep::Done
        );
        let mut f = facts(CiFacts::Green, RoundFacts::None);
        f.escalation_pending = true;
        assert_eq!(
            plan_review_step(TaskState::ChecksAndReview, &f),
            ReviewStep::Done
        );
        // The gate holds whatever else is ready: even a closed round waits
        // for the human while an escalation is unacked.
        let mut f = facts(CiFacts::Green, RoundFacts::ClosedForHead);
        f.escalation_pending = true;
        assert_eq!(
            plan_review_step(TaskState::ChecksAndReview, &f),
            ReviewStep::Done
        );
    }

    #[test]
    fn pr_open_polls_whether_or_not_checks_were_observed() {
        // `PrOpen` WITHOUT observed checks: pending-until-seen (8A §3 —
        // a check that never started is not green).
        assert_eq!(
            plan_review_step(
                TaskState::PrOpen,
                &facts(CiFacts::Unknown, RoundFacts::None)
            ),
            ReviewStep::PollCi
        );
        // `PrOpen` WITH observed checks (still queued): poll again; the
        // driver's `CiStarted` append (its own step, keyed per sha) is what
        // moves the state to `ChecksAndReview`.
        assert_eq!(
            plan_review_step(
                TaskState::PrOpen,
                &facts(CiFacts::Pending, RoundFacts::None)
            ),
            ReviewStep::PollCi
        );
        // `PrOpen` with green CI: same — `CiStarted` first, then the round
        // opens from `ChecksAndReview` on the next facts.
        assert_eq!(
            plan_review_step(TaskState::PrOpen, &facts(CiFacts::Green, RoundFacts::None)),
            ReviewStep::PollCi
        );
    }

    #[test]
    fn pending_ci_polls_red_ci_delegates_to_the_fix_batch() {
        assert_eq!(
            plan_review_step(
                TaskState::ChecksAndReview,
                &facts(CiFacts::Pending, RoundFacts::None)
            ),
            ReviewStep::PollCi
        );
        assert_eq!(
            plan_review_step(
                TaskState::ChecksAndReview,
                &facts(
                    CiFacts::Red {
                        failed: vec!["fmt + clippy + test".into()]
                    },
                    RoundFacts::None,
                )
            ),
            ReviewStep::FixCi {
                failed: vec!["fmt + clippy + test".into()]
            }
        );
        // Red outrounds an open review too: CI first, findings second.
        assert_eq!(
            plan_review_step(
                TaskState::ChecksAndReview,
                &facts(
                    CiFacts::Red {
                        failed: vec!["a".into()]
                    },
                    RoundFacts::Open
                )
            ),
            ReviewStep::FixCi {
                failed: vec!["a".into()]
            }
        );
        // Red even straight from `PrOpen` (a human pushed, CI reddened).
        assert_eq!(
            plan_review_step(
                TaskState::PrOpen,
                &facts(
                    CiFacts::Red {
                        failed: vec!["x".into()]
                    },
                    RoundFacts::None
                )
            ),
            ReviewStep::FixCi {
                failed: vec!["x".into()]
            }
        );
    }

    #[test]
    fn green_ci_opens_awaits_and_closes_the_round_in_order() {
        // The review matrix over the frozen head, exactly the contract's
        // three example cells.
        assert_eq!(
            plan_review_step(
                TaskState::ChecksAndReview,
                &facts(CiFacts::Green, RoundFacts::None)
            ),
            ReviewStep::StartRound
        );
        assert_eq!(
            plan_review_step(
                TaskState::ChecksAndReview,
                &facts(CiFacts::Green, RoundFacts::Open)
            ),
            ReviewStep::AwaitVerdicts
        );
        assert_eq!(
            plan_review_step(
                TaskState::ChecksAndReview,
                &facts(CiFacts::Green, RoundFacts::ClosedForHead)
            ),
            ReviewStep::Consolidate
        );
    }

    #[test]
    fn the_pure_core_never_returns_the_driver_substep() {
        // `DispatchReviewers` is what the IO driver EXECUTES inside
        // `StartRound`/`AwaitVerdicts` (roles from the registry, tier, and
        // run rows); the facts-only core never hands it back.
        for state in [TaskState::PrOpen, TaskState::ChecksAndReview] {
            for ci in [
                CiFacts::Unknown,
                CiFacts::Pending,
                CiFacts::Green,
                CiFacts::Red { failed: vec![] },
            ] {
                for round in [
                    RoundFacts::None,
                    RoundFacts::Open,
                    RoundFacts::ClosedForHead,
                ] {
                    let step = plan_review_step(state, &facts(ci.clone(), round));
                    assert!(
                        !matches!(step, ReviewStep::DispatchReviewers { .. }),
                        "{state:?} {ci:?} {round:?} -> {step:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_merged_pr_closes_the_row_from_every_state_with_a_pr() {
        use factory_core::state::{apply, Task};
        // The stale-row closeout must be legal end-to-end and land on
        // `Merged` from every non-terminal PR state: this is the property
        // that lets a `PrOpen`/`ChecksAndReview` row whose PR got merged
        // (human merge) close via the merge observer instead of parking —
        // and why the watcher must NOT run the budget-gated review dispatch
        // first (a done task is never budget-escalated). Regression: merged
        // PRs #17/#18 got BudgetExhausted→Escalated when `drive_review_cycle`
        // ran before `observe_merge`.
        let sha = "a".repeat(40);
        for target in [
            TaskState::Approved,
            TaskState::Implementing,
            TaskState::PrOpen,
            TaskState::ChecksAndReview,
            TaskState::AwaitingMerge,
        ] {
            // Walk a fresh task up to `target` through the canonical path.
            let walk = [
                TaskEvent::PlanningStarted {
                    run_id: "r1".into(),
                },
                TaskEvent::PlanGenerated {
                    plan_version_id: 1,
                    hash: "h".into(),
                    tier: RiskTier::Tier1,
                },
                TaskEvent::PlanApproved {
                    plan_version_id: 1,
                    actor: "human".into(),
                },
                TaskEvent::WorktreeCreated { path: "/w".into() },
                TaskEvent::ImplementationStarted {
                    run_id: "r2".into(),
                },
                TaskEvent::PrCreated {
                    pr_number: 1,
                    head_sha: sha.clone(),
                },
                TaskEvent::ReviewStarted {
                    head_sha: sha.clone(),
                },
                TaskEvent::FindingsConsolidated {
                    head_sha: sha.clone(),
                    blocking: 0,
                },
            ];
            let stop = match target {
                TaskState::Approved => 3,
                TaskState::Implementing => 5,
                TaskState::PrOpen => 6,
                TaskState::ChecksAndReview => 7,
                _ => 8,
            };
            let mut t = Task::default();
            for ev in &walk[..stop] {
                t = apply(&t, ev).unwrap_or_else(|e| panic!("walk to {target:?}: {ev:?} -> {e}"));
            }
            assert_eq!(t.state, target, "walk landed in {:?}", t.state);
            // Both bridge choices: the closeout must land whether the
            // replay already carries the real `PrCreated` (issue #31's
            // stranding shape — the bridge is then a `PrUpdated`) or not
            // (the crash window — the synthetic `PrCreated`). A pure fold
            // has no keys to dedup against, so both are legal walks.
            for pr_created_seen in [false, true] {
                let mut closed = t.clone();
                for (ev, _key) in merged_closeout(target, 1, 1, &sha, pr_created_seen) {
                    closed = apply(&closed, &ev).unwrap_or_else(|e| {
                        panic!(
                            "{target:?} closeout (pr_created_seen={pr_created_seen}): {ev:?} -> {e}"
                        )
                    });
                }
                assert_eq!(
                    closed.state,
                    TaskState::Merged,
                    "{target:?} must close to Merged (pr_created_seen={pr_created_seen})"
                );
            }
        }
    }

    #[test]
    fn merged_closeout_records_the_real_pr_number_in_the_row() {
        // Finding 7, driven through `Store::record` — the walk-above test
        // walks `apply()` only and cannot see the `tasks.pr_number` column
        // write that `record_in` runs on every `PrCreated`. Task 9's merged
        // row recorded PR #0 because the synthetic event carried 0 under a
        // key the real event never used. The closeout now threads the
        // observed number and lives under the canonical `pr:{id}:{number}`
        // key: the row a human merged at #25 records #25.
        let path = std::env::temp_dir().join(format!(
            "factory-review-closeout-{}-{}.sqlite3",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_file(&path);
        let store = Store::open(&path).expect("open");
        let id = store.create_task("closeout", "r").expect("create");
        let sha = "a".repeat(40);
        // Walk exactly the live task-9 shape: `Implementing`, PR never
        // recorded (crash between the push and the watch).
        store
            .record(
                id,
                &TaskEvent::PlanningStarted {
                    run_id: "r1".into(),
                },
                "planning:1",
            )
            .expect("planning");
        store
            .record(
                id,
                &TaskEvent::PlanGenerated {
                    plan_version_id: 1,
                    hash: "h".into(),
                    tier: RiskTier::Tier2,
                },
                "plan_generated:1:1",
            )
            .expect("plan");
        store
            .record(
                id,
                &TaskEvent::PlanApproved {
                    plan_version_id: 1,
                    actor: "human".into(),
                },
                "plan_approved:1:1",
            )
            .expect("approve");
        store
            .record(
                id,
                &TaskEvent::ImplementationStarted {
                    run_id: "factory-task1-implementer-1".into(),
                },
                "impl:factory-task1-implementer-1",
            )
            .expect("impl");
        assert_eq!(
            store.project(id).expect("project").state,
            TaskState::Implementing
        );
        // The observer's stale-row closeout with the REAL number (pr.number
        // is what observe_merge holds).
        let seq = merged_closeout(TaskState::Implementing, id, 25, &sha, false);
        assert!(matches!(
            seq[0].0,
            TaskEvent::PrCreated { pr_number: 25, .. }
        ));
        assert_eq!(seq[0].1, "pr:1:25", "canonical key shared with the flow");
        for (ev, key) in &seq {
            store.record(id, ev, key).expect("closeout append");
        }
        assert_eq!(store.project(id).expect("project").state, TaskState::Merged);
        // The COLUMN — the exact fact task 9 got wrong (latest_head reads
        // tasks.pr_number, not the event log).
        let (pr_number, head) = store.latest_head(id).expect("read").expect("head present");
        assert_eq!(pr_number, 25, "the merged row records the real PR number");
        assert_eq!(head, sha);
        // Replay idempotence: the same closeout re-appends nothing.
        for (ev, key) in &seq {
            assert!(
                !store.record(id, ev, key).expect("replay"),
                "{ev:?} must dedup under {key}"
            );
        }
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    // ---- factory merge guard (round-2 item 1) ----

    fn rec(seq: i64, key: &str, event: TaskEvent) -> Recorded {
        Recorded {
            seq,
            task_id: 1,
            dedup_key: key.to_string(),
            at: chrono::Utc::now(),
            event,
        }
    }

    #[test]
    fn merge_guard_phase_reads_replay_exactly() {
        let g = |n: u64| format!("m3:factory_merge_guard:1:{n}");
        let esc = || TaskEvent::Escalated {
            reason: EscalationReason::FactoryMergeGuard,
        };
        assert_eq!(merge_guard_phase(&[], 1, 9), GuardPhase::Fresh);
        // a guard key for a DIFFERENT pr does not park this merge
        assert_eq!(
            merge_guard_phase(&[rec(1, &g(8), esc())], 1, 9),
            GuardPhase::Fresh
        );
        let parked = vec![rec(1, &g(9), esc())];
        assert_eq!(merge_guard_phase(&parked, 1, 9), GuardPhase::Parked);
        // resume BEFORE the guard (an older, unrelated escalation resumed)
        // is not this merge's owner decision
        let before = vec![
            rec(1, "resume:1", TaskEvent::EscalationResume),
            rec(2, &g(9), esc()),
        ];
        assert_eq!(merge_guard_phase(&before, 1, 9), GuardPhase::Parked);
        // resume AFTER the guard is exactly the apply signal
        let after = vec![
            rec(1, &g(9), esc()),
            rec(2, "resume:1", TaskEvent::EscalationResume),
        ];
        assert_eq!(merge_guard_phase(&after, 1, 9), GuardPhase::Resumed);
        // abandon is NOT a resume: still waiting on the human
        let abandoned = vec![
            rec(1, &g(9), esc()),
            rec(2, "ab:1", TaskEvent::EscalationAbandon),
        ];
        assert_eq!(merge_guard_phase(&abandoned, 1, 9), GuardPhase::Parked);
        let confirm = |seq, key| {
            rec(
                seq,
                key,
                TaskEvent::PrMergedConfirmed {
                    actor: "human".into(),
                },
            )
        };
        // The marker is the skipped-state apply signal when no guard key
        // exists; after a park it is the owner decision for this merge.
        assert_eq!(
            merge_guard_phase(&[confirm(1, "confirm:1")], 1, 9),
            GuardPhase::Resumed
        );
        let after_confirm = vec![rec(1, &g(9), esc()), confirm(2, "confirm:2")];
        assert_eq!(merge_guard_phase(&after_confirm, 1, 9), GuardPhase::Resumed);
        // A marker before the guard key is not a later owner decision.
        let before_confirm = vec![confirm(1, "confirm:1"), rec(2, &g(9), esc())];
        assert_eq!(merge_guard_phase(&before_confirm, 1, 9), GuardPhase::Parked);
    }

    #[test]
    fn guard_park_resume_closeout_through_the_store() {
        // The full owner cycle, end-to-end through `Store::record` and the
        // phase predicate (round-2 item 1's four pinned behaviors):
        // park legal from `AwaitingMerge`, packet gate = the append's bool,
        // resume returns the row AND flips the phase to apply, the
        // closeout then lands `Merged` with the real PR number; abandon
        // leaves the row and never applies.
        let mk = |tag: &str| {
            let path = std::env::temp_dir().join(format!(
                "factory-review-guard-{}-{}.sqlite3",
                std::process::id(),
                tag
            ));
            let _ = std::fs::remove_file(&path);
            (Store::open(&path).expect("open"), path)
        };
        let clean = |path: &std::path::Path| {
            for suffix in ["", "-wal", "-shm"] {
                let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
            }
        };
        let walk_to_awaiting = |store: &Store, id: u64| {
            let sha = "d".repeat(40);
            let evs: Vec<(TaskEvent, String)> = vec![
                (
                    TaskEvent::PlanningStarted {
                        run_id: "r1".into(),
                    },
                    "planning:1".into(),
                ),
                (
                    TaskEvent::PlanGenerated {
                        plan_version_id: 1,
                        hash: "h".into(),
                        tier: RiskTier::Tier2,
                    },
                    "plan_generated:1:1".into(),
                ),
                (
                    TaskEvent::PlanApproved {
                        plan_version_id: 1,
                        actor: "human".into(),
                    },
                    "plan_approved:1:1".into(),
                ),
                (
                    TaskEvent::ImplementationStarted {
                        run_id: "factory-task1-implementer-1".into(),
                    },
                    "impl:factory-task1-implementer-1".into(),
                ),
                (
                    TaskEvent::PrCreated {
                        pr_number: 25,
                        head_sha: sha.clone(),
                    },
                    "pr:1:25".into(),
                ),
                (
                    TaskEvent::CiStarted {
                        head_sha: sha.clone(),
                    },
                    "m3:ci:1:{sha}".into(),
                ),
                (
                    TaskEvent::ReviewStarted {
                        head_sha: sha.clone(),
                    },
                    "m3:rev:1:{sha}:1".into(),
                ),
                (
                    TaskEvent::FindingsConsolidated {
                        head_sha: sha.clone(),
                        blocking: 0,
                    },
                    "m3:cons:1:{sha}:1".into(),
                ),
            ];
            for (e, k) in evs {
                store.record(id, &e, &k).expect("walk");
            }
            assert_eq!(
                store.project(id).expect("project").state,
                TaskState::AwaitingMerge
            );
            sha
        };

        let (store, path) = mk("cycle");
        let id = store
            .create_task("factory merge", "factory")
            .expect("create");
        let sha = walk_to_awaiting(&store, id);
        let replay = store.replay(id).expect("replay");
        assert_eq!(merge_guard_phase(&replay, id, 25), GuardPhase::Fresh);
        // PARK: legal from AwaitingMerge now (was `Invalid`, swallowed).
        let esc = TaskEvent::Escalated {
            reason: EscalationReason::FactoryMergeGuard,
        };
        let gkey = format!("m3:factory_merge_guard:{id}:25");
        assert!(
            store.record(id, &esc, &gkey).expect("guard park"),
            "first tick appends"
        );
        let t = store.project(id).expect("project");
        assert_eq!(t.state, TaskState::Escalated);
        assert_eq!(t.pre_escalation, Some(TaskState::AwaitingMerge));
        // PACKET GATE: the second tick's append dedups → false → the
        // caller must not rewrite the packet (used to, every tick).
        assert!(
            !store.record(id, &esc, &gkey).expect("re-park"),
            "dedup bool is the packet-once gate"
        );
        let replay = store.replay(id).expect("replay");
        assert_eq!(merge_guard_phase(&replay, id, 25), GuardPhase::Parked);
        // RESUME: row returns to the watch state, phase flips to apply.
        store
            .record(id, &TaskEvent::EscalationResume, "resume:guard:1")
            .expect("resume");
        assert_eq!(
            store.project(id).expect("project").state,
            TaskState::AwaitingMerge
        );
        let replay = store.replay(id).expect("replay");
        assert_eq!(merge_guard_phase(&replay, id, 25), GuardPhase::Resumed);
        // APPLY: the resumed observe falls through to the closeout.
        for (e, k) in merged_closeout(TaskState::AwaitingMerge, id, 25, &sha, false) {
            store.record(id, &e, &k).expect("closeout");
        }
        assert_eq!(store.project(id).expect("project").state, TaskState::Merged);
        let (pr_number, head) = store.latest_head(id).expect("head").expect("present");
        assert_eq!((pr_number, head.as_str()), (25, sha.as_str()));
        clean(&path);

        // ABANDON leaves the row: Rejected, phase stays Parked forever.
        let (store, path) = mk("abandon");
        let id2 = store
            .create_task("factory merge", "factory")
            .expect("create");
        walk_to_awaiting(&store, id2);
        let gkey = format!("m3:factory_merge_guard:{id2}:25");
        store.record(id2, &esc, &gkey).expect("park");
        store
            .record(id2, &TaskEvent::EscalationAbandon, "abandon:guard:1")
            .expect("abandon");
        assert_eq!(
            store.project(id2).expect("project").state,
            TaskState::Rejected
        );
        let replay = store.replay(id2).expect("replay");
        assert_eq!(merge_guard_phase(&replay, id2, 25), GuardPhase::Parked);
        clean(&path);
    }

    // ---- closed-PR park (12A §9: task 4 watched a dead PR for 7 days) ----

    #[test]
    fn pr_closed_phase_reads_replay_exactly() {
        let k = |n: u64| format!("m3:pr_closed:1:19:{n}");
        let esc = || TaskEvent::Escalated {
            reason: EscalationReason::PrClosedUnmerged,
        };
        assert_eq!(pr_closed_phase(&[], 1, 19), ClosedPhase::Fresh);
        // a park for a DIFFERENT pr does not phase this closure
        assert_eq!(
            pr_closed_phase(&[rec(1, &k(1), esc())], 1, 9),
            ClosedPhase::Fresh
        );
        let parked = vec![rec(1, &k(1), esc())];
        assert_eq!(pr_closed_phase(&parked, 1, 19), ClosedPhase::Parked);
        // resume BEFORE the park (an older, unrelated escalation resumed)
        // is not this closure's owner decision
        let before = vec![
            rec(1, "resume:1", TaskEvent::EscalationResume),
            rec(2, &k(1), esc()),
        ];
        assert_eq!(pr_closed_phase(&before, 1, 19), ClosedPhase::Parked);
        // resume AFTER the park is the continue signal — but the PR is
        // still closed, so the next observe re-parks (cycle 2)
        let after = vec![
            rec(1, &k(1), esc()),
            rec(2, "resume:1", TaskEvent::EscalationResume),
        ];
        assert_eq!(pr_closed_phase(&after, 1, 19), ClosedPhase::Resumed);
        // abandon is NOT a resume: still parked
        let abandoned = vec![
            rec(1, &k(1), esc()),
            rec(2, "ab:1", TaskEvent::EscalationAbandon),
        ];
        assert_eq!(pr_closed_phase(&abandoned, 1, 19), ClosedPhase::Parked);
    }

    #[test]
    fn pr_closed_cycle_key_counts_parks_unambiguously() {
        let esc = || TaskEvent::Escalated {
            reason: EscalationReason::PrClosedUnmerged,
        };
        assert_eq!(pr_closed_key(1, 19, &[]), "m3:pr_closed:1:19:1");
        // a park for PR 190 does not count toward PR 19's cycles
        let replay = vec![
            rec(1, "m3:pr_closed:1:19:1", esc()),
            rec(2, "m3:pr_closed:1:190:1", esc()),
        ];
        assert_eq!(pr_closed_key(1, 19, &replay), "m3:pr_closed:1:19:2");
    }

    #[test]
    fn pr_closed_park_resume_repark_abandon_through_the_store() {
        // The full closure cycle through `Store::record` (the merge
        // guard's shape, closed-PR flavor): park legal from
        // `AwaitingMerge` with the origin preserved, the packet gate is
        // the append's bool, a resume WITHOUT a reopened PR re-parks
        // under the cycle-2 key (a closed PR has no closeout to apply —
        // the watch must not pretend otherwise), abandon rejects.
        let mk = |tag: &str| {
            let path = std::env::temp_dir().join(format!(
                "factory-review-closedpr-{}-{}.sqlite3",
                std::process::id(),
                tag
            ));
            let _ = std::fs::remove_file(&path);
            (Store::open(&path).expect("open"), path)
        };
        let clean = |path: &std::path::Path| {
            for suffix in ["", "-wal", "-shm"] {
                let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
            }
        };
        let walk_to_awaiting = |store: &Store, id: u64| {
            let sha = "4158df6".to_string() + &"0".repeat(33);
            let evs: Vec<(TaskEvent, String)> = vec![
                (
                    TaskEvent::PlanningStarted {
                        run_id: "r1".into(),
                    },
                    format!("planning:{id}"),
                ),
                (
                    TaskEvent::PlanGenerated {
                        plan_version_id: 1,
                        hash: "h".into(),
                        tier: RiskTier::Tier2,
                    },
                    format!("plan_generated:{id}:1"),
                ),
                (
                    TaskEvent::PlanApproved {
                        plan_version_id: 1,
                        actor: "human".into(),
                    },
                    format!("plan_approved:{id}:1"),
                ),
                (
                    TaskEvent::ImplementationStarted {
                        run_id: format!("factory-task{id}-implementer-1"),
                    },
                    format!("impl:{id}"),
                ),
                (
                    TaskEvent::PrCreated {
                        pr_number: 19,
                        head_sha: sha.clone(),
                    },
                    format!("pr:{id}:19"),
                ),
                (
                    TaskEvent::CiStarted {
                        head_sha: sha.clone(),
                    },
                    format!("ci:{id}:{sha}"),
                ),
                (
                    TaskEvent::ReviewStarted {
                        head_sha: sha.clone(),
                    },
                    format!("rev:{id}:{sha}"),
                ),
                (
                    TaskEvent::FindingsConsolidated {
                        head_sha: sha.clone(),
                        blocking: 0,
                    },
                    format!("cons:{id}:{sha}"),
                ),
            ];
            for (e, k) in &evs {
                store.record(id, e, k).expect("drive event");
            }
            assert_eq!(
                store.project(id).expect("project").state,
                TaskState::AwaitingMerge
            );
        };
        let esc = || TaskEvent::Escalated {
            reason: EscalationReason::PrClosedUnmerged,
        };
        let mut sink = std::io::sink();

        // FRESH: the first observe of the closure parks with the origin.
        let (store, path) = mk("fresh");
        let id = store
            .create_task("floorplan sync", "discordmod")
            .expect("create");
        walk_to_awaiting(&store, id);
        let replay = store.replay(id).expect("replay");
        assert_eq!(pr_closed_phase(&replay, id, 19), ClosedPhase::Fresh);
        let key = pr_closed_key(id, 19, &replay);
        assert!(
            watch_append(&store, id, &esc(), &key, &mut sink).expect("park"),
            "first tick appends"
        );
        let t = store.project(id).expect("project");
        assert_eq!(t.state, TaskState::Escalated);
        assert_eq!(t.pre_escalation, Some(TaskState::AwaitingMerge));
        // PACKET GATE: a second observe of the same closure phases Parked
        // and the append dedups — no re-append, no packet rewrite per tick.
        let replay = store.replay(id).expect("replay");
        assert_eq!(pr_closed_phase(&replay, id, 19), ClosedPhase::Parked);
        assert!(!watch_append(&store, id, &esc(), &key, &mut sink).expect("re-park dedup"));
        clean(&path);

        // RESUME without reopening: the row returns to the watch, the
        // phase flips to Resumed, and the next observe re-parks under the
        // cycle-2 key — the closure is still a closure.
        let (store, path) = mk("resume");
        let id = store
            .create_task("floorplan sync", "discordmod")
            .expect("create");
        walk_to_awaiting(&store, id);
        let replay = store.replay(id).expect("replay");
        watch_append(
            &store,
            id,
            &esc(),
            &pr_closed_key(id, 19, &replay),
            &mut sink,
        )
        .expect("park");
        store
            .record(id, &TaskEvent::EscalationResume, "resume:closedpr:1")
            .expect("resume");
        assert_eq!(
            store.project(id).expect("project").state,
            TaskState::AwaitingMerge
        );
        let replay = store.replay(id).expect("replay");
        assert_eq!(pr_closed_phase(&replay, id, 19), ClosedPhase::Resumed);
        let key2 = pr_closed_key(id, 19, &replay);
        assert_eq!(key2, format!("m3:pr_closed:{id}:19:2"));
        assert!(watch_append(&store, id, &esc(), &key2, &mut sink).expect("re-park cycle 2"));
        assert_eq!(
            store.project(id).expect("project").state,
            TaskState::Escalated
        );
        clean(&path);

        // ABANDON leaves the row terminally Rejected.
        let (store, path) = mk("abandon");
        let id = store
            .create_task("floorplan sync", "discordmod")
            .expect("create");
        walk_to_awaiting(&store, id);
        let replay = store.replay(id).expect("replay");
        watch_append(
            &store,
            id,
            &esc(),
            &pr_closed_key(id, 19, &replay),
            &mut sink,
        )
        .expect("park");
        store
            .record(id, &TaskEvent::EscalationAbandon, "abandon:closedpr:1")
            .expect("abandon");
        assert_eq!(
            store.project(id).expect("project").state,
            TaskState::Rejected
        );
        clean(&path);
    }
    // ---- stale-head gate (task-17 incident, 2026-12-08 PR #37) ----

    fn gate_store(tag: &str) -> (Store, std::path::PathBuf) {
        let path = std::env::temp_dir().join(format!(
            "factory-review-gate-{}-{}.sqlite3",
            std::process::id(),
            tag
        ));
        let _ = std::fs::remove_file(&path);
        (Store::open(&path).expect("open"), path)
    }

    fn gate_clean(path: &std::path::Path) {
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    /// A 40-char sha from a 7-char prefix (incident-realistic).
    fn sha40(prefix: &str) -> String {
        format!("{prefix}{}", "0".repeat(40 - prefix.len()))
    }
    fn factory_demo_cfg() -> factory_core::repo::RepoConfig {
        let mut text = TRI_REVIEWER_REGISTRY.to_string();
        text.push_str("is_factory = true\n");
        let repos = factory_core::repo::parse_registry(&text).expect("registry parses");
        repos
            .into_iter()
            .find(|r| r.name == "demo")
            .expect("demo entry")
    }

    /// Walk a fresh task to `AwaitingMerge` through the canonical watch
    /// path, one head per round: head 0 gets `PrCreated`, each later head
    /// a `PrUpdated` (fix/CI batch push), every head CI → round →
    /// consolidation with that round's `blocking` count. The last round's
    /// `blocking` must be 0 for the walk to land in `AwaitingMerge`.
    fn walk_heads_to_awaiting_merge(
        store: &Store,
        id: u64,
        pr_number: u64,
        heads: &[String],
        blocking: &[usize],
    ) {
        let mut evs: Vec<(TaskEvent, String)> = vec![
            (
                TaskEvent::PlanningStarted {
                    run_id: "r1".into(),
                },
                format!("planning:{id}"),
            ),
            (
                TaskEvent::PlanGenerated {
                    plan_version_id: 1,
                    hash: "h".into(),
                    tier: RiskTier::Tier2,
                },
                format!("plan_generated:{id}:1"),
            ),
            (
                TaskEvent::PlanApproved {
                    plan_version_id: 1,
                    actor: "human".into(),
                },
                format!("plan_approved:{id}:1"),
            ),
            (
                TaskEvent::ImplementationStarted {
                    run_id: format!("factory-task{id}-implementer-1"),
                },
                format!("impl:{id}"),
            ),
        ];
        for (i, head) in heads.iter().enumerate() {
            let (pr_event, pr_key) = if i == 0 {
                (
                    TaskEvent::PrCreated {
                        pr_number,
                        head_sha: head.clone(),
                    },
                    format!("pr:{id}:{pr_number}"),
                )
            } else {
                (
                    TaskEvent::PrUpdated {
                        head_sha: head.clone(),
                    },
                    format!("m3:prupd:{id}:{head}"),
                )
            };
            evs.push((pr_event, pr_key));
            evs.push((
                TaskEvent::CiStarted {
                    head_sha: head.clone(),
                },
                format!("m3:ci:{id}:{head}"),
            ));
            evs.push((
                TaskEvent::ReviewStarted {
                    head_sha: head.clone(),
                },
                format!("m3:rev:{id}:{head}:{}", i + 1),
            ));
            evs.push((
                TaskEvent::FindingsConsolidated {
                    head_sha: head.clone(),
                    blocking: blocking[i],
                },
                format!("m3:cons:{id}:{head}:{}", i + 1),
            ));
        }
        for (e, k) in &evs {
            store.record(id, e, k).expect("walk");
        }
    }

    #[test]
    fn stale_head_at_merge_defers_the_closeout() {
        // The task-17 race end to end: the daemon's last recorded head is
        // the fix batch (77aed57), GitHub reports the PR merged at the
        // PRE-fix head (b6bca65, squash 7e16f0d) — the closeout must NOT
        // certify that merge. Without the stale-head gate the row walks
        // to `Merged` here and the lost fix is buried (PR #37's exact
        // fate); with it the row stays `AwaitingMerge`, nothing is
        // written, and the warning names both heads.
        use factory_core::repo::parse_registry;
        let repos = parse_registry(TRI_REVIEWER_REGISTRY).expect("registry parses");
        let cfg = repos.iter().find(|r| r.name == "demo").expect("demo entry");
        let (store, path) = gate_store("race");
        let id = store.create_task("merge race", "demo").expect("create");
        let stale = sha40("b6bca65"); // the head the merge consumed
        let pushed = sha40("77aed57"); // the fix batch the daemon pushed
        let squash = sha40("7e16f0d"); // the merge commit
        walk_heads_to_awaiting_merge(&store, id, 37, &[stale.clone(), pushed.clone()], &[1, 0]);
        assert_eq!(
            store.project(id).expect("project").state,
            TaskState::AwaitingMerge
        );
        assert_eq!(
            store.latest_head(id).expect("latest_head"),
            Some((37, pushed.clone())),
            "the daemon's last recorded head is the fix batch"
        );
        let pr = PrState {
            number: 37,
            head_sha: stale.clone(),
            merged: true,
            // merged PRs are closed on GitHub too; the field is only read
            // on the !merged branch, but the fixture must be honest.
            closed: true,
            merge_sha: Some(squash.clone()),
        };
        let mut out = Vec::new();
        let (outcome, poll) =
            apply_merge_observation(cfg, &store, id, &pr, &mut out).expect("defer");
        assert_eq!(outcome, StepOutcome::Waiting, "a stale head must defer");
        assert_eq!(
            poll,
            PrPoll::Merged,
            "the poll fact says the PR IS merged — drive arms must stop"
        );
        assert_eq!(
            store.project(id).expect("project").state,
            TaskState::AwaitingMerge,
            "the row stays AwaitingMerge"
        );
        let replay = store.replay(id).expect("replay");
        assert!(
            !replay
                .iter()
                .any(|r| matches!(r.event, TaskEvent::Merged { .. })),
            "no Merged event may certify a stale head"
        );
        let log = String::from_utf8(out).expect("utf8");
        assert!(
            log.contains(stale.as_str()),
            "the warning names the merged head: {log}"
        );
        assert!(
            log.contains(pushed.as_str()),
            "the warning names the recorded head: {log}"
        );
        assert!(
            log.contains("DEFERRED"),
            "the warning names the deferral: {log}"
        );
        gate_clean(&path);
    }

    #[test]
    fn matching_head_at_merge_closes_the_row_exactly_as_today() {
        // The happy path pins today's behavior behind the gate: heads
        // match → the closeout runs exactly as before — `StepOutcome::
        // Merged`, the row terminal, the closeout line printed,
        // the replay ending in `Merged { sha }`.
        use factory_core::repo::parse_registry;
        let repos = parse_registry(TRI_REVIEWER_REGISTRY).expect("registry parses");
        let cfg = repos.iter().find(|r| r.name == "demo").expect("demo entry");
        let (store, path) = gate_store("match");
        let id = store.create_task("merge match", "demo").expect("create");
        let head = sha40("aaaaaaa");
        let merge = sha40("ccccccc");
        walk_heads_to_awaiting_merge(&store, id, 37, std::slice::from_ref(&head), &[0]);
        assert_eq!(
            store.project(id).expect("project").state,
            TaskState::AwaitingMerge
        );
        let pr = PrState {
            number: 37,
            head_sha: head.clone(),
            merged: true,
            closed: true,
            merge_sha: Some(merge.clone()),
        };
        let mut out = Vec::new();
        let (outcome, poll) =
            apply_merge_observation(cfg, &store, id, &pr, &mut out).expect("close");
        assert_eq!(outcome, StepOutcome::Merged);
        assert_eq!(poll, PrPoll::Merged);
        assert_eq!(store.project(id).expect("project").state, TaskState::Merged);
        let log = String::from_utf8(out).expect("utf8");
        assert!(
            log.contains(&format!("PR merged at {merge} — task closed")),
            "the closeout line still prints: {log}"
        );
        let replay = store.replay(id).expect("replay");
        assert!(
            matches!(
                replay.last().map(|r| &r.event),
                Some(TaskEvent::Merged { sha }) if sha == &merge
            ),
            "the replay ends in Merged {{ sha }}: {:?}",
            replay.last().map(|r| &r.event)
        );
        gate_clean(&path);
    }

    #[test]
    fn task_69_shape_reconciles_to_merged_through_the_human_act() {
        let cfg = factory_demo_cfg();
        for (tag, takeover) in [("task69-takeover", true), ("task69-escalated", false)] {
            let (store, path) = gate_store(tag);
            let id = store.create_task("task 69 shape", "demo").expect("create");
            let head = sha40("c5c7ae");
            let merge = sha40("cdc96b8");
            walk_heads_to_awaiting_merge(&store, id, 79, std::slice::from_ref(&head), &[0]);
            if takeover {
                store
                    .record(id, &TaskEvent::HumanTakeover, "takeover:69")
                    .expect("takeover");
            } else {
                store
                    .record(
                        id,
                        &TaskEvent::Escalated {
                            reason: EscalationReason::SecurityFinding,
                        },
                        "escalated:69",
                    )
                    .expect("escalated");
            }
            store
                .record(
                    id,
                    &TaskEvent::PrMergedConfirmed {
                        actor: "cli:tester".into(),
                    },
                    &format!("merge_confirm:{id}:test"),
                )
                .expect("human merge confirm");
            let pr = PrState {
                number: 79,
                head_sha: head.clone(),
                merged: true,
                closed: true,
                merge_sha: Some(merge.clone()),
            };
            let mut out = Vec::new();
            let (outcome, poll) =
                apply_merge_observation(&cfg, &store, id, &pr, &mut out).expect("closeout");
            assert_eq!(outcome, StepOutcome::Merged, "{tag}");
            assert_eq!(poll, PrPoll::Merged, "{tag}");
            assert_eq!(
                store.project(id).expect("project").state,
                TaskState::Merged,
                "{tag}"
            );
            let replay = store.replay(id).expect("replay");
            assert!(
                matches!(replay.last().map(|r| &r.event), Some(TaskEvent::Merged { sha }) if sha == &merge),
                "{tag}: {:?}",
                replay.last().map(|r| &r.event)
            );
            assert_eq!(
                store.latest_head(id).expect("head"),
                Some((79, head)),
                "{tag}"
            );
            gate_clean(&path);
        }
    }

    #[test]
    fn merge_confirm_with_a_stale_head_defers_without_events() {
        let cfg = factory_demo_cfg();
        let (store, path) = gate_store("merge-confirm-stale");
        let id = store.create_task("stale confirm", "demo").expect("create");
        let recorded = sha40("77aed57");
        let stale = sha40("b6bca65");
        let merge = sha40("7e16f0d");
        walk_heads_to_awaiting_merge(&store, id, 37, std::slice::from_ref(&recorded), &[0]);
        store
            .record(
                id,
                &TaskEvent::PrMergedConfirmed {
                    actor: "cli:tester".into(),
                },
                "merge_confirm:stale",
            )
            .expect("marker");
        let before = store.replay(id).expect("replay").len();
        let pr = PrState {
            number: 37,
            head_sha: stale.clone(),
            merged: true,
            closed: true,
            merge_sha: Some(merge),
        };
        let mut out = Vec::new();
        let (outcome, poll) =
            apply_merge_observation(&cfg, &store, id, &pr, &mut out).expect("defer");
        assert_eq!(outcome, StepOutcome::Waiting);
        assert_eq!(poll, PrPoll::Merged);
        assert_eq!(
            store.project(id).expect("project").state,
            TaskState::AwaitingMerge
        );
        assert_eq!(store.replay(id).expect("replay").len(), before);
        let log = String::from_utf8(out).expect("utf8");
        assert!(log.contains(&recorded), "{log}");
        assert!(log.contains(&stale), "{log}");
        assert!(log.contains("DEFERRED"), "{log}");
        gate_clean(&path);
    }

    #[test]
    fn factory_repo_never_applies_the_closeout_without_the_human_act() {
        let cfg = factory_demo_cfg();
        let (store, path) = gate_store("factory-no-act");
        let id = store.create_task("factory no act", "demo").expect("create");
        let head = sha40("aaaaaaa");
        walk_heads_to_awaiting_merge(&store, id, 37, std::slice::from_ref(&head), &[0]);
        let pr = PrState {
            number: 37,
            head_sha: head,
            merged: true,
            closed: true,
            merge_sha: Some(sha40("ccccccc")),
        };
        let mut out = Vec::new();
        let (outcome, poll) =
            apply_merge_observation(&cfg, &store, id, &pr, &mut out).expect("guard");
        assert_eq!(outcome, StepOutcome::Escalated);
        assert_eq!(poll, PrPoll::Merged);
        assert_eq!(
            store.project(id).expect("project").state,
            TaskState::Escalated
        );
        let replay = store.replay(id).expect("replay");
        assert!(replay.iter().any(|r| matches!(
            &r.event,
            TaskEvent::Escalated { reason }
                if *reason == EscalationReason::FactoryMergeGuard
        )));
        assert!(!replay
            .iter()
            .any(|r| matches!(r.event, TaskEvent::Merged { .. })));
        gate_clean(&path);
    }

    #[test]
    fn open_pr_without_recorded_head_is_adopted() {
        // The results-gate resolution (12A §10: "open the PR, then
        // resume") for the rows the gate parks at pr_number=None: a
        // human opened a PR on the task branch and the store never saw
        // it — without adoption the gate re-parks forever (tasks
        // 45/47 re-parked 2026-12-17 eight hours after resume, PR-less
        // in the store's view). The observation adopts the open PR
        // under the drive's canonical `pr:{task}:{pr}` key, sets the
        // pr_url, counts it against the budget, and the row watches
        // from `PrOpen`. Both park shapes adopt: `Approved` (the row
        // never drove an implementation) and `Implementing`.
        use factory_core::repo::parse_registry;
        let repos = parse_registry(TRI_REVIEWER_REGISTRY).expect("registry parses");
        let cfg = repos.iter().find(|r| r.name == "demo").expect("demo entry");
        for (tag, walk_len, from) in [
            ("adopt-approved", 3usize, TaskState::Approved),
            ("adopt-implementing", 4, TaskState::Implementing),
        ] {
            let (store, path) = gate_store(tag);
            let id = store.create_task("adopt me", "demo").expect("create");
            let walk: Vec<(TaskEvent, String)> = vec![
                (
                    TaskEvent::PlanningStarted {
                        run_id: "r1".into(),
                    },
                    format!("planning:{id}"),
                ),
                (
                    TaskEvent::PlanGenerated {
                        plan_version_id: 1,
                        hash: "h".into(),
                        tier: RiskTier::Tier2,
                    },
                    format!("plan_generated:{id}:1"),
                ),
                (
                    TaskEvent::PlanApproved {
                        plan_version_id: 1,
                        actor: "human".into(),
                    },
                    format!("plan_approved:{id}:1"),
                ),
                (
                    TaskEvent::ImplementationStarted {
                        run_id: format!("factory-task{id}-implementer-1"),
                    },
                    format!("impl:{id}"),
                ),
            ];
            for (e, k) in &walk[..walk_len] {
                store.record(id, e, k).expect("walk");
            }
            assert_eq!(store.project(id).expect("project").state, from);
            let head = sha40("be5cf17");
            let pr = PrState {
                number: 42,
                head_sha: head.clone(),
                merged: false,
                closed: false,
                merge_sha: None,
            };
            let mut out = Vec::new();
            let (outcome, poll) =
                apply_merge_observation(cfg, &store, id, &pr, &mut out).expect("adopt");
            assert_eq!(outcome, StepOutcome::Waiting);
            assert_eq!(poll, PrPoll::Open);
            assert_eq!(
                store.project(id).expect("project").state,
                TaskState::PrOpen,
                "the adopted row watches the PR"
            );
            assert_eq!(
                store.latest_head(id).expect("latest_head"),
                Some((42, head.clone()))
            );
            let replay = store.replay(id).expect("replay");
            assert!(
                replay.iter().any(|r| matches!(
                    &r.event,
                    TaskEvent::PrCreated { pr_number, head_sha }
                        if *pr_number == 42 && head_sha == &head
                )),
                "the adoption is a PrCreated under the drive's key"
            );
            let log = String::from_utf8(out).expect("utf8");
            assert!(log.contains("adopting open PR #42"), "{log}");
            gate_clean(&path);
        }
    }

    #[test]
    fn no_recorded_head_at_merge_defers_too() {
        // Fail-closed defense: a row with no recorded head cannot verify
        // the merge, so it defers and writes nothing. Reachable since
        // headless rows now reach `observe_merge` (the adoption path):
        // adoption records an OPEN PR; a MERGED one still has no head to
        // certify, and the stale-head gate keeps that fail-closed.
        use factory_core::repo::parse_registry;
        let repos = parse_registry(TRI_REVIEWER_REGISTRY).expect("registry parses");
        let cfg = repos.iter().find(|r| r.name == "demo").expect("demo entry");
        let (store, path) = gate_store("nohead");
        let id = store.create_task("merge nohead", "demo").expect("create");
        for (e, k) in [
            (
                TaskEvent::PlanningStarted {
                    run_id: "r1".into(),
                },
                format!("planning:{id}"),
            ),
            (
                TaskEvent::PlanGenerated {
                    plan_version_id: 1,
                    hash: "h".into(),
                    tier: RiskTier::Tier2,
                },
                format!("plan_generated:{id}:1"),
            ),
            (
                TaskEvent::PlanApproved {
                    plan_version_id: 1,
                    actor: "human".into(),
                },
                format!("plan_approved:{id}:1"),
            ),
            (
                TaskEvent::ImplementationStarted {
                    run_id: format!("factory-task{id}-implementer-1"),
                },
                format!("impl:{id}"),
            ),
        ] {
            store.record(id, &e, &k).expect("walk");
        }
        assert!(store.latest_head(id).expect("latest_head").is_none());
        let pr = PrState {
            number: 37,
            head_sha: sha40("b6bca65"),
            merged: true,
            closed: true,
            merge_sha: Some(sha40("7e16f0d")),
        };
        let mut out = Vec::new();
        let (outcome, poll) =
            apply_merge_observation(cfg, &store, id, &pr, &mut out).expect("defer");
        assert_eq!(outcome, StepOutcome::Waiting);
        assert_eq!(poll, PrPoll::Merged);
        assert_eq!(
            store.project(id).expect("project").state,
            TaskState::Implementing
        );
        let replay = store.replay(id).expect("replay");
        assert!(!replay
            .iter()
            .any(|r| matches!(r.event, TaskEvent::Merged { .. })));
        let log = String::from_utf8(out).expect("utf8");
        assert!(log.contains("<none recorded>"), "{log}");
        gate_clean(&path);
    }

    #[test]
    fn factory_repo_with_a_stale_head_defers_without_parking() {
        // The gate fires BEFORE the factory merge guard: the guard's
        // packet promises "merge-confirm or resume applies this closeout" — a lie on a
        // stale head — so a factory repo with a mismatched merged head
        // defers with a warning and NO Escalated park. (With matching
        // heads the guard is untouched — the cycle test above covers it.)
        use factory_core::repo::parse_registry;
        let mut text = TRI_REVIEWER_REGISTRY.to_string();
        text.push_str("is_factory = true\n");
        let repos = parse_registry(&text).expect("registry parses");
        let cfg = repos.iter().find(|r| r.name == "demo").expect("demo entry");
        assert!(cfg.is_factory);
        let (store, path) = gate_store("factory");
        let id = store.create_task("merge factory", "demo").expect("create");
        let stale = sha40("b6bca65");
        let pushed = sha40("77aed57");
        walk_heads_to_awaiting_merge(&store, id, 37, &[stale.clone(), pushed.clone()], &[1, 0]);
        let pr = PrState {
            number: 37,
            head_sha: stale.clone(),
            merged: true,
            closed: true,
            merge_sha: Some(sha40("7e16f0d")),
        };
        let mut out = Vec::new();
        let (outcome, poll) =
            apply_merge_observation(cfg, &store, id, &pr, &mut out).expect("defer");
        assert_eq!(outcome, StepOutcome::Waiting);
        assert_eq!(poll, PrPoll::Merged);
        assert_eq!(
            store.project(id).expect("project").state,
            TaskState::AwaitingMerge,
            "no park: the row stays AwaitingMerge"
        );
        let replay = store.replay(id).expect("replay");
        assert!(
            !replay
                .iter()
                .any(|r| matches!(r.event, TaskEvent::Escalated { .. })),
            "the guard must not park on a stale head"
        );
        assert!(!replay
            .iter()
            .any(|r| matches!(r.event, TaskEvent::Merged { .. })));
        let log = String::from_utf8(out).expect("utf8");
        assert!(log.contains("STALE HEAD"), "{log}");
        gate_clean(&path);
    }

    #[test]
    fn closeout_from_implementing_with_real_pr_created_closes_the_row() {
        // Issue #31 (task 28): a fully watched head — the real `PrCreated`
        // AND the head's watch keys already in the replay — guard-parks
        // from `Implementing`, the owner resumes, and the closeout must
        // STILL land the row on `Merged`. The pre-fix shape: the
        // synthetic `PrCreated` dedups against the real one (no-op),
        // every following event is illegal from `Implementing` (anomaly
        // prints only), and the row strands with no `Merged` event — the
        // drive then re-ran the implementer onto the merged head.
        use factory_core::repo::parse_registry;
        let repos = parse_registry(TRI_REVIEWER_REGISTRY).expect("registry parses");
        let cfg = repos.iter().find(|r| r.name == "demo").expect("demo entry");
        assert!(!cfg.is_factory, "the closeout lands for ANY repo");
        let (store, path) = gate_store("strand31");
        let id = store.create_task("strand", "demo").expect("create");
        let head = sha40("c56c620");
        let merge = sha40("bf02925");
        // The full watch cycle for one head, landing in `Implementing`:
        // `FindingsConsolidated { blocking: 2 }` with round 1 < MAX
        // routes back to the fix implementer (task 28's exact shape) —
        // the real `pr:{id}:37` key and the head's watch keys are ALL in
        // the replay.
        walk_heads_to_awaiting_merge(&store, id, 37, std::slice::from_ref(&head), &[2]);
        assert_eq!(
            store.project(id).expect("project").state,
            TaskState::Implementing
        );
        // The guard park from `Implementing` + the owner's resume.
        store
            .record(
                id,
                &TaskEvent::Escalated {
                    reason: factory_core::event::EscalationReason::FactoryMergeGuard,
                },
                &format!("m3:factory_merge_guard:{id}:37"),
            )
            .expect("guard park");
        store
            .record(
                id,
                &TaskEvent::EscalationResume,
                &format!("resume:{id}:guard"),
            )
            .expect("resume");
        assert_eq!(
            store.project(id).expect("project").state,
            TaskState::Implementing
        );
        let pr = PrState {
            number: 37,
            head_sha: head.clone(),
            merged: true,
            closed: true,
            merge_sha: Some(merge.clone()),
        };
        let mut out = Vec::new();
        let (outcome, poll) =
            apply_merge_observation(cfg, &store, id, &pr, &mut out).expect("closeout");
        assert_eq!(outcome, StepOutcome::Merged, "the closeout must land");
        assert_eq!(poll, PrPoll::Merged);
        assert_eq!(store.project(id).expect("project").state, TaskState::Merged);
        let log = String::from_utf8(out).expect("utf8");
        assert!(
            !log.contains("anomaly"),
            "no event may be rejected on the way: {log}"
        );
        let replay = store.replay(id).expect("replay");
        assert!(
            replay.iter().any(|r| matches!(
                &r.event,
                TaskEvent::PrUpdated { head_sha } if head_sha == &merge
            )),
            "the bridge is a PrUpdated under the closeout key: {:?}",
            replay.iter().map(|r| &r.dedup_key).collect::<Vec<_>>()
        );
        gate_clean(&path);
    }

    #[test]
    fn closed_pr_parks_and_reports_the_poll_fact() {
        // Issue #36: a closed-unmerged PR parks AND tells the drive arms
        // to stop (`PrPoll::ClosedUnmerged`) — the pre-fix arm ran the
        // review cycle right after the park.
        use factory_core::repo::parse_registry;
        let repos = parse_registry(TRI_REVIEWER_REGISTRY).expect("registry parses");
        let cfg = repos.iter().find(|r| r.name == "demo").expect("demo entry");
        let (store, path) = gate_store("closed36");
        let id = store.create_task("closed", "demo").expect("create");
        let head = sha40("aaaaaaa");
        walk_heads_to_awaiting_merge(&store, id, 19, std::slice::from_ref(&head), &[0]);
        let pr = PrState {
            number: 19,
            head_sha: head,
            merged: false,
            closed: true,
            merge_sha: None,
        };
        let mut out = Vec::new();
        let (outcome, poll) =
            apply_merge_observation(cfg, &store, id, &pr, &mut out).expect("park");
        assert_eq!(outcome, StepOutcome::Escalated);
        assert_eq!(poll, PrPoll::ClosedUnmerged);
        assert_eq!(
            store.project(id).expect("project").state,
            TaskState::Escalated
        );
        gate_clean(&path);
    }

    #[test]
    fn defer_message_suggests_only_the_states_legal_verbs() {
        // Issue #35: the stale-head defer must suggest only verbs the
        // state machine accepts from the row's state. `PrOpen` refuses
        // `takeover` AND every resume — the old fixed "(takeover/resume/
        // cancel)" list sent operators down two dead ends; `cancel` is the
        // only legal verb there (and it is terminal, so the message must
        // not pretend otherwise).
        use factory_core::repo::parse_registry;
        let repos = parse_registry(TRI_REVIEWER_REGISTRY).expect("registry parses");
        let cfg = repos.iter().find(|r| r.name == "demo").expect("demo entry");

        // A `PrOpen` row: walked to exactly `PrCreated` (the state the
        // live task-26 row sat in when the gate deferred).
        let (store, path) = gate_store("verbs35");
        let id = store.create_task("verbs", "demo").expect("create");
        let head = sha40("aaaaaaa");
        let evs: Vec<(TaskEvent, String)> = vec![
            (
                TaskEvent::PlanningStarted {
                    run_id: "r1".into(),
                },
                format!("planning:{id}"),
            ),
            (
                TaskEvent::PlanGenerated {
                    plan_version_id: 1,
                    hash: "h".into(),
                    tier: RiskTier::Tier2,
                },
                format!("plan_generated:{id}:1"),
            ),
            (
                TaskEvent::PlanApproved {
                    plan_version_id: 1,
                    actor: "human".into(),
                },
                format!("plan_approved:{id}:1"),
            ),
            (
                TaskEvent::ImplementationStarted {
                    run_id: format!("factory-task{id}-implementer-1"),
                },
                format!("impl:{id}"),
            ),
            (
                TaskEvent::PrCreated {
                    pr_number: 37,
                    head_sha: head.clone(),
                },
                format!("pr:{id}:37"),
            ),
        ];
        for (e, k) in &evs {
            store.record(id, e, k).expect("walk");
        }
        assert_eq!(store.project(id).expect("project").state, TaskState::PrOpen);
        // The merge consumed a DIFFERENT head than the daemon recorded.
        let pr = PrState {
            number: 37,
            head_sha: sha40("9999999"),
            merged: true,
            closed: true,
            merge_sha: Some(sha40("8888888")),
        };
        let mut out = Vec::new();
        let (outcome, poll) =
            apply_merge_observation(cfg, &store, id, &pr, &mut out).expect("defer");
        assert_eq!(outcome, StepOutcome::Waiting);
        assert_eq!(poll, PrPoll::Merged);
        let log = String::from_utf8(out).expect("utf8");
        assert!(
            log.contains("reconciles (cancel)"),
            "PrOpen's only legal verb is cancel: {log}"
        );
        assert!(
            !log.contains("takeover") && !log.contains("resume"),
            "the machine refuses both from PrOpen: {log}"
        );
        gate_clean(&path);

        // An `Implementing` row: `takeover` IS legal there, `resume` is
        // not (no prior takeover recorded).
        let (store, path) = gate_store("verbs35-impl");
        let id = store.create_task("verbs-impl", "demo").expect("create");
        let head = sha40("bbbbbbb");
        walk_heads_to_awaiting_merge(&store, id, 37, std::slice::from_ref(&head), &[2]);
        assert_eq!(
            store.project(id).expect("project").state,
            TaskState::Implementing
        );
        let pr = PrState {
            number: 37,
            head_sha: sha40("9999999"),
            merged: true,
            closed: true,
            merge_sha: Some(sha40("8888888")),
        };
        let mut out = Vec::new();
        let (outcome, _poll) =
            apply_merge_observation(cfg, &store, id, &pr, &mut out).expect("defer");
        assert_eq!(outcome, StepOutcome::Waiting);
        let log = String::from_utf8(out).expect("utf8");
        assert!(
            log.contains("reconciles (takeover/cancel)"),
            "Implementing: takeover + cancel only: {log}"
        );
        assert!(!log.contains("resume"), "no prior takeover: {log}");
        gate_clean(&path);
    }

    // ---- M5 P1: the maintainability reviewer drives the same round ----

    /// The shipped reviewer list, plus maintainability as the third entry.
    const TRI_REVIEWER_REGISTRY: &str = r#"
[[repos]]
name = "demo"
github = { owner = "octo", repo = "demo" }
checkout = "/c"
base_branch = "master"
runner_image = "img"
checks = []
protected_paths = []
env_allowlist = []
worktrees_root = "/w"
required_checks = []
reviewers = ["correctness", "security", "maintainability"]
registries = []
egress_allow = []
secrets = []
"#;

    fn tri_store(tag: &str) -> (Store, std::path::PathBuf) {
        let path = std::env::temp_dir().join(format!(
            "factory-review-m5-{}-{}.sqlite3",
            std::process::id(),
            tag
        ));
        let _ = std::fs::remove_file(&path);
        (Store::open(&path).expect("open"), path)
    }

    fn tri_clean(path: &std::path::Path) {
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    #[test]
    fn the_maintainability_reviewer_drives_the_same_concurrent_round() {
        // M5 P1: `required_roles` + `role_verdict_recorded` are the EXACT
        // predicates `dispatch_round` runs (registry list ->
        // `AgentRole::from_name` -> one `thread::spawn` per role still
        // without a verdict row, all against the SAME frozen sha; a
        // half-closed round redispatches only the missing verdicts). A
        // three-reviewer registry therefore dispatches three concurrent
        // roles, and Tier-1 truncation must keep correctness-FIRST
        // semantics — `truncate(1)` takes the first entry, not an
        // arbitrary one. No glue needed: the test runs the production
        // functions the dispatch itself calls.
        use factory_core::repo::parse_registry;
        let repos = parse_registry(TRI_REVIEWER_REGISTRY).expect("registry parses");
        let cfg = repos.iter().find(|r| r.name == "demo").expect("demo entry");
        let (store, path) = tri_store("dispatch");
        let id = store.create_task("tri review", "demo").expect("create");
        let sha = "a".repeat(40);
        let mut sink = std::io::sink();
        let roles = required_roles(cfg, RiskTier::Tier2, &mut sink).expect("roles");
        assert_eq!(
            roles.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>(),
            ["correctness", "security", "maintainability"],
            "the registry list drives the round, in order"
        );
        assert_eq!(roles[2].1, AgentRole::MaintainabilityReviewer);
        // The dispatch list = roles without a verdict row for THIS head.
        let pending = |store: &Store, sha: &str| -> Vec<String> {
            roles
                .iter()
                .filter(|(n, _)| !role_verdict_recorded(store, id, sha, n).expect("verdict read"))
                .map(|(n, _)| n.clone())
                .collect()
        };
        assert_eq!(
            pending(&store, &sha),
            vec![
                "correctness".to_string(),
                "security".to_string(),
                "maintainability".to_string()
            ],
            "a fresh round dispatches all three concurrently"
        );
        // One verdict lands: redispatch is exactly the two still missing.
        store
            .record_verdict(id, "run-c", "correctness", &sha, true)
            .expect("verdict");
        assert_eq!(
            pending(&store, &sha),
            vec!["security".to_string(), "maintainability".to_string()],
            "the half-closed round redispatches only the missing verdicts"
        );
        // Tier 1: the FIRST registry entry only.
        let t1: Vec<String> = required_roles(cfg, RiskTier::Tier1, &mut sink)
            .expect("tier1")
            .into_iter()
            .map(|(n, _)| n)
            .collect();
        assert_eq!(
            t1,
            vec!["correctness".to_string()],
            "tier 1 truncates to the first reviewer, not an arbitrary one"
        );
        tri_clean(&path);
    }

    #[test]
    fn merge_ready_waits_for_the_maintainability_approval() {
        // `present_ready` gates merge-readiness on `readiness(..,
        // reviewers_approved(task, sha, required), ..)` with the SAME
        // `required_roles` list the round dispatched: correctness AND
        // security approvals are NOT enough — the missing maintainability
        // verdict keeps the head un-presentable, and the approval recorded
        // for THIS sha is what flips the gate.
        use factory_core::repo::parse_registry;
        let repos = parse_registry(TRI_REVIEWER_REGISTRY).expect("registry parses");
        let cfg = repos.iter().find(|r| r.name == "demo").expect("demo entry");
        let (store, path) = tri_store("ready");
        let id = store.create_task("ready", "demo").expect("create");
        let sha = "d".repeat(40);
        let evs: Vec<(TaskEvent, String)> = vec![
            (
                TaskEvent::PlanningStarted {
                    run_id: "r1".into(),
                },
                format!("m5r:plan:{id}"),
            ),
            (
                TaskEvent::PlanGenerated {
                    plan_version_id: 1,
                    hash: "h".into(),
                    tier: RiskTier::Tier2,
                },
                format!("m5r:gen:{id}:1"),
            ),
            (
                TaskEvent::PlanApproved {
                    plan_version_id: 1,
                    actor: "human".into(),
                },
                format!("m5r:appr:{id}:1"),
            ),
            (
                TaskEvent::ImplementationStarted {
                    run_id: format!("factory-task{id}-implementer-1"),
                },
                format!("m5r:impl:{id}"),
            ),
            (
                TaskEvent::PrCreated {
                    pr_number: 25,
                    head_sha: sha.clone(),
                },
                format!("pr:{id}:25"),
            ),
            (
                TaskEvent::CiStarted {
                    head_sha: sha.clone(),
                },
                format!("m5r:ci:{id}:{sha}"),
            ),
            (
                TaskEvent::ReviewStarted {
                    head_sha: sha.clone(),
                },
                format!("m5r:rev:{id}:{sha}"),
            ),
            (
                TaskEvent::FindingsConsolidated {
                    head_sha: sha.clone(),
                    blocking: 0,
                },
                format!("m5r:cons:{id}:{sha}"),
            ),
        ];
        for (e, k) in &evs {
            store.record(id, e, k).expect("walk");
        }
        assert_eq!(
            store.project(id).expect("project").state,
            TaskState::AwaitingMerge
        );
        let mut sink = std::io::sink();
        let required: Vec<String> = required_roles(cfg, RiskTier::Tier2, &mut sink)
            .expect("roles")
            .into_iter()
            .map(|(n, _)| n)
            .collect();
        store
            .record_verdict(id, "run-c", "correctness", &sha, true)
            .expect("c");
        store
            .record_verdict(id, "run-s", "security", &sha, true)
            .expect("s");
        // The old pair is satisfied; the gate is not — a missing verdict
        // is not an approval (8A §3).
        let pair = store.reviewers_approved(
            id,
            &sha,
            &["correctness".to_string(), "security".to_string()],
        );
        assert!(pair.expect("pair"), "the two incumbent approvals landed");
        let trio = || store.reviewers_approved(id, &sha, &required).expect("trio");
        assert!(
            !trio(),
            "the missing maintainability verdict holds the gate"
        );
        // merge_ready, exactly the `present_ready` predicate over those
        // booleans (green CI, no blocking findings, no escalations).
        let ready = |approved: bool| {
            readiness(
                sha.clone(),
                true,
                true,
                approved,
                store.open_blocking_count(id, &sha).expect("blocking"),
                store.pending_security_escalations(id).expect("escalations"),
            )
            .ready()
        };
        assert!(
            !ready(trio()),
            "merge_ready stays false while the maintainability verdict is missing"
        );
        store
            .record_verdict(id, "run-m", "maintainability", &sha, true)
            .expect("m");
        assert!(trio(), "ALL required approved THIS sha now holds");
        assert!(
            ready(trio()),
            "the maintainability approval for THIS sha flips merge_ready"
        );
        tri_clean(&path);
    }

    #[test]
    fn reviewer_launch_carries_the_role_model_chain_independently() {
        // Gap P1.1: the reviewer launch resolves the failover chain for
        // ITS role name (the wire name from the `reviewers` list); two
        // roles resolve independently, and a role without an explicit
        // pin gets the empty vec even when the repo has a models table
        // (failover is insurance for an explicit commitment).
        use crate::flow::{stage_omp_config_fixtures, MOUNTS_ENV_GUARD};
        use factory_core::repo::parse_registry;
        let _guard = MOUNTS_ENV_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let dir =
            std::env::temp_dir().join(format!("factory-review-{}-modelchain", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        stage_omp_config_fixtures(&dir);
        let traces = dir.join("traces");
        let worktree = std::path::Path::new("/w/task/7");
        // correctness pins a primary; security pins a DIFFERENT one; the
        // repo fallback is shared. maintainability pins nothing.
        let text = format!(
            "{TRI_REVIEWER_REGISTRY}\n[repos.models]\ncorrectness = \"m-corr\"\nsecurity = \"m-sec\"\nfallback = [\"m-fb\"]\n"
        );
        let repos = parse_registry(&text).expect("registry parses");
        let cfg = repos.iter().find(|r| r.name == "demo").expect("demo entry");
        let correctness = reviewer_launch(cfg, &traces, 7, worktree, "correctness", 1, None)
            .expect("correctness launch");
        assert_eq!(
            correctness.models,
            vec!["m-corr".to_string(), "m-fb".to_string()],
            "the correctness chain is its primary + the repo fallback"
        );
        let security = reviewer_launch(cfg, &traces, 7, worktree, "security", 1, None)
            .expect("security launch");
        assert_eq!(
            security.models,
            vec!["m-sec".to_string(), "m-fb".to_string()],
            "the security chain resolves independently of correctness's"
        );
        let maintainability =
            reviewer_launch(cfg, &traces, 7, worktree, "maintainability", 1, None)
                .expect("maintainability launch");
        assert!(
            maintainability.models.is_empty(),
            "an unpinned role runs the host default even with a fallback set"
        );

        // Without the models table: every reviewer launch is empty.
        let repos = parse_registry(TRI_REVIEWER_REGISTRY).expect("registry parses");
        let cfg = repos.iter().find(|r| r.name == "demo").expect("demo entry");
        for role in ["correctness", "security", "maintainability"] {
            let launch = reviewer_launch(cfg, &traces, 7, worktree, role, 1, None).expect("launch");
            assert!(
                launch.models.is_empty(),
                "{role} has no chain without the table"
            );
        }

        std::env::remove_var("FACTORY_OMP_CONFIG");
        std::env::remove_var("FACTORY_OMP_MODELS");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reviewer_prompt_gate_rules_are_policy_gated_and_criterion_evidence_is_appended() {
        use factory_core::repo::parse_registry;
        let repos = parse_registry(TRI_REVIEWER_REGISTRY).expect("registry parses");
        let cfg = repos.iter().find(|r| r.name == "demo").expect("demo entry");
        // Temp role-prompt file: the base is the file content verbatim.
        let dir = std::env::temp_dir().join(format!(
            "factory-review-prompt-{}-criterion",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("tmp dir");
        std::fs::write(dir.join("correctness.md"), "ROLE TEXT\n").expect("role file");

        // Hand-built body: exactly what `assemble_plan_md` emits with zero
        // criterion checks, plus the plan row the prompt binds.
        let body = "# T\n\n## Plan\n\nsum\n\n## Scope\n\n- `src/**`\n\n\
                    ## Protected paths declared\n\n- none\n\n\
                    ## Acceptance criteria\n\n- green\n";
        let plan = PlanRow {
            id: 1,
            hash: "deadbeef".into(),
            body: body.into(),
            tier: "Tier2".into(),
            scope_paths: vec![],
            protected_path_decls: vec![],
        };
        // The demo fixture carries no [repos.modulation] => dark.
        assert!(!gates::GatePolicy::of(cfg).enabled, "demo fixture is dark");
        let dark = reviewer_prompt(
            cfg,
            &dir,
            AgentRole::CorrectnessReviewer,
            &plan,
            "sha123",
            RiskTier::Tier2,
            "",
            gates::GatePolicy::dark(),
        )
        .expect("dark prompt");
        // Byte-exact shape of a DARK repo's reviewer prompt: base + the
        // orchestrator constraint block + the plan + the criteria, and
        // NOTHING else — no verdict-gate contract rides a prompt whose
        // gates never run (item 1: prompt-induced drift is measured, never
        // injected). This pin IS the dark guarantee.
        let dark_expected = format!(
            // The base file ends `\n`; the constraint block starts `\n\n` —
            // three newlines between them is the exact shape.
            "ROLE TEXT\n\n\n## Round constraints (orchestrator-owned)\n\
             - frozen head SHA: `sha123` — `/work` is checked out at exactly this commit.\n\
             - judge `git diff master...sha123` plus full-file reads of every touched file.\n\
             - the verdict MUST echo `head_sha` = `sha123`; a verdict citing anything else is discarded (8A §1.4).\n\
             - `/work` is READ-ONLY: review changes nothing, commits nothing.\n\
             - the review guide is mounted read-only at `/review-guide`; apply its README path map and name the docs applied, or write `no area doc matched` in the summary.\n\
             - tier: `Tier2`.\n\
             \n## Approved plan (hash `deadbeef`)\n\n{body}\n\
             \n## Acceptance criteria\n\n- green\n"
        );
        assert_eq!(dark, dark_expected);
        assert!(
            !dark.contains("Verdict evidence gates"),
            "a dark prompt never teaches the gate contract"
        );

        // Evidence appends after the criteria, still no rules (dark).
        let evidence = "- green\n  check: cargo test\n  recorded: PASS (exit 0)\n";
        let dark_with = reviewer_prompt(
            cfg,
            &dir,
            AgentRole::CorrectnessReviewer,
            &plan,
            "sha123",
            RiskTier::Tier2,
            evidence,
            gates::GatePolicy::dark(),
        )
        .expect("dark prompt with evidence");
        assert_eq!(
            dark_with,
            format!(
                "{dark_expected}\n## Criterion checks (orchestrator-executed evidence)\n{evidence}"
            )
        );

        // Enabled (shadow or live): the gate-rules block closes the prompt,
        // and evidence appends between the criteria and the rules.
        let enabled = gates::GatePolicy {
            enabled: true,
            shadow: true,
        };
        let lit = reviewer_prompt(
            cfg,
            &dir,
            AgentRole::CorrectnessReviewer,
            &plan,
            "sha123",
            RiskTier::Tier2,
            "",
            enabled,
        )
        .expect("enabled prompt");
        assert_eq!(
            lit,
            format!("{dark_expected}{}", gates::REVIEWER_GATE_RULES)
        );
        let lit_with = reviewer_prompt(
            cfg,
            &dir,
            AgentRole::CorrectnessReviewer,
            &plan,
            "sha123",
            RiskTier::Tier2,
            evidence,
            enabled,
        )
        .expect("enabled prompt with evidence");
        assert_eq!(
            lit_with,
            format!(
                "{dark_expected}\n## Criterion checks (orchestrator-executed evidence)\n{evidence}{}",
                gates::REVIEWER_GATE_RULES
            )
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- P1.3: the user-testing validator joins the round ----

    /// Quad registry: the shipped reviewer list plus `user-testing` as the
    /// last entry (the discordmod opt-in shape), with real registry/egress
    /// values so the launch-shape test pins the egress list.
    const QUAD_REVIEWER_REGISTRY: &str = r#"
[[repos]]
name = "quad"
github = { owner = "octo", repo = "quad" }
checkout = "/c"
base_branch = "master"
runner_image = "img"
checks = []
protected_paths = []
env_allowlist = []
worktrees_root = "/w"
required_checks = []
reviewers = ["correctness", "security", "maintainability", "user-testing"]
registries = ["crates.io"]
egress_allow = ["192.168.0.172:8080"]
secrets = []
"#;

    fn quad_store(tag: &str) -> (Store, std::path::PathBuf) {
        let path = std::env::temp_dir().join(format!(
            "factory-review-p13-{}-{}.sqlite3",
            std::process::id(),
            tag
        ));
        let _ = std::fs::remove_file(&path);
        (Store::open(&path).expect("open"), path)
    }

    fn quad_clean(path: &std::path::Path) {
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    fn quad_cfg() -> RepoConfig {
        use factory_core::repo::parse_registry;
        let repos = parse_registry(QUAD_REVIEWER_REGISTRY).expect("registry parses");
        repos
            .iter()
            .find(|r| r.name == "quad")
            .expect("quad entry")
            .clone()
    }

    /// The `FACTORY_OMP_*` fixture env for the launch-shape tests:
    /// `agent_mounts` stages the omp config files from these knobs (the
    /// flow.rs issue #38 shape). The shared `MOUNTS_ENV_GUARD` keeps a
    /// concurrent test's fixture env from being deleted under this read.
    fn ut_env_fixtures(dir: &std::path::Path) {
        use std::os::unix::fs::PermissionsExt;
        let cfg_src = dir.join("cfg-src.yml");
        let models_src = dir.join("models-src.yml");
        std::fs::write(&cfg_src, "providers: fixture\n").expect("cfg");
        std::fs::write(&models_src, "models: fixture\n").expect("models");
        std::fs::set_permissions(&cfg_src, std::fs::Permissions::from_mode(0o600))
            .expect("cfg mode");
        std::fs::set_permissions(&models_src, std::fs::Permissions::from_mode(0o600))
            .expect("models mode");
        std::env::set_var("FACTORY_OMP_CONFIG", &cfg_src);
        std::env::set_var("FACTORY_OMP_MODELS", &models_src);
    }

    fn ut_clear_env() {
        std::env::remove_var("FACTORY_OMP_CONFIG");
        std::env::remove_var("FACTORY_OMP_MODELS");
    }

    #[test]
    fn the_user_testing_reviewer_drives_the_same_round() {
        // P1.3: `required_roles` maps the registry list through
        // `AgentRole::from_name`, so "user-testing" listed LAST becomes a
        // fourth required approval at Tier 2/3 while Tier 1's
        // `truncate(1)` keeps correctness-first semantics. The dispatch
        // list = the roles without a verdict row for THIS head; each
        // verdict shrinks the pending set by exactly that role.
        let cfg = quad_cfg();
        let (store, path) = quad_store("dispatch");
        let id = store.create_task("quad review", "quad").expect("create");
        let sha = "b".repeat(40);
        let mut sink = std::io::sink();
        let roles = required_roles(&cfg, RiskTier::Tier2, &mut sink).expect("roles");
        assert_eq!(
            roles.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>(),
            ["correctness", "security", "maintainability", "user-testing"],
            "the registry list drives the round, in order"
        );
        assert_eq!(roles[3].1, AgentRole::UserTester);
        let pending = |store: &Store| -> Vec<String> {
            roles
                .iter()
                .filter(|(n, _)| !role_verdict_recorded(store, id, &sha, n).expect("verdict read"))
                .map(|(n, _)| n.clone())
                .collect()
        };
        assert_eq!(
            pending(&store),
            vec![
                "correctness".to_string(),
                "security".to_string(),
                "maintainability".to_string(),
                "user-testing".to_string()
            ],
            "a fresh round dispatches all four concurrently"
        );
        store
            .record_verdict(id, "run-c", "correctness", &sha, true)
            .expect("verdict");
        assert_eq!(
            pending(&store),
            vec![
                "security".to_string(),
                "maintainability".to_string(),
                "user-testing".to_string()
            ],
            "one verdict shrinks the pending set by exactly that role"
        );
        let t1: Vec<String> = required_roles(&cfg, RiskTier::Tier1, &mut sink)
            .expect("tier1")
            .into_iter()
            .map(|(n, _)| n)
            .collect();
        assert_eq!(
            t1,
            vec!["correctness".to_string()],
            "tier 1 truncates to the first reviewer — user-testing never \
             rides a Tier 1 head"
        );
        quad_clean(&path);
    }

    #[test]
    fn merge_ready_waits_for_the_user_testing_approval() {
        // `present_ready` gates on the SAME `required_roles` list the
        // round dispatched: the three incumbent approvals are NOT enough —
        // the missing user-testing verdict keeps the head un-presentable
        // (8A §3: a missing verdict is not an approval), and the approval
        // recorded for THIS sha is what flips the gate. `readiness`
        // (factory-verify) is untouched: the predicate gained one more
        // required approval, nothing else moved.
        let cfg = quad_cfg();
        let (store, path) = quad_store("ready");
        let id = store.create_task("ready quad", "quad").expect("create");
        let sha = "e".repeat(40);
        let evs: Vec<(TaskEvent, String)> = vec![
            (
                TaskEvent::PlanningStarted {
                    run_id: "r1".into(),
                },
                format!("p13r:plan:{id}"),
            ),
            (
                TaskEvent::PlanGenerated {
                    plan_version_id: 1,
                    hash: "h".into(),
                    tier: RiskTier::Tier2,
                },
                format!("p13r:gen:{id}:1"),
            ),
            (
                TaskEvent::PlanApproved {
                    plan_version_id: 1,
                    actor: "human".into(),
                },
                format!("p13r:appr:{id}:1"),
            ),
            (
                TaskEvent::ImplementationStarted {
                    run_id: format!("factory-task{id}-implementer-1"),
                },
                format!("p13r:impl:{id}"),
            ),
            (
                TaskEvent::PrCreated {
                    pr_number: 26,
                    head_sha: sha.clone(),
                },
                format!("pr:{id}:26"),
            ),
            (
                TaskEvent::CiStarted {
                    head_sha: sha.clone(),
                },
                format!("p13r:ci:{id}:{sha}"),
            ),
            (
                TaskEvent::ReviewStarted {
                    head_sha: sha.clone(),
                },
                format!("p13r:rev:{id}:{sha}"),
            ),
            (
                TaskEvent::FindingsConsolidated {
                    head_sha: sha.clone(),
                    blocking: 0,
                },
                format!("p13r:cons:{id}:{sha}"),
            ),
        ];
        for (e, k) in &evs {
            store.record(id, e, k).expect("walk");
        }
        assert_eq!(
            store.project(id).expect("project").state,
            TaskState::AwaitingMerge
        );
        let mut sink = std::io::sink();
        let required: Vec<String> = required_roles(&cfg, RiskTier::Tier2, &mut sink)
            .expect("roles")
            .into_iter()
            .map(|(n, _)| n)
            .collect();
        assert_eq!(
            required,
            vec![
                "correctness".to_string(),
                "security".to_string(),
                "maintainability".to_string(),
                "user-testing".to_string()
            ],
            "the required set is the registry list, user-testing included"
        );
        for (run, role) in [
            ("run-c", "correctness"),
            ("run-s", "security"),
            ("run-m", "maintainability"),
        ] {
            store
                .record_verdict(id, run, role, &sha, true)
                .expect("verdict");
        }
        let required_approved = || {
            store
                .reviewers_approved(id, &sha, &required)
                .expect("required")
        };
        assert!(
            !required_approved(),
            "the three incumbent approvals hold no gate over the fourth"
        );
        // merge_ready, exactly the `present_ready` predicate over that
        // boolean (green CI, no blocking findings, no escalations).
        let ready = |approved: bool| {
            readiness(
                sha.clone(),
                true,
                true,
                approved,
                store.open_blocking_count(id, &sha).expect("blocking"),
                store.pending_security_escalations(id).expect("escalations"),
            )
            .ready()
        };
        assert!(
            !ready(required_approved()),
            "merge_ready stays false while the user-testing verdict is missing"
        );
        store
            .record_verdict(id, "run-u", "user-testing", &sha, true)
            .expect("u");
        assert!(
            required_approved(),
            "ALL four required approved THIS sha now holds"
        );
        assert!(
            ready(required_approved()),
            "the user-testing approval for THIS sha flips merge_ready"
        );
        quad_clean(&path);
    }

    #[test]
    fn user_tester_launch_is_readonly_build_capable_and_credential_free() {
        use crate::flow::MOUNTS_ENV_GUARD;
        use factory_exec::EgressSource;
        let _guard = MOUNTS_ENV_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!(
            "factory-review-p13-{}-utlaunch",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        ut_env_fixtures(&dir);
        let cfg = quad_cfg();
        let worktree = std::path::Path::new("/w/quad/task-9");
        let launch = user_tester_launch(
            &cfg,
            &dir.join("traces"),
            9,
            worktree,
            "user-testing",
            3,
            Some("192.168.0.126:8088"),
        )
        .expect("launch");
        ut_clear_env();
        // Frozen-head READ-ONLY worktree: the tester changes nothing.
        assert!(launch.worktree_readonly);
        assert_eq!(launch.worktree, worktree);
        // Both cargo cache volumes: registry + target. Builds write only
        // to the target volume (`agent_env` pins CARGO_TARGET_DIR to it).
        let vols: Vec<(String, String)> = launch
            .cache_volumes
            .iter()
            .map(|v| (v.name.clone(), v.container.to_string_lossy().into_owned()))
            .collect();
        assert!(
            vols.contains(&(
                "factory-quad-cargo-registry".into(),
                "/usr/local/cargo/registry".into()
            )),
            "{vols:?}"
        );
        assert!(
            vols.contains(&("factory-quad-target".into(), "/tmp/omp-target".into())),
            "{vols:?}"
        );
        // Registry + model egress: the FULL registry list rides (the
        // tester builds), plus the one RuntimeLlm destination.
        assert_eq!(launch.network, NetworkPolicy::GithubOnly);
        assert!(
            launch
                .egress
                .iter()
                .any(|e| e.destination == "192.168.0.126:8088"
                    && e.source == EgressSource::RuntimeLlm),
            "{:?}",
            launch.egress
        );
        assert!(
            launch
                .egress
                .iter()
                .any(|e| e.destination == "crates.io" && e.source == EgressSource::Registry),
            "{:?}",
            launch.egress
        );
        assert!(
            launch.egress.iter().any(
                |e| e.destination == "192.168.0.172:8080" && e.source == EgressSource::Registry
            ),
            "{:?}",
            launch.egress
        );
        // NO review-guide mount: black-box role, the guide is a code-doc map.
        assert!(
            !launch
                .mounts
                .iter()
                .any(|m| m.container == std::path::Path::new("/review-guide")),
            "{:?}",
            launch.mounts
        );
        // The checkout identity mounts ride (RO base — `rev-parse`/`diff`
        // sanity, nothing writable).
        assert!(launch
            .mounts
            .iter()
            .any(|m| m.repo_store && m.read_only && m.host == cfg.checkout));
        // No credential-shaped env: exactly the agent_env pair for a cargo
        // repo; DEFAULT_ENV and these merge at `build_spec`, and no name
        // here is credential-shaped.
        let env_names: Vec<&str> = launch
            .env_assignments
            .iter()
            .map(|(k, _)| k.as_str())
            .collect();
        assert_eq!(env_names, vec!["CARGO_TARGET_DIR", "GIT_TERMINAL_PROMPT"]);
        for name in &env_names {
            let up = name.to_ascii_uppercase();
            assert!(
                !up.contains("TOKEN") && !up.contains("SECRET") && !up.contains("KEY"),
                "credential-shaped env name {name}"
            );
        }
        // Container-name convention: cancel handle + trace stem.
        assert_eq!(launch.container_name, "factory-task9-user-testing-3");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn user_tester_prompt_carries_constraints_but_neither_diff_nor_guide() {
        let dir = std::env::temp_dir().join(format!(
            "factory-review-p13-{}-utprompt",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        std::fs::write(dir.join("user-testing.md"), "# fixture user-testing role\n")
            .expect("prompt");
        let plan = PlanRow {
            id: 1,
            hash: "h1".into(),
            body: "do the thing\n\n## Acceptance criteria\n\n- app builds\n- api answers /health\n"
                .into(),
            tier: "Tier2".into(),
            scope_paths: vec![],
            protected_path_decls: vec![],
        };
        let sha = "c".repeat(40);
        let prompt = user_tester_prompt(
            &dir,
            AgentRole::UserTester,
            &plan,
            &sha,
            RiskTier::Tier2,
            gates::GatePolicy::dark(),
        )
        .expect("prompt");
        // The base role prompt rides first.
        assert!(prompt.starts_with("# fixture user-testing role\n"));
        // Frozen-SHA constraint, echo requirement, RO-worktree build note.
        assert!(
            prompt.contains(&format!("frozen head SHA: `{sha}`")),
            "{prompt}"
        );
        assert!(
            prompt.contains(&format!("echo `head_sha` = `{sha}`")),
            "{prompt}"
        );
        assert!(prompt.contains("/work` is READ-ONLY"), "{prompt}");
        assert!(prompt.contains("CARGO_TARGET_DIR"), "{prompt}");
        // Tier + plan body + the acceptance-criteria block.
        assert!(prompt.contains("tier: `Tier2`"), "{prompt}");
        assert!(prompt.contains("do the thing"), "{prompt}");
        assert!(prompt.contains("## Acceptance criteria"), "{prompt}");
        assert!(prompt.contains("- app builds"), "{prompt}");
        assert!(prompt.contains("- api answers /health"), "{prompt}");
        // The diff-review and review-guide lines are the code reviewer's:
        // the black-box role gets neither.
        assert!(!prompt.contains("git diff"), "{prompt}");
        assert!(!prompt.contains("/review-guide"), "{prompt}");
        // Item 1: a dark user-tester prompt never teaches the gate contract.
        assert!(!prompt.contains("Verdict evidence gates"), "{prompt}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn role_launch_and_prompt_branches_user_testing_from_the_code_reviewers() {
        // The ONE branch point both dispatch sites route through:
        // UserTester gets the build-capable launch + black-box prompt;
        // every other role keeps today's reviewer pair (guide mount, no
        // cache volumes, diff instruction).
        use crate::flow::MOUNTS_ENV_GUARD;
        let _guard = MOUNTS_ENV_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!(
            "factory-review-p13-{}-utbranch",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        ut_env_fixtures(&dir);
        std::fs::write(dir.join("user-testing.md"), "# ut fixture\n").expect("ut prompt");
        std::fs::write(dir.join("correctness.md"), "# cr fixture\n").expect("cr prompt");
        let cfg = quad_cfg();
        let worktree = std::path::Path::new("/w/quad/task-9");
        let plan = PlanRow {
            id: 1,
            hash: "h1".into(),
            body: "plan body".into(),
            tier: "Tier2".into(),
            scope_paths: vec![],
            protected_path_decls: vec![],
        };
        let sha = "f".repeat(40);
        let (launch, prompt) = role_launch_and_prompt(
            &cfg,
            &dir,
            &dir.join("traces"),
            9,
            worktree,
            "user-testing",
            AgentRole::UserTester,
            1,
            &plan,
            &sha,
            RiskTier::Tier2,
            "",
            None,
            gates::GatePolicy::of(&cfg),
        )
        .expect("user-testing branch");
        assert_eq!(launch.container_name, "factory-task9-user-testing-1");
        assert!(!launch.cache_volumes.is_empty(), "the tester builds");
        assert!(!prompt.contains("/review-guide"), "{prompt}");
        assert!(!prompt.contains("git diff"), "{prompt}");
        let (launch, prompt) = role_launch_and_prompt(
            &cfg,
            &dir,
            &dir.join("traces"),
            9,
            worktree,
            "correctness",
            AgentRole::CorrectnessReviewer,
            1,
            &plan,
            &sha,
            RiskTier::Tier2,
            "",
            None,
            gates::GatePolicy::of(&cfg),
        )
        .expect("correctness branch");
        assert_eq!(launch.container_name, "factory-task9-correctness-1");
        assert!(
            launch.cache_volumes.is_empty(),
            "code reviewers compile nothing"
        );
        assert!(launch
            .mounts
            .iter()
            .any(|m| m.container == std::path::Path::new("/review-guide")));
        assert!(prompt.contains("git diff"), "{prompt}");
        assert!(prompt.contains("/review-guide"), "{prompt}");
        ut_clear_env();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
