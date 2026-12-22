//! The watcher loop (15A §3.2): heartbeat + trigger sweeps over open
//! tasks into deduped `foreman_observations` (P0), then the P1 diagnosis
//! stage (plans/foreman-plan-2026-12-18.md): cluster observations into
//! candidate episodes, dispatch one bounded diagnosis per candidate
//! within the §10 budget, record it, and packet diagnosed clusters
//! (15A §6). No acts — those are P3.
//!
//! P2 (15A §7): the Q&A answer path — pending `foreman_questions` rows
//! answered cheap-first (deterministic store reads) or by one bounded
//! agent run, sharing the §10 budget.
//!
//! §5.2 (15A §5.2, unit J) runs in the same tick, after the P3 act
//! stage: the PR-confirm packet — a ResultsGate-parked task in a
//! packeted episode whose verdict recommends `open_pr` gets one
//! `foreman_pr_confirm` outbox row (the bridge renders the Open PR
//! button; the CLI records the confirm). The foreman never pushes: it
//! posts the packet after a read-only, foreman-side branch-completeness
//! pre-check ([`crate::pr_confirm`]).
//!
//! Truth is the event log: every sweep re-derives from the store on every
//! tick (15A §9 recovery — the foreman is stateless by construction), and
//! dedup is the store's `(trigger, task_id, signature)` index, so a
//! re-observation refreshes `detail`/`at` instead of appending. The
//! foreman holds no task leases and never writes task projections.
//!
//! Liveness (15A §9): the heartbeat write lives on a DEDICATED thread
//! ([`spawn_heartbeat_thread`], 30 s) — a diagnosis run can take minutes
//! and must not gap the heartbeat or the daemon alerts falsely;
//! [`tick_once`] keeps the rest of the tick's work.

use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use chrono::{DateTime, NaiveTime, TimeDelta, Utc};

use factory_core::event::TaskEvent;
use factory_core::state::TaskState;
use factory_store::{Store, StoreError, TaskRow};

use crate::acts::{run_act_stage, DockerHealer, HealRunner};
use crate::clustering::{
    packets_today, run_diagnosis_stage, CLUSTER_PACKETS_PER_DAY, DIAGNOSIS_RUNS_PER_DAY,
};
use crate::diagnosis::{DiagnosisRunner, OmpDiagnosisRunner};
use crate::pr_confirm::{
    run_pr_confirm_stage, BranchChecker, GitBranchChecker, PrConfirmStageReport,
};
use crate::qa::{run_qa_stage, OmpQaRunner, QaRunner};

/// Poll period default (15A §3.2); the poll knob is `FACTORY_FOREMAN_POLL_SECS`
/// (the diagnosis layer adds its own knobs — see `diagnosis::from_env`).
const DEFAULT_POLL_SECS: u64 = 60;
/// Stall threshold (15A §4, decision #15): a moving-state task with no
/// live lease and no event for this long is stalled.
const STALL_THRESHOLD_HOURS: i64 = 8;
/// Observation-detail prompt excerpts cap at this many chars — the detail
/// is an excerpt, not a dump.
const DETAIL_PROMPT_CHARS: usize = 200;
/// The heartbeat cadence (15A §9): the dedicated thread writes every 30 s
/// regardless of how long a diagnosis run blocks the tick (the daemon
/// alerts when the heartbeat is older than 3× the foreman tick).
pub const HEARTBEAT_INTERVAL_SECS: u64 = 30;
/// The pause control key (15A §3.4): `"paused"` = `"1"`/`"0"` — resume
/// sets `"0"`, there is no delete.
pub const CONTROL_PAUSED: &str = "paused";

/// The watcher's error type (15A §3.2): the store and the stdout voice —
/// the same two-source shape `WorkerError` carries for the daemon loop
/// (factory-orchestrator/src/worker.rs). Pure-store fns (`sweep_*`,
/// `is_paused`, `set_pause`) keep `StoreError`; only the fns that also
/// write `out` widen to this.
#[derive(Debug, thiserror::Error)]
pub enum ForemanError {
    #[error("store: {0}")]
    Store(#[from] StoreError),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    /// Diagnosis-layer failure (verdict parse, runner construction): the
    /// stage records run failures as failed diagnoses; `run` announces a
    /// construction failure once and degrades to watch-only.
    #[error("diagnosis: {0}")]
    Diagnosis(String),
    /// Act-layer failure (15A §5 P3, infra healing: docker unreachable,
    /// restart refused). The act stage isolates the episode (voice line,
    /// NO audit row) and retries next tick — a transient docker outage
    /// must not park an act forever.
    #[error("heal: {0}")]
    Heal(String),
}

/// Moving states (15A §4): the states the factory is driving.
/// Waiting-human states (`AwaitingAnswer`, `AwaitingPlanApproval`,
/// `Escalated`, `HumanTakeover`) are excluded — the foreman does not nag
/// about human waits.
pub const MOVING_STATES: [TaskState; 6] = [
    TaskState::Planning,
    TaskState::Approved,
    TaskState::Implementing,
    TaskState::PrOpen,
    TaskState::ChecksAndReview,
    TaskState::AwaitingMerge,
];

/// Whether a state is one the factory drives (the `stalled` trigger's
/// state gate, 15A §4).
pub fn is_moving(state: TaskState) -> bool {
    MOVING_STATES.contains(&state)
}

/// The pure stalled predicate (15A §4, decision #15): a moving state, no
/// live lease, and last activity at least [`STALL_THRESHOLD_HOURS`] old
/// (the boundary is inclusive). `now` is injected so tests pin the clock:
/// the store stamps event `at` at append time and offers no injectable
/// event clock, so the aged case is decided here, not seeded.
pub fn stalled_hit(
    state: TaskState,
    has_live_lease: bool,
    last_activity: DateTime<Utc>,
    now: DateTime<Utc>,
) -> bool {
    is_moving(state)
        && !has_live_lease
        && last_activity + TimeDelta::hours(STALL_THRESHOLD_HOURS) <= now
}

/// Whether a task row holds a LIVE lease — the worker's lease reading
/// (`any_live_lease` in factory-orchestrator's worker.rs) scoped to one
/// row: an owner with an expiry not provably in the past; an owner with
/// no expiry at all holds (the store writes the pair together, so this is
/// tamper-only); an unreadable expiry counts as LIVE, not dead — the
/// recoverable side, same as the restart gate.
pub fn row_has_live_lease(row: &TaskRow, now: DateTime<Utc>) -> bool {
    match (&row.lease_owner, row.lease_expires_at.as_deref()) {
        // No owner: nobody holds it and `claim` may steal it (12A §5).
        (None, _) => false,
        // An owner with no expiry at all is not a state the store writes.
        (Some(_), None) => true,
        (Some(_), Some(at)) => match DateTime::parse_from_rfc3339(at) {
            Ok(at) => at.with_timezone(&Utc) > now,
            // Unreadable is not proof of death: the worker's discipline.
            Err(_) => true,
        },
    }
}

/// `parked` trigger (15A §4): every open task whose projection is
/// `Escalated` gets one observation, signature `escalated:<reason>` — the
/// reason read from the task's latest `escalations` row (the worker writes
/// one at every park; `latest_escalation` answers summary-only, so the
/// reason comes from `escalations_for`'s newest pair). Detail carries the
/// state + a ≤[`DETAIL_PROMPT_CHARS`]-char prompt excerpt. Dedup is the
/// store's: a re-sweep with the same signature refreshes `detail`/`at` and
/// counts nothing. Returns the count of NEW observations.
pub fn sweep_parked(store: &Store) -> Result<usize, StoreError> {
    let mut new = 0;
    for id in store.open_tasks()? {
        let task = store.project(id)?;
        if task.state != TaskState::Escalated {
            continue;
        }
        // Newest escalation pair; a task parked without its summary row
        // (tamper/corruption only) still observes under `unknown`.
        let reason = store
            .escalations_for(id)?
            .pop()
            .map(|(reason, _summary)| reason);
        let signature = format!("escalated:{}", reason.as_deref().unwrap_or("unknown"));
        let detail = parked_detail(store, id, task.state, reason.as_deref());
        if store.foreman_record_observation("parked", Some(id), &signature, &detail)? {
            new += 1;
        }
    }
    Ok(new)
}

/// The parked observation's detail: state + prompt excerpt. The prompt
/// comes from the seed `TaskCreated` event — the only in-store copy
/// (`tasks.prompt` is not surfaced by the read API).
fn parked_detail(store: &Store, id: u64, state: TaskState, reason: Option<&str>) -> String {
    let prompt =
        store
            .replay(id)
            .ok()
            .and_then(|events| match events.first().map(|rec| &rec.event) {
                Some(TaskEvent::TaskCreated { prompt, .. }) => Some(prompt.clone()),
                _ => None,
            });
    let reason = reason.unwrap_or("unknown");
    match prompt {
        Some(prompt) => format!(
            "state={state:?} reason={reason} prompt={}",
            trunc_chars(&prompt, DETAIL_PROMPT_CHARS)
        ),
        None => format!("state={state:?} reason={reason}"),
    }
}

/// `stalled` trigger (15A §4, decision #15): open tasks in a MOVING state
/// with no live lease and last activity ≥ [`STALL_THRESHOLD_HOURS`] old.
///
/// Last activity = the newest event `at` in the task's replay tail: the
/// `tasks` row carries no updated-at column, and every task is seeded with
/// `TaskCreated`, so the replay is never empty through the store funnel.
/// A task with an empty replay (impossible via `create_task`) is skipped —
/// no evidence to judge. Returns the count of NEW observations.
pub fn sweep_stalled(store: &Store) -> Result<usize, StoreError> {
    let now = Utc::now();
    let rows = store.all_tasks()?;
    let mut new = 0;
    for id in store.open_tasks()? {
        let Some(row) = rows.iter().find(|r| r.id == id) else {
            continue;
        };
        let task = store.project(id)?;
        if !is_moving(task.state) {
            continue;
        }
        let last = match store.replay(id)?.last() {
            Some(rec) => rec.at,
            None => continue,
        };
        if !stalled_hit(task.state, row_has_live_lease(row, now), last, now) {
            continue;
        }
        let detail = format!(
            "state={:?} last_activity={} idle {}h, no live lease",
            task.state,
            last.to_rfc3339(),
            now.signed_duration_since(last).num_hours()
        );
        if store.foreman_record_observation("stalled", Some(id), "stalled-8h", &detail)? {
            new += 1;
        }
    }
    Ok(new)
}

/// One tick's results (15A §3.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TickReport {
    /// The `paused` control flag as read this tick. Paused suspends
    /// autonomous acts (P3's act engine); diagnosis and packeting
    /// continue while paused (15A §3.4).
    pub paused: bool,
    /// NEW observations this tick (dedup refreshes do not count).
    pub new_observations: usize,
    /// Open (non-terminal) task count — the fleet the sweeps saw.
    pub open_tasks: usize,
    /// Diagnoses recorded this tick (successes + failures — §10 counts
    /// every recorded run against the daily budget).
    pub diagnoses: usize,
    /// Cluster packets enqueued this tick.
    pub packets: usize,
    /// A cap (or a missing runner) deferred a candidate: the foreman
    /// degraded to observe-and-report this tick (one voice line, §10).
    pub degraded: bool,
    /// Questions the P2 Q&A stage considered this tick (the pending
    /// worklist, capped — 15A §7).
    pub qa_asked: usize,
    /// Questions answered this tick (store-first + agent combined).
    pub qa_answered: usize,
    /// Acts executed this tick (P3 act engine, 15A §5): event appended
    /// or containers restarted.
    pub acts_executed: usize,
    /// Acts deferred this tick (a §5.1 precondition refused; an audit
    /// row was written with the reason).
    pub acts_deferred: usize,
    /// PR-confirm packets enqueued this tick (15A §5.2, unit J):
    /// complete packets for ResultsGate-parked tasks whose episode
    /// verdict recommends `open_pr` and whose branch pre-check passed.
    pub pr_confirm_packets: usize,
    /// Degraded PR-confirm packets this tick (the branch pre-check
    /// failed completeness; the body states the deficiency + the manual
    /// path, and the Open PR button refuses).
    pub pr_confirm_degraded: usize,
}

/// One tick (15A §3.2): pause flag read, `parked` + `stalled` sweeps,
/// then the P1 diagnosis stage (cluster → dispatch within budget →
/// record → packet, [`crate::clustering::run_diagnosis_stage`]), then
/// the P2 Q&A stage (pending questions → cheap-first answers,
/// [`crate::qa::run_qa_stage`]), then the P3 act stage (packeted
/// episodes → bounded autonomous acts, [`crate::acts::run_act_stage`]),
/// then the §5.2 PR-confirm stage (packeted episodes with a recommended
/// `open_pr` verdict → ResultsGate-parked tasks → one
/// `foreman_pr_confirm` packet each,
/// [`crate::pr_confirm::run_pr_confirm_stage`]), then the one-line
/// summary — the stdout voice of the daemon loop. The heartbeat is NOT
/// written here: it lives on its dedicated thread ([`run`], 15A §9), so
/// a long diagnosis run cannot gap it. `runner: None` degrades the
/// stage to defer-with-announcement (watch-only); `qa_runner: None`
/// degrades Q&A to store-first-only; `healer: None` degrades `heal_env`
/// acts to defer; `checker: None` skips the PR-confirm stage with one
/// voice line (the registry-unreadable degradation `run` announces).
/// Pause suspends the act + PR-confirm stages (the other stages
/// continue, 15A §3.4). Callable against any store for tests; [`run`]
/// calls it in a loop.
pub fn tick_once(
    store: &Store,
    runner: Option<&dyn DiagnosisRunner>,
    qa_runner: Option<&dyn QaRunner>,
    healer: Option<&dyn HealRunner>,
    checker: Option<&dyn BranchChecker>,
    out: &mut impl Write,
) -> Result<TickReport, ForemanError> {
    let now = Utc::now();
    let paused = is_paused(store)?;
    let parked = sweep_parked(store)?;
    let stalled = sweep_stalled(store)?;
    let open_tasks = store.open_tasks()?.len();
    let stage = run_diagnosis_stage(store, runner, now, out)?;
    // The P2 Q&A stage (15A §7): after the diagnosis stage, sharing the
    // §10 budget (the stage re-reads the budget from the store, so this
    // tick's diagnosis runs already count).
    let qa = run_qa_stage(store, qa_runner, now, out)?;
    // The P3 act stage (15A §5): after Q&A, over the packeted episodes.
    // The stage re-reads the pause flag itself (§3.4); `healer: None`
    // degrades `heal_env` to defer.
    let acts = run_act_stage(store, healer, &now, out)?;
    // The §5.2 PR-confirm stage (unit J): after the act stage — the act
    // engine defers `open_pr` as human-confirm; this stage delivers the
    // packet. The stage re-reads the pause flag itself (§3.4).
    let pr_confirm = match checker {
        Some(c) => run_pr_confirm_stage(store, c, &now, out)?,
        None => {
            writeln!(out, "foreman pr-confirm: no branch checker wired — skipped")?;
            PrConfirmStageReport::default()
        }
    };
    let report = TickReport {
        paused,
        new_observations: parked + stalled,
        open_tasks,
        diagnoses: stage.diagnosed + stage.failed,
        packets: stage.packets,
        degraded: stage.degraded(),
        qa_asked: qa.asked,
        qa_answered: qa.answered_store + qa.answered_agent,
        acts_executed: acts.executed,
        acts_deferred: acts.deferred,
        pr_confirm_packets: pr_confirm.packets,
        pr_confirm_degraded: pr_confirm.degraded,
    };
    writeln!(
        out,
        "foreman tick: {} new observation(s), {} open task(s), paused: {}, diagnoses: {}, packets: {}, questions: {} asked, {} answered, acts: {} executed, {} deferred, pr-confirm: {} packet(s), {} degraded",
        report.new_observations,
        report.open_tasks,
        if report.paused { "yes" } else { "no" },
        report.diagnoses,
        report.packets,
        report.qa_asked,
        report.qa_answered,
        report.acts_executed,
        report.acts_deferred,
        report.pr_confirm_packets,
        report.pr_confirm_degraded,
    )?;
    let _ = out.flush();
    Ok(report)
}

/// The watcher loop (15A §3.2): one tick per poll period, forever —
/// compose's `restart: unless-stopped` owns restarts, like the daemon.
/// The poll knob is `FACTORY_FOREMAN_POLL_SECS` (default
/// [`DEFAULT_POLL_SECS`]), read the same way the worker reads
/// `FACTORY_POLL_SECS`. The store is passed in: the DB path ladder is
/// CLI-side (same split as the daemon, where the worker owns the loop and
/// the CLI owns the knob).
///
/// P1 wiring (15A §3.3): the diagnosis runner is built from the env
/// ladder; a missing `FACTORY_LLM_API_BASE` degrades the service to
/// watch-only, announced ONCE here (a half-wired layer that fails every
/// dispatch is worse than a loud start — the pr-agent rule). P2 wiring
/// (15A §7): the Q&A runner uses the SAME env ladder; a missing endpoint
/// degrades Q&A to store-first-only, announced ONCE. P3 wiring (15A §5):
/// the act stage's healer is the docker-CLI [`DockerHealer`], always
/// wired (a docker outage degrades `heal_env` acts, never startup). §5.2
/// wiring (unit J): the PR-confirm checker is [`GitBranchChecker`] over
/// the registry ladder; an unreadable registry degrades the stage to
/// skipped, announced ONCE here. The heartbeat runs on its own thread and
/// is joined on exit.
pub fn run(store: &Store, out: &mut impl Write) -> Result<(), ForemanError> {
    let poll_secs = env_num("FACTORY_FOREMAN_POLL_SECS", DEFAULT_POLL_SECS);
    writeln!(
        out,
        "foreman: watch + diagnose + answer + act + pr-confirm, poll {poll_secs} s, stall threshold {STALL_THRESHOLD_HOURS} h"
    )?;
    let runner = match OmpDiagnosisRunner::from_env() {
        Ok(r) => Some(r),
        Err(e) => {
            writeln!(out, "foreman: diagnosis disabled ({e}) — watch-only")?;
            None
        }
    };
    // The P2 Q&A runner: the SAME env ladder; a missing endpoint
    // degrades Q&A to store-first-only, announced ONCE (the diagnosis
    // runner's NoRunner discipline).
    let qa_runner = match OmpQaRunner::from_env() {
        Ok(r) => Some(r),
        Err(e) => {
            writeln!(out, "foreman: Q&A degraded to store-first ({e})")?;
            None
        }
    };
    // The P3 healer (15A §5): the docker-CLI healer, always wired — a
    // docker outage degrades `heal_env` acts to an isolated error +
    // retry next tick, never a startup failure (the diagnosis/Q&A
    // runners' NoRunner discipline does not apply: docker.sock is a
    // compose mount, not an env ladder).
    let healer = DockerHealer;
    // The §5.2 PR-confirm checker (15A §5.2, unit J): read-only git
    // over the registry paths (the compose mounts are path-identical +
    // read-only). The registry ladder (env → image-baked →
    // worktree-relative); an unreadable registry degrades the stage to
    // skipped, announced ONCE here (the runners' NoRunner discipline —
    // a half-wired layer that fails every packet is worse than a loud
    // start).
    let checker = match GitBranchChecker::from_env(store.clone()) {
        Ok(c) => Some(c),
        Err(e) => {
            writeln!(out, "foreman: PR-confirm packets disabled ({e})")?;
            None
        }
    };
    let _ = out.flush();
    let stop = Arc::new(AtomicBool::new(false));
    let heartbeat = spawn_heartbeat_thread(store.clone(), Arc::clone(&stop));
    let outcome = loop {
        match tick_once(
            store,
            runner_arg(runner.as_ref()),
            qa_runner_arg(qa_runner.as_ref()),
            Some(&healer as &dyn HealRunner),
            checker.as_ref().map(|c| c as &dyn BranchChecker),
            out,
        ) {
            Ok(_) => {}
            Err(e) => break Err(e),
        }
        thread::sleep(Duration::from_secs(poll_secs));
    };
    stop.store(true, Ordering::Relaxed);
    let _ = heartbeat.join();
    outcome
}

/// Widen a concrete runner reference to the trait object the tick takes.
fn runner_arg(runner: Option<&OmpDiagnosisRunner>) -> Option<&dyn DiagnosisRunner> {
    runner.map(|r| r as &dyn DiagnosisRunner)
}

/// Widen a concrete Q&A runner reference to the trait object the tick takes.
fn qa_runner_arg(runner: Option<&OmpQaRunner>) -> Option<&dyn QaRunner> {
    runner.map(|r| r as &dyn QaRunner)
}

/// The heartbeat thread (15A §9, the factory-cli cmd_run interactive-run
/// precedent): writes `foreman_heartbeat` every
/// [`HEARTBEAT_INTERVAL_SECS`] until `stop` flips — a diagnosis run
/// blocking the tick must not gap the heartbeat or the daemon alerts
/// falsely. Best-effort: a write error is the daemon liveness alert's job
/// to notice, never the thread's to fix. The sleep runs in 1 s slices so
/// the join on exit waits ≤ 1 s instead of up to a full cadence (the
/// cadence itself is unchanged).
pub fn spawn_heartbeat_thread(store: Store, stop: Arc<AtomicBool>) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        while !stop.load(Ordering::Relaxed) {
            let _ = store.foreman_heartbeat_write();
            for _ in 0..HEARTBEAT_INTERVAL_SECS {
                if stop.load(Ordering::Relaxed) {
                    return;
                }
                thread::sleep(Duration::from_secs(1));
            }
        }
    })
}

/// `factory foreman status` (15A §3.4): heartbeat + age, pause flag,
/// observations in the last 24 h (count + newest 10 one-liners), open
/// episodes, today's diagnosis budget usage (count + tokens since UTC
/// midnight), the P1 counters: diagnoses today + packets today
/// against the §10 caps (the open-episode line is the third), and the
/// P2 Q&A line: questions pending + answered today, and the P3 act line:
/// acts executed + deferred (all-time). `now` is injected for tests.
pub fn status(store: &Store, now: DateTime<Utc>, out: &mut impl Write) -> Result<(), ForemanError> {
    match store.foreman_heartbeat_latest()? {
        Some(ts) => {
            let age = DateTime::parse_from_rfc3339(&ts)
                .map(|at| (now - at.with_timezone(&Utc)).num_seconds().max(0))
                .map(|secs| format!("{secs}s"))
                .unwrap_or_else(|_| "?".to_string());
            writeln!(out, "heartbeat: {ts} ({age} ago)")?;
        }
        None => writeln!(out, "heartbeat: none (foreman has never ticked)")?,
    }
    writeln!(
        out,
        "paused: {}",
        if is_paused(store)? { "yes" } else { "no" }
    )?;

    let cutoff = (now - TimeDelta::hours(24)).to_rfc3339();
    let obs = store.foreman_observations_since(&cutoff)?;
    writeln!(out, "observations (24h): {}", obs.len())?;
    for o in obs.iter().rev().take(10) {
        writeln!(
            out,
            "  - #{} [{}] task {} sig {} @ {}",
            o.id,
            o.trigger,
            o.task_id.map_or_else(|| "-".to_string(), |t| t.to_string()),
            o.signature,
            o.at
        )?;
    }

    // Episode lifecycle (P1): open → diagnosed → packeted (plus the
    // over-cap terminal); this line lists the open ones.
    let episodes = store.foreman_episodes_by_status("open")?;
    writeln!(out, "episodes (open): {}", episodes.len())?;
    for ep in &episodes {
        writeln!(
            out,
            "  - #{} cluster {} status {} tasks {}",
            ep.id,
            ep.cluster_key,
            ep.status,
            ep.task_ids.len()
        )?;
    }

    let midnight = now.date_naive().and_time(NaiveTime::MIN).and_utc();
    let runs = store.foreman_diagnosis_count_since(&midnight.to_rfc3339())?;
    let tokens = store.foreman_tokens_spent_since(&midnight.to_rfc3339())?;
    writeln!(
        out,
        "diagnosis budget (today): {runs} runs, {tokens} tokens (cap {DIAGNOSIS_RUNS_PER_DAY} runs/day)"
    )?;
    // P1 lines (the status contract): diagnoses today + packets today
    // against the §10 caps; the open-episode line above is the third.
    writeln!(
        out,
        "diagnoses today: {runs} (cap {DIAGNOSIS_RUNS_PER_DAY})"
    )?;
    let packets = packets_today(store, now)?;
    writeln!(
        out,
        "packets today: {packets} (cap {CLUSTER_PACKETS_PER_DAY})"
    )?;
    // The P2 Q&A line (15A §7): pending questions + answers since UTC
    // midnight. The pending count reads the worklist with a bound far
    // beyond any realistic backlog (the accessor is list-shaped, not
    // count-shaped).
    let pending = store.foreman_pending_questions(i64::MAX)?;
    let answered_today = store.foreman_answers_count_since(&midnight.to_rfc3339())?;
    writeln!(
        out,
        "questions: {} pending, {answered_today} answered today",
        pending.len()
    )?;
    // The P3 act line (15A §5): the audit totals, ALL-TIME — the §5.4
    // caps and the audit trail are all-time by design, so the status
    // line is too (a daily window would hide the cap the engine enforces).
    let (acts_executed, acts_deferred) = store.foreman_acts_counts()?;
    writeln!(
        out,
        "acts: {acts_executed} executed, {acts_deferred} deferred (all-time)"
    )?;
    let _ = out.flush();
    Ok(())
}

/// The pause kill-switch read (15A §3.4): `"paused"` = `"1"` suspends
/// autonomous acts (watching continues); unset or `"0"` is not paused.
pub fn is_paused(store: &Store) -> Result<bool, StoreError> {
    Ok(store.foreman_get_control(CONTROL_PAUSED)?.as_deref() == Some("1"))
}

/// The pause kill-switch write: `true` suspends acts, `false` resumes.
/// Resume sets `"0"` — there is no delete.
pub fn set_pause(store: &Store, paused: bool) -> Result<(), StoreError> {
    store.foreman_set_control(CONTROL_PAUSED, if paused { "1" } else { "0" })
}

/// Parse a numeric knob, falling back to the pinned default (same shape
/// as the worker's `env_num`).
fn env_num<T: std::str::FromStr>(name: &str, default: T) -> T {
    std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse::<T>().ok())
        .unwrap_or(default)
}

/// Char-bound truncation for observation details, context exports, and
/// packets (same shape as the store's packet truncation — the detail is
/// an excerpt, not a dump). Shared across the foreman modules.
pub(crate) fn trunc_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let head: String = s.chars().take(max.saturating_sub(1)).collect();
        format!("{head}…")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clustering::testkit::FakeRunner;
    use crate::qa::testkit::FakeQaRunner;
    use factory_core::event::EscalationReason;
    use factory_core::tier::RiskTier;
    use factory_store::{NOTIFY_FOREMAN_ANSWER, NOTIFY_FOREMAN_CLUSTER};
    use std::path::PathBuf;

    /// Throwaway db with a unique name; no state shared between tests
    /// (the store's test idiom). The conn guard is NOT block-reentrant
    /// safe: every store call here is a complete public-method
    /// acquisition, never a held guard across another call.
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
                "factory-foreman-test-{tag}-{}-{nanos}-{}.sqlite3",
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

    /// Seed a task driven to `Escalated` (the store-test plan path:
    /// plan → approval → park).
    fn seed_escalated(store: &Store, prompt: &str) -> u64 {
        let id = store.create_task(prompt, "factory").expect("create task");
        let steps: Vec<TaskEvent> = vec![
            TaskEvent::PlanningStarted {
                run_id: "p1".into(),
            },
            TaskEvent::PlanGenerated {
                plan_version_id: 1,
                hash: "h1".into(),
                tier: RiskTier::Tier2,
            },
            TaskEvent::PlanApproved {
                plan_version_id: 1,
                actor: "human".into(),
            },
            TaskEvent::Escalated {
                reason: EscalationReason::ResultsGate,
            },
        ];
        for (i, ev) in steps.iter().enumerate() {
            assert!(
                store
                    .record(id, ev, &format!("seed-{id}-{i}"))
                    .expect("record"),
                "step {i}"
            );
        }
        assert_eq!(
            store.project(id).expect("project").state,
            TaskState::Escalated
        );
        id
    }

    /// Seed a task in a MOVING state (`Planning`), events fresh.
    fn seed_moving(store: &Store, prompt: &str) -> u64 {
        let id = store.create_task(prompt, "factory").expect("create task");
        assert!(store
            .record(
                id,
                &TaskEvent::PlanningStarted {
                    run_id: "p1".into()
                },
                "seed-0"
            )
            .expect("record"));
        assert_eq!(
            store.project(id).expect("project").state,
            TaskState::Planning
        );
        id
    }

    const ALL_TIME: &str = "1970-01-01T00:00:00Z";

    #[test]
    fn sweep_parked_observes_escalated_with_reason_signature() {
        let db = TempDb::new("parked");
        let store = db.open();
        let id = seed_escalated(&store, "ship it");
        store
            .write_escalation(id, "results_gate", "spend cap hit, no PR")
            .expect("escalation row");
        assert_eq!(sweep_parked(&store).expect("sweep"), 1);
        assert_eq!(
            sweep_parked(&store).expect("sweep"),
            0,
            "re-sweep refreshes the row, it is not a new observation"
        );
        let obs = store
            .foreman_observations_since(ALL_TIME)
            .expect("observations");
        assert_eq!(obs.len(), 1);
        assert_eq!(obs[0].trigger, "parked");
        assert_eq!(obs[0].task_id, Some(id));
        assert_eq!(obs[0].signature, "escalated:results_gate");
        assert!(obs[0].detail.contains("ship it"), "{}", obs[0].detail);
        assert!(obs[0].detail.contains("Escalated"), "{}", obs[0].detail);
    }

    #[test]
    fn sweep_parked_ignores_non_escalated_tasks() {
        let db = TempDb::new("parked-ignore");
        let store = db.open();
        seed_moving(&store, "moving work");
        // A waiting-human task (plan approval) is not parked either.
        let waiting = store
            .create_task("waiting work", "factory")
            .expect("create");
        assert!(store
            .record(
                waiting,
                &TaskEvent::PlanningStarted {
                    run_id: "p1".into()
                },
                "w-0"
            )
            .expect("record"));
        assert!(store
            .record(
                waiting,
                &TaskEvent::PlanGenerated {
                    plan_version_id: 1,
                    hash: "h1".into(),
                    tier: RiskTier::Tier2,
                },
                "w-1"
            )
            .expect("record"));
        assert_eq!(
            store.project(waiting).expect("project").state,
            TaskState::AwaitingPlanApproval
        );
        assert_eq!(sweep_parked(&store).expect("sweep"), 0);
        assert!(store
            .foreman_observations_since(ALL_TIME)
            .expect("observations")
            .is_empty());
    }

    #[test]
    fn stalled_predicate_is_moving_unleased_and_aged() {
        let now = Utc::now();
        let aged = now - TimeDelta::hours(9);
        let fresh = now - TimeDelta::minutes(5);
        // A moving state, no lease, ≥ 8 h idle: stalled — and the boundary
        // itself is inclusive.
        assert!(stalled_hit(TaskState::Planning, false, aged, now));
        assert!(stalled_hit(
            TaskState::Implementing,
            false,
            now - TimeDelta::hours(8),
            now
        ));
        // Fresh activity, or a live lease: not stalled.
        assert!(!stalled_hit(TaskState::Planning, false, fresh, now));
        assert!(!stalled_hit(TaskState::Planning, true, aged, now));
        // Every moving state hits when aged + unleased.
        for state in MOVING_STATES {
            assert!(stalled_hit(state, false, aged, now), "{state:?}");
        }
        // Waiting-human, pre-work, and terminal states never do (15A §4).
        for state in [
            TaskState::Received,
            TaskState::AwaitingAnswer,
            TaskState::AwaitingPlanApproval,
            TaskState::Escalated,
            TaskState::HumanTakeover,
            TaskState::Merged,
            TaskState::Cancelled,
            TaskState::Rejected,
        ] {
            assert!(!stalled_hit(state, false, aged, now), "{state:?}");
        }
    }

    #[test]
    fn sweep_stalled_skips_fresh_and_leased_tasks() {
        let db = TempDb::new("stalled");
        let store = db.open();
        let moving = seed_moving(&store, "fresh work");
        // Fresh events: not stalled regardless of lease.
        assert_eq!(sweep_stalled(&store).expect("sweep"), 0);
        // A live lease excludes a moving task outright. (The aged+unleased
        // hit is decided by `stalled_hit` — the store stamps event `at` at
        // append time and has no injectable event clock, so the aged case
        // is unit-tested there with an injected `now`.)
        assert!(store.claim(moving, "daemon-a", 300).expect("claim"));
        assert_eq!(sweep_stalled(&store).expect("sweep"), 0);
        assert!(store
            .foreman_observations_since(ALL_TIME)
            .expect("observations")
            .is_empty());
    }

    #[test]
    fn row_lease_reading_matches_the_worker_discipline() {
        let db = TempDb::new("lease-read");
        let store = db.open();
        let id = seed_moving(&store, "leased work");
        let now = Utc::now();
        let row = || {
            store
                .all_tasks()
                .expect("all tasks")
                .into_iter()
                .find(|r| r.id == id)
                .expect("row")
        };
        // No lease: free.
        assert!(!row_has_live_lease(&row(), now));
        // Live lease: held.
        assert!(store.claim(id, "daemon-a", 300).expect("claim"));
        assert!(row_has_live_lease(&row(), now));
        // Expired lease (negative ttl plants a past expiry — the store's
        // own test idiom): dead, claimable.
        assert!(store.claim(id, "daemon-a", -60).expect("re-claim own row"));
        assert!(!row_has_live_lease(&row(), now));
    }

    #[test]
    fn tick_once_sweeps_and_writes_the_summary_line() {
        let db = TempDb::new("tick");
        let store = db.open();
        let id = seed_escalated(&store, "parked work");
        store
            .write_escalation(id, "results_gate", "spend cap")
            .expect("escalation row");
        // Watch-only tick (no runner wired): the candidate defers as
        // NoRunner. The P0 sweep behavior is unchanged; the heartbeat is
        // the dedicated thread's job now (15A §9), not the tick's.
        let mut buf: Vec<u8> = Vec::new();
        let report = tick_once(&store, None, None, None, None, &mut buf).expect("tick");
        assert!(!report.paused);
        assert_eq!(report.new_observations, 1);
        assert_eq!(report.open_tasks, 1);
        assert_eq!(report.diagnoses, 0);
        assert_eq!(report.packets, 0);
        let line = String::from_utf8(buf).expect("utf8");
        assert!(line.contains("foreman tick"), "{line}");
        assert!(line.contains("1 new observation(s)"), "{line}");
        assert!(line.contains("paused: no"), "{line}");
        // A second tick sees the same fleet: the observation
        // dedup-refreshes, the episode stays open.
        let mut buf2: Vec<u8> = Vec::new();
        let report2 = tick_once(&store, None, None, None, None, &mut buf2).expect("tick 2");
        assert_eq!(report2.new_observations, 0);
        assert!(
            store
                .foreman_observations_since("1970-01-01T00:00:00Z")
                .expect("observations")
                .len()
                == 1
        );
    }

    #[test]
    fn watch_only_tick_defers_candidates_with_one_announcement() {
        // §10 degradation: a candidate awaiting diagnosis with no runner
        // wired announces observe-and-report with ONE voice line per
        // tick (no spam), and the state is visible in `status`.
        let db = TempDb::new("tick-watch");
        let store = db.open();
        let a = seed_escalated(&store, "parked work");
        store
            .write_escalation(a, "results_gate", "spend cap")
            .expect("escalation row");
        let mut buf: Vec<u8> = Vec::new();
        let report = tick_once(&store, None, None, None, None, &mut buf).expect("tick");
        assert!(report.degraded);
        assert_eq!(report.diagnoses, 0);
        assert_eq!(report.packets, 0);
        let text = String::from_utf8(buf).expect("utf8");
        assert_eq!(
            text.lines()
                .filter(|l| l.contains("observe-and-report"))
                .count(),
            1,
            "one voice line per tick: {text}"
        );
    }

    #[test]
    fn tick_integrates_diagnosis_and_isolates_a_failing_candidate() {
        let db = TempDb::new("tick-p1");
        let store = db.open();
        let a = seed_escalated(&store, "results-gate work");
        store
            .write_escalation(a, "results_gate", "spend cap")
            .expect("escalation row");
        let b = seed_escalated(&store, "flaky work");
        store
            .write_escalation(b, "flaky_checks", "flaky")
            .expect("escalation row");
        // Two signature groups; the runner fails one of them — the tick
        // must survive (per-candidate isolation, the worker's discipline).
        let runner = FakeRunner::new("git-provisioning").fail_on("escalated:flaky_checks");
        let mut buf: Vec<u8> = Vec::new();
        let report = tick_once(&store, Some(&runner), None, None, None, &mut buf).expect("tick");
        assert_eq!(report.new_observations, 2);
        assert_eq!(report.diagnoses, 2, "one success + one failure recorded");
        assert_eq!(report.packets, 1);
        assert!(!report.degraded);
        let text = String::from_utf8(buf).expect("utf8");
        assert!(text.contains("foreman tick"), "{text}");
        assert!(text.contains("diagnoses: 2, packets: 1"), "{text}");
        // The successful candidate finalized + packeted.
        let final_ep = store
            .foreman_episodes_by_status("packeted")
            .expect("packeted")
            .into_iter()
            .find(|e| e.cluster_key == "git-provisioning")
            .expect("final episode");
        assert_eq!(final_ep.task_ids, vec![a]);
        assert!(final_ep.packet_msg_id.is_some());
        // The failed candidate recorded its failure and stayed open.
        let prov_failed = store
            .foreman_get_episode(
                store
                    .foreman_open_episode("obs:escalated:flaky_checks", "x", &[b])
                    .expect("reopen"),
            )
            .expect("prov")
            .expect("row");
        assert_eq!(prov_failed.status, "open");
        // The outbox carries the cluster packet: kind, first task, repo.
        let notes = store.pending_notifications(10).expect("notes");
        let cluster = notes
            .iter()
            .find(|n| n.kind == NOTIFY_FOREMAN_CLUSTER)
            .expect("cluster packet");
        assert_eq!(cluster.task_id, a);
        assert_eq!(cluster.repo, "factory");
        assert!(cluster.body.contains("## Foreman —"), "{}", cluster.body);
    }

    #[test]
    fn heartbeat_write_is_standalone_and_the_thread_honors_stop() {
        let db = TempDb::new("heartbeat");
        let store = db.open();
        assert!(store.foreman_heartbeat_latest().expect("latest").is_none());
        store.foreman_heartbeat_write().expect("write");
        assert!(store.foreman_heartbeat_latest().expect("latest").is_some());
        // The thread wiring (no timing assertion — the cadence is the
        // 30 s constant): spawn with stop pre-set, the thread exits and
        // joins. `run` owns the live wiring (spawn + join on exit).
        let stop = Arc::new(AtomicBool::new(true));
        let handle = spawn_heartbeat_thread(store.clone(), stop);
        handle.join().expect("join");
        assert!(store.foreman_heartbeat_latest().expect("latest").is_some());
    }

    #[test]
    fn status_renders_the_block_and_pause_flips_control() {
        let db = TempDb::new("status");
        let store = db.open();
        let id = seed_escalated(&store, "parked work");
        store
            .write_escalation(id, "results_gate", "spend cap")
            .expect("escalation row");
        // The observation the status line counts: the parked sweep is the
        // producer (production: the watcher tick; here: directly).
        sweep_parked(&store).expect("sweep");
        // The heartbeat lives on its dedicated thread in production
        // (`run`); the test seeds it directly so `status` has a stamp.
        store.foreman_heartbeat_write().expect("heartbeat");
        store
            .foreman_open_episode("cluster-x", "git provisioning cluster", &[id])
            .expect("episode");
        let now = Utc::now();
        let mut buf: Vec<u8> = Vec::new();
        status(&store, now, &mut buf).expect("status");
        let text = String::from_utf8(buf).expect("utf8");
        for needle in [
            "heartbeat:",
            "paused: no",
            "observations (24h): 1",
            "escalated:results_gate",
            "episodes (open): 1",
            "cluster-x",
            "diagnosis budget (today): 0 runs, 0 tokens",
        ] {
            assert!(text.contains(needle), "status lacks {needle:?}: {text}");
        }
        // The pause kill-switch (15A §3.4): "1" suspends, "0" resumes —
        // resume is a set, never a delete.
        assert!(!is_paused(&store).expect("paused"));
        set_pause(&store, true).expect("pause");
        assert!(is_paused(&store).expect("paused"));
        assert_eq!(
            store
                .foreman_get_control(CONTROL_PAUSED)
                .expect("control")
                .as_deref(),
            Some("1")
        );
        let mut buf: Vec<u8> = Vec::new();
        status(&store, now, &mut buf).expect("status paused");
        assert!(String::from_utf8(buf)
            .expect("utf8")
            .contains("paused: yes"));
        set_pause(&store, false).expect("resume");
        assert!(!is_paused(&store).expect("paused"));
        assert_eq!(
            store
                .foreman_get_control(CONTROL_PAUSED)
                .expect("control")
                .as_deref(),
            Some("0")
        );
    }

    #[test]
    fn status_renders_the_p1_counter_lines() {
        let db = TempDb::new("status-p1");
        let store = db.open();
        let a = seed_escalated(&store, "parked work");
        store
            .write_escalation(a, "results_gate", "spend cap")
            .expect("escalation row");
        // One diagnosis today + one packeted episode today.
        store
            .foreman_record_diagnosis(
                None,
                None,
                "cluster",
                "{\"ok\":true,\"over_cap\":false}",
                "{\"tokens\":5,\"wall_clock_secs\":1,\"run_wall_clock_secs\":1,\"agent_invocations\":1,\"tool_calls\":0,\"ci_reruns\":0,\"pr_updates\":0,\"review_rounds\":0,\"dollars_cents\":0}",
                None,
            )
            .expect("diagnosis");
        let ep = store
            .foreman_open_episode("git-provisioning", "cluster", &[a])
            .expect("episode");
        store
            .foreman_update_episode_status(ep, "packeted")
            .expect("packet");
        let now = Utc::now();
        let mut buf: Vec<u8> = Vec::new();
        status(&store, now, &mut buf).expect("status");
        let text = String::from_utf8(buf).expect("utf8");
        for needle in [
            "diagnoses today: 1 (cap 20)",
            "packets today: 1 (cap 10)",
            "episodes (open): 0",
            "diagnosis budget (today): 1 runs, 5 tokens",
        ] {
            assert!(text.contains(needle), "status lacks {needle:?}: {text}");
        }
    }

    #[test]
    fn poll_knob_falls_back_to_the_default() {
        // Unset and garbage both fall back to the pinned default (same
        // shape as the worker's knob ladder). Unique knob name: no other
        // test touches it.
        assert_eq!(
            env_num("FACTORY_FOREMAN_POLL_SECS_UNSET_TEST", DEFAULT_POLL_SECS),
            60
        );
        std::env::set_var("FACTORY_FOREMAN_POLL_SECS_TEST", "garbage");
        assert_eq!(
            env_num("FACTORY_FOREMAN_POLL_SECS_TEST", DEFAULT_POLL_SECS),
            60
        );
        std::env::set_var("FACTORY_FOREMAN_POLL_SECS_TEST", "5");
        assert_eq!(
            env_num("FACTORY_FOREMAN_POLL_SECS_TEST", DEFAULT_POLL_SECS),
            5
        );
        std::env::remove_var("FACTORY_FOREMAN_POLL_SECS_TEST");
    }

    #[test]
    fn tick_answers_pending_questions_end_to_end() {
        // 15A §7 integration: a pending question survives a full tick —
        // the store-first question needs no runner; the agent question
        // goes through the wired fake runner; both land in the outbox.
        let db = TempDb::new("tick-qa");
        let store = db.open();
        let id = seed_escalated(&store, "parked work");
        store
            .write_escalation(id, "results_gate", "spend cap")
            .expect("escalation row");
        let q_store = store
            .foreman_record_question(
                "cli:ops",
                "cli",
                Some(id),
                &format!("what state is task {id} in?"),
                r#"{"channel":"9","thread":"8"}"#,
            )
            .expect("question");
        let q_agent = store
            .foreman_record_question("cli:ops", "cli", None, "why did this park?", "")
            .expect("question 2");
        let fake = FakeQaRunner::new("The logs say: see event #1.");
        let mut buf: Vec<u8> = Vec::new();
        let report = tick_once(&store, None, Some(&fake), None, None, &mut buf).expect("tick");
        assert_eq!(report.qa_asked, 2);
        assert_eq!(report.qa_answered, 2);
        let text = String::from_utf8(buf).expect("utf8");
        assert!(text.contains("questions: 2 asked, 2 answered"), "{text}");
        // Both answers stored + delivered to the outbox.
        assert_eq!(
            store.foreman_answers_for(q_store).expect("answers")[0].source,
            "store"
        );
        assert_eq!(
            store.foreman_answers_for(q_agent).expect("answers")[0].source,
            "agent"
        );
        let notes = store.pending_notifications(10).expect("notes");
        let answer_notes = notes
            .iter()
            .filter(|n| n.kind == NOTIFY_FOREMAN_ANSWER)
            .count();
        assert_eq!(answer_notes, 2);
        assert!(store
            .foreman_pending_questions(10)
            .expect("pending")
            .is_empty());
    }

    #[test]
    fn status_renders_the_questions_line() {
        let db = TempDb::new("status-qa");
        let store = db.open();
        let id = seed_escalated(&store, "parked work");
        // One pending + one answered (answer row + status flip).
        store
            .foreman_record_question("cli:ops", "cli", Some(id), "what state is it in?", "")
            .expect("pending question");
        let q2 = store
            .foreman_record_question("cli:ops", "cli", None, "done question", "")
            .expect("answered question");
        store
            .foreman_answer_question(q2, "It is Planning.", "foreman")
            .expect("answer");
        let now = Utc::now();
        let mut buf: Vec<u8> = Vec::new();
        status(&store, now, &mut buf).expect("status");
        let text = String::from_utf8(buf).expect("utf8");
        assert!(
            text.contains("questions: 1 pending, 1 answered today"),
            "{text}"
        );
    }
}
