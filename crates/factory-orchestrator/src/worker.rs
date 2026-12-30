//! The daemon worker (docs/specs/12A): poll -> claim by lease -> recover ->
//! dispatch -> release, forever. Truth is the event log; a restarted daemon
//! rebuilds everything from the store, so `tick` is a pure decision over
//! stored evidence (`plan_for_task`) plus bookkeeping (`recovery_appends`,
//! `stop_bookkeeping`) that tests run without docker or GitHub. The side
//! effects themselves (`drive_implementation`, container removal) stay
//! integration-tested against live infrastructure.
//!
//! Lease expiry means RESUMABLE, never failure: recovery appends
//! `LeaseExpired` + `AgentRunInterrupted` — both state identities — and the
//! next dispatch resumes the same step. `factory stop` (graceful or forced)
//! parks every task; only the way runs END differs (12A §9). A stop request
//! that lands WHILE a drive is in flight is consumed by that drive's own
//! heartbeat/stop-watcher thread: graceful waits out the drain, force kills
//! the task's unfinished runs immediately — the post-drive mapping then
//! dedups against the watcher's appends (`interrupt:{run_id}`).

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use chrono::{DateTime, NaiveDate, TimeDelta, Utc};

use factory_agent::pr_agent::PrAgentCfg;
use factory_agent::{AgentRole, OmpAdapter, RuntimeError};
use factory_core::event::{
    outcome_dedup_key, EscalationReason, FailureKind, InterruptReason, OutcomeRegressionKind,
    Recorded, TaskEvent,
};
use factory_core::repo::{find, load_settings, schedulable, RepoConfig, Settings};
use factory_core::state::{TaskState, TransitionError};
use factory_exec::DockerSandbox;
use factory_git::SyncOutcome;
use factory_github::{detect_outcome_regression, GitHub};
use factory_store::NOTIFY_FOREMAN_SILENT;
use factory_store::{RunRow, RunStatusName, Store, StoreError, TaskRow};

use crate::flow::{
    drive_implementation, planner_once, yolo_approve, Deps, FlowError, PlannerCycle, StepOutcome,
    MAX_PLAN_CYCLES,
};
use crate::gates;
use crate::review::{drive_review_cycle, observe_merge, spot_audit_pass, PrPoll};

/// Lease heartbeat cadence while a drive is in flight (12A §4).
const HEARTBEAT_SECS: u64 = 15;
/// Knob defaults; the env names are the daemon's whole configuration
/// surface besides the registry (the DB path is resolved CLI-side).
const DEFAULT_POLL_SECS: u64 = 15;
const DEFAULT_LEASE_TTL_SECS: i64 = 60;
const DEFAULT_DRAIN_SECS: u64 = 300;
/// Housekeeping cadence (12A §11): the docker-hygiene sweep — stopped and
/// orphaned `factory-task*` containers, dangling images — runs the first
/// pass at boot (boot is where the previous daemon life's orphans
/// concentrate) and at most this often after that. Hourly: a task
/// container orphaned by a crash burns at most one hour of host compute,
/// and a rebuild streak strands at most one hour of dangling-image bytes.
const DEFAULT_CLEANUP_SECS: u64 = 3600;
/// The self-deploy restart sentinel (M6 P1, 13A §3): the durable record that
/// a merged factory PR is waiting to be deployed. The daemon owns neither
/// its image build nor its recreate, so the sentinel does not claim to make
/// the merge live — it claims what the daemon CAN do: refuse to be mid-run
/// when the restart happens. A factory-repo `Merged` writes this file; the
/// first lease-idle tick exits the loop; the compose `restart:
/// unless-stopped` policy (`compose.yaml:11`) brings a container back, and
/// that boot consumes the sentinel before its first lease claim — never lost,
/// never replayed. The merge itself is live only when the human folds the
/// image forward (`make daemon`): `docker restart` reuses the container's
/// image ID, so a policy restart re-runs the OLD binary (M6 review round 2,
/// finding 1). The env knob is the test/operator override ladder, same shape
/// as every other daemon path.
const DEFAULT_RESTART_SENTINEL: &str = "/var/lib/factory/restart-requested";
/// Checkout-sync cadence (13A §1, owner directive 2026-12-10): the
/// daemon loop's throttled per-repo interval for keeping every registered
/// checkout's local base branch at `origin/<base>`. Five minutes: a merged
/// PR lands in the human's checkout within one poll-plus-throttle, and a
/// fetch/merge storm against a broken remote cannot repeat every tick.
const CHECKOUT_SYNC_SECS: u64 = 300;
/// The daemon's exit code when it leaves the loop for a restart (M6 P1):
/// `EX_TEMPFAIL` — "failed for a reason a later attempt may fix", which is
/// exactly what a pending deploy is. The restart MECHANISM is the compose
/// `unless-stopped` policy, which restarts on any code; 75 is the honest
/// voice in `docker inspect`/`docker events`, nothing more.
pub const DAEMON_RESTART_EXIT: i32 = 75;

/// 15A §9 liveness knobs (the daemon half of the foreman watchdog, see
/// [`Worker::check_foreman_liveness`]). The silence window is 3× the
/// foreman's default 60 s tick (§3.2): a foreman that misses three
/// heartbeats is silent, not late. The expected flag is compose's
/// declaration that the `factory-foreman` service exists at all
/// (`FACTORY_FOREMAN_EXPECTED=1`): without it nobody watches, and the
/// check is a single env read with zero DB traffic. Both are read per
/// check, not at boot — the same flip-without-restart discipline as the
/// `[settings]` re-read every tick (11A §2).
const FOREMAN_SILENT_SECS_DEFAULT: u64 = 180;
/// The dedup control key (factory-store `foreman_control`): set to the
/// alert's rfc3339 stamp when a staleness episode's ONE alert is
/// enqueued; the cleared value is "0". Present, non-empty, and not "0"
/// is the "already alerted for this episode" state — the store does not
/// dedup the enqueue itself, this flag is the episode dedup.
const FOREMAN_SILENT_ALERTED_KEY: &str = "foreman_silent_alerted";
/// The repo-routing ctx for task-less foreman alerts: the Discord bridge
/// routes a notification with no owning task by `ctx` as the repo name
/// (`channel_for(&row.repo)`), so the liveness alert lands in the
/// factory repo's own channel.
const FOREMAN_ALERT_CTX: &str = "factory";

/// Why `run_forever` left the poll loop. The distinction is operator-visible:
/// `Stopped` is a `factory stop` request (tasks parked for the next daemon),
/// `RestartRequested` is the self-deploy path (same store, same lease
/// discipline, new binary on the next boot).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DaemonExit {
    /// A stop request was consumed (12A §9).
    Stopped,
    /// The restart sentinel was honored at a lease-idle tick (M6 P1): exit
    /// with [`DAEMON_RESTART_EXIT`] and let the restart policy bring the
    /// merged code back.
    RestartRequested,
}

/// The lease-idle predicate for the restart gate (M6 P1): a task holds a
/// LIVE lease when it has an owner and an expiry that is not provably in the
/// past. The per-row predicate is [`crate::cleanup::lease_live`] — the
/// housekeeping sweep reads the same definition, so the gate and the sweep
/// can never disagree about whether a lease is live (12A §5).
fn any_live_lease(rows: &[TaskRow], now: DateTime<Utc>) -> bool {
    rows.iter().any(|row| crate::cleanup::lease_live(row, now))
}

/// The lease that defers the restart and will NOT resolve on its own: an
/// owner whose expiry is missing or unparseable. A real live lease expires
/// and the next tick fires; these wait for a human, so `run_forever` names
/// the row instead of letting the request stall in silence. The first such
/// row in store order, so the named task is deterministic.
fn unreadable_lease(rows: &[TaskRow]) -> Option<&TaskRow> {
    rows.iter().find(|row| {
        row.lease_owner.is_some()
            && row
                .lease_expires_at
                .as_deref()
                .is_none_or(|at| DateTime::parse_from_rfc3339(at).is_err())
    })
}

/// The line the poll loop prints for that row, extracted so the text is
/// pinned by a test rather than read in a loop body. Missing is not
/// unparseable: an owner row with NO expiry says the expiry is MISSING
/// (round-3 review on #14 — the old line printed `expiry ""` + "does not
/// parse" for it).
fn unreadable_lease_notice(row: &TaskRow) -> String {
    let owner = row.lease_owner.as_deref().unwrap_or("?");
    match row.lease_expires_at.as_deref() {
        None => format!(
            "daemon restart deferred: task {} (owner {}) holds a lease whose expiry is missing — a lease with a missing expiry is read as LIVE, so the restart waits for a human to clear that row; a `make daemon` deploys the merge meanwhile (13A §3)",
            row.id, owner
        ),
        Some(at) => format!(
            "daemon restart deferred: task {} (owner {}) holds a lease whose expiry {at:?} does not parse — an unreadable expiry is read as LIVE, so the restart waits for a human to clear that row; a `make daemon` deploys the merge meanwhile (13A §3)",
            row.id, owner
        ),
    }
}

#[derive(Debug, thiserror::Error)]
pub enum WorkerError {
    #[error("store: {0}")]
    Store(#[from] StoreError),
    #[error("flow: {0}")]
    Flow(#[from] FlowError),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("container: {0}")]
    Exec(#[from] factory_exec::ExecError),
    #[error("json codec: {0}")]
    Json(#[from] serde_json::Error),
    #[error("pr-agent config: {0}")]
    PrAgent(#[from] RuntimeError),
}

/// What one `tick` did, for logging and tests.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TickReport {
    /// Drivable tasks whose lease this worker took.
    pub claimed: usize,
    /// Tasks whose crashed attempt was recovered (bookkeeping appended).
    pub recovered: usize,
    /// Tasks driven through `drive_implementation` to a PR.
    pub pr_created: usize,
    /// Tasks parked awaiting plan approval (scope drift).
    pub parked: usize,
    /// Tasks escalated by the drive (loop cap / budget).
    pub escalated: usize,
    /// Drives that errored; their events were recorded, state parked as-is.
    pub failed: usize,
    /// Tasks left to a human or another lease holder.
    pub skipped: usize,
    /// Watch drives that found nothing to complete (CI pending, round open,
    /// head re-polled) — the steady state of the M3 loop between events.
    pub waiting: usize,
    /// Tasks whose PR the merge observer saw merged (`Merged` recorded, 12A).
    pub merged: usize,
    /// A stop request consumed mid-tick (Some(force)); the tick stopped
    /// early and `run_forever` exits after handling it.
    pub stop_requested: Option<bool>,
    /// Tasks parked as anomalous this tick (A3): the stored projection and
    /// the replay disagree, so the row is NOT scheduled until a human
    /// resolves the divergence (`factory verify` prints both sides).
    pub anomalous: usize,
}

/// The per-task decision, factored out of side effects so the whole policy
/// is testable against a temp store with no docker or GitHub.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskAction {
    /// Leave the task alone (human-parked state, or a live foreign lease).
    Skip(&'static str),
    /// Dispatch `drive_implementation` as-is.
    Drive,
    /// Run the M3 watch step (contract §7): `drive_review_cycle` for
    /// `PrOpen`/`ChecksAndReview`, `observe_merge` for `AwaitingMerge`.
    /// Watch steps are replay-idempotent, so a crashed watcher converges
    /// on re-watch with no events owed.
    Watch,
    /// Daemon-driven planning cycle (14A v2): a `Received`/`Planning` row
    /// is the daemon's kickoff — one planner cycle, parked on its outcome
    /// (`AskPending` / `PlanGenerated`), resumed when the human event
    /// (`Answered`, `ChangesRequested`) returns the row to `Planning`.
    Plan,
    /// Recovery bookkeeping first, then the planning cycle.
    RecoverThenPlan {
        previous_owner: Option<String>,
        orphans: Vec<String>,
    },
    /// Claim replaced evidence of a previous attempt: append the recovery
    /// events (`LeaseExpired` when `previous_owner` is set, one
    /// `AgentRunInterrupted` per orphan run) BEFORE driving (12A §5).
    RecoverThenDrive {
        previous_owner: Option<String>,
        orphans: Vec<String>,
    },
    /// Same recovery bookkeeping, then the watch step — a crashed watcher
    /// leaves orphaned reviewer runs, and its recovery appends apply just
    /// like the implementation drive's (12A §5).
    RecoverThenWatch {
        previous_owner: Option<String>,
        orphans: Vec<String>,
    },
}

/// Pure decision core of `tick`: drivable states are the daemon's — the
/// implementation half (`Approved`/`Implementing`) plus M3's PR watch
/// (`PrOpen`/`ChecksAndReview`/`AwaitingMerge`, contract §7); everything
/// else waits on a human. A successful claim over a FOREIGN lease is crash
/// evidence; unfinished run rows are orphans whether or not a lease changed
/// hands — and both are recovery, never failure. `previous_owner` is `None`
/// when the lease carried no foreign holder (a crashed same-owner is the
/// same recovery, minus the `LeaseExpired` append, whose dedup key needs a
/// previous owner).
pub(crate) fn drive_licensed(poll: PrPoll) -> bool {
    matches!(poll, PrPoll::NoPr | PrPoll::Open)
}

fn plan_for_task(
    state: TaskState,
    claimed: bool,
    lease_owner: Option<&str>,
    owner: &str,
    unfinished: &[String],
) -> TaskAction {
    let watch = matches!(
        state,
        TaskState::PrOpen | TaskState::ChecksAndReview | TaskState::AwaitingMerge
    );
    let plan = matches!(state, TaskState::Received | TaskState::Planning);
    if !matches!(
        state,
        TaskState::Approved
            | TaskState::Implementing
            | TaskState::PrOpen
            | TaskState::ChecksAndReview
            | TaskState::AwaitingMerge
            | TaskState::Received
            | TaskState::Planning
    ) {
        return TaskAction::Skip("awaiting a human or a later milestone");
    }
    if !claimed {
        return TaskAction::Skip("lease held elsewhere");
    }
    let foreign = lease_owner.filter(|o| *o != owner);
    if foreign.is_some() || !unfinished.is_empty() {
        let (previous_owner, orphans) = (foreign.map(str::to_string), unfinished.to_vec());
        return if watch {
            TaskAction::RecoverThenWatch {
                previous_owner,
                orphans,
            }
        } else if plan {
            TaskAction::RecoverThenPlan {
                previous_owner,
                orphans,
            }
        } else {
            TaskAction::RecoverThenDrive {
                previous_owner,
                orphans,
            }
        };
    }
    if watch {
        TaskAction::Watch
    } else if plan {
        TaskAction::Plan
    } else {
        TaskAction::Drive
    }
}

/// Which states' claims may launch a container: the implementation drive
/// plus the review-cycle watch (`PrOpen`/`ChecksAndReview` dispatch
/// reviewer rounds). `AwaitingMerge` watch is a pure GitHub poll and
/// `plan_for_task` Skips every other state without dispatching — none of
/// those spend the C5 claim-cap credit (see the walk in `tick`).
fn launch_eligible(state: TaskState) -> bool {
    matches!(
        state,
        TaskState::Approved
            | TaskState::Implementing
            | TaskState::PrOpen
            | TaskState::ChecksAndReview
            | TaskState::Received
            | TaskState::Planning
    )
}

/// 14A v2 daemon planning drive: one [`planner_once`] cycle, parked on its
/// outcome. `AskPending`/`PlanGenerated` are recorded here (the store
/// funnel enqueues the Discord packet inside the same transaction); the
/// human event that returns the row to `Planning` (`Answered`,
/// `ChangesRequested`) makes the next tick run the next cycle — the
/// planner never blocks on a human, the state machine does.
///
/// `apply` accepts `PlanningStarted` only from `Received`, and the plan
/// outcomes only from `Planning`. This is the single place the daemon
/// drive performs that move, so a fresh row can never receive a plan
/// event straight from `Received`.
fn ensure_planning_started(store: &Store, task_id: u64, attempt: u64) -> Result<bool, FlowError> {
    if store.project(task_id)?.state != TaskState::Received {
        return Ok(false);
    }
    let run_id = format!("factory-task{task_id}-planner-{attempt}");
    store.record(
        task_id,
        &TaskEvent::PlanningStarted {
            run_id: run_id.clone(),
        },
        &format!("planning_started:{task_id}:{run_id}"),
    )?;
    Ok(true)
}

fn drive_plan_cycle(
    cfg: &RepoConfig,
    d: &mut Deps,
    o: &mut dyn Write,
) -> Result<StepOutcome, FlowError> {
    let task_id = d.task_id;
    let attempt = d.store.next_attempt(task_id, "planner")?;
    // Same budget discipline as the interactive loop: planner cycles are
    // capped; exhaustion is a budget failure, which `apply` routes to
    // Escalated from `Planning`. The cap is per episode: every human
    // `EscalationResume` grants a fresh budget (task 43 — see
    // `planner_cycle_budget`). The cap-hit attempt is unique per episode
    // (the counter advances with the cycles each episode launches), so
    // the dedup key pins one event per real cap and a resumed row can
    // escalate again; a collided append (racing/replayed tick) appends
    // nothing and prints nothing.
    if attempt > planner_cycle_budget(&d.store.replay(task_id)?) {
        let appended = d.store.record(
            task_id,
            &TaskEvent::AgentRunFailed {
                run_id: format!("factory-task{task_id}-planner-{attempt}"),
                kind: FailureKind::BudgetExhaustion,
            },
            &format!("planner_budget:{task_id}:{attempt}"),
        )?;
        if appended {
            writeln!(o, "task {task_id}: planner cycle cap reached — escalated")?;
        }
        return Ok(StepOutcome::Escalated);
    }
    // `apply` takes the plan outcomes only from `Planning`: the interactive
    // loop recorded `PlanningStarted` before each cycle and the daemon
    // drive skipped it, so the first `PlanGenerated`/`AskPending` from a
    // fresh `Received` row was rejected ("Received cannot handle
    // PlanGenerated", task 43, 2026-12-14). Record the move here; a row
    // already in `Planning` (resume / re-plan cycle) is a no-op.
    ensure_planning_started(&d.store, task_id, attempt)?;
    let prompt = d.store.task_prompt(task_id)?;
    let transcript = d.store.task_answers(task_id).unwrap_or_default();
    let change_notes = last_changes_notes(&d.store, task_id)?;
    match planner_once(
        cfg,
        &prompt,
        &mut d.omp,
        &d.store,
        &d.prompts_dir,
        &d.traces_dir,
        d.llm_endpoint.as_deref(),
        task_id,
        attempt,
        &transcript,
        &change_notes,
    )? {
        PlannerCycle::Ask { run_id, questions } => {
            d.store.record(
                task_id,
                &TaskEvent::AskPending {
                    run_id: run_id.clone(),
                },
                &format!("ask_pending:{task_id}:{run_id}"),
            )?;
            let questions_body = questions
                .iter()
                .enumerate()
                .map(|(i, q)| format!("{}. {q}", i + 1))
                .collect::<Vec<_>>()
                .join("\n");
            let packet_title = format!(
                "Answer needed? Task {}: {} question(s)",
                task_id,
                questions.len()
            );
            let packet_body = format!("**Problem:** Planner needs {} answer(s) before it can plan.\n{questions_body}\n**Solution:** Reply in this thread (one answer per question); the daemon re-plans with them.", questions.len());
            let _ = d
                .store
                .enrich_answer_packet(task_id, &packet_title, &packet_body);
            writeln!(
                o,
                "task {task_id}: planner asked {} question(s) — parked",
                questions.len()
            )?;
            Ok(StepOutcome::Waiting)
        }
        PlannerCycle::Plan {
            body,
            hash,
            tier,
            scope_paths,
            acceptance_criteria,
            protected_path_decls,
            matrix_refusal,
            run_id,
            ..
        } => {
            // P2 complexity gate (modulation plan §3): a complex plan
            // without the `REQ-*` → check matrix. LIVE: record the
            // refusal, store NOTHING — the next tick re-plans (the attempt
            // counter spends the cycle budget via `planner_cycle_budget`;
            // `planner_once` injects the refusal note from the replay).
            // Shadow: record `refused: false` and the plan proceeds. Dark
            // never evaluates (`matrix_refusal` is None).
            if let Some(note) = matrix_refusal {
                let refused = gates::GatePolicy::of(cfg).live();
                d.store.record(
                    task_id,
                    &TaskEvent::VerdictGateRefused {
                        run_id: run_id.clone(),
                        gate: gates::GATE_PLAN.to_string(),
                        reason: note,
                        refused,
                    },
                    &format!("verdict_gate:{run_id}"),
                )?;
                if refused {
                    writeln!(
                        o,
                        "task {task_id}: plan refused by the complexity gate — re-planning"
                    )?;
                    return Ok(StepOutcome::Waiting);
                }
            }
            let plan_id = d.store.insert_plan_version(
                task_id,
                &hash,
                &body,
                tier,
                &scope_paths,
                &acceptance_criteria,
                &protected_path_decls,
            )?;
            d.store.record(
                task_id,
                &TaskEvent::PlanGenerated {
                    plan_version_id: plan_id,
                    hash,
                    tier,
                },
                &format!("plan_generated:{task_id}:{plan_id}"),
            )?;
            writeln!(
                o,
                "task {task_id}: plan v{plan_id} generated — awaiting approval"
            )?;
            Ok(StepOutcome::AwaitingPlanApproval)
        }
    }
}

/// The human's change notes for the current re-plan (14A v2): the latest
/// `ChangesRequested`'s notes, empty when none.
fn last_changes_notes(store: &Store, task_id: u64) -> Result<Vec<String>, FlowError> {
    let log = store.replay(task_id)?;
    let notes = log.iter().rev().find_map(|rec| match &rec.event {
        TaskEvent::ChangesRequested { notes, .. } if !notes.is_empty() => Some(notes.clone()),
        _ => None,
    });
    Ok(notes.into_iter().collect())
}

/// Which unfinished runs the stop must interrupt and account for: graceful
/// lets runs finish (nothing to book here — the drive closes its own rows),
/// force interrupts every in-flight run. Both park; neither fails a task
/// (12A §9), so this returns run handles, never failure events.
fn plan_stop(force: bool, unfinished: &[(u64, Vec<RunRow>)]) -> Vec<(u64, RunRow)> {
    if !force {
        return Vec::new();
    }
    unfinished
        .iter()
        .flat_map(|(task, runs)| runs.iter().map(move |r| (*task, r.clone())))
        .collect()
}

/// What the in-drive stop watcher does at one heartbeat, pure over the
/// consumed request (if any), the drive's elapsed time, the drain window,
/// and the driven task's unfinished runs. Graceful never kills (12A §9: the
/// drain IS the run finishing); past the drain cap it escalates to the same
/// force bookkeeping tick's post-drive rule applies (`elapsed > drain`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopAction {
    /// Nothing asked, or graceful with nothing left to drain: drive on.
    Wait,
    /// Graceful request inside the drain window: let the drive finish.
    Drain,
    /// Force asked — or graceful past the drain cap: kill every unfinished
    /// run of the driven task now (`plan_stop` + `stop_bookkeeping`). The
    /// unfinished set may be empty (the run row not launched yet, or already
    /// closed); then the kill pass is a no-op and re-runs are self-limiting,
    /// because closing rows is what empties the set.
    Kill,
}

fn stop_action(
    requested: Option<bool>,
    elapsed: Duration,
    drain: Duration,
    unfinished: &[RunRow],
) -> StopAction {
    match requested {
        None => StopAction::Wait,
        // An asked force is unconditional, whatever the clock or the rows.
        Some(true) => StopAction::Kill,
        // Drain overrun escalates to force, on the exact `elapsed > drain`
        // cap tick's post-drive rule uses.
        Some(false) if elapsed > drain => StopAction::Kill,
        Some(false) => {
            if unfinished.is_empty() {
                StopAction::Wait
            } else {
                StopAction::Drain
            }
        }
    }
}

/// What the in-drive stop watcher saw and did, reported to `tick` after the
/// drive returns. The stop request itself is a consumed row (`take_stop`
/// deletes it), so this report — not the store — is the only record of it.
#[derive(Debug, Clone, Copy, Default)]
struct DriveWatch {
    /// The stop request consumed during the drive, as asked.
    requested: Option<bool>,
    /// The watcher ran a force pass in-flight (asked force, or graceful past
    /// the drain cap).
    forced: bool,
    /// Unfinished runs it closed as interrupted while driving.
    killed: usize,
}

/// Lock that survives a panicking peer: the watcher thread only stores
/// `Copy` fields, so a poisoned report is still the truth to read.
fn shared<T>(cell: &Arc<Mutex<T>>) -> std::sync::MutexGuard<'_, T> {
    cell.lock().unwrap_or_else(|p| p.into_inner())
}

/// Append the recovery events for one claimed task: `LeaseExpired` (dedup
/// `lease_expired:{task}:{prev}:{old_expiry}`) then, per unfinished run,
/// close the row as interrupted — NOT failed — and append
/// `AgentRunInterrupted { ProcessExit { code: None } }` (dedup
/// `interrupt:{run_id}`). Every append is dedup-stable, so a second tick
/// after the same crash changes nothing. Returns the number of events
/// actually appended this call.
pub fn recovery_appends(
    store: &Store,
    task_id: u64,
    previous_owner: Option<&str>,
    old_expiry: &str,
    unfinished: &[RunRow],
    out: &mut impl Write,
) -> Result<usize, WorkerError> {
    let mut appended = 0;
    if let Some(prev) = previous_owner {
        if store.record(
            task_id,
            &TaskEvent::LeaseExpired {
                previous_owner: prev.to_string(),
            },
            &format!("lease_expired:{task_id}:{prev}:{old_expiry}"),
        )? {
            appended += 1;
            writeln!(
                out,
                "task {task_id}: took over an expired lease from {prev}"
            )?;
        }
    }
    for run in unfinished {
        store.finish_run(
            &run.run_id,
            RunStatusName::Interrupted,
            Some(&serde_json::to_string(&InterruptReason::ProcessExit {
                code: None,
            })?),
            run.trace_path.as_deref(),
            None,
            None,
        )?;
        if store.record(
            task_id,
            &TaskEvent::AgentRunInterrupted {
                run_id: run.run_id.clone(),
                reason: InterruptReason::ProcessExit { code: None },
            },
            &format!("interrupt:{}", run.run_id),
        )? {
            appended += 1;
            writeln!(
                out,
                "task {task_id}: run {} recorded interrupted (not failed)",
                run.run_id
            )?;
        }
    }
    Ok(appended)
}

/// Force-stop bookkeeping: every in-flight run closes as interrupted with
/// `Signaled` and its event (dedup `interrupt:{run_id}` — the same key
/// recovery uses, so a force-stop that races a crash lands once). No
/// failure event is recorded anywhere: parked is not failed (12A §9).
/// Container killing happens in the worker around this call, never inside.
pub fn stop_bookkeeping(
    store: &Store,
    tasks_with_runs: &[(u64, Vec<RunRow>)],
    out: &mut impl Write,
) -> Result<usize, WorkerError> {
    let mut appended = 0;
    let detail = serde_json::to_string(&InterruptReason::Signaled {
        signal: "SIGTERM".into(),
    })?;
    for (task_id, runs) in tasks_with_runs {
        for run in runs {
            store.finish_run(
                &run.run_id,
                RunStatusName::Interrupted,
                Some(&detail),
                run.trace_path.as_deref(),
                None,
                None,
            )?;
            if store.record(
                *task_id,
                &TaskEvent::AgentRunInterrupted {
                    run_id: run.run_id.clone(),
                    reason: InterruptReason::Signaled {
                        signal: "SIGTERM".into(),
                    },
                },
                &format!("interrupt:{}", run.run_id),
            )? {
                appended += 1;
                writeln!(
                    out,
                    "task {task_id}: run {} interrupted by force stop",
                    run.run_id
                )?;
            }
        }
    }
    Ok(appended)
}

/// The trailing streak of infrastructure faults in the replay log
/// (M4-review defect 8; round-2 item 4): `AgentRunFailed { kind:
/// Infrastructure }` AND `AgentRunInterrupted { reason: ProcessExit }` —
/// the launch-crash shape (docker killing the container, or the daemon's
/// exec dying with an open run row) is the same structural fault the bound
/// exists to stop; counting only the failed-event shape let a task
/// crash-loop forever with the streak resetting every tick. Any other
/// event — progress, an agent failure, a stop (`Signaled`), a run timeout,
/// a human touch — resets the count. Pure over the replay so the bound is
/// derived state, never a mutable counter that can drift from the log.
///
/// `ImplementationStarted` is NEUTRAL — neither counted nor a reset (task
/// 41, 2026-12-12/13): every retry drive records it before its fault
/// lands, so counting it as a reset pinned the streak at the pre-start
/// tail across 118 drives and `INFRA_FAULT_BOUND` never fired — the
/// silent spin the bound exists to stop. A drive's own start is the
/// retry, not progress; real progress (a PR, an approval, an answer, a
/// stop, a human touch) still cuts the tail.
pub fn infra_fail_streak(events: &[Recorded]) -> usize {
    let mut streak = 0;
    for rec in events.iter().rev() {
        match &rec.event {
            TaskEvent::AgentRunFailed {
                kind: FailureKind::Infrastructure,
                ..
            }
            | TaskEvent::AgentRunInterrupted {
                reason: InterruptReason::ProcessExit { .. },
                ..
            } => streak += 1,
            TaskEvent::ImplementationStarted { .. } => {}
            _ => break,
        }
    }
    streak
}

/// How many consecutive Infrastructure faults a task may retry in place
/// before the daemon stops treating it as transient and parks the task with
/// an `InfraFault` escalation packet. Below the bound a DNS blip or a
/// GitHub hiccup costs only the tick; at the bound the fault is structural
/// and must surface.
pub const INFRA_FAULT_BOUND: usize = 5;

/// The last replay seq (0 on an empty log) — the monotonic tail every
/// fault/park dedup key rides (round-2 item 4): a fault that repeats across
/// ticks must produce a NEW event each time (otherwise the streak can never
/// grow past the first), while a genuine duplicate replay of the same tick
/// collides and stays quiet.
pub(crate) fn replay_tail_seq(events: &[Recorded]) -> i64 {
    events.last().map(|r| r.seq).unwrap_or(0)
}

/// The planner cycle budget for ONE daemon planning episode (task 43,
/// 2026-12-18): `MAX_PLAN_CYCLES * 2` cycles, one fresh budget per human
/// `EscalationResume` in the row's log. The all-time cap this replaces
/// froze the attempt counter at the cap — the cap check precedes the
/// launch, so a resumed row never created the run rows that advance it —
/// and the budget event pinned on its dedup key: the resumed row re-hit
/// the spent cap every tick, the collided append never re-escalated, and
/// the row livelocked in `Planning` while the log claimed "escalated".
/// The resume is the human valve (the same discipline the infra bound
/// uses — resume cuts the streak); derived from the replay, never a side
/// counter.
pub fn planner_cycle_budget(events: &[Recorded]) -> u64 {
    let resumes = events
        .iter()
        .filter(|r| matches!(r.event, TaskEvent::EscalationResume))
        .count();
    MAX_PLAN_CYCLES * 2 * (1 + resumes as u64)
}

/// The bound check, after an Infrastructure failure was recorded: at/above
/// the streak bound, and only from a retry-in-place state (`Implementing` /
/// `ChecksAndReview` — the states whose `apply` arm treats Infrastructure
/// failures as in-place retries, so only they can spin), append
/// `Escalated { reason: InfraFault }` and write the decision packet. The
/// park key carries the streak AND the replay tail seq (round-2 item 4):
/// the previous cycle's spent `infra_bound:{id}:{streak}` key used to
/// collide after a resume, so cycle two appended nothing yet still wrote a
/// packet and printed "parked" over an UNPARKED row. Keyed on the tail,
/// every park cycle parks exactly at the bound; the packet and the log line
/// fire only when `record` actually appended (round-2 item 4).
pub fn enforce_infra_bound(
    store: &Store,
    task_id: u64,
    out: &mut impl Write,
) -> Result<(), WorkerError> {
    let events = store.replay(task_id)?;
    let streak = infra_fail_streak(&events);
    if streak < INFRA_FAULT_BOUND {
        return Ok(());
    }
    if !matches!(
        store.project(task_id)?.state,
        TaskState::Implementing | TaskState::ChecksAndReview
    ) {
        return Ok(());
    }
    let reason = EscalationReason::InfraFault;
    let appended = append_event(
        store,
        task_id,
        TaskEvent::Escalated { reason },
        &format!(
            "infra_bound:{task_id}:{streak}:{}",
            replay_tail_seq(&events)
        ),
        out,
    )?;
    if !appended {
        return Ok(());
    }
    let summary = escalation_summary(
        reason,
        &[format!(
            "persistent infrastructure fault: {streak} consecutive faults (AgentRunFailed(Infrastructure) or launch-crash interrupts)"
        )],
        &events,
    );
    store.write_escalation(task_id, "infra_fault", &summary)?;
    writeln!(
        out,
        "task {task_id}: infra-fault streak {streak} >= bound {INFRA_FAULT_BOUND} — parked Escalated (infra_fault)"
    )?;
    Ok(())
}

/// One infrastructure fault of one tick: the `AgentRunFailed {
/// Infrastructure }` event plus the bound check. The dedup key rides the
/// replay tail seq (round-2 item 4): the pre-launch shape (fault before any
/// run row exists — `attempts == 0`, run_id `prelaunch`) used to pin ONE
/// event forever under `infra_failed:{task}:prelaunch`, so every later tick
/// collided, the streak never grew past 1, and the task spun in place
/// indefinitely — the exact failure the bound exists to stop. With the
/// tail in the key each fault across ticks is a new event, the streak
/// grows, and the bound fires. (Re-running one crashed tick verbatim before
/// any append still can't happen: the fault itself advances the tail.)
fn record_infra_fault(
    store: &Store,
    task_id: u64,
    out: &mut impl Write,
) -> Result<(), WorkerError> {
    let attempts = store
        .next_attempt(task_id, "implementer")?
        .saturating_sub(1);
    let run_id = if attempts == 0 {
        "prelaunch".to_string()
    } else {
        format!("factory-task{task_id}-implementer-{attempts}")
    };
    let tail = replay_tail_seq(&store.replay(task_id)?);
    let key = format!("infra_failed:{task_id}:{run_id}:{tail}");
    // TERMINAL rows cannot carry fault events: `apply` rejects
    // `AgentRunFailed` from `Merged`/`Cancelled`/`Rejected`, so the append
    // below could only be refused as a Transition. Round-1 finding 6 took
    // the latch off that refusal (a rejected append is a benign race, not
    // an anomaly), but appending is still pointless: a transient GitHub/
    // docker fault sensed while observing a CLOSED row is a fault about
    // the transport, not about this row's state machine. Print the same
    // loud anomaly line (the print is the operator signal) and count
    // nothing — no append, no bound, no packet; the bound's state gate
    // could never park a terminal row anyway, and the probe paths'
    // throttles (the outcome observer's day-stamp, the spot auditor's
    // once-per-row set) already bound the retry rate, so skipping the
    // append carries no spin risk. The non-terminal tick path is
    // byte-for-byte unchanged: fault appended, streak grows, bound parks
    // at the limit.
    let state = store.project(task_id)?.state;
    if state.is_terminal() {
        writeln!(
            out,
            "task {task_id}: anomaly, event {key} rejected — {}",
            TransitionError::Terminal(state)
        )?;
        return Ok(());
    }
    append_event(
        store,
        task_id,
        TaskEvent::AgentRunFailed {
            run_id,
            kind: FailureKind::Infrastructure,
        },
        &key,
        out,
    )?;
    enforce_infra_bound(store, task_id, out)
}

/// The escalation decision packet (12A §10), exactly three sections,
/// derived entirely from the event log: what is still failing (the caller's
/// trigger lines), what was tried, and exactly one recommendation with the
/// reason enum that fired. `factory status` prints it; PR posting is M3.
pub fn escalation_summary(
    reason: EscalationReason,
    failing: &[String],
    events: &[Recorded],
) -> String {
    let reason_name = serde_json::to_string(&reason)
        .unwrap_or_default()
        .trim_matches('"')
        .to_string();
    let mut s = String::from("## 1. What is still failing\n");
    if failing.is_empty() {
        s.push_str("- (trigger detail unavailable; see the escalation event)\n");
    } else {
        for line in failing {
            s.push_str(&format!("- {line}\n"));
        }
    }
    s.push_str("\n## 2. What was tried\n");
    let mut plans = 0usize;
    let mut answers = 0usize;
    let mut changes = 0usize;
    let mut runs = Vec::new();
    let mut interrupts = Vec::new();
    let mut failures = Vec::new();
    let mut pr = None;
    let mut prior = Vec::new();
    let mut drift: Vec<String> = Vec::new();
    for rec in events {
        match &rec.event {
            TaskEvent::PlanGenerated { .. } => plans += 1,
            TaskEvent::Answered { .. } => answers += 1,
            TaskEvent::ChangesRequested { .. } => changes += 1,
            TaskEvent::ImplementationStarted { run_id } => runs.push(run_id.clone()),
            TaskEvent::AgentRunInterrupted { run_id, reason } => {
                interrupts.push(format!("{run_id} ({reason:?})"));
            }
            TaskEvent::AgentRunFailed { run_id, kind } => {
                failures.push(format!("{run_id} ({kind:?})"));
            }
            TaskEvent::PrCreated { pr_number, .. } => pr = Some(*pr_number),
            TaskEvent::ScopeDriftDetected { paths } => drift = paths.clone(),
            TaskEvent::Escalated { reason } => prior.push(format!("{reason:?}")),
            TaskEvent::BudgetExhausted { budget } => prior.push(format!("budget `{budget}`")),
            _ => {}
        }
    }
    let mut tried = Vec::new();
    if plans > 0 {
        tried.push(format!("{plans} plan version(s) generated"));
    }
    if answers > 0 {
        tried.push(format!("{answers} clarification round(s) answered"));
    }
    if changes > 0 {
        tried.push(format!("{changes} plan change request(s)"));
    }
    if !runs.is_empty() {
        tried.push(format!(
            "{} implementation run(s): {}",
            runs.len(),
            runs.join(", ")
        ));
        if runs.len() > 1 {
            tried.push(format!("{} fix batch(es)", runs.len() - 1));
        }
    }
    if !interrupts.is_empty() {
        tried.push(format!(
            "{} interrupted attempt(s) (not failures): {}",
            interrupts.len(),
            interrupts.join("; ")
        ));
    }
    if !failures.is_empty() {
        tried.push(format!(
            "{} failed run(s): {}",
            failures.len(),
            failures.join("; ")
        ));
    }
    if let Some(n) = pr {
        tried.push(format!("PR #{n} opened for the task branch"));
    }
    if !prior.is_empty() {
        tried.push(format!("prior escalations: {}", prior.join("; ")));
    }
    if tried.is_empty() {
        tried.push("(no prior attempts recorded in the log)".to_string());
    }
    for t in &tried {
        s.push_str(&format!("- {t}\n"));
    }
    s.push_str("\n## 3. Recommendation\n");
    let recommendation = match reason {
        EscalationReason::ScopeDriftUnresolved => format!(
            "narrow scope (proposed reduced scope_paths: drop the drifted paths [{}]) — reason: {reason_name}",
            drift.join(", ")
        ),
        EscalationReason::BudgetCap => {
            format!("abandon (`factory resume` with EscalationAbandon, then resubmit a smaller task) — reason: {reason_name}")
        }
        EscalationReason::ResultsGate => format!(
            "produce the missing result — open the PR for the task branch, then `factory escalate resume` (resume without a result re-parks); or `factory escalate abandon` to resubmit smaller, or `factory takeover` to drive by hand — reason: {reason_name}"
        ),
        EscalationReason::FactoryMergeGuard => {
            let task = events
                .first()
                .map(|r| r.task_id.to_string())
                .unwrap_or_else(|| "<task>".to_string());
            format!("confirm the merge (`factory merge-confirm {task}` or the packet button) — the daemon verifies the recorded head and closes the row; abandon rejects — reason: {reason_name}")
        }
        EscalationReason::LoopCap
        | EscalationReason::SecurityFinding
        | EscalationReason::ReviewerDisagreement => {
            format!("take over (`factory takeover`, HumanTakeover) — reason: {reason_name}")
        }
        EscalationReason::InfraFault => {
            format!("heal the environment (dns/docker/github/git), then `factory resume` with EscalationResume — reason: {reason_name}")
        }
        EscalationReason::PrClosedUnmerged => format!(
            "reopen the PR on GitHub (or push a replacement on the task branch), then `factory escalate resume` to continue the watch; `factory escalate abandon` rejects — reason: {reason_name}"
        ),
        EscalationReason::VerdictGate => format!(
            "fix the evidence the refusal above names (run the named checks, add the test covering the diff), then `factory escalate resume` to re-dispatch — or `factory takeover` to drive by hand — reason: {reason_name}"
        ),
    };
    s.push_str(&format!("- {recommendation}\n"));
    s
}

/// A3 actuator: the regulator latch (M4-review — a sensor without
/// corrective power is not a control loop). Every anomaly this daemon
/// sees — a rejected append in [`append_event`] or a projection-vs-replay
/// mismatch in `tick`'s verify pass — latches this flag ONCE and parks
/// the claiming loop: the daemon keeps ticking (trace sweeps, anomaly
/// prints, in-flight lease holders finish their step) but refuses to
/// claim or dispatch anything new until a human clears it. The latch is
/// deliberately process-local, born unlatched in `Worker::new`: nothing
/// clears it at runtime, so the human-clear path is
/// `resolve the row (factory verify) -> restart the daemon`, and a fresh
/// boot starts unlatched by construction — no store column, no drift.
/// The payload lock is poison-tolerant the same way `shared` treats the
/// drive report: an anomaly verdict must survive a panicking peer.
/// Module-internal since round-1 finding 6 took the latch off the append
/// surface: only `Worker::new` constructs it and only `tick`'s A3 verify
/// gate trips it.
#[derive(Debug, Default)]
pub(crate) struct Regulator {
    /// Set once by the first anomaly; never cleared in-process.
    latched: AtomicBool,
    /// The first anomaly's trigger sentence — names the triggering task
    /// and its dedup key / mismatch, and rides the escalation packet.
    first: Mutex<Option<String>>,
}

impl Regulator {
    fn latched(&self) -> bool {
        self.latched.load(Ordering::SeqCst)
    }

    /// The first trigger sentence, poison-tolerant (see `shared`).
    fn first(&self) -> Option<String> {
        self.first.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }
}

/// The regulator-fault escalation packet (12A §10 shape, exactly three
/// sections): the first trigger sentence verbatim, what the daemon did
/// about it, and the human-clear procedure. The reason string is the
/// stable `"regulator_fault"` — `EscalationReason` has no variant for it
/// and factory-core is frozen, and `write_escalation` takes `&str`.
fn regulator_fault_summary(trigger: &str) -> String {
    let mut s = String::from("## 1. What is still failing\n");
    s.push_str(&format!("- {trigger}\n"));
    s.push_str("\n## 2. What was tried\n");
    s.push_str(
        "- the daemon stopped trusting its own state machine: the anomaly print above is the evidence, and claiming is parked process-wide so no dispatch can act on a projection the replay disagrees with\n",
    );
    s.push_str("\n## 3. Recommendation\n");
    s.push_str("- run `factory verify <task>` to diff the stored projection against the event replay and resolve the row, then restart the daemon — the restart IS the human-clear path for the latch — reason: regulator_fault\n");
    s
}

/// The A8 overhead escalation packet (12A §10 shape, exactly three
/// sections). The reason string is the stable `"overhead_alert"` —
/// `EscalationReason` has no variant for it and factory-core is frozen,
/// and `write_escalation` takes `&str` (same accommodation as
/// `regulator_fault`). The packet anchors to the newest merged task, so
/// §1 names that carrier: the alert is daemon-wide and the anchoring row
/// is the carrier, not the culprit.
fn overhead_alert_summary(tier: &str, ratio: f64, max: f64, anchor: u64) -> String {
    let mut s = String::from("## 1. What is still failing\n");
    s.push_str(&format!(
        "- verification overhead on tier {tier}: {ratio:.1}x implementation tokens, ceiling {max} (carrier task {anchor})\n"
    ));
    s.push_str("\n## 2. What was tried\n");
    s.push_str(
        "- the daemon sensed the crossing from `overhead_stats` on its daily pass and printed the OVERHEAD-ALERT line; nothing was throttled — regulation unaffordable is a human decision, not a silent one\n",
    );
    s.push_str("\n## 3. Recommendation\n");
    s.push_str("- see docs/ops-quarterly.md: review the tier's reviewer/planner spend against its implementation cost, retune the registry `verification_overhead_ratio_max` knobs or the tiering itself — reason: overhead_alert\n");
    s
}

/// Trip the regulator latch: the FIRST anomaly flips the flag, records
/// its trigger sentence, prints the loud `REGULATOR-FAULT:` line (naming
/// the restart clear path) and writes exactly ONE escalation packet —
/// never one per tick. Later anomalies latch quietly: the flag is already
/// down and the first trigger is already the packet's evidence.
fn regulator_trip(
    store: &Store,
    reg: &Regulator,
    task_id: u64,
    trigger: String,
    out: &mut impl Write,
) -> Result<(), WorkerError> {
    if reg.latched.swap(true, Ordering::SeqCst) {
        return Ok(());
    }
    *reg.first.lock().unwrap_or_else(|p| p.into_inner()) = Some(trigger.clone());
    writeln!(
        out,
        "REGULATOR-FAULT: {trigger}; claiming parked for this daemon process — resolve the anomaly, then restart the daemon (a restart is the human-clear path)"
    )?;
    store.write_escalation(
        task_id,
        "regulator_fault",
        &regulator_fault_summary(&trigger),
    )?;
    Ok(())
}

/// Post-merge outcome sensing seam (M5 P2, 12A §2): everything the outcome
/// observer needs from the post-merge world, behind one call. `Ok(None)`
/// = looked, saw nothing; `Ok(Some((observed_sha, kind, summary)))` = the
/// regression commit, its structured classification (the event's `kind`
/// field, modulation plan P3 §9.7), and its one-line summary — the verbatim
/// payload of `TaskEvent::OutcomeRegression`; `Err` = the look itself failed
/// (transport, auth, API) — an infrastructure fault, never an anomaly.
/// The worker calls this only through the seam, so tests script answers
/// without a network.
pub trait OutcomeProbe {
    fn observe(
        &self,
        owner: &str,
        repo: &str,
        pr_number: u64,
        merged_at: DateTime<Utc>,
        watch_days: i64,
        now: DateTime<Utc>,
    ) -> Result<Option<(String, OutcomeRegressionKind, String)>, String>;
}

/// The production probe: the three reads the outcome heuristic is built
/// from — the PR's changed files, the commits landed since `merged_at`
/// (the merge commit itself comes back in that list; the detector drops
/// every commit at-or-before the merge timestamp), and the pure
/// [`detect_outcome_regression`] over both. The client is built from the
/// same resolved token bytes the worker's own `GitHub` cell holds, so the
/// observer sees exactly the credential the drives see.
pub struct GitHubOutcomeProbe {
    gh: GitHub,
}

impl GitHubOutcomeProbe {
    pub fn new(token: String) -> Self {
        Self {
            gh: GitHub::from_token(token),
        }
    }
}

impl OutcomeProbe for GitHubOutcomeProbe {
    fn observe(
        &self,
        owner: &str,
        repo: &str,
        pr_number: u64,
        merged_at: DateTime<Utc>,
        watch_days: i64,
        now: DateTime<Utc>,
    ) -> Result<Option<(String, OutcomeRegressionKind, String)>, String> {
        let pr_files = self
            .gh
            .pr_changed_files(owner, repo, pr_number)
            .map_err(|e| e.to_string())?;
        let commits = self
            .gh
            .commits_since(owner, repo, merged_at)
            .map_err(|e| e.to_string())?;
        // The detector's `is_revert` becomes the event's structured `kind`
        // here — the one place the boolean and the enum meet (factory-github
        // stays dependency-light; modulation plan P3 §9.7).
        Ok(
            detect_outcome_regression(&pr_files, merged_at, watch_days, &commits, now).map(
                |(sha, is_revert, summary)| {
                    let kind = if is_revert {
                        OutcomeRegressionKind::Revert
                    } else {
                        OutcomeRegressionKind::FollowUpFix
                    };
                    (sha, kind, summary)
                },
            ),
        )
    }
}

/// The environment half of one spot-audit pass: the four daemon-side
/// references every pass needs, bundled so the seam signature stays a
/// readable length. Pure argument plumbing — no behavior of its own.
pub struct SpotAuditEnv<'a> {
    pub cfg: &'a RepoConfig,
    pub store: &'a Store,
    pub ssh_key: &'a Path,
    pub known_hosts: &'a Path,
}

/// A4 spot-audit seam: everything the spot auditor needs to run ONE
/// reviewer-role pass over a frozen, already-merged SHA. `Ok((approved,
/// findings))` = the pass ran: its rows landed (run row, findings,
/// verdict) — informational bookkeeping that never touches the event log
/// or a task state; `Err` = the pass itself failed (launch, git, parse),
/// an infrastructure fault, never an anomaly, and the worker routes it to
/// [`record_infra_fault`] exactly like the outcome probe's `Err` arm. The
/// worker calls this only through the seam, so tests script reviewer
/// answers without docker or a network.
pub trait SpotAuditProbe {
    fn audit(
        &self,
        env: &SpotAuditEnv<'_>,
        task_id: u64,
        run_id: &str,
        role: &str,
        sha: &str,
        out: &mut dyn Write,
    ) -> Result<(bool, usize), String>;
}

/// The production pass: one reviewer container over the merged SHA through
/// the same launch/prompt/verdict machinery a gating round uses
/// ([`spot_audit_pass`]), just dispatched outside the round — its verdict
/// rides a `spot-audit-*` run id and nothing else changes.
pub struct ContainerSpotAudit {
    prompts_dir: PathBuf,
    traces_dir: PathBuf,
    llm_endpoint: Option<String>,
    gh_credential: String,
}

impl ContainerSpotAudit {
    pub fn new(
        prompts_dir: PathBuf,
        traces_dir: PathBuf,
        llm_endpoint: Option<String>,
        gh_credential: String,
    ) -> Self {
        Self {
            prompts_dir,
            traces_dir,
            llm_endpoint,
            gh_credential,
        }
    }
}

impl SpotAuditProbe for ContainerSpotAudit {
    fn audit(
        &self,
        env: &SpotAuditEnv<'_>,
        task_id: u64,
        run_id: &str,
        role: &str,
        sha: &str,
        _out: &mut dyn Write,
    ) -> Result<(bool, usize), String> {
        spot_audit_pass(
            env.cfg,
            env.store,
            env.ssh_key,
            env.known_hosts,
            &self.prompts_dir,
            &self.traces_dir,
            self.llm_endpoint.as_deref(),
            &self.gh_credential,
            task_id,
            run_id,
            role,
            sha,
        )
        .map_err(|e| e.to_string())
    }
}

/// The daemon: registry + store + GitHub client + deploy key, plus the
/// knobs (`FACTORY_POLL_SECS`, `FACTORY_LEASE_TTL_SECS`, `FACTORY_DRAIN_SECS`
/// and the same traces/prompts pick ladder the CLI `run` path uses).
/// `owner` is this daemon's lease identity: `daemon-{hostname}-{boot-nonce}`.
pub struct Worker {
    repos: Vec<RepoConfig>,
    store: Store,
    /// `GitHub` owns a private token with no accessor and the worker drives
    /// tasks one at a time inside `tick`, so the client is taken out for
    /// each `Deps` and put straight back — single-threaded by construction.
    gh: RefCell<GitHub>,
    /// M5 P2: the post-merge outcome observer's seam. Production is
    /// [`GitHubOutcomeProbe`] built from the same credential bytes the
    /// worker's `gh` cell was made from; tests script it (the network
    /// never enters a test).
    outcome_probe: Box<dyn OutcomeProbe>,
    /// Outcome throttle: at most one probe call per merged task per
    /// calendar day. Deliberately process-local, like the regulator latch:
    /// a restart re-checks each merged row once — harmless, because the
    /// `outcome:{task}:{sha}` dedup key makes a repeated observation a
    /// silent no-op (`record` false ⇒ no packet, no print). Entries are
    /// evicted when a row passes its watch window.
    outcome_seen: RefCell<HashMap<u64, NaiveDate>>,
    /// A4 spot-audit seam. Production is [`ContainerSpotAudit`] (the real
    /// reviewer container over the merged SHA); tests script it — the
    /// network and docker never enter a test.
    spot_audit: Box<dyn SpotAuditProbe>,
    /// A4 throttle: task ids whose `Merged` projection this process has
    /// already seen. The spot-audit counter only advances on NEWLY seen
    /// merges, so a steady-state daemon never re-counts or re-audits a
    /// closed row. Process-local, like the regulator latch and the
    /// outcome throttle: a restart re-observes each merged row once and
    /// re-arms the counter from zero — accepted and documented, because
    /// the audit's whole value is unpredictability, and a bounded
    /// duplicate audit per restart is invisible next to that.
    spot_audited: RefCell<HashSet<u64>>,
    /// A4 cadence counter: how many NEW merged rows this process has
    /// observed, one count across all tasks and repos. Every
    /// `cfg.spot_audit_every()`-th observation of a given repo's task
    /// triggers that task's audit. Approximate by design (process-local,
    /// restart resets); S3* cannot know where in the cycle a restarted
    /// daemon stands, which is exactly the unpredictability the audit is
    /// for.
    spot_merge_count: Cell<u64>,
    /// A8 throttle: the last calendar day the verification-overhead gate
    /// consulted `overhead_stats` (once per day, not once per tick).
    overhead_seen: RefCell<Option<NaiveDate>>,
    /// A8 dedup: which tiers already got today's `OVERHEAD-ALERT` (the
    /// gate is daily, but the dedup makes a re-tick on the stamped day —
    /// or a manual re-check — silent per tier).
    overhead_alerted: RefCell<HashMap<String, NaiveDate>>,
    ssh_key: PathBuf,
    known_hosts: PathBuf,
    prompts_dir: PathBuf,
    traces_dir: PathBuf,
    /// The PR-Agent advisory reviewer (contract §10): `Some` only when
    /// `FACTORY_PR_AGENT=true`; its container takes the token as env, so
    /// the CONTENT comes along too (resolved from the same ladder
    /// `resolve_gh` reads).
    pr_agent: Option<PrAgentCfg>,
    gh_token: String,
    /// The runtime model endpoint as a firewall destination (`host:port`
    /// stripped from `FACTORY_LLM_API_BASE`, 11A §2): the one
    /// `RuntimeLlm` egress entry every networked launch may declare.
    llm_endpoint: Option<String>,
    /// The daemon's GitHub credential CONTENT (the `resolve_token_content`
    /// ladder): a trace-redaction value (11A §6) and the pr-agent env
    /// credential. The daemon itself never hands it to task containers
    /// (2026-12-11 audit: no copied PAT in agent containers; the daemon
    /// pushes over the deploy key). An unreadable ladder is empty —
    /// advisory, never a launch credential either way.
    gh_credential: String,
    /// Where the registry text lives (`FACTORY_CONFIG` knob, then the
    /// staged path, then the workdir copy — the CLI's ladder, 11A §2).
    /// `tick` re-reads it through `load_settings` every pass, so a human
    /// flipping `[settings] self_modification` on disk takes effect on the
    /// next tick without a daemon restart; an unreadable file means every
    /// gate CLOSED, never a silent open.
    config_path: PathBuf,
    /// M6 P1: the self-deploy restart sentinel (see
    /// [`DEFAULT_RESTART_SENTINEL`]). Written by the merged hook for a
    /// factory-repo `Merged`, honored at the first lease-idle tick, consumed
    /// at boot by the NEW binary. A write failure is advisory (printed): a
    /// merged row is closed either way, and a failed sentinel costs one
    /// human `make daemon`, never a task.
    restart_sentinel: PathBuf,
    /// Latch for the boot consume of the sentinel (round-3 review on #14):
    /// set when `consume_restart_request` fails for a reason that is not
    /// absence (a directory at the path, a persistent unlink failure) and
    /// cleared by a fresh arm — the gate stays closed for the rest of the
    /// run, because a daemon that cannot clear its own restart flag must
    /// not exit-loop on it every tick under `restart: unless-stopped`. The
    /// sentinel stays on disk for the next boot to retry.
    restart_consume_failed: Cell<bool>,
    /// A3 actuator: the process-latched regulator fault (see [`Regulator`]).
    /// Latched by any anomaly surface — a rejected append in [`append_event`]
    /// or a projection-vs-replay mismatch in `tick`'s verify pass — and it
    /// parks this daemon's claiming loop until the process restarts (the
    /// human-clear path).
    regulator: Regulator,
    owner: String,
    poll_secs: u64,
    lease_ttl_secs: i64,
    drain_timeout_secs: u64,
    cleanup_secs: u64,
}

impl Worker {
    /// Knobs resolve from the environment with the pinned defaults; the DB
    /// path knob (`FACTORY_DB`) is consumed CLI-side when the store is
    /// opened, so the worker only ever receives an open store.
    pub fn new(
        repos: Vec<RepoConfig>,
        store: Store,
        gh: GitHub,
        ssh_key: PathBuf,
        known_hosts: PathBuf,
    ) -> Result<Worker, WorkerError> {
        let traces_dir = worker_dir(
            "FACTORY_TRACES_DIR",
            &["/var/lib/factory/traces", "factory-traces"],
            true,
        )?;
        let prompts_dir = worker_dir(
            "FACTORY_PROMPTS_DIR",
            &["/opt/factory/prompts", "prompts"],
            false,
        )?;
        // §10: the advisory reviewer exists only when the daemon opts in.
        // Its token is the file CONTENT from the same ladder `resolve_gh`
        // reads (the CLI's `--token-file`/env knob surface); an unreadable
        // ladder leaves the token empty and the pass skipped at dispatch —
        // advisory, like token minting, never a startup failure.
        let pr_agent = PrAgentCfg::from_env()?;
        // The credential ladder resolves once at boot: its bytes feed
        // the trace redactor (11A §6), the pr-agent env credential, and
        // the outcome probe's client — never a task container
        // (2026-12-11 audit). An unreadable ladder stays advisory.
        let gh_credential = resolve_token_content();
        let gh_token = if pr_agent.is_some() {
            gh_credential.clone()
        } else {
            String::new()
        };
        Ok(Worker {
            repos,
            store,
            gh: RefCell::new(gh),
            outcome_probe: Box::new(GitHubOutcomeProbe::new(gh_credential.clone())),
            outcome_seen: RefCell::new(HashMap::new()),
            spot_audit: Box::new(ContainerSpotAudit::new(
                prompts_dir.clone(),
                traces_dir.clone(),
                daemon_llm_endpoint(),
                gh_credential.clone(),
            )),
            spot_audited: RefCell::new(HashSet::new()),
            spot_merge_count: Cell::new(0),
            overhead_seen: RefCell::new(None),
            overhead_alerted: RefCell::new(HashMap::new()),
            ssh_key,
            known_hosts,
            prompts_dir,
            traces_dir,
            pr_agent,
            gh_token,
            llm_endpoint: daemon_llm_endpoint(),
            gh_credential,
            config_path: daemon_config_path(),
            restart_sentinel: daemon_restart_sentinel(),
            restart_consume_failed: Cell::new(false),
            regulator: Regulator::default(),
            owner: daemon_owner(),
            poll_secs: env_num("FACTORY_POLL_SECS", DEFAULT_POLL_SECS),
            lease_ttl_secs: env_num("FACTORY_LEASE_TTL_SECS", DEFAULT_LEASE_TTL_SECS),
            drain_timeout_secs: env_num("FACTORY_DRAIN_SECS", DEFAULT_DRAIN_SECS),
            cleanup_secs: env_num("FACTORY_CLEANUP_SECS", DEFAULT_CLEANUP_SECS),
        })
    }

    /// The poll loop: consume any stop request, run one tick, sleep.
    /// Exits cleanly when a stop request is consumed (12A §9); tasks stay
    /// parked in their stored states for the next daemon. Exits with
    /// [`DaemonExit::RestartRequested`] when the self-deploy sentinel is
    /// honored at a lease-idle tick (M6 P1) — same parked-task discipline,
    /// the caller exits [`DAEMON_RESTART_EXIT`] so the restart policy brings
    /// the merged binary back.
    pub fn run_forever(&self, out: &mut impl Write) -> Result<DaemonExit, WorkerError> {
        writeln!(
            out,
            "daemon {}: {} repo(s), poll {} s, lease ttl {} s, drain {} s",
            self.owner,
            self.repos.len(),
            self.poll_secs,
            self.lease_ttl_secs,
            self.drain_timeout_secs,
        )?;
        // M6 P1: consume a pending restart request at boot, BEFORE the
        // first lease claim. Deleting here is what makes the request
        // non-replayable (a stale sentinel would exit this healthy daemon
        // again at its first idle tick). It says nothing about whether THIS
        // boot carries the merged code — that is the image's business, and
        // only `make daemon` rebuilds it (13A §3, M6 review round 2 finding
        // 1): a policy restart reuses the container's image ID.
        self.consume_restart_request(out)?;
        // Round-2 review on #14: which unreadable-lease rows the operator has
        // already been told about, so the deferral line prints once per
        // blocking task instead of every poll (15 s).
        let mut reported_unreadable: HashSet<u64> = HashSet::new();
        // Checkout-sync throttle (13A §1): per-repo last-sync instants,
        // process-local like every other daemon latch. The first pass runs
        // before the first tick, so a boot picks up everything that landed
        // while the daemon was down; `tick` itself never syncs, so tests
        // and `factory tick` stay network-free by construction.
        let mut checkout_sync_at: HashMap<String, Instant> = HashMap::new();
        // Housekeeping throttle (12A §11): process-local like every other
        // daemon latch. The first pass runs before the first tick — boot is
        // where the previous daemon life's orphans concentrate.
        let mut last_cleanup: Option<Instant> = None;
        loop {
            if let Some(force) = self.store.take_stop()? {
                self.handle_stop(force, out)?;
                writeln!(out, "daemon {} stopped", self.owner)?;
                return Ok(DaemonExit::Stopped);
            }
            self.sync_checkouts(&mut checkout_sync_at, out)?;
            self.housekeeping(&mut last_cleanup, out)?;
            let report = self.tick(out)?;
            if report.stop_requested.is_some() {
                return Ok(DaemonExit::Stopped);
            }
            // M6 P1: the self-deploy exit, gated on LEASE IDLE. A factory
            // merge must not kill sibling runs: every repo's drives are
            // synchronous under a lease in this same loop, so an immediate
            // exit would cut a multi-hour discordmod implementer mid-run
            // (recovery re-attaches after boot, but re-attach is not free —
            // in-flight tool runs die). Deferred, never dropped: the
            // sentinel stays on disk until a tick finds zero live leases.
            let rows = self.store.all_tasks()?;
            if self.restart_is_due(&rows, Utc::now()) {
                writeln!(
                    out,
                    "daemon restart requested — merged factory change waits on an image fold-forward (`make daemon`, 13A §3); exiting at a lease-idle tick with {DAEMON_RESTART_EXIT}, the compose restart policy owns the restart (sentinel {})",
                    self.restart_sentinel.display(),
                )?;
                return Ok(DaemonExit::RestartRequested);
            }
            // A deferral caused by a lease the gate cannot READ never resolves
            // on its own — a real lease expires and the next tick fires — so
            // name the row once per blocking task rather than let the request
            // stall in silence (round-2 review on #14).
            if self.restart_armed() {
                if let Some(row) = unreadable_lease(&rows) {
                    if reported_unreadable.insert(row.id) {
                        writeln!(out, "{}", unreadable_lease_notice(row))?;
                    }
                }
            }
            thread::sleep(Duration::from_secs(self.poll_secs));
        }
    }

    /// The housekeeping sweep (12A §11): the docker-hygiene pass —
    /// stopped and orphaned `factory-task*` containers, dangling images —
    /// throttled like the checkout sync, first pass at boot (boot is where
    /// the previous daemon life's orphans concentrate). Never fails the
    /// loop: a docker hiccup prints a line and the next pass retries; the
    /// rules that decide what is debris are mechanical and store-aware
    /// ([`crate::cleanup`]), so the sweep can never cut work it cannot
    /// prove dead.
    fn housekeeping(
        &self,
        last: &mut Option<Instant>,
        out: &mut impl Write,
    ) -> Result<(), WorkerError> {
        let now = Instant::now();
        if let Some(at) = *last {
            if now.duration_since(at).as_secs() < self.cleanup_secs {
                return Ok(());
            }
        }
        *last = Some(now);
        if let Err(e) = crate::cleanup::sweep(&self.store, false, out) {
            writeln!(out, "cleanup: sweep skipped: {e}")?;
        }
        Ok(())
    }

    /// One throttled pass of [`factory_git::sync_base_branch`] over every
    /// registered checkout (13A §1, owner directive 2026-12-10): the local
    /// base branch is kept at `origin/<base>` — fast-forward when strictly
    /// behind, a merge commit when diverged (the unpushed-local-commit
    /// shape). Process-local throttle (like the outcome and overhead
    /// gates): a restart re-syncs once — harmless, because the sync is
    /// idempotent (`UpToDate` after the first pass). Every non-quiet
    /// outcome prints in the daemon voice; a `Conflict`/`Blocked` line is
    /// the operator's cue that a checkout needs a human, and the daemon
    /// moves on without it — the sync never fails a tick.
    fn sync_checkouts(
        &self,
        last: &mut HashMap<String, Instant>,
        out: &mut impl Write,
    ) -> Result<(), WorkerError> {
        let now = Instant::now();
        for cfg in &self.repos {
            if let Some(at) = last.get(&cfg.name) {
                if now.duration_since(*at).as_secs() < CHECKOUT_SYNC_SECS {
                    continue;
                }
            }
            last.insert(cfg.name.clone(), now);
            if !cfg.checkout.is_dir() {
                writeln!(
                    out,
                    "checkout sync {}: {} is not a directory — skipped",
                    cfg.name,
                    cfg.checkout.display()
                )?;
                continue;
            }
            let outcome = factory_git::sync_base_branch_ssh(
                &cfg.checkout,
                &cfg.github.ssh_url(),
                &cfg.base_branch,
                cfg.deploy_key_or(&self.ssh_key),
                &self.known_hosts,
            );
            match outcome {
                Ok(SyncOutcome::UpToDate) => {}
                Ok(SyncOutcome::LocalAhead) => {}
                Ok(SyncOutcome::FastForwarded { from, to }) => writeln!(
                    out,
                    "checkout sync {}: {} fast-forwarded {}..{}",
                    cfg.name,
                    cfg.base_branch,
                    Self::short_sha(&from),
                    Self::short_sha(&to)
                )?,
                Ok(SyncOutcome::Merged { local, remote }) => writeln!(
                    out,
                    "checkout sync {}: {} diverged — merged origin/{} into it ({} + {}); the merge commit keeps both sides",
                    cfg.name,
                    cfg.base_branch,
                    cfg.base_branch,
                    Self::short_sha(&local),
                    Self::short_sha(&remote)
                )?,
                Ok(SyncOutcome::Conflict) => {
                    writeln!(
                        out,
                        "checkout sync {}: {} CONFLICTS with origin/{} — merge aborted, branch untouched; resolve by hand",
                        cfg.name,
                        cfg.base_branch,
                        cfg.base_branch
                    )?;
                    Self::record_sync_conflict_observation(
                        &self.store,
                        &cfg.name,
                        &cfg.base_branch,
                        out,
                    );
                }
                Ok(SyncOutcome::Blocked { reason }) => writeln!(
                    out,
                    "checkout sync {}: {} blocked — {reason}",
                    cfg.name,
                    cfg.base_branch
                )?,
                Ok(SyncOutcome::NoLocalBranch) => writeln!(
                    out,
                    "checkout sync {}: no local {} branch — nothing to sync",
                    cfg.name,
                    cfg.base_branch
                )?,
                Ok(SyncOutcome::NoRemoteBranch) => writeln!(
                    out,
                    "checkout sync {}: origin/{} not found after fetch",
                    cfg.name,
                    cfg.base_branch
                )?,
                Err(e) => writeln!(
                    out,
                    "checkout sync {}: {} — {e}",
                    cfg.name,
                    cfg.base_branch
                )?,
            }
        }
        Ok(())
    }

    /// Route a checkout-sync conflict to the foreman (13A §1, 15A §4): the
    /// divergence can't merge automatically, and the "resolve by hand" fact
    /// the sync prints to stdout scrolls away on an idle daemon's quiet
    /// ticks (UpToDate/LocalAhead print nothing). Recording it as a foreman
    /// observation feeds the fleet-health path (cluster → diagnose → packet
    /// → Discord) so a persistent divergence pages a human instead of living
    /// only in a log. Best-effort by design — the sync never fails a tick,
    /// so a store write failure prints to `out` and moves on. The store's
    /// `(trigger, task_id, signature)` dedup index makes a conflict that
    /// persists across ticks refresh ONE observation (clustered and packeted
    /// once within the daily budget), never spamming the channel.
    fn record_sync_conflict_observation(
        store: &Store,
        repo: &str,
        branch: &str,
        out: &mut impl Write,
    ) {
        let signature = format!("{repo}:{branch}");
        let detail = format!(
            "{repo} {branch} diverged from origin/{branch} and the merge conflicts; the \
             checkout sync aborts whole — it never picks a side and never pushes — so a human \
             must resolve the divergence and push, or the checkout stays behind origin/{branch}"
        );
        if let Err(e) =
            store.foreman_record_observation("checkout-sync-conflict", None, &signature, &detail)
        {
            let _ = writeln!(out, "checkout sync: conflict observation not recorded: {e}");
        }
    }

    /// First 7 chars of a sha — the daemon voice's short-ref shape.
    fn short_sha(sha: &str) -> String {
        sha[..sha.len().min(7)].to_string()
    }

    /// Whether a restart request is armed for THIS run: a regular file at
    /// the sentinel path and this run's boot consume did not fail (round-3
    /// review on #14). `is_file`, not `exists`: a directory at the sentinel
    /// path could not have been produced by `fs::write` and is never an
    /// armed request — and its consume fails forever, which is exactly the
    /// exit-loop the latch exists to break.
    fn restart_armed(&self) -> bool {
        self.restart_sentinel.is_file() && !self.restart_consume_failed.get()
    }

    /// M6 P1: the restart gate. Due means ARMED (see [`restart_armed`])
    /// and IDLE (no task holds a live lease — see [`any_live_lease`]).
    /// Every tick re-reads both from disk and the store, so the request
    /// survives a deferred stretch of sibling runs and fires on the first
    /// tick that is safe: liveness is bounded by the longest running
    /// sibling task, not by a fixed cycle time.
    fn restart_is_due(&self, rows: &[TaskRow], now: DateTime<Utc>) -> bool {
        self.restart_armed() && !any_live_lease(rows, now)
    }

    /// M6 P1: the merged hook's write. Only a factory-repo `Merged` calls
    /// this — a discordmod merge changes nothing about the daemon's binary,
    /// so restarting for one would be a stall with no payload. A failed
    /// write prints and returns `Ok`: the row is closed and its credential
    /// revoked regardless, and the cost of a missing sentinel is one human
    /// `make daemon` (the pre-M6 path), not a lost task.
    fn request_daemon_restart(&self, out: &mut impl Write) -> Result<(), WorkerError> {
        if let Some(dir) = self.restart_sentinel.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        match std::fs::write(&self.restart_sentinel, b"restart-requested\n") {
            Ok(()) => {
                // A fresh arm re-opens the gate (round-3 review on #14): if
                // the next boot's consume fails again the latch re-sets, so
                // restarts stay bounded — never an exit-loop.
                self.restart_consume_failed.set(false);
                writeln!(
                    out,
                    "daemon restart armed: {} — honored at the first lease-idle tick (M6 P1)",
                    self.restart_sentinel.display(),
                )?
            }
            Err(e) => writeln!(
                out,
                "daemon restart sentinel {} unwritable ({e}) — a human `make daemon` is needed to deploy this merge",
                self.restart_sentinel.display(),
            )?,
        }
        Ok(())
    }

    /// M6 P1: the boot half — delete the sentinel if present, report whether
    /// this boot was the restart a previous process asked for. Absence is
    /// the ordinary case (every boot after a non-self-modifying stretch). A
    /// non-NotFound failure (a directory at the path, a persistent unlink
    /// failure) prints, latches the gate closed for the rest of this run,
    /// and leaves the sentinel on disk for the next boot to retry: a daemon
    /// that cannot clear its own restart flag must not exit-loop on it every
    /// tick under `restart: unless-stopped`, and `make daemon` remains the
    /// human path meanwhile.
    fn consume_restart_request(&self, out: &mut impl Write) -> Result<bool, WorkerError> {
        match std::fs::remove_file(&self.restart_sentinel) {
            Ok(()) => {
                writeln!(
                    out,
                    "boot: restart request consumed — this boot is the restart a factory merge asked for; the change is live only if this container came from the rebuilt image (`make daemon`, 13A §3)"
                )?;
                Ok(true)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => {
                self.restart_consume_failed.set(true);
                writeln!(
                    out,
                    "boot: restart sentinel {} unlinkable ({e}); the gate stays closed for this run — the sentinel stays on disk for the next boot to retry, and `make daemon` remains the human path",
                    self.restart_sentinel.display(),
                )?;
                Ok(false)
            }
        }
    }

    /// 15A §9: the foreman liveness watchdog — the daemon half of "nobody
    /// watches a silent foreman". When the foreman is EXPECTED
    /// (`FACTORY_FOREMAN_EXPECTED`, compose's declaration) and its
    /// heartbeat row is missing or older than the silence window
    /// (`FACTORY_FOREMAN_SILENT_SECS`, default 3× the foreman's 60 s
    /// tick), ONE `foreman_silent` alert is enqueued per staleness
    /// episode — the `foreman_silent_alerted` control key is the episode
    /// dedup, so a quiet foreman never spams — and when the heartbeat
    /// returns, the episode clears: the key resets and the outstanding
    /// pending alert is resolved (never posted after recovery). Not
    /// expected ⇒ a single env read, zero DB traffic. Both knobs are read
    /// per check, not at boot — the same flip-without-restart discipline
    /// as the `[settings]` re-read every tick (11A §2).
    fn check_foreman_liveness(&self, out: &mut impl Write) -> Result<(), WorkerError> {
        if !foreman_expected() {
            return Ok(());
        }
        let now = Utc::now();
        let window = env_num("FACTORY_FOREMAN_SILENT_SECS", FOREMAN_SILENT_SECS_DEFAULT);
        let latest = self.store.foreman_heartbeat_latest()?;
        let alerted = self.store.foreman_get_control(FOREMAN_SILENT_ALERTED_KEY)?;
        if foreman_silent_stale(latest.as_deref(), now, window) {
            if foreman_silent_alerted_set(alerted.as_deref()) {
                // Already alerted for this episode: silent by design — the
                // control key IS the dedup, and a re-print every tick is
                // noise. The operator sees the one alert.
                return Ok(());
            }
            let since = match latest.as_deref() {
                Some(ts) => format!("last heartbeat {ts}"),
                None => "no heartbeat row ever".to_string(),
            };
            let body = format!(
                "Foreman liveness alert (15A §9): the foreman is expected but \
                 silent — {since}; the silence window is {window} s. Check the \
                 factory-foreman container (`docker compose ps factory-foreman`, \
                 `docker compose logs factory-foreman`)."
            );
            // Enqueue BEFORE the flag: a failed enqueue retries next tick,
            // while a set flag with no alert behind it would silence the
            // watcher for the rest of the episode.
            self.store.foreman_enqueue_notification(
                NOTIFY_FOREMAN_SILENT,
                None,
                &body,
                FOREMAN_ALERT_CTX,
            )?;
            self.store
                .foreman_set_control(FOREMAN_SILENT_ALERTED_KEY, &now.to_rfc3339())?;
            writeln!(
                out,
                "tick: foreman SILENT — expected but {since} (window {window} s); one foreman_silent alert enqueued (15A §9)"
            )?;
            return Ok(());
        }
        // Fresh heartbeat: clear the episode only if one was outstanding.
        if !foreman_silent_alerted_set(alerted.as_deref()) {
            return Ok(());
        }
        self.store
            .foreman_set_control(FOREMAN_SILENT_ALERTED_KEY, "0")?;
        // Resolve the outstanding alert(s) through the same read the
        // bridge drains: a not-yet-posted alert must not post after
        // recovery. Rows the bridge already posted are `sent`, not
        // pending, and stay with the bridge's thread lifecycle.
        for row in self.store.pending_notifications(500)? {
            if row.kind == NOTIFY_FOREMAN_SILENT {
                self.store.foreman_resolve_notification(row.id)?;
            }
        }
        let stamp = latest.as_deref().unwrap_or("<unreadable>");
        writeln!(
            out,
            "tick: foreman heartbeat back ({stamp}) — silent-foreman episode cleared, outstanding alert(s) resolved (15A §9)"
        )?;
        Ok(())
    }

    /// One pass over the open tasks. Deterministic per task; everything
    /// side-effectful lives behind `plan_for_task`'s decision and the
    /// integration-tested drive.
    pub fn tick(&self, out: &mut impl Write) -> Result<TickReport, WorkerError> {
        // Retention sweep (docs/specs/11A §6), once per tick: drop the
        // expired trace corpus — files of `Interrupted` runs and of
        // `Cancelled` tasks that finished ≥30 days ago. Merged/Rejected/
        // Escalated runs are corpus and never appear here. File first,
        // column second: the DB must never keep pointing at a path it just
        // lost; an already-deleted file is the expected state, not an
        // error. In `tick` (not boot-only, M4-review nit): a long-lived
        // daemon ages the corpus continuously, and a `factory tick`
        // one-shot sweeps too.
        let expired = self.store.purge_expired_traces(Utc::now())?;
        let mut files_gone = 0usize;
        // Only rows whose file is actually GONE get their trace_path
        // cleared (M4-review nit 20): clearing on a failed delete would
        // orphan the file on disk with no row left to retry it. A
        // still-selected failure re-presents on the next tick.
        let mut cleared_ids: Vec<&str> = Vec::new();
        for (run_id, path) in &expired {
            match std::fs::remove_file(path) {
                Ok(()) => {
                    files_gone += 1;
                    cleared_ids.push(run_id.as_str());
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    cleared_ids.push(run_id.as_str());
                }
                Err(e) => writeln!(out, "tick purge: trace {path} ({run_id}): {e}")?,
            }
        }
        let cleared = self.store.clear_trace_paths(&cleared_ids)?;
        if !expired.is_empty() {
            writeln!(
                out,
                "tick purge: {} expired trace(s) selected, {} file(s) removed, {cleared} trace_path(s) cleared",
                expired.len(),
                files_gone,
            )?;
        }
        // M5 P2: the post-merge outcome observer (see
        // [`Worker::observe_merged_outcomes`]). Placed here — after the
        // trace sweep, BEFORE the claim/dispatch walk, and deliberately
        // BEFORE the regulator gate below: sensing a merged row is
        // bookkeeping, not claiming (a `Merged` row never enters the
        // claim walk at all), so a latched daemon keeps observing exactly
        // as it keeps sweeping traces and printing anomalies.
        self.observe_merged_outcomes(Utc::now(), out)?;
        // A4: the spot auditor (see [`Worker::spot_audit_merged`]) and
        // A8: the verification-overhead gate (see
        // [`Worker::observe_verification_overhead`]). Same placement
        // discipline as the outcome observer — bookkeeping about closed
        // rows and store aggregates, never a claim or a dispatch — so a
        // latched daemon keeps auditing merged rows and keeps printing
        // overhead alerts exactly as it keeps sweeping and observing.
        self.spot_audit_merged(out)?;
        self.observe_verification_overhead(Utc::now(), out)?;
        // 15A §9: the foreman liveness watchdog (see
        // [`Worker::check_foreman_liveness`]) — same placement
        // discipline as the observers above: fleet bookkeeping, once per
        // tick regardless of task traffic, and ahead of the regulator gate
        // below, so a latched daemon still watches the foreman.
        self.check_foreman_liveness(out)?;
        let ids = self.store.open_tasks()?;
        let rows = self.store.all_tasks()?;
        // Re-read the `[settings]` gates every tick (11A §2): a human flip
        // of `self_modification` lands within one poll, no restart.
        let settings = registry_settings(&self.config_path);
        // C5 claim cap (see the walk below): the `[settings]` float on how
        // many launch-capable claims (drive/review watch) one pass may take.
        let claim_cap = settings.max_parallel_tasks();
        let mut claims_this_tick = 0u64;
        let mut report = TickReport::default();
        // A3 (M4-review): the board bug this remediation repairs — a row
        // whose stored projection and replay log disagree (`forge`/crash
        // shapes) must NEVER be scheduled: every decision below trusts the
        // projection, the replay is ground truth. Park the row (print +
        // count + skip scheduling); the human resolves it via
        // `factory verify`, which prints both sides.
        let ids: Vec<u64> = ids
            .into_iter()
            .filter(|id| match self.store.verify_projection(*id) {
                Ok(true) => true,
                Ok(false) => {
                    report.anomalous += 1;
                    let _ = writeln!(
                        out,
                        "task {id}: ANOMALY — stored projection disagrees with the event replay; scheduling parked"
                    );
                    // A3 actuator: the mismatch also trips the
                    // regulator latch — a parked row is not enough, the
                    // whole daemon lost the right to schedule. A packet
                    // fault must never abort the verify pass: the per-row
                    // park above holds regardless of the packet.
                    if let Err(e) = regulator_trip(
                        &self.store,
                        &self.regulator,
                        *id,
                        format!(
                            "task {id}: ANOMALY — stored projection disagrees with the event replay"
                        ),
                        out,
                    ) {
                        let _ = writeln!(out, "task {id}: regulator packet failed ({e})");
                    }
                    false
                }
                Err(e) => {
                    // A verify FAULT (store error) is not a regulator
                    // trip: it says the DB blipped, not that projection
                    // and replay diverge. Row parked this tick, retried
                    // next; only a genuine mismatch (`Ok(false)`) latches.
                    report.anomalous += 1;
                    let _ = writeln!(out, "task {id}: verify failed ({e}); scheduling parked");
                    false
                }
            })
            .collect();
        // A3 actuator: the claiming gate. Placed AFTER the per-tick park
        // bookkeeping (the trace sweep and the verify filter above —
        // anomalies keep printing and counting every latched tick, so
        // `TickReport::anomalous` stays meaningful) and BEFORE the
        // claim/dispatch walk, because `claim` is the first side effect
        // that ACTS on the projection: every decision below (lease
        // stamping, `plan_for_task`, the drives) trusts it, and a latched
        // regulator means that trust is already broken. In-flight lease
        // holders still finish their step: drives are synchronous inside
        // `tick`, so this return plus the walk-stop below is exactly
        // "the current drive completes, nothing new is claimed". A lease
        // this daemon holds is never force-released here — expiry
        // recovery picks it up after the restart-clear.
        if self.regulator.latched() {
            let why = self
                .regulator
                .first()
                .unwrap_or_else(|| "first anomaly unavailable".to_string());
            writeln!(
                out,
                "tick: regulator fault latched ({why}); refusing to claim/dispatch new tasks — daemon restart clears the latch (human-clear path)"
            )?;
            return Ok(report);
        }
        for id in ids {
            // Stop is polled before every task so a request lands within
            // one drive of latency, not one full tick (12A §9).
            if let Some(force) = self.store.take_stop()? {
                report.stop_requested = Some(force);
                self.handle_stop(force, out)?;
                return Ok(report);
            }
            // A3 actuator, mid-tick half: an anomaly that landed DURING
            // an earlier drive of this walk (a rejected append in
            // `record_drive_error`) latches immediately, and the
            // remaining rows are not claimed. The drive that just
            // finished ran to completion — its lease released normally at
            // the bottom of its iteration; that is "in-flight holders
            // finish their step".
            if self.regulator.latched() {
                break;
            }
            let Some(row) = rows.iter().find(|r| r.id == id) else {
                continue;
            };
            // YOLO mode (owner directive, `[settings] yolo_mode`): a row
            // parked AwaitingPlanApproval is approved by the daemon itself
            // — the same transactional path `factory approve` uses, actor
            // "yolo" — instead of waiting for a human. The approvals row +
            // event stay in the audit log; security acks and human merge
            // are untouched. No lease, no launch credit: the row drives
            // from the next tick.
            if settings.yolo_mode && row.state == TaskState::AwaitingPlanApproval {
                yolo_approve(&self.store, id, out)?;
                report.skipped += 1;
                continue;
            }
            // C5 claim cap: at most `max_parallel_tasks` LAUNCHING claims
            // per tick pass. The float bounds container launches, not
            // claims: `plan_for_task` Skips (human-parked rows, whose
            // claims release unredeemed) and `AwaitingMerge` watch (a pure
            // GitHub poll launching nothing) never spend credit — before
            // this, one indefinitely-parked AwaitingMerge row ate the cap
            // every tick and starved every Approved task behind it, and a
            // single human-parked row starved the queue the same way.
            // Launch-capable claims (drive + review-cycle watch) hold the
            // credit for the whole synchronous drive; it is never credited
            // back mid-walk. Cap 0 = park task dispatch (operator choice);
            // the default is 1. Bookkeeping launches (spot audits, outcome
            // probes) run above this walk and are bounded by their own
            // throttles, not this float.
            if launch_eligible(row.state) && claims_this_tick >= claim_cap {
                report.skipped += 1;
                writeln!(
                    out,
                    "task {id}: launch cap {claim_cap} reached (max_parallel_tasks); row stays open for the next tick"
                )?;
                continue;
            }
            // Per-repo PR cap (backpressure): a repo sitting at its
            // open-PR ceiling launches no NEW implementation work. The
            // gate is on the Approved -> implementer launch (the step
            // that opens a PR); review/merge (Watch) and planning (Plan)
            // of existing rows run untouched, so the backlog keeps
            // draining and the count can fall back under the cap. Rows
            // already Implementing are not gated here — a launched
            // implementer runs to completion — and open_pr_count folds
            // them in, so the ceiling holds against simultaneous launches.
            if row.state == TaskState::Approved {
                let open = self.store.open_pr_count(&row.repo)?;
                if open >= settings.pr_cap() {
                    report.skipped += 1;
                    writeln!(
                        out,
                        "task {id}: repo {} at PR cap ({open} >= {}); implementation launch deferred until it drains",
                        row.repo,
                        settings.pr_cap()
                    )?;
                    continue;
                }
            }
            let claimed = self.store.claim(id, &self.owner, self.lease_ttl_secs)?;
            if claimed && launch_eligible(row.state) {
                // Credit is spent only by claims that CAN launch (see the
                // cap comment above): a walked human-parked row or an
                // `AwaitingMerge` poll releases at the bottom of the
                // iteration having launched nothing and consumed nothing.
                claims_this_tick += 1;
            }
            let unfinished = self.store.unfinished_runs(id)?;
            let orphan_ids: Vec<String> = unfinished.iter().map(|r| r.run_id.clone()).collect();
            let action = plan_for_task(
                row.state,
                claimed,
                row.lease_owner.as_deref(),
                &self.owner,
                &orphan_ids,
            );
            if let TaskAction::Skip(why) = action {
                // 12A §9: a row that projects HumanTakeover under THIS
                // owner is a task the daemon must stop claiming outright —
                // `release_lease` (no owner predicate: the takeover itself
                // is the release reason) clears both lease columns so the
                // human drives the task until `factory resume`.
                if row.state == TaskState::HumanTakeover
                    && row.lease_owner.as_deref() == Some(self.owner.as_str())
                {
                    self.store.release_lease(id)?;
                    writeln!(out, "task {id}: human takeover — lease released (12A §9)")?;
                    report.skipped += 1;
                    writeln!(out, "task {id}: skip ({why})")?;
                    continue;
                }
                // Own-only release: a skip never holds the lease, but the
                // statement is harmless and keeps the contract's shape.
                self.store.release(id, &self.owner)?;
                report.skipped += 1;
                writeln!(out, "task {id}: skip ({why})")?;
                continue;
            }
            let Some(cfg) = find(&self.repos, &row.repo) else {
                writeln!(
                    out,
                    "task {id}: repo {:?} not in registry; releasing",
                    row.repo
                )?;
                self.store.release(id, &self.owner)?;
                report.skipped += 1;
                continue;
            };
            // 11A §2 factory-is-a-repo row, gate (b): no task drives the
            // factory against itself while `[settings] self_modification`
            // is down — mechanical refusal + log, lease released, before
            // any dispatch. The refusal reason is operator-facing verbatim
            // (same string `factory run` prints; the CLI gate is S4's).
            if let Err(reason) = schedulable(&settings, cfg) {
                writeln!(out, "task {id}: skip ({reason})")?;
                self.store.release(id, &self.owner)?;
                report.skipped += 1;
                continue;
            }
            report.claimed += 1;
            if let TaskAction::RecoverThenDrive {
                previous_owner,
                orphans,
            }
            | TaskAction::RecoverThenWatch {
                previous_owner,
                orphans,
            }
            | TaskAction::RecoverThenPlan {
                previous_owner,
                orphans,
            } = &action
            {
                // Stop the orphaned sibling containers first (11A §3: one
                // container per task at a time), then the appends.
                for name in orphans.iter() {
                    if let Err(e) = DockerSandbox::remove(name) {
                        writeln!(out, "task {id}: orphan stop {name}: {e}")?;
                    }
                }
                for i in 0..cfg.checks.len() {
                    let _ = DockerSandbox::remove(&format!("factory-task{id}-check{i}"));
                }
                if recovery_appends(
                    &self.store,
                    id,
                    previous_owner.as_deref(),
                    row.lease_expires_at.as_deref().unwrap_or("none"),
                    &unfinished,
                    out,
                )? > 0
                {
                    report.recovered += 1;
                }
            }

            let gh = self.take_gh();
            // The trace-redaction inventory for this task's implementer
            // adapter (11A §6): the repo's declared secret NAMES against
            // this process's env (values live only in the daemon env; an
            // unset knob pairs empty — never a wrong value), plus the
            // daemon's GitHub credential content (redaction only —
            // containers carry no credential any more).
            let traces_redactions: Vec<(String, String)> = cfg
                .secrets
                .iter()
                .map(|name| (name.clone(), std::env::var(name).unwrap_or_default()))
                .chain(std::iter::once((
                    "GITHUB_TOKEN".to_string(),
                    self.gh_credential.clone(),
                )))
                .collect();
            let mut deps = Deps {
                store: self.store.clone(),
                task_id: id,
                omp: OmpAdapter::new(DockerSandbox, self.traces_dir.clone(), traces_redactions),
                gh,
                ssh_key: self.ssh_key.clone(),
                known_hosts: self.known_hosts.clone(),
                prompts_dir: self.prompts_dir.clone(),
                traces_dir: self.traces_dir.clone(),
                llm_endpoint: self.llm_endpoint.clone(),
                gh_credential: self.gh_credential.clone(),
            };
            let drive_start = Instant::now();
            let pa = self.pr_agent.as_ref().map(|c| (c, self.gh_token.as_str()));
            let (outcome, watch) = match row.state {
                // M3 watch drives (contract §7): the PR watch loop and the
                // merge observer, both under the same lease heartbeat +
                // in-drive stop watching as the implementation drive.
                TaskState::PrOpen | TaskState::ChecksAndReview => {
                    self.drive_with_heartbeat(id, drive_start, &mut deps, out, &mut |d, o| {
                        // Observe GitHub's PR FIRST (contract §7): a PR a human
                        // already merged closes the row via `Merged` before the
                        // budget-gated review dispatch can mis-park a done task
                        // (the stale-`PrOpen` closeout), and an open PR's live
                        // head is reconciled so a human push lands as
                        // `PrUpdated` (12A §9). Then run the review cycle
                        // against the (possibly updated) head.
                        let (observed, poll) = observe_merge(cfg, d, o)?;
                        if matches!(observed, StepOutcome::Merged) {
                            return Ok(StepOutcome::Merged);
                        }
                        // Issue #36: a closed PR (parked) or a merged PR whose
                        // closeout did not land (stranded) is never license to
                        // dispatch reviewers — stop on the observation's own
                        // outcome instead of falling through.
                        if !drive_licensed(poll) {
                            return Ok(observed);
                        }
                        drive_review_cycle(cfg, d, pa, o)
                    })
                }
                TaskState::AwaitingMerge => {
                    self.drive_with_heartbeat(id, drive_start, &mut deps, out, &mut |d, o| {
                        observe_merge(cfg, d, o).map(|(outcome, _)| outcome)
                    })
                }
                TaskState::Received | TaskState::Planning => {
                    // 14A v2: the daemon drives the planning half too —
                    // one planner cycle per drive, parked on the outcome.
                    self.drive_with_heartbeat(id, drive_start, &mut deps, out, &mut |d, o| {
                        drive_plan_cycle(cfg, d, o)
                    })
                }
                _ => self.drive_with_heartbeat(id, drive_start, &mut deps, out, &mut |d, o| {
                    // The merge observation runs UNCONDITIONALLY: a merged PR
                    // closes the row from ANY state that already has a PR
                    // attached (observed on M4 exit run b: a budget escalation
                    // mid-Implementing resumed after the owner merged #25 —
                    // the row sat `Implementing` forever, its merge invisible
                    // to a watch that only runs in PR states), AND a row with
                    // no recorded head whose branch carries a human-opened PR
                    // is ADOPTED there (`PrCreated` under the drive's canonical
                    // key) — the results-gate resolution (12A §10: "open the
                    // PR, then resume") for the pr_number=None rows the gate
                    // parks. One GitHub poll per launch-capable drive, bounded
                    // by the claim cap.
                    let (observed, poll) = observe_merge(cfg, d, o)?;
                    // Issue #36: only a not-yet-created or still-open PR
                    // licenses the implementation drive. A merged PR —
                    // closeout applied (`Merged`), stranded, stale-head
                    // deferred, or factory-merge-guard parked — and a PR
                    // closed unmerged all mean STOP: driving re-ran the
                    // implementer onto an already-merged head and pushed
                    // onto the merged PR's branch (tasks 26/28).
                    if !drive_licensed(poll) {
                        return Ok(observed);
                    }
                    drive_implementation(cfg, d, o)
                }),
            };
            self.return_gh(deps.gh);

            // Stop after the drive, in two shapes: consumed IN the drive by
            // the watcher (the `daemon_control` row is gone, the report
            // carries it), or landed between the drive returning and this
            // check. A graceful request that arrived while the drive ran is
            // honored now (the run got to finish — that IS the drain); past
            // the drain cap, treat it as force so the bookkeeping kills
            // whatever survived.
            if let Some(force) = watch.requested {
                let kind = match (force, watch.forced) {
                    (true, _) => "force",
                    (false, true) => "graceful, escalated past the drain cap",
                    (false, false) => "graceful",
                };
                writeln!(
                    out,
                    "task {id}: {kind} stop consumed during the drive; {} run(s) signaled in-flight",
                    watch.killed,
                )?;
            }
            let pending = match watch.requested {
                Some(force) => Some(force),
                None => self.store.take_stop()?,
            };
            if let Some(force) = pending {
                let effective =
                    force || drive_start.elapsed() > Duration::from_secs(self.drain_timeout_secs);
                report.stop_requested = Some(force);
                self.finish_drive_outcome(id, cfg.is_factory, outcome, &mut report, out)?;
                self.handle_stop(effective, out)?;
                return Ok(report);
            }
            self.finish_drive_outcome(id, cfg.is_factory, outcome, &mut report, out)?;
            self.store.release(id, &self.owner)?;
        }
        Ok(report)
    }

    /// Map one drive result to counters + §5 events, whatever the outcome.
    /// `is_factory` is the task's registry flag: a factory-repo `Merged` is
    /// the only outcome that also arms the self-deploy restart (M6 P1),
    /// because it is the only one whose merged diff is the daemon's own code.
    fn finish_drive_outcome(
        &self,
        task_id: u64,
        is_factory: bool,
        outcome: Result<StepOutcome, FlowError>,
        report: &mut TickReport,
        out: &mut impl Write,
    ) -> Result<(), WorkerError> {
        match outcome {
            Ok(StepOutcome::PrCreated) => {
                report.pr_created += 1;
            }
            Ok(StepOutcome::AwaitingPlanApproval) => {
                report.parked += 1;
            }
            Ok(StepOutcome::Escalated) => {
                report.escalated += 1;
            }
            Ok(StepOutcome::Waiting) => {
                report.waiting += 1;
            }
            Ok(StepOutcome::Merged) => {
                report.merged += 1;
                // M6 P1 (13A §3): the merged diff was the daemon's own code
                // ⇒ arm the restart. Written here, after the closeout ran
                // inside the drive (credential revoked, row terminal), so an
                // exit on the next idle tick can never find half-closed
                // bookkeeping. A non-factory merge writes nothing: restarting
                // for a discordmod PR would stall the lane for no payload.
                if is_factory {
                    self.request_daemon_restart(out)?;
                }
            }
            Err(err) => {
                report.failed += 1;
                self.record_drive_error(task_id, err, out)?;
            }
        }
        Ok(())
    }

    /// Drive with a lease heartbeat + stop watcher for exactly as long as
    /// the drive runs; `Store` is `Clone` over an `Arc<Mutex<Connection>>`
    /// so the thread shares the open DB without a second path (12A §4). The
    /// same thread also consumes any stop request within one heartbeat
    /// period (12A §9): graceful only marks (the drive IS the drain), force
    /// — asked or after the drain cap — removes the task's unfinished run
    /// containers and closes their rows via `stop_bookkeeping` under the
    /// SAME `interrupt:{run_id}` dedup keys the post-drive error mapping
    /// uses, so the drive's abort append lands as a no-op. Whatever the
    /// thread consumed comes back in the `DriveWatch`: `take_stop` deleted
    /// the row, so only this report can honor the request. The drive itself
    /// is a closure, so M3's watch steps (reviewer runs included, contract
    /// §7) get the same heartbeat and in-drive stop as the implementation
    /// chain.
    fn drive_with_heartbeat(
        &self,
        task_id: u64,
        drive_started: Instant,
        deps: &mut Deps,
        out: &mut impl Write,
        drive: &mut dyn FnMut(&mut Deps, &mut dyn Write) -> Result<StepOutcome, FlowError>,
    ) -> (Result<StepOutcome, FlowError>, DriveWatch) {
        let stop = Arc::new(AtomicBool::new(false));
        let store = self.store.clone();
        let owner = self.owner.clone();
        let ttl = self.lease_ttl_secs;
        let drain = Duration::from_secs(self.drain_timeout_secs);
        let thread_stop = Arc::clone(&stop);
        let watch: Arc<Mutex<DriveWatch>> = Arc::new(Mutex::new(DriveWatch::default()));
        let thread_watch = Arc::clone(&watch);
        let heartbeat = thread::spawn(move || {
            // A consumed request is remembered HERE: the row is gone from
            // `daemon_control`, so forgetting it would lose the stop, and a
            // run row that appears later (launch races the request) is still
            // killed on the next heartbeat from the remembered request.
            let mut requested: Option<bool> = None;
            while !thread_stop.load(Ordering::Relaxed) {
                let _ = store.heartbeat(task_id, &owner, ttl);
                if requested.is_none() {
                    requested = store.take_stop().ok().flatten();
                    if let Some(force) = requested {
                        shared(&thread_watch).requested = Some(force);
                    }
                }
                let unfinished = store.unfinished_runs(task_id).unwrap_or_default();
                if stop_action(requested, drive_started.elapsed(), drain, &unfinished)
                    == StopAction::Kill
                {
                    // Closing the rows in the same pass makes the kill
                    // self-limiting: the next heartbeat's set is empty and
                    // nothing is removed again (a gone container is success).
                    let kill = plan_stop(true, &[(task_id, unfinished.clone())]);
                    for (_, run) in &kill {
                        let _ = DockerSandbox::remove(&run.run_id);
                    }
                    // Check containers have no run row, so the kill set
                    // above never names them — a hung check would wedge
                    // the drive thread past every stop. Remove by the
                    // deterministic naming convention too (gone = success;
                    // bounded sweep, same names the recovery path uses).
                    for i in 0..64 {
                        let _ = DockerSandbox::remove(&format!("factory-task{task_id}-check{i}"));
                    }
                    let _ =
                        stop_bookkeeping(&store, &[(task_id, unfinished)], &mut std::io::sink());
                    let mut w = shared(&thread_watch);
                    w.forced = true;
                    w.killed += kill.len();
                }
                thread::sleep(Duration::from_secs(HEARTBEAT_SECS));
            }
        });
        let result = drive(deps, out);
        stop.store(true, Ordering::Relaxed);
        let _ = heartbeat.join();
        let watched = *shared(&watch);
        (result, watched)
    }

    /// Error -> events, per docs/specs/12A §5. Every arm leaves the state
    /// unchanged (interrupted) or parked-retryable (Agent/Infrastructure
    /// failure kinds are in-place retries per `apply`); recovery is a retry,
    /// failure a classification, and neither is conflated. Illegal appends
    /// (a human moved the task meanwhile) print as anomalies, never abort
    /// the tick — 12A §2 says anomalies are recorded, not applied.
    fn record_drive_error(
        &self,
        task_id: u64,
        err: FlowError,
        out: &mut impl Write,
    ) -> Result<(), WorkerError> {
        let store = &self.store;
        let open = store.unfinished_runs(task_id)?;
        let interrupted = InterruptReason::ProcessExit { code: None };
        match &err {
            FlowError::AgentRun { run_id, failed } => {
                // The drive already closed the run row (failed or
                // interrupted); only the event is missing.
                let event = if *failed {
                    TaskEvent::AgentRunFailed {
                        run_id: run_id.clone(),
                        kind: FailureKind::Agent,
                    }
                } else {
                    TaskEvent::AgentRunInterrupted {
                        run_id: run_id.clone(),
                        reason: interrupted.clone(),
                    }
                };
                let key = if *failed {
                    format!("failed:{run_id}")
                } else {
                    format!("interrupt:{run_id}")
                };
                append_event(store, task_id, event, &key, out)?;
            }
            FlowError::Agent(RuntimeError::Parse(_)) => {
                // Bad verdict on an exited run: genuinely failed, kind
                // `Agent` — retried in place next tick.
                if let Some(run) = open.last() {
                    store.finish_run(
                        &run.run_id,
                        RunStatusName::Failed,
                        Some(&serde_json::to_string(&FailureKind::Agent)?),
                        run.trace_path.as_deref(),
                        None,
                        None,
                    )?;
                    append_event(
                        store,
                        task_id,
                        TaskEvent::AgentRunFailed {
                            run_id: run.run_id.clone(),
                            kind: FailureKind::Agent,
                        },
                        &format!("failed:{}", run.run_id),
                        out,
                    )?;
                }
            }
            FlowError::Agent(RuntimeError::Launch(_)) | FlowError::Exec(_) => {
                // Launch died before any verdict: interrupted, not failed;
                // the run row (if open) closes with the exit we never saw.
                if let Some(run) = open.last() {
                    store.finish_run(
                        &run.run_id,
                        RunStatusName::Interrupted,
                        Some(&serde_json::to_string(&interrupted)?),
                        run.trace_path.as_deref(),
                        None,
                        None,
                    )?;
                    append_event(
                        store,
                        task_id,
                        TaskEvent::AgentRunInterrupted {
                            run_id: run.run_id.clone(),
                            reason: interrupted.clone(),
                        },
                        &format!("interrupt:{}", run.run_id),
                        out,
                    )?;
                } else {
                    self.infra_failure(task_id, out)?;
                }
            }
            _ => self.infra_failure(task_id, out)?,
        }
        writeln!(out, "task {task_id}: drive error — {err}")?;
        Ok(())
    }

    /// git/github/store faults: `AgentRunFailed { Infrastructure }` under a
    /// tick-monotonic key (see [`record_infra_fault`]). Then the BOUND
    /// (M4-review defect 8): the retry is in-place forever by design, but a
    /// persistent fault (dead docker socket, DNS down, GitHub refusing the
    /// credential) spins the daemon silently across ticks with nothing
    /// surfacing. Once the trailing streak of Infrastructure failures reaches
    /// [`INFRA_FAULT_BOUND`], the task parks `Escalated { InfraFault }` with
    /// the decision packet — the algedonic signal that says "stop retrying,
    /// a human must look at the environment".
    fn infra_failure(&self, task_id: u64, out: &mut impl Write) -> Result<(), WorkerError> {
        record_infra_fault(&self.store, task_id, out)
    }

    /// M5 P2 post-merge outcome observer: every row whose REPLAY projects
    /// `Merged` (projection from the log, never the row column — the A3
    /// discipline) gets one GitHub look per calendar day for the repo's
    /// `outcome_watch_days` window. `0` opts the repo out. Window expiry
    /// is checked FIRST: past the window there is no probe call at all and
    /// the throttle entry is evicted. Within it, `outcome_seen` throttles
    /// to one call per task per calendar day (process-local; a restart
    /// re-checks once — the `outcome:{task}:{sha}` dedup key makes the
    /// repeated verdict silent). `merged_at` is the `Merged` event's
    /// recorded time, `pr_number` the replay's latest `PrCreated` — the
    /// number the merge observer walked in (contract: `Store::record`
    /// writes the row's `pr_number` under that event). A fresh observation
    /// appends `OutcomeRegression` through [`append_event`]: the append is
    /// the legal no-op self-loop out of `Merged`, and a `Transition`
    /// rejection rides the existing anomaly surface (print only since
    /// round-1 finding 6 — never a latch, never a panic). Packet and loud
    /// print fire ONLY when `record` actually appended — dedup-false stays
    /// silent (the packet-once rule). A probe `Err` is an infra fault, NOT
    /// an anomaly: it goes through [`record_infra_fault`] —
    /// `AgentRunFailed` is illegal from the terminal `Merged` row, so
    /// `record_infra_fault` recognizes the closed row and skips the
    /// append: same loud anomaly print, counted for
    /// nothing, and the DAEMON's latch stays clear: a GitHub blip on a
    /// closed task is not a state-machine fault, the same fault-vs-anomaly
    /// split as `tick`'s verify-fault arm.
    /// The loop-closing half (gap 4): every `Some` observation ALSO
    /// attempts an auto follow-up task — `create_followup_task` at
    /// priority 1, origin-guarded to at most ONE per source — regardless
    /// of the append's dedup outcome (the 12A §7 idempotent side effect:
    /// the origin UNIQUE guard is the check-exists, a replay lands on the
    /// existing artifact). The follow-up is a plain `Received` task: the
    /// human plan-approval gate is its only proposal state.
    fn observe_merged_outcomes(
        &self,
        now: DateTime<Utc>,
        out: &mut impl Write,
    ) -> Result<(), WorkerError> {
        for row in self.store.all_tasks()? {
            let id = row.id;
            if self.store.project(id)?.state != TaskState::Merged {
                continue;
            }
            let Some(cfg) = find(&self.repos, &row.repo) else {
                // Unregistered repo: no watch policy owns it.
                continue;
            };
            let watch_days = cfg.outcome_watch_days();
            if watch_days == 0 {
                continue; // explicit opt-out (12A §2)
            }
            let replay = self.store.replay(id)?;
            let merged_at = replay
                .iter()
                .rev()
                .find_map(|r| matches!(r.event, TaskEvent::Merged { .. }).then_some(r.at));
            let pr_number = replay.iter().rev().find_map(|r| match &r.event {
                // The Dec-1 closeout bug (M4-review finding 7) appended a
                // synthetic `PrCreated` with `pr_number: 0` under a
                // distinct key; that fact is history now and the log is
                // immutable, so the read skips zeros and takes the last
                // REAL number. A log whose only number is 0 stays
                // unwatchable rather than probing `/pulls/0` forever.
                TaskEvent::PrCreated { pr_number, .. } if *pr_number != 0 => Some(*pr_number),
                _ => None,
            });
            let (Some(merged_at), Some(pr_number)) = (merged_at, pr_number) else {
                // Defensive: the projection says merged, so the log
                // normally carries both facts; a log that cannot show its
                // own merge stays untouched rather than probed on guesses.
                continue;
            };
            if TimeDelta::try_days(i64::from(watch_days))
                .is_some_and(|w| now.signed_duration_since(merged_at) > w)
            {
                self.outcome_seen.borrow_mut().remove(&id);
                continue;
            }
            let today = now.date_naive();
            if self.outcome_seen.borrow().get(&id) == Some(&today) {
                continue;
            }
            // Stamp BEFORE the call: an `Err` was API work too, and the
            // retry rides the next day (or the next boot).
            self.outcome_seen.borrow_mut().insert(id, today);
            match self.outcome_probe.observe(
                &cfg.github.owner,
                &cfg.github.repo,
                pr_number,
                merged_at,
                i64::from(watch_days),
                now,
            ) {
                Err(e) => {
                    writeln!(
                        out,
                        "task {id}: outcome probe failed ({e}); infra fault, retried next day"
                    )?;
                    record_infra_fault(&self.store, id, out)?;
                }
                Ok(Some((observed_sha, kind, summary))) => {
                    let key = outcome_dedup_key(id, &observed_sha);
                    if append_event(
                        &self.store,
                        id,
                        TaskEvent::OutcomeRegression {
                            observed_sha: observed_sha.clone(),
                            summary: summary.clone(),
                            kind: Some(kind),
                        },
                        &key,
                        out,
                    )? {
                        self.store
                            .write_escalation(id, "outcome_regression", &summary)?;
                        writeln!(out, "OUTCOME-REGRESSION task {id}: {summary}")?;
                    }
                    // Auto follow-up: attempted on EVERY observation,
                    // appended or deduped — the 12A §7 crash-window close:
                    // event committed then a crash before task creation,
                    // restart re-runs the probe (the day-stamp is
                    // process-local), the append dedups, the origin guard
                    // is still free, the follow-up gets created. A
                    // collided origin (restart re-observation, or a second
                    // distinct-sha observation on a source that already
                    // has its follow-up) is silent: the guard is the
                    // loop guard, not an error.
                    if let Some(new_id) = self.store.create_followup_task(
                        &followup_prompt(id, pr_number, &observed_sha, &summary),
                        &row.repo,
                        id,
                        &format!("followup:{id}:{observed_sha}"),
                    )? {
                        writeln!(
                            out,
                            "FOLLOWUP-CREATED task {new_id} for task {id}: {summary}"
                        )?;
                    }
                }
                Ok(None) => {}
            }
        }
        Ok(())
    }

    /// A4 spot auditor: every newly observed `Merged` projection advances
    /// one process-local counter across ALL tasks and repos; when a
    /// task's repo cadence is reached (`count % cfg.spot_audit_every()`,
    /// `0` = explicit opt-out) the merged task gets a fresh reviewer pass
    /// on the merged SHA — dispatched OUTSIDE the round machinery, one
    /// pass per `cfg.reviewers` role, through [`SpotAuditProbe`].
    /// "Newly observed" = the replay projects `Merged` (the A3 discipline:
    /// projection from the log, never the row column) and the id is not
    /// yet in `spot_audited`. The counter and the set are process-local:
    /// a restart re-OBSERVES each closed row once and re-arms the counter
    /// from zero, so the cadence is approximate by construction — which
    /// is the feature: S3* cannot predict which merge gets the spot check
    /// because even this daemon cannot. A re-OBSERVED row is not
    /// re-DISPATCHED: the deterministic run ids make the store the durable
    /// once-per-row marker (round-1 finding 12, see the prefix check in
    /// the walk). An unknown reviewer name in the
    /// registry prints the same skip line the gating rounds print. A
    /// pass `Err` is the outcome-probe's infra shape (print +
    /// [`record_infra_fault`] — the merged
    /// row is never parked, the DAEMON's latch stays clear: a docker
    /// blip on a closed task is not a state-machine fault). The audit is
    /// INFORMATIONAL: its only writes are run rows, findings and verdicts
    /// (see [`spot_audit_pass`]); it appends no event and changes no
    /// state, so it can never gate `merge_ready`.
    fn spot_audit_merged(&self, out: &mut impl Write) -> Result<(), WorkerError> {
        for row in self.store.all_tasks()? {
            let id = row.id;
            if self.store.project(id)?.state != TaskState::Merged {
                continue;
            }
            let Some(cfg) = find(&self.repos, &row.repo) else {
                // Unregistered repo: no audit policy owns it.
                continue;
            };
            let every = cfg.spot_audit_every();
            if every == 0 {
                continue; // explicit opt-out
            }
            if self.spot_audited.borrow().contains(&id) {
                continue; // seen merged before: not a new observation
            }
            self.spot_audited.borrow_mut().insert(id);
            self.spot_merge_count.set(self.spot_merge_count.get() + 1);
            let observed = self.spot_merge_count.get();
            if !observed.is_multiple_of(every) {
                continue;
            }
            let replay = self.store.replay(id)?;
            let Some(sha) = replay.iter().rev().find_map(|r| match &r.event {
                TaskEvent::Merged { sha } => Some(sha.clone()),
                _ => None,
            }) else {
                // Defensive: the projection says merged, so the log
                // normally carries the observed SHA; a log that cannot
                // show its own merge stays unaudited rather than audited
                // on a guess.
                continue;
            };
            let sha7 = &sha[..7.min(sha.len())];
            // Round-1 finding 12: restart tolerance. `spot_audited` and the
            // counter are process-local, but the run id is deterministic
            // (`spot-audit-{id}-{sha7}-{name}`), so after a restart the
            // k-th merged row used to be re-observed: `start_run` hit its
            // PRIMARY KEY, the audit returned Err, and every previously
            // audited row printed "infra fault" once per boot. The run
            // rows ARE the durable marker — if any exist for this row's
            // merged sha, the audit happened, and re-running it is noise.
            let audited_prefix = format!("spot-audit-{id}-{sha7}-");
            if self
                .store
                .runs_for(id)?
                .iter()
                .any(|r| r.run_id.starts_with(&audited_prefix))
            {
                writeln!(
                    out,
                    "SPOT-AUDIT task {id} sha {sha7}: run rows already present (audited by an earlier process); skipped"
                )?;
                continue;
            }
            let mut findings = 0usize;
            let mut approvals = 0usize;
            for name in &cfg.reviewers {
                if AgentRole::from_name(name).is_none() {
                    writeln!(
                        out,
                        "task registry: reviewer {name:?} is not a known role; skipped"
                    )?;
                    continue;
                }
                // One run id per role: `review_verdicts.run_id` is UNIQUE
                // one-row-per-run, so the stem
                // `spot-audit-{task}-{sha7}` carries the role as its tail
                // — the audit's rows are identifiable and can never
                // collide with a round's `factory-task{id}-{role}-{n}`.
                let run_id = format!("spot-audit-{id}-{sha7}-{name}");
                let env = SpotAuditEnv {
                    cfg,
                    store: &self.store,
                    ssh_key: &self.ssh_key,
                    known_hosts: &self.known_hosts,
                };
                match self.spot_audit.audit(&env, id, &run_id, name, &sha, out) {
                    Ok((approved, n)) => {
                        findings += n;
                        approvals += usize::from(approved);
                    }
                    Err(e) => {
                        writeln!(
                            out,
                            "task {id}: spot audit {name} failed ({e}); infra fault"
                        )?;
                        record_infra_fault(&self.store, id, out)?;
                    }
                }
            }
            writeln!(
                out,
                "SPOT-AUDIT task {id} sha {sha7}: {findings} findings, {approvals} approvals"
            )?;
        }
        Ok(())
    }

    /// A8 verification-overhead gate: once per calendar day (process-local
    /// stamp, stamped BEFORE the reads like every other throttle here),
    /// read [`Store::overhead_stats`] and compare each tier's
    /// `verification_tokens / implementation_tokens` against a threshold.
    /// The threshold is the MAXIMUM across the registry's
    /// `verification_overhead_ratio_max` knobs — the ratio aggregates are
    /// per TIER, not per repo, so one global print needs one global line;
    /// the MAX is the deliberate choice: the loosest ceiling any repo
    /// declared governs, so the alert fires only when no repo could
    /// still call the overhead affordable. Tiers with zero implementation
    /// tokens cannot form a ratio (verification against nothing is not
    /// overhead) and pass. An exceeded tier prints the loud
    /// `OVERHEAD-ALERT` line and, best-effort, writes one escalation
    /// packet — `escalations.task_id` names a task row, and a daemon-wide
    /// alert has none of its own, so the packet anchors to the NEWEST
    /// merged task (latest `Merged` event time); with no merged task
    /// there is nothing honest to anchor to and the alert stays
    /// print-only. A packet write failure prints and never aborts the
    /// gate: the print IS the signal. Dedup: the daily stamp runs the
    /// gate once a day; the per-tier stamp keeps any same-day re-check
    /// silent per tier.
    fn observe_verification_overhead(
        &self,
        now: DateTime<Utc>,
        out: &mut impl Write,
    ) -> Result<(), WorkerError> {
        let today = now.date_naive();
        if *self.overhead_seen.borrow() == Some(today) {
            return Ok(());
        }
        *self.overhead_seen.borrow_mut() = Some(today);
        let stats = self.store.overhead_stats()?;
        let Some(max) = self
            .repos
            .iter()
            .map(|r| r.verification_overhead_ratio_max())
            .fold(None::<f64>, |acc, v| Some(acc.map_or(v, |a: f64| a.max(v))))
        else {
            return Ok(()); // no repos = no declared ceiling, nothing to judge
        };
        let mut crossed: Vec<(String, f64)> = Vec::new();
        for (tier, verification, implementation) in stats {
            if implementation <= 0 {
                continue;
            }
            let ratio = verification as f64 / implementation as f64;
            if ratio > max {
                crossed.push((tier, ratio));
            }
        }
        if crossed.is_empty() {
            return Ok(());
        }
        let anchor = self.newest_merged_task()?;
        for (tier, ratio) in crossed {
            if self.overhead_alerted.borrow().get(&tier) == Some(&today) {
                continue;
            }
            self.overhead_alerted
                .borrow_mut()
                .insert(tier.clone(), today);
            writeln!(
                out,
                "OVERHEAD-ALERT tier {tier}: ratio {ratio:.1} > {max} (see docs/ops-quarterly.md)"
            )?;
            match anchor {
                Some(task_id) => {
                    let summary = overhead_alert_summary(&tier, ratio, max, task_id);
                    if let Err(e) = self
                        .store
                        .write_escalation(task_id, "overhead_alert", &summary)
                    {
                        writeln!(
                            out,
                            "overhead packet tier {tier} failed ({e}); alert stands as printed"
                        )?;
                    }
                }
                None => writeln!(
                    out,
                    "overhead packet tier {tier}: no merged task to anchor to; print-only"
                )?,
            }
        }
        Ok(())
    }

    /// The newest task whose replay projects `Merged`, judged by the
    /// `Merged` event's recorded time (ties: higher id wins). `None` when
    /// no closed-merged row exists.
    fn newest_merged_task(&self) -> Result<Option<u64>, WorkerError> {
        let mut best: Option<(String, u64)> = None; // (merged_at, id)
        for row in self.store.all_tasks()? {
            if self.store.project(row.id)?.state != TaskState::Merged {
                continue;
            }
            let Some(at) = self
                .store
                .replay(row.id)?
                .iter()
                .rev()
                .find_map(|r| matches!(r.event, TaskEvent::Merged { .. }).then_some(r.at))
            else {
                continue;
            };
            let at = at.to_rfc3339();
            if best.as_ref().is_none_or(|(b, _)| *b <= at) {
                best = Some((at, row.id));
            }
        }
        Ok(best.map(|(_, id)| id))
    }

    /// `factory stop` handling (12A §9): graceful finishes what it runs and
    /// records nothing new; force kills every in-flight run first. Both end
    /// identically — this daemon's leases released, tasks parked, no
    /// failure event. Runs the in-drive watcher already closed (force kill,
    /// or graceful escalated past the drain cap) are no longer unfinished,
    /// so the re-scan records only what is still open: nothing is
    /// double-counted, and graceful with a completed drive adds nothing.
    fn handle_stop(&self, force: bool, out: &mut impl Write) -> Result<(), WorkerError> {
        let parked_runs: Vec<(u64, Vec<RunRow>)> = if force {
            let mut v = Vec::new();
            for id in self.store.open_tasks()? {
                let runs = self.store.unfinished_runs(id)?;
                if !runs.is_empty() {
                    v.push((id, runs));
                }
            }
            v
        } else {
            Vec::new()
        };
        let kill = plan_stop(force, &parked_runs);
        for (_, run) in &kill {
            if let Err(e) = DockerSandbox::remove(&run.run_id) {
                writeln!(out, "force stop: container {}: {e}", run.run_id)?;
            }
        }
        if force {
            stop_bookkeeping(&self.store, &parked_runs, out)?;
        }
        let mut released = 0;
        for row in self.store.all_tasks()? {
            if row.lease_owner.as_deref() == Some(self.owner.as_str()) {
                self.store.release(row.id, &self.owner)?;
                released += 1;
            }
        }
        writeln!(
            out,
            "stop ({}): {} run(s) signaled, {} lease(s) released, tasks parked",
            if force { "force" } else { "graceful" },
            kill.len(),
            released,
        )?;
        Ok(())
    }

    fn take_gh(&self) -> GitHub {
        // An empty-token placeholder lives in the cell only for the length
        // of one drive; nothing else reads it.
        self.gh.replace(GitHub::from_token(String::new()))
    }

    fn return_gh(&self, gh: GitHub) {
        let _ = self.gh.replace(gh);
    }
}

/// The auto follow-up prompt (the outcome-regression loop, 12A §2): pure,
/// facts only, no agent judgment — the planner reads it cold. Names the
/// source task, the PR number, the FULL observed sha, and the detector's
/// one-line summary; the ask is to investigate what regressed on the
/// merged work and land a fix or document why the observation stands,
/// citing source + sha so the follow-up's own plan is traceable.
fn followup_prompt(source_task: u64, pr_number: u64, observed_sha: &str, summary: &str) -> String {
    format!(
        "Post-merge outcome regression detected on task {source_task} (PR #{pr_number}): \
         commit {observed_sha} touched the PR's changed files after the merge — \
         {summary}. Investigate what regressed on the merged work; land a fix or \
         document why the observed follow-up stands; cite task {source_task} and sha \
         {observed_sha} in the plan."
    )
}

/// Append one worker event; an illegal transition is an anomaly print (the
/// human or another tick already moved the task — resume/cancel/abandon
/// races land here by design), never a tick abort and never a regulator
/// trip (M5 review round-1 finding 6): a rejected append means the row
/// moved under the worker, not that the projection diverged from its log.
/// The ONE latch class stays the A3 anomaly — stored projection ≠ event
/// replay — tripped solely by the per-row verify gate in `tick`, whose
/// evidence survives restart (the row keeps mismatching until resolved).
/// `Ok(true)` = the event was appended; `Ok(false)` = deduped or rejected,
/// nothing changed (round-2 item 4: consequences like packets and log
/// verdicts must fire on the append, never on a collided no-op).
fn append_event(
    store: &Store,
    task_id: u64,
    event: TaskEvent,
    dedup_key: &str,
    out: &mut impl Write,
) -> Result<bool, WorkerError> {
    match store.record(task_id, &event, dedup_key) {
        Ok(appended) => Ok(appended),
        Err(StoreError::Transition(t)) => {
            writeln!(
                out,
                "task {task_id}: anomaly, event {dedup_key} rejected — {t}"
            )?;
            Ok(false)
        }
        Err(e) => Err(WorkerError::Store(e)),
    }
}

/// The GitHub token CONTENT for the pr-agent container (contract §10): the
/// `FACTORY_TOKEN_FILE` knob, then `/run/secrets/github_token`, then the
/// `GITHUB_TOKEN` env — the same ladder `factory-cli`'s `resolve_gh` reads,
/// with an empty string instead of `die()` because the consumer is advisory.
fn resolve_token_content() -> String {
    let path = std::env::var("FACTORY_TOKEN_FILE")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("/run/secrets/github_token"));
    if let Ok(text) = std::fs::read_to_string(&path) {
        return text.trim().to_string();
    }
    std::env::var("GITHUB_TOKEN").unwrap_or_default()
}

/// The `FACTORY_LLM_API_BASE` URL knob as a firewall destination: the
/// scheme and the path/query stripped, leaving bare `host[:port]` — the
/// egress firewall speaks host literals and
/// `factory_exec::spec_violations` rejects any destination carrying a
/// scheme or slash (11A §2). Same rule as the CLI/pr-agent readers.
/// Empty host = `None` = baseline-only egress (a model call then fails
/// loudly at the firewall, never silently widening it).
pub(crate) fn parse_llm_endpoint(base: &str) -> Option<String> {
    let rest = match base.find("://") {
        Some(i) => &base[i + 3..],
        None => base,
    };
    let host = rest.split(['/', '?']).next().unwrap_or("").trim();
    (!host.is_empty()).then(|| host.to_string())
}

fn daemon_llm_endpoint() -> Option<String> {
    std::env::var("FACTORY_LLM_API_BASE")
        .ok()
        .and_then(|base| parse_llm_endpoint(&base))
}

/// The registry file ladder identical to the CLI (`FACTORY_CONFIG` knob,
/// then the staged copy, then the workdir copy).
fn daemon_config_path() -> PathBuf {
    std::env::var("FACTORY_CONFIG")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            ["/opt/factory/config/repos.toml", "config/repos.toml"]
                .iter()
                .map(PathBuf::from)
                .find(|p| p.exists())
                .unwrap_or_else(|| PathBuf::from("config/repos.toml"))
        })
}

/// M6 P1: the restart sentinel path (`FACTORY_RESTART_SENTINEL` knob, then
/// [`DEFAULT_RESTART_SENTINEL`]). The default is inside the `factory-home`
/// volume (`compose.yaml`), so the request survives the container it is
/// written by and is readable by the container that replaces it.
fn daemon_restart_sentinel() -> PathBuf {
    std::env::var("FACTORY_RESTART_SENTINEL")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(DEFAULT_RESTART_SENTINEL))
}

/// One tick's read of the `[settings]` gates: the same file text the repos
/// were parsed from at startup, re-read so a human flip lands within one
/// poll (11A §2); unreadable/unparsable ⇒ every gate closed (`load_settings`
/// semantics), never a silent open.
fn registry_settings(path: &Path) -> Settings {
    std::fs::read_to_string(path)
        .map(|text| load_settings(&text))
        .unwrap_or(Settings {
            self_modification: false,
            max_parallel_tasks: None,
            pr_cap: None,
            yolo_mode: false,
        })
}

/// `daemon-{hostname}-{boot-nonce}`: distinct per process, so a restarted
/// daemon is always a "previous owner" to its own crashed incarnation.
fn daemon_owner() -> String {
    let host = std::fs::read_to_string("/etc/hostname")
        .ok()
        .map(|h| h.trim().to_string())
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| "unknown-host".to_string());
    let nonce = Utc::now().timestamp_nanos_opt().unwrap_or(0) ^ (std::process::id() as i64);
    format!("daemon-{host}-{nonce:x}")
}

/// Knob-ladder directory pick identical to the CLI `run` path (env, then
/// first existing candidate, then the stated default); `create` also makes
/// the dir absolute — docker mounts need that.
fn worker_dir(env_var: &str, candidates: &[&str], create: bool) -> Result<PathBuf, WorkerError> {
    let path = std::env::var(env_var)
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            candidates
                .iter()
                .map(PathBuf::from)
                .find(|p| p.exists())
                .unwrap_or_else(|| PathBuf::from(candidates[candidates.len() - 1]))
        });
    if create {
        std::fs::create_dir_all(&path)?;
    }
    Ok(std::path::absolute(&path)?)
}

/// Parse a numeric knob, falling back to the pinned default.
fn env_num<T: std::str::FromStr>(name: &str, default: T) -> T {
    std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse::<T>().ok())
        .unwrap_or(default)
}

/// 15A §9: the expected flag — compose declares the `factory-foreman`
/// service with `FACTORY_FOREMAN_EXPECTED=1`; present and "1"/"true" is
/// the declaration (strict: "TRUE" is not "true"), absence or any other
/// value means nobody watches.
fn foreman_expected() -> bool {
    matches!(
        std::env::var("FACTORY_FOREMAN_EXPECTED").ok().as_deref(),
        Some("1") | Some("true")
    )
}

/// 15A §9: the "already alerted" predicate on the control key — present,
/// non-empty, and not the cleared value "0".
fn foreman_silent_alerted_set(v: Option<&str>) -> bool {
    matches!(v, Some(v) if !v.is_empty() && v != "0")
}

/// 15A §9: the staleness decision, pure so tests inject `now` (the clock
/// never enters a store test). A missing or unparseable stamp is SILENT:
/// the store only ever writes `to_rfc3339`, so anything else is
/// corruption, and an unreadable stamp cannot prove liveness — the alert
/// side of the error is the recoverable one (one message, deduped) while
/// the quiet side loses the watcher entirely. Future stamps (clock skew)
/// count as fresh: a negative age never reaches the window.
fn foreman_silent_stale(latest: Option<&str>, now: DateTime<Utc>, window_secs: u64) -> bool {
    let Some(latest) = latest else {
        return true;
    };
    let Ok(parsed) = DateTime::parse_from_rfc3339(latest) else {
        return true;
    };
    let age_secs = now
        .signed_duration_since(parsed.with_timezone(&Utc))
        .num_seconds();
    age_secs >= i64::try_from(window_secs).unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use factory_core::repo::parse_registry;
    use factory_core::tier::RiskTier;
    use std::sync::atomic::AtomicU64;

    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

    /// Process-wide serialization for tests that mutate the environment
    /// (the CLI's M4-review nit 22 guard, adopted here): `set_var` is
    /// process-global, so a worker built while a peer was setting its knob
    /// ladder resolves `FACTORY_CONFIG` — and therefore `config_path`, the
    /// file `tick` re-reads every pass — to the PEER's directory. Two tests
    /// then read and write one settings file: whichever wrote last decides
    /// both verdicts. Poisoned lock = a holder panicked mid-mutation; every
    /// holder sets what it needs first, so proceed.
    static ENV_GUARD: std::sync::Mutex<()> = std::sync::Mutex::new(());
    fn env_guard() -> std::sync::MutexGuard<'static, ()> {
        ENV_GUARD.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Temp store with a unique name; same convention as the store tests.
    fn temp_store(tag: &str) -> (Store, std::path::PathBuf) {
        let n = TMP_SEQ.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "factory-worker-test-{}-{n}-{}.sqlite3",
            std::process::id(),
            tag,
        ));
        let _ = std::fs::remove_file(&path);
        (Store::open(&path).expect("open"), path)
    }

    fn clean(path: &std::path::Path) {
        let _ = std::fs::remove_file(path);
        let _ = std::fs::remove_file(format!("{}-wal", path.display()));
        let _ = std::fs::remove_file(format!("{}-shm", path.display()));
    }

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    /// A task walked to `Implementing` with one open (unfinished) run.
    fn implementing_task(store: &Store) -> u64 {
        let id = store.create_task("do the thing", "r").expect("create");
        store
            .record(
                id,
                &TaskEvent::PlanningStarted {
                    run_id: format!("factory-task{id}-planner-1"),
                },
                &format!("planning:{id}"),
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
                &format!("plan_generated:{id}:1"),
            )
            .expect("plan");
        store
            .record(
                id,
                &TaskEvent::PlanApproved {
                    plan_version_id: 1,
                    actor: "human".into(),
                },
                &format!("plan_approved:{id}:1"),
            )
            .expect("approve");
        store
            .record(
                id,
                &TaskEvent::ImplementationStarted {
                    run_id: format!("factory-task{id}-implementer-1"),
                },
                &format!("impl:factory-task{id}-implementer-1"),
            )
            .expect("impl");
        store
            .start_run(
                id,
                &format!("factory-task{id}-implementer-1"),
                1,
                "implementer",
            )
            .expect("start");
        id
    }

    fn states() -> Vec<TaskState> {
        vec![
            TaskState::AwaitingAnswer,
            TaskState::AwaitingPlanApproval,
            TaskState::Escalated,
            TaskState::HumanTakeover,
        ]
    }

    #[test]
    fn plan_for_task_drives_the_implementation_and_planning_halves() {
        for st in states() {
            assert_eq!(
                plan_for_task(st, true, None, "me", &[]),
                TaskAction::Skip("awaiting a human or a later milestone"),
                "{st:?} must not be driven"
            );
        }
        // 14A v2: the daemon owns the planning half too — a fresh or
        // human-answered row is a kickoff/resume, not a skip.
        for st in [TaskState::Received, TaskState::Planning] {
            assert_eq!(
                plan_for_task(st, true, None, "me", &[]),
                TaskAction::Plan,
                "{st:?} is the daemon's planning kickoff"
            );
        }
        assert_eq!(
            plan_for_task(TaskState::Approved, true, None, "me", &[]),
            TaskAction::Drive
        );
        assert_eq!(
            plan_for_task(TaskState::Implementing, true, None, "me", &[]),
            TaskAction::Drive
        );
    }

    #[test]
    fn planning_drive_moves_received_rows_to_planning_before_cycle() {
        // Task 43 (2026-12-14): the daemon drive recorded its plan
        // outcome straight from `Received` and `apply` rejected it. The
        // drive must perform the `PlanningStarted` move first; a row
        // already in `Planning` (resume cycle) must not double-record.
        let (store, db_path) = temp_store("plan-start");
        let id = store.create_task("p", "r").expect("create");
        assert_eq!(store.project(id).expect("proj").state, TaskState::Received);
        assert!(ensure_planning_started(&store, id, 1).expect("move"));
        assert_eq!(store.project(id).expect("proj").state, TaskState::Planning);
        assert!(!ensure_planning_started(&store, id, 2).expect("noop"));
        // The rejection the helper exists for, pinned at the machine:
        // a fresh row cannot take a plan outcome directly.
        let id2 = store.create_task("q", "r").expect("create");
        assert!(store
            .record(
                id2,
                &TaskEvent::PlanGenerated {
                    plan_version_id: 1,
                    hash: "h1".into(),
                    tier: RiskTier::Tier2,
                },
                "pg:direct",
            )
            .is_err());
        assert_eq!(store.project(id2).expect("proj").state, TaskState::Received);
        clean(&db_path);
    }

    /// A minimal registry for the planner budget tests: `drive_plan_cycle`
    /// passes `cfg` only to `planner_once`, and the tests below fail on the
    /// empty prompts dir before any launch, so the content is irrelevant —
    /// it only has to parse.
    const PLAN_REGISTRY: &str = r#"
[[repos]]
name = "planrepo"
github = { owner = "AJohnson-1", repo = "planrepo" }
checkout = "/checkout"
base_branch = "master"
runner_image = "factory-runner-rust:local"
checks = []
protected_paths = []
env_allowlist = []
worktrees_root = "/worktrees"
required_checks = []
reviewers = ["correctness"]
registries = []
egress_allow = []
secrets = []
is_factory = false
"#;

    /// A `Planning` row that already spent `spent` planner cycles (run
    /// rows) — the task-43 (2026-12-18) shape.
    fn planner_row(store: &Store, spent: u64, tag: &str) -> u64 {
        let id = store
            .create_task("testing the run feature", "planrepo")
            .expect("create");
        store
            .record(
                id,
                &TaskEvent::PlanningStarted {
                    run_id: format!("factory-task{id}-planner-1"),
                },
                &format!("ps:{id}"),
            )
            .expect("planning");
        for attempt in 1..=spent {
            store
                .start_run(
                    id,
                    &format!("factory-task{id}-planner-{attempt}"),
                    attempt,
                    "planner",
                )
                .expect("run row");
        }
        assert_eq!(
            store.project(id).expect("proj").state,
            TaskState::Planning,
            "{tag}: setup leaves the row in Planning"
        );
        id
    }

    /// The `Deps` for the planner-budget drives. The empty prompts dir is
    /// the launch guard: `planner_once` reads the role prompt before
    /// anything else, so the unit tests never touch docker — a drive that
    /// reaches the launch fails `FlowError::Io`.
    fn planner_deps(store: &Store, id: u64, tag: &str) -> Deps {
        let n = TMP_SEQ.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "factory-worker-test-{tag}-{}-{n}",
            std::process::id()
        ));
        Deps {
            store: store.clone(),
            task_id: id,
            omp: OmpAdapter::new(DockerSandbox, dir.clone(), Vec::new()),
            gh: GitHub::from_token(String::new()),
            ssh_key: PathBuf::from("/nonexistent-ssh-key"),
            known_hosts: PathBuf::from("/nonexistent-known-hosts"),
            prompts_dir: dir.clone(),
            traces_dir: dir,
            llm_endpoint: None,
            gh_credential: String::new(),
        }
    }

    fn plan_repo_cfg() -> RepoConfig {
        let repos = parse_registry(PLAN_REGISTRY).expect("registry parses");
        find(&repos, "planrepo").expect("planrepo entry").clone()
    }

    fn planner_budget_event_count(store: &Store, id: u64) -> usize {
        store
            .replay(id)
            .expect("replay")
            .iter()
            .filter(|r| {
                matches!(
                    r.event,
                    TaskEvent::AgentRunFailed {
                        kind: FailureKind::BudgetExhaustion,
                        ..
                    }
                )
            })
            .count()
    }

    #[test]
    fn sync_conflict_records_a_deduped_foreman_observation() {
        // 13A §1 / 15A §4: the checkout sync is pull-only and fails closed
        // on a conflict — but a conflict that only prints to stdout scrolls
        // away on an idle daemon's quiet ticks (UpToDate/LocalAhead print
        // nothing). Route it to the foreman so the fleet-health path
        // (cluster → diagnose → packet → Discord) pages a human. The store's
        // (trigger, task_id, signature) dedup index makes a conflict that
        // persists across ticks refresh ONE observation — clustered and
        // packeted once within the daily budget, never spamming the channel.
        let (store, db_path) = temp_store("sync-conflict-obs");
        let mut out = Vec::new();
        Worker::record_sync_conflict_observation(&store, "factory", "master", &mut out);
        let all = || {
            store
                .foreman_observations_since("1970-01-01T00:00:00Z")
                .expect("observations")
        };
        let sync: Vec<_> = all()
            .into_iter()
            .filter(|o| o.trigger == "checkout-sync-conflict")
            .collect();
        assert_eq!(sync.len(), 1, "one observation for the conflict");
        assert_eq!(sync[0].signature, "factory:master");
        assert!(
            sync[0].detail.contains("human") && sync[0].detail.contains("resolve"),
            "detail names the human action: {}",
            sync[0].detail
        );
        // A persistent conflict (the next tick) refreshes the SAME observation
        // — the dedup index collides, so nothing appends.
        Worker::record_sync_conflict_observation(&store, "factory", "master", &mut out);
        let sync2: Vec<_> = all()
            .into_iter()
            .filter(|o| o.trigger == "checkout-sync-conflict")
            .collect();
        assert_eq!(
            sync2.len(),
            1,
            "dedup: a second conflict refreshes, never appends"
        );
        clean(&db_path);
    }

    #[test]
    fn resumed_planner_row_earns_a_fresh_budget_instead_of_livelocking() {
        // Task 43 (2026-12-18): the planner budget was an all-time
        // `MAX_PLAN_CYCLES * 2` cap and the attempt counter froze at the
        // cap — the cap check precedes the launch, so a resumed row never
        // created the run rows that would advance it. The budget event
        // pinned on its dedup key (recorded once, 2026-12-14): every tick
        // re-hit the spent cap, the collided append never re-escalated,
        // and the row livelocked in `Planning` while the log claimed
        // "escalated" on every tick. The budget is per episode: a human
        // `EscalationResume` grants a fresh one and the resumed row must
        // plan again.
        let (store, db_path) = temp_store("planner-zombie");
        let id = planner_row(&store, 6, "zombie");
        let cfg = plan_repo_cfg();
        let mut deps = planner_deps(&store, id, "zombie");

        // Episode 0: attempt 7 > budget 6 — park with one honest event.
        let mut out = Vec::new();
        let outcome = drive_plan_cycle(&cfg, &mut deps, &mut out).expect("cap drive");
        assert!(matches!(outcome, StepOutcome::Escalated));
        assert_eq!(store.project(id).expect("proj").state, TaskState::Escalated);
        assert_eq!(planner_budget_event_count(&store, id), 1);
        let log = String::from_utf8(out.clone()).expect("utf8");
        assert!(log.contains("planner cycle cap reached"), "{log}");

        // The human valve: resume returns the row to `Planning`.
        store
            .record(id, &TaskEvent::EscalationResume, "resume:1")
            .expect("resume");
        assert_eq!(store.project(id).expect("proj").state, TaskState::Planning);

        // Episode 1: the fresh budget (12) covers attempt 7 — the drive
        // must reach the planner launch (which fails on the empty prompts
        // dir: no agent in unit tests). No second budget event, no park.
        out.clear();
        let result = drive_plan_cycle(&cfg, &mut deps, &mut out);
        assert!(
            matches!(result, Err(FlowError::Io(_))),
            "the cap must pass and the planner launch must fail on the missing prompt file, got {result:?}"
        );
        assert_eq!(store.project(id).expect("proj").state, TaskState::Planning);
        assert_eq!(
            planner_budget_event_count(&store, id),
            1,
            "no second budget event"
        );
        let log = String::from_utf8(out).expect("utf8");
        assert!(
            !log.contains("planner cycle cap"),
            "the non-cap path prints nothing new: {log}"
        );
        clean(&db_path);
    }

    #[test]
    fn the_planner_cap_parks_again_once_a_resumed_budget_is_spent() {
        // The re-escalation leg of task 43: the cap-hit attempt advances
        // between episodes (each episode launches its own cycles), so the
        // second cap hit appends a NEW budget event — the dedup key pins
        // one event per real cap, not one per task, ever.
        let (store, db_path) = temp_store("planner-recap");
        let id = planner_row(&store, 6, "recap");
        let cfg = plan_repo_cfg();
        let mut deps = planner_deps(&store, id, "recap");
        let mut out = Vec::new();
        let outcome = drive_plan_cycle(&cfg, &mut deps, &mut out).expect("episode 0");
        assert!(matches!(outcome, StepOutcome::Escalated));
        assert_eq!(store.project(id).expect("proj").state, TaskState::Escalated);
        store
            .record(id, &TaskEvent::EscalationResume, "resume:1")
            .expect("resume");
        // The fresh budget, spent: six more run rows (attempts 7-12).
        for attempt in 7..=12 {
            store
                .start_run(
                    id,
                    &format!("factory-task{id}-planner-{attempt}"),
                    attempt,
                    "planner",
                )
                .expect("run row");
        }
        assert_eq!(
            store.next_attempt(id, "planner").expect("attempt"),
            13,
            "the attempt counter advances with the launched cycles"
        );
        out.clear();
        let outcome = drive_plan_cycle(&cfg, &mut deps, &mut out).expect("episode 1");
        assert!(matches!(outcome, StepOutcome::Escalated));
        assert_eq!(store.project(id).expect("proj").state, TaskState::Escalated);
        assert_eq!(
            planner_budget_event_count(&store, id),
            2,
            "the second cap appends its own event"
        );
        let log = String::from_utf8(out).expect("utf8");
        assert_eq!(
            log.matches("planner cycle cap reached").count(),
            1,
            "one cap verdict per real cap: {log}"
        );
        clean(&db_path);
    }

    #[test]
    fn a_collided_planner_budget_append_prints_nothing() {
        // The race/replay leg: two ticks in the same episode compute the
        // same cap key and the loser's append collides. It must append
        // nothing and print nothing — the old code claimed "escalated"
        // unconditionally (task 43's log repeated the same false claim
        // every tick, for days).
        let (store, db_path) = temp_store("planner-collide");
        let id = planner_row(&store, 6, "collide");
        // Pre-record the cap event the way a racing winning tick would —
        // the exact key the drive computes.
        store
            .record(
                id,
                &TaskEvent::AgentRunFailed {
                    run_id: format!("factory-task{id}-planner-7"),
                    kind: FailureKind::BudgetExhaustion,
                },
                &format!("planner_budget:{id}:7"),
            )
            .expect("race winner");
        assert_eq!(store.project(id).expect("proj").state, TaskState::Escalated);
        let cfg = plan_repo_cfg();
        let mut deps = planner_deps(&store, id, "collide");
        let mut out = Vec::new();
        // The losing tick: the cap check fires, the append collides.
        let outcome = drive_plan_cycle(&cfg, &mut deps, &mut out).expect("losing tick");
        assert!(matches!(outcome, StepOutcome::Escalated));
        assert_eq!(planner_budget_event_count(&store, id), 1, "no second event");
        assert!(
            out.is_empty(),
            "a collided append prints nothing: {}",
            String::from_utf8_lossy(&out)
        );
        clean(&db_path);
    }

    #[test]
    fn planner_budget_grants_one_fresh_episode_per_resume() {
        // Task 43 (2026-12-18): the per-episode budget formula — every
        // human resume grants a fresh `MAX_PLAN_CYCLES * 2` budget; any
        // other event leaves the budget alone.
        let rec = |e: TaskEvent| Recorded {
            seq: 0,
            task_id: 1,
            dedup_key: String::new(),
            at: Utc::now(),
            event: e,
        };
        let base = MAX_PLAN_CYCLES * 2;
        assert_eq!(planner_cycle_budget(&[]), base);
        let events = vec![
            rec(TaskEvent::PlanningStarted { run_id: "r".into() }),
            rec(TaskEvent::AgentRunFailed {
                run_id: "r".into(),
                kind: FailureKind::BudgetExhaustion,
            }),
            rec(TaskEvent::AskPending { run_id: "r".into() }),
        ];
        assert_eq!(
            planner_cycle_budget(&events),
            base,
            "non-resume events do not extend the budget"
        );
        let events = vec![rec(TaskEvent::EscalationResume)];
        assert_eq!(planner_cycle_budget(&events), base * 2);
        let events = vec![
            rec(TaskEvent::EscalationResume),
            rec(TaskEvent::EscalationResume),
            rec(TaskEvent::EscalationResume),
        ];
        assert_eq!(planner_cycle_budget(&events), base * 4);
    }

    #[test]
    fn plan_for_task_watches_the_pr_states() {
        // M3 (contract §7): the daemon owns the PR watch loop.
        for st in [
            TaskState::PrOpen,
            TaskState::ChecksAndReview,
            TaskState::AwaitingMerge,
        ] {
            assert_eq!(
                plan_for_task(st, true, None, "me", &[]),
                TaskAction::Watch,
                "{st:?} must be watched"
            );
        }
        // Recovery applies to watchers too: a crashed watcher leaves orphan
        // reviewer runs and gets the same interrupted bookkeeping before
        // re-watch (12A §5 — watch steps are replay-idempotent).
        assert_eq!(
            plan_for_task(
                TaskState::ChecksAndReview,
                true,
                Some("daemon-old"),
                "me",
                &["factory-task7-correctness-1".into()],
            ),
            TaskAction::RecoverThenWatch {
                previous_owner: Some("daemon-old".into()),
                orphans: s(&["factory-task7-correctness-1"]),
            }
        );
        // A live foreign lease still parks a watcher behind the lease.
        assert_eq!(
            plan_for_task(TaskState::PrOpen, false, Some("other"), "me", &[]),
            TaskAction::Skip("lease held elsewhere")
        );
    }

    #[test]
    fn plan_for_task_respects_live_leases() {
        // Claim failed: another worker holds it, whatever the evidence.
        assert_eq!(
            plan_for_task(
                TaskState::Implementing,
                false,
                Some("other"),
                "me",
                &["r1".into()]
            ),
            TaskAction::Skip("lease held elsewhere")
        );
        // This owner's own unexpired lease re-claim is a plain drive.
        assert_eq!(
            plan_for_task(TaskState::Implementing, true, Some("me"), "me", &[]),
            TaskAction::Drive
        );
    }

    #[test]
    fn plan_for_task_recovers_foreign_leases_and_orphans() {
        // Claim replaced a foreign (expired) lease: recovery names the
        // previous owner and the orphan runs.
        assert_eq!(
            plan_for_task(
                TaskState::Implementing,
                true,
                Some("daemon-old"),
                "me",
                &["factory-task7-implementer-2".into()],
            ),
            TaskAction::RecoverThenDrive {
                previous_owner: Some("daemon-old".into()),
                orphans: s(&["factory-task7-implementer-2"]),
            }
        );
        // Orphan runs with no foreign lease (e.g. crash before any lease
        // was written) still recover — interrupted bookkeeping is owed
        // even when nobody's lease expired.
        assert_eq!(
            plan_for_task(TaskState::Approved, true, None, "me", &["r9".into()]),
            TaskAction::RecoverThenDrive {
                previous_owner: None,
                orphans: s(&["r9"]),
            }
        );
    }

    #[test]
    fn recovery_interrupts_not_fails_and_keeps_the_state_identity() {
        let (store, path) = temp_store("recovery");
        let id = implementing_task(&store);
        let before = store.project(id).expect("project").state;
        assert_eq!(before, TaskState::Implementing);
        let run_id = format!("factory-task{id}-implementer-1");
        let unfinished = store.unfinished_runs(id).expect("unfinished");
        assert_eq!(unfinished.len(), 1);
        assert_eq!(unfinished[0].run_id, run_id);
        let mut out = Vec::new();
        let appended = recovery_appends(
            &store,
            id,
            Some("daemon-previous"),
            "2026-11-30T00:00:00+00:00",
            &unfinished,
            &mut out,
        )
        .expect("recovery");
        assert_eq!(appended, 2); // LeaseExpired + Interrupted
                                 // State identity: recovery is invisible in the projection (12A §4).
        assert_eq!(store.project(id).expect("project").state, before);
        // The run closed as interrupted — NOT failed — with its reason.
        let still_open = store.unfinished_runs(id).expect("recheck");
        assert!(still_open.is_empty());
        let log = store.replay(id).expect("replay");
        let interrupts: Vec<_> = log
            .iter()
            .filter(|r| matches!(&r.event, TaskEvent::AgentRunInterrupted { reason, .. } if *reason == InterruptReason::ProcessExit { code: None }))
            .collect();
        assert_eq!(interrupts.len(), 1);
        assert_eq!(
            log.iter()
                .filter(|r| matches!(&r.event, TaskEvent::AgentRunFailed { .. }))
                .count(),
            0,
            "recovery must never record a failed run (12A §4)"
        );
        assert!(store.verify_projection(id).expect("verify"));
        clean(&path);
    }

    #[test]
    fn second_tick_after_the_same_crash_appends_nothing() {
        let (store, path) = temp_store("dedup");
        let id = implementing_task(&store);
        let unfinished = store.unfinished_runs(id).expect("unfinished");
        let mut out = Vec::new();
        let first = recovery_appends(
            &store,
            id,
            Some("daemon-previous"),
            "2026-11-30T00:00:00+00:00",
            &unfinished,
            &mut out,
        )
        .expect("first");
        let events_after = store.replay(id).expect("replay").len();
        // Replaying the same evidence (same previous owner + expiry, same
        // run rows) lands on the same dedup keys: nothing appends twice.
        let second = recovery_appends(
            &store,
            id,
            Some("daemon-previous"),
            "2026-11-30T00:00:00+00:00",
            &unfinished,
            &mut out,
        )
        .expect("second");
        assert_eq!(second, 0);
        assert_eq!(store.replay(id).expect("replay").len(), events_after);
        assert_eq!(first, 2);
        // And a fresh tick now sees no recovery evidence at all: the lease
        // is ours, no run is open.
        store.claim(id, "me", 60).expect("claim");
        let rows = store.all_tasks().expect("rows");
        let row = rows.iter().find(|r| r.id == id).expect("row");
        assert_eq!(
            plan_for_task(row.state, true, row.lease_owner.as_deref(), "me", &[],),
            TaskAction::Drive
        );
        clean(&path);
    }

    #[test]
    fn stop_graceful_books_nothing_force_interrupts_every_run() {
        let (store, path) = temp_store("stop");
        let id = implementing_task(&store);
        let run_id = format!("factory-task{id}-implementer-1");
        let runs = store.unfinished_runs(id).expect("runs");
        let with_runs = vec![(id, runs)];

        // Graceful: nothing to signal, nothing appended; task parks as-is.
        assert!(plan_stop(false, &with_runs).is_empty());
        let before = store.replay(id).expect("replay").len();
        let mut out = Vec::new();
        assert_eq!(
            stop_bookkeeping(&store, &[], &mut out).expect("graceful"),
            0
        );
        assert_eq!(store.replay(id).expect("replay").len(), before);
        assert_eq!(
            store.project(id).expect("project").state,
            TaskState::Implementing
        );

        // Force: every in-flight run is signaled + recorded, and STILL no
        // failure event exists — parked is not failed (12A §9).
        let kill = plan_stop(true, &with_runs);
        assert_eq!(kill.len(), 1);
        assert_eq!(kill[0].1.run_id, run_id);
        let runs = store.unfinished_runs(id).expect("runs");
        assert_eq!(
            stop_bookkeeping(&store, &[(id, runs)], &mut out).expect("force"),
            1
        );
        let log = store.replay(id).expect("replay");
        assert!(log.iter().any(|r| matches!(
            &r.event,
            TaskEvent::AgentRunInterrupted { run_id: r_id, reason: InterruptReason::Signaled { signal } }
                if r_id == &run_id && signal == "SIGTERM"
        )));
        assert_eq!(
            log.iter()
                .filter(|r| matches!(&r.event, TaskEvent::AgentRunFailed { .. }))
                .count(),
            0
        );
        assert_eq!(
            store.project(id).expect("project").state,
            TaskState::Implementing
        );
        // Bookkeeping is dedup-stable across repeated force passes.
        assert_eq!(
            stop_bookkeeping(&store, &[], &mut out).expect("force again"),
            0
        );
        clean(&path);
    }

    #[test]
    fn stop_action_waits_drains_and_escalates_past_the_drain_cap() {
        let (store, path) = temp_store("stop-action");
        let id = implementing_task(&store);
        let runs = store.unfinished_runs(id).expect("runs");
        let drain = Duration::from_secs(300);
        // Nothing asked: the drive runs untouched, whatever the clock says.
        assert_eq!(
            stop_action(None, Duration::ZERO, drain, &runs),
            StopAction::Wait
        );
        assert_eq!(
            stop_action(None, Duration::from_secs(600), drain, &runs),
            StopAction::Wait
        );
        // Asked force kills, empty rows or not (the kill pass no-ops).
        assert_eq!(
            stop_action(Some(true), Duration::ZERO, drain, &runs),
            StopAction::Kill
        );
        assert_eq!(
            stop_action(Some(true), Duration::ZERO, drain, &[]),
            StopAction::Kill
        );
        // Graceful never kills inside the drain; with no runs left open
        // there is nothing to drain either.
        assert_eq!(
            stop_action(Some(false), Duration::from_secs(299), drain, &runs),
            StopAction::Drain
        );
        assert_eq!(
            stop_action(Some(false), Duration::from_secs(299), drain, &[]),
            StopAction::Wait
        );
        // The cap is strict `>`, mirroring tick's post-drive rule: exactly
        // at the drain boundary still drains.
        assert_eq!(
            stop_action(Some(false), drain, drain, &runs),
            StopAction::Drain
        );
        // Past the cap a graceful stop escalates to the force kill path.
        assert_eq!(
            stop_action(Some(false), drain + Duration::from_secs(1), drain, &runs),
            StopAction::Kill
        );
        clean(&path);
    }

    /// The race contract of 12A §9 in one assertion: a run already closed
    /// as `Signaled` (the watcher's pass) is re-appended by the drive's
    /// abort mapping (`ProcessExit`, same `interrupt:{run_id}` key) as a
    /// no-op — exactly one interrupt survives, and it is the Signaled one.
    fn assert_drive_abort_dedups(store: &Store, id: u64, run_id: &str) {
        let before = store.replay(id).expect("replay").len();
        let mut out = Vec::new();
        append_event(
            store,
            id,
            TaskEvent::AgentRunInterrupted {
                run_id: run_id.to_string(),
                reason: InterruptReason::ProcessExit { code: None },
            },
            &format!("interrupt:{run_id}"),
            &mut out,
        )
        .expect("drive abort");
        let log = store.replay(id).expect("replay");
        assert_eq!(log.len(), before, "the shared dedup key swallows the abort");
        let interrupts: Vec<_> = log
            .iter()
            .filter(|r| matches!(&r.event, TaskEvent::AgentRunInterrupted { .. }))
            .collect();
        assert_eq!(interrupts.len(), 1, "Signaled once, never twice");
        assert!(matches!(
            &interrupts[0].event,
            TaskEvent::AgentRunInterrupted { reason: InterruptReason::Signaled { signal }, .. }
                if signal == "SIGTERM"
        ));
        assert_eq!(
            log.iter()
                .filter(|r| matches!(&r.event, TaskEvent::AgentRunFailed { .. }))
                .count(),
            0,
            "force stop parks, never fails (12A §9)"
        );
    }

    #[test]
    fn force_stop_during_a_drive_signals_once_and_the_abort_dedups() {
        let (store, path) = temp_store("watch-force");
        let id = implementing_task(&store);
        let run_id = format!("factory-task{id}-implementer-1");
        // The watcher's in-flight force pass, minus the container removal
        // (a `DockerSandbox` call, integration-tested like the drive):
        // it sees the running row and runs exactly `stop_bookkeeping`.
        let unfinished = store.unfinished_runs(id).expect("unfinished");
        assert_eq!(unfinished.len(), 1);
        assert_eq!(
            stop_action(
                Some(true),
                Duration::ZERO,
                Duration::from_secs(300),
                &unfinished
            ),
            StopAction::Kill
        );
        let mut out = Vec::new();
        assert_eq!(
            stop_bookkeeping(&store, &[(id, unfinished)], &mut out).expect("watcher force"),
            1
        );
        // The row closed; a re-scan (what `handle_stop` force does next)
        // finds nothing open, so nothing is double-counted.
        let recheck = store.unfinished_runs(id).expect("recheck");
        assert!(recheck.is_empty());
        assert!(plan_stop(true, &[(id, recheck)]).is_empty());
        // The drive notices the killed container and aborts under the
        // shared key: no second event.
        assert_drive_abort_dedups(&store, id, &run_id);
        assert_eq!(
            store.project(id).expect("project").state,
            TaskState::Implementing
        );
        assert!(store.verify_projection(id).expect("verify"));
        // Then the next daemon: leases released like `handle_stop` does,
        // so its claim is a clean re-drive — the run row is closed, so no
        // stale orphan recovery evidence exists (same convergence as the
        // `LeaseExpired` crash path, 12A §3–5).
        store.release(id, "daemon-current").expect("release");
        assert!(store.claim(id, "daemon-next", 60).expect("claim"));
        let rows = store.all_tasks().expect("rows");
        let row = rows.iter().find(|r| r.id == id).expect("row");
        assert_eq!(
            plan_for_task(
                row.state,
                true,
                row.lease_owner.as_deref(),
                "daemon-next",
                &[],
            ),
            TaskAction::Drive
        );
        clean(&path);
    }

    #[test]
    fn graceful_under_drain_never_kills_overrun_books_like_force() {
        let (store, path) = temp_store("drain-escalate");
        let id = implementing_task(&store);
        let run_id = format!("factory-task{id}-implementer-1");
        let drain = Duration::from_secs(300);
        let unfinished = store.unfinished_runs(id).expect("runs");
        // Under the cap: the watcher only waits, no kill pass runs, and
        // the drive closes its own rows — nothing is booked here.
        assert_eq!(
            stop_action(Some(false), Duration::from_secs(200), drain, &unfinished),
            StopAction::Drain
        );
        assert!(plan_stop(false, &[(id, unfinished.clone())]).is_empty());
        // Past the cap: escalate to the force pass — the SAME bookkeeping
        // an asked force runs: every unfinished run closes as `Signaled`.
        assert_eq!(
            stop_action(Some(false), Duration::from_secs(301), drain, &unfinished),
            StopAction::Kill
        );
        let kill = plan_stop(true, &[(id, unfinished.clone())]);
        assert_eq!(kill.len(), 1);
        assert_eq!(kill[0].1.run_id, run_id);
        let mut out = Vec::new();
        assert_eq!(
            stop_bookkeeping(&store, &[(id, unfinished)], &mut out).expect("escalated force"),
            1
        );
        assert!(store.unfinished_runs(id).expect("recheck").is_empty());
        // And the drive's later abort lands on the same key: one Signaled
        // interrupt total, identical to the asked-force outcome above.
        assert_drive_abort_dedups(&store, id, &run_id);
        assert_eq!(
            store.project(id).expect("project").state,
            TaskState::Implementing
        );
        clean(&path);
    }

    #[test]
    fn escalation_summary_is_the_three_section_decision_packet() {
        let id = 7u64;
        let events: Vec<Recorded> = [
            TaskEvent::PlanningStarted {
                run_id: "p1".into(),
            },
            TaskEvent::Answered {
                actor: "human".into(),
            },
            TaskEvent::PlanGenerated {
                plan_version_id: 1,
                hash: "h".into(),
                tier: RiskTier::Tier2,
            },
            TaskEvent::PlanApproved {
                plan_version_id: 1,
                actor: "human".into(),
            },
            TaskEvent::ImplementationStarted {
                run_id: "r1".into(),
            },
            TaskEvent::AgentRunInterrupted {
                run_id: "r1".into(),
                reason: InterruptReason::Timeout,
            },
            TaskEvent::ImplementationStarted {
                run_id: "r2".into(),
            },
            TaskEvent::ImplementationStarted {
                run_id: "r3".into(),
            },
            TaskEvent::ScopeDriftDetected {
                paths: s(&["src/extra.rs"]),
            },
        ]
        .into_iter()
        .enumerate()
        .map(|(seq, event)| Recorded {
            seq: seq as i64,
            task_id: id,
            dedup_key: format!("t{seq}"),
            at: Utc::now(),
            event,
        })
        .collect();
        let summary = escalation_summary(
            EscalationReason::LoopCap,
            &["check 0 `cargo test` red at head `abc`".into()],
            &events,
        );
        assert!(summary.contains("## 1. What is still failing"));
        assert!(summary.contains("## 2. What was tried"));
        assert!(summary.contains("## 3. Recommendation"));
        assert!(summary.contains("cargo test"));
        assert!(summary.contains("3 implementation run(s)"));
        assert!(summary.contains("2 fix batch"));
        assert!(summary.contains("1 interrupted attempt(s)"));
        assert!(summary.contains("loop_cap"));
        // Exactly one recommendation, and for LoopCap it is take-over.
        assert_eq!(summary.matches("## 3.").count(), 1);
        assert!(summary.contains("take over"));
        assert!(!summary.contains("abandon"));
        // Budget exhaustion recommends abandon and names the scope-drift
        // paths when narrowing is the call.
        let narrow = escalation_summary(EscalationReason::ScopeDriftUnresolved, &[], &events);
        assert!(narrow.contains("narrow scope"));
        assert!(narrow.contains("src/extra.rs"));
        assert!(escalation_summary(EscalationReason::BudgetCap, &[], &events).contains("abandon"));
    }

    #[test]
    fn merged_or_closed_polls_never_license_the_drive() {
        assert!(drive_licensed(PrPoll::NoPr));
        assert!(drive_licensed(PrPoll::Open));
        assert!(!drive_licensed(PrPoll::Merged));
        assert!(!drive_licensed(PrPoll::ClosedUnmerged));
    }

    #[test]
    fn factory_merge_guard_summary_recommends_merge_confirm() {
        let events = vec![Recorded {
            seq: 1,
            task_id: 42,
            dedup_key: "task:42".into(),
            at: Utc::now(),
            event: TaskEvent::PlanningStarted {
                run_id: "p1".into(),
            },
        }];
        let summary = escalation_summary(EscalationReason::FactoryMergeGuard, &[], &events);
        assert!(summary.contains("factory merge-confirm 42"), "{summary}");
        assert!(summary.contains("recorded head"), "{summary}");
    }

    #[test]
    fn owner_names_the_daemon_and_its_boot() {
        let o = daemon_owner();
        assert!(o.starts_with("daemon-"));
        // daemon-{hostname}-{nonce}: at least three dash-separated parts.
        assert!(o.rsplit('-').next().is_some_and(|nonce| !nonce.is_empty()));
        assert!(o.matches('-').count() >= 2);
    }

    #[test]
    fn env_knobs_parse_and_fall_back() {
        // Fresh values only, and the guard: these tests share one process
        // env, and a peer's `remove_var` can land between a `set_var` and
        // the read it was meant to feed.
        let _env = env_guard();
        assert_eq!(env_num::<u64>("FACTORY_NO_SUCH_KNOB", 15), 15);
        std::env::set_var("FACTORY_POLL_SECS_TEST", "7");
        assert_eq!(env_num::<u64>("FACTORY_POLL_SECS_TEST", 15), 7);
        std::env::set_var("FACTORY_POLL_SECS_TEST", "not-a-number");
        assert_eq!(env_num::<i64>("FACTORY_POLL_SECS_TEST", 60), 60);
        std::env::remove_var("FACTORY_POLL_SECS_TEST");
    }

    // ---- M4: endpoint knob, self-modification gate, mint revoke ----

    #[test]
    fn llm_endpoint_strips_scheme_and_path_to_host_port() {
        // 11A §2: the firewall speaks bare `host[:port]` destinations; the
        // daemon's URL knob must arrive stripped or the spec gate rejects
        // every networked launch.
        assert_eq!(
            parse_llm_endpoint("http://192.168.0.126:12345/v1").as_deref(),
            Some("192.168.0.126:12345")
        );
        assert_eq!(
            parse_llm_endpoint("https://api.openai.com/v1").as_deref(),
            Some("api.openai.com")
        );
        // No scheme: already a bare host literal.
        assert_eq!(
            parse_llm_endpoint("192.168.0.15:8080/v1").as_deref(),
            Some("192.168.0.15:8080")
        );
        assert_eq!(
            parse_llm_endpoint("https://model.lan/chat?x=1").as_deref(),
            Some("model.lan")
        );
        // Empty/unset knob = None = baseline-only egress, never an empty
        // destination string.
        assert_eq!(parse_llm_endpoint(""), None);
        assert_eq!(parse_llm_endpoint("   "), None);
        assert_eq!(parse_llm_endpoint("http:///v1"), None);
    }

    /// A registry carrying the factory's own entry, flag down.
    const SELFMOD_REGISTRY: &str = r#"
[[repos]]
name = "factory"
github = { owner = "AJohnson-1", repo = "factory" }
checkout = "/home/factory/factory"
base_branch = "master"
runner_image = "factory-runner-rust:local"
checks = ["make test"]
protected_paths = [".github/workflows/**"]
env_allowlist = ["PATH"]
worktrees_root = "/worktrees"
required_checks = []
reviewers = ["correctness"]
registries = []
egress_allow = []
secrets = []
is_factory = true
"#;

    #[test]
    fn tick_refuses_factory_entry_while_selfmod_gate_is_down() {
        // The tick gate composes exactly like `tick` does (11A §2): one
        // registry text -> `load_settings` + `schedulable`; the
        // factory-marked entry refuses while the flag is down, a human
        // flip opens exactly that gate, and any plain repo schedules.
        let repos = parse_registry(SELFMOD_REGISTRY).expect("registry parses");
        let cfg = find(&repos, "factory").expect("factory entry present");
        let closed = load_settings(SELFMOD_REGISTRY);
        let reason = schedulable(&closed, cfg).expect_err("closed gate refuses the factory");
        assert!(reason.contains("self-modification gate"), "{reason}");
        let open = load_settings(&format!(
            "{SELFMOD_REGISTRY}[settings]\nself_modification = true\n"
        ));
        assert_eq!(schedulable(&open, cfg), Ok(()));
    }

    #[test]
    fn registry_settings_unreadable_is_closed_readable_is_exact() {
        // The per-tick read: missing file = every gate CLOSED (absence is
        // never permission); a written `[settings]` table is honored on
        // the next read without any restart (11A §2).
        let n = TMP_SEQ.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "factory-worker-test-{}-{n}-settings.toml",
            std::process::id(),
        ));
        let _ = std::fs::remove_file(&path);
        assert!(
            !registry_settings(&path).self_modification,
            "unreadable registry = gates closed"
        );
        std::fs::write(&path, "[settings]\nself_modification = true\n").unwrap();
        assert!(registry_settings(&path).self_modification);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn infra_bound_parks_with_packet() {
        // Below the bound: silent retry. At it: `Escalated { InfraFault }`,
        // state `Escalated`, packet written.
        let (store, db_path) = temp_store("infra-bound");
        let id = implementing_task(&store);
        let mut out = Vec::new();
        for i in 1..INFRA_FAULT_BOUND {
            store
                .record(
                    id,
                    &TaskEvent::AgentRunFailed {
                        run_id: format!("r{i}"),
                        kind: FailureKind::Infrastructure,
                    },
                    &format!("infra:{i}"),
                )
                .expect("record infra fault");
            enforce_infra_bound(&store, id, &mut out).expect("bound");
            assert_eq!(
                store.project(id).unwrap().state,
                TaskState::Implementing,
                "below the bound the task retries in place"
            );
        }
        store
            .record(
                id,
                &TaskEvent::AgentRunFailed {
                    run_id: format!("r{INFRA_FAULT_BOUND}"),
                    kind: FailureKind::Infrastructure,
                },
                "infra:bound",
            )
            .expect("record the bounded fault");
        enforce_infra_bound(&store, id, &mut out).expect("bound");
        assert_eq!(
            store.project(id).unwrap().state,
            TaskState::Escalated,
            "at the bound the task parks"
        );
        let packet = store
            .latest_escalation(id)
            .unwrap()
            .expect("packet written");
        assert!(
            packet.contains(&format!(
                "{INFRA_FAULT_BOUND} consecutive faults (AgentRunFailed(Infrastructure) or launch-crash interrupts)"
            )),
            "{packet}"
        );
        assert!(packet.contains("infra_fault"), "{packet}");
        let log = String::from_utf8(out).expect("utf8");
        assert!(log.contains("parked Escalated (infra_fault)"), "{log}");
        // Resume leg (real events, no forge): `EscalationResume` returns
        // the row to Implementing and cuts the fault tail — the bound
        // stays silent, the fresh fault is the first of a new streak.
        store
            .record(id, &TaskEvent::EscalationResume, "resume:1")
            .expect("resume");
        assert_eq!(
            store.project(id).unwrap().state,
            TaskState::Implementing,
            "resume returns the row to its pre-escalation state"
        );
        let replay = store.replay(id).unwrap();
        assert_eq!(
            infra_fail_streak(&replay),
            0,
            "the resume event cuts the tail"
        );
        store
            .record(
                id,
                &TaskEvent::AgentRunFailed {
                    run_id: "r-resume-1".into(),
                    kind: FailureKind::Infrastructure,
                },
                "infra:resume:1",
            )
            .expect("first fault of the new streak");
        enforce_infra_bound(&store, id, &mut std::io::sink()).expect("below bound");
        assert_eq!(
            store.project(id).unwrap().state,
            TaskState::Implementing,
            "streak 1 < bound: retry in place"
        );
        // Non-retry guard: the bound's park belongs to the retry states.
        // A forged `AwaitingMerge` projection (drift/daemon-shape test;
        // production never forges) with a live streak behind it must NOT
        // park — the watch loop never spins on infra retries.
        store
            .forge_task_state(id, &TaskState::AwaitingMerge)
            .expect("forge");
        let replay = store.replay(id).unwrap();
        assert_eq!(infra_fail_streak(&replay), 1);
        enforce_infra_bound(&store, id, &mut std::io::sink()).expect("guard silent");
        assert_eq!(
            store.project(id).unwrap().state,
            TaskState::AwaitingMerge,
            "AwaitingMerge is not a retry-in-place state; the bound does not park it"
        );
        clean(&db_path);
    }

    #[test]
    fn prelaunch_infra_spin_crosses_bound_and_parks() {
        // Round-2 item 4, spin leg: with no run row (attempts == 0) the old
        // key `infra_failed:{task}:prelaunch` pinned ONE event forever —
        // every tick collided, the streak stayed 1, and the task retried
        // in place indefinitely. Ticking `record_infra_fault` the way the
        // worker's drive-error path does must now GROW the streak and park
        // at the bound.
        let (store, db_path) = temp_store("prelaunch-spin");
        let id = implementing_task(&store);
        let mut out = Vec::new();
        for tick in 1..INFRA_FAULT_BOUND {
            record_infra_fault(&store, id, &mut out).expect("fault tick");
            assert_eq!(
                store.project(id).unwrap().state,
                TaskState::Implementing,
                "tick {tick} below the bound: quiet retry"
            );
        }
        let replay = store.replay(id).unwrap();
        assert_eq!(
            infra_fail_streak(&replay),
            INFRA_FAULT_BOUND - 1,
            "every tick appended its own event: {:?}",
            replay
                .iter()
                .map(|r| r.dedup_key.as_str())
                .collect::<Vec<_>>()
        );
        assert!(
            String::from_utf8(out.clone()).expect("utf8").is_empty(),
            "below the bound nothing is printed"
        );
        record_infra_fault(&store, id, &mut out).expect("bounded tick");
        assert_eq!(
            store.project(id).unwrap().state,
            TaskState::Escalated,
            "the prelaunch spin crosses the bound and parks"
        );
        let log = String::from_utf8(out).expect("utf8");
        assert_eq!(
            log.matches("parked Escalated (infra_fault)").count(),
            1,
            "{log}"
        );
        clean(&db_path);
    }

    #[test]
    fn resume_cycle_parks_again_at_the_exact_bound() {
        // Round-2 item 4, creep leg: after a park+resume the second cycle's
        // park used to collide on the spent `infra_bound:{id}:{streak}` key
        // — no event appended (row UNPARKED) yet the packet and the
        // "parked" log fired anyway; the park itself crept to streak
        // bound+1. Second cycle must retry quietly below the bound, park
        // exactly at it, and never packet without appending.
        let (store, db_path) = temp_store("resume-bound-cycle");
        let id = implementing_task(&store);
        let mut out = Vec::new();
        for _ in 0..INFRA_FAULT_BOUND {
            record_infra_fault(&store, id, &mut out).expect("cycle-1 fault");
        }
        assert_eq!(store.project(id).unwrap().state, TaskState::Escalated);
        store
            .record(id, &TaskEvent::EscalationResume, "resume:1")
            .expect("resume");
        assert_eq!(store.project(id).unwrap().state, TaskState::Implementing);
        for tick in 1..INFRA_FAULT_BOUND {
            record_infra_fault(&store, id, &mut out).expect("cycle-2 fault");
            assert_eq!(
                store.project(id).unwrap().state,
                TaskState::Implementing,
                "cycle 2 tick {tick} retries in place"
            );
        }
        record_infra_fault(&store, id, &mut out).expect("cycle-2 bounded");
        assert_eq!(
            store.project(id).unwrap().state,
            TaskState::Escalated,
            "cycle 2 parks at the exact bound, no creep"
        );
        let log = String::from_utf8(out.clone()).expect("utf8");
        assert_eq!(
            log.matches("parked Escalated (infra_fault)").count(),
            2,
            "one park verdict per real park: {log}"
        );
        // A replayed bound check with no new fault dedups: no third verdict
        // over an already-parked row, and no packet rewrite.
        enforce_infra_bound(&store, id, &mut out).expect("idempotent");
        let log = String::from_utf8(out).expect("utf8");
        assert_eq!(
            log.matches("parked Escalated (infra_fault)").count(),
            2,
            "a collided append fires no consequences: {log}"
        );
        clean(&db_path);
    }

    #[test]
    fn infra_streak_counts_and_resets() {
        // M4-review defect 8: the bound is derived from the replay tail —
        // any other event resets it.
        let f = |kind: FailureKind| TaskEvent::AgentRunFailed {
            run_id: "r".into(),
            kind,
        };
        let infra = f(FailureKind::Infrastructure);
        let rec = |e: TaskEvent| Recorded {
            seq: 0,
            task_id: 1,
            dedup_key: String::new(),
            at: Utc::now(),
            event: e,
        };
        let events = Vec::new();
        assert_eq!(infra_fail_streak(&events), 0);
        let events = vec![rec(infra.clone()), rec(infra.clone())];
        assert_eq!(infra_fail_streak(&events), 2);
        // Round-2 item 4: the launch-crash interrupt shape COUNTS — a run
        // row left interrupted with no exit code is the same docker/exec
        // fault, and treating it as a reset let crash-loops spin forever.
        let events = vec![
            rec(infra.clone()),
            rec(infra.clone()),
            rec(TaskEvent::AgentRunInterrupted {
                run_id: "r2".into(),
                reason: InterruptReason::ProcessExit { code: None },
            }),
        ];
        assert_eq!(infra_fail_streak(&events), 3);
        // A stop signal is a human touch, not an infra fault: reset.
        let events = vec![
            rec(infra.clone()),
            rec(TaskEvent::AgentRunInterrupted {
                run_id: "r2".into(),
                reason: InterruptReason::Signaled {
                    signal: "TERM".into(),
                },
            }),
        ];
        assert_eq!(infra_fail_streak(&events), 0);
        // A progress event mid-log cuts the streak; only the tail counts.
        let events = vec![
            rec(infra.clone()),
            rec(TaskEvent::Answered {
                actor: "operator".into(),
            }),
            rec(infra.clone()),
            rec(infra.clone()),
        ];
        assert_eq!(infra_fail_streak(&events), 2);
        // Task 41 (2026-12-12/13): the drive's OWN start event is retry,
        // not progress — it is NEUTRAL to the streak. Every implementer
        // drive records ImplementationStarted before its fault lands;
        // counting it as a cut pinned the streak at 1 across 118 drives
        // and INFRA_FAULT_BOUND never fired (the silent spin the bound
        // exists to stop).
        let events = vec![
            rec(TaskEvent::ImplementationStarted {
                run_id: "impl-1".into(),
            }),
            rec(infra.clone()),
            rec(TaskEvent::ImplementationStarted {
                run_id: "impl-2".into(),
            }),
            rec(infra.clone()),
            rec(infra.clone()),
        ];
        assert_eq!(infra_fail_streak(&events), 3);
        // A different failure kind resets too.
        let events = vec![rec(infra), rec(f(FailureKind::Agent))];
        assert_eq!(infra_fail_streak(&events), 0);
    }

    #[test]
    fn infra_bound_parks_through_drive_starts() {
        // Task 41 (2026-12-12/13), the production loop shape end to end:
        // every retry drive records ImplementationStarted, the implementer
        // completes silently, the check-phase fault lands as
        // AgentRunFailed(Infrastructure), and the next tick starts a new
        // drive. The drive's own start used to cut the trailing streak to
        // 1 every tick — INFRA_FAULT_BOUND never fired and the task spun
        // 118 drives. With the start event neutral the streak grows through
        // the drives and the bound parks.
        let (store, db_path) = temp_store("impl-started-bound");
        let id = implementing_task(&store);
        let mut out = Vec::new();
        for i in 1..=INFRA_FAULT_BOUND {
            let run_id = format!("factory-task{id}-implementer-{i}");
            store
                .record(
                    id,
                    &TaskEvent::ImplementationStarted {
                        run_id: run_id.clone(),
                    },
                    &format!("impl:{id}:{i}"),
                )
                .expect("drive start");
            store
                .record(
                    id,
                    &TaskEvent::AgentRunFailed {
                        run_id,
                        kind: FailureKind::Infrastructure,
                    },
                    &format!("infra:{id}:{i}"),
                )
                .expect("check-phase fault");
            enforce_infra_bound(&store, id, &mut out).expect("bound");
            if i < INFRA_FAULT_BOUND {
                assert_eq!(
                    store.project(id).unwrap().state,
                    TaskState::Implementing,
                    "tick {i} below the bound: quiet retry"
                );
            }
        }
        assert_eq!(
            store.project(id).unwrap().state,
            TaskState::Escalated,
            "at the bound the production-shaped loop parks"
        );
        assert!(
            String::from_utf8(out)
                .expect("utf8")
                .contains("parked Escalated (infra_fault)"),
            "the park line prints"
        );
        clean(&db_path);
    }
    #[test]
    fn tick_skips_an_anomalous_task_and_parks_scheduling() {
        // A3 (M4-review): the projection-vs-replay divergence is the board
        // bug this remediation repairs. A forged row (stored state !=
        // replay projection) must never be scheduled: `tick` verifies,
        // prints the ANOMALY line, counts it in `TickReport::anomalous`,
        // and leaves the task untouched (no lease churn, no dispatch).
        // A well-formed neighbour schedules normally beside it.
        let (store, db_path) = temp_store("tick-anomaly");
        let bad = implementing_task(&store);
        // Forge: replay says `Implementing`, the row lies `Received`.
        store
            .forge_task_state(bad, &TaskState::Received)
            .expect("forge");
        assert!(
            !store.verify_projection(bad).unwrap(),
            "the forged row is detectably anomalous"
        );
        // One worker on the same db, built through the single guarded ladder
        // (`worker_on`): the inline copy of that ladder used to set the four
        // knobs here unguarded, which is what let a peer's `Worker::new` read
        // this test's `FACTORY_CONFIG` mid-flight.
        let (worker, dir) = worker_on(db_path.as_path(), "tick-anomaly");
        let mut out = Vec::new();
        let report = worker.tick(&mut out).expect("tick");
        let log = String::from_utf8(out).expect("utf8");
        assert_eq!(report.anomalous, 1, "the forged row is counted: {log}");
        assert!(log.contains(&format!("task {bad}: ANOMALY")), "{log}");
        assert_eq!(report.claimed, 0, "an anomalous row is never claimed");
        // Untouched: still anomalous, still `Received`, no lease stamped.
        assert!(!store.verify_projection(bad).unwrap());
        assert_eq!(store.project(bad).unwrap().state, TaskState::Received);
        // The tick also swept traces (idempotent: nothing expired here).
        assert_eq!(report.failed + report.claimed, 0, "nothing dispatched");
        let _ = std::fs::remove_dir_all(&dir);
        clean(&db_path);
    }

    #[test]
    fn housekeeping_runs_once_at_boot_and_never_fails_the_loop() {
        // 12A §11 wiring: the first pass runs before the first tick (boot
        // is where the previous daemon life's orphans concentrate) and
        // latches the throttle clock; a second pass inside the window is
        // silent. The sweep is hygiene, never a daemon fault: whatever
        // the docker state (the gate image has no docker at all), the
        // pass returns Ok — a failure prints the skip line and the next
        // pass retries.
        let (_store, db_path) = temp_store("housekeeping");
        let (worker, dir) = worker_on(db_path.as_path(), "housekeeping");
        let mut out = Vec::new();
        let mut last: Option<Instant> = None;
        worker
            .housekeeping(&mut last, &mut out)
            .expect("housekeeping never fails the loop");
        assert!(last.is_some(), "the first pass latches the throttle clock");
        out.clear();
        worker
            .housekeeping(&mut last, &mut out)
            .expect("the throttled pass is still ok");
        assert!(
            out.is_empty(),
            "a pass inside the window is silent: {out:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
        clean(&db_path);
    }

    /// A worker on the same db file as `store`, with the standard knob
    /// ladder — the single guarded construction every worker test uses.
    fn worker_on(db_path: &std::path::Path, tag: &str) -> (Worker, std::path::PathBuf) {
        // The whole ladder + construction is the critical section (the CLI's
        // M4-review nit 22 guard, same reasoning): `Worker::new` resolves its
        // paths from the process env, so a peer test's `set_var` landing
        // between these lines and `Worker::new` hands THIS worker another
        // test's `config_path` — and a test that then writes its settings
        // file writes a file it no longer reads. That is how
        // `cap_zero_parks_dispatch_loudly…` went red on an unrelated tree:
        // the cap line never printed because the settings it wrote had been
        // re-pointed at a peer's empty registry.
        let _env = env_guard();
        let dir =
            std::env::temp_dir().join(format!("factory-worker-test-{}-{tag}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        std::env::set_var("FACTORY_TRACES_DIR", dir.join("traces"));
        std::env::set_var("FACTORY_PROMPTS_DIR", dir.join("prompts"));
        std::env::set_var("FACTORY_CONFIG", dir.join("repos.toml"));
        let worker = Worker::new(
            Vec::new(),
            Store::open(db_path).expect("second store"),
            GitHub::from_token(String::new()),
            dir.join("id_ed25519"),
            dir.join("known_hosts"),
        )
        .expect("worker");
        (worker, dir)
    }

    #[test]
    fn a_rejected_append_prints_but_leaves_the_daemon_claiming() {
        // M5 review round-1 finding 6: a rejected append is a BENIGN race
        // (a human resume/cancel, or a peer tick, moved the row under the
        // worker). It prints the anomaly line, changes nothing, and must
        // NOT latch — the next tick claims and walks the open task exactly
        // as a healthy daemon does. The latch class is the A3 anomaly
        // (projection ≠ replay), which a transition rejection is not.
        let (store, db_path) = temp_store("reg-race-append");
        let id = implementing_task(&store);
        let (worker, dir) = worker_on(&db_path, "reg-race-append");
        assert!(
            !worker.regulator.latched(),
            "a fresh daemon boot is unlatched"
        );
        // The race: `PlanApproved` is legal only from
        // `AwaitingPlanApproval`; the row projects `Implementing`, so
        // `apply` refuses and the append helper prints the anomaly.
        let mut trip_out = Vec::new();
        let appended = append_event(
            &worker.store,
            id,
            TaskEvent::PlanApproved {
                plan_version_id: 9,
                actor: "human".into(),
            },
            "reg-race:approve:9",
            &mut trip_out,
        )
        .expect("append");
        let trip = String::from_utf8(trip_out).expect("utf8");
        assert!(!appended, "the rejected append changed nothing");
        assert!(
            trip.contains(&format!(
                "task {id}: anomaly, event reg-race:approve:9 rejected"
            )),
            "the anomaly print format is unchanged: {trip}"
        );
        assert!(
            !trip.contains("REGULATOR-FAULT"),
            "a benign human race must not latch the daemon: {trip}"
        );
        assert!(
            !worker.regulator.latched(),
            "the rejection leaves the latch up"
        );
        // The next tick: claiming proceeds — the healthy walk runs.
        let mut out = Vec::new();
        let report = worker.tick(&mut out).expect("tick");
        let log = String::from_utf8(out).expect("utf8");
        assert_eq!(report.anomalous, 0, "a moved row is not anomalous: {log}");
        assert!(!log.contains("REGULATOR-FAULT"), "{log}");
        assert_eq!(report.skipped, 1, "the open task was walked: {log}");
        assert!(
            log.contains(&format!("task {id}: repo")),
            "the claim/dispatch walk ran after the race: {log}"
        );
        assert_eq!(
            store.project(id).expect("project").state,
            TaskState::Implementing
        );
        assert!(
            !worker.regulator.latched(),
            "walking an open row after the race latches nothing"
        );
        assert!(
            store.claim(id, "someone-else", 60).expect("claim"),
            "the unlatched daemon walked the row and released it — the walk never parked it"
        );
        let _ = std::fs::remove_dir_all(&dir);
        clean(&db_path);
    }

    #[test]
    fn the_regulator_packet_is_written_exactly_once_across_latched_ticks() {
        // A3 actuator: one latch, ONE escalation packet — never one per
        // tick. Round-1 finding 6 left the A3 anomaly (stored projection
        // ≠ event replay) as the ONLY trip class, so the trip here is a
        // forged row: the first tick latches, two more ticks park the row
        // quietly, and the escalations table holds exactly one
        // `regulator_fault` row for it, the loud `REGULATOR-FAULT:` line
        // printed exactly once across all three ticks, the packet naming
        // the mismatch.
        let (store, db_path) = temp_store("reg-packet-once");
        let id = implementing_task(&store);
        // Forge: replay says `Implementing`, the row lies `Received`.
        store
            .forge_task_state(id, &TaskState::Received)
            .expect("forge");
        let (worker, dir) = worker_on(&db_path, "reg-packet-once");
        let mut o1 = Vec::new();
        worker.tick(&mut o1).expect("tripping tick");
        let mut o2 = Vec::new();
        worker.tick(&mut o2).expect("latched tick 2");
        let mut o3 = Vec::new();
        worker.tick(&mut o3).expect("latched tick 3");
        let mut log = String::from_utf8(o1).expect("utf8");
        log.push_str(&String::from_utf8(o2).expect("utf8"));
        log.push_str(&String::from_utf8(o3).expect("utf8"));
        assert!(worker.regulator.latched(), "the mismatch latched");
        assert_eq!(
            log.matches("REGULATOR-FAULT:").count(),
            1,
            "the latch prints once, never per tick: {log}"
        );
        // Exactly one escalations row for the latch (rusqlite is a
        // dev-dep; a WAL reader sees the committed write).
        let conn = rusqlite::Connection::open(&db_path).expect("read conn");
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM escalations WHERE reason = 'regulator_fault'",
                rusqlite::params![],
                |r| r.get(0),
            )
            .expect("count");
        assert_eq!(count, 1, "one packet per latch, two ticks later");
        drop(conn);
        let packet = store
            .latest_escalation(id)
            .expect("packet")
            .expect("the latch wrote its packet");
        assert!(
            packet.contains(&format!("task {id}"))
                && packet.contains("stored projection disagrees with the event replay"),
            "the summary names the first triggering task and its mismatch: {packet}"
        );
        assert!(
            packet.contains("regulator_fault"),
            "the recommendation carries the reason: {packet}"
        );
        let _ = std::fs::remove_dir_all(&dir);
        clean(&db_path);
    }

    #[test]
    fn a_fresh_daemon_boots_unlatched_and_claims_open_tasks() {
        // A3 actuator, negative control: the park has a cost only when
        // anomalies land. A fresh worker boots unlatched, a LEGAL append
        // latches nothing, and the tick's claim/dispatch walk runs
        // normally (here: the open task is claimed and stops at the
        // registry check — no repos configured — which lives strictly
        // PAST the claim, so its print proves claiming happened).
        let (store, db_path) = temp_store("reg-healthy");
        let id = implementing_task(&store);
        let (worker, dir) = worker_on(&db_path, "reg-healthy");
        let mut out = Vec::new();
        let run_id = format!("factory-task{id}-implementer-1");
        let appended = append_event(
            &worker.store,
            id,
            TaskEvent::AgentRunInterrupted {
                run_id: run_id.clone(),
                reason: InterruptReason::ProcessExit { code: None },
            },
            &format!("interrupt:{run_id}"),
            &mut out,
        )
        .expect("healthy append");
        assert!(appended, "a legal transition appends");
        assert!(
            !worker.regulator.latched(),
            "a healthy append latches nothing"
        );
        let report = worker.tick(&mut out).expect("tick");
        let log = String::from_utf8(out).expect("utf8");
        assert_eq!(report.anomalous, 0, "nothing anomalous: {log}");
        assert!(
            !log.contains("REGULATOR-FAULT"),
            "no latch, no latch line: {log}"
        );
        assert_eq!(report.skipped, 1, "the open task was walked: {log}");
        assert!(
            log.contains(&format!("task {id}: repo")),
            "the walk reached the registry refusal, which lives past the claim: {log}"
        );
        assert!(!worker.regulator.latched());
        assert_eq!(
            store.project(id).expect("project").state,
            TaskState::Implementing
        );
        assert!(
            store.claim(id, "someone-else", 60).expect("claim"),
            "the walk released its lease for the next holder"
        );
        let _ = std::fs::remove_dir_all(&dir);
        clean(&db_path);
    }

    // ---- M5 P2: post-merge outcome observer ----

    /// Two repos: `watched` carries the explicit 7-day window, `unwatched`
    /// opts out with `outcome_watch_days = 0`.
    const OUTCOME_REGISTRY: &str = r#"
[[repos]]
name = "watched"
github = { owner = "octo", repo = "watched" }
checkout = "/c"
base_branch = "master"
runner_image = "img"
checks = []
protected_paths = []
env_allowlist = []
worktrees_root = "/w"
required_checks = []
reviewers = ["correctness"]
registries = []
egress_allow = []
secrets = []
outcome_watch_days = 7

[[repos]]
name = "unwatched"
github = { owner = "octo", repo = "unwatched" }
checkout = "/c"
base_branch = "master"
runner_image = "img"
checks = []
protected_paths = []
env_allowlist = []
worktrees_root = "/w"
required_checks = []
reviewers = ["correctness"]
registries = []
egress_allow = []
secrets = []
outcome_watch_days = 0
"#;

    /// Scripted seam answer: fixed result + call count + the args of the
    /// latest call. `Clone` shares one state cell, so the Box in the
    /// worker and the test handle see the same truth.
    #[derive(Clone)]
    struct ScriptedProbe {
        state: Arc<Mutex<ProbeState>>,
    }
    struct ProbeState {
        calls: u32,
        last: Option<(u64, DateTime<Utc>, i64)>,
        answer: Result<Option<(String, OutcomeRegressionKind, String)>, String>,
    }
    impl ScriptedProbe {
        fn new(answer: Result<Option<(String, OutcomeRegressionKind, String)>, String>) -> Self {
            Self {
                state: Arc::new(Mutex::new(ProbeState {
                    calls: 0,
                    last: None,
                    answer,
                })),
            }
        }
        fn calls(&self) -> u32 {
            self.state.lock().unwrap().calls
        }
        fn last_call(&self) -> Option<(u64, DateTime<Utc>, i64)> {
            self.state.lock().unwrap().last
        }
    }
    impl OutcomeProbe for ScriptedProbe {
        fn observe(
            &self,
            _owner: &str,
            _repo: &str,
            pr_number: u64,
            merged_at: DateTime<Utc>,
            watch_days: i64,
            _now: DateTime<Utc>,
        ) -> Result<Option<(String, OutcomeRegressionKind, String)>, String> {
            let mut st = self.state.lock().unwrap();
            st.calls += 1;
            st.last = Some((pr_number, merged_at, watch_days));
            st.answer.clone()
        }
    }

    /// A task walked to `Merged` (PR #25), with the `Merged` event's
    /// recorded time PINNED to `merged_at` — the observer reads `recorded
    /// .at` as `merged_at`, so the window and throttle math must be
    /// deterministic, not wall-clock-relative.
    fn merged_task_at(
        store: &Store,
        db_path: &std::path::Path,
        repo: &str,
        merged_at: DateTime<Utc>,
    ) -> u64 {
        let id = store.create_task("merged thing", repo).expect("create");
        let sha = "f".repeat(40);
        let evs: Vec<(TaskEvent, String)> = vec![
            (
                TaskEvent::PlanningStarted {
                    run_id: format!("factory-task{id}-planner-1"),
                },
                format!("m5t:plan:{id}"),
            ),
            (
                TaskEvent::PlanGenerated {
                    plan_version_id: 1,
                    hash: "h".into(),
                    tier: RiskTier::Tier2,
                },
                format!("m5t:gen:{id}:1"),
            ),
            (
                TaskEvent::PlanApproved {
                    plan_version_id: 1,
                    actor: "human".into(),
                },
                format!("m5t:appr:{id}:1"),
            ),
            (
                TaskEvent::ImplementationStarted {
                    run_id: format!("factory-task{id}-implementer-1"),
                },
                format!("m5t:impl:{id}"),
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
                format!("m5t:ci:{id}:{sha}"),
            ),
            (
                TaskEvent::ReviewStarted {
                    head_sha: sha.clone(),
                },
                format!("m5t:rev:{id}:{sha}"),
            ),
            (
                TaskEvent::FindingsConsolidated {
                    head_sha: sha.clone(),
                    blocking: 0,
                },
                format!("m5t:cons:{id}:{sha}"),
            ),
            (TaskEvent::Merged { sha }, format!("m5t:merged:{id}")),
        ];
        for (e, k) in &evs {
            store.record(id, e, k).expect("walk");
        }
        assert_eq!(store.project(id).expect("project").state, TaskState::Merged);
        // Pin the merge's recorded time (the column is what `replay`
        // returns as `Recorded::at`).
        let conn = rusqlite::Connection::open(db_path).expect("read conn");
        conn.execute(
            "UPDATE task_events SET at = ?1 WHERE task_id = ?2 AND dedup_key = ?3",
            rusqlite::params![
                merged_at.to_rfc3339(),
                id as i64,
                format!("m5t:merged:{id}")
            ],
        )
        .expect("pin merged_at");
        drop(conn);
        let seen = store
            .replay(id)
            .expect("replay")
            .into_iter()
            .rev()
            .find(|r| matches!(r.event, TaskEvent::Merged { .. }))
            .expect("merged event")
            .at;
        assert_eq!(seen, merged_at, "the pinned time is what the replay shows");
        id
    }

    /// A worker over the outcome registry; tests swap `outcome_probe`.
    fn outcome_worker(db_path: &std::path::Path, tag: &str) -> (Worker, std::path::PathBuf) {
        let (mut worker, dir) = worker_on(db_path, tag);
        worker.repos = parse_registry(OUTCOME_REGISTRY).expect("outcome registry");
        (worker, dir)
    }

    fn count_escalations(db_path: &std::path::Path, reason: &str) -> i64 {
        let conn = rusqlite::Connection::open(db_path).expect("read conn");
        conn.query_row(
            "SELECT COUNT(*) FROM escalations WHERE reason = ?1",
            rusqlite::params![reason],
            |r| r.get(0),
        )
        .expect("count")
    }

    fn outcome_events(store: &Store, id: u64) -> usize {
        store
            .replay(id)
            .expect("replay")
            .iter()
            .filter(|r| matches!(r.event, TaskEvent::OutcomeRegression { .. }))
            .count()
    }

    /// P3 §9.7 integration contract: the classification the probe reports
    /// rides into the recorded event's `kind` field — the behavior harvest
    /// joins on it, never on the summary prose. The field did not exist
    /// before P3, so this fails until the observer threads it through.
    #[test]
    fn outcome_regression_event_carries_structured_kind() {
        let cases = [
            (
                "b".repeat(40),
                "revert bbbb: a revert touching 1 of the PR's files".to_string(),
                OutcomeRegressionKind::Revert,
            ),
            (
                "c".repeat(40),
                "follow-up fix cccc: a fixup touching 1 of the PR's files".to_string(),
                OutcomeRegressionKind::FollowUpFix,
            ),
        ];
        for (i, (sha, summary, expected)) in cases.into_iter().enumerate() {
            let tag = format!("outcome-kind-{i}");
            let (store, db_path) = temp_store(&tag);
            let merged_at = outcome_now();
            let id = merged_task_at(&store, &db_path, "watched", merged_at);
            let (mut worker, dir) = outcome_worker(&db_path, &tag);
            worker.outcome_probe = Box::new(ScriptedProbe::new(Ok(Some((sha, expected, summary)))));
            worker
                .observe_merged_outcomes(merged_at + TimeDelta::hours(1), &mut Vec::new())
                .expect("observe");
            let kinds: Vec<Option<OutcomeRegressionKind>> = store
                .replay(id)
                .expect("replay")
                .iter()
                .filter_map(|r| match &r.event {
                    TaskEvent::OutcomeRegression { kind, .. } => Some(*kind),
                    _ => None,
                })
                .collect();
            assert_eq!(
                kinds,
                vec![Some(expected)],
                "the recorded event carries the probe's classification"
            );
            let _ = std::fs::remove_dir_all(&dir);
            clean(&db_path);
        }
    }

    /// The deterministic anchor: a fixed noon UTC instant so `+1h` / `+2h`
    /// are always the same calendar day and `+25h` always the next.
    fn outcome_now() -> DateTime<Utc> {
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2026, 12, 1, 12, 0, 0).unwrap()
    }

    #[test]
    fn outcome_regression_records_once_and_packets_once() {
        // (a) Some ⇒ event recorded once; next day the same-sha probe hits
        // the dedup key ⇒ record false ⇒ EXACTLY one packet row and one
        // loud print across both ticks (the packet-once rule).
        let (store, db_path) = temp_store("outcome-record");
        let merged_at = outcome_now();
        let id = merged_task_at(&store, &db_path, "watched", merged_at);
        let (mut worker, dir) = outcome_worker(&db_path, "outcome-record");
        let sha = "b".repeat(40);
        let summary = format!(
            "revert {}: one fixup commit touching 2 of the PR's files",
            &sha[..7]
        );
        let probe = ScriptedProbe::new(Ok(Some((
            sha.clone(),
            OutcomeRegressionKind::Revert,
            summary.clone(),
        ))));
        worker.outcome_probe = Box::new(probe.clone());
        let mut o1 = Vec::new();
        worker
            .observe_merged_outcomes(merged_at + TimeDelta::hours(1), &mut o1)
            .expect("observe 1");
        let log1 = String::from_utf8(o1).expect("utf8");
        assert_eq!(probe.calls(), 1, "in window, first day probes once: {log1}");
        assert_eq!(
            probe.last_call(),
            Some((25, merged_at, 7)),
            "the probe saw the PrCreated number, the pinned merged_at, the repo window"
        );
        assert_eq!(outcome_events(&store, id), 1, "one observation event");
        assert_eq!(
            count_escalations(&db_path, "outcome_regression"),
            1,
            "packet on the append"
        );
        assert_eq!(
            log1.matches("OUTCOME-REGRESSION").count(),
            1,
            "the loud print fires once: {log1}"
        );
        assert!(
            log1.contains(&format!("OUTCOME-REGRESSION task {id}: {summary}")),
            "the print carries the summary verbatim: {log1}"
        );
        // Next calendar day: throttle releases, the probe runs again, the
        // SAME sha dedups ⇒ record false ⇒ silent — no second packet, no
        // second print.
        let mut o2 = Vec::new();
        worker
            .observe_merged_outcomes(merged_at + TimeDelta::hours(25), &mut o2)
            .expect("observe 2");
        let log2 = String::from_utf8(o2).expect("utf8");
        assert_eq!(probe.calls(), 2, "the next day probes again");
        assert_eq!(
            log2.matches("OUTCOME-REGRESSION").count(),
            0,
            "dedup-false records no packet and prints nothing: {log2}"
        );
        assert_eq!(
            count_escalations(&db_path, "outcome_regression"),
            1,
            "exactly ONE packet row across both ticks"
        );
        assert_eq!(outcome_events(&store, id), 1, "still one event");
        assert_eq!(
            store.project(id).expect("project").state,
            TaskState::Merged,
            "the no-op self-loop never un-closes the row"
        );
        assert!(
            !worker.regulator.latched(),
            "a legal outcome append latches nothing"
        );
        let _ = std::fs::remove_dir_all(&dir);
        clean(&db_path);
    }

    #[test]
    fn outcome_throttle_probes_once_per_calendar_day() {
        // (b) Two observations on one calendar day ⇒ ONE probe call; the
        // next day releases the throttle.
        let (store, db_path) = temp_store("outcome-throttle");
        let merged_at = outcome_now();
        let id = merged_task_at(&store, &db_path, "watched", merged_at);
        let (mut worker, dir) = outcome_worker(&db_path, "outcome-throttle");
        let probe = ScriptedProbe::new(Ok(None));
        worker.outcome_probe = Box::new(probe.clone());
        worker
            .observe_merged_outcomes(merged_at + TimeDelta::hours(1), &mut Vec::new())
            .expect("first");
        worker
            .observe_merged_outcomes(merged_at + TimeDelta::hours(2), &mut Vec::new())
            .expect("same day");
        assert_eq!(probe.calls(), 1, "one call per task per calendar day");
        assert_eq!(
            *worker.outcome_seen.borrow().get(&id).expect("stamp"),
            (merged_at + TimeDelta::hours(1)).date_naive(),
            "the stamp carries the calendar day of the call (both calls are the pinned day)"
        );
        worker
            .observe_merged_outcomes(merged_at + TimeDelta::hours(25), &mut Vec::new())
            .expect("next day");
        assert_eq!(probe.calls(), 2, "a new calendar day gets its one call");
        let _ = std::fs::remove_dir_all(&dir);
        clean(&db_path);
    }

    #[test]
    fn outcome_window_expiry_never_probes_and_evicts_the_throttle() {
        // (c) Past `merged_at + watch_days` the observer stops calling
        // GitHub entirely and drops the throttle entry; an
        // `outcome_watch_days = 0` repo never probes at all.
        let (store, db_path) = temp_store("outcome-expiry");
        let merged_at = outcome_now();
        let expired = merged_task_at(&store, &db_path, "watched", merged_at);
        let opted_out = merged_task_at(&store, &db_path, "unwatched", merged_at);
        let (mut worker, dir) = outcome_worker(&db_path, "outcome-expiry");
        let probe = ScriptedProbe::new(Ok(Some((
            "a".repeat(40),
            OutcomeRegressionKind::FollowUpFix,
            "would have fired".into(),
        ))));
        worker.outcome_probe = Box::new(probe.clone());
        // Pre-seeded stamps: the expiry leg must EVICT, not just skip.
        let now = merged_at + TimeDelta::days(8);
        worker
            .outcome_seen
            .borrow_mut()
            .insert(expired, now.date_naive());
        worker
            .outcome_seen
            .borrow_mut()
            .insert(opted_out, now.date_naive());
        let mut out = Vec::new();
        worker
            .observe_merged_outcomes(now, &mut out)
            .expect("observe");
        assert_eq!(
            probe.calls(),
            0,
            "expired window and watch_days=0 never hit the API"
        );
        assert!(
            !worker.outcome_seen.borrow().contains_key(&expired),
            "window expiry evicts the throttle entry"
        );
        assert_eq!(outcome_events(&store, expired), 0, "nothing recorded");
        assert_eq!(
            followup_rows(&db_path).len(),
            0,
            "no probe, no event, no follow-up: the opt-out covers the loop too"
        );
        let _ = std::fs::remove_dir_all(&dir);
        clean(&db_path);
    }

    #[test]
    fn outcome_probe_fault_is_infra_path_not_a_regulator_trip() {
        // (d) `Err` from the seam takes the record_infra_fault shape
        // (anomaly print surface, below-bound silent retry) and MUST NOT
        // latch the worker's regulator: a GitHub blip on a closed row is
        // a fault, not a state-machine anomaly — same split as tick's
        // verify-fault arm. The failed call still consumed the day.
        let (store, db_path) = temp_store("outcome-fault");
        let merged_at = outcome_now();
        let id = merged_task_at(&store, &db_path, "watched", merged_at);
        let (mut worker, dir) = outcome_worker(&db_path, "outcome-fault");
        let probe = ScriptedProbe::new(Err("gh: api boom".into()));
        worker.outcome_probe = Box::new(probe.clone());
        let mut o1 = Vec::new();
        worker
            .observe_merged_outcomes(merged_at + TimeDelta::hours(1), &mut o1)
            .expect("observe");
        let log = String::from_utf8(o1).expect("utf8");
        assert_eq!(probe.calls(), 1);
        assert!(log.contains("outcome probe failed (gh: api boom)"), "{log}");
        // The infra path ran: `AgentRunFailed { Infrastructure }` is
        // illegal from terminal `Merged`, so it lands on append_event's
        // anomaly print — and `enforce_infra_bound`'s state gate never
        // parks the merged row (no packet below/above any bound).
        assert!(
            log.contains(&format!("task {id}: anomaly, event infra_failed:")),
            "the fault routed through the anomaly surface, not a panic: {log}"
        );
        assert!(!log.contains("REGULATOR-FAULT"), "{log}");
        assert!(
            !worker.regulator.latched(),
            "a probe fault must not park claiming"
        );
        assert_eq!(
            store.project(id).expect("project").state,
            TaskState::Merged,
            "the bound never parks a merged row"
        );
        assert_eq!(
            count_escalations(&db_path, "infra_fault"),
            0,
            "below bound: silent"
        );
        assert_eq!(count_escalations(&db_path, "outcome_regression"), 0);
        assert_eq!(outcome_events(&store, id), 0);
        // The Err leg consumed the throttle day: no retry until tomorrow.
        worker
            .observe_merged_outcomes(merged_at + TimeDelta::hours(2), &mut Vec::new())
            .expect("same day");
        assert_eq!(probe.calls(), 1, "the fault day is spent, retried next day");
        let _ = std::fs::remove_dir_all(&dir);
        clean(&db_path);
    }

    #[test]
    fn outcome_observer_ignores_rows_that_are_not_merged() {
        // (e) A probe verdict is only ever produced for rows whose replay
        // projects `Merged`; an open row is invisible to the observer.
        let (store, db_path) = temp_store("outcome-unmerged");
        let id = store.create_task("still open", "watched").expect("create");
        store
            .record(
                id,
                &TaskEvent::PlanningStarted {
                    run_id: format!("factory-task{id}-planner-1"),
                },
                &format!("m5u:plan:{id}"),
            )
            .expect("planning");
        let (mut worker, dir) = outcome_worker(&db_path, "outcome-unmerged");
        let probe = ScriptedProbe::new(Ok(Some((
            "a".repeat(40),
            OutcomeRegressionKind::FollowUpFix,
            "unused".into(),
        ))));
        worker.outcome_probe = Box::new(probe.clone());
        worker
            .observe_merged_outcomes(outcome_now() + TimeDelta::hours(1), &mut Vec::new())
            .expect("observe");
        assert_eq!(probe.calls(), 0, "no merged row, no probe call");
        assert_eq!(outcome_events(&store, id), 0, "nothing recorded");
        assert_eq!(
            store.project(id).expect("project").state,
            TaskState::Planning,
            "the row is untouched"
        );
        let _ = std::fs::remove_dir_all(&dir);
        clean(&db_path);
    }

    #[test]
    fn outcome_observer_skips_the_historical_zero_pr_number() {
        // Task 9's real log carries a second, synthetic `PrCreated` with
        // `pr_number: 0` (Dec-1 closeout bug, M4-review finding 7 — fixed
        // going forward, but the LOG is immutable history). The observer
        // must probe the last NONZERO number: probing `/pulls/0` returns
        // 404 every day forever, which is exactly what the live daemon
        // printed for task 9 before this read fix.
        let (store, db_path) = temp_store("outcome-zero");
        let merged_at = outcome_now();
        let id = store
            .create_task("poisoned log", "watched")
            .expect("create");
        let sha = "f".repeat(40);
        // Legal chain carrying BOTH numbers: the real `PrCreated(25)`, a
        // blocking round that returns the row to `Implementing`, then the
        // synthetic `PrCreated(0)` a pre-fix merged closeout appended —
        // exactly task 9's shape (its 0 landed in a recovery replay out of
        // `Implementing`, keys `m3:prcreated:9:<new head>`).
        let evs: Vec<(TaskEvent, String)> = vec![
            (
                TaskEvent::PlanningStarted {
                    run_id: format!("factory-task{id}-planner-1"),
                },
                format!("m5z:plan:{id}"),
            ),
            (
                TaskEvent::PlanGenerated {
                    plan_version_id: 1,
                    hash: "h".into(),
                    tier: RiskTier::Tier2,
                },
                format!("m5z:gen:{id}:1"),
            ),
            (
                TaskEvent::PlanApproved {
                    plan_version_id: 1,
                    actor: "human".into(),
                },
                format!("m5z:appr:{id}:1"),
            ),
            (
                TaskEvent::ImplementationStarted {
                    run_id: format!("factory-task{id}-implementer-1"),
                },
                format!("m5z:impl:{id}"),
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
                format!("m5z:ci1:{id}:{sha}"),
            ),
            (
                TaskEvent::FindingsConsolidated {
                    head_sha: sha.clone(),
                    blocking: 1,
                },
                format!("m5z:cons1:{id}:{sha}"),
            ),
            (
                TaskEvent::PrCreated {
                    pr_number: 0,
                    head_sha: sha.clone(),
                },
                format!("m5z:poison:{id}"),
            ),
            (
                TaskEvent::CiStarted {
                    head_sha: sha.clone(),
                },
                format!("m5z:ci2:{id}:{sha}"),
            ),
            (
                TaskEvent::ReviewStarted {
                    head_sha: sha.clone(),
                },
                format!("m5z:rev:{id}:{sha}"),
            ),
            (
                TaskEvent::FindingsConsolidated {
                    head_sha: sha.clone(),
                    blocking: 0,
                },
                format!("m5z:cons2:{id}:{sha}"),
            ),
            (TaskEvent::Merged { sha }, format!("m5z:merged:{id}")),
        ];
        for (e, k) in &evs {
            store.record(id, e, k).expect("seed");
        }
        let (mut worker, dir) = outcome_worker(&db_path, "outcome-zero");
        let probe = ScriptedProbe::new(Ok(None));
        worker.outcome_probe = Box::new(probe.clone());
        worker
            .observe_merged_outcomes(merged_at + TimeDelta::hours(1), &mut Vec::new())
            .expect("observe");
        assert_eq!(probe.calls(), 1, "the poisoned log is still watchable");
        assert_eq!(
            probe.last_call().map(|c| c.0),
            Some(25),
            "the probe sees the real PR number, not the synthetic zero"
        );
        let _ = std::fs::remove_dir_all(&dir);
        clean(&db_path);
    }

    /// Every auto follow-up row in the DB, oldest first: `(id, prompt)`.
    /// `origin_task_id IS NOT NULL` IS the follow-up marker — the
    /// partial UNIQUE index keeps it one per source.
    fn followup_rows(db_path: &std::path::Path) -> Vec<(u64, String)> {
        let conn = rusqlite::Connection::open(db_path).expect("read conn");
        let mut stmt = conn
            .prepare("SELECT id, prompt FROM tasks WHERE origin_task_id IS NOT NULL ORDER BY id")
            .expect("prepare");
        stmt.query_map([], |r| {
            Ok((r.get::<_, i64>(0)? as u64, r.get::<_, String>(1)?))
        })
        .expect("query")
        .collect::<Result<Vec<_>, _>>()
        .expect("rows")
    }

    /// The stored `(priority, origin_task_id)` of one task row.
    fn followup_columns(db_path: &std::path::Path, id: u64) -> (i64, Option<i64>) {
        let conn = rusqlite::Connection::open(db_path).expect("read conn");
        conn.query_row(
            "SELECT priority, origin_task_id FROM tasks WHERE id = ?1",
            rusqlite::params![id as i64],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .expect("row")
    }

    #[test]
    fn outcome_regression_creates_one_prioritized_followup() {
        // Gap 4, the loop closed: a `Some` observation fires the event +
        // packet EXACTLY as before AND creates exactly one priority-1
        // follow-up task at `Received` (the human plan-approval gate is
        // its proposal state), origin-recorded, with the deterministic
        // seed event and the FOLLOWUP-CREATED daemon line.
        let (store, db_path) = temp_store("outcome-followup");
        let merged_at = outcome_now();
        let id = merged_task_at(&store, &db_path, "watched", merged_at);
        let (mut worker, dir) = outcome_worker(&db_path, "outcome-followup");
        let sha = "b".repeat(40);
        let summary = format!(
            "revert {}: one fixup commit touching 2 of the PR's files",
            &sha[..7]
        );
        let probe = ScriptedProbe::new(Ok(Some((
            sha.clone(),
            OutcomeRegressionKind::Revert,
            summary.clone(),
        ))));
        worker.outcome_probe = Box::new(probe.clone());
        let mut o1 = Vec::new();
        worker
            .observe_merged_outcomes(merged_at + TimeDelta::hours(1), &mut o1)
            .expect("observe");
        let log1 = String::from_utf8(o1).expect("utf8");
        // The event + packet leg is unchanged.
        assert_eq!(outcome_events(&store, id), 1, "one observation event");
        assert_eq!(
            count_escalations(&db_path, "outcome_regression"),
            1,
            "packet on the append"
        );
        assert!(
            log1.contains(&format!("OUTCOME-REGRESSION task {id}: {summary}")),
            "{log1}"
        );
        // The follow-up leg: exactly one row, priority 1, origin = source,
        // `Received`, prompt self-contained for the planner.
        let rows = followup_rows(&db_path);
        assert_eq!(rows.len(), 1, "exactly one follow-up: {rows:?}");
        let (fid, prompt) = &rows[0];
        assert_eq!(
            store.project(*fid).expect("project").state,
            TaskState::Received,
            "the follow-up parks at the human-gated genesis state"
        );
        assert_eq!(
            followup_columns(&db_path, *fid),
            (1, Some(id as i64)),
            "priority 1, origin is the regressed source"
        );
        for wanted in [
            format!("task {id}"),
            "PR #25".to_string(),
            sha.clone(),
            summary.clone(),
        ] {
            assert!(
                prompt.contains(&wanted),
                "the prompt names {wanted:?} (no agent judgment, facts only): {prompt}"
            );
        }
        assert!(
            log1.contains(&format!(
                "FOLLOWUP-CREATED task {fid} for task {id}: {summary}"
            )),
            "the daemon line names new task, source, summary: {log1}"
        );
        // The seed event carries the deterministic follow-up key, and the
        // projection verifies (genesis shape).
        let seed = store.replay(*fid).expect("replay");
        assert_eq!(seed.len(), 1, "one seed event, exactly like genesis");
        assert_eq!(seed[0].dedup_key, format!("followup:{id}:{sha}"));
        assert!(store.verify_projection(*fid).expect("verify"));
        let _ = std::fs::remove_dir_all(&dir);
        clean(&db_path);
    }

    #[test]
    fn outcome_followup_survives_restart_without_duplication() {
        // The restart shape: a FRESH worker over the same DB (the
        // process-local day-stamp is gone) re-observes the merged row and
        // the probe answers the SAME sha — the append dedups and the
        // origin guard blocks a second task. The new probe's call count
        // proves the re-observation happened; the guard collision is
        // silent (the §7 idempotent side effect landing on its artifact).
        let (store, db_path) = temp_store("outcome-followup-restart");
        let merged_at = outcome_now();
        let id = merged_task_at(&store, &db_path, "watched", merged_at);
        let sha = "b".repeat(40);
        let summary = "revert bbbb: one fixup commit touching 2 of the PR's files".to_string();
        let (mut worker, dir) = outcome_worker(&db_path, "outcome-followup-restart");
        worker.outcome_probe = Box::new(ScriptedProbe::new(Ok(Some((
            sha.clone(),
            OutcomeRegressionKind::Revert,
            summary.clone(),
        )))));
        worker
            .observe_merged_outcomes(merged_at + TimeDelta::hours(1), &mut Vec::new())
            .expect("observe 1");
        assert_eq!(
            followup_rows(&db_path).len(),
            1,
            "first observation creates"
        );
        // Restart: fresh worker, fresh throttle, probe answers Some again.
        let (mut worker2, dir2) = outcome_worker(&db_path, "outcome-followup-restart-2");
        let probe2 = ScriptedProbe::new(Ok(Some((
            sha.clone(),
            OutcomeRegressionKind::Revert,
            summary.clone(),
        ))));
        worker2.outcome_probe = Box::new(probe2.clone());
        let mut o2 = Vec::new();
        worker2
            .observe_merged_outcomes(merged_at + TimeDelta::hours(2), &mut o2)
            .expect("observe 2");
        let log2 = String::from_utf8(o2).expect("utf8");
        assert_eq!(probe2.calls(), 1, "the restart re-observed the row");
        assert_eq!(outcome_events(&store, id), 1, "the append deduped");
        assert_eq!(
            count_escalations(&db_path, "outcome_regression"),
            1,
            "dedup-false writes no second packet"
        );
        assert_eq!(
            followup_rows(&db_path).len(),
            1,
            "the origin guard holds: no second task for the same source"
        );
        assert!(
            !log2.contains("FOLLOWUP-CREATED"),
            "the guard collision is silent: {log2}"
        );
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&dir2);
        clean(&db_path);
    }

    #[test]
    fn outcome_second_distinct_sha_appends_event_no_second_task() {
        // A second DISTINCT sha on the same source (e.g. a revert after
        // the first fix): its `OutcomeRegression` event + packet fire
        // exactly as today — deeper triage stays human-mediated — but the
        // origin guard creates no second task and prints no second
        // FOLLOWUP-CREATED.
        let (store, db_path) = temp_store("outcome-followup-second");
        let merged_at = outcome_now();
        let id = merged_task_at(&store, &db_path, "watched", merged_at);
        let sha1 = "b".repeat(40);
        let sha2 = "c".repeat(40);
        let summary1 = "revert b: first fixup commit".to_string();
        let summary2 = "follow-up fix c: second observation".to_string();
        let (mut worker, dir) = outcome_worker(&db_path, "outcome-followup-second");
        worker.outcome_probe = Box::new(ScriptedProbe::new(Ok(Some((
            sha1.clone(),
            OutcomeRegressionKind::Revert,
            summary1.clone(),
        )))));
        worker
            .observe_merged_outcomes(merged_at + TimeDelta::hours(1), &mut Vec::new())
            .expect("observe 1");
        assert_eq!(
            followup_rows(&db_path).len(),
            1,
            "first observation creates"
        );
        // Next calendar day, a second distinct sha.
        worker.outcome_probe = Box::new(ScriptedProbe::new(Ok(Some((
            sha2.clone(),
            OutcomeRegressionKind::FollowUpFix,
            summary2.clone(),
        )))));
        let mut o2 = Vec::new();
        worker
            .observe_merged_outcomes(merged_at + TimeDelta::hours(25), &mut o2)
            .expect("observe 2");
        let log2 = String::from_utf8(o2).expect("utf8");
        assert_eq!(
            outcome_events(&store, id),
            2,
            "the second observation appends its own event (existing behavior)"
        );
        assert_eq!(
            count_escalations(&db_path, "outcome_regression"),
            2,
            "its packet fires as today"
        );
        assert!(
            log2.contains(&format!("OUTCOME-REGRESSION task {id}: {summary2}")),
            "{log2}"
        );
        assert_eq!(
            followup_rows(&db_path).len(),
            1,
            "the origin guard holds: no second task"
        );
        assert!(!log2.contains("FOLLOWUP-CREATED"), "{log2}");
        let _ = std::fs::remove_dir_all(&dir);
        clean(&db_path);
    }

    #[test]
    fn tick_walk_claims_the_followup_before_the_backlog() {
        // The claim-boundary allocation: `open_tasks` walks priority DESC,
        // id — the priority-1 follow-up's claim trace precedes the OLDER
        // priority-0 row. Empty registry (worker_on): every claimed row
        // prints the registry refusal AFTER claiming, so the trace order
        // IS the walk order. In-flight completion is untouched (no
        // in-flight rows here; the claim-cap pin covers that side).
        let (store, db_path) = temp_store("followup-walk");
        let older = store.create_task("backlog one", "r").expect("create");
        let followup = store
            .create_followup_task(
                "regression follow-up",
                "r",
                older,
                &format!("followup:{older}:x"),
            )
            .expect("create")
            .expect("lands");
        let (worker, dir) = worker_on(&db_path, "followup-walk");
        std::fs::write(
            &worker.config_path,
            "[settings]\nself_modification = false\nmax_parallel_tasks = 4\n",
        )
        .expect("registry settings");
        let mut out = Vec::new();
        worker.tick(&mut out).expect("tick");
        let log = String::from_utf8(out).expect("utf8");
        let f_at = log
            .find(&format!("task {followup}:"))
            .unwrap_or_else(|| panic!("follow-up left no trace: {log}"));
        let o_at = log
            .find(&format!("task {older}:"))
            .unwrap_or_else(|| panic!("backlog row left no trace: {log}"));
        assert!(
            f_at < o_at,
            "the priority-1 follow-up claims before the older priority-0 row: {log}"
        );
        let _ = std::fs::remove_dir_all(&dir);
        clean(&db_path);
    }

    // ---- A4: spot auditor + A8: verification-overhead gate + C5: claim cap ----

    /// One repo, cadence `spot_audit_every = 1`: every newly observed
    /// merge is audited. The cadence test substitutes `2` with the same
    /// replace-the-line convention as the registry parse tests.
    const AUDIT_REGISTRY: &str = r#"
[[repos]]
name = "audit"
github = { owner = "octo", repo = "audit" }
checkout = "/c"
base_branch = "master"
runner_image = "img"
checks = []
protected_paths = []
env_allowlist = []
worktrees_root = "/w"
required_checks = []
reviewers = ["correctness"]
registries = []
egress_allow = []
secrets = []
outcome_watch_days = 0
spot_audit_every = 1
"#;

    /// Scripted spot-audit pass: fixed answer + the finding rows a
    /// completed pass writes (verdict + findings, under the run id the
    /// worker handed in — the same write set `spot_audit_pass` produces),
    /// call count + the args of the latest call. `Clone` shares one state
    /// cell, so the Box in the worker and the test handle see the same
    /// truth (same construction as [`ScriptedProbe`]).
    #[derive(Clone)]
    struct ScriptedAudit {
        store: Store,
        state: Arc<Mutex<AuditState>>,
    }
    struct AuditState {
        calls: u32,
        last: Option<(u64, String, String)>,
        answer: Result<(bool, usize), String>,
        findings: Vec<factory_core::finding::Finding>,
    }
    impl ScriptedAudit {
        fn new(
            store: &Store,
            answer: Result<(bool, usize), String>,
            findings: Vec<factory_core::finding::Finding>,
        ) -> Self {
            Self {
                store: store.clone(),
                state: Arc::new(Mutex::new(AuditState {
                    calls: 0,
                    last: None,
                    answer,
                    findings,
                })),
            }
        }
        fn calls(&self) -> u32 {
            self.state.lock().unwrap().calls
        }
        fn last_call(&self) -> Option<(u64, String, String)> {
            self.state.lock().unwrap().last.clone()
        }
    }
    impl SpotAuditProbe for ScriptedAudit {
        fn audit(
            &self,
            _env: &SpotAuditEnv<'_>,
            task_id: u64,
            run_id: &str,
            role: &str,
            sha: &str,
            _out: &mut dyn Write,
        ) -> Result<(bool, usize), String> {
            // Stamp BEFORE the writes, like every probe here: an Err was
            // a pass too.
            let (answer, findings) = {
                let mut st = self.state.lock().unwrap();
                st.calls += 1;
                st.last = Some((task_id, run_id.to_string(), role.to_string()));
                (st.answer.clone(), st.findings.clone())
            };
            let (approved, n) = answer?;
            // The production pass opens and closes its run row (the run
            // table is what makes round-1 finding 12's restart check see
            // an audit that happened); the scripted pass mirrors that
            // write set too.
            self.store
                .start_run(task_id, run_id, 1, role)
                .map_err(|e| e.to_string())?;
            self.store
                .finish_run(
                    run_id,
                    RunStatusName::Completed,
                    None,
                    None,
                    Some(0),
                    Some(0),
                )
                .map_err(|e| e.to_string())?;
            // The production pass's exact write set: finding rows keyed
            // UNIQUE by (task, sha, file, line, class) (8A §2)…
            for f in &findings {
                self.store
                    .insert_finding(task_id, run_id, f)
                    .map_err(|e| e.to_string())?;
            }
            // …and one verdict row per run id (8A §3).
            self.store
                .record_verdict(task_id, run_id, role, sha, approved)
                .map_err(|e| e.to_string())?;
            Ok((approved, n))
        }
    }

    /// The run ids the audit wrote into `findings` / `review_verdicts`.
    fn audit_run_ids(db_path: &std::path::Path, table: &str, task_id: u64) -> Vec<String> {
        let conn = rusqlite::Connection::open(db_path).expect("read conn");
        let mut stmt = conn
            .prepare(&format!("SELECT run_id FROM {table} WHERE task_id = ?1"))
            .expect("stmt");
        stmt.query_map(rusqlite::params![task_id as i64], |r| r.get::<_, String>(0))
            .expect("query")
            .collect::<Result<_, _>>()
            .expect("rows")
    }

    fn escalation_anchor(db_path: &std::path::Path, reason: &str) -> Option<i64> {
        let conn = rusqlite::Connection::open(db_path).expect("read conn");
        conn.query_row(
            "SELECT task_id FROM escalations WHERE reason = ?1 ORDER BY id DESC LIMIT 1",
            rusqlite::params![reason],
            |r| r.get(0),
        )
        .ok()
    }

    /// Seed `start_run` + `finish_run` with a token sum.
    fn seeded_run(store: &Store, task_id: u64, run_id: &str, role: &str, tokens: i64) {
        store.start_run(task_id, run_id, 1, role).expect("start");
        store
            .finish_run(
                run_id,
                RunStatusName::Completed,
                None,
                None,
                Some(tokens),
                Some(0),
            )
            .expect("finish");
    }

    #[test]
    fn spot_audit_fires_on_every_kth_new_merge_and_never_again() {
        // (a) Cadence 2: observation #1 silent, #2 audits ITS task, later
        // ticks re-see the same rows without a re-audit, and observation
        // #4 audits again (the counter advances once per NEWLY observed
        // merged row, across tasks).
        let (store, db_path) = temp_store("spot-cadence");
        let every2 = AUDIT_REGISTRY.replace("spot_audit_every = 1", "spot_audit_every = 2");
        assert_ne!(every2, AUDIT_REGISTRY, "fixture replacement applied");
        let m1 = merged_task_at(&store, &db_path, "audit", outcome_now());
        let m2 = merged_task_at(&store, &db_path, "audit", outcome_now());
        let (mut worker, dir) = worker_on(&db_path, "spot-cadence");
        worker.repos = parse_registry(&every2).expect("audit registry");
        let audit = ScriptedAudit::new(&store, Ok((true, 0)), vec![]);
        worker.spot_audit = Box::new(audit.clone());
        let mut out = Vec::new();
        worker.spot_audit_merged(&mut out).expect("pass 1");
        let log = String::from_utf8(out).expect("utf8");
        assert_eq!(audit.calls(), 1, "the 2nd new merge is the k-th: {log}");
        assert!(
            !log.contains(&format!("SPOT-AUDIT task {m1}")),
            "the 1st new merge stays unaudited at cadence 2: {log}"
        );
        assert_eq!(
            audit.last_call().expect("call").0,
            m2,
            "the audit hit the k-th task, not the first"
        );
        assert_eq!(
            audit.last_call().expect("call").1,
            format!("spot-audit-{m2}-fffffff-correctness"),
            "the run id is the spot-audit stem with the role tail"
        );
        assert_eq!(audit.last_call().expect("call").2, "correctness");
        assert!(
            log.contains(&format!(
                "SPOT-AUDIT task {m2} sha fffffff: 0 findings, 1 approvals"
            )),
            "the loud print fired for m2: {log}"
        );
        assert_eq!(
            worker.spot_merge_count.get(),
            2,
            "the counter counts observations, not audits"
        );
        // Same daemon, steady state: both rows re-observed, nothing new.
        worker.spot_audit_merged(&mut Vec::new()).expect("pass 2");
        assert_eq!(audit.calls(), 1, "a re-seen merged row never re-audits");
        assert_eq!(worker.spot_merge_count.get(), 2, "no re-count either");
        // Two more merges: observation #3 passes, #4 fires the cadence.
        let _m3 = merged_task_at(&store, &db_path, "audit", outcome_now());
        let m4 = merged_task_at(&store, &db_path, "audit", outcome_now());
        worker.spot_audit_merged(&mut Vec::new()).expect("pass 3");
        assert_eq!(audit.calls(), 2, "the 4th new merge is the k-th again");
        assert_eq!(audit.last_call().expect("call").0, m4);
        let _ = std::fs::remove_dir_all(&dir);
        clean(&db_path);
    }

    #[test]
    fn spot_audit_survives_restart_without_redispatch() {
        // Round-1 finding 12: `spot_audited` is process-local, so a fresh
        // daemon re-OBSERVES every closed row. It must not re-DISPATCH:
        // the deterministic run ids make the run table the durable
        // once-per-row marker. Pre-fix the second boot re-ran the audit,
        // `start_run` collided on the existing PK, and the row printed an
        // infra fault per boot per role.
        let (store, db_path) = temp_store("spot-restart");
        let m = merged_task_at(&store, &db_path, "audit", outcome_now());
        let (mut worker, dir) = worker_on(&db_path, "spot-restart");
        worker.repos = parse_registry(AUDIT_REGISTRY).expect("audit registry");
        let audit = ScriptedAudit::new(&store, Ok((true, 1)), vec![]);
        worker.spot_audit = Box::new(audit.clone());
        let mut out = Vec::new();
        worker.spot_audit_merged(&mut out).expect("boot 1");
        assert_eq!(audit.calls(), 1, "cadence 1 audits the new merge");
        // Boot 2: a brand-new worker, empty process-local set.
        let (mut worker2, dir2) = worker_on(&db_path, "spot-restart-2");
        worker2.repos = parse_registry(AUDIT_REGISTRY).expect("audit registry");
        let audit2 = ScriptedAudit::new(&store, Ok((true, 1)), vec![]);
        worker2.spot_audit = Box::new(audit2.clone());
        let mut out2 = Vec::new();
        worker2.spot_audit_merged(&mut out2).expect("boot 2");
        let log2 = String::from_utf8(out2).expect("utf8");
        assert_eq!(audit2.calls(), 0, "the store says it was audited: {log2}");
        assert!(
            log2.contains("run rows already present (audited by an earlier process)"),
            "the skip is stated, not silent: {log2}"
        );
        assert!(
            !log2.contains("infra fault"),
            "no phantom infra fault across a restart: {log2}"
        );
        assert_eq!(
            audit_run_ids(&db_path, "review_verdicts", m).len(),
            1,
            "the durable audit rows are still exactly one pass deep"
        );
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&dir2);
        clean(&db_path);
    }

    #[test]
    fn spot_audit_rows_are_informational_never_a_gate() {
        // (b) The scripted pass writes its findings + verdict under the
        // spot-audit run id (the production write set), while a task
        // STILL IN REVIEW on the same sha sees nothing: its readiness
        // predicates (verdict bound to THIS head, blocking findings) are
        // unchanged across the audit, the audited row gains no events,
        // and nothing latches.
        let (store, db_path) = temp_store("spot-informational");
        let merged = merged_task_at(&store, &db_path, "audit", outcome_now());
        let sha = "f".repeat(40);
        // A second task walked to `ChecksAndReview` on the SAME sha, with
        // one blocking finding and one approval already on that head.
        let watch = store
            .create_task("still reviewing", "audit")
            .expect("create");
        let evs: Vec<(TaskEvent, String)> = vec![
            (
                TaskEvent::PlanningStarted {
                    run_id: format!("factory-task{watch}-planner-1"),
                },
                format!("sbi:plan:{watch}"),
            ),
            (
                TaskEvent::PlanGenerated {
                    plan_version_id: 1,
                    hash: "h".into(),
                    tier: RiskTier::Tier2,
                },
                format!("sbi:gen:{watch}"),
            ),
            (
                TaskEvent::PlanApproved {
                    plan_version_id: 1,
                    actor: "human".into(),
                },
                format!("sbi:appr:{watch}"),
            ),
            (
                TaskEvent::ImplementationStarted {
                    run_id: format!("factory-task{watch}-implementer-1"),
                },
                format!("sbi:impl:{watch}"),
            ),
            (
                TaskEvent::PrCreated {
                    pr_number: 30,
                    head_sha: sha.clone(),
                },
                format!("pr:{watch}:30"),
            ),
            (
                TaskEvent::CiStarted {
                    head_sha: sha.clone(),
                },
                format!("sbi:ci:{watch}"),
            ),
        ];
        for (e, k) in &evs {
            store.record(watch, e, k).expect("walk watch");
        }
        assert_eq!(
            store.project(watch).expect("project").state,
            TaskState::ChecksAndReview
        );
        store
            .insert_finding(
                watch,
                "round-run-c",
                &factory_core::finding::Finding {
                    reviewer: "correctness".into(),
                    head_sha: sha.clone(),
                    file: "src/a.rs".into(),
                    line: 10,
                    severity: factory_core::finding::Severity::Blocking,
                    class: factory_core::finding::FindingClass::BlockingDefect,
                    rationale: "blocking on the live head".into(),
                    suggested_fix: None,
                },
            )
            .expect("seed finding");
        store
            .record_verdict(watch, "round-run-c", "correctness", &sha, true)
            .expect("seed verdict");
        let required = || vec!["correctness".to_string()];
        let ready_before = factory_verify::readiness(
            sha.clone(),
            true,
            true,
            store
                .reviewers_approved(watch, &sha, &required())
                .expect("approved"),
            store.open_blocking_count(watch, &sha).expect("blocking"),
            store
                .pending_security_escalations(watch)
                .expect("escalations"),
        )
        .ready();
        assert!(store
            .reviewers_approved(watch, &sha, &required())
            .expect("appr"));
        assert_eq!(
            store.open_blocking_count(watch, &sha).expect("blocking"),
            1,
            "the round is held open by one blocking finding"
        );
        let events_before = store.replay(merged).expect("replay").len();
        // Run the audit (cadence 1: the single new merge fires).
        let (mut worker, dir) = worker_on(&db_path, "spot-informational");
        worker.repos = parse_registry(AUDIT_REGISTRY).expect("audit registry");
        let audit = ScriptedAudit::new(
            &store,
            Ok((true, 1)),
            vec![factory_core::finding::Finding {
                reviewer: "correctness".into(),
                head_sha: sha.clone(),
                file: "src/audit.rs".into(),
                line: 3,
                severity: factory_core::finding::Severity::Minor,
                class: factory_core::finding::FindingClass::NonBlockingSuggestion,
                rationale: "spot finding on the merged sha".into(),
                suggested_fix: None,
            }],
        );
        worker.spot_audit = Box::new(audit.clone());
        let mut out = Vec::new();
        worker.spot_audit_merged(&mut out).expect("audit");
        let log = String::from_utf8(out).expect("utf8");
        assert_eq!(audit.calls(), 1);
        assert!(
            log.contains(&format!(
                "SPOT-AUDIT task {merged} sha fffffff: 1 findings, 1 approvals"
            )),
            "the loud print carries the counts: {log}"
        );
        // The audit's rows landed, all under the spot-audit run id.
        let spot_run = format!("spot-audit-{merged}-fffffff-correctness");
        assert_eq!(
            audit_run_ids(&db_path, "findings", merged),
            vec![spot_run.clone()],
            "the spot finding is bound to the spot run id"
        );
        assert_eq!(
            audit_run_ids(&db_path, "review_verdicts", merged),
            vec![spot_run],
            "the spot verdict is bound to the spot run id"
        );
        // The informational invariant: the still-reviewing task sees no
        // change in ANY readiness predicate — verdicts and findings are
        // task-scoped and head-bound; the audit wrote the OTHER (merged)
        // task's rows.
        assert!(
            store
                .reviewers_approved(watch, &sha, &required())
                .expect("approved after"),
            "the watching task's approvals unchanged"
        );
        assert_eq!(
            store
                .open_blocking_count(watch, &sha)
                .expect("blocking after"),
            1,
            "the watching task's blocking findings unchanged"
        );
        let ready_after = factory_verify::readiness(
            sha.clone(),
            true,
            true,
            store
                .reviewers_approved(watch, &sha, &required())
                .expect("approved"),
            store
                .open_blocking_count(watch, &sha)
                .expect("blocking after"),
            store
                .pending_security_escalations(watch)
                .expect("escalations"),
        )
        .ready();
        assert_eq!(
            ready_before, ready_after,
            "merge_ready (the readiness predicate over those two) is untouched"
        );
        assert_eq!(
            store.project(watch).expect("watch state").state,
            TaskState::ChecksAndReview,
            "the watching task was never dispatched"
        );
        // And the audited row: informational means the event log is a
        // byte-for-byte no-op — no new events, state still `Merged`.
        assert_eq!(
            store.replay(merged).expect("replay").len(),
            events_before,
            "an audit appends NO event — there is nothing for a gate to read"
        );
        assert_eq!(
            store.project(merged).expect("merged state").state,
            TaskState::Merged
        );
        assert!(!worker.regulator.latched(), "a clean audit latches nothing");
        let _ = std::fs::remove_dir_all(&dir);
        clean(&db_path);
    }

    #[test]
    fn spot_audit_probe_fault_is_infra_not_a_gate_or_a_latch() {
        // The Err leg of the seam: outcome-probe-style infra treatment —
        // loud print + the `record_infra_fault` anomaly surface, NO
        // regulator latch, merged row untouched, summary still printed.
        let (store, db_path) = temp_store("spot-fault");
        let merged = merged_task_at(&store, &db_path, "audit", outcome_now());
        let (mut worker, dir) = worker_on(&db_path, "spot-fault");
        worker.repos = parse_registry(AUDIT_REGISTRY).expect("audit registry");
        let audit = ScriptedAudit::new(&store, Err("launch boom".into()), vec![]);
        worker.spot_audit = Box::new(audit.clone());
        let mut out = Vec::new();
        worker.spot_audit_merged(&mut out).expect("audit attempt");
        let log = String::from_utf8(out).expect("utf8");
        assert_eq!(audit.calls(), 1);
        assert!(
            log.contains("spot audit correctness failed (launch boom); infra fault"),
            "{log}"
        );
        assert!(
            log.contains(&format!("task {merged}: anomaly, event infra_failed:")),
            "the fault routed through the anomaly surface: {log}"
        );
        assert!(!log.contains("REGULATOR-FAULT"), "{log}");
        assert!(
            !worker.regulator.latched(),
            "infra blips do not park claiming"
        );
        assert_eq!(
            store.project(merged).expect("state").state,
            TaskState::Merged,
            "the bound never parks a merged row"
        );
        assert_eq!(
            count_escalations(&db_path, "infra_fault"),
            0,
            "below bound: silent"
        );
        // The row stays seen-audited: one audit attempt per process, faults included.
        worker.spot_audit_merged(&mut Vec::new()).expect("pass 2");
        assert_eq!(
            audit.calls(),
            1,
            "the attempt is consumed; no re-audit loop"
        );
        let _ = std::fs::remove_dir_all(&dir);
        clean(&db_path);
    }

    #[test]
    fn overhead_alert_fires_once_and_anchors_at_the_newest_merge() {
        // (c) Tier2 with 9000 verification / 1000 implementation tokens
        // crosses the default 3.0 ceiling ⇒ EXACTLY one OVERHEAD-ALERT
        // print + one packet anchored to the NEWEST merged task (newest
        // by `Merged` event time — the LOWER-id task merged later here,
        // and wins the anchor). The quiet 1.5-ratio leg is covered by the
        // sibling test below.
        let (store, db_path) = temp_store("overhead-fire");
        // Newest first by id: "newest" must be judged by merged_at, not id.
        let m_new = merged_task_at(
            &store,
            &db_path,
            "watched",
            outcome_now() - TimeDelta::hours(1),
        );
        let m_old = merged_task_at(
            &store,
            &db_path,
            "watched",
            outcome_now() - TimeDelta::hours(5),
        );
        seeded_run(&store, m_new, "ov:rev", "correctness", 9_000);
        seeded_run(&store, m_new, "ov:impl", "implementer", 1_000);
        let (worker, dir) = outcome_worker(&db_path, "overhead-fire");
        // Default ceilings: OUTCOME_REGISTRY carries no
        // `verification_overhead_ratio_max`, so both repos answer 3.0 and
        // the MAX across them is 3.0.
        assert!(worker
            .repos
            .iter()
            .all(|r| r.verification_overhead_ratio_max() == 3.0));
        let mut out = Vec::new();
        worker
            .observe_verification_overhead(outcome_now(), &mut out)
            .expect("gate");
        let log = String::from_utf8(out).expect("utf8");
        assert_eq!(
            log.matches("OVERHEAD-ALERT").count(),
            1,
            "one alert line for the one crossed tier: {log}"
        );
        assert!(
            log.contains("OVERHEAD-ALERT tier Tier2: ratio 9.0 > 3 (see docs/ops-quarterly.md)"),
            "{log}"
        );
        assert_eq!(
            count_escalations(&db_path, "overhead_alert"),
            1,
            "one packet"
        );
        assert_eq!(
            escalation_anchor(&db_path, "overhead_alert"),
            Some(m_new as i64),
            "the packet anchors to the NEWEST merged task, not the first"
        );
        assert!(
            m_old > m_new,
            "id order and time order differ (the point of the test)"
        );
        let _ = std::fs::remove_dir_all(&dir);
        clean(&db_path);
    }

    #[test]
    fn overhead_under_ceiling_is_quiet_and_without_a_merge_the_alert_is_print_only() {
        // (c, second half) A 1.5 ratio never alerts. And a crossing with
        // NO merged row to anchor to keeps the alert loud but writes no
        // packet (the escalations row must name a real task).
        let (store, db_path) = temp_store("overhead-quiet");
        let quiet = merged_task_at(&store, &db_path, "watched", outcome_now());
        seeded_run(&store, quiet, "ovq:rev", "correctness", 3_000);
        seeded_run(&store, quiet, "ovq:impl", "implementer", 2_000);
        let (worker, dir) = outcome_worker(&db_path, "overhead-quiet");
        let mut out = Vec::new();
        worker
            .observe_verification_overhead(outcome_now(), &mut out)
            .expect("gate");
        let log = String::from_utf8(out).expect("utf8");
        assert!(log.is_empty(), "1.5 < 3.0 stays silent: {log}");
        assert_eq!(count_escalations(&db_path, "overhead_alert"), 0);
        // No merged row anywhere: the crossing still prints, never a packet.
        let (store2, db2) = temp_store("overhead-noanchor");
        let open = implementing_task(&store2); // `Implementing`, Tier2 via PlanGenerated
        seeded_run(&store2, open, "ovp:rev", "planner", 9_000);
        seeded_run(&store2, open, "ovp:impl", "implementer", 100);
        let (worker2, dir2) = outcome_worker(&db2, "overhead-noanchor");
        let mut out2 = Vec::new();
        worker2
            .observe_verification_overhead(outcome_now(), &mut out2)
            .expect("gate 2");
        let log2 = String::from_utf8(out2).expect("utf8");
        assert!(
            log2.contains("OVERHEAD-ALERT tier Tier2: ratio 90.0 > 3"),
            "the alert prints with no anchor: {log2}"
        );
        assert!(
            log2.contains("no merged task to anchor to; print-only"),
            "{log2}"
        );
        assert_eq!(count_escalations(&db2, "overhead_alert"), 0, "print-only");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&dir2);
        clean(&db_path);
        clean(&db2);
    }

    #[test]
    fn overhead_gate_is_once_per_calendar_day() {
        // (d) Same calendar day, second pass: NO second alert, no second
        // packet. Next day: the cycle re-arms (one more alert + packet).
        let (store, db_path) = temp_store("overhead-daily");
        let m = merged_task_at(
            &store,
            &db_path,
            "watched",
            outcome_now() - TimeDelta::hours(1),
        );
        seeded_run(&store, m, "ovd:rev", "security", 9_000);
        seeded_run(&store, m, "ovd:impl", "implementer", 100);
        let (worker, dir) = outcome_worker(&db_path, "overhead-daily");
        worker
            .observe_verification_overhead(outcome_now(), &mut Vec::new())
            .expect("morning");
        let mut noon = Vec::new();
        worker
            .observe_verification_overhead(outcome_now() + TimeDelta::hours(4), &mut noon)
            .expect("noon");
        let log = String::from_utf8(noon).expect("utf8");
        assert_eq!(
            log.matches("OVERHEAD-ALERT").count(),
            0,
            "the same day never alerts twice: {log}"
        );
        assert_eq!(
            count_escalations(&db_path, "overhead_alert"),
            1,
            "still one packet"
        );
        assert_eq!(count_escalations(&db_path, "infra_fault"), 0);
        worker
            .observe_verification_overhead(outcome_now() + TimeDelta::hours(25), &mut Vec::new())
            .expect("tomorrow");
        assert_eq!(
            count_escalations(&db_path, "overhead_alert"),
            2,
            "a new day re-arms the gate"
        );
        let _ = std::fs::remove_dir_all(&dir);
        clean(&db_path);
    }

    #[test]
    fn claim_cap_gates_launches_and_human_parked_rows_never_spend_credit() {
        // C5: `[settings] max_parallel_tasks = 1` bounds LAUNCHING claims.
        // Two human-parked (Received) rows in the open set are both walked
        // in ONE pass with cap 1 — their claims never redeem a launch, so
        // they must not starve the queue (the pre-fix shape: the first
        // skip-claim ate the cap and every later row waited a tick each,
        // and an indefinitely-parked AwaitingMerge row starved Approved
        // rows forever). The cap predicate itself is pinned separately.
        let (store, db_path) = temp_store("claim-cap");
        let a = store.create_task("first", "r").expect("create");
        let b = store.create_task("second", "r").expect("create");
        // Human-parked rows (real events, so the replay stays consistent):
        // claimed and walked, but never launch-eligible, so they must not
        // spend the cap credit (14A v2 moved Received out of this set
        // into the planning kickoff).
        for id in [a, b] {
            store
                .record(
                    id,
                    &TaskEvent::PlanningStarted { run_id: "r".into() },
                    &format!("planning_started:{id}:r"),
                )
                .expect("park");
            store
                .record(
                    id,
                    &TaskEvent::AskPending { run_id: "r".into() },
                    &format!("ask_pending:{id}:r"),
                )
                .expect("park");
        }
        let (worker, dir) = worker_on(&db_path, "claim-cap");
        std::fs::write(
            &worker.config_path,
            "[settings]\nself_modification = false\nmax_parallel_tasks = 1\n",
        )
        .expect("registry settings");
        let mut out = Vec::new();
        let report = worker.tick(&mut out).expect("tick");
        let log = String::from_utf8(out).expect("utf8");
        assert_eq!(report.skipped, 2, "both rows walked: {log}");
        assert!(
            log.contains(&format!("task {a}: skip (")),
            "the first row was claimed and walked: {log}"
        );
        assert!(
            log.contains(&format!("task {b}: skip (")),
            "the second row was claimed and walked, not capped: {log}"
        );
        assert!(
            !log.contains("launch cap"),
            "no launch-capable claim spent credit: {log}"
        );
        for id in [a, b] {
            assert_eq!(
                store
                    .all_tasks()
                    .expect("rows")
                    .into_iter()
                    .find(|r| r.id == id)
                    .expect("row")
                    .lease_owner,
                None,
                "task {id}: walked claims release their lease"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
        clean(&db_path);
    }

    #[test]
    fn yolo_mode_auto_approves_parked_plan_rows() {
        // Owner directive ([settings] yolo_mode): a daemon walking a row
        // parked AwaitingPlanApproval records the approval itself (actor
        // "yolo") instead of skipping for a human; the row drives from the
        // next tick. The gate stays OFF by default — the claim-cap test
        // above pins the skip shape for the off case.
        let (store, db_path) = temp_store("yolo-walk");
        let id = store.create_task("ship it", "r").expect("create");
        store
            .record(
                id,
                &TaskEvent::PlanningStarted {
                    run_id: "r1".into(),
                },
                "planning_started:r1",
            )
            .expect("park");
        let plan_id = store
            .insert_plan_version(
                id,
                "h1",
                "# Do the thing",
                factory_core::tier::RiskTier::Tier2,
                &[],
                &[],
                &[],
            )
            .expect("plan");
        store
            .record(
                id,
                &TaskEvent::PlanGenerated {
                    plan_version_id: plan_id,
                    hash: "h1".into(),
                    tier: factory_core::tier::RiskTier::Tier2,
                },
                &format!("plan_generated:{id}:{plan_id}"),
            )
            .expect("generated");
        let (worker, dir) = worker_on(&db_path, "yolo-walk");
        std::fs::write(
            &worker.config_path,
            "[settings]\nself_modification = false\nyolo_mode = true\n",
        )
        .expect("settings");
        let mut out = Vec::new();
        worker.tick(&mut out).expect("tick");
        let log = String::from_utf8(out).expect("utf8");
        assert!(log.contains("yolo"), "yolo approval printed: {log}");
        assert_eq!(
            store.project(id).expect("p").state,
            factory_core::state::TaskState::Approved,
            "the parked plan was auto-approved: {log}"
        );
        let _ = std::fs::remove_dir_all(&dir);
        clean(&db_path);
    }

    #[test]
    fn cap_zero_parks_dispatch_loudly_and_keeps_rows_claimable() {
        // Round-1 finding 10, pinned: `max_parallel_tasks = 0` is the
        // documented pause-claiming knob — every launch-capable row prints
        // the cap line and stays open (no claim, no dispatch), and unlike
        // the regulator latch there is no daemon-wide park: human-parked
        // rows keep being walked, and every row stays claimable by anyone.
        // The sibling opt-outs (watch window `outcome_watch_days = 0`)
        // share the rule: 0 is a deliberate operator answer, never an
        // accident.
        let (store, db_path) = temp_store("cap-zero");
        let id = store.create_task("do the thing", "r").expect("create");
        store
            .record(
                id,
                &TaskEvent::PlanningStarted {
                    run_id: format!("factory-task{id}-planner-1"),
                },
                &format!("planning:{id}"),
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
                &format!("plan_generated:{id}:1"),
            )
            .expect("plan");
        store
            .record(
                id,
                &TaskEvent::PlanApproved {
                    plan_version_id: 1,
                    actor: "human".into(),
                },
                &format!("plan_approved:{id}:1"),
            )
            .expect("approve");
        // `Approved` is launch-capable (it dispatches the implementer).
        let (worker, dir) = worker_on(&db_path, "cap-zero");
        std::fs::write(
            &worker.config_path,
            "[settings]\nself_modification = false\nmax_parallel_tasks = 0\n",
        )
        .expect("registry settings");
        let mut out = Vec::new();
        let report = worker.tick(&mut out).expect("tick");
        let log = String::from_utf8(out).expect("utf8");
        assert_eq!(report.claimed, 0, "cap 0 launches nothing: {log}");
        assert!(
            log.contains("launch cap 0 reached (max_parallel_tasks)"),
            "the pause prints its reason, it never starves silently: {log}"
        );
        assert!(
            !worker.regulator.latched(),
            "a knob at 0 is operator choice, not an anomaly"
        );
        assert!(
            store.claim(id, "someone-else", 60).expect("claim"),
            "the capped row stays fully claimable"
        );
        let _ = std::fs::remove_dir_all(&dir);
        clean(&db_path);
    }

    #[test]
    fn claim_cap_finishes_in_flight_rows_before_starting_new_ones() {
        // Owner decision 2026-12-10: with the cap raised to 4, the tick
        // walk spends its credit on the OLDEST launch-capable rows first —
        // in-flight tasks (Implementing, PrOpen) before freshly Approved
        // ones — so the float finishes what it started instead of spraying
        // new dispatches while old rows wait. `open_tasks()` is ORDER BY
        // id; this pins that the credit order follows it, at the production
        // value. The worker's registry is empty (worker_on), so every
        // claimed row logs "repo ... not in registry; releasing" AFTER
        // spending its credit — the claim trace without a container launch.
        let (store, db_path) = temp_store("cap-finish-first");
        let approve_to = |store: &Store, id: u64, impl_started: bool| {
            store
                .record(
                    id,
                    &TaskEvent::PlanningStarted {
                        run_id: format!("factory-task{id}-planner-1"),
                    },
                    &format!("planning:{id}"),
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
                    &format!("plan_generated:{id}:1"),
                )
                .expect("plan");
            store
                .record(
                    id,
                    &TaskEvent::PlanApproved {
                        plan_version_id: 1,
                        actor: "human".into(),
                    },
                    &format!("plan_approved:{id}:1"),
                )
                .expect("approve");
            if impl_started {
                store
                    .record(
                        id,
                        &TaskEvent::ImplementationStarted {
                            run_id: format!("factory-task{id}-implementer-1"),
                        },
                        &format!("impl:{id}"),
                    )
                    .expect("impl");
            }
        };
        // Two in-flight rows (oldest ids): Implementing, then PrOpen.
        let a = store.create_task("finish me first", "r").expect("create a");
        approve_to(&store, a, true);
        let b = store
            .create_task("finish me second", "r")
            .expect("create b");
        approve_to(&store, b, true);
        store
            .record(
                b,
                &TaskEvent::PrCreated {
                    pr_number: 1,
                    head_sha: "abc".into(),
                },
                &format!("pr:{b}"),
            )
            .expect("pr");
        // Three fresh Approved rows behind them.
        let mut fresh = Vec::new();
        for i in 0..3u64 {
            let id = store
                .create_task(&format!("fresh {i}"), "r")
                .expect("create fresh");
            approve_to(&store, id, false);
            fresh.push(id);
        }
        let (worker, dir) = worker_on(&db_path, "cap-finish-first");
        std::fs::write(
            &worker.config_path,
            "[settings]\nself_modification = false\nmax_parallel_tasks = 4\n",
        )
        .expect("registry settings");
        let mut out = Vec::new();
        let report = worker.tick(&mut out).expect("tick");
        let log = String::from_utf8(out).expect("utf8");
        // The 4th credit goes to the 4th-oldest row: the newest row is
        // the one that waits — the in-flight rows and the older fresh
        // rows all spent credit first.
        let e = fresh[2];
        assert!(
            log.contains(&format!(
                "task {e}: launch cap 4 reached (max_parallel_tasks)"
            )),
            "the newest row waits for the cap: {log}"
        );
        assert_eq!(
            log.matches("launch cap").count(),
            1,
            "exactly one row hits the cap: {log}"
        );
        // Credit order follows id order: every older row's trace precedes
        // the cap line.
        let cap_at = log
            .find(&format!("task {e}: launch cap"))
            .expect("cap line");
        for id in [a, b, fresh[0], fresh[1]] {
            let at = log
                .find(&format!("task {id}:"))
                .unwrap_or_else(|| panic!("task {id} left no trace: {log}"));
            assert!(at < cap_at, "task {id} must precede the cap line: {log}");
        }
        assert_eq!(
            report.claimed, 0,
            "nothing dispatches (empty registry): {log}"
        );
        assert_eq!(report.skipped, 5, "4 released + 1 capped: {log}");
        let _ = std::fs::remove_dir_all(&dir);
        clean(&db_path);
    }

    #[test]
    fn launch_eligible_credits_only_container_launches() {
        // The C5 credit predicate: implementation drives and review-cycle
        // watch launch containers and spend credit; the AwaitingMerge
        // merge-poll and every human-parked state do not.
        for s in [
            TaskState::Approved,
            TaskState::Implementing,
            TaskState::PrOpen,
            TaskState::ChecksAndReview,
            TaskState::Received,
            TaskState::Planning,
        ] {
            assert!(launch_eligible(s), "{s:?} claims may launch");
        }
        for s in [
            TaskState::AwaitingAnswer,
            TaskState::AwaitingPlanApproval,
            TaskState::AwaitingMerge,
            TaskState::Escalated,
            TaskState::HumanTakeover,
            TaskState::Merged,
            TaskState::Cancelled,
            TaskState::Rejected,
        ] {
            assert!(!launch_eligible(s), "{s:?} claims never launch");
        }
    }

    /// A `TaskRow` with the lease columns set by hand — the lease-idle
    /// predicate reads nothing else.
    fn leased_row(owner: Option<&str>, expiry: Option<&str>) -> TaskRow {
        TaskRow {
            id: 7,
            repo: "discordmod".into(),
            state: TaskState::Implementing,
            pr_url: None,
            tier: None,
            lease_owner: owner.map(str::to_string),
            lease_expires_at: expiry.map(str::to_string),
        }
    }

    #[test]
    fn a_factory_merge_arms_the_restart_sentinel_a_foreign_merge_does_not() {
        // M6 P1 (13A §3): the merged hook is repo-scoped by the registry
        // flag, not by hope. A discordmod merge leaves the daemon's binary
        // unchanged, so arming a restart for it would stall the lane for
        // nothing; a factory PR that has not merged yet arms nothing either.
        let (_store, db_path) = temp_store("restart-arm");
        let (mut worker, dir) = worker_on(&db_path, "restart-arm");
        let sentinel = dir.join("restart-requested");
        worker.restart_sentinel = sentinel.clone();
        let mut report = TickReport::default();
        let mut out = Vec::new();

        worker
            .finish_drive_outcome(1, false, Ok(StepOutcome::Merged), &mut report, &mut out)
            .expect("map merged");
        assert_eq!(report.merged, 1, "the counter is unchanged by the hook");
        assert!(
            !sentinel.exists(),
            "a non-factory merge arms no restart: {sentinel:?}"
        );

        worker
            .finish_drive_outcome(2, true, Ok(StepOutcome::PrCreated), &mut report, &mut out)
            .expect("map pr");
        assert!(!sentinel.exists(), "an unmerged factory PR arms no restart");

        worker
            .finish_drive_outcome(3, true, Ok(StepOutcome::Merged), &mut report, &mut out)
            .expect("map factory merged");
        assert!(sentinel.exists(), "a factory merge arms the restart");
        let text = String::from_utf8(out).expect("utf8");
        assert!(
            text.contains("daemon restart armed"),
            "the arming is voiced for the operator: {text}"
        );
        let _ = std::fs::remove_dir_all(&dir);
        clean(&db_path);
    }

    #[test]
    fn the_restart_gate_fires_only_armed_and_lease_idle() {
        // M6 P1: both halves of the gate, through the method the poll loop
        // actually calls. An unexpired lease anywhere (this daemon's or a
        // peer's) defers; an expired one is crash evidence and must not
        // hold the restart forever, or a crashed sibling would block
        // self-deploy indefinitely.
        let (_store, db_path) = temp_store("restart-gate");
        let (mut worker, dir) = worker_on(&db_path, "restart-gate");
        let sentinel = dir.join("restart-requested");
        worker.restart_sentinel = sentinel.clone();
        let now = Utc::now();
        let future = (now + TimeDelta::try_seconds(300).expect("300s")).to_rfc3339();
        let past = (now - TimeDelta::try_seconds(300).expect("300s")).to_rfc3339();
        let idle = [leased_row(None, None)];
        let live = [
            leased_row(None, None),
            leased_row(Some("daemon-peer"), Some(&future)),
        ];
        let expired = [leased_row(Some("daemon-peer"), Some(&past))];
        let unparsable = [leased_row(Some("daemon-peer"), Some("not-a-timestamp"))];
        let ownerless_garbage = [leased_row(None, Some("not-a-timestamp"))];
        let no_expiry = [leased_row(Some("daemon-peer"), None)];

        // Unarmed: nothing to honor, whatever the leases say.
        assert!(
            !worker.restart_is_due(&idle, now),
            "an idle board with no request does not restart"
        );
        assert!(!worker.restart_is_due(&live, now), "same, unleased");

        std::fs::write(&sentinel, b"restart-requested\n").expect("write sentinel");
        assert!(
            worker.restart_is_due(&idle, now),
            "armed + idle: the restart is due"
        );
        assert!(
            !worker.restart_is_due(&live, now),
            "a live sibling lease defers the restart, never drops it"
        );
        assert!(
            worker.restart_is_due(&expired, now),
            "an expired lease does not hold the restart hostage"
        );
        // Round-2 review on #14, owner decision: an expiry the gate cannot
        // READ defers instead of reading the lease dead. `Store::claim`'s
        // lexical compare makes the same row arbitrary — `"not-a-timestamp"`
        // sorts after every timestamp, so it is unclaimable, i.e. live — and
        // exiting on a string we cannot read is how a merged deploy would cut
        // a sibling run whose lease was merely mangled.
        assert!(
            !worker.restart_is_due(&unparsable, now),
            "an unreadable expiry defers the restart rather than reading the lease dead"
        );
        assert!(
            worker.restart_is_due(&ownerless_garbage, now),
            "a lease with no owner is claimable whatever its expiry says, so it holds nothing"
        );
        assert!(
            !worker.restart_is_due(&no_expiry, now),
            "an owner with no expiry at all is not provably dead either, and `claim` cannot steal it"
        );

        let _ = std::fs::remove_dir_all(&dir);
        clean(&db_path);
    }

    #[test]
    fn the_deferral_names_the_row_that_will_never_clear_itself() {
        // Round-2 review on #14: a real lease expires and the next tick
        // fires; an unreadable one waits for a human, so the loop must say
        // which row is holding the restart instead of stalling in silence.
        let now = Utc::now();
        let future = (now + TimeDelta::try_seconds(300).expect("300s")).to_rfc3339();
        let healthy = leased_row(Some("daemon-peer"), Some(&future));
        assert_eq!(
            unreadable_lease(std::slice::from_ref(&healthy)).map(|row| row.id),
            None,
            "a readable future lease is not the blocker — it resolves on its own"
        );
        let corrupt = leased_row(Some("daemon-peer"), Some("not-a-timestamp"));
        assert_eq!(
            unreadable_lease(&[healthy, corrupt.clone()]).map(|row| row.id),
            Some(corrupt.id),
            "the row a human has to clear is named, deterministically"
        );
        let notice = unreadable_lease_notice(&corrupt);
        assert!(
            notice.contains("task 7")
                && notice.contains("daemon-peer")
                && notice.contains("not-a-timestamp"),
            "the line names the task, the owner and the unreadable value: {notice}"
        );
        assert!(
            any_live_lease(&[corrupt], now),
            "the same row is what defers the gate"
        );
        // Round-3 review on #14: missing is not unparseable. The old line
        // printed `expiry ""` + "does not parse" for an owner row with NO
        // expiry; the notice now says the expiry is missing. The row still
        // names the task and the owner, and it still defers the gate.
        let missing = leased_row(Some("daemon-peer"), None);
        assert_eq!(
            unreadable_lease(std::slice::from_ref(&missing)).map(|row| row.id),
            Some(missing.id),
            "the missing-expiry row is named as the blocker too"
        );
        let missing_notice = unreadable_lease_notice(&missing);
        assert!(
            missing_notice.contains("missing")
                && missing_notice.contains("task 7")
                && missing_notice.contains("daemon-peer"),
            "the line names the task and the owner and says the expiry is missing: {missing_notice}"
        );
        assert!(
            any_live_lease(&[missing], now),
            "the same row is what defers the gate"
        );
    }

    #[test]
    fn the_restart_request_is_consumed_exactly_once_at_boot() {
        // M6 P1: the boot half. Deleting here is what makes the request
        // non-replayable — a surviving sentinel would exit this (already
        // updated) daemon again at its first idle tick, forever.
        let (_store, db_path) = temp_store("restart-consume");
        let (mut worker, dir) = worker_on(&db_path, "restart-consume");
        let sentinel = dir.join("lib").join("restart-requested");
        worker.restart_sentinel = sentinel.clone();
        let mut out = Vec::new();

        assert!(
            !worker
                .consume_restart_request(&mut out)
                .expect("absent sentinel"),
            "an ordinary boot reports no pending restart"
        );
        std::fs::create_dir_all(sentinel.parent().expect("parent")).expect("dir");
        std::fs::write(&sentinel, b"restart-requested\n").expect("write");
        assert!(
            worker
                .consume_restart_request(&mut out)
                .expect("present sentinel"),
            "the boot that carries the merged change reports it"
        );
        assert!(
            !sentinel.exists(),
            "the request is deleted — it can never be replayed"
        );
        assert!(
            !worker
                .consume_restart_request(&mut out)
                .expect("second consume"),
            "a second consume is the ordinary no-request case"
        );
        let text = String::from_utf8(out).expect("utf8");
        assert!(
            text.contains("boot: restart request consumed"),
            "the consumption is voiced: {text}"
        );
        let _ = std::fs::remove_dir_all(&dir);
        clean(&db_path);
    }

    #[test]
    fn a_boot_that_cannot_unlink_the_sentinel_latches_the_gate_closed() {
        // Round-3 review on #14: `restart: unless-stopped` restarts on ANY
        // exit, so a boot that cannot clear the sentinel (a directory at
        // the path, a persistent unlink failure) must not exit 75 at every
        // idle tick. The consume failure latches the gate closed for the
        // rest of the run; the sentinel stays on disk for the next boot; a
        // fresh arm re-opens the gate.
        let (_store, db_path) = temp_store("restart-latch");
        let (mut worker, dir) = worker_on(&db_path, "restart-latch");
        let sentinel = dir.join("restart-requested");
        worker.restart_sentinel = sentinel.clone();
        let now = Utc::now();
        let idle = [leased_row(None, None)];
        let mut out = Vec::new();

        // A directory at the sentinel path: no `fs::write` could have
        // produced it, and the unlink fails forever — the exact shape the
        // latch exists for. The assertions are on the returned value and
        // the voiced line, never on the OS error kind.
        std::fs::create_dir_all(&sentinel).expect("dir sentinel");
        assert!(
            !worker
                .consume_restart_request(&mut out)
                .expect("unlink failure is handled"),
            "a failed consume reports no restart"
        );
        let text = String::from_utf8(out.clone()).expect("utf8");
        assert!(text.contains("unlinkable"), "the failure is voiced: {text}");
        assert!(
            !worker.restart_is_due(&idle, now),
            "a boot that cannot clear the sentinel must not exit-loop on it"
        );

        // A REGULAR file at the path (the sentinel present again) does not
        // re-open the gate mid-run: the latch holds.
        std::fs::remove_dir_all(&sentinel).expect("remove dir sentinel");
        std::fs::write(&sentinel, b"restart-requested\n").expect("write sentinel");
        assert!(
            !worker.restart_is_due(&idle, now),
            "the latch stays closed even with the sentinel on disk"
        );

        // A fresh arm re-opens the gate: the next boot's consume retries,
        // and if it fails again the flag re-sets, so restarts stay bounded.
        worker
            .request_daemon_restart(&mut out)
            .expect("arm restart");
        assert!(
            worker.restart_is_due(&idle, now),
            "a fresh arm re-opens the gate on an idle board"
        );

        let _ = std::fs::remove_dir_all(&dir);
        clean(&db_path);
    }

    // ---- 15A §9: foreman liveness (the daemon half) ----

    /// The pending `foreman_silent` outbox rows (id, repo-routing ctx) —
    /// the alerts the bridge would still post.
    fn pending_silent_alerts(store: &Store) -> Vec<(u64, String)> {
        store
            .pending_notifications(200)
            .expect("pending notifications")
            .into_iter()
            .filter(|row| row.kind == NOTIFY_FOREMAN_SILENT)
            .map(|row| (row.id, row.repo))
            .collect()
    }

    /// Backdate the single heartbeat row by `age_secs`. The store accessor
    /// always stamps `Utc::now()`, so an old stamp only arrives through
    /// the column itself — the same direct-SQL shape the worker tests
    /// already use (WAL: the committed write is visible to every handle).
    fn backdate_heartbeat(db_path: &std::path::Path, age_secs: i64) {
        let ts = (Utc::now() - TimeDelta::seconds(age_secs)).to_rfc3339();
        let conn = rusqlite::Connection::open(db_path).expect("backdate conn");
        conn.execute(
            "UPDATE foreman_heartbeat SET ts = ?1 WHERE id = 1",
            rusqlite::params![ts],
        )
        .expect("backdate heartbeat");
        drop(conn);
    }

    #[test]
    fn foreman_silent_stale_decides_on_an_injected_clock() {
        // The clock never enters a store test: the staleness decision is
        // a pure function of (stamp, now, window), so the tests inject
        // `now` and pin the arithmetic at the boundary.
        let now = Utc
            .with_ymd_and_hms(2026, 12, 18, 12, 0, 0)
            .single()
            .expect("fixed instant");
        let stamp = |secs_ago: i64| (now - TimeDelta::seconds(secs_ago)).to_rfc3339();
        // No row at all: the foreman never ticked — silent.
        assert!(foreman_silent_stale(None, now, 180));
        // A stamp the store never writes (only `to_rfc3339` lands there):
        // unreadable cannot prove liveness — silent.
        assert!(foreman_silent_stale(Some("not-a-timestamp"), now, 180));
        // Inside the window: fresh.
        assert!(!foreman_silent_stale(Some(&stamp(0)), now, 180));
        assert!(!foreman_silent_stale(Some(&stamp(179)), now, 180));
        // At and beyond the window: silent.
        assert!(foreman_silent_stale(Some(&stamp(180)), now, 180));
        assert!(foreman_silent_stale(Some(&stamp(3600)), now, 180));
        // The degenerate window: everything is stale.
        assert!(foreman_silent_stale(Some(&stamp(0)), now, 0));
        // Clock skew: a future stamp is fresh — a negative age never
        // reaches the window.
        let future = (now + TimeDelta::seconds(60)).to_rfc3339();
        assert!(!foreman_silent_stale(Some(&future), now, 180));
    }

    #[test]
    fn foreman_expected_reads_the_compose_declaration() {
        // Compose declares the service with `FACTORY_FOREMAN_EXPECTED=1`;
        // the flag is strict — absent or any other value means nobody
        // watches ("TRUE" is not "true").
        let _env = env_guard();
        std::env::remove_var("FACTORY_FOREMAN_EXPECTED");
        assert!(!foreman_expected(), "absent = not expected");
        for value in ["1", "true"] {
            std::env::set_var("FACTORY_FOREMAN_EXPECTED", value);
            assert!(foreman_expected(), "{value} is the declaration");
        }
        for value in ["0", "false", "TRUE", "", "yes"] {
            std::env::set_var("FACTORY_FOREMAN_EXPECTED", value);
            assert!(!foreman_expected(), "{value:?} is not the declaration");
        }
        std::env::remove_var("FACTORY_FOREMAN_EXPECTED");
    }

    #[test]
    fn a_silent_foreman_alerts_exactly_once_per_staleness_episode() {
        // 15A §9: expected + no heartbeat row ever → ONE foreman_silent
        // alert, routed by the ctx ("factory" — the bridge's channel key
        // for a task-less notification), and the control flag stamps the
        // episode. The second check of the same episode is silent: the
        // flag IS the dedup, so a foreman that stays down never spams.
        let (store, db_path) = temp_store("foreman-silent-once");
        let (worker, dir) = worker_on(&db_path, "foreman-silent-once");
        let _env = env_guard();
        std::env::set_var("FACTORY_FOREMAN_EXPECTED", "1");
        let mut out = Vec::new();
        worker.check_foreman_liveness(&mut out).expect("check 1");
        let alerts = pending_silent_alerts(&store);
        assert_eq!(alerts.len(), 1, "one alert for one silent episode");
        assert_eq!(alerts[0].1, "factory", "the ctx routes the alert");
        let flag = store
            .foreman_get_control(FOREMAN_SILENT_ALERTED_KEY)
            .expect("control read");
        assert!(
            foreman_silent_alerted_set(flag.as_deref()),
            "the episode flag is stamped, not cleared: {flag:?}"
        );
        let text = String::from_utf8(out).expect("utf8");
        assert!(
            text.contains("foreman SILENT"),
            "the alert is voiced: {text}"
        );
        // Second check of the same episode: nothing new, nothing said.
        let mut out2 = Vec::new();
        worker.check_foreman_liveness(&mut out2).expect("check 2");
        assert_eq!(pending_silent_alerts(&store).len(), 1, "no duplicate alert");
        assert!(
            String::from_utf8(out2).expect("utf8").trim().is_empty(),
            "an already-alerted episode stays silent per tick"
        );
        let _ = std::fs::remove_dir_all(&dir);
        clean(&db_path);
    }

    #[test]
    fn a_fresh_heartbeat_alerts_nothing_and_writes_nothing() {
        // The healthy path is invisible: no alert, no control write, no
        // voice — the check must not churn the store every tick.
        let (store, db_path) = temp_store("foreman-fresh");
        let (worker, dir) = worker_on(&db_path, "foreman-fresh");
        let _env = env_guard();
        std::env::set_var("FACTORY_FOREMAN_EXPECTED", "1");
        store.foreman_heartbeat_write().expect("heartbeat");
        let mut out = Vec::new();
        worker.check_foreman_liveness(&mut out).expect("check");
        assert!(
            pending_silent_alerts(&store).is_empty(),
            "a fresh foreman is quiet"
        );
        assert!(
            store
                .foreman_get_control(FOREMAN_SILENT_ALERTED_KEY)
                .expect("control read")
                .is_none(),
            "the fresh path touches no control key"
        );
        assert!(String::from_utf8(out).expect("utf8").trim().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
        clean(&db_path);
    }

    #[test]
    fn a_returning_heartbeat_clears_the_episode_and_resolves_the_alert() {
        // 15A §9: the episode clears when the heartbeat returns — the
        // control key resets to "0" and the outstanding (still pending,
        // so not yet posted) alert is resolved, never posted after
        // recovery.
        let (store, db_path) = temp_store("foreman-recovery");
        let (worker, dir) = worker_on(&db_path, "foreman-recovery");
        let _env = env_guard();
        std::env::set_var("FACTORY_FOREMAN_EXPECTED", "1");
        let mut out = Vec::new();
        worker
            .check_foreman_liveness(&mut out)
            .expect("stale check");
        assert_eq!(
            pending_silent_alerts(&store).len(),
            1,
            "the episode alerted"
        );
        // The foreman comes back.
        store.foreman_heartbeat_write().expect("heartbeat");
        let mut out2 = Vec::new();
        worker
            .check_foreman_liveness(&mut out2)
            .expect("fresh check");
        assert_eq!(
            store
                .foreman_get_control(FOREMAN_SILENT_ALERTED_KEY)
                .expect("control read")
                .as_deref(),
            Some("0"),
            "the episode flag is cleared"
        );
        assert!(
            pending_silent_alerts(&store).is_empty(),
            "the outstanding alert is resolved, not posted after recovery"
        );
        let text = String::from_utf8(out2).expect("utf8");
        assert!(
            text.contains("heartbeat back"),
            "the recovery is voiced: {text}"
        );
        let _ = std::fs::remove_dir_all(&dir);
        clean(&db_path);
    }

    #[test]
    fn an_unexpected_foreman_is_never_watched() {
        // Not expected: zero DB reads is the contract's wording; the
        // observable half — no alert, no control write, no voice — holds
        // with the flag absent AND with a non-declaration value.
        let (store, db_path) = temp_store("foreman-unexpected");
        let (worker, dir) = worker_on(&db_path, "foreman-unexpected");
        let _env = env_guard();
        for value in [None, Some("0"), Some("false")] {
            match value {
                None => std::env::remove_var("FACTORY_FOREMAN_EXPECTED"),
                Some(v) => std::env::set_var("FACTORY_FOREMAN_EXPECTED", v),
            }
            let mut out = Vec::new();
            worker.check_foreman_liveness(&mut out).expect("check");
            assert!(
                pending_silent_alerts(&store).is_empty(),
                "{value:?} alerts nothing"
            );
            assert!(
                store
                    .foreman_get_control(FOREMAN_SILENT_ALERTED_KEY)
                    .expect("control read")
                    .is_none(),
                "{value:?} writes no control key"
            );
            assert!(String::from_utf8(out).expect("utf8").trim().is_empty());
        }
        std::env::remove_var("FACTORY_FOREMAN_EXPECTED");
        let _ = std::fs::remove_dir_all(&dir);
        clean(&db_path);
    }

    #[test]
    fn a_stale_foreman_with_the_flag_set_does_not_re_alert() {
        // The dedup survives the notification's own lifecycle: a flag set
        // by an earlier daemon (or an alert the bridge already drained)
        // suppresses the enqueue even when no pending row exists.
        let (store, db_path) = temp_store("foreman-flag-preexisting");
        let (worker, dir) = worker_on(&db_path, "foreman-flag-preexisting");
        let _env = env_guard();
        std::env::set_var("FACTORY_FOREMAN_EXPECTED", "1");
        store
            .foreman_set_control(FOREMAN_SILENT_ALERTED_KEY, "2026-12-18T00:00:00+00:00")
            .expect("pre-set flag");
        let mut out = Vec::new();
        worker.check_foreman_liveness(&mut out).expect("check");
        assert!(
            pending_silent_alerts(&store).is_empty(),
            "no duplicate enqueue"
        );
        assert_eq!(
            store
                .foreman_get_control(FOREMAN_SILENT_ALERTED_KEY)
                .expect("control read")
                .as_deref(),
            Some("2026-12-18T00:00:00+00:00"),
            "the existing flag is left alone"
        );
        assert!(String::from_utf8(out).expect("utf8").trim().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
        clean(&db_path);
    }

    #[test]
    fn the_silence_window_knob_is_read_per_check() {
        // `FACTORY_FOREMAN_SILENT_SECS` overrides the 180 s default in
        // BOTH directions: 0 makes every stamp stale (a just-written
        // heartbeat alerts), a generous window swallows an hour-old stamp.
        // The pure-decision test above pins the arithmetic; this pins
        // that the knob is the one consulted.
        let (store, db_path) = temp_store("foreman-window");
        let (worker, dir) = worker_on(&db_path, "foreman-window");
        let _env = env_guard();
        std::env::set_var("FACTORY_FOREMAN_EXPECTED", "1");
        // Degenerate window: a heartbeat written now is already silent.
        std::env::set_var("FACTORY_FOREMAN_SILENT_SECS", "0");
        store.foreman_heartbeat_write().expect("heartbeat");
        let mut out = Vec::new();
        worker
            .check_foreman_liveness(&mut out)
            .expect("zero-window check");
        assert_eq!(
            pending_silent_alerts(&store).len(),
            1,
            "window 0 alerts a fresh stamp (the default 180 would not)"
        );
        // Reset the episode, then hand the check an hour-old stamp under a
        // generous window: fresh again.
        store
            .foreman_set_control(FOREMAN_SILENT_ALERTED_KEY, "0")
            .expect("clear flag");
        for (id, _) in pending_silent_alerts(&store) {
            store.foreman_resolve_notification(id).expect("resolve");
        }
        backdate_heartbeat(&db_path, 3600);
        std::env::set_var("FACTORY_FOREMAN_SILENT_SECS", "999999");
        let mut out2 = Vec::new();
        worker
            .check_foreman_liveness(&mut out2)
            .expect("generous-window check");
        assert!(
            pending_silent_alerts(&store).is_empty(),
            "window 999999 treats an hour-old stamp as fresh"
        );
        assert!(String::from_utf8(out2).expect("utf8").trim().is_empty());
        std::env::remove_var("FACTORY_FOREMAN_SILENT_SECS");
        std::env::remove_var("FACTORY_FOREMAN_EXPECTED");
        let _ = std::fs::remove_dir_all(&dir);
        clean(&db_path);
    }

    #[test]
    fn tick_runs_the_liveness_check_once_per_pass() {
        // The call-site pin: the check sits inside `tick` (15A §9), ahead
        // of the per-task walk, so a tick with zero tasks still watches.
        let (store, db_path) = temp_store("foreman-tick-wiring");
        let (worker, dir) = worker_on(&db_path, "foreman-tick-wiring");
        let _env = env_guard();
        std::env::set_var("FACTORY_FOREMAN_EXPECTED", "1");
        let mut out = Vec::new();
        worker.tick(&mut out).expect("tick");
        let log = String::from_utf8(out).expect("utf8");
        assert_eq!(
            pending_silent_alerts(&store).len(),
            1,
            "the tick watched: {log}"
        );
        assert!(log.contains("foreman SILENT"), "{log}");
        std::env::remove_var("FACTORY_FOREMAN_EXPECTED");
        let _ = std::fs::remove_dir_all(&dir);
        clean(&db_path);
    }
}
