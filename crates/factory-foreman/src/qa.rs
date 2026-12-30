//! The Q&A answer path (15A §7, P2): pending `foreman_questions` rows
//! answered cheap-first, agent-grounded otherwise, inside the SAME §10
//! budget as cluster diagnoses.
//!
//! ## The two paths (15A §7)
//!
//! 1. **Store-first** (no LLM call): a question whose text mentions a
//!    task id that resolves to an OPEN task ( [`mentioned_task_id`],
//!    the first match) AND is a state question ([`is_state_question`],
//!    [`STATE_QUESTION_TRIGGERS`], lowercase substring) is answered
//!    deterministically from the store: current state, latest
//!    escalation (reason + excerpt), run/fix-batch counts, tokens
//!    spent, hours in state — cited by event/run id. Source `store`.
//! 2. **Agent fallback**: everything else dispatches one bounded omp
//!    run ([`QaRunner`] seam, [`OmpQaRunner`] production) with the
//!    `prompts/foreman_answer.md` role + a question-context export
//!    (task-scoped section or fleet summary — [`build_qa_context`]).
//!    The final assistant message IS the answer (prose — no verdict
//!    parse; the run gate `parse_run_output` still applies: the last
//!    assistant message must end `stopReason: stop`). Before delivery the
//!    watcher validates task-scoped action verbs against the current legal
//!    reconciliation list and replaces an illegal recommendation with a
//!    deterministic store answer. Source `agent` (or `store` for that guard).
//!
//! Both paths deliver identically (the pinned contract):
//! `foreman_answer_question` (answer row + status flip) + a
//! `foreman_answer` outbox row whose body carries the reference line
//! `> Re: question #<id> from <actor>` (+ the originating thread id as
//! TEXT when the question ctx carries one — in-thread posting is P4;
//! the reference makes the packet findable). Routing: the question
//! row's `task_id` (the pinned `task_id_from_question`); the routing
//! ctx falls back to "factory" when the row names no task.
//!
//! ## Budget (15A §10)
//!
//! Every agent run counts against the SAME 20-runs/day cap as cluster
//! diagnoses: recorded via `foreman_record_diagnosis` with kind `qa`,
//! `question_id` set, usage booked; the cap is checked BEFORE dispatch
//! ([`TickBudget`], re-read from the store each stage — the diagnosis
//! stage's runs this tick are already in the count). Exhaustion (or a
//! missing runner) defers the questions — pending, retried next tick —
//! with ONE voice line per tick (no spam).
//!
//! The per-run token cap is the same 2M rule
//! ([`TOKEN_CAP_PER_RUN`](crate::clustering::TOKEN_CAP_PER_RUN)): an
//! over-cap run is recorded (the [`QaRecord`] envelope, `over_cap:
//! true`) and its answer is NOT delivered — the question stays pending;
//! the daily cap bounds the retry loop (at most one run per question
//! per tick: the worklist is read once per stage).
//!
//! ## The stored verdict envelope (qa rows)
//!
//! `foreman_diagnoses.verdict` for kind `qa` holds [`QaRecord`] (no
//! verdict field — the answer is prose, stored in `foreman_answers`):
//! - success: `{"ok":true,"over_cap":false}`
//! - over-cap success: `{"ok":true,"over_cap":true}`
//! - failure (run or parse): `{"ok":false,"error":"…","over_cap":false}`
//!   with the run's usage recorded as ZEROS (the pinned failed shape,
//!   same as the cluster path).
//!
//! ## Context bounds
//!
//! The question-context export reuses the diagnosis layer's bounds:
//! the task-scoped variant is [`task_section`](crate::diagnosis) (per-task
//! event-log bound, per-line caps, section cap); the fleet summary is
//! two bounded lists (open-task state histogram + the newest 10
//! observations). A question can never hand the model an unbounded dump.

use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use chrono::{DateTime, Utc};
use factory_core::budget::Usage;
use factory_core::state::{reconciliation_verbs, TaskState};
use factory_exec::DockerSandbox;
use factory_store::{ForemanQuestion, Store, StoreError, NOTIFY_FOREMAN_ANSWER};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::clustering::{repo_of_task, TickBudget, OBSERVATION_WINDOW_ALL, TOKEN_CAP_PER_RUN};
use crate::diagnosis::{
    diagnosis_spec, env_path, failure_tail, llm_host_port, nonempty_env, omp_state_base,
    stage_omp_scratch, task_section, to_budget_usage, write_redacted_trace, DiagnosisFailure,
    DEFAULT_DIAG_TIMEOUT_SECS, DEFAULT_RUNNER_IMAGE, OBSERVATION_DETAIL_CAP,
};
use crate::verdict::usage_row_json;
use crate::watcher::{trunc_chars, ForemanError};

/// Pending questions handled per tick (the worklist bound — overflow
/// waits a tick, like the packet cap's overflow).
pub const QA_QUESTIONS_PER_TICK: i64 = 10;
/// The `foreman_diagnoses.kind` of a Q&A run (the §10 budget counts it
/// with the cluster kind: one shared 20-runs/day cap).
pub const DIAGNOSIS_KIND_QA: &str = "qa";
/// The answer `source` of a store-first answer.
pub const ANSWER_SOURCE_STORE: &str = "store";
/// The answer `source` of an agent answer.
pub const ANSWER_SOURCE_AGENT: &str = "agent";
/// The state-question trigger list (15A §7, pinned): a question whose
/// LOWERCASE text contains any of these substrings is a state question.
/// Substring matching is deliberate (the pinned rule) — "where" also
/// matches inside longer words; the cheap path's misfire is one extra
/// store read, never a wrong answer (the facts cited are the task's).
pub const STATE_QUESTION_TRIGGERS: [&str; 6] = [
    "state",
    "status",
    "where",
    "parked",
    "what happened",
    "what was tried",
];
/// The latest escalation's summary excerpt cap in a store-first answer.
pub const QA_ESCALATION_EXCERPT: usize = 200;

/// Action verbs the answer engine may encounter in prose. The second
/// element is the canonical reconciliation verb used by the state machine.
/// The post-run guard is deliberately conservative: an out-of-state action
/// verb makes the answer fall back to the store's legal-action answer rather
/// than trusting free-form model prose.
const QA_ACTION_VERBS: [(&str, &str); 15] = [
    ("resume", "resume"),
    ("abandon", "abandon"),
    ("cancel", "cancel"),
    ("takeover", "takeover"),
    ("take over", "takeover"),
    ("open-pr", "open-pr"),
    ("open_pr", "open-pr"),
    ("open pr", "open-pr"),
    ("merge-confirm", "merge-confirm"),
    ("merge_confirm", "merge-confirm"),
    ("merge confirm", "merge-confirm"),
    ("confirm merge", "merge-confirm"),
    ("confirm the merge", "merge-confirm"),
    ("apply", "merge-confirm"),
    ("close out", "merge-confirm"),
];

fn contains_action_verb(text: &str, needle: &str) -> bool {
    let text = text.to_ascii_lowercase();
    let needle = needle.to_ascii_lowercase();
    let mut start = 0;
    while let Some(relative) = text[start..].find(&needle) {
        let at = start + relative;
        let end = at + needle.len();
        let before_ok = at == 0 || !text.as_bytes()[at - 1].is_ascii_alphanumeric();
        let after_ok = end == text.len() || !text.as_bytes()[end].is_ascii_alphanumeric();
        if before_ok && after_ok {
            return true;
        }
        start = at + 1;
    }
    false
}

fn legal_action_guidance(state: TaskState, verbs: &[&str]) -> String {
    if verbs.is_empty() || state.is_terminal() {
        "Human reconciliation required; no task action is currently legal.".to_string()
    } else {
        format!(
            "Legal reconciliation verbs: {}. Use only one of these verbs; `merge-confirm` requires a recorded PR head and daemon verification.",
            verbs.join(", ")
        )
    }
}

/// The deterministic answer used when an agent recommendation is not legal
/// for the scoped task's current state. It never executes the requested act.
pub fn store_action_answer(store: &Store, task_id: u64) -> Result<String, StoreError> {
    let task = store.project(task_id)?;
    let verbs = reconciliation_verbs(&task);
    Ok(format!(
        "Task {task_id} is **{:?}**.\n\n{}\n",
        task.state,
        legal_action_guidance(task.state, &verbs)
    ))
}

/// Validate an agent answer against the scoped task's current legal verbs.
/// Out-of-state action language is replaced wholesale with the deterministic
/// store answer; terminal informational answers get an explicit no-action
/// footer. Fleet-scope answers have no task transition matrix to validate.
fn validate_agent_answer(
    store: &Store,
    scoped: Option<u64>,
    text: &str,
) -> Result<(String, &'static str), StoreError> {
    let Some(id) = scoped else {
        return Ok((text.to_string(), ANSWER_SOURCE_AGENT));
    };
    let task = store.project(id)?;
    let verbs = reconciliation_verbs(&task);
    let illegal_action = QA_ACTION_VERBS.iter().any(|(spoken, canonical)| {
        contains_action_verb(text, spoken) && !verbs.contains(canonical)
    });
    if illegal_action {
        return Ok((store_action_answer(store, id)?, ANSWER_SOURCE_STORE));
    }
    if task.state.is_terminal()
        && !text
            .to_ascii_lowercase()
            .contains("human reconciliation required")
    {
        return Ok((
            format!("{text}\n\n{}", legal_action_guidance(task.state, &verbs)),
            ANSWER_SOURCE_AGENT,
        ));
    }
    Ok((text.to_string(), ANSWER_SOURCE_AGENT))
}

/// Everything one Q&A run needs, built watcher-side from the store: the
/// question's identity (for the record) plus the context export the
/// runner hands the model. The runner never reads the store itself —
/// the export crosses the boundary, not the connection.
#[derive(Debug, Clone)]
pub struct QaContext {
    pub question_id: u64,
    pub question_text: String,
    /// The task the question is scoped to (the stage's scoping: the
    /// first mentioned id that exists, else the question row's task id
    /// when it exists); `None` = fleet scope.
    pub task_id: Option<u64>,
    /// The question-context export (task-scoped section or fleet
    /// summary, bounded — module docs). The production runner prepends
    /// the `prompts/foreman_answer.md` role spec.
    pub prompt: String,
}

/// A successful Q&A run: the answer text (the final assistant message
/// IS the answer — prose, no verdict parse), the full [`Usage`]
/// accounting (budget shape, stored verbatim in `foreman_diagnoses.usage`),
/// and the redacted trace path.
#[derive(Debug, Clone)]
pub struct QaOutcome {
    pub text: String,
    pub usage: Usage,
    pub trace_path: Option<String>,
}

/// A failed Q&A run (docker error, non-zero exit, stream gate, or an
/// empty answer): the error text for the failed-run record (`ok: false`
/// envelope with zero usage — the pinned failed shape) and the redacted
/// trace path when a trace was written before the failure (the trace is
/// written BEFORE interpretation, so a parse failure still carries its
/// trace).
#[derive(Debug, Clone)]
pub struct QaFailure {
    pub error: String,
    pub trace_path: Option<String>,
}

impl QaFailure {
    pub fn new(error: impl Into<String>) -> Self {
        Self {
            error: error.into(),
            trace_path: None,
        }
    }
}

impl From<DiagnosisFailure> for QaFailure {
    /// The Q&A runner reuses the diagnosis staging machinery — its
    /// failures convert directly (the trace path survives; the trace is
    /// written redacted before interpretation, same as the diagnosis
    /// layer).
    fn from(f: DiagnosisFailure) -> Self {
        QaFailure {
            error: f.error,
            trace_path: f.trace_path,
        }
    }
}
/// The one interface the Q&A stage knows about answer runtimes (the
/// [`DiagnosisRunner`](crate::diagnosis::DiagnosisRunner) pattern):
/// question/context in, answer + usage + trace out.
pub trait QaRunner {
    fn answer(&self, ctx: &QaContext) -> Result<QaOutcome, QaFailure>;
}

/// The `foreman_diagnoses.verdict` envelope for kind `qa` (module
/// docs): ok / over_cap / error — no verdict field (the answer is
/// prose, stored in `foreman_answers`). Serialized verbatim into the
/// store row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QaRecord {
    pub ok: bool,
    /// Failure reason (`ok: false` only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// §10: the run answered but burned more than the per-run token cap
    /// — recorded, answer never delivered.
    pub over_cap: bool,
}

impl QaRecord {
    /// A clean, within-cap answer.
    pub fn ok() -> Self {
        Self {
            ok: true,
            error: None,
            over_cap: false,
        }
    }
    /// A parsed answer over the per-run token cap (§10).
    pub fn over_cap() -> Self {
        Self {
            ok: true,
            error: None,
            over_cap: true,
        }
    }
    /// A failed run (docker, exit, stream gate, empty answer).
    pub fn failed(error: impl Into<String>) -> Self {
        Self {
            ok: false,
            error: Some(error.into()),
            over_cap: false,
        }
    }
    /// The store-serialized form (compact JSON).
    pub fn to_row_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| "{\"ok\":false}".to_string())
    }
}

/// The stage's tick tally. `failed` includes an over-cap run: the run
/// was attempted and recorded but no answer was delivered (the voice
/// line distinguishes the two). Each asked question lands in exactly
/// one bucket: `asked = answered_store + answered_agent + failed +
/// deferred`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct QaStageReport {
    /// Pending questions this tick (the worklist the store returned,
    /// capped at [`QA_QUESTIONS_PER_TICK`]).
    pub asked: usize,
    /// Answers delivered from the store (no LLM call).
    pub answered_store: usize,
    /// Answers delivered from agent runs.
    pub answered_agent: usize,
    /// Questions not answered after an attempt (failed run, over-cap
    /// run, or a store error) — pending, retried next tick.
    pub failed: usize,
    /// Questions not attempted this tick (daily run cap or no runner
    /// wired) — pending, retried next tick.
    pub deferred: usize,
}

/// One question's pass outcome (the stage counters).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QaOne {
    StoreAnswered,
    AgentAnswered,
    Failed,
    OverCap,
    DeferredRunCap,
    DeferredNoRunner,
}

/// The P2 Q&A stage (15A §7): pending questions (limit
/// [`QA_QUESTIONS_PER_TICK`]) answered cheap-first, agent-grounded
/// otherwise, inside the shared §10 budget. Per-question error
/// isolation: a bad question never kills the tick (the worker's
/// discipline) — it is recorded/deferred and the stage continues. The
/// budget is re-read from the store, so the diagnosis stage's runs this
/// tick already count against the 20-runs/day cap.
pub fn run_qa_stage(
    store: &Store,
    qa_runner: Option<&dyn QaRunner>,
    now: DateTime<Utc>,
    out: &mut impl Write,
) -> Result<QaStageReport, ForemanError> {
    let questions = store.foreman_pending_questions(QA_QUESTIONS_PER_TICK)?;
    let mut report = QaStageReport {
        asked: questions.len(),
        ..Default::default()
    };
    if questions.is_empty() {
        return Ok(report);
    }
    let mut budget = TickBudget::from_store(store, now)?;
    let mut deferred_by_run_cap = 0usize;
    let mut deferred_by_no_runner = 0usize;
    for q in &questions {
        match answer_one_question(store, qa_runner, q, &mut budget, now, out) {
            Ok(QaOne::StoreAnswered) => report.answered_store += 1,
            Ok(QaOne::AgentAnswered) => report.answered_agent += 1,
            // An over-cap run folds into `failed`: attempted + recorded,
            // no answer delivered (module docs).
            Ok(QaOne::Failed | QaOne::OverCap) => report.failed += 1,
            Ok(QaOne::DeferredRunCap) => {
                report.deferred += 1;
                deferred_by_run_cap += 1;
            }
            Ok(QaOne::DeferredNoRunner) => {
                report.deferred += 1;
                deferred_by_no_runner += 1;
            }
            Err(e) => {
                // Per-question error isolation: a store error on one
                // question never kills the tick.
                report.failed += 1;
                writeln!(out, "foreman Q&A: question #{} failed: {e}", q.id)?;
            }
        }
    }
    // ONE voice line per tick for the degradation (no spam, §10).
    if report.deferred > 0 {
        let mut parts = Vec::new();
        if deferred_by_run_cap > 0 {
            parts.push(format!("{deferred_by_run_cap} daily budget exhausted"));
        }
        if deferred_by_no_runner > 0 {
            parts.push(format!("{deferred_by_no_runner} no runner wired"));
        }
        writeln!(
            out,
            "foreman Q&A: {} question(s) deferred ({}) — pending, retried next tick",
            report.deferred,
            parts.join("; ")
        )?;
    }
    let _ = out.flush();
    Ok(report)
}

/// One question's full pass: store-first gate → store answer, else the
/// agent gates → context build → run → record → deliver. Voice lines
/// for per-question failures are written here; the stage writes the
/// aggregated degradation line. Store errors propagate (the stage
/// isolates per question).
fn answer_one_question(
    store: &Store,
    qa_runner: Option<&dyn QaRunner>,
    q: &ForemanQuestion,
    budget: &mut TickBudget,
    now: DateTime<Utc>,
    out: &mut impl Write,
) -> Result<QaOne, StoreError> {
    // 1. The cheap path first (15A §7): a state question about an open
    //    task is answered deterministically from the store.
    if let Some(task_id) = store_first_candidate(store, q)? {
        let text = store_first_answer(store, task_id, now)?;
        deliver_answer(store, q, &text, ANSWER_SOURCE_STORE)?;
        return Ok(QaOne::StoreAnswered);
    }
    // 2. The agent path's gates.
    if qa_runner.is_none() {
        return Ok(QaOne::DeferredNoRunner);
    }
    if budget.runs_exhausted() {
        return Ok(QaOne::DeferredRunCap);
    }
    // 3. Context build + dispatch.
    let scoped = scoped_task(store, q)?;
    let ctx = build_qa_context(store, q, scoped)?;
    let result = qa_runner.expect("runner checked above").answer(&ctx);
    budget.runs_today += 1;

    // The run is recorded either way (kind `qa`, question_id set — the
    // §10 budget counts every recorded row).
    let over_cap = result
        .as_ref()
        .is_ok_and(|o| o.usage.tokens > TOKEN_CAP_PER_RUN);
    let (envelope, usage, trace_path) = match &result {
        Ok(o) => (
            (if over_cap {
                QaRecord::over_cap()
            } else {
                QaRecord::ok()
            })
            .to_row_json(),
            o.usage,
            o.trace_path.clone(),
        ),
        Err(f) => (
            QaRecord::failed(f.error.clone()).to_row_json(),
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
        None,
        Some(q.id),
        DIAGNOSIS_KIND_QA,
        &envelope,
        &usage_row_json(&usage),
        trace_path.as_deref(),
    )?;

    match result {
        Err(f) => {
            // Failed run: the question stays pending (retried next
            // tick, budget-counted); the failure is recorded.
            let _ = writeln!(
                out,
                "foreman Q&A: question #{} agent run failed: {}",
                q.id, f.error
            );
            Ok(QaOne::Failed)
        }
        Ok(_) if over_cap => {
            // §10: recorded, marked over-cap, answer NOT delivered —
            // the question stays pending; the daily cap bounds the
            // retry loop (at most one run per question per tick).
            let _ = writeln!(
                out,
                "foreman Q&A: question #{} run over the per-run token cap — answer not delivered",
                q.id
            );
            Ok(QaOne::OverCap)
        }
        Ok(o) => {
            let (text, source) = validate_agent_answer(store, scoped, &o.text)?;
            deliver_answer(store, q, &text, source)?;
            // The agent run still counts against the shared budget even when
            // the guard replaces its prose with a deterministic answer.
            Ok(QaOne::AgentAnswered)
        }
    }
}

/// Whether the question is a state question (15A §7 cheap path): its
/// LOWERCASE text contains any of [`STATE_QUESTION_TRIGGERS`]
/// (substring match — the pinned rule, module docs).
pub fn is_state_question(text: &str) -> bool {
    let lower = text.to_lowercase();
    STATE_QUESTION_TRIGGERS.iter().any(|t| lower.contains(t))
}

/// Whether a byte is a regex `\w` member (ASCII approximation: task ids
/// are ASCII digits and the mention scan only needs the digit/word
/// boundary — fullwidth digits never match, documented deviation).
fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// The first task id mentioned in the question text: the first maximal
/// digit run with non-word neighbours on both sides — the `\b(\d+)\b`
/// regex equivalent (no regex dependency in this crate; ASCII scan).
/// A run inside a longer word-char sequence ("task_65", "abc123def")
/// does not match; the scan continues AFTER it. An overflowing digit
/// run ends the search (`None` — it cannot name a task id).
pub fn mentioned_task_id(text: &str) -> Option<u64> {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            let before_ok = start == 0 || !is_word_byte(bytes[start - 1]);
            let after_ok = i == bytes.len() || !is_word_byte(bytes[i]);
            if before_ok && after_ok {
                return text[start..i].parse::<u64>().ok();
            }
            continue;
        }
        i += 1;
    }
    None
}

/// The store-first gate (15A §7, pinned): `Some(task_id)` when the
/// question's text mentions a task id ( [`mentioned_task_id`], first
/// match) that resolves to an OPEN task AND the question is a state
/// question ([`is_state_question`]). `None` = the agent path: a
/// non-state question, no mention, or a mention that is not an open
/// task (unknown or terminal) — exactly one decision, the first match.
pub fn store_first_candidate(
    store: &Store,
    q: &ForemanQuestion,
) -> Result<Option<u64>, StoreError> {
    if !is_state_question(&q.text) {
        return Ok(None);
    }
    let Some(mentioned) = mentioned_task_id(&q.text) else {
        return Ok(None);
    };
    Ok(store
        .open_tasks()?
        .contains(&mentioned)
        .then_some(mentioned))
}

/// The deterministic store answer (15A §7 cheap path): status-style
/// facts only — current state, latest escalation (reason + excerpt),
/// run/fix-batch counts, tokens spent, hours in state — cited by event
/// and run id.
///
/// "Hours in state" is the LAST ACTIVITY lower bound: the store's
/// replay tail is the newest evidence of when the task moved, so the
/// line reads "≥" (a state cannot be newer than the task's last
/// event). Escalations carry no id in the store's read API
/// (`escalations_for` returns `(reason, summary)` pairs), so the latest
/// escalation is cited by reason + count. Fix batches have no separate
/// table (they run under the implementer role — the store's run-role
/// convention), so the implementer-round count carries that dimension.
pub fn store_first_answer(
    store: &Store,
    task_id: u64,
    now: DateTime<Utc>,
) -> Result<String, StoreError> {
    let task = store.project(task_id)?;
    let repo = store
        .all_tasks()?
        .into_iter()
        .find(|r| r.id == task_id)
        .map(|r| r.repo)
        .unwrap_or_else(|| "?".to_string());
    let events = store.replay(task_id)?;
    let runs = store.runs_for(task_id)?;
    let usage = store.usage(task_id)?;
    let escalations = store.escalations_for(task_id)?;

    let mut s = format!(
        "Task {task_id} (repo `{repo}`) is **{:?}**.\n\n",
        task.state
    );
    match events.last() {
        Some(rec) => {
            let idle_h = (now - rec.at).num_seconds().max(0) / 3600;
            s.push_str(&format!(
                "- State: {:?}; hours in state: ≥ {idle_h} (last activity event #{} at {})\n",
                task.state,
                rec.seq,
                rec.at.to_rfc3339()
            ));
        }
        None => {
            // Impossible through the store funnel (every task is seeded
            // with TaskCreated); tamper-only.
            s.push_str(&format!("- State: {:?}\n", task.state));
        }
    }
    match escalations.last() {
        Some((reason, summary)) => s.push_str(&format!(
            "- Latest escalation ({} recorded): {reason}: {}\n",
            escalations.len(),
            trunc_chars(summary, QA_ESCALATION_EXCERPT)
        )),
        None => s.push_str("- No escalation recorded.\n"),
    }
    let implementer_runs = runs.iter().filter(|r| r.role == "implementer").count();
    s.push_str(&format!(
        "- Runs: {} total, {implementer_runs} implementer round(s) (fix batches run under the implementer role)\n",
        runs.len()
    ));
    if let Some(r) = runs.last() {
        s.push_str(&format!(
            "- Newest run (by attempt): {} (attempt {}, status {})\n",
            r.run_id, r.attempt, r.status
        ));
    }
    s.push_str(&format!(
        "- Tokens spent: {} (tool calls: {})\n",
        usage.tokens, usage.tool_calls
    ));
    let verbs = reconciliation_verbs(&task);
    s.push_str(&format!(
        "\n{}\n",
        legal_action_guidance(task.state, &verbs)
    ));
    s.push_str("Answered from the store (deterministic; source \"store\").");
    Ok(s)
}

/// The agent path's scoping: the first mentioned id when it EXISTS in
/// the store (open or terminal — the agent may answer about either;
/// the OPEN requirement is the cheap path's gate only), else the
/// question row's own task id when it exists, else `None` (fleet).
fn scoped_task(store: &Store, q: &ForemanQuestion) -> Result<Option<u64>, StoreError> {
    let rows = store.all_tasks()?;
    if let Some(id) = mentioned_task_id(&q.text) {
        if rows.iter().any(|r| r.id == id) {
            return Ok(Some(id));
        }
    }
    if let Some(id) = q.task_id {
        if rows.iter().any(|r| r.id == id) {
            return Ok(Some(id));
        }
    }
    Ok(None)
}

/// The question-context export for one agent run (module docs): the
/// question's identity + either the scoped task's section (the
/// diagnosis layer's `task_section`: state, bounded event log with
/// citation handles, latest escalation, runs) or a fleet summary (open
/// tasks + state histogram + the newest observations).
pub fn build_qa_context(
    store: &Store,
    q: &ForemanQuestion,
    scoped_task: Option<u64>,
) -> Result<QaContext, StoreError> {
    let mut s = format!(
        "# Foreman Q&A — question #{}\n\nquestion: {}\nasker: {} (surface {})\n",
        q.id, q.text, q.actor, q.surface
    );
    match scoped_task {
        Some(id) => {
            s.push_str("\n## scoped task (event #<seq> is the citation handle)\n");
            let row = store.all_tasks()?.into_iter().find(|r| r.id == id);
            s.push_str(&task_section(store, id, row.as_ref())?);
            let task = store.project(id)?;
            let verbs = reconciliation_verbs(&task);
            s.push_str("\n### legal reconciliation actions\n");
            s.push_str(&format!(
                "- {}\n",
                legal_action_guidance(task.state, &verbs)
            ));
            s.push_str("- Recommend only the listed verbs; never recommend an action for a terminal task.\n");
        }
        None => {
            s.push_str("\n## fleet summary (no task scoped)\n");
            let open = store.open_tasks()?;
            let rows = store.all_tasks()?;
            let mut states: Vec<(TaskState, usize)> = Vec::new();
            for id in &open {
                if let Some(r) = rows.iter().find(|r| r.id == *id) {
                    match states.iter_mut().find(|(st, _)| *st == r.state) {
                        Some((_, n)) => *n += 1,
                        None => states.push((r.state, 1)),
                    }
                }
            }
            s.push_str(&format!("- open tasks: {}\n", open.len()));
            for (state, n) in states {
                s.push_str(&format!("- {n} task(s) in {state:?}\n"));
            }
            // The foreman's own signal: the newest observations (all
            // window, newest 10 — the list is bounded).
            let observations = store.foreman_observations_since(OBSERVATION_WINDOW_ALL)?;
            if !observations.is_empty() {
                s.push_str("### newest observations\n");
                for o in observations.iter().rev().take(10) {
                    s.push_str(&format!(
                        "- #{} [{}] task {} @ {}: {}\n",
                        o.id,
                        o.trigger,
                        o.task_id.map_or_else(|| "-".to_string(), |t| t.to_string()),
                        o.at,
                        trunc_chars(&o.detail, OBSERVATION_DETAIL_CAP)
                    ));
                }
            }
        }
    }
    Ok(QaContext {
        question_id: q.id,
        question_text: q.text.clone(),
        task_id: scoped_task,
        prompt: s,
    })
}

/// The pinned delivery (15A §7 step 4 + the cross-unit contract):
/// `foreman_answer_question` (answer row + status flip) + the
/// `foreman_answer` outbox row — body = the reference line + the answer
/// markdown. Routing: `task_id` = the question row's task id (the
/// pinned `task_id_from_question`); the routing ctx = that task's repo
/// when the id names one (the store's enqueue resolves the repo from
/// the task row itself and falls back to this ctx), else "factory".
fn deliver_answer(
    store: &Store,
    q: &ForemanQuestion,
    text: &str,
    source: &str,
) -> Result<(), StoreError> {
    store.foreman_answer_question(q.id, text, source)?;
    let body = answer_notification_body(q, text);
    let ctx = match q.task_id {
        Some(id) => repo_of_task(store, Some(id))?,
        None => "factory".to_string(),
    };
    store.foreman_enqueue_notification(NOTIFY_FOREMAN_ANSWER, q.task_id, &body, &ctx)?;
    Ok(())
}

/// The notification body: the reference line (question id + actor, +
/// the originating thread id as TEXT when the question ctx carries one —
/// the ctx is the bridge's JSON `{"channel": ..., "thread": ...?}`; an
/// unparseable or thread-less ctx simply omits the thread) then the
/// answer markdown.
fn answer_notification_body(q: &ForemanQuestion, text: &str) -> String {
    let mut head = format!("> Re: question #{} from {}", q.id, q.actor);
    if let Some(thread) = ctx_thread_id(&q.ctx) {
        head.push_str(&format!(" (thread {thread})"));
    }
    format!("{head}\n\n{text}")
}

/// The thread id from the question's ctx JSON (the bridge's shape),
/// `None` when the ctx is not JSON or carries no thread.
fn ctx_thread_id(ctx: &str) -> Option<String> {
    let value: Value = serde_json::from_str(ctx).ok()?;
    let thread = value.get("thread")?.as_str()?.trim();
    (!thread.is_empty()).then(|| thread.to_string())
}

/// The production Q&A runner: one-shot omp containers with the SAME
/// foreman-pinned spec shape as the diagnosis runner ([`diagnosis_spec`]
/// reused — no repo, github-only network, exactly one `runtime_llm`
/// egress, no token), the `prompts/foreman_answer.md` role, prose
/// output (no verdict parse — the final message IS the answer). Built
/// watcher-side from the env ladder ([`Self::from_env`]); the run
/// counter names the containers `factory-foreman-qa-<n>` (the sequence
/// is process-local; `--rm` owns cleanup).
pub struct OmpQaRunner {
    pub traces_dir: PathBuf,
    pub runner_image: String,
    pub timeout_secs: u64,
    pub prompts_dir: PathBuf,
    /// `host[:port]` of the runtime model endpoint (from
    /// `FACTORY_LLM_API_BASE`, scheme/path stripped) — the ONE
    /// `runtime_llm` egress destination of every Q&A launch.
    pub llm_endpoint: String,
    run_seq: AtomicU64,
}

impl OmpQaRunner {
    /// Build from the env ladder — the SAME knobs as the diagnosis
    /// runner (`FACTORY_TRACES_DIR`, `FACTORY_FOREMAN_RUNNER_IMAGE`,
    /// `FACTORY_FOREMAN_DIAG_TIMEOUT_SECS`, `FACTORY_PROMPTS_DIR`; the
    /// timeout knob is shared: a Q&A run is the same bounded
    /// investigation shape). `FACTORY_LLM_API_BASE` is REQUIRED: a
    /// Q&A container without a model endpoint is a dead run — the
    /// caller degrades Q&A to store-first-only on this error (announced
    /// once), it does not launch blind.
    pub fn from_env() -> Result<Self, crate::watcher::ForemanError> {
        let llm_endpoint = llm_host_port(
            &std::env::var("FACTORY_LLM_API_BASE").unwrap_or_default(),
        )
        .ok_or_else(|| {
            crate::watcher::ForemanError::Diagnosis(
                "FACTORY_LLM_API_BASE is unset or empty: Q&A needs the runtime model endpoint"
                    .to_string(),
            )
        })?;
        let traces_dir = env_path(
            "FACTORY_TRACES_DIR",
            &["/var/lib/factory/traces", "factory-traces"],
            "factory-traces",
        );
        // Sibling launches resolve bind sources on the HOST: a relative
        // traces dir would reach docker as a volume name, so pin it
        // absolute here (the CLI's cmd_run discipline).
        let traces_dir = match std::path::absolute(&traces_dir) {
            Ok(p) => p,
            Err(e) => {
                return Err(crate::watcher::ForemanError::Diagnosis(format!(
                    "traces dir {}: {e}",
                    traces_dir.display()
                )))
            }
        };
        let runner_image = nonempty_env("FACTORY_FOREMAN_RUNNER_IMAGE")
            .unwrap_or_else(|| DEFAULT_RUNNER_IMAGE.to_string());
        let timeout_secs = std::env::var("FACTORY_FOREMAN_DIAG_TIMEOUT_SECS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|v| *v > 0)
            .unwrap_or(DEFAULT_DIAG_TIMEOUT_SECS);
        let prompts_dir = env_path(
            "FACTORY_PROMPTS_DIR",
            &["/opt/factory/prompts", "prompts"],
            "/opt/factory/prompts",
        );
        Ok(Self {
            traces_dir,
            runner_image,
            timeout_secs,
            prompts_dir,
            llm_endpoint,
            run_seq: AtomicU64::new(0),
        })
    }

    /// One Q&A run: role spec + question context → staged scratch →
    /// gated spec → container → redacted trace → answer text. Every
    /// failure path is a [`QaFailure`] (the stage records it and moves
    /// on; the question stays pending); the trace is written before any
    /// interpretation. The run gate (`parse_run_output`) applies: the
    /// last assistant message must end `stopReason: stop` — and its
    /// text IS the answer (no verdict parse). An empty answer is a
    /// failure (there is nothing to deliver).
    pub fn answer_run(&self, ctx: &QaContext) -> Result<QaOutcome, QaFailure> {
        let seq = self.run_seq.fetch_add(1, Ordering::Relaxed) + 1;
        let run_id = format!("factory-foreman-qa-{seq}");
        // The role spec IS the answer contract (prompts/foreman_answer.md):
        // missing = failed run, loud.
        let role_path = self.prompts_dir.join("foreman_answer.md");
        let role = std::fs::read_to_string(&role_path)
            .map_err(|e| QaFailure::new(format!("role prompt {}: {e}", role_path.display())))?;
        let prompt = format!("{role}\n\n## Question context\n\n{}", ctx.prompt);

        // Per-run omp staging (issue #38 discipline) — the diagnosis
        // layer's staging, reused verbatim.
        let base = omp_state_base(&self.traces_dir);
        let scratch = stage_omp_scratch(&run_id, &base)?;

        let spec = diagnosis_spec(
            &self.runner_image,
            &self.llm_endpoint,
            self.timeout_secs,
            &scratch,
            &prompt,
            &run_id,
        );
        // The gate runs BEFORE the launch is even attempted (the
        // diagnosis runner's discipline: a violation is a recorded run
        // failure, not a docker error).
        let violations = factory_exec::spec_violations(&spec);
        if !violations.is_empty() {
            return Err(QaFailure::new(format!("launch rejected: {violations:?}")));
        }
        let started = Instant::now();
        let exec =
            DockerSandbox::run(&spec, None).map_err(|e| QaFailure::new(format!("docker: {e}")))?;
        // Redact→write BEFORE interpretation: raw bytes never reach
        // disk. A trace that cannot be written fails the run.
        let trace_path =
            write_redacted_trace(&self.traces_dir, &run_id, &exec.stdout, &exec.stderr)
                .map_err(|e| QaFailure::new(format!("trace: {e}")))?;
        let usage = to_budget_usage(
            &factory_agent::extract_run_usage(&exec.stdout),
            started.elapsed(),
        );
        if exec.exit_code != 0 {
            return Err(QaFailure {
                error: format!("exit {}: {}", exec.exit_code, failure_tail(&exec)),
                trace_path: Some(trace_path),
            });
        }
        let final_text =
            factory_agent::parse_run_output(&exec.stdout, &exec.stderr).map_err(|e| QaFailure {
                error: format!("{e}"),
                trace_path: Some(trace_path.clone()),
            })?;
        let text = final_text.trim();
        if text.is_empty() {
            return Err(QaFailure {
                error: "empty answer: the final assistant message carried no text".to_string(),
                trace_path: Some(trace_path),
            });
        }
        Ok(QaOutcome {
            text: text.to_string(),
            usage,
            trace_path: Some(trace_path),
        })
    }
}

impl QaRunner for OmpQaRunner {
    fn answer(&self, ctx: &QaContext) -> Result<QaOutcome, QaFailure> {
        self.answer_run(ctx)
    }
}

/// Test kit: the fake Q&A runner (the [`FakeRunner`](crate::clustering::testkit::FakeRunner)
/// discipline — a canned answer behind the same trait, hermetic, no
/// docker) shared by the qa and watcher test modules.
#[cfg(test)]
pub mod testkit {
    use super::*;
    use std::sync::Mutex;

    /// A canned-answer runner: every run returns the same text + token
    /// count, or a failure for the question texts in `fail_texts` (a
    /// failing question never kills a tick — tests pin that). Records
    /// the last context for prompt assertions.
    pub struct FakeQaRunner {
        pub text: String,
        pub tokens: u64,
        pub fail_texts: Vec<String>,
        pub calls: AtomicU64,
        pub last_ctx: Mutex<Option<QaContext>>,
    }

    impl FakeQaRunner {
        pub fn new(text: &str) -> Self {
            Self {
                text: text.to_string(),
                tokens: 1_000,
                fail_texts: Vec::new(),
                calls: AtomicU64::new(0),
                last_ctx: Mutex::new(None),
            }
        }
        pub fn tokens(mut self, tokens: u64) -> Self {
            self.tokens = tokens;
            self
        }
        pub fn fail_on(mut self, text: &str) -> Self {
            self.fail_texts.push(text.to_string());
            self
        }
        pub fn call_count(&self) -> u64 {
            self.calls.load(Ordering::Relaxed)
        }
        pub fn last_ctx(&self) -> Option<QaContext> {
            self.last_ctx.lock().expect("qa fake ctx lock").clone()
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

    impl QaRunner for FakeQaRunner {
        fn answer(&self, ctx: &QaContext) -> Result<QaOutcome, QaFailure> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            *self.last_ctx.lock().expect("qa fake ctx lock") = Some(ctx.clone());
            if self.fail_texts.iter().any(|t| t == &ctx.question_text) {
                return Err(QaFailure::new(format!(
                    "fake failure for {}",
                    ctx.question_text
                )));
            }
            Ok(QaOutcome {
                text: self.text.clone(),
                usage: usage(self.tokens),
                trace_path: None,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::qa::testkit::{usage as fake_usage, FakeQaRunner};
    use factory_core::event::{EscalationReason, TaskEvent};
    use factory_core::tier::RiskTier;
    use factory_store::{RunStatusName, NOTIFY_FOREMAN_ANSWER};
    use std::path::PathBuf;

    /// Throwaway db with a unique name (the watcher test idiom).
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
                "factory-foreman-qa-test-{tag}-{}-{nanos}-{}.sqlite3",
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

    /// Seed a task driven to `Escalated` with an escalation row (the
    /// watcher test's seed path: plan → approval → park).
    fn seed_parked(store: &Store, prompt: &str, repo: &str) -> u64 {
        let id = store.create_task(prompt, repo).expect("create task");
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
                    .record(id, ev, &format!("qa-seed-{id}-{i}"))
                    .expect("record"),
                "step {i}"
            );
        }
        store
            .write_escalation(id, "results_gate", "spend cap hit, no PR")
            .expect("escalation row");
        id
    }

    /// Seed one finished run row (the store's run funnel).
    fn seed_run(store: &Store, task_id: u64, run_id: &str, attempt: u64, role: &str, tokens: i64) {
        store
            .start_run(task_id, run_id, attempt, role)
            .expect("start run");
        store
            .finish_run(
                run_id,
                RunStatusName::Completed,
                None,
                None,
                Some(tokens),
                Some(2),
            )
            .expect("finish run");
    }

    /// Record one pending question.
    fn ask(
        store: &Store,
        actor: &str,
        surface: &str,
        text: &str,
        task_id: Option<u64>,
        ctx: &str,
    ) -> u64 {
        store
            .foreman_record_question(actor, surface, task_id, text, ctx)
            .expect("question")
    }

    /// Fetch the recorded question row by id — the pinned fns take the
    /// row, `ask` returns the id.
    fn qrow(store: &Store, id: u64) -> ForemanQuestion {
        store
            .foreman_pending_questions(1000)
            .expect("questions")
            .into_iter()
            .find(|r| r.id == id)
            .expect("question row")
    }

    /// Seed `n` recorded diagnosis rows (kind `cluster` — the §10
    /// budget counts every recorded row, any kind), driving the daily
    /// cap from the other side of the shared pool.
    fn seed_budget(store: &Store, n: u64) {
        for i in 0..n {
            store
                .foreman_record_diagnosis(
                    None,
                    None,
                    "cluster",
                    &format!("{{\"ok\":true,\"over_cap\":false,\"seed\":{i}}}"),
                    &usage_row_json(&fake_usage(0)),
                    None,
                )
                .expect("diagnosis row");
        }
    }

    const ALL_TIME: &str = "1970-01-01T00:00:00Z";

    #[test]
    fn qa_record_envelope_shapes() {
        assert_eq!(
            QaRecord::ok().to_row_json(),
            "{\"ok\":true,\"over_cap\":false}"
        );
        assert_eq!(
            QaRecord::over_cap().to_row_json(),
            "{\"ok\":true,\"over_cap\":true}"
        );
        assert_eq!(
            QaRecord::failed("boom").to_row_json(),
            "{\"ok\":false,\"error\":\"boom\",\"over_cap\":false}"
        );
        // The envelope round-trips (the store row is JSON).
        let back: QaRecord = serde_json::from_str(&QaRecord::failed("boom").to_row_json()).unwrap();
        assert!(!back.ok);
        assert_eq!(back.error.as_deref(), Some("boom"));
    }

    #[test]
    fn mentioned_task_id_scans_word_bounded_digits() {
        assert_eq!(mentioned_task_id("why is task 65 parked?"), Some(65));
        assert_eq!(mentioned_task_id("no digits here"), None);
        // Inside a longer word-char run: no boundary, no match — and
        // the scan continues after the run.
        assert_eq!(mentioned_task_id("task_65"), None);
        assert_eq!(mentioned_task_id("abc123def 456"), Some(456));
        // "1" is word-adjacent (after 'v'), "2" is boundary-clean.
        assert_eq!(mentioned_task_id("v1.2"), Some(2));
        // Leading zeros parse; an overflowing run ends the search.
        assert_eq!(mentioned_task_id("task 007"), Some(7));
        assert_eq!(mentioned_task_id("99999999999999999999999"), None);
    }

    #[test]
    fn is_state_question_substring_rules() {
        assert!(is_state_question("what state is task 7 in"));
        assert!(is_state_question("Where is task 7?"), "case-insensitive");
        assert!(is_state_question("what happened to task 7"));
        assert!(is_state_question("what was tried on task 7"));
        assert!(is_state_question("is task 7 parked"));
        assert!(is_state_question("task 7 status please"));
        assert!(!is_state_question("why did task 7 fail"));
        assert!(!is_state_question("explain the plan for task 7"));
    }

    #[test]
    fn store_first_candidate_gate() {
        let db = TempDb::new("qa-gate");
        let store = db.open();
        let id = seed_parked(&store, "parked work", "factory");
        // State question + open mentioned task → the cheap path.
        let q = ask(
            &store,
            "cli:ops",
            "cli",
            &format!("what state is task {id} in?"),
            None,
            "",
        );
        assert_eq!(
            store_first_candidate(&store, &qrow(&store, q)).expect("gate"),
            Some(id)
        );
        // Non-state question about the same task → the agent path.
        let q = ask(
            &store,
            "cli:ops",
            "cli",
            &format!("why did task {id} fail?"),
            None,
            "",
        );
        assert_eq!(
            store_first_candidate(&store, &qrow(&store, q)).expect("gate"),
            None
        );
        // State question, unknown task id → the agent path.
        let q = ask(
            &store,
            "cli:ops",
            "cli",
            "what state is task 999999 in?",
            None,
            "",
        );
        assert_eq!(
            store_first_candidate(&store, &qrow(&store, q)).expect("gate"),
            None
        );
        // State question, no mention → the agent path.
        let q = ask(
            &store,
            "cli:ops",
            "cli",
            "what is the fleet state?",
            None,
            "",
        );
        assert_eq!(
            store_first_candidate(&store, &qrow(&store, q)).expect("gate"),
            None
        );
    }

    #[test]
    fn store_first_answer_cites_state_escalation_and_counts() {
        let db = TempDb::new("qa-store-answer");
        let store = db.open();
        let id = seed_parked(&store, "parked work", "factory");
        seed_run(
            &store,
            id,
            &format!("factory-task{id}-implementer-1"),
            1,
            "implementer",
            500,
        );
        let q = ask(
            &store,
            "discord:42",
            "discord",
            &format!("what state is task {id} in?"),
            Some(id),
            r#"{"channel":"99","thread":"4321"}"#,
        );
        let now = Utc::now();
        let text = store_first_answer(&store, id, now).expect("store answer");
        // The pinned fact set, cited by event/run id.
        assert!(text.contains("Escalated"), "{text}");
        assert!(
            text.contains("results_gate: spend cap hit, no PR"),
            "{text}"
        );
        assert!(text.contains("Tokens spent: 500"), "{text}");
        assert!(
            text.contains("Runs: 1 total, 1 implementer round(s)"),
            "{text}"
        );
        assert!(
            text.contains(&format!("factory-task{id}-implementer-1")),
            "{text}"
        );
        assert!(text.contains("hours in state: ≥"), "{text}");
        assert!(text.contains("event #"), "{text}");
        // The stage delivers it: answer row (source "store") + the
        // notification with the reference line + thread as text.
        let mut buf: Vec<u8> = Vec::new();
        let report = run_qa_stage(&store, None, now, &mut buf).expect("stage");
        assert_eq!(report.asked, 1);
        assert_eq!(report.answered_store, 1);
        assert_eq!(report.answered_agent, 0);
        let answers = store.foreman_answers_for(q).expect("answers");
        assert_eq!(answers.len(), 1);
        assert_eq!(answers[0].source, "store");
        assert_eq!(answers[0].text, text);
        let notes = store.pending_notifications(10).expect("notes");
        let note = notes
            .iter()
            .find(|n| n.kind == NOTIFY_FOREMAN_ANSWER)
            .expect("answer notification");
        assert_eq!(note.task_id, id, "task_id_from_question");
        assert_eq!(note.repo, "factory");
        assert!(
            note.body.starts_with(&format!(
                "> Re: question #{q} from discord:42 (thread 4321)"
            )),
            "{}",
            note.body
        );
        assert!(note.body.contains("Escalated"), "{}", note.body);
        // The question left the pending list.
        assert!(store
            .foreman_pending_questions(10)
            .expect("pending")
            .is_empty());
    }

    #[test]
    fn agent_path_for_non_state_and_unknown_task_questions() {
        let db = TempDb::new("qa-agent");
        let store = db.open();
        let id = seed_parked(&store, "parked work", "factory");
        // Non-state question mentioning an unknown task → agent.
        let q1 = ask(
            &store,
            "cli:ops",
            "cli",
            "why did task 999999 fail?",
            None,
            "",
        );
        // State question but unknown task id → agent (the gate failed).
        let q2 = ask(
            &store,
            "cli:ops",
            "cli",
            "what state is task 999998 in?",
            None,
            "",
        );
        // State question + open task → store-first (no runner needed).
        let _q3 = ask(
            &store,
            "cli:ops",
            "cli",
            &format!("what state is task {id} in?"),
            None,
            "",
        );
        let fake = FakeQaRunner::new("The logs support: task 999999 does not exist (fleet scope).");
        let mut buf: Vec<u8> = Vec::new();
        let report = run_qa_stage(&store, Some(&fake), Utc::now(), &mut buf).expect("stage");
        assert_eq!(report.asked, 3);
        assert_eq!(report.answered_store, 1);
        assert_eq!(report.answered_agent, 2);
        assert_eq!(report.failed, 0);
        assert_eq!(report.deferred, 0);
        assert_eq!(
            fake.call_count(),
            2,
            "the store-first question skipped the runner"
        );
        for qid in [q1, q2] {
            let answers = store.foreman_answers_for(qid).expect("answers");
            assert_eq!(answers.len(), 1);
            assert_eq!(answers[0].source, "agent");
        }
        // The agent contexts are fleet-scoped (no existing task).
        let ctx = fake.last_ctx().expect("last ctx");
        assert_eq!(ctx.task_id, None);
        assert!(ctx.prompt.contains("fleet summary"), "{}", ctx.prompt);
        assert!(ctx.prompt.contains("question #"), "{}", ctx.prompt);
    }

    #[test]
    fn agent_context_scopes_to_a_mentioned_existing_task() {
        let db = TempDb::new("qa-scope");
        let store = db.open();
        let id = seed_parked(&store, "parked work", "acme/widgets");
        // Non-state question mentioning the task → task-scoped context.
        let q = ask(
            &store,
            "cli:ops",
            "cli",
            &format!("why did task {id} fail?"),
            None,
            "",
        );
        let scoped = scoped_task(&store, &qrow(&store, q)).expect("scoped");
        assert_eq!(scoped, Some(id));
        let ctx = build_qa_context(&store, &qrow(&store, q), scoped).expect("context");
        assert_eq!(ctx.task_id, Some(id));
        assert!(
            ctx.prompt.contains(&format!("## task {id}")),
            "{}",
            ctx.prompt
        );
        assert!(ctx.prompt.contains("event log"), "{}", ctx.prompt);
        assert!(ctx.prompt.contains("legal reconciliation actions"));
        assert!(ctx.prompt.contains("merge-confirm"));
        // The question row's own task id scopes too (CLI --task style).
        let q2 = ask(&store, "cli:ops", "cli", "why did this fail?", Some(id), "");
        assert_eq!(
            scoped_task(&store, &qrow(&store, q2)).expect("scoped"),
            Some(id)
        );
    }

    #[test]
    fn terminal_action_answer_is_replaced_with_human_reconciliation() {
        let db = TempDb::new("qa-terminal-action");
        let store = db.open();
        let id = seed_parked(&store, "parked work", "factory");
        store
            .write_escalation(
                id,
                "factory_merge_guard",
                "merged PR needs owner reconciliation",
            )
            .expect("merge guard escalation");
        store
            .record(id, &TaskEvent::CancelRequested, "cancel:terminal")
            .expect("cancel");
        assert_eq!(
            store.project(id).expect("project").state,
            TaskState::Cancelled
        );
        let q = ask(
            &store,
            "discord:42",
            "discord",
            "Resume and apply merge close out",
            Some(id),
            "",
        );
        let fake = FakeQaRunner::new("Resume task 49 and apply merge close out now.");
        let mut buf: Vec<u8> = Vec::new();
        let report = run_qa_stage(&store, Some(&fake), Utc::now(), &mut buf).expect("stage");
        assert_eq!(report.answered_agent, 1);
        assert_eq!(report.answered_store, 0);
        assert_eq!(fake.call_count(), 1);
        let answers = store.foreman_answers_for(q).expect("answers");
        assert_eq!(answers.len(), 1);
        assert_eq!(answers[0].source, ANSWER_SOURCE_STORE);
        assert!(answers[0].text.contains("Human reconciliation required"));
        assert!(answers[0].text.contains("Cancelled"));
        assert!(!answers[0].text.to_ascii_lowercase().contains("resume"));
        assert!(!answers[0].text.to_ascii_lowercase().contains("apply"));
        assert!(fake
            .last_ctx()
            .expect("context")
            .prompt
            .contains("Human reconciliation required"));
        assert!(!store
            .replay(id)
            .expect("replay")
            .iter()
            .any(|r| matches!(r.event, TaskEvent::PrMergedConfirmed { .. })));
    }

    #[test]
    fn agent_answer_cannot_recommend_a_verb_outside_current_state() {
        let db = TempDb::new("qa-illegal-verb");
        let store = db.open();
        let id = seed_parked(&store, "parked work", "factory");
        let q = ask(
            &store,
            "cli:ops",
            "cli",
            &format!("why did task {id} fail?"),
            Some(id),
            "",
        );
        let fake = FakeQaRunner::new("Next step: takeover the task and drive it by hand.");
        let mut buf: Vec<u8> = Vec::new();
        let report = run_qa_stage(&store, Some(&fake), Utc::now(), &mut buf).expect("stage");
        assert_eq!(report.answered_agent, 1);
        let answers = store.foreman_answers_for(q).expect("answers");
        assert_eq!(answers[0].source, ANSWER_SOURCE_STORE);
        assert!(answers[0].text.contains("Legal reconciliation verbs"));
        assert!(answers[0].text.contains("merge-confirm"));
        assert!(!answers[0].text.to_ascii_lowercase().contains("takeover"));
    }

    #[test]
    fn budget_cap_defers_agent_questions_with_one_voice_line() {
        let db = TempDb::new("qa-cap");
        let store = db.open();
        // The shared cap: 20 cluster diagnosis rows exhaust the pool.
        seed_budget(&store, 20);
        let q = ask(
            &store,
            "cli:ops",
            "cli",
            "why is this fleet weird?",
            None,
            "",
        );
        let fake = FakeQaRunner::new("unused");
        let mut buf: Vec<u8> = Vec::new();
        let report = run_qa_stage(&store, Some(&fake), Utc::now(), &mut buf).expect("stage");
        assert_eq!(report.asked, 1);
        assert_eq!(report.deferred, 1);
        assert_eq!(report.answered_agent, 0);
        assert_eq!(fake.call_count(), 0, "the cap gates BEFORE dispatch");
        // The question stays pending; ONE voice line, no spam.
        assert_eq!(
            store.foreman_pending_questions(10).expect("pending").len(),
            1
        );
        let text = String::from_utf8(buf).expect("utf8");
        assert_eq!(
            text.lines().filter(|l| l.contains("deferred")).count(),
            1,
            "{text}"
        );
        assert!(text.contains("daily budget exhausted"), "{text}");
        assert!(store
            .foreman_pending_questions(10)
            .expect("pending")
            .iter()
            .any(|p| p.id == q));
    }

    #[test]
    fn no_runner_defers_agent_questions_store_first_still_answers() {
        let db = TempDb::new("qa-norunner");
        let store = db.open();
        let id = seed_parked(&store, "parked work", "factory");
        let q_agent = ask(
            &store,
            "cli:ops",
            "cli",
            "why is this fleet weird?",
            None,
            "",
        );
        let q_store = ask(
            &store,
            "cli:ops",
            "cli",
            &format!("what state is task {id} in?"),
            None,
            "",
        );
        let mut buf: Vec<u8> = Vec::new();
        let report = run_qa_stage(&store, None, Utc::now(), &mut buf).expect("stage");
        assert_eq!(report.answered_store, 1, "the cheap path needs no runner");
        assert_eq!(report.deferred, 1);
        let text = String::from_utf8(buf).expect("utf8");
        assert!(text.contains("no runner wired"), "{text}");
        assert_eq!(
            store.foreman_pending_questions(10).expect("pending").len(),
            1
        );
        assert!(store
            .foreman_pending_questions(10)
            .expect("pending")
            .iter()
            .any(|p| p.id == q_agent));
        assert!(
            !store
                .foreman_pending_questions(10)
                .expect("pending")
                .iter()
                .any(|p| p.id == q_store),
            "the store-first question left the pending list"
        );
    }

    #[test]
    fn shared_budget_counts_cluster_rows_and_stage_runs_together() {
        let db = TempDb::new("qa-shared");
        let store = db.open();
        // 19 of the 20 runs pre-spent on CLUSTER diagnoses: one agent
        // question dispatches, the next defers (the cap is shared).
        seed_budget(&store, 19);
        let q1 = ask(&store, "cli:ops", "cli", "first question here", None, "");
        let q2 = ask(&store, "cli:ops", "cli", "second question here", None, "");
        let fake = FakeQaRunner::new("an answer");
        let mut buf: Vec<u8> = Vec::new();
        let report = run_qa_stage(&store, Some(&fake), Utc::now(), &mut buf).expect("stage");
        assert_eq!(report.answered_agent, 1, "{q1} answered, budget hit 20");
        assert_eq!(report.deferred, 1, "{q2} deferred at the cap");
        assert_eq!(fake.call_count(), 1);
        // Both qa rows + the 19 cluster rows = 20 recorded runs today.
        assert_eq!(
            store
                .foreman_diagnosis_count_since(ALL_TIME)
                .expect("count"),
            20
        );
    }

    #[test]
    fn over_cap_run_recorded_and_answer_not_delivered() {
        let db = TempDb::new("qa-overcap");
        let store = db.open();
        let q = ask(
            &store,
            "cli:ops",
            "cli",
            "why is this fleet weird?",
            None,
            "",
        );
        let fake = FakeQaRunner::new("a very expensive answer").tokens(TOKEN_CAP_PER_RUN + 1);
        let mut buf: Vec<u8> = Vec::new();
        let report = run_qa_stage(&store, Some(&fake), Utc::now(), &mut buf).expect("stage");
        // Attempted + recorded, but NOT delivered: the question stays
        // pending, no answer row, no notification.
        assert_eq!(report.failed, 1);
        assert_eq!(report.answered_agent, 0);
        assert_eq!(store.foreman_answers_for(q).expect("answers").len(), 0);
        assert!(store
            .foreman_pending_questions(10)
            .expect("pending")
            .iter()
            .any(|p| p.id == q));
        assert!(store.pending_notifications(10).expect("notes").is_empty());
        assert_eq!(
            store
                .foreman_diagnosis_count_since(ALL_TIME)
                .expect("count"),
            1,
            "the over-cap run still counts against the budget"
        );
        let text = String::from_utf8(buf).expect("utf8");
        assert!(text.contains("over the per-run token cap"), "{text}");
    }

    #[test]
    fn failed_run_keeps_pending_and_records() {
        let db = TempDb::new("qa-fail");
        let store = db.open();
        let text = "why is this fleet weird?";
        let q = ask(&store, "cli:ops", "cli", text, None, "");
        let fake = FakeQaRunner::new("unused").fail_on(text);
        let mut buf: Vec<u8> = Vec::new();
        let report = run_qa_stage(&store, Some(&fake), Utc::now(), &mut buf).expect("stage");
        assert_eq!(report.failed, 1);
        // Pending (retried next tick, budget-counted) + failure recorded.
        assert!(store
            .foreman_pending_questions(10)
            .expect("pending")
            .iter()
            .any(|p| p.id == q));
        assert_eq!(store.foreman_answers_for(q).expect("answers").len(), 0);
        assert!(store.pending_notifications(10).expect("notes").is_empty());
        assert_eq!(
            store
                .foreman_diagnosis_count_since(ALL_TIME)
                .expect("count"),
            1
        );
        let out = String::from_utf8(buf).expect("utf8");
        assert!(out.contains("agent run failed"), "{out}");
    }

    #[test]
    fn stage_report_counts_every_bucket() {
        let db = TempDb::new("qa-report");
        let store = db.open();
        let id = seed_parked(&store, "parked work", "factory");
        // 18 of the 20 runs pre-spent: q1 store-first (no run), q2 agent
        // ok (18→19), q3 agent fail (19→20), q4 deferred at the cap.
        seed_budget(&store, 18);
        let text_fail = "third question fails";
        let q1 = ask(
            &store,
            "cli:ops",
            "cli",
            &format!("what state is task {id} in?"),
            None,
            "",
        );
        let q2 = ask(&store, "cli:ops", "cli", "second question here", None, "");
        let q3 = ask(&store, "cli:ops", "cli", text_fail, None, "");
        let q4 = ask(&store, "cli:ops", "cli", "fourth question here", None, "");
        let fake = FakeQaRunner::new("an answer").fail_on(text_fail);
        let mut buf: Vec<u8> = Vec::new();
        let report = run_qa_stage(&store, Some(&fake), Utc::now(), &mut buf).expect("stage");
        assert_eq!(report.asked, 4);
        assert_eq!(report.answered_store, 1);
        assert_eq!(report.answered_agent, 1);
        assert_eq!(report.failed, 1);
        assert_eq!(report.deferred, 1);
        for qid in [q1, q2] {
            assert_eq!(store.foreman_answers_for(qid).expect("answers").len(), 1);
        }
        assert_eq!(store.foreman_answers_for(q3).expect("answers").len(), 0);
        assert_eq!(store.foreman_answers_for(q4).expect("answers").len(), 0);
    }

    #[test]
    fn per_question_error_isolation_and_store_error_surface() {
        let db = TempDb::new("qa-isolation");
        let store = db.open();
        // A failing run never kills the stage: the next question is
        // still answered.
        let fail_text = "first question fails";
        let _q1 = ask(&store, "cli:ops", "cli", fail_text, None, "");
        let q2 = ask(&store, "cli:ops", "cli", "second question here", None, "");
        let fake = FakeQaRunner::new("an answer").fail_on(fail_text);
        let mut buf: Vec<u8> = Vec::new();
        let report = run_qa_stage(&store, Some(&fake), Utc::now(), &mut buf).expect("stage");
        assert_eq!(report.failed, 1);
        assert_eq!(report.answered_agent, 1);
        assert_eq!(fake.call_count(), 2);
        assert_eq!(store.foreman_answers_for(q2).expect("answers").len(), 1);
        // The store-error surface the stage isolates: a store-first
        // answer for a task id that does not exist errors (the gate
        // never passes one through — this pins the error shape).
        assert!(store_first_answer(&store, 999999, Utc::now()).is_err());
    }

    #[test]
    fn notification_routing_and_thread_reference_shapes() {
        let db = TempDb::new("qa-routing");
        let store = db.open();
        let id = seed_parked(&store, "parked work", "acme/widgets");
        // Row task_id set → routed to the task (+ its repo); thread as
        // text in the reference line.
        let q1 = ask(
            &store,
            "discord:42",
            "discord",
            &format!("what state is task {id} in?"),
            Some(id),
            r#"{"channel":"99","thread":"4321"}"#,
        );
        // No row task_id (CLI style, mention in text) → task_id 0,
        // ctx fallback "factory"; non-JSON ctx → no thread reference.
        let q2 = ask(
            &store,
            "cli:ops",
            "cli",
            &format!("what state is task {id} in?"),
            None,
            "channel:99/thread:100",
        );
        let mut buf: Vec<u8> = Vec::new();
        let report = run_qa_stage(&store, None, Utc::now(), &mut buf).expect("stage");
        assert_eq!(report.answered_store, 2);
        let notes = store.pending_notifications(10).expect("notes");
        let n1 = notes
            .iter()
            .find(|n| n.body.contains(&format!("#{}", q1)))
            .expect("note for q1");
        assert_eq!(n1.task_id, id);
        assert_eq!(n1.repo, "acme/widgets");
        assert!(
            n1.body.contains("(thread 4321)"),
            "thread id as text: {}",
            n1.body
        );
        let n2 = notes
            .iter()
            .find(|n| n.body.contains(&format!("#{}", q2)))
            .expect("note for q2");
        assert_eq!(n2.task_id, 0, "task_id_from_question: the row column");
        assert_eq!(n2.repo, "factory", "ctx fallback");
        assert!(
            !n2.body.contains("(thread"),
            "non-JSON ctx carries no thread: {}",
            n2.body
        );
        assert!(
            n2.body
                .starts_with(&format!("> Re: question #{q2} from cli:ops\n")),
            "{}",
            n2.body
        );
    }
}
