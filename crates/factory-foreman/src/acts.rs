//! The act engine (15A §5): packeted episodes → bounded autonomous acts.
//!
//! The LLM may *recommend* any act in its diagnosis verdict; this module
//! executes an act only when every codified check of §5.1 passes — the
//! checks are mechanical, the reasoning is the LLM's, and the audit log
//! records both. Every act (executed AND deferred) gets exactly one
//! `foreman_acts` audit row; every state-changing act appends its task
//! event through the store funnel with a `foreman:`-prefixed dedup key
//! (15A §8: the event log stays the single history of what happened to a
//! task). Never (§5.3): approve/merge/ack-security, bypass any gate, act
//! on a `HumanTakeover` task, or touch repo code — the engine's whole
//! vocabulary is the four event verbs below plus docker container
//! restarts.
//!
//! ## Unit of action (documented)
//!
//! The engine works on `packeted` episodes and acts on the episode's
//! FIRST task (the packet's task — the same task the cluster packet
//! names). One act per episode: the first option whose codified
//! preconditions all pass executes; options earlier than it that failed
//! are deferred-audited with their reason; options later than it are
//! never considered (no audit row — the episode's act is spent, and the
//! replay marker below makes a second pass impossible). An episode with
//! at least one audit row is skipped on every later tick
//! ([`Store::foreman_acts_count_for_episode`]) — replay-idempotent
//! without a new episode status.
//!
//! ## Verdict lookup (pinned decision)
//!
//! The diagnosis rows live under the PROVISIONAL episode
//! (`obs:<signature>`); the packeted episode is keyed by the verdict
//! `cluster_key`. The lookup therefore goes through the key:
//! [`Store::foreman_diagnoses_for_cluster_key`] pre-filters with a LIKE
//! against the row's own serialization, and [`find_clean_verdict`]
//! re-parses the envelope and matches `verdict.cluster_key` EXACTLY
//! (over-matches are filtered here, never acted on). Only a clean,
//! within-cap envelope (`ok` AND NOT `over_cap` — §10: an over-cap run
//! is "recorded, never packeted from", and an act is a stronger step
//! than packeting) whose key matches is an act source. No matching
//! diagnosis = a data gap: skip the episode with a voice line, no audit
//! row.
//!
//! ## Episode-level gates (documented)
//!
//! Three gates defer EVERY option of an episode before any verb check:
//! the verdict's own signal (`autonomous_ok` false — a signal, not an
//! authorization, 15A §5), the §5.3 security gate (the task's escalation
//! reason is `security_finding`, or a pending security escalation
//! exists), and the §5.3 takeover gate (the task is `HumanTakeover` —
//! the human has the worktree, period). §5.1 lists the security gate
//! under resume only; the acceptance bound "no path acts on a security
//! task, a HumanTakeover task" makes it global — a cancel or heal on a
//! security task is as forbidden as a resume.
//!
//! ## Caps (pinned decision, one deviation recorded)
//!
//! §5.4: max 2 foreman resumes per task, max 1 split per task, all-time.
//! The cap counts BOTH audit-row forms — bare-verb rows via
//! [`Store::foreman_acts_count`] and the engine's own JSON rows via
//! [`Store::foreman_acts_count_for_verb`] (`act LIKE '%"verb":"…"%';
//! the two forms are disjoint, so the sum is exact). The pinned
//! exact-match accessor alone cannot count the engine's JSON rows, and
//! an uncountable engine act would let the cap be crossed by a different
//! episode of the same task — the acceptance bound forbids that.
//!
//! ## Failure shapes (documented)
//!
//! - Infra healing failure (docker down, restart refused): the episode
//!   errors out of the stage (isolated, voice line, NO audit row) — a
//!   transient docker outage must not park the act forever; the next
//!   tick retries (no marker was written).
//! - Split: the follow-up task is created FIRST, then the original is
//!   abandoned. If the abandon fails after the create, the follow-up
//!   stands (a fresh row with fresh budgets, harmless): the failure is
//!   AUDITED (deferred, reason carries the error) + voice-lined, and the
//!   marker stops retries.
//! - Pause (§3.4): the whole stage skips with ONE voice line; watching
//!   continues.
//!
//! `open_pr` is human-confirm (§5.2 — unit J delivers the packet): the
//! engine AUDITS the deferral, never acts. `human`: the packet IS the
//! escalation — audited as deferred.

use std::io::Write;

use chrono::{DateTime, Utc};

use factory_core::event::TaskEvent;
use factory_core::state::{Task, TaskState};
use factory_store::{
    ForemanDiagnosisRow, ForemanEpisode, Store, StoreError, NOTIFY_FOREMAN_CLOSEOUT,
};

use crate::clustering::{repo_of_task, EPISODE_PACKETED};
use crate::verdict::{DiagnosisRecord, ForemanOption, ForemanVerb, ForemanVerdict};
use crate::watcher::{is_paused, trunc_chars, ForemanError};

/// §5.4 anti-loop cap: max foreman resumes per task (all-time).
pub const RESUME_CAP_PER_TASK: u64 = 2;
/// §5.4 anti-loop cap: max splits per task.
pub const SPLIT_CAP_PER_TASK: u64 = 1;
/// The escalation-reason wire name the security gate blocks on
/// (`EscalationReason::SecurityFinding`'s serde name, 12A).
pub const SECURITY_REASON: &str = "security_finding";
/// The escalation-reason wire name the owner-gated factory merge gate blocks on.
pub const MERGE_GUARD_REASON: &str = "factory_merge_guard";
/// Audit-row `detail` bound (the option label, pinned).
pub const AUDIT_DETAIL_CHARS: usize = 120;
/// Audit-row `reason` bound.
pub const AUDIT_REASON_CHARS: usize = 200;
/// `verdict_excerpt` bound (the root cause's first 200 chars, pinned).
pub const VERDICT_EXCERPT_CHARS: usize = 200;
/// Close-out body root-cause excerpt bound (pinned: 300).
pub const CLOSEOUT_CAUSE_CHARS: usize = 300;
/// Split follow-up prompt's original-prompt excerpt bound (pinned: 2000).
pub const SPLIT_PROMPT_EXCERPT_CHARS: usize = 2000;
/// Diagnosis-lookup bound, newest-first: a packeted episode carries one
/// clean diagnosis per key; the bound is a runaway backstop, not a cap.
pub const DIAGNOSIS_LOOKUP_LIMIT: i64 = 20;

// The pinned deferral reasons (the audit trail's `reason` field — one
// string per precondition, stable for the status/CLI surfaces).
const DEFER_NOT_AUTONOMOUS: &str = "verdict autonomous_ok false";
const DEFER_TAKEOVER: &str = "human takeover gate: the human has the worktree";
const DEFER_NO_ORIGIN: &str = "escalation has no origin state (pre_escalation unset)";
const DEFER_SPLIT_NO_DETAIL: &str = "split option carries no detail to narrow the follow-up";
const DEFER_CANCEL_NO_DETAIL: &str = "cancel option carries no detail for the close-out";
const DEFER_OPEN_PR: &str = "human-confirm: the PR packet is unit J's delivery — the engine audits the deferral, never acts";
const DEFER_HUMAN: &str = "the packet IS the escalation — a human decides; audited as deferred";
const DEFER_NO_HEALER: &str = "no healer wired — docker restart unavailable";

/// Environment-level repair seam (15A §5.1 "Infra healing"): restart the
/// wedged RUNNING task containers of one task. The foreman container
/// mounts docker.sock (host netns + NET_ADMIN) and the runner image
/// carries the docker CLI — the diagnosis launch path already runs
/// `docker run` from here. Environment only: NEVER repo code (a code fix
/// is a task like any other, with plan approval).
pub trait HealRunner {
    /// Restart every running container of `task_id`; returns the count
    /// restarted. A command failure is `Err(String)` — the act stage
    /// isolates the episode (voice line, no audit row) and retries the
    /// next tick.
    fn restart_task_containers(&self, task_id: u64) -> Result<u32, String>;
}

/// The docker-CLI healer (production wiring):
/// `docker ps --filter name=factory-task<id>- --filter status=running
/// --format {{.Names}}` → the exact-id guard per name →
/// `docker restart <name>` each. The docker name filter is a regex
/// SEARCH, not an exact match, so the guard ([`exact_task_name`]) is the
/// authority on which rows are touched. The first failing command fails
/// the whole repair (loud; the stage retries next tick).
pub struct DockerHealer;

impl HealRunner for DockerHealer {
    fn restart_task_containers(&self, task_id: u64) -> Result<u32, String> {
        let prefix = format!("factory-task{task_id}-");
        let out = std::process::Command::new("docker")
            .args([
                "ps",
                "--filter",
                &format!("name={prefix}"),
                "--filter",
                "status=running",
                "--format",
                "{{.Names}}",
            ])
            .output()
            .map_err(|e| format!("docker ps: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "docker ps: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        let stdout = String::from_utf8_lossy(&out.stdout);
        let mut restarted = 0u32;
        for name in stdout.lines().map(str::trim).filter(|l| !l.is_empty()) {
            if !exact_task_name(name, task_id) {
                // Outside the guard: not this task's container (a
                // substring match of the filter) — never touched.
                continue;
            }
            let st = std::process::Command::new("docker")
                .args(["restart", name])
                .output()
                .map_err(|e| format!("docker restart {name}: {e}"))?;
            if !st.status.success() {
                return Err(format!(
                    "docker restart {name}: {}",
                    String::from_utf8_lossy(&st.stderr).trim()
                ));
            }
            restarted += 1;
        }
        Ok(restarted)
    }
}

/// The exact-id guard (pinned): the name must match
/// `^factory-task<id>-(\D.*)$` — the prefix WITH its trailing dash (task
/// 6 can never match task 65's `factory-task65-…`), a non-empty
/// remainder, and a non-digit first character. Hand-rolled: the crate
/// carries no regex dep, and factory container names are ASCII
/// (`factory-task<id>-<role>-<attempt>`), so the `\D`/ascii-digit
/// distinction is unreachable.
pub fn exact_task_name(name: &str, task_id: u64) -> bool {
    let prefix = format!("factory-task{task_id}-");
    match name.strip_prefix(&prefix) {
        Some(rest) => !rest.is_empty() && !rest.starts_with(|c: char| c.is_ascii_digit()),
        None => false,
    }
}

/// The act stage's tally. `executed`/`resumes`/`splits`/`cancels`/
/// `heals` count EXECUTED acts (event appended or containers restarted);
/// `deferred` counts acts a precondition refused (audit row written with
/// the reason, no event). `episodes` counts the packeted episodes the
/// stage considered (a paused stage considers none).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ActStageReport {
    pub episodes: usize,
    pub executed: usize,
    pub deferred: usize,
    pub resumes: usize,
    pub splits: usize,
    pub cancels: usize,
    pub heals: usize,
}

/// One episode's pass tally (internal).
#[derive(Debug, Clone, Copy, Default)]
struct EpisodeOutcome {
    executed: usize,
    deferred: usize,
    resumes: usize,
    splits: usize,
    cancels: usize,
    heals: usize,
}

/// The P3 act stage (15A §5): every `packeted` episode → verdict lookup
/// → episode gates → per-option precondition checks → execute-or-defer,
/// each act audited. Pause suspends the whole stage with one voice line
/// (§3.4). Per-episode isolation: a bad episode is voice-lined and never
/// kills the stage (the worker's per-task discipline). `healer: None`
/// degrades `heal_env` to defer. `now` is the stage's clock seam — the
/// store stamps rows and events itself, so nothing reads it today; it
/// keeps the stage's shape aligned with the diagnosis/Q&A stages.
pub fn run_act_stage(
    store: &Store,
    healer: Option<&dyn HealRunner>,
    _now: &DateTime<Utc>,
    out: &mut impl Write,
) -> Result<ActStageReport, ForemanError> {
    let mut report = ActStageReport::default();
    if is_paused(store)? {
        // §3.4: the kill-switch suspends autonomous acts; watching
        // (the other stages) continues. ONE voice line, no audits.
        writeln!(out, "foreman: paused — acts deferred")?;
        let _ = out.flush();
        return Ok(report);
    }
    for ep in store.foreman_episodes_by_status(EPISODE_PACKETED)? {
        report.episodes += 1;
        match act_episode(store, healer, &ep, out) {
            Ok(Some(o)) => {
                report.executed += o.executed;
                report.deferred += o.deferred;
                report.resumes += o.resumes;
                report.splits += o.splits;
                report.cancels += o.cancels;
                report.heals += o.heals;
            }
            Ok(None) => {} // skipped: the voice lines are written inside
            Err(e) => {
                // Per-episode isolation: record + continue. No audit row
                // (the episode retries next tick — the marker is the
                // audit trail).
                writeln!(out, "foreman acts: episode {} failed: {e}", ep.cluster_key)?;
            }
        }
    }
    let _ = out.flush();
    Ok(report)
}

/// One packeted episode's pass. `Ok(None)` = skipped (already acted —
/// silently; no task — voice line; no clean diagnosis — voice line).
fn act_episode(
    store: &Store,
    healer: Option<&dyn HealRunner>,
    ep: &ForemanEpisode,
    out: &mut impl Write,
) -> Result<Option<EpisodeOutcome>, ForemanError> {
    // Replay idempotency: the audit trail IS the marker — an episode
    // with at least one audit row has been through the stage; skip
    // silently (a second pass would re-act or re-spam).
    if store.foreman_acts_count_for_episode(ep.id)? > 0 {
        return Ok(None);
    }
    // The unit of action (module docs): the episode's first task — the
    // packet's task. An episode without one is a data gap.
    let Some(task_id) = ep.task_ids.first().copied() else {
        writeln!(
            out,
            "foreman acts: episode {} carries no task — skipped",
            ep.cluster_key
        )?;
        return Ok(None);
    };
    // Verdict lookup by cluster key (module docs): the diagnosis rows
    // live under the PROVISIONAL episode.
    let Some(verdict) = clean_verdict_for(store, ep)? else {
        writeln!(
            out,
            "foreman acts: episode {} — no ok diagnosis for the cluster key; skipped",
            ep.cluster_key
        )?;
        return Ok(None);
    };
    let task = store.project(task_id)?;
    let mut outcome = EpisodeOutcome::default();
    // Episode-level gates: each defers EVERY option (module docs).
    if let Some(reason) = episode_gate(store, task_id, &task, &verdict)? {
        for opt in &verdict.options {
            defer(store, ep, task_id, opt, &reason, &verdict, &mut outcome)?;
        }
        return Ok(Some(outcome));
    }
    let mut acted = false;
    for opt in &verdict.options {
        if acted {
            // The episode's act is spent: later options were never act
            // candidates (no audit row for them).
            break;
        }
        if let Some(reason) = option_gate(store, healer, &task, task_id, opt)? {
            defer(store, ep, task_id, opt, &reason, &verdict, &mut outcome)?;
            continue;
        }
        execute(store, healer, ep, task_id, opt, &verdict, out, &mut outcome)?;
        acted = true;
    }
    Ok(Some(outcome))
}

/// The episode-level gates (module docs): `Some(reason)` = the episode
/// must not act, every option defers with it. Order: the verdict's own
/// signal, then the mechanical §5.3 gates.
fn episode_gate(
    store: &Store,
    task_id: u64,
    task: &Task,
    verdict: &ForemanVerdict,
) -> Result<Option<String>, StoreError> {
    if !verdict.autonomous_ok {
        return Ok(Some(DEFER_NOT_AUTONOMOUS.to_string()));
    }
    // §5.3 security gate: the newest escalation's reason wire name, or
    // any pending security escalation row. A security finding is a human
    // question — it never enters an autonomous path (any verb).
    let reason = store
        .escalations_for(task_id)?
        .pop()
        .map(|(reason, _summary)| reason);
    if reason.as_deref() == Some(SECURITY_REASON) {
        return Ok(Some(format!(
            "security gate: escalation reason {SECURITY_REASON}"
        )));
    }
    let pending = store.pending_security_escalations(task_id)?;
    if pending > 0 {
        return Ok(Some(format!(
            "security gate: {pending} pending security escalation(s)"
        )));
    }
    if reason.as_deref() == Some(MERGE_GUARD_REASON) {
        return Ok(Some(
            "factory merge guard: owner-gated merge closeout — human act only".to_string(),
        ));
    }
    // §5.3: never act on a HumanTakeover task.
    if task.state == TaskState::HumanTakeover {
        return Ok(Some(DEFER_TAKEOVER.to_string()));
    }
    Ok(None)
}

/// The per-verb codified checks (§5.1, mechanical): `Some(reason)` =
/// defer with it, `None` = the option may execute. The episode-level
/// gates (autonomous_ok, security, takeover) have already passed.
fn option_gate(
    store: &Store,
    healer: Option<&dyn HealRunner>,
    task: &Task,
    task_id: u64,
    opt: &ForemanOption,
) -> Result<Option<String>, StoreError> {
    match opt.verb {
        ForemanVerb::Resume => {
            // "Resume a PARKED task": the projection must be Escalated.
            if task.state != TaskState::Escalated {
                return Ok(Some(format!(
                    "task not parked: state {:?} — resume requires Escalated",
                    task.state
                )));
            }
            // `EscalationResume` returns to `pre_escalation` (factory-core
            // state machine: MissingOrigin otherwise) — check it here so
            // the deferral is clean, not a rejected transition.
            if task.pre_escalation.is_none() {
                return Ok(Some(DEFER_NO_ORIGIN.to_string()));
            }
            // §5.4: < 2 prior foreman resumes, all-time.
            let prior = prior_acts(store, task_id, ForemanVerb::Resume)?;
            if prior >= RESUME_CAP_PER_TASK {
                return Ok(Some(format!(
                    "resume cap reached: {prior} prior foreman resume(s) (cap {RESUME_CAP_PER_TASK})"
                )));
            }
            Ok(None)
        }
        ForemanVerb::Split => {
            // The split's abandon (`EscalationAbandon`) is legal only
            // from Escalated — the same parked gate as resume.
            if task.state != TaskState::Escalated {
                return Ok(Some(format!(
                    "task not parked: state {:?} — split's abandon requires Escalated",
                    task.state
                )));
            }
            // §5.4: max 1 split per task.
            let prior = prior_acts(store, task_id, ForemanVerb::Split)?;
            if prior >= SPLIT_CAP_PER_TASK {
                return Ok(Some(format!(
                    "split cap reached: {prior} prior foreman split(s) (cap {SPLIT_CAP_PER_TASK})"
                )));
            }
            // The follow-up prompt narrows FROM the option's detail: an
            // empty detail leaves nothing to narrow to.
            if opt.detail.trim().is_empty() {
                return Ok(Some(DEFER_SPLIT_NO_DETAIL.to_string()));
            }
            Ok(None)
        }
        ForemanVerb::Cancel => {
            // `CancelRequested` is legal from every NON-terminal state
            // (§5.1: cancel is terminal-by-nature — no re-cancel).
            if task.state.is_terminal() {
                return Ok(Some(format!(
                    "task already terminal ({:?}) — cancel is terminal-by-nature",
                    task.state
                )));
            }
            // The close-out note cites the option's detail: an empty one
            // leaves the close-out without a "why".
            if opt.detail.trim().is_empty() {
                return Ok(Some(DEFER_CANCEL_NO_DETAIL.to_string()));
            }
            Ok(None)
        }
        // §5.2 human-confirm: unit J delivers the packet — the engine
        // audits the deferral, never acts.
        ForemanVerb::OpenPr => Ok(Some(DEFER_OPEN_PR.to_string())),
        // The packet IS the escalation: a human decides.
        ForemanVerb::Human => Ok(Some(DEFER_HUMAN.to_string())),
        ForemanVerb::HealEnv => {
            if healer.is_none() {
                return Ok(Some(DEFER_NO_HEALER.to_string()));
            }
            Ok(None)
        }
    }
}

/// Prior acts of this verb on this task, all-time: BOTH audit-row forms
/// (module docs, "Caps"). The two forms are disjoint, so the sum is
/// exact.
fn prior_acts(store: &Store, task_id: u64, verb: ForemanVerb) -> Result<u64, StoreError> {
    Ok(store.foreman_acts_count(task_id, verb.as_str())?
        + store.foreman_acts_count_for_verb(task_id, verb.as_str())?)
}

/// The episode's clean diagnosis (module docs): the newest row (id DESC)
/// whose envelope is `{"ok":true,"over_cap":false}` AND whose verdict's
/// `cluster_key` equals the episode's key. `None` = data gap (no rows,
/// failed/over-cap envelopes, key mismatches) — the caller skips the
/// episode with a voice line.
pub(crate) fn clean_verdict_for(
    store: &Store,
    ep: &ForemanEpisode,
) -> Result<Option<ForemanVerdict>, StoreError> {
    let rows = store.foreman_diagnoses_for_cluster_key(&ep.cluster_key, DIAGNOSIS_LOOKUP_LIMIT)?;
    Ok(find_clean_verdict(&rows, &ep.cluster_key))
}

/// Pure envelope filter (unit-tested): the first ok, within-cap envelope
/// whose verdict carries the episode's key. A malformed envelope is not
/// an act source (the row is unreadable — data gap).
fn find_clean_verdict(rows: &[ForemanDiagnosisRow], key: &str) -> Option<ForemanVerdict> {
    rows.iter()
        .filter_map(|row| serde_json::from_str::<DiagnosisRecord>(&row.verdict).ok())
        .find(|rec| {
            rec.ok && !rec.over_cap && rec.verdict.as_ref().is_some_and(|v| v.cluster_key == key)
        })
        .and_then(|rec| rec.verdict)
}

/// One deferred option: exactly one audit row, no event (module docs).
fn defer(
    store: &Store,
    ep: &ForemanEpisode,
    task_id: u64,
    opt: &ForemanOption,
    reason: &str,
    verdict: &ForemanVerdict,
    outcome: &mut EpisodeOutcome,
) -> Result<(), StoreError> {
    let act = act_json(opt.verb, "deferred", reason, &opt.label, None);
    store.foreman_record_act(
        Some(ep.id),
        task_id,
        &act,
        &trunc_chars(&verdict.root_cause, VERDICT_EXCERPT_CHARS),
        "",
    )?;
    outcome.deferred += 1;
    Ok(())
}

/// One executed option (the gates passed): the event verb, then the
/// audit row, then the voice line. Heal failure is the one error that
/// writes no audit row (module docs): it propagates as
/// [`ForemanError::Heal`] and the stage isolates the episode.
#[allow(clippy::too_many_arguments)]
fn execute(
    store: &Store,
    healer: Option<&dyn HealRunner>,
    ep: &ForemanEpisode,
    task_id: u64,
    opt: &ForemanOption,
    verdict: &ForemanVerdict,
    out: &mut impl Write,
    outcome: &mut EpisodeOutcome,
) -> Result<(), ForemanError> {
    let excerpt = trunc_chars(&verdict.root_cause, VERDICT_EXCERPT_CHARS);
    match opt.verb {
        ForemanVerb::Resume => {
            let dedup = format!("foreman:resume:{task_id}:{}", ep.id);
            // The store funnel applies the transition + appends in one
            // transaction (dedup: a replay drops at insert).
            store.record(task_id, &TaskEvent::EscalationResume, &dedup)?;
            audit(
                store, ep.id, task_id, opt.verb, "executed", "", &opt.label, None, &dedup, &excerpt,
            )?;
            writeln!(
                out,
                "foreman acts: resumed task {task_id} — episode {}",
                ep.cluster_key
            )?;
            outcome.executed += 1;
            outcome.resumes += 1;
        }
        ForemanVerb::Split => {
            // Pinned order: the follow-up FIRST, then the abandon. The
            // follow-up stands on its own (a fresh row with fresh
            // budgets, harmless), so an abandon failure after the create
            // is audited, not retried (module docs).
            let original_prompt = store.task_prompt(task_id)?;
            let follow_prompt = format!(
                "Split follow-up for task {task_id} (foreman episode {key}).\n\n{detail}\n\nOriginal prompt (excerpt):\n{excerpt}",
                task_id = task_id,
                key = ep.cluster_key,
                detail = opt.detail.trim(),
                excerpt = trunc_chars(&original_prompt, SPLIT_PROMPT_EXCERPT_CHARS),
            );
            let repo = repo_of_task(store, Some(task_id))?;
            let follow_id = store.create_task(&follow_prompt, &repo)?;
            let dedup = format!("foreman:split:{task_id}:{}", ep.id);
            match store.record(task_id, &TaskEvent::EscalationAbandon, &dedup) {
                Ok(_) => {
                    audit(
                        store, ep.id, task_id, opt.verb, "executed", "", &opt.label, None, &dedup,
                        &excerpt,
                    )?;
                    writeln!(
                        out,
                        "foreman acts: split task {task_id} → follow-up {follow_id} — episode {}",
                        ep.cluster_key
                    )?;
                    outcome.executed += 1;
                    outcome.splits += 1;
                }
                Err(e) => {
                    // The follow-up stands; the abandon failed: audit
                    // the failure (deferred — the act did not complete)
                    // + voice line. The marker stops retries.
                    let reason = format!("follow-up {follow_id} created but abandon failed: {e}");
                    let act = act_json(opt.verb, "deferred", &reason, &opt.label, None);
                    store.foreman_record_act(Some(ep.id), task_id, &act, &excerpt, "")?;
                    writeln!(
                        out,
                        "foreman acts: episode {} split: {reason} — the follow-up stands",
                        ep.cluster_key
                    )?;
                    outcome.deferred += 1;
                }
            }
        }
        ForemanVerb::Cancel => {
            let dedup = format!("foreman:cancel:{task_id}:{}", ep.id);
            store.record(task_id, &TaskEvent::CancelRequested, &dedup)?;
            // The close-out note (pinned body shape): what was
            // concluded, why. The bridge's shared post arm renders any
            // kind and its `_` episode arm resolves it after posting
            // (one-shot — correct for close-outs); in-thread posting
            // beside the cluster packet is P4 (recorded deviation).
            let body = format!(
                "Close-out — episode {}, task {}\n\n{}\n\n{}",
                ep.cluster_key,
                task_id,
                trunc_chars(&verdict.root_cause, CLOSEOUT_CAUSE_CHARS),
                opt.detail.trim()
            );
            let repo = repo_of_task(store, Some(task_id))?;
            store.foreman_enqueue_notification(
                NOTIFY_FOREMAN_CLOSEOUT,
                Some(task_id),
                &body,
                &repo,
            )?;
            audit(
                store, ep.id, task_id, opt.verb, "executed", "", &opt.label, None, &dedup, &excerpt,
            )?;
            writeln!(
                out,
                "foreman acts: cancelled task {task_id} — episode {} (close-out enqueued)",
                ep.cluster_key
            )?;
            outcome.executed += 1;
            outcome.cancels += 1;
        }
        ForemanVerb::HealEnv => {
            let restarted = healer
                .expect("gate checked the healer")
                .restart_task_containers(task_id)
                .map_err(ForemanError::Heal)?;
            // No task event: infra healing appends nothing to the task
            // log (it is environment-level, §5.1) — `event_dedup` "".
            audit(
                store,
                ep.id,
                task_id,
                opt.verb,
                "executed",
                "",
                &opt.label,
                Some(restarted),
                "",
                &excerpt,
            )?;
            writeln!(
                out,
                "foreman acts: healed task {task_id} — restarted {restarted} container(s), episode {}",
                ep.cluster_key
            )?;
            outcome.executed += 1;
            outcome.heals += 1;
        }
        // The gates defer every other verb: unreachable here.
        ForemanVerb::OpenPr | ForemanVerb::Human => {
            unreachable!("option_gate defers open_pr/human")
        }
    }
    Ok(())
}

/// One audit row: `foreman_record_act` with the JSON `act` shape, the
/// root-cause excerpt, and the event dedup key ("" when the act appended
/// no event).
#[allow(clippy::too_many_arguments)]
fn audit(
    store: &Store,
    episode_id: u64,
    task_id: u64,
    verb: ForemanVerb,
    outcome: &str,
    reason: &str,
    detail: &str,
    restarted: Option<u32>,
    event_dedup: &str,
    excerpt: &str,
) -> Result<u64, StoreError> {
    let act = act_json(verb, outcome, reason, detail, restarted);
    store.foreman_record_act(Some(episode_id), task_id, &act, excerpt, event_dedup)
}

/// The pinned act-audit JSON: `verb`/`outcome`/`reason`/`detail` always
/// (`detail` = the option's LABEL, bounded [`AUDIT_DETAIL_CHARS`];
/// `reason` bounded [`AUDIT_REASON_CHARS`]), plus `restarted` for
/// executed `heal_env` acts.
fn act_json(
    verb: ForemanVerb,
    outcome: &str,
    reason: &str,
    detail: &str,
    restarted: Option<u32>,
) -> String {
    let mut value = serde_json::json!({
        "verb": verb.as_str(),
        "outcome": outcome,
        "reason": trunc_chars(reason, AUDIT_REASON_CHARS),
        "detail": trunc_chars(detail, AUDIT_DETAIL_CHARS),
    });
    if let Some(n) = restarted {
        if let Some(map) = value.as_object_mut() {
            map.insert("restarted".to_string(), serde_json::json!(n));
        }
    }
    value.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clustering::testkit::usage;
    use factory_core::event::EscalationReason;
    use factory_core::tier::RiskTier;
    use factory_store::{ForemanActRow, NOTIFY_FOREMAN_CLOSEOUT};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// Throwaway db with a unique name; no state shared between tests
    /// (the store/foreman test idiom).
    struct TempDb(PathBuf);

    impl TempDb {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let path = std::env::temp_dir().join(format!(
                "factory-foreman-acts-test-{tag}-{}-{nanos}-{}.sqlite3",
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

    /// The hermetic healer: counts calls, remembers the task, returns
    /// the pinned result. The docker path is never touched.
    struct FakeHealer {
        calls: AtomicU64,
        last_task: AtomicU64,
        count: u32,
        fail: bool,
    }

    impl FakeHealer {
        fn new(count: u32) -> Self {
            Self {
                calls: AtomicU64::new(0),
                last_task: AtomicU64::new(0),
                count,
                fail: false,
            }
        }
        fn failing() -> Self {
            Self {
                calls: AtomicU64::new(0),
                last_task: AtomicU64::new(0),
                count: 0,
                fail: true,
            }
        }
    }

    impl HealRunner for FakeHealer {
        fn restart_task_containers(&self, task_id: u64) -> Result<u32, String> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            self.last_task.store(task_id, Ordering::Relaxed);
            if self.fail {
                return Err("fake docker failure".to_string());
            }
            Ok(self.count)
        }
    }

    /// Seed a task at an arbitrary state via the event funnel.
    fn seed_task(store: &Store, prompt: &str, steps: Vec<TaskEvent>) -> u64 {
        let id = store.create_task(prompt, "factory").expect("create task");
        for (i, ev) in steps.iter().enumerate() {
            assert!(
                store
                    .record(id, ev, &format!("seed-{id}-{i}"))
                    .expect("record"),
                "step {i}"
            );
        }
        id
    }

    /// A task parked `Escalated` (origin `Approved`): the plan path the
    /// watcher tests seed.
    fn seed_parked(store: &Store, prompt: &str) -> u64 {
        seed_task(
            store,
            prompt,
            vec![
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
            ],
        )
    }

    fn option(verb: ForemanVerb, detail: &str) -> ForemanOption {
        ForemanOption {
            verb,
            label: format!("{} option", verb.as_str()),
            detail: detail.to_string(),
            cost: "low".to_string(),
            risk: "low".to_string(),
            recommended: true,
        }
    }

    fn verdict(verb: ForemanVerb, autonomous_ok: bool) -> ForemanVerdict {
        verdict_with_options(
            vec![option(verb, "the narrowed follow-up detail")],
            autonomous_ok,
        )
    }

    fn verdict_with_options(options: Vec<ForemanOption>, autonomous_ok: bool) -> ForemanVerdict {
        ForemanVerdict {
            cluster_key: "git-provisioning".to_string(),
            root_cause: "root cause: the runner image's git provisioning step writes to a path the container cannot reach".to_string(),
            confidence: crate::verdict::ForemanConfidence::Medium,
            evidence: vec!["event #1234: commit blocked".to_string()],
            options,
            autonomous_ok,
        }
    }

    /// Seed the full P1 shape: a provisional episode (the diagnosis's
    /// recorded home) + the cluster diagnosis row against it + the
    /// packeted episode under the verdict's cluster_key. Returns the
    /// packeted episode id.
    fn seed_verdict_episode(store: &Store, task_id: u64, v: ForemanVerdict) -> u64 {
        let prov = store
            .foreman_open_episode("obs:seed-sig", "candidate", &[task_id])
            .expect("provisional episode");
        store
            .foreman_record_diagnosis(
                Some(prov),
                None,
                "cluster",
                &DiagnosisRecord::ok(v.clone()).to_row_json(),
                &crate::verdict::usage_row_json(&usage(5)),
                None,
            )
            .expect("diagnosis");
        let ep = store
            .foreman_open_episode(&v.cluster_key, "final", &[task_id])
            .expect("episode");
        store
            .foreman_update_episode_status(ep, "packeted")
            .expect("packet");
        ep
    }

    fn audit_rows(store: &Store, ep: u64) -> Vec<ForemanActRow> {
        store.foreman_acts_for_episode(ep).expect("act rows")
    }

    fn act_value(row: &ForemanActRow) -> serde_json::Value {
        serde_json::from_str(&row.act).expect("act json")
    }

    fn find_foreman_event(store: &Store, task_id: u64, dedup: &str) -> Option<TaskEvent> {
        store
            .replay(task_id)
            .expect("replay")
            .into_iter()
            .find(|rec| rec.dedup_key == dedup)
            .map(|rec| rec.event)
    }

    // ---- Executions -------------------------------------------------

    #[test]
    fn resume_executes_with_the_pinned_dedup_and_audit() {
        let db = TempDb::new("resume-exec");
        let store = db.open();
        let task = seed_parked(&store, "parked work");
        let ep = seed_verdict_episode(&store, task, verdict(ForemanVerb::Resume, true));
        let mut buf: Vec<u8> = Vec::new();
        let now = Utc::now();
        let report = run_act_stage(&store, None, &now, &mut buf).expect("stage");
        assert_eq!(report.episodes, 1);
        assert_eq!(report.executed, 1);
        assert_eq!(report.resumes, 1);
        assert_eq!(report.deferred, 0);
        // The task returned to its origin (Approved), origin cleared.
        let t = store.project(task).expect("project");
        assert_eq!(t.state, TaskState::Approved);
        assert_eq!(t.pre_escalation, None);
        // The event: the pinned dedup key.
        assert!(matches!(
            find_foreman_event(&store, task, &format!("foreman:resume:{task}:{ep}")),
            Some(TaskEvent::EscalationResume)
        ));
        // Exactly one audit row, the pinned JSON shape.
        let rows = audit_rows(&store, ep);
        assert_eq!(rows.len(), 1);
        let act = act_value(&rows[0]);
        assert_eq!(act["verb"], "resume");
        assert_eq!(act["outcome"], "executed");
        assert_eq!(act["reason"], "");
        assert_eq!(act["detail"], "resume option");
        assert_eq!(rows[0].event_dedup, format!("foreman:resume:{task}:{ep}"));
        assert!(
            rows[0]
                .verdict_excerpt
                .starts_with("root cause: the runner image"),
            "{}",
            rows[0].verdict_excerpt
        );
        let text = String::from_utf8(buf).expect("utf8");
        assert!(text.contains(&format!("resumed task {task}")), "{text}");
    }

    #[test]
    fn split_executes_with_the_pinned_prompt_and_abandons() {
        let db = TempDb::new("split-exec");
        let store = db.open();
        let task = seed_parked(&store, "the original parked prompt");
        let ep = seed_verdict_episode(&store, task, verdict(ForemanVerb::Split, true));
        let mut buf: Vec<u8> = Vec::new();
        let now = Utc::now();
        let report = run_act_stage(&store, None, &now, &mut buf).expect("stage");
        assert_eq!(report.executed, 1);
        assert_eq!(report.splits, 1);
        // The follow-up: newest task, pinned prompt shape, original repo.
        let tasks = store.all_tasks().expect("tasks");
        assert_eq!(tasks.len(), 2);
        let follow = tasks.iter().map(|t| t.id).max().expect("follow id");
        let prompt = store.task_prompt(follow).expect("prompt");
        assert!(
            prompt.starts_with(&format!(
                "Split follow-up for task {task} (foreman episode git-provisioning).\n\nthe narrowed follow-up detail\n\nOriginal prompt (excerpt):\n"
            )),
            "{prompt}"
        );
        assert!(prompt.contains("the original parked prompt"), "{prompt}");
        assert_eq!(
            tasks.iter().find(|t| t.id == follow).expect("row").repo,
            "factory"
        );
        // The original abandoned → Rejected, event with the pinned dedup.
        assert_eq!(
            store.project(task).expect("project").state,
            TaskState::Rejected
        );
        assert!(matches!(
            find_foreman_event(&store, task, &format!("foreman:split:{task}:{ep}")),
            Some(TaskEvent::EscalationAbandon)
        ));
        let rows = audit_rows(&store, ep);
        assert_eq!(rows.len(), 1);
        let act = act_value(&rows[0]);
        assert_eq!(act["verb"], "split");
        assert_eq!(act["outcome"], "executed");
        assert_eq!(rows[0].event_dedup, format!("foreman:split:{task}:{ep}"));
    }

    #[test]
    fn cancel_executes_with_the_pinned_closeout_body() {
        let db = TempDb::new("cancel-exec");
        let store = db.open();
        let task = seed_parked(&store, "parked work");
        let ep = seed_verdict_episode(&store, task, verdict(ForemanVerb::Cancel, true));
        let mut buf: Vec<u8> = Vec::new();
        let now = Utc::now();
        let report = run_act_stage(&store, None, &now, &mut buf).expect("stage");
        assert_eq!(report.executed, 1);
        assert_eq!(report.cancels, 1);
        // CancelRequested → Cancelled (the store funnel applies it).
        assert_eq!(
            store.project(task).expect("project").state,
            TaskState::Cancelled
        );
        assert!(matches!(
            find_foreman_event(&store, task, &format!("foreman:cancel:{task}:{ep}")),
            Some(TaskEvent::CancelRequested)
        ));
        // The close-out: kind, task, pinned body shape.
        let notes = store.pending_notifications(10).expect("notes");
        let closeout = notes
            .iter()
            .find(|n| n.kind == NOTIFY_FOREMAN_CLOSEOUT)
            .expect("close-out note");
        assert_eq!(closeout.task_id, task);
        assert_eq!(closeout.repo, "factory");
        let v = verdict(ForemanVerb::Cancel, true);
        assert!(
            closeout.body.starts_with(&format!(
                "Close-out — episode git-provisioning, task {task}\n\n"
            )),
            "{}",
            closeout.body
        );
        assert!(
            closeout.body.contains(&crate::watcher::trunc_chars(
                &v.root_cause,
                CLOSEOUT_CAUSE_CHARS
            )),
            "{}",
            closeout.body
        );
        assert!(
            closeout.body.contains("the narrowed follow-up detail"),
            "{}",
            closeout.body
        );
        // The audit row.
        let rows = audit_rows(&store, ep);
        assert_eq!(rows.len(), 1);
        let act = act_value(&rows[0]);
        assert_eq!(act["verb"], "cancel");
        assert_eq!(act["outcome"], "executed");
        assert_eq!(rows[0].event_dedup, format!("foreman:cancel:{task}:{ep}"));
    }

    #[test]
    fn heal_executes_with_the_restarted_count_in_the_audit() {
        let db = TempDb::new("heal-exec");
        let store = db.open();
        let task = seed_parked(&store, "parked work");
        let ep = seed_verdict_episode(&store, task, verdict(ForemanVerb::HealEnv, true));
        let healer = FakeHealer::new(2);
        let mut buf: Vec<u8> = Vec::new();
        let now = Utc::now();
        let report = run_act_stage(&store, Some(&healer), &now, &mut buf).expect("stage");
        assert_eq!(report.executed, 1);
        assert_eq!(report.heals, 1);
        assert_eq!(healer.calls.load(Ordering::Relaxed), 1);
        assert_eq!(healer.last_task.load(Ordering::Relaxed), task);
        // No task event: infra healing appends nothing to the task log.
        assert_eq!(
            store.project(task).expect("project").state,
            TaskState::Escalated
        );
        let rows = audit_rows(&store, ep);
        assert_eq!(rows.len(), 1);
        let act = act_value(&rows[0]);
        assert_eq!(act["verb"], "heal_env");
        assert_eq!(act["outcome"], "executed");
        assert_eq!(act["restarted"], 2);
        assert_eq!(rows[0].event_dedup, "", "no event appended");
        let text = String::from_utf8(buf).expect("utf8");
        assert!(text.contains("restarted 2 container(s)"), "{text}");
    }

    #[test]
    fn heal_failure_isolates_the_episode_and_retries_next_tick() {
        let db = TempDb::new("heal-fail");
        let store = db.open();
        let task = seed_parked(&store, "parked work");
        let ep = seed_verdict_episode(&store, task, verdict(ForemanVerb::HealEnv, true));
        let failing = FakeHealer::failing();
        let mut buf: Vec<u8> = Vec::new();
        let now = Utc::now();
        let report = run_act_stage(&store, Some(&failing), &now, &mut buf).expect("stage");
        assert_eq!(report.episodes, 1);
        assert_eq!(report.executed, 0);
        assert_eq!(report.deferred, 0);
        // Isolation: the voice line, no audit row (the marker is the
        // audit trail — none written, the episode retries).
        let text = String::from_utf8(buf).expect("utf8");
        assert!(text.contains("failed: heal: fake docker failure"), "{text}");
        assert!(audit_rows(&store, ep).is_empty());
        // The retry: a working healer executes on the next pass.
        let healer = FakeHealer::new(1);
        let mut buf2: Vec<u8> = Vec::new();
        let report2 = run_act_stage(&store, Some(&healer), &now, &mut buf2).expect("stage 2");
        assert_eq!(report2.executed, 1);
        assert_eq!(report2.heals, 1);
        assert_eq!(healer.calls.load(Ordering::Relaxed), 1);
    }

    // ---- Precondition deferrals (audit row with the reason, no event) ----

    #[test]
    fn autonomous_ok_false_defers_every_option() {
        let db = TempDb::new("defer-autonomous");
        let store = db.open();
        let task = seed_parked(&store, "parked work");
        let v = verdict_with_options(
            vec![
                option(ForemanVerb::Resume, "d"),
                option(ForemanVerb::Cancel, "d"),
            ],
            false,
        );
        let ep = seed_verdict_episode(&store, task, v);
        let mut buf: Vec<u8> = Vec::new();
        let now = Utc::now();
        let report = run_act_stage(&store, None, &now, &mut buf).expect("stage");
        assert_eq!(report.executed, 0);
        assert_eq!(report.deferred, 2, "every option defers");
        // No event: the task is untouched.
        assert_eq!(
            store.project(task).expect("project").state,
            TaskState::Escalated
        );
        let rows = audit_rows(&store, ep);
        assert_eq!(rows.len(), 2);
        for row in &rows {
            let act = act_value(row);
            assert_eq!(act["outcome"], "deferred");
            assert_eq!(act["reason"], DEFER_NOT_AUTONOMOUS);
            assert_eq!(row.event_dedup, "");
        }
        let foreman_events = store
            .replay(task)
            .expect("replay")
            .iter()
            .filter(|rec| rec.dedup_key.starts_with("foreman:"))
            .count();
        assert_eq!(foreman_events, 0, "no foreman event on a deferred pass");
    }

    #[test]
    fn resume_defers_on_a_non_escalated_task() {
        let db = TempDb::new("defer-not-parked");
        let store = db.open();
        // A MOVING task (Planning), not parked.
        let task = seed_task(
            &store,
            "moving work",
            vec![TaskEvent::PlanningStarted {
                run_id: "p1".into(),
            }],
        );
        let ep = seed_verdict_episode(&store, task, verdict(ForemanVerb::Resume, true));
        let mut buf: Vec<u8> = Vec::new();
        let now = Utc::now();
        let report = run_act_stage(&store, None, &now, &mut buf).expect("stage");
        assert_eq!(report.executed, 0);
        assert_eq!(report.deferred, 1);
        let rows = audit_rows(&store, ep);
        assert_eq!(rows.len(), 1);
        let act = act_value(&rows[0]);
        assert_eq!(act["outcome"], "deferred");
        assert_eq!(
            act["reason"],
            "task not parked: state Planning — resume requires Escalated"
        );
        assert_eq!(
            store.project(task).expect("project").state,
            TaskState::Planning
        );
    }

    #[test]
    fn resume_defers_without_an_origin_state() {
        // The Escalated-without-origin shape is tamper-only (every
        // funnel transition into Escalated records the origin), so the
        // precondition is pinned at the pure gate: a hand-built
        // projection, not a seeded task.
        let db = TempDb::new("defer-no-origin");
        let store = db.open();
        let mut task = Task::new();
        task.state = TaskState::Escalated;
        task.pre_escalation = None;
        let gate = option_gate(&store, None, &task, 4242, &option(ForemanVerb::Resume, "d"))
            .expect("gate");
        assert_eq!(gate.as_deref(), Some(DEFER_NO_ORIGIN));
        // With an origin recorded, the same gate passes (the cap is 0).
        task.pre_escalation = Some(TaskState::Approved);
        assert_eq!(
            option_gate(&store, None, &task, 4242, &option(ForemanVerb::Resume, "d"))
                .expect("gate"),
            None
        );
    }

    #[test]
    fn resume_defers_on_a_security_finding_reason() {
        let db = TempDb::new("defer-security-reason");
        let store = db.open();
        let task = seed_parked(&store, "parked work");
        store
            .write_escalation(task, SECURITY_REASON, "a finding the merge gate must ack")
            .expect("escalation row");
        let ep = seed_verdict_episode(&store, task, verdict(ForemanVerb::Resume, true));
        let mut buf: Vec<u8> = Vec::new();
        let now = Utc::now();
        let report = run_act_stage(&store, None, &now, &mut buf).expect("stage");
        assert_eq!(report.executed, 0);
        assert_eq!(report.deferred, 1);
        let rows = audit_rows(&store, ep);
        assert_eq!(rows.len(), 1);
        let act = act_value(&rows[0]);
        assert_eq!(
            act["reason"],
            "security gate: escalation reason security_finding"
        );
        assert_eq!(
            store.project(task).expect("project").state,
            TaskState::Escalated
        );
    }

    #[test]
    fn acts_defer_on_a_factory_merge_guard_reason() {
        let db = TempDb::new("defer-merge-guard");
        let store = db.open();
        let task = seed_parked(&store, "parked work");
        store
            .write_escalation(task, MERGE_GUARD_REASON, "owner-gated merge closeout")
            .expect("escalation row");
        let v = verdict_with_options(
            vec![
                option(ForemanVerb::Resume, "d"),
                option(ForemanVerb::Cancel, "d"),
            ],
            true,
        );
        let ep = seed_verdict_episode(&store, task, v);
        let mut buf: Vec<u8> = Vec::new();
        let now = Utc::now();
        let report = run_act_stage(&store, None, &now, &mut buf).expect("stage");
        assert_eq!(report.executed, 0);
        assert_eq!(report.deferred, 2, "every option defers");
        let rows = audit_rows(&store, ep);
        assert_eq!(rows.len(), 2);
        for row in &rows {
            let act = act_value(row);
            assert_eq!(act["outcome"], "deferred");
            assert_eq!(
                act["reason"],
                "factory merge guard: owner-gated merge closeout — human act only"
            );
            assert_eq!(row.event_dedup, "");
        }
        assert!(!store
            .replay(task)
            .expect("replay")
            .iter()
            .any(|r| r.dedup_key.starts_with("foreman:")));
    }

    #[test]
    fn resume_defers_on_a_pending_security_escalation() {
        let db = TempDb::new("defer-security-pending");
        let store = db.open();
        let task = seed_parked(&store, "parked work");
        assert!(store
            .raise_security_escalation(task, "sha1", "secret_pattern", None)
            .expect("raise"));
        let ep = seed_verdict_episode(&store, task, verdict(ForemanVerb::Resume, true));
        let mut buf: Vec<u8> = Vec::new();
        let now = Utc::now();
        let report = run_act_stage(&store, None, &now, &mut buf).expect("stage");
        assert_eq!(report.executed, 0);
        assert_eq!(report.deferred, 1);
        let rows = audit_rows(&store, ep);
        assert_eq!(rows.len(), 1);
        assert_eq!(
            act_value(&rows[0])["reason"],
            "security gate: 1 pending security escalation(s)"
        );
        assert_eq!(
            store.project(task).expect("project").state,
            TaskState::Escalated
        );
    }

    #[test]
    fn resume_defers_at_the_two_resume_cap() {
        let db = TempDb::new("defer-resume-cap");
        let store = db.open();
        let task = seed_parked(&store, "parked work");
        // Two PRIOR resumes in the engine's JSON form (its own audit
        // shape) — the cap must count them.
        for i in 0..RESUME_CAP_PER_TASK {
            store
                .foreman_record_act(
                    None,
                    task,
                    &act_json(ForemanVerb::Resume, "executed", "", "prior", None),
                    "prior verdict",
                    &format!("foreman:resume:{task}:prior{i}"),
                )
                .expect("prior act");
        }
        let ep = seed_verdict_episode(&store, task, verdict(ForemanVerb::Resume, true));
        let mut buf: Vec<u8> = Vec::new();
        let now = Utc::now();
        let report = run_act_stage(&store, None, &now, &mut buf).expect("stage");
        assert_eq!(report.executed, 0);
        assert_eq!(report.deferred, 1);
        let rows = audit_rows(&store, ep);
        assert_eq!(rows.len(), 1);
        assert_eq!(
            act_value(&rows[0])["reason"],
            "resume cap reached: 2 prior foreman resume(s) (cap 2)"
        );
        assert_eq!(
            store.project(task).expect("project").state,
            TaskState::Escalated
        );
    }

    #[test]
    fn resume_cap_counts_the_bare_verb_form_too() {
        // The pinned exact-match accessor's form (human/CLI-seeded
        // rows) counts alongside the engine's JSON rows.
        let db = TempDb::new("defer-resume-cap-bare");
        let store = db.open();
        let task = seed_parked(&store, "parked work");
        for _ in 0..RESUME_CAP_PER_TASK {
            store
                .foreman_record_act(None, task, "resume", "prior", "")
                .expect("prior bare act");
        }
        let _ep = seed_verdict_episode(&store, task, verdict(ForemanVerb::Resume, true));
        let mut buf: Vec<u8> = Vec::new();
        let now = Utc::now();
        let report = run_act_stage(&store, None, &now, &mut buf).expect("stage");
        assert_eq!(report.executed, 0);
        assert_eq!(report.deferred, 1);
    }

    #[test]
    fn split_defers_at_the_one_split_cap() {
        let db = TempDb::new("defer-split-cap");
        let store = db.open();
        let task = seed_parked(&store, "parked work");
        store
            .foreman_record_act(
                None,
                task,
                &act_json(ForemanVerb::Split, "executed", "", "prior", None),
                "prior verdict",
                "",
            )
            .expect("prior split");
        let ep = seed_verdict_episode(&store, task, verdict(ForemanVerb::Split, true));
        let mut buf: Vec<u8> = Vec::new();
        let now = Utc::now();
        let report = run_act_stage(&store, None, &now, &mut buf).expect("stage");
        assert_eq!(report.executed, 0);
        assert_eq!(report.deferred, 1);
        let rows = audit_rows(&store, ep);
        assert_eq!(rows.len(), 1);
        assert_eq!(
            act_value(&rows[0])["reason"],
            "split cap reached: 1 prior foreman split(s) (cap 1)"
        );
        // The original is untouched (no abandon).
        assert_eq!(
            store.project(task).expect("project").state,
            TaskState::Escalated
        );
    }

    #[test]
    fn split_and_cancel_defer_on_empty_detail() {
        let db = TempDb::new("defer-empty-detail");
        let store = db.open();
        let task = seed_parked(&store, "parked work");
        let empty = ForemanOption {
            detail: "   ".to_string(),
            ..option(ForemanVerb::Split, "")
        };
        let v = verdict_with_options(vec![empty], true);
        let ep = seed_verdict_episode(&store, task, v);
        let mut buf: Vec<u8> = Vec::new();
        let now = Utc::now();
        let report = run_act_stage(&store, None, &now, &mut buf).expect("stage");
        assert_eq!(report.executed, 0);
        assert_eq!(report.deferred, 1);
        let rows = audit_rows(&store, ep);
        assert_eq!(rows.len(), 1);
        assert_eq!(act_value(&rows[0])["reason"], DEFER_SPLIT_NO_DETAIL);

        // The cancel shape: same check, close-out reason.
        let task2 = seed_parked(&store, "another parked work");
        let empty_cancel = ForemanOption {
            detail: String::new(),
            ..option(ForemanVerb::Cancel, "")
        };
        let v2 = ForemanVerdict {
            cluster_key: "hopeless-cluster".to_string(),
            ..verdict_with_options(vec![empty_cancel], true)
        };
        let ep2 = seed_verdict_episode(&store, task2, v2);
        let mut buf2: Vec<u8> = Vec::new();
        let report2 = run_act_stage(&store, None, &now, &mut buf2).expect("stage 2");
        assert_eq!(report2.executed, 0);
        assert_eq!(report2.deferred, 1);
        let rows2 = audit_rows(&store, ep2);
        assert_eq!(rows2.len(), 1);
        assert_eq!(act_value(&rows2[0])["reason"], DEFER_CANCEL_NO_DETAIL);
    }

    #[test]
    fn cancel_defers_on_a_terminal_task() {
        let db = TempDb::new("defer-cancel-terminal");
        let store = db.open();
        // Parked → abandoned → Rejected (terminal).
        let task = seed_parked(&store, "parked work");
        assert!(store
            .record(
                task,
                &TaskEvent::EscalationAbandon,
                &format!("seed-abandon-{task}")
            )
            .expect("record"));
        assert_eq!(
            store.project(task).expect("project").state,
            TaskState::Rejected
        );
        let ep = seed_verdict_episode(&store, task, verdict(ForemanVerb::Cancel, true));
        let mut buf: Vec<u8> = Vec::new();
        let now = Utc::now();
        let report = run_act_stage(&store, None, &now, &mut buf).expect("stage");
        assert_eq!(report.executed, 0);
        assert_eq!(report.deferred, 1);
        let rows = audit_rows(&store, ep);
        assert_eq!(rows.len(), 1);
        assert_eq!(
            act_value(&rows[0])["reason"],
            "task already terminal (Rejected) — cancel is terminal-by-nature"
        );
    }

    #[test]
    fn heal_defers_without_a_healer() {
        let db = TempDb::new("defer-no-healer");
        let store = db.open();
        let task = seed_parked(&store, "parked work");
        let ep = seed_verdict_episode(&store, task, verdict(ForemanVerb::HealEnv, true));
        let mut buf: Vec<u8> = Vec::new();
        let now = Utc::now();
        let report = run_act_stage(&store, None, &now, &mut buf).expect("stage");
        assert_eq!(report.executed, 0);
        assert_eq!(report.deferred, 1);
        let rows = audit_rows(&store, ep);
        assert_eq!(rows.len(), 1);
        assert_eq!(act_value(&rows[0])["reason"], DEFER_NO_HEALER);
    }

    #[test]
    fn open_pr_and_human_always_defer() {
        let db = TempDb::new("defer-human-verbs");
        let store = db.open();
        let task = seed_parked(&store, "parked work");
        let v = verdict_with_options(
            vec![
                option(ForemanVerb::OpenPr, "d"),
                option(ForemanVerb::Human, "d"),
            ],
            true,
        );
        let ep = seed_verdict_episode(&store, task, v);
        let mut buf: Vec<u8> = Vec::new();
        let now = Utc::now();
        let report = run_act_stage(&store, None, &now, &mut buf).expect("stage");
        assert_eq!(report.executed, 0);
        assert_eq!(report.deferred, 2);
        let rows = audit_rows(&store, ep);
        assert_eq!(rows.len(), 2);
        let verbs: Vec<String> = rows
            .iter()
            .map(|r| act_value(r)["verb"].as_str().expect("verb").to_string())
            .collect();
        assert_eq!(verbs, vec!["open_pr".to_string(), "human".to_string()]);
        for row in &rows {
            let act = act_value(row);
            assert_eq!(act["outcome"], "deferred");
            assert!(!act["reason"].as_str().expect("reason").is_empty());
        }
        assert_eq!(
            store.project(task).expect("project").state,
            TaskState::Escalated
        );
    }

    #[test]
    fn takeover_tasks_never_act() {
        let db = TempDb::new("defer-takeover");
        let store = db.open();
        // Planning → HumanTakeover (the legal source state).
        let task = seed_task(
            &store,
            "taken over work",
            vec![
                TaskEvent::PlanningStarted {
                    run_id: "p1".into(),
                },
                TaskEvent::HumanTakeover,
            ],
        );
        assert_eq!(
            store.project(task).expect("project").state,
            TaskState::HumanTakeover
        );
        // A cancel verdict would be legal from a non-terminal state —
        // the takeover gate must still refuse it.
        let ep = seed_verdict_episode(&store, task, verdict(ForemanVerb::Cancel, true));
        let mut buf: Vec<u8> = Vec::new();
        let now = Utc::now();
        let report = run_act_stage(&store, None, &now, &mut buf).expect("stage");
        assert_eq!(report.executed, 0);
        assert_eq!(report.deferred, 1);
        let rows = audit_rows(&store, ep);
        assert_eq!(rows.len(), 1);
        assert_eq!(act_value(&rows[0])["reason"], DEFER_TAKEOVER);
        assert_eq!(
            store.project(task).expect("project").state,
            TaskState::HumanTakeover
        );
    }

    // ---- Verdict lookup, idempotency, pause --------------------------

    #[test]
    fn find_clean_verdict_filters_envelopes_and_keys() {
        let row = |verdict: &str| factory_store::ForemanDiagnosisRow {
            id: 1,
            episode_id: None,
            question_id: None,
            kind: "cluster".to_string(),
            verdict: verdict.to_string(),
            usage: "{}".to_string(),
            trace_path: None,
            at: "2026-12-18T00:00:00Z".to_string(),
        };
        let failed = DiagnosisRecord::failed("runner timeout").to_row_json();
        let over_cap = DiagnosisRecord::over_cap(verdict(ForemanVerb::Resume, true)).to_row_json();
        let clean = DiagnosisRecord::ok(verdict(ForemanVerb::Resume, true)).to_row_json();
        let mismatched = {
            let mut v = verdict(ForemanVerb::Resume, true);
            v.cluster_key = "other-key".to_string();
            DiagnosisRecord::ok(v).to_row_json()
        };
        // The first ok + within-cap + key-matching envelope wins; a
        // failed or over-cap or mismatched row is never an act source.
        let rows = vec![row(&failed), row(&over_cap), row(&mismatched), row(&clean)];
        let found = find_clean_verdict(&rows, "git-provisioning").expect("clean verdict");
        assert_eq!(found.cluster_key, "git-provisioning");
        assert!(find_clean_verdict(&rows, "missing-key").is_none());
        assert!(find_clean_verdict(&[row(&failed)], "git-provisioning").is_none());
        // A malformed envelope is not an act source either.
        assert!(find_clean_verdict(&[row("not json")], "git-provisioning").is_none());
    }

    #[test]
    fn stage_skips_episodes_without_a_clean_diagnosis() {
        let db = TempDb::new("skip-no-diagnosis");
        let store = db.open();
        let task = seed_parked(&store, "parked work");
        // A packeted episode with NO diagnosis row at all.
        let ep = store
            .foreman_open_episode("orphan-key", "final", &[task])
            .expect("episode");
        store
            .foreman_update_episode_status(ep, "packeted")
            .expect("packet");
        let mut buf: Vec<u8> = Vec::new();
        let now = Utc::now();
        let report = run_act_stage(&store, None, &now, &mut buf).expect("stage");
        assert_eq!(report.episodes, 1);
        assert_eq!(report.executed, 0);
        assert_eq!(report.deferred, 0);
        let text = String::from_utf8(buf).expect("utf8");
        assert!(
            text.contains("no ok diagnosis for the cluster key; skipped"),
            "{text}"
        );
        assert!(audit_rows(&store, ep).is_empty(), "a skip writes no audit");

        // The key-mismatch shape: the LIKE prefilter matches the row
        // (the root cause mentions the key), but the verdict's
        // cluster_key is a DIFFERENT key → skip, never act.
        let task2 = seed_parked(&store, "another parked work");
        let mut mismatched = verdict(ForemanVerb::Resume, true);
        mismatched.root_cause = "the git-provisioning blocker, finalized elsewhere".to_string();
        mismatched.cluster_key = "some-other-key".to_string();
        let prov = store
            .foreman_open_episode("obs:mismatch", "candidate", &[task2])
            .expect("prov");
        store
            .foreman_record_diagnosis(
                Some(prov),
                None,
                "cluster",
                &DiagnosisRecord::ok(mismatched).to_row_json(),
                &crate::verdict::usage_row_json(&usage(5)),
                None,
            )
            .expect("diagnosis");
        let ep2 = store
            .foreman_open_episode("git-provisioning", "final2", &[task2])
            .expect("episode 2");
        store
            .foreman_update_episode_status(ep2, "packeted")
            .expect("packet 2");
        let mut buf2: Vec<u8> = Vec::new();
        let report2 = run_act_stage(&store, None, &now, &mut buf2).expect("stage 2");
        assert_eq!(report2.episodes, 2);
        assert_eq!(report2.executed, 0);
        let text2 = String::from_utf8(buf2).expect("utf8");
        assert_eq!(
            text2
                .lines()
                .filter(|l| l.contains("no ok diagnosis for the cluster key"))
                .count(),
            2,
            "one voice line per skipped episode: {text2}"
        );
        assert_eq!(
            store.project(task2).expect("project").state,
            TaskState::Escalated
        );
    }

    #[test]
    fn stage_is_replay_idempotent_per_episode() {
        let db = TempDb::new("idempotent");
        let store = db.open();
        let task = seed_parked(&store, "parked work");
        let ep = seed_verdict_episode(&store, task, verdict(ForemanVerb::Resume, true));
        let now = Utc::now();
        let mut buf: Vec<u8> = Vec::new();
        let first = run_act_stage(&store, None, &now, &mut buf).expect("stage 1");
        assert_eq!(first.executed, 1);
        // The second pass: the episode is still packeted, but the audit
        // marker skips it — no second event, no second audit row.
        let mut buf2: Vec<u8> = Vec::new();
        let second = run_act_stage(&store, None, &now, &mut buf2).expect("stage 2");
        assert_eq!(second.episodes, 1);
        assert_eq!(second.executed, 0);
        assert_eq!(second.deferred, 0);
        assert_eq!(audit_rows(&store, ep).len(), 1);
        let events = store
            .replay(task)
            .expect("replay")
            .into_iter()
            .filter(|rec| rec.dedup_key.starts_with("foreman:"))
            .count();
        assert_eq!(events, 1, "exactly one foreman event");
    }

    #[test]
    fn paused_stage_defers_everything_with_one_voice_line() {
        let db = TempDb::new("paused");
        let store = db.open();
        let task = seed_parked(&store, "parked work");
        let ep = seed_verdict_episode(&store, task, verdict(ForemanVerb::Resume, true));
        crate::watcher::set_pause(&store, true).expect("pause");
        let mut buf: Vec<u8> = Vec::new();
        let now = Utc::now();
        let report = run_act_stage(&store, None, &now, &mut buf).expect("stage");
        assert_eq!(report.episodes, 0, "the stage skips entirely");
        assert_eq!(report.executed, 0);
        assert_eq!(report.deferred, 0);
        let text = String::from_utf8(buf).expect("utf8");
        assert_eq!(
            text.lines()
                .filter(|l| l.contains("foreman: paused — acts deferred"))
                .count(),
            1,
            "{text}"
        );
        assert!(audit_rows(&store, ep).is_empty());
        assert_eq!(
            store.project(task).expect("project").state,
            TaskState::Escalated
        );
        // Resume: the acts run again.
        crate::watcher::set_pause(&store, false).expect("resume");
        let mut buf2: Vec<u8> = Vec::new();
        let report2 = run_act_stage(&store, None, &now, &mut buf2).expect("stage 2");
        assert_eq!(report2.executed, 1);
    }

    // ---- Stage counting + the exact-id guard --------------------------

    #[test]
    fn stage_report_counts_mix_across_episodes() {
        let db = TempDb::new("report-mix");
        let store = db.open();
        // Episode 1: an executed resume.
        let task = seed_parked(&store, "parked work");
        seed_verdict_episode(&store, task, verdict(ForemanVerb::Resume, true));
        // Episode 2: a deferred cancel (terminal task).
        let task2 = seed_parked(&store, "parked work 2");
        assert!(store
            .record(
                task2,
                &TaskEvent::EscalationAbandon,
                &format!("seed-abandon-{task2}")
            )
            .expect("record"));
        let mut v = verdict(ForemanVerb::Cancel, true);
        v.cluster_key = "hopeless-cluster".to_string();
        seed_verdict_episode(&store, task2, v);
        let mut buf: Vec<u8> = Vec::new();
        let now = Utc::now();
        let report = run_act_stage(&store, None, &now, &mut buf).expect("stage");
        assert_eq!(report.episodes, 2);
        assert_eq!(report.executed, 1);
        assert_eq!(report.deferred, 1);
        assert_eq!(report.resumes, 1);
        assert_eq!(report.cancels, 0);
    }

    #[test]
    fn exact_id_guard_separates_task_ids() {
        // The 6-vs-65 collision the guard exists for.
        assert!(exact_task_name("factory-task6-implementer-2", 6));
        assert!(exact_task_name("factory-task65-implementer-2", 65));
        assert!(!exact_task_name("factory-task65-implementer-2", 6));
        assert!(!exact_task_name("factory-task6-implementer-2", 65));
        // The remainder must be non-empty and non-digit-first.
        assert!(!exact_task_name("factory-task6-", 6));
        assert!(!exact_task_name("factory-task6-5x-run", 6));
        assert!(!exact_task_name("factory-task6x-implementer", 6));
        assert!(!exact_task_name("factory-task65-", 65));
    }

    // ---- Tick integration ----------------------------------------------

    #[test]
    fn tick_runs_the_act_stage_after_qa() {
        let db = TempDb::new("tick-acts");
        let store = db.open();
        let task = seed_parked(&store, "parked work");
        seed_verdict_episode(&store, task, verdict(ForemanVerb::Resume, true));
        // No diagnosis runner, no healer: the P1 stage degrades
        // (observe-and-report), the act stage still acts on the
        // packeted episode (resume needs neither).
        let mut buf: Vec<u8> = Vec::new();
        let report =
            crate::watcher::tick_once(&store, None, None, None, None, &mut buf).expect("tick");
        assert_eq!(report.acts_executed, 1);
        assert_eq!(report.acts_deferred, 0);
        assert_eq!(
            store.project(task).expect("project").state,
            TaskState::Approved
        );
        let text = String::from_utf8(buf).expect("utf8");
        assert!(text.contains("acts: 1 executed, 0 deferred"), "{text}");
        assert!(text.contains(&format!("resumed task {task}")), "{text}");
    }
}
