# 12A — Orchestration and Recovery

How the daemon turns the event log into state, work, and recovery. Enforcement code:
`crates/factory-store/src/lib.rs` (log, projection, leases, traces), `crates/factory-core/src/event.rs` (vocabulary),
`crates/factory-core/src/state.rs` (`apply`, `TaskState`, `MAX_REVIEW_ROUNDS`), `crates/factory-core/src/budget.rs`
(`Budget`, `Usage`, `CLEANUP_RESERVE_CENTS`), `crates/factory-orchestrator` (worker loop, recovery, cancellation),
`crates/factory-exec` (container lifecycle, see `docs/specs/11A-execution-security.md`).
Verification rules that consume these events: `docs/specs/8A-verification-contracts.md`.

## 1. Source of truth: the append-only event log

`factory-store`'s `DDL_TASK_EVENTS`:

```sql
CREATE TABLE IF NOT EXISTS task_events (
    seq        INTEGER PRIMARY KEY AUTOINCREMENT,
    task_id    INTEGER NOT NULL,
    dedup_key  TEXT    NOT NULL UNIQUE,
    at         TEXT    NOT NULL,
    event      TEXT    NOT NULL
);
```

- `task_events` is **append-only**: no UPDATE, no DELETE, forever. `event` is the serde JSON of
  `factory_core::event::TaskEvent` (`#[serde(tag = "kind", rename_all = "snake_case")]`); the kind names are stable
  wire format — stored in this table and exported to the Laya dataset, so renames are migrations, not refactors.
- The task's current state is the projection `Task { state, asked_from, pre_escalation, pre_takeover, review_round }`
  produced by the pure function `factory_core::state::apply(task, event) -> Result<Task, TransitionError>`, total
  over (projection, event), never doing IO. **Agents never call it; deterministic code owns every transition.**
- The event insert and the projection update run in the **same SQLite transaction** (WAL mode, rusqlite bundled).
  A crash between them cannot exist: replaying any prefix of `task_events` yields the stored projection exactly, so
  `factory status` and recovery read the same truth. Full-text artifacts (plan bodies, escalation summaries) are
  rows beside the events, never only on the branch.
- `TaskState` (the only states that exist): `Received, Planning, AwaitingAnswer, AwaitingPlanApproval, Approved,
  Implementing, PrOpen, ChecksAndReview, AwaitingMerge, Escalated, HumanTakeover, Merged, Cancelled, Rejected`.
  Terminal per `TaskState::is_terminal()`: `Merged | Cancelled | Rejected` — `apply` rejects every event in a
  terminal state (`TransitionError::Terminal`), with one documented exception pair: the two Merged-only no-ops
  `OutcomeRegression` and `FollowUpProposed` (§2) stay legal from `Merged` and never un-close the row;
  follow-up work is a new task.

## 2. Event vocabulary

One line of operational semantics each; the state effect is exactly what `apply` implements.

| Event | Semantics |
| --- | --- |
| `TaskCreated { prompt, repo }` | Row created; projection `Received`. The prompt and repo id live here, not only in memory. |
| `PlanningStarted { run_id }` | Planner run dispatched in its container; `Received → Planning`. |
| `AskPending { run_id }` | An agent needs human input; legal from `Planning`/`Implementing`/`PrOpen`/`ChecksAndReview`; parks in `AwaitingAnswer`, origin saved in `asked_from`. |
| `Answered { actor }` | Human answered in terminal Q&A; returns to `asked_from` (missing origin ⇒ `TransitionError::MissingOrigin`). |
| `PlanGenerated { plan_version_id, hash, tier }` | Planner emitted plan version vN; `Planning → AwaitingPlanApproval`; during `AwaitingPlanApproval` a new version replaces the stale pending one (scope-drift re-planning, 8A §4). |
| `PlanApproved { plan_version_id, actor }` | Human approved `(id, hash)` binding; `AwaitingPlanApproval → Approved`. With `[settings] yolo_mode = true` the daemon records it itself (actor `yolo` — YOLO note below). |
| `PlanRejected { plan_version_id, actor }` | Human rejected the plan; `AwaitingPlanApproval → Rejected` (terminal). |
| `ChangesRequested { plan_version_id }` | Human wants a revised plan; `AwaitingPlanApproval → Planning`. |
| `WorktreeCreated { path }` | Worktree + task branch exist (idempotent creation, §7); `Approved` stays `Approved`. |
| `ImplementationStarted { run_id }` | Implementer run dispatched against the approved plan version; `Approved → Implementing`; in `Implementing` it records a new attempt (fix batch, CI-fix, or interrupted-run re-dispatch) without re-approval. |
| `ScopeDriftDetected { paths }` | `plan::scope_drift` found touched paths outside `scope_paths` (8A §4); `Implementing → AwaitingPlanApproval` — approval binding revoked for the delta. |
| `PrCreated { pr_number, head_sha }` | PR opened for the task branch; `Implementing → PrOpen`. |
| `PrUpdated { head_sha }` | New head SHA pushed; from `Implementing` (fix batch, CI fix): back to `PrOpen` so the head is watched again; otherwise state unchanged; supersedes every verdict recorded for older SHAs (8A §1). |
| `CiStarted { head_sha }` | Required checks observed running for that SHA; `PrOpen → ChecksAndReview`. |
| `CiCompleted { head_sha, green }` | Check outcome recorded for that exact SHA; state unchanged (the `MergeReadiness` projection absorbs it; 8A §3). |
| `ReviewStarted { head_sha }` | A review round began against the frozen SHA; `PrOpen → ChecksAndReview`, or from `ChecksAndReview` increments `review_round` (cap `MAX_REVIEW_ROUNDS`). |
| `FindingsConsolidated { head_sha, blocking }` | Round closed with `blocks()`-count `blocking` (8A §2): `0 → AwaitingMerge`; `>0` and `review_round >= MAX_REVIEW_ROUNDS → Escalated`; else `→ Implementing` (fix batch). |
| `AgentRunInterrupted { run_id, reason }` | A run died **without the task failing** (`InterruptReason`: `ProcessExit { code }`, `Signaled { signal }`, `Timeout`). State **unchanged**; recovery re-leases and retries (§4–5). |
| `LeaseExpired { previous_owner }` | Lease lapsed without heartbeat. State **unchanged**; resumable, never failure (§3). |
| `AgentRunFailed { run_id, kind }` | A run genuinely failed with `FailureKind` (§5): `Agent`/`Infrastructure` → state unchanged (retried in place); `Ci`/`Test` → `Implementing` (fix loop, budget-counted); `ReviewerDisagreement`/`SecurityEscalation`/`HumanRejection`/`BudgetExhaustion` → `Escalated` with `pre_escalation` saved. |
| `BudgetExhausted { budget }` | `Usage::first_exhausted` named a budget (`tokens`/`wall_clock_secs`/`agent_invocations`/`tool_calls`/`ci_reruns`/`pr_updates`/`review_rounds`/`dollars_cents`); from `Implementing`/`ChecksAndReview` → `Escalated`; the reserve then funds reporting (§10). **2026-12-09 (owner directive): hard caps disabled — the dispatch gates no longer fire this event; usage is tracked as a metric only; `budget_exhausted` returns None.** |
| `Escalated { reason }` | Parked for the human (`EscalationReason`: `LoopCap`, `BudgetCap`, `SecurityFinding`, `ScopeDriftUnresolved`, `ReviewerDisagreement`, `FactoryMergeGuard`, `InfraFault`, `PrClosedUnmerged`); origin saved in `pre_escalation`; escalation summary written (§10). On `Escalated`: state unchanged, reason recorded (8A §1.7 labels an apply-parked escalation after the fact). |
| `EscalationResume` | Human resolves the escalation by continuing: `Escalated → pre_escalation`. |
| `EscalationAbandon` | Human resolves the escalation by abandoning: `Escalated → Rejected`. |
| `PrMergedConfirmed { actor }` | Human confirms that a PR was already merged. Legal from every non-terminal state → `AwaitingMerge`; terminal states refuse it. The observer verifies the recorded PR head before any `Merged` closeout. |
| `HumanTakeover` | First-class takeover (8A §7, §9 below); legal from `Planning`/`AwaitingAnswer`/`Implementing`/`ChecksAndReview`/`AwaitingMerge`; origin saved in `pre_takeover`. |
| `AgentResume` | Hand back after takeover: `HumanTakeover → pre_takeover`; the new head SHA (if the human pushed) starts the next verification round (8A §1). |
| `Merged { sha }` | Human merged; `AwaitingMerge → Merged` (terminal); token revoked (11A §5), container removed. |
| `OutcomeRegression { observed_sha, summary }` | Post-merge outcome sensing (M5): a revert / follow-up fix / CI regression on the PR's touched files, observed within the repo's `outcome_watch_days` window (registry knob, default 7). One of the two Merged-only no-ops (with `FollowUpProposed`): a **no-op self-transition from `Merged`** — state unchanged, the task stays closed, never un-closed; illegal everywhere else. Feeds the Laya outcome labels (§1 exports the log). Dedup key `outcome:{task_id}:{observed_sha}` (§6). **Loop closing (gap 4):** every observation ALSO auto-creates one prioritized follow-up task for its source — `tasks.priority = 1`, `tasks.origin_task_id = source`, the partial UNIQUE index on `origin_task_id` keeping **at most ONE auto follow-up per source** (a second observation on the same source appends its event + packet as before but creates no task). The follow-up is a genesis `Received` row — the human plan-approval gate is its proposal state; its seed event rides the dedup key `followup:{source_task}:{observed_sha}` (§6, §7). |
| `FollowUpProposed { followup_task_id }` | The outcome loop's actuator record (gap 11): a human ran `factory followup` on this regressed task — the drafted proposal became task `followup_task_id`. One of the two Merged-only no-ops: a **no-op self-transition from `Merged`** — state unchanged, the regressed row stays closed; the follow-up rides as its own task through the existing pipeline (the daemon plans its `Received` row; plan approval and the merge gate stand). Dedup key `followup:{task_id}` — one proposal per regressed task (§6). |
| `CancelRequested` | Legal from **every** non-terminal state ⇒ `Cancelled` (terminal), bookkeeping fields cleared (§8). |

Invalid combinations (e.g. `PlanApproved` while `Implementing`) return `TransitionError::Invalid` and are recorded
as anomalies for `factory status`, never applied.

**YOLO mode (owner directive, `config/repos.toml` `[settings] yolo_mode`, 2026-12-16).**
When the flag is raised, plan approval is recorded by the daemon instead of a human:
the worker's walk approves rows parked `AwaitingPlanApproval` (actor `yolo`, the same
transactional path `factory approve` uses), and the interactive CLI skips its approval
prompt. The `(id, hash)` binding, the approvals row, and the event log are unchanged —
the audit trail simply names the mode. The flag is daemon-wide, off by default, and
re-read every tick (no restart); `factory status` prints the raised flag. What does NOT
change: security escalations still require a human ack (8A §5), merges stay human-only
(13A §5), and planner questions still park `AwaitingAnswer`.

A watched PR closed on GitHub without merging (`state: closed`, `merged_at: null`) is
neither a merge nor an open PR: the watch parks the row `Escalated { reason: PrClosedUnmerged }`
with a packet — reopen the PR (or replace it on the task branch) and `EscalationResume`
continues the watch; `EscalationAbandon` rejects. The park dedups per cycle
(`m3:pr_closed:{task}:{pr}:{cycle}`): a resume while the PR is still closed re-parks
under the next cycle key, so the board can never report `merge_ready` against a dead PR
(the task-4 failure this edge closes: 7 days of `merge_ready` against a PR closed on
GitHub, because `PrState` dropped the `state` field and the watch could not tell
closed from open). The daemon never merges; a human merges, on every repo.

A factory-repo merge is owner-gated. Without a human act the observer parks
`Escalated { FactoryMergeGuard }` under `m3:factory_merge_guard:<task>:<pr>` and
writes the `merge_confirm` packet once. `factory merge-confirm <task>` (or the
packet button) records `PrMergedConfirmed`; from any non-terminal state it enters
`AwaitingMerge`, and the next observation verifies the recorded head before the
guard consumes the marker and applies `merged_closeout`. A marker before the guard
key alone remains parked; a marker after the key, or a marker with no guard key,
allows closeout. Missing or mismatched heads defer loudly with no new events.
Terminal rows are never reopened. The foreman cannot record this act: every option
on a `factory_merge_guard` episode defers to the owner.

### What `factory export laya` ships (M5; round-1 finding 18)

One JSONL line per task: the full event log (the `Recorded` rows verbatim —
`seq`/`dedup_key`/`at` envelope around the event payload), the projected
state, plan versions, run rows, findings, verdicts, escalation summaries,
and the outcome labels above. Run rows also carry `duration_secs`
(2026-12-15, G12): the wall-clock seconds from `started_at` to `finished_at`
recorded at finish — unknown (null) for rows finished before this change and
for runs never finished. **Traces ship as REFERENCES, not bodies**: the
run rows carry `trace_path` — the path of the redacted trace file on the
daemon host (redacted at write time, 11A §6) — and the dataset itself
embeds the path, never the trace content. That is the deliberate reading of
the plan's "redacted traces" dataset member: a consumer that needs the raw
agent stdio follows the path on the host; the dataset stays one line per
task and never re-ships megabytes of scrubbed stdio. The line as a whole is
additionally scrubbed through the store redactor at export (`cmd_export`),
because event payloads, findings, and escalations reach the store raw even
though traces do not.

## 3. Task leases

`tasks.lease_owner` + `tasks.lease_expires_at` implement the execution lease. Claim is **one statement, no lock
file**:

```sql
UPDATE tasks SET lease_owner = ?, lease_expires_at = ?
 WHERE id = ? AND (lease_owner IS NULL OR lease_expires_at < now)
```

Zero rows changed ⇒ someone else holds it; the worker moves on. The holder heartbeats (pushes
`lease_expires_at` forward) for as long as it drives the task's container.

**Lease expiry means RESUMABLE, never failure.** When any worker next claims an expired lease, it appends
`LeaseExpired { previous_owner }` — `apply` leaves the state untouched — then re-claims and re-dispatches the step
appropriate to the unchanged state (a fresh container, a fresh token per 11A §5). Dead workers are not punished:
a crashed daemon, an OOM-killed worker, or a `docker rm -f` all converge on "someone claims the lease, records
`LeaseExpired`, and resumes the same step." `LeaseExpired` is idempotent under duplicate delivery via its
`dedup_key` (§6).

**Claim order is `priority DESC, id`** (`open_tasks`, the tick walk's entry list): the `tasks.priority` column
(default 0; auto follow-ups from outcome regressions carry 1, §2) allocates the claim walk — a priority-1 row is
claimed before the priority-0 backlog, and within equal priority the walk stays FIFO by id. The owner's
2026-12-10 "finish in-flight first" decision is untouched: ordering only allocates leftover claim-cap credit at
the claim boundary; in-flight rows keep their leases and finish their drives.

## 4. Interrupted ≠ failed

Three distinct codes with three distinct meanings; conflating them is the failure mode this whole document exists
to prevent:

- `RunStatus::Interrupted` / `AgentRunInterrupted` — the run died without judging anything (restart, kill, timeout).
  Not failure. State unchanged; the work is simply re-attempted under the same task budgets (`agent_invocations`
  still counts the attempt).
- `LeaseExpired` — nobody was even watching. Not failure. State unchanged; resumable (§3).
- `RunStatus::Failed` / `AgentRunFailed { kind }` — the run genuinely failed, and `FailureKind` decides what
  happens (v0/review §5 taxonomy): retry in place (`Agent`, `Infrastructure`), route back to a budget-counted fix
  implementation (`Ci`, `Test`), or escalate to the human (`ReviewerDisagreement`, `SecurityEscalation`,
  `HumanRejection`, `BudgetExhaustion`). Never "blindly implement again" for the escalation kinds.

`agent_runs` rows carry `attempt`; an interrupted attempt and a failed attempt are distinct rows with distinct
codes, so cost accounting, Laya export, and recovery all read the same distinction the state machine did.

## 5. Crash recovery walk-through

Scenario: daemon `docker rm -f`'d mid-implementation (the M2 exit criterion). The task container is a sibling on
the host daemon and keeps running briefly with nobody reading its pipe; its token and worktree survive.

1. **Restart.** `compose up` brings the daemon back; `factory-store` opens the same SQLite volume (WAL). Nothing is
   in memory; truth is `task_events`.
2. **Scan.** The orchestrator selects non-terminal tasks with `lease_owner IS NULL OR lease_expires_at < now`.
   The crashed task matches (its heartbeat stopped).
3. **Lease handoff.** The daemon claims it (single UPDATE, §3) and appends
   `LeaseExpired { previous_owner: "<old daemon id>" }` — state stays `Implementing`.
4. **Orphan accounting.** The `agent_runs` row for the old `run_id` has no terminal status. The daemon stops the
   orphan container (11A §3: one container per task at a time), and appends
   `AgentRunInterrupted { run_id: "<old>", reason: ProcessExit { code: None } }` — state stays `Implementing`,
   attempt N is recorded as interrupted, not failed (§4).
5. **Re-dispatch.** With `state == Implementing` and no open `AskPending`, the daemon launches attempt N+1: rebuild
   the `TaskSpec` from registry data, mint a fresh task token (old one dies with the container, 11A §5), start the
   container on the **existing worktree** — `WorktreeCreated` is already in the log, so creation is skipped (§7) —
   and append `ImplementationStarted { run_id: "<new>", }` after a successful launch. The implementer prompt
   carries the same approved `plan_version_id`/`plan_hash`; the agent's prior partial diff is simply there in the
   worktree for it to continue from.
6. **Downstream idempotence.** If the crash happened after the agent pushed but before `PrCreated` was recorded,
   the post-run PR step checks GitHub before creating (open PR for the task branch ⇒ record `PrCreated { pr_number,
   head_sha }` for the existing PR, never a second one). CI/review watches key off the recorded head SHA, so a
   restart mid-watch re-subscribes and replays check events, deduped by `dedup_key` (§6).

Invariant the exit test asserts: after restart, the task resumes at the right step, state matches replay, and
**no duplicate PR** exists. Every state change in this walk-through is two appends (`LeaseExpired`,
`AgentRunInterrupted`) that `apply` maps to identity — recovery is invisible in the state machine by construction.

## 6. Duplicate events

`dedup_key` carries the UNIQUE index, so duplicates die **at insert, not at handling time** (the `Recorded { seq,
task_id, dedup_key, ... }` row shape pins this). Webhook redeliveries, retried pollers, and replay after a
half-processed crash all produce the same deterministic `dedup_key` for the same external observation; the second
insert is ignored and the handler never runs twice. Consequence: side effects (§7) are dispatched only on the
insert that actually appended, and `apply` never sees the same transition twice. Event handling is therefore
idempotent without any handler keeping its own "seen" set. Factory-side
deterministic keys follow the same discipline: `outcome:{task_id}:{observed_sha}` (one observation per
observed SHA), `followup:{task_id}` (one follow-up proposal per regressed task), and the task-pinned
`takeover:{task_id}` / `resume:{task_id}` / `cancel:{task_id}` human verbs — a redelivered observation or a
double verb invocation records once.

The auto follow-up task's genesis event rides the deterministic key `followup:{source_task}:{observed_sha}`
(§2); the dedup that actually guards the side effect is the partial UNIQUE index on `tasks.origin_task_id` — a
replayed observation collides at insert and creates nothing.

## 7. Idempotent side effects

Side effects are dispatched after the transaction and are check-exists-before-create, so any replay lands on the
existing artifact:

- **Worktree/branch create** (`factory-git`): create-if-missing at `WorktreeCreated`'s step; a replayed step finds
  the worktree and records the event once (existing row suppresses the append).
- **Container start**: keyed by `(task_id, run_id)`; a crashed sibling is stopped before attempt N+1 starts, so
  two containers never share a worktree.
- **PR create** (`factory-github`): search for an open PR from the task branch first; found ⇒ adopt it (record
  `PrCreated` with its number/head SHA), absent ⇒ create then re-verify. The head SHA from GitHub's response is
  what gets recorded — never a locally guessed SHA.
- **Token mint**: per launch, revocable, file-mounted (11A §5) — minting twice is harmless; leaking once is not.
- **Auto follow-up task create** (outcome regressions, §2): `create_followup_task` is check-exists-before-create
  via the partial UNIQUE index on `tasks.origin_task_id` — a replayed observation (restart re-observation,
  collided dedup append) lands on the existing artifact; at most one follow-up per source, ever.

## 8. Cancellation

`CancelRequested` is legal from every non-terminal state and sets `Cancelled`; bookkeeping fields (`asked_from`,
`pre_escalation`, `pre_takeover`) are cleared. On cancel: the task's container is **deleted**, the **worktree is
kept** (the human may still want the diff), the token is revoked, and any open PR is left in place with a terminal
comment — deleting history is the human's call, never the daemon's. `Cancelled` is terminal: later external events
(a late webhook, an old CI callback) hit `TransitionError::Terminal`, are dropped by dedup/anomaly log, and change
nothing. In-flight agent runs are not recorded as `AgentRunFailed`; the cancel itself is the explanation.

## 9. `factory stop`, takeover, and resume

- **`factory stop` (graceful):** stop dispatching new work; let running runs finish up to a drain timeout; release
  leases; **park every non-terminal task in its current state**. Parking records no failure event — parked tasks
  resume from exactly their parked state when the daemon starts.
- **`factory stop --force`:** kill task containers immediately; each in-flight run records
  `AgentRunInterrupted { run_id, reason: Signaled { signal } }` — state unchanged (§4) — then leases are released
  and tasks parked. Graceful and forced differ only in how the runs end; **both park, never fail**. The kill switch
  (v0 §11) halts all agents and parks all tasks; it never loses state because state is the event log.
- **Human takeover:** `factory takeover` appends `HumanTakeover` (from any state where a human can usefully
  intervene, §2 table); the orchestrator stops dispatching agents for that task and releases its lease. The human
  works in the worktree and pushes to the task branch — the pushed SHA arrives as `PrUpdated { head_sha }` like any
  other push, so verification treats human code identically (8A §1, §7). `factory answer`/`resume` hand back:
  `AgentResume` returns to `pre_takeover` and the orchestrator drives the new head through checks and review.
  Takeover is first-class, not a failure state: nothing about it lowers `review_round` or budgets.

## 10. Escalation summaries and the cleanup reserve

On `Escalated { reason }` (loop cap, budget cap, results gate, security finding, unresolved scope drift, reviewer disagreement, factory merge guard, infrastructure fault, closed-unmerged PR)
and on `BudgetExhausted { budget }`, the orchestrator MUST write an escalation summary as a store row (beside the
events) with exactly three sections — this is the human's decision packet:

1. **What is still failing** — the failing check/finding/trigger with its `head_sha`, file/line for findings, and
   the named exhausted `Budget` field for `BudgetExhausted`.
2. **What was tried** — derived from the event log: rounds per SHA (`ReviewStarted`/`FindingsConsolidated` pairs),
   fix batches, CI reruns, interrupted attempts with `InterruptReason`, prior escalations on the same task.
3. **A recommendation** — exactly one of: narrow scope (with the proposed reduced `scope_paths`), take over
   (`HumanTakeover`), abandon (`EscalationAbandon`), or confirm the merge
   (`factory merge-confirm <task>` / `PrMergedConfirmed`) — plus the reason enum that fired.

The summary is posted to the PR and printed by `factory status`; a task never silently stops and never loops
further while escalated.

**`CLEANUP_RESERVE_CENTS` rule** (`factory_core::budget`, currently `100` cents): a small operational budget always
reserved **on top of** the task budget. When `Usage::first_exhausted` fires — including on `dollars_cents` — the
orchestrator is spending from the reserve, and the reserve may be spent **only** to preserve state, redact traces
(11A §6), post the summary, clean up (container removal, token revocation), and record the escalation. Budget
exhaustion must never prevent reporting: exhaustion emits `BudgetExhausted { budget }` first, then spends the
reserve to park the task with a full decision packet. If even the reserve is gone, the events and projection are
already committed — the packet's section 1–2 content remains reconstructible from `task_events` alone.

**Caps disabled (2026-12-09, owner directive):** the dispatch gates no longer consult the caps — `budget_exhausted`
returns `None`, usage is recorded and reported as a metric only (agent_runs rows, `factory status` overhead lines,
laya export). The `Budget` numbers, `escalate_budget`, and this section's reserve rule stay wired and dormant as the
restore point; enforcement returns by re-enabling the gate. Why: task 23 — a cold-cache implementer run (14.97M
tokens) tripped the 10M Tier2 cap and parked a done task behind the review gate.

**Results-based spend gate (live enforcement, gap P1.2 close):** spend governance is no longer metric-only.
`factory_core::budget::large_spend_tokens(tier)` returns the tier's own token cap (5M/10M/20M — the disabled caps'
numbers, one source) as the LARGE-SPEND threshold, and `flow::spend_gate` fires when `usage().tokens >= threshold`
AND `store.latest_head(task_id)` is `None`: "result" = PR existence, deliberately not merge-ready (red-CI fix
batches are not merge-ready by definition and must not be parked). Planner tokens count — `planner_once` books
role "planner" into `agent_runs` (since 7b0fc69), so `usage` includes them and a planner-only over-threshold
spend trips the gate. The gate is wired at the implementer dispatch only (`run_implementer_attempt`, after the
dormant `budget_exhausted` call and before `start_run` — a refused dispatch leaves no run row); the reviewer
dispatch takes its head sha from `latest_head`, so PR existence is a precondition there and the gate is
structurally a no-op. Firing parks the task `Escalated { reason: ResultsGate }` (dedup key
`results_gate:{task}:{tail}` — tail-keyed like every park: post-resume re-escalation appends fresh, crashed-tick
re-runs collide) plus an escalations row (reason `results_gate`) whose packet states tokens spent, threshold, and
the missing result. `EscalationResume` restores the prior state; a re-gate after resume parks again — never a
silent spin (the budget-gate discipline). Resolutions: produce the result (open the PR, then resume),
`factory escalate abandon` (resubmit smaller), or `factory takeover`. **Not covered:** a single in-flight run
blowing past any threshold (task-23 shape — the gate is pre-dispatch; per-run loop caps and the attempt-streak
bound remain the instruments there); verification spend on an open PR passes at any spend (the PR is the result
the gate exists to require). Tokens dimension only — the other budget dimensions stay metric-only, and the
raw-cap machinery stays the dormant restore point.

Human-opened-PR adoption is the mechanical resolution for `pr_number=None` rows: the merge observation
**adopts** an open PR on the task branch — recording the drive's canonical `PrCreated` for a row with no
recorded head, a legal edge from both `Approved` and `Implementing` — so an opened PR *is* the recorded
result: the gate reads it on the next drive and the watch owns the row. Without it the gate is a one-way
ratchet (it fires exactly when no head is recorded, and only the blocked drive records heads) — observed
2026-12-17 on tasks 45/47, re-parked eight hours after resume with their PRs invisible to the store.

## 11. Housekeeping: the docker-hygiene sweep

The daemon owns the host's docker state as much as it owns the event log:
task containers are siblings it launches, and debris outlives the drive that
made it — a daemon killed mid-run leaves its task containers running (the
launch path's `docker rm -f` handles never ran), and every
`make runner`/`make image` rebuild strands the previous image dangling. A
throttled housekeeping pass — first at boot (boot is where the previous daemon
life's orphans concentrate), then at most hourly (`FACTORY_CLEANUP_SECS`,
default 3600) — sweeps mechanically. `factory cleanup [--build-cache]` runs
the same sweep on demand; the two surfaces can never drift, because both call
`factory-orchestrator::cleanup::sweep`.

The rules, in the order the sweep applies them:

- **Namespace.** Only `factory-task*` containers are the factory's to clean.
  The host runs other stacks; their containers and images are never touched.
- **Containers.** A non-running container in the namespace is debris — `--rm`
  reaps a finished run — and is removed. A RUNNING container is removed only
  on mechanical proof of orphanhood, read from the store: (a) its task row is
  terminal (`Merged`/`Cancelled`/`Rejected`) — the task is over, the container
  outlived it; or (b) the task is active but holds no live lease (§5
  liveness: an unreadable expiry is LIVE, never dead — the sweep takes the
  side that cannot destroy work). A container under a live lease, one whose
  name carries no task id, or one with no task row in this store is KEPT: the
  sweep's authority is this store, and it never cuts work it cannot trace.
  Egress rules need no cleanup — the next launch's firewall sync carries rules
  only for live containers (11A §2), so a removed container's rules retire on
  their own.
- **Images.** Dangling only (`docker image prune -f`): the untagged strays of
  rebuilds. Tagged images — the runner image, the daemon image, deploy `sha-*`
  tags — are referenced or deliberately retained (`.deploy-history` rollback
  re-pulls or fails loudly); their pruning stays a quarterly human judgment
  (`docs/ops-quarterly.md`), never automatic. `--build-cache` adds
  `docker builder prune -f`, the quarterly item, opt-in because it costs the
  next build its cache.
- **Volumes and networks.** Never touched: the `*-target` cargo volumes are
  cache the gates are designed around; `factory-task-net` carries the egress
  chain's reconciliation.

The sweep never fails a tick — a docker hiccup prints one line and the next
pass retries — and appends no events: it is host hygiene, like the trace
purge (11A §6); task truth is untouched. A quiet pass (nothing removed,
nothing reclaimed) prints nothing, the same discipline as the checkout sync.
