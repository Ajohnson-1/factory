//! Clustering + the P1 diagnosis stage (15A §3.2 steps 3-4, §6, §10):
//! observations → candidate episodes → one diagnosis per candidate per
//! tick → recorded diagnosis → one cluster packet per episode, all under
//! the daily budget caps and the 48 h re-escalation rule.
//!
//! ## Clustering decision (documented)
//!
//! A candidate is the set of observations sharing one SIGNATURE (e.g. all
//! `escalated:results_gate` parks, all `stalled-8h`) — the diagnosis then
//! separates true root causes inside a candidate (the verdict's
//! `cluster_key` FINALIZES the cluster name). The candidate's episode
//! opens under a PROVISIONAL key `obs:<signature>`; on a verdict,
//! finalization opens (or reuses) the episode under the verdict
//! `cluster_key` carrying the merged task set.
//!
//! ## Merge decision (documented)
//!
//! The store has NO task_ids-update accessor (and factory-store is out of
//! this lane), so merging into an EXISTING verdict-key episode is not
//! possible. Within the lane: when the verdict key is free, the final
//! episode is opened carrying the merged set (provisional ∪ candidate —
//! [`foreman_open_episode`] is idempotent per key); when the key is
//! TAKEN, the stored set stays (the store's idempotency contract:
//! re-opening never resets) and the packet lists the candidate's tasks
//! merged with the stored set at render time — the packet, not the row,
//! is what a human reads.
//!
//! ## Packet-cap counter source (documented)
//!
//! The store has no notification-count accessor, so "packets today" is
//! derived from the foreman's OWN bookkeeping: episodes in status
//! `packeted` whose `updated_at` (stamped by the transition to packeted,
//! re-stamped on every re-packet) is at or after UTC midnight —
//! [`packets_today`]. Episode rows ARE the packet lifecycle state.
//!
//! ## 48 h re-escalation (documented)
//!
//! A packeted cluster re-packets only ≥ 48 h after its last packet
//! ([`reescalation_due`], on the episode's `updated_at`). The verdict
//! signature is `(cluster_key, recommended verb)`; only the cluster_key
//! half is enforceable — the store has no diagnosis-row reader, so the
//! previous verb is unreadable. A changed cluster_key bypasses the rule
//! structurally (a different key is a different episode row, never
//! packeted before); a verb-only change under the same key within 48 h is
//! suppressed. Deviation recorded for P2/P3.

use std::collections::HashSet;
use std::io::Write;

use chrono::{DateTime, NaiveTime, TimeDelta, Utc};
use factory_core::budget::Usage;
use factory_store::{
    ForemanEpisode, ForemanObservation, Store, StoreError, NOTIFY_FOREMAN_CLUSTER,
};

use crate::diagnosis::{build_diagnosis_context, DiagnosisRunner};
use crate::packet::render_packet;
use crate::verdict::{self, DiagnosisRecord, ForemanVerdict};
use crate::watcher::{trunc_chars, ForemanError};

/// §10 daily diagnosis budget (run count, diagnosis + Q&A combined).
pub const DIAGNOSIS_RUNS_PER_DAY: u64 = 20;
/// §10 daily cluster-packet cap (spam brake; overflow waits a tick).
pub const CLUSTER_PACKETS_PER_DAY: u64 = 10;
/// §10/§5.4 re-escalation gap per cluster, unless the verdict signature
/// changed materially.
pub const RE_ESCALATION_HOURS: i64 = 48;
/// §10 hard per-run token cap: a run over it is recorded, marked
/// over-cap, and never packeted from.
pub const TOKEN_CAP_PER_RUN: u64 = 2_000_000;
/// The `foreman_diagnoses.kind` of a cluster diagnosis (P2's Q&A runs
/// carry their own kind).
pub const DIAGNOSIS_KIND_CLUSTER: &str = "cluster";
/// The observation window: observations are never pruned and the foreman
/// re-derives statelessly (§9), so clustering reads ALL of them; episode
/// statuses bound the work, not the window.
pub const OBSERVATION_WINDOW_ALL: &str = "1970-01-01T00:00:00Z";

/// Episode lifecycle statuses (the plan's open → diagnosed → packeted,
/// plus the over-cap terminal a §10 over-cap run parks the candidate in).
pub const EPISODE_OPEN: &str = "open";
pub const EPISODE_DIAGNOSED: &str = "diagnosed";
pub const EPISODE_PACKETED: &str = "packeted";
pub const EPISODE_OVER_CAP: &str = "over_cap";

/// One observation group: the tasks sharing a failure signature, the
/// newest detail, and the group size. The candidate's unit of work.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub signature: String,
    /// Sorted, deduped task ids (observations without a task id are
    /// dropped — the foreman's triggers never emit them).
    pub task_ids: Vec<u64>,
    /// The newest observation's detail in the group.
    pub newest_detail: String,
    pub observation_count: usize,
}

/// The provisional episode key for a signature (the verdict's
/// `cluster_key` finalizes it).
pub fn provisional_key(signature: &str) -> String {
    format!("obs:{signature}")
}

/// The episode title for a candidate's provisional episode.
pub fn candidate_title(cand: &Candidate) -> String {
    format!(
        "{} — {} task(s) observed",
        cand.signature,
        cand.task_ids.len()
    )
}

/// Group observations by signature into candidates, sorted by signature
/// (deterministic across ticks). The store returns observations
/// oldest-first; the newest detail is the group's last row.
pub fn cluster_observations(observations: &[ForemanObservation]) -> Vec<Candidate> {
    let mut sigs: Vec<&str> = observations.iter().map(|o| o.signature.as_str()).collect();
    sigs.sort_unstable();
    sigs.dedup();
    let mut out = Vec::new();
    for sig in sigs {
        let mut group: Vec<&ForemanObservation> =
            observations.iter().filter(|o| o.signature == sig).collect();
        // Oldest-first regardless of the caller's order (`at` is rfc3339:
        // lexicographic order IS chronological order).
        group.sort_by_cached_key(|o| (o.at.clone(), o.id));
        let mut task_ids: Vec<u64> = group.iter().filter_map(|o| o.task_id).collect();
        task_ids.sort_unstable();
        task_ids.dedup();
        let newest = group.last().expect("group is non-empty");
        out.push(Candidate {
            signature: sig.to_string(),
            task_ids,
            newest_detail: newest.detail.clone(),
            observation_count: group.len(),
        });
    }
    out
}

/// UTC midnight of `now` — the daily-cap window boundary (§10: "daily
/// reset by date", the same boundary `status` reports against).
pub fn utc_midnight(now: DateTime<Utc>) -> DateTime<Utc> {
    now.date_naive().and_time(NaiveTime::MIN).and_utc()
}

/// Packets enqueued today — the derived counter (module docs): episodes
/// in status `packeted` stamped at or after UTC midnight. An unparseable
/// stamp is not counted (the store always writes rfc3339; tamper-only).
pub fn packets_today(store: &Store, now: DateTime<Utc>) -> Result<u64, StoreError> {
    let midnight = utc_midnight(now);
    let eps = store.foreman_episodes_by_status(EPISODE_PACKETED)?;
    Ok(eps
        .iter()
        .filter(|ep| {
            DateTime::parse_from_rfc3339(&ep.updated_at)
                .map(|at| at.with_timezone(&Utc) >= midnight)
                .unwrap_or(false)
        })
        .count() as u64)
}

/// The tick's budget state: diagnoses recorded today + packets today,
/// read once per tick and carried through the candidate loop (a tick's
/// own recordings count against the same caps).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TickBudget {
    pub runs_today: u64,
    pub packets_today: u64,
}

impl TickBudget {
    pub fn from_store(store: &Store, now: DateTime<Utc>) -> Result<Self, StoreError> {
        let midnight = utc_midnight(now);
        Ok(Self {
            runs_today: store.foreman_diagnosis_count_since(&midnight.to_rfc3339())?,
            packets_today: packets_today(store, now)?,
        })
    }
    pub fn runs_exhausted(&self) -> bool {
        self.runs_today >= DIAGNOSIS_RUNS_PER_DAY
    }
    pub fn packets_exhausted(&self) -> bool {
        self.packets_today >= CLUSTER_PACKETS_PER_DAY
    }
}

/// The 48 h re-escalation rule (§5.4/§10): a packeted episode may be
/// re-escalated only when its packet is at least [`RE_ESCALATION_HOURS`]
/// old. An unparseable stamp counts as RECENT (suppress — the
/// spam-prevention side; tamper-only).
pub fn reescalation_due(ep: &ForemanEpisode, now: DateTime<Utc>) -> bool {
    match DateTime::parse_from_rfc3339(&ep.updated_at) {
        Ok(at) => {
            now.signed_duration_since(at.with_timezone(&Utc))
                >= TimeDelta::hours(RE_ESCALATION_HOURS)
        }
        Err(_) => false,
    }
}

fn ts(ep: &ForemanEpisode) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(&ep.updated_at)
        .ok()
        .map(|at| at.with_timezone(&Utc))
}

/// The cluster's previous packet identity WITHOUT a key lookup (the
/// store has no episode-by-key read): the most recent packeted episode
/// whose task set intersects the candidate's. `None` = never packeted.
pub fn latest_packeted_overlap(
    store: &Store,
    task_ids: &[u64],
) -> Result<Option<ForemanEpisode>, StoreError> {
    let mut best: Option<ForemanEpisode> = None;
    for ep in store.foreman_episodes_by_status(EPISODE_PACKETED)? {
        if !ep.task_ids.iter().any(|t| task_ids.contains(t)) {
            continue;
        }
        let better = match (&best, ts(&ep)) {
            (None, _) => true,
            (Some(b), Some(x)) => x > ts(b).unwrap_or(DateTime::UNIX_EPOCH),
            (Some(_), None) => false, // an unparseable stamp never outranks
        };
        if better {
            best = Some(ep);
        }
    }
    Ok(best)
}

/// Why a candidate was NOT dispatched this tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Deferred {
    /// The 20-runs/day cap (§10).
    RunCap,
    /// The 10-packets/day cap (§10).
    PacketCap,
    /// The 48 h re-escalation rule (§5.4): the cluster packeted within
    /// the gap with an unchanged signature.
    ReEscalation,
    /// No diagnosis runner is wired (missing `FACTORY_LLM_API_BASE`):
    /// the foreman degrades to watch-only.
    NoRunner,
    /// A terminal episode state (over-cap): never re-dispatched.
    Terminal,
}

/// One candidate's tick outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CandidateOutcome {
    pub signature: String,
    /// A diagnosis was recorded (success OR over-cap — both `ok`).
    pub diagnosed: bool,
    /// A FAILED diagnosis was recorded (run or parse failure: error
    /// envelope, zero usage, budget-counted).
    pub failed: bool,
    /// A cluster packet was enqueued + the episode marked packeted.
    pub packeted: bool,
    /// The recorded diagnosis exceeded the per-run token cap: recorded,
    /// marked, never packeted from.
    pub over_cap: bool,
    pub deferred: Option<Deferred>,
}

/// The stage's tick tally.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StageReport {
    pub candidates: usize,
    pub diagnosed: usize,
    pub failed: usize,
    pub packets: usize,
    pub deferred: usize,
    /// Deferrals caused by a cap (or a missing runner) — the
    /// observe-and-report degradation, announced with ONE voice line per
    /// tick (15A §10).
    pub cap_deferred: usize,
    /// Candidates whose store/context handling errored (isolated, never
    /// fatal to the tick — the worker's per-task isolation discipline).
    pub errors: usize,
}

impl StageReport {
    pub fn degraded(&self) -> bool {
        self.cap_deferred > 0
    }
}

/// The P1 diagnosis stage (15A §3.2 steps 3-4): cluster all observations,
/// then for each candidate within budget: dispatch one diagnosis
/// (swappable runner), record it, finalize + packet. One diagnosis per
/// candidate per tick (a long run blocks the tick — accepted; the
/// heartbeat thread covers liveness, 15A §9). Errors in one candidate
/// never kill the tick (log + continue).
pub fn run_diagnosis_stage(
    store: &Store,
    runner: Option<&dyn DiagnosisRunner>,
    now: DateTime<Utc>,
    out: &mut impl Write,
) -> Result<StageReport, ForemanError> {
    let mut budget = TickBudget::from_store(store, now)?;
    let observations = store.foreman_observations_since(OBSERVATION_WINDOW_ALL)?;
    let candidates = cluster_observations(&observations);
    let mut report = StageReport {
        candidates: candidates.len(),
        ..Default::default()
    };
    for cand in &candidates {
        match process_candidate(store, runner, cand, &observations, &mut budget, now) {
            Ok(o) => {
                if o.diagnosed {
                    report.diagnosed += 1;
                }
                if o.failed {
                    report.failed += 1;
                }
                if o.packeted {
                    report.packets += 1;
                }
                if let Some(d) = o.deferred {
                    report.deferred += 1;
                    if matches!(
                        d,
                        Deferred::RunCap | Deferred::PacketCap | Deferred::NoRunner
                    ) {
                        report.cap_deferred += 1;
                    }
                }
            }
            Err(e) => {
                report.errors += 1;
                writeln!(
                    out,
                    "foreman diagnosis: candidate {} failed: {e}",
                    cand.signature
                )?;
            }
        }
    }
    if report.degraded() {
        writeln!(
            out,
            "foreman budget: observe-and-report — {} candidate(s) deferred (daily cap or no diagnosis runner)",
            report.cap_deferred
        )?;
    }
    let _ = out.flush();
    Ok(report)
}

/// One candidate's full lifecycle pass: dispatch gate → diagnosis →
/// record → finalize → packet gate → packet. See the module docs for the
/// clustering/merge/48 h decisions.
pub fn process_candidate(
    store: &Store,
    runner: Option<&dyn DiagnosisRunner>,
    cand: &Candidate,
    observations: &[ForemanObservation],
    budget: &mut TickBudget,
    now: DateTime<Utc>,
) -> Result<CandidateOutcome, StoreError> {
    let mut outcome = CandidateOutcome {
        signature: cand.signature.clone(),
        diagnosed: false,
        failed: false,
        packeted: false,
        over_cap: false,
        deferred: None,
    };
    let prov_key = provisional_key(&cand.signature);
    let prov_id = store.foreman_open_episode(&prov_key, &candidate_title(cand), &cand.task_ids)?;
    let Some(prov) = store.foreman_get_episode(prov_id)? else {
        // Impossible: the row was just upserted.
        return Ok(outcome);
    };

    // The cluster's previous packet identity (task-overlap join).
    let overlap = latest_packeted_overlap(store, &cand.task_ids)?;

    // Dispatch gate (§10): a first diagnosis always dispatches; a
    // diagnosed/packeted cluster re-dispatches only on the 48 h
    // re-escalation cycle — or when it was diagnosed but never packeted
    // (enqueue-error recovery). Terminal states never do.
    let dispatch = match prov.status.as_str() {
        EPISODE_OPEN => true,
        EPISODE_DIAGNOSED | EPISODE_PACKETED => match &overlap {
            None => true,
            Some(ep) => reescalation_due(ep, now),
        },
        _ => false,
    };
    if !dispatch {
        outcome.deferred = Some(if prov.status == EPISODE_OVER_CAP {
            Deferred::Terminal
        } else {
            Deferred::ReEscalation
        });
        return Ok(outcome);
    }
    if runner.is_none() {
        outcome.deferred = Some(Deferred::NoRunner);
        return Ok(outcome);
    }
    if budget.runs_exhausted() {
        outcome.deferred = Some(Deferred::RunCap);
        return Ok(outcome);
    }
    if budget.packets_exhausted() {
        outcome.deferred = Some(Deferred::PacketCap);
        return Ok(outcome);
    }

    // Context build + run: the runner never sees the store, only the
    // export. A context-build store error propagates (the stage isolates).
    let ctx = build_diagnosis_context(
        store,
        prov_id,
        &prov_key,
        &cand.signature,
        &cand.task_ids,
        observations,
    )?;
    let result = runner.expect("runner checked above").diagnose(&ctx);
    budget.runs_today += 1;

    // The diagnosis is recorded either way. The failed shape is pinned
    // (contract): error marker in the verdict JSON, usage ZEROS, counted
    // against the daily budget via the row.
    let over_cap = result
        .as_ref()
        .is_ok_and(|o| o.usage.tokens > TOKEN_CAP_PER_RUN);
    let (record_json, usage, trace_path) = match &result {
        Ok(o) => {
            let record = if over_cap {
                DiagnosisRecord::over_cap(o.verdict.clone())
            } else {
                DiagnosisRecord::ok(o.verdict.clone())
            };
            (record.to_row_json(), o.usage, o.trace_path.clone())
        }
        Err(f) => (
            DiagnosisRecord::failed(f.error.clone()).to_row_json(),
            Usage {
                tokens: 0,
                wall_clock_secs: 0,
                run_wall_clock_secs: 0,
                agent_invocations: 0,
                tool_calls: 0,
                ci_reruns: 0,
                pr_updates: 0,
                review_rounds: 0,
                dollars_cents: 0,
            },
            f.trace_path.clone(),
        ),
    };
    store.foreman_record_diagnosis(
        Some(prov_id),
        None,
        DIAGNOSIS_KIND_CLUSTER,
        &record_json,
        &verdict::usage_row_json(&usage),
        trace_path.as_deref(),
    )?;

    let run = match result {
        Err(_) => {
            // Failed diagnosis: status UNCHANGED — an "open" candidate
            // retries next tick (budget-counted, the §3.3 retry in tick
            // granularity); a re-escalation failure waits for the 48 h
            // cycle. The failure never kills the tick.
            outcome.failed = true;
            return Ok(outcome);
        }
        Ok(run) => run,
    };
    outcome.diagnosed = true;
    store.foreman_update_episode_status(prov_id, EPISODE_DIAGNOSED)?;
    if over_cap {
        // §10: recorded, marked over-cap, never packeted from, and
        // terminal for re-dispatch (a human reviews the trace).
        store.foreman_update_episode_status(prov_id, EPISODE_OVER_CAP)?;
        outcome.over_cap = true;
        return Ok(outcome);
    }

    // Finalize: the verdict's cluster_key names the episode (module docs:
    // merge workaround when the key is taken).
    let final_key = {
        let k = run.verdict.cluster_key.trim();
        if k.is_empty() {
            prov_key.clone()
        } else {
            k.to_string()
        }
    };
    let packet_id = if final_key == prov_key {
        prov_id
    } else {
        let merged = merge_task_ids(&prov.task_ids, &cand.task_ids);
        store.foreman_open_episode(&final_key, &verdict_title(&run.verdict), &merged)?
    };

    // Packet gate: an episode already packeted under the same key
    // re-packets only on the 48 h cycle; a changed cluster_key is a
    // different episode row (never packeted before) and flows.
    let packet_ep = store
        .foreman_get_episode(packet_id)?
        .ok_or_else(|| StoreError::Sql(format!("episode {packet_id} vanished")))?;
    if packet_ep.status == EPISODE_PACKETED && !reescalation_due(&packet_ep, now) {
        outcome.deferred = Some(Deferred::ReEscalation);
        return Ok(outcome);
    }

    // Assemble + enqueue (15A §6): kind foreman_cluster, task_id = the
    // candidate's first task, routing key = that task's repo (the store's
    // task-row read; the enqueue accessor resolves repo from the task
    // itself and falls back to this ctx when the row is gone).
    let tasks = merge_task_ids(&packet_ep.task_ids, &cand.task_ids);
    let body = render_packet(&packet_ep, &run.verdict, &tasks, now);
    let first_task = cand.task_ids.first().copied();
    let repo = repo_of_task(store, first_task)?;
    let notify_id =
        store.foreman_enqueue_notification(NOTIFY_FOREMAN_CLUSTER, first_task, &body, &repo)?;
    store.foreman_set_episode_packet(packet_id, &notify_id.to_string())?;
    store.foreman_update_episode_status(packet_id, EPISODE_PACKETED)?;
    budget.packets_today += 1;
    outcome.packeted = true;
    Ok(outcome)
}

/// Sorted, deduped union of two task-id sets.
pub fn merge_task_ids(a: &[u64], b: &[u64]) -> Vec<u64> {
    let seen: HashSet<u64> = a.iter().chain(b).copied().collect();
    let mut merged: Vec<u64> = seen.into_iter().collect();
    merged.sort_unstable();
    merged
}

/// The final episode's title: the verdict's cluster_key + the first
/// sentence of the root cause (the packet's "## Foreman —" line), falling
/// back to the bare key.
fn verdict_title(v: &ForemanVerdict) -> String {
    let cause = v.root_cause.trim();
    let first = cause.split(['.', '\n']).next().unwrap_or("").trim();
    let head = trunc_chars(first, 100);
    if head.is_empty() {
        v.cluster_key.clone()
    } else {
        format!("{} — {}", v.cluster_key, head)
    }
}

/// The packet's routing key: the task's `repo` from the tasks table
/// (`all_tasks` is the store accessor that exists; a missing row —
/// tamper-only — falls back to the registry default).
pub(crate) fn repo_of_task(store: &Store, task_id: Option<u64>) -> Result<String, StoreError> {
    let fallback = "factory".to_string();
    let Some(id) = task_id else {
        return Ok(fallback);
    };
    Ok(store
        .all_tasks()?
        .iter()
        .find(|r| r.id == id)
        .map(|r| r.repo.clone())
        .unwrap_or(fallback))
}

/// Test kit: the fake runner (the factory-discord FakeClient discipline —
/// a canned result behind the same trait, hermetic, no docker) shared by
/// the clustering and watcher test modules.
#[cfg(test)]
pub mod testkit {
    use super::*;
    use crate::diagnosis::{DiagnosisContext, DiagnosisFailure, DiagnosisOutcome, DiagnosisRunner};
    use crate::verdict::{ForemanConfidence, ForemanOption, ForemanVerb};
    use std::sync::atomic::{AtomicU64, Ordering};

    /// A canned-diagnosis runner: every run returns the same verdict
    /// (keyed by `verdict_key`), the same token count, or a failure for
    /// the signatures in `fail_signatures` (a failing candidate never
    /// kills a tick — tests pin that).
    pub struct FakeRunner {
        pub verdict_key: String,
        pub tokens: u64,
        pub fail_signatures: Vec<String>,
        pub calls: AtomicU64,
    }

    impl FakeRunner {
        pub fn new(verdict_key: &str) -> Self {
            Self {
                verdict_key: verdict_key.to_string(),
                tokens: 1_000,
                fail_signatures: Vec::new(),
                calls: AtomicU64::new(0),
            }
        }
        pub fn tokens(mut self, tokens: u64) -> Self {
            self.tokens = tokens;
            self
        }
        pub fn fail_on(mut self, signature: &str) -> Self {
            self.fail_signatures.push(signature.to_string());
            self
        }
        pub fn call_count(&self) -> u64 {
            self.calls.load(Ordering::Relaxed)
        }
    }

    /// The canned verdict every successful fake run returns.
    pub fn canned_verdict(cluster_key: &str) -> ForemanVerdict {
        ForemanVerdict {
            cluster_key: cluster_key.to_string(),
            root_cause: "The tasks share one environmental blocker: the runner image's git provisioning step writes to a path the container cannot reach (event #1234).".to_string(),
            confidence: ForemanConfidence::Medium,
            evidence: vec!["event #1234: commit blocked".to_string()],
            options: vec![ForemanOption {
                verb: ForemanVerb::HealEnv,
                label: "re-provision container git config".to_string(),
                detail: "repair the provisioning step in the runner image".to_string(),
                cost: "one env repair, no task spend".to_string(),
                risk: "may not cover every blocked task".to_string(),
                recommended: true,
            }],
            autonomous_ok: false,
        }
    }

    pub fn usage(tokens: u64) -> Usage {
        Usage {
            tokens,
            wall_clock_secs: 1,
            run_wall_clock_secs: 1,
            agent_invocations: 1,
            tool_calls: 0,
            ci_reruns: 0,
            pr_updates: 0,
            review_rounds: 0,
            dollars_cents: 0,
        }
    }

    impl DiagnosisRunner for FakeRunner {
        fn diagnose(&self, ctx: &DiagnosisContext) -> Result<DiagnosisOutcome, DiagnosisFailure> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            if self.fail_signatures.iter().any(|s| s == &ctx.signature) {
                return Err(DiagnosisFailure::new(format!(
                    "fake failure for {}",
                    ctx.signature
                )));
            }
            Ok(DiagnosisOutcome {
                verdict: canned_verdict(&self.verdict_key),
                usage: usage(self.tokens),
                trace_path: None,
            })
        }
    }

    /// Seed one observation row directly (the sweeps' output shape).
    pub fn seed_observation(
        store: &Store,
        trigger: &str,
        task_id: Option<u64>,
        signature: &str,
        detail: &str,
    ) -> bool {
        store
            .foreman_record_observation(trigger, task_id, signature, detail)
            .expect("observation")
    }
}

#[cfg(test)]
mod tests {
    use super::testkit::{canned_verdict, seed_observation, FakeRunner};
    use super::*;
    use factory_core::event::{EscalationReason, TaskEvent};
    use factory_core::tier::RiskTier;
    use factory_store::TaskRow;
    use std::path::PathBuf;

    /// Throwaway db (the watcher test idiom).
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
                "factory-foreman-cluster-{tag}-{}-{nanos}-{}.sqlite3",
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

    /// A task driven to Escalated (the store-test plan path).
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
            assert!(store
                .record(id, ev, &format!("seed-{id}-{i}"))
                .expect("record"));
        }
        id
    }

    fn task_row(store: &Store, id: u64) -> TaskRow {
        store
            .all_tasks()
            .expect("all tasks")
            .into_iter()
            .find(|r| r.id == id)
            .expect("row")
    }

    #[test]
    fn clustering_keeps_results_gate_and_stalled_separate() {
        let db = TempDb::new("separate");
        let store = db.open();
        let a = seed_escalated(&store, "parked one");
        let b = seed_escalated(&store, "parked two");
        let c = store
            .create_task("stalled work", "factory")
            .expect("create");
        seed_observation(
            &store,
            "parked",
            Some(a),
            "escalated:results_gate",
            "state=Escalated",
        );
        seed_observation(
            &store,
            "parked",
            Some(b),
            "escalated:results_gate",
            "state=Escalated",
        );
        seed_observation(
            &store,
            "stalled",
            Some(c),
            "stalled-8h",
            "state=Planning idle 9h",
        );
        // A re-observation of the same key refreshes, not duplicates.
        assert!(!seed_observation(
            &store,
            "parked",
            Some(a),
            "escalated:results_gate",
            "state=Escalated refreshed"
        ));

        let obs = store
            .foreman_observations_since(OBSERVATION_WINDOW_ALL)
            .expect("observations");
        let cands = cluster_observations(&obs);
        assert_eq!(cands.len(), 2, "{cands:?}");
        let gate = cands
            .iter()
            .find(|c| c.signature == "escalated:results_gate")
            .expect("gate");
        assert_eq!(gate.task_ids, vec![a, b]);
        assert_eq!(gate.observation_count, 2);
        assert!(gate.newest_detail.contains("refreshed"));
        let stalled = cands
            .iter()
            .find(|c| c.signature == "stalled-8h")
            .expect("stalled");
        assert_eq!(stalled.task_ids, vec![c]);
        // Deterministic order: signatures sorted.
        assert_eq!(cands[0].signature, "escalated:results_gate");
        assert_eq!(cands[1].signature, "stalled-8h");
        assert_eq!(provisional_key("stalled-8h"), "obs:stalled-8h");
    }

    #[test]
    fn finalization_opens_the_verdict_episode_and_packetes_it() {
        let db = TempDb::new("finalize");
        let store = db.open();
        let a = seed_escalated(&store, "parked one");
        seed_observation(
            &store,
            "parked",
            Some(a),
            "escalated:results_gate",
            "state=Escalated",
        );
        let runner = FakeRunner::new("git-provisioning");
        let now = Utc::now();
        let mut budget = TickBudget::from_store(&store, now).expect("budget");
        let obs = store
            .foreman_observations_since(OBSERVATION_WINDOW_ALL)
            .expect("obs");
        let cands = cluster_observations(&obs);
        let outcome = process_candidate(&store, Some(&runner), &cands[0], &obs, &mut budget, now)
            .expect("process");
        assert!(outcome.diagnosed && outcome.packeted && !outcome.failed && !outcome.over_cap);
        assert_eq!(outcome.deferred, None);
        assert_eq!(runner.call_count(), 1);
        assert_eq!(budget.runs_today, 1);
        assert_eq!(budget.packets_today, 1);

        // The provisional episode is diagnosed; the verdict-key episode
        // carries the merged task set and is packeted.
        let prov = store
            .foreman_get_episode(
                store
                    .foreman_open_episode("obs:escalated:results_gate", "x", &[a])
                    .expect("reopen prov"),
            )
            .expect("prov")
            .expect("prov row");
        assert_eq!(prov.status, EPISODE_DIAGNOSED);
        let final_ep = store
            .foreman_episodes_by_status(EPISODE_PACKETED)
            .expect("packeted")
            .into_iter()
            .find(|e| e.cluster_key == "git-provisioning")
            .expect("final episode");
        assert_eq!(final_ep.task_ids, vec![a]);
        assert!(final_ep.packet_msg_id.is_some(), "packet msg id recorded");
        // The packet is in the outbox: kind, first task, repo routing.
        let notes = store.pending_notifications(10).expect("notifications");
        let cluster = notes
            .iter()
            .find(|n| n.kind == NOTIFY_FOREMAN_CLUSTER)
            .expect("cluster packet");
        assert_eq!(cluster.task_id, a);
        assert_eq!(cluster.repo, task_row(&store, a).repo);
        assert!(cluster.body.contains("## Foreman —"), "{}", cluster.body);
        // The diagnosis row is the envelope (ok, not over-cap).
        let midnight = utc_midnight(now);
        assert_eq!(
            store
                .foreman_diagnosis_count_since(&midnight.to_rfc3339())
                .expect("count"),
            1
        );
    }

    #[test]
    fn merge_into_an_existing_verdict_episode_keeps_the_stored_task_set() {
        // Documented workaround: no task_ids-update accessor exists, so
        // an existing verdict-key episode keeps its stored set; the
        // candidate's tasks still cross into the PACKET.
        let db = TempDb::new("merge");
        let store = db.open();
        let a = seed_escalated(&store, "parked one");
        let b = seed_escalated(&store, "parked two");
        // An episode already exists under the verdict key (from another
        // candidate's earlier finalization), carrying task b.
        store
            .foreman_open_episode("git-provisioning", "earlier finalization", &[b])
            .expect("pre-open");
        seed_observation(
            &store,
            "parked",
            Some(a),
            "escalated:results_gate",
            "state=Escalated",
        );
        let runner = FakeRunner::new("git-provisioning");
        let now = Utc::now();
        let mut budget = TickBudget::from_store(&store, now).expect("budget");
        let obs = store
            .foreman_observations_since(OBSERVATION_WINDOW_ALL)
            .expect("obs");
        let cands = cluster_observations(&obs);
        let outcome = process_candidate(&store, Some(&runner), &cands[0], &obs, &mut budget, now)
            .expect("process");
        assert!(outcome.packeted);
        // The stored set is untouched (idempotency contract)...
        let ep = store
            .foreman_episodes_by_status(EPISODE_PACKETED)
            .expect("packeted")
            .into_iter()
            .find(|e| e.cluster_key == "git-provisioning")
            .expect("final");
        assert_eq!(ep.task_ids, vec![b]);
        // ...but the packet lists the candidate's task too.
        let notes = store.pending_notifications(10).expect("notifications");
        let body = &notes
            .iter()
            .find(|n| n.kind == NOTIFY_FOREMAN_CLUSTER)
            .expect("packet")
            .body;
        assert!(body.contains(&a.to_string()), "{body}");
        assert!(body.contains(&b.to_string()), "{body}");
    }

    #[test]
    fn run_cap_blocks_dispatch() {
        let db = TempDb::new("run-cap");
        let store = db.open();
        let a = seed_escalated(&store, "parked one");
        seed_observation(
            &store,
            "parked",
            Some(a),
            "escalated:results_gate",
            "state=Escalated",
        );
        // Fill the daily run budget with recorded diagnoses (today).
        let now = Utc::now();
        let midnight = utc_midnight(now);
        for i in 0..DIAGNOSIS_RUNS_PER_DAY {
            store
                .foreman_record_diagnosis(
                    None,
                    None,
                    DIAGNOSIS_KIND_CLUSTER,
                    &DiagnosisRecord::failed(format!("pre-seeded {i}")).to_row_json(),
                    &verdict::usage_row_json(&testkit::usage(0)),
                    None,
                )
                .expect("seed diagnosis");
        }
        let mut budget = TickBudget::from_store(&store, now).expect("budget");
        assert!(budget.runs_exhausted());
        let runner = FakeRunner::new("git-provisioning");
        let obs = store
            .foreman_observations_since(OBSERVATION_WINDOW_ALL)
            .expect("obs");
        let cands = cluster_observations(&obs);
        let outcome = process_candidate(&store, Some(&runner), &cands[0], &obs, &mut budget, now)
            .expect("process");
        assert_eq!(outcome.deferred, Some(Deferred::RunCap));
        assert_eq!(runner.call_count(), 0, "the cap blocks BEFORE the run");
        // The provisional episode exists but stays open (nothing recorded).
        let prov = store
            .foreman_get_episode(
                store
                    .foreman_open_episode("obs:escalated:results_gate", "x", &[a])
                    .expect("reopen"),
            )
            .expect("prov")
            .expect("prov row");
        assert_eq!(prov.status, EPISODE_OPEN);
        assert_eq!(
            store
                .foreman_diagnosis_count_since(&midnight.to_rfc3339())
                .expect("count"),
            DIAGNOSIS_RUNS_PER_DAY
        );
    }

    #[test]
    fn packet_cap_blocks_dispatch() {
        let db = TempDb::new("packet-cap");
        let store = db.open();
        let a = seed_escalated(&store, "parked one");
        seed_observation(
            &store,
            "parked",
            Some(a),
            "escalated:results_gate",
            "state=Escalated",
        );
        // Fill today's packet budget: packeted episodes stamped now.
        for i in 0..CLUSTER_PACKETS_PER_DAY {
            let id = store
                .foreman_open_episode(&format!("packet-cap-{i}"), "seed packet", &[i])
                .expect("open");
            store
                .foreman_update_episode_status(id, EPISODE_PACKETED)
                .expect("packet");
        }
        let now = Utc::now();
        let mut budget = TickBudget::from_store(&store, now).expect("budget");
        assert_eq!(budget.packets_today, CLUSTER_PACKETS_PER_DAY);
        assert!(budget.packets_exhausted());
        let runner = FakeRunner::new("git-provisioning");
        let obs = store
            .foreman_observations_since(OBSERVATION_WINDOW_ALL)
            .expect("obs");
        let cands = cluster_observations(&obs);
        let outcome = process_candidate(&store, Some(&runner), &cands[0], &obs, &mut budget, now)
            .expect("process");
        assert_eq!(outcome.deferred, Some(Deferred::PacketCap));
        assert_eq!(runner.call_count(), 0);
    }

    #[test]
    fn reescalation_within_48h_suppresses_then_expires() {
        let db = TempDb::new("reescalation");
        let store = db.open();
        let a = seed_escalated(&store, "parked one");
        seed_observation(
            &store,
            "parked",
            Some(a),
            "escalated:results_gate",
            "state=Escalated",
        );
        // A packeted episode for the same task, stamped now (< 48 h).
        let recent = store
            .foreman_open_episode("git-provisioning", "recent packet", &[a])
            .expect("open");
        store
            .foreman_update_episode_status(recent, EPISODE_PACKETED)
            .expect("packet");
        let now = Utc::now();
        // The provisional episode: diagnosed but not packeted (the
        // re-escalation case: a second wave hitting the same cluster).
        let prov = store
            .foreman_open_episode("obs:escalated:results_gate", "candidate", &[a])
            .expect("prov");
        store
            .foreman_update_episode_status(prov, EPISODE_DIAGNOSED)
            .expect("diagnosed");

        let runner = FakeRunner::new("git-provisioning");
        let mut budget = TickBudget::from_store(&store, now).expect("budget");
        let obs = store
            .foreman_observations_since(OBSERVATION_WINDOW_ALL)
            .expect("obs");
        let cands = cluster_observations(&obs);
        let outcome = process_candidate(&store, Some(&runner), &cands[0], &obs, &mut budget, now)
            .expect("process");
        assert_eq!(outcome.deferred, Some(Deferred::ReEscalation));
        assert_eq!(runner.call_count(), 0, "48h suppresses the re-dispatch");

        // 48 h later the same candidate re-dispatches (the cycle expires).
        let later = now + TimeDelta::hours(RE_ESCALATION_HOURS + 1);
        let mut budget2 = TickBudget::from_store(&store, later).expect("budget");
        let outcome2 =
            process_candidate(&store, Some(&runner), &cands[0], &obs, &mut budget2, later)
                .expect("process");
        assert!(outcome2.diagnosed, "{outcome2:?}");
        assert_eq!(runner.call_count(), 1);
        assert_eq!(budget2.runs_today, 1);
        // The re-escalation packeted: the packeted episode is re-stamped.
        let ep = store.foreman_get_episode(recent).expect("ep").expect("row");
        assert_eq!(ep.status, EPISODE_PACKETED);
        assert!(DateTime::parse_from_rfc3339(&ep.updated_at).is_ok());
    }

    #[test]
    fn packet_gate_suppresses_same_key_but_a_changed_key_bypasses() {
        // Cross-signature identity: a NEW candidate (prov open) whose
        // tasks overlap a recent packeted episode. Same verdict key →
        // the packet gate suppresses (diagnosis recorded, no packet);
        // a different key → a fresh episode row → the packet flows.
        let db = TempDb::new("gate");
        let store = db.open();
        let a = seed_escalated(&store, "parked one");
        // The recent packeted episode (another signature's cluster).
        let recent = store
            .foreman_open_episode("git-provisioning", "recent packet", &[a])
            .expect("open");
        store
            .foreman_update_episode_status(recent, EPISODE_PACKETED)
            .expect("packet");
        let now = Utc::now();

        // Same key: suppressed at the packet gate.
        seed_observation(
            &store,
            "stalled",
            Some(a),
            "stalled-8h",
            "state=Planning idle 9h",
        );
        let runner = FakeRunner::new("git-provisioning");
        let mut budget = TickBudget::from_store(&store, now).expect("budget");
        let obs = store
            .foreman_observations_since(OBSERVATION_WINDOW_ALL)
            .expect("obs");
        let cands = cluster_observations(&obs);
        let stalled = cands
            .iter()
            .find(|c| c.signature == "stalled-8h")
            .expect("stalled");
        let outcome = process_candidate(&store, Some(&runner), stalled, &obs, &mut budget, now)
            .expect("process");
        assert!(outcome.diagnosed, "the diagnosis is recorded");
        assert!(!outcome.packeted);
        assert_eq!(outcome.deferred, Some(Deferred::ReEscalation));
        assert_eq!(
            store
                .pending_notifications(10)
                .expect("notes")
                .iter()
                .filter(|n| n.kind == NOTIFY_FOREMAN_CLUSTER)
                .count(),
            0,
            "no cluster packet within 48h under the same key"
        );

        // Different key: the bypass — a fresh episode row, never packeted.
        let db2 = TempDb::new("gate-bypass");
        let store2 = db2.open();
        let b = seed_escalated(&store2, "parked one");
        let recent2 = store2
            .foreman_open_episode("old-cause", "recent packet", &[b])
            .expect("open");
        store2
            .foreman_update_episode_status(recent2, EPISODE_PACKETED)
            .expect("packet");
        seed_observation(
            &store2,
            "stalled",
            Some(b),
            "stalled-8h",
            "state=Planning idle 9h",
        );
        let runner2 = FakeRunner::new("brand-new-cause");
        let mut budget2 = TickBudget::from_store(&store2, now).expect("budget");
        let obs2 = store2
            .foreman_observations_since(OBSERVATION_WINDOW_ALL)
            .expect("obs");
        let cands2 = cluster_observations(&obs2);
        let outcome2 = process_candidate(
            &store2,
            Some(&runner2),
            &cands2[0],
            &obs2,
            &mut budget2,
            now,
        )
        .expect("process");
        assert!(outcome2.packeted, "{outcome2:?}");
        assert_eq!(outcome2.deferred, None);
        let ep2 = store2
            .foreman_get_episode(
                store2
                    .foreman_open_episode("brand-new-cause", "x", &[b])
                    .expect("reopen"),
            )
            .expect("ep")
            .expect("row");
        assert_eq!(ep2.status, EPISODE_PACKETED);
        assert_eq!(
            store2
                .pending_notifications(10)
                .expect("notes")
                .iter()
                .filter(|n| n.kind == NOTIFY_FOREMAN_CLUSTER)
                .count(),
            1,
            "the changed cluster_key flows"
        );
    }

    #[test]
    fn over_cap_run_records_without_a_packet() {
        let db = TempDb::new("over-cap");
        let store = db.open();
        let a = seed_escalated(&store, "parked one");
        seed_observation(
            &store,
            "parked",
            Some(a),
            "escalated:results_gate",
            "state=Escalated",
        );
        let runner = FakeRunner::new("git-provisioning").tokens(TOKEN_CAP_PER_RUN + 1);
        let now = Utc::now();
        let mut budget = TickBudget::from_store(&store, now).expect("budget");
        let obs = store
            .foreman_observations_since(OBSERVATION_WINDOW_ALL)
            .expect("obs");
        let cands = cluster_observations(&obs);
        let outcome = process_candidate(&store, Some(&runner), &cands[0], &obs, &mut budget, now)
            .expect("process");
        assert!(outcome.diagnosed && outcome.over_cap);
        assert!(!outcome.packeted);
        // The provisional episode is terminal over-cap: never re-dispatched.
        let prov = store
            .foreman_get_episode(
                store
                    .foreman_open_episode("obs:escalated:results_gate", "x", &[a])
                    .expect("reopen"),
            )
            .expect("prov")
            .expect("row");
        assert_eq!(prov.status, EPISODE_OVER_CAP);
        assert_eq!(
            store
                .pending_notifications(10)
                .expect("notes")
                .iter()
                .filter(|n| n.kind == NOTIFY_FOREMAN_CLUSTER)
                .count(),
            0
        );
        // A second pass defers as Terminal (no second run).
        let mut budget2 = TickBudget::from_store(&store, now).expect("budget");
        let outcome2 = process_candidate(&store, Some(&runner), &cands[0], &obs, &mut budget2, now)
            .expect("process");
        assert_eq!(outcome2.deferred, Some(Deferred::Terminal));
        assert_eq!(runner.call_count(), 1);
        // The recorded row carries the real usage + the over-cap marker.
        let midnight = utc_midnight(now);
        assert_eq!(
            store
                .foreman_tokens_spent_since(&midnight.to_rfc3339())
                .expect("tokens"),
            TOKEN_CAP_PER_RUN + 1
        );
        // The envelope shape: over_cap recorded in the verdict JSON.
        let record: DiagnosisRecord =
            serde_json::from_str(&DiagnosisRecord::over_cap(canned_verdict("k")).to_row_json())
                .expect("record");
        assert!(record.over_cap && record.ok && record.verdict.is_some());
    }

    #[test]
    fn failed_diagnosis_records_the_error_envelope_and_stays_open() {
        let db = TempDb::new("failed");
        let store = db.open();
        let a = seed_escalated(&store, "parked one");
        seed_observation(
            &store,
            "parked",
            Some(a),
            "escalated:results_gate",
            "state=Escalated",
        );
        let runner = FakeRunner::new("git-provisioning").fail_on("escalated:results_gate");
        let now = Utc::now();
        let mut budget = TickBudget::from_store(&store, now).expect("budget");
        let obs = store
            .foreman_observations_since(OBSERVATION_WINDOW_ALL)
            .expect("obs");
        let cands = cluster_observations(&obs);
        let outcome = process_candidate(&store, Some(&runner), &cands[0], &obs, &mut budget, now)
            .expect("process");
        assert!(outcome.failed && !outcome.diagnosed && !outcome.packeted);
        // The episode stays open: the next tick retries (budget-counted).
        let prov = store
            .foreman_get_episode(
                store
                    .foreman_open_episode("obs:escalated:results_gate", "x", &[a])
                    .expect("reopen"),
            )
            .expect("prov")
            .expect("row");
        assert_eq!(prov.status, EPISODE_OPEN);
        let midnight = utc_midnight(now);
        assert_eq!(
            store
                .foreman_diagnosis_count_since(&midnight.to_rfc3339())
                .expect("count"),
            1,
            "the failed run counts against the budget"
        );
        assert_eq!(
            store
                .foreman_tokens_spent_since(&midnight.to_rfc3339())
                .expect("tokens"),
            0,
            "the failed shape records zero usage"
        );
        assert_eq!(
            store
                .pending_notifications(10)
                .expect("notes")
                .iter()
                .filter(|n| n.kind == NOTIFY_FOREMAN_CLUSTER)
                .count(),
            0
        );
    }

    #[test]
    fn no_runner_defers_as_no_runner() {
        let db = TempDb::new("no-runner");
        let store = db.open();
        let a = seed_escalated(&store, "parked one");
        seed_observation(
            &store,
            "parked",
            Some(a),
            "escalated:results_gate",
            "state=Escalated",
        );
        let now = Utc::now();
        let mut budget = TickBudget::from_store(&store, now).expect("budget");
        let obs = store
            .foreman_observations_since(OBSERVATION_WINDOW_ALL)
            .expect("obs");
        let cands = cluster_observations(&obs);
        let outcome =
            process_candidate(&store, None, &cands[0], &obs, &mut budget, now).expect("process");
        assert_eq!(outcome.deferred, Some(Deferred::NoRunner));
    }

    #[test]
    fn stage_counts_and_degrades_on_caps() {
        let db = TempDb::new("stage");
        let store = db.open();
        let a = seed_escalated(&store, "parked one");
        seed_observation(
            &store,
            "parked",
            Some(a),
            "escalated:results_gate",
            "state=Escalated",
        );
        let runner = FakeRunner::new("git-provisioning");
        let now = Utc::now();
        let mut out: Vec<u8> = Vec::new();
        let report = run_diagnosis_stage(&store, Some(&runner), now, &mut out).expect("stage");
        assert_eq!(report.candidates, 1);
        assert_eq!(report.diagnosed, 1);
        assert_eq!(report.packets, 1);
        assert_eq!(report.errors, 0);
        assert!(!report.degraded());
        // A second stage pass: the cluster is packeted < 48 h → the
        // re-escalation deferral, NOT a degradation (no voice line).
        out.clear();
        let report2 = run_diagnosis_stage(&store, Some(&runner), now, &mut out).expect("stage 2");
        assert_eq!(report2.deferred, 1);
        assert!(
            !report2.degraded(),
            "{:?}",
            String::from_utf8(out.clone()).ok()
        );
        assert!(
            !String::from_utf8(out)
                .expect("utf8")
                .contains("observe-and-report"),
            "re-escalation deferral is lifecycle, not degradation"
        );
    }

    #[test]
    fn merge_and_title_helpers() {
        assert_eq!(merge_task_ids(&[3, 1, 1], &[2, 1]), vec![1, 2, 3]);
        let v = canned_verdict("some-key");
        let title = verdict_title(&v);
        assert!(title.starts_with("some-key — "), "{title}");
        let mut blank = canned_verdict("k");
        blank.root_cause = "   ".into();
        assert_eq!(verdict_title(&blank), "k");
    }
}
