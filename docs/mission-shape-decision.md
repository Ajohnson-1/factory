# Mission-shape decision: keep the current bounded shape

**Date:** 2026-12-15 · **Decision:** factory task 53 (implemented 2026-12-16) · **Tier:** 2 (design-level)
**Status:** decided — KEEP the current mission shape. No code change.
**Closes:** `research/software-factory-talk-gap-report-2026-12-14.md` P2.5 / gap item 5, "Mission shape diverges by design".

## Context

The gap report compares this factory with Tereza Tížková's (Factory.com) talk
*What It Actually Takes to Build a Software Factory* (AI Engineer World's
Fair 2026). The talk's mission shape is: an orchestrator **agent**, sequential
fresh-context main workers handing off partial product, parallel subagents
inside a worker, independent validators, and runs lasting hours to weeks.
This factory's shape differs on all four axes: the orchestrator is
deterministic Rust, there is one implementer stage per task, factory-managed
subagents inside a worker are pinned off, and loops are hard-capped — while
runs are *resumable* across arbitrary wall time via leases and parking.

The report's own verdict on the row is "**Different shape**", and its text
already concedes the deterministic orchestrator is "arguably more reliable".
This record evaluates that divergence against the current evidence and
decides whether to close it. The decision is recorded here so the divergence
stops resurfacing as an open P2 — it is a deliberate, evidence-backed
category difference, not an unnoticed gap.

The governance anchor matters for every sub-decision below: this factory is a
single-operator system with human plan-approval and human merge on every task
(8A §3, `README.md`). The talk describes autonomous weeks-long missions under
light per-step supervision. Mechanisms imported from the talk's shape must be
re-evaluated against *that* governance model, not this one.

## Current shape (grounded in code, not prose)

| Property | Where |
|---|---|
| Deterministic orchestrator; `apply` is pure, **agents never call it** | `factory_core::state::apply` (`crates/factory-core/src/state.rs`), 12A §1 ("Agents never call it; deterministic code owns every transition"); AGENTS.md iron rule 2 (`AGENTS.md:12-14`) |
| One implementer per attempt; retries + fix batches are further implementer runs against the **same worktree** (durable-state handoff) | `drive_implementation` (`crates/factory-orchestrator/src/flow.rs:1305`); fix-batch packet (`flow.rs:1378`: "Exactly ONE implementer run per round"); `ImplementationStarted` records a new attempt in `Implementing` without re-approval (12A §2) |
| Bounded loops | `MAX_PLAN_CYCLES = 3` (`crates/factory-orchestrator/src/flow.rs:36`); `MAX_REVIEW_ROUNDS = 3` (`crates/factory-core/src/state.rs:30`, 8A §1: "There is no fourth round") |
| Fresh context per run | ephemeral `--no-session` in a new container (`crates/factory-agent/src/lib.rs:212`, `omp_argv` at `lib.rs:206`) |
| Concurrent independent reviewers | `crates/factory-orchestrator/src/review.rs:1140` — one `std::thread::spawn` per reviewer, frozen SHA (8A §1) |
| Weeks-resumable; interrupted ≠ failed | leases + parking, 12A §3 ("Lease expiry means RESUMABLE, never failure") / §9 ("both park, never fail"); `AgentRunInterrupted` / `LeaseExpired` are identity transitions — "recovery is invisible in the state machine by construction" (12A §5) |

## Evidence evaluation (per sub-gap)

### 1. Orchestrator is deterministic Rust, not an agent — KEEP

Iron rule 2 pins this: "The orchestrator owns the workflow; agents never
decide policy. State transitions are exactly `factory_core::state::apply`;
new states/events go through the event enum, never side channels"
(`AGENTS.md:12-14`). The event-sourced state machine is the factory's
strongest asset: 12A §5 crash recovery (M2 exit criterion — daemon
`docker rm -f`'d mid-implementation resumes with **exactly one PR**,
`docs/specs/12A-orchestration-recovery.md:143,167-168`), the total `apply`
function, and dedup-at-insert (12A §6). An orchestrator *agent* would make
state transitions non-deterministic and break "agents never call `apply`"
(12A §1). The talk's agentic orchestrator is a different, weaker reliability
trade. **Verdict: keep. Not a gap — a strength.**

### 2. Single implementer; no chain of sequential workers — KEEP

The factory decomposes at the **task** level (one task = one PR = one human
plan approval), not within a task. Within a task, the sequential-handoff
mechanism *already exists*: fix batches and interrupted-run re-dispatch are
successive fresh-context implementer runs handing off partial product via the
git worktree + event log — 12A §5 step 5: "the agent's prior partial diff is
simply there in the worktree for it to continue from"
(`12A-orchestration-recovery.md:156-161`).

Evidence it works at the only scale this factory has run:

- **M4 exit** (`docs/m4-exit-runs.md`): tasks 7/8 driven through live CI-fix
  loops (task 7: red floorplan gate → out-of-scope fix commit →
  `scope_drift_detected` → plan v2 → human re-approval → green → reviewer);
  task 9 "parked four times on undeclared protected touches (no PR existed,
  `pulls/25` → 404), PR created only after the Tier 3 authorizations", plus a
  live `budget_exhausted` park (event 146); task 8 → PR #23 through a second
  CI fix loop.
- **M5 exit** (`docs/m5-exit-runs.md`): task 10 (factory self-task) merged as
  `2819b0c` after one mid-implementation escalation that was **cost, not
  shape**: the Tier-1 token budget fired on a docs run at 1,187,716 tokens
  because "the local model re-sends a large context every turn"
  (`docs/m5-exit-runs.md:53-62`; the transport-economics comment at
  `crates/factory-core/src/budget.rs:75-90`). That is the economics gap
  (report P1.1/P1.2), not a mission-shape failure.
- **Task-41** (Trilium note `3NTnU0lhLqki`, notes/factory): the 118-run /
  38-commit spiral was a **bug** — worktree git corruption (broken
  `commondir`, stray `.git` world) plus `infra_fail_streak` counting each
  drive's own `ImplementationStarted` as a streak reset, so
  `INFRA_FAULT_BOUND` (5) never fired (`crates/factory-orchestrator/src/worker.rs:676`).
  Fixed by making the start event neutral and drive aborts visible
  (`ee97575` "fix(orchestrator): infra-fault bound fires through
  drive-start events", with a production-loop-shape test parking at the
  bound) — not by changing the shape. Closed: PR #43 merged.

No handled task failed or required hand-splitting because one implementer
stage could not complete the plan. **Verdict: keep. Decomposition stays at
task level; the talk's per-step handoffs are for missions *without* per-step
human approval, which this factory's governance (approve-per-plan,
human-merge) deliberately has.**

### 3. No factory-managed parallel subagents inside a worker — KEEP OFF

`--no-extensions` is pinned in the run argv (`crates/factory-agent/src/lib.rs:219`,
alongside `--no-skills --no-lsp --no-context-files`, `lib.rs:217-221`).
`plans/cybernetic-factory-management.md` §3 (A6) states the design intent
verbatim: the task recursion level "has S1 (implementer) but no S2/S3 —
deliberately; an agent has no internal coordination of subunits. That's
coherent *until* agents run subagents (task/eval tooling); if implementer
agents fan out, task-level budget/lease semantics must recurse too (per-run
budgets inside one task)" (`plans/cybernetic-factory-management.md:140-145`;
action A6, §9: "Recursion check if agents fan out → task-level budget/lease
semantics").

Adding factory-managed subagents would require that recursion — a new,
unbounded failure surface (per-run budgets inside one task, nested leases,
nested dedup keys) — with zero evidence any handled task needs it. The only
in-worker parallelism present is reviewers (`review.rs:1140`), which is
correct: independent verification, not production (VSM S1 discipline,
§3: "don't let verification machinery be counted as production").
**Verdict: keep off.**

### 4. Runs bounded (≤3 plan cycles, ≤3 review rounds) vs weeks-long — KEEP

The caps are the anti-spiral feature. 8A §1 is explicit: "Hard cap:
`factory_core::state::MAX_REVIEW_ROUNDS = 3` ... There is no fourth round"
(`docs/specs/8A-verification-contracts.md` §1 item 7); `MAX_PLAN_CYCLES = 3`
(`flow.rs:36`) with the 4th cycle asking a human, not the model. Task-41
proved the real lesson — **every failure class in the implementer→PR chain
must be bounded or escalating** — and that fix is already applied
(`infra_fail_streak`, `worker.rs:676`; production-loop-shape test). The
talk's "hours to weeks" duration is matched by the factory's *resumability*
(leases, parking — 12A §3/§9): runs are resumable across weeks, just bounded
in loop count. **Verdict: keep. Raising a cap would be a config/economics
decision (report P1.2), not a shape change.**

## Recommendation

**Keep the current mission shape.** It is a deliberate, evidence-backed
divergence from the talk's shape, and the divergence is a *category
difference*: the talk describes autonomous weeks-long missions under light
per-step supervision; this factory is a single-operator system with human
plan-approval and human merge on every task. Adopting the talk's shape would
either violate iron rule 2 (agentic orchestrator) or add unbounded
complexity (subagent budget/lease recursion, dynamic decomposition) with no
evidence any handled task needs it. Every sub-gap resolves to "keep, by
design."

**Close gap 5 by recording this decision** so it stops resurfacing as an open
P2 — not by changing code.

## What would falsify this

Revisit the recommendation if **any** of these is observed with evidence:

1. **Single-implementer bottleneck:** a task fails or must be hand-split
   *purely* because one implementer run cannot complete the plan (not a bug,
   not budget, not context cost).
2. **Deterministic orchestration can't express needed decomposition:** tasks
   repeatedly require mid-run adaptive re-planning the fixed `TaskState`
   machine cannot represent, forcing an agentic orchestrator.
3. **Scope change to autonomous missions:** the owner directs the factory
   toward long runs *without* per-plan human approval — removing the
   governance anchor reopens the whole question.
4. **In-worker parallelism needed:** a task demonstrably requires parallel
   exploration inside one implementer stage, *and* the per-run
   budget/lease recursion is designed first (A6,
   `plans/cybernetic-factory-management.md:140-145`).
5. **Caps too tight:** tasks legitimately need >3 plan cycles or >3 review
   rounds and are escalated where they would have succeeded. (Raising a cap
   is a config decision, not a shape change — it does not by itself falsify
   the shape.)

## Prototype decision

**No prototype slice is justified.** The design decision is "keep the shape,"
which has no code surface. A prototype would be warranted **only** if
falsification trigger (1) or (2) is observed with evidence, and even then
only after designing the budget/lease/state implications (trigger 4's
recursion) — a shape change here is not a small slice. Contrived
alternatives (a test pinning the `MAX_*` constants, or asserting
`--no-session` appears in argv) are tautological and rejected; note that a
constant-pinning test already exists (`flow.rs:3089`,
`assert_eq!(MAX_PLAN_CYCLES, 3)`).

## Placement & tier

- **Placement:** non-protected `docs/` — not `RewritePlan.md` §1 (a closed
  historical rewrite record), not `docs/specs/` (protected, would force
  Tier 3). A direct `docs/*.md` file is not protected. The owner can elevate
  this record to a protected spec later if desired.
- **Tier:** 2 — docs-only (no behavior change, no protected path touched),
  but an architectural design decision closing a P2 gap, so it warrants
  design-level review ("when unsure, pick the higher tier").

## References

- `AGENTS.md:12-14` — iron rule 2 (orchestrator owns the workflow; agents
  never decide policy).
- `docs/specs/12A-orchestration-recovery.md` — §1 (event log; "Agents never
  call it"), §2 (`ImplementationStarted` attempt semantics), §3 (leases:
  resumable, never failure), §4 (interrupted ≠ failed), §5 (crash recovery,
  M2 exit: exactly one PR; partial diff handoff), §6 (dedup-at-insert), §9
  (stop/takeover/resume: park, never fail).
- `docs/specs/8A-verification-contracts.md` — §1 (frozen-SHA rounds;
  concurrent reviewers; `MAX_REVIEW_ROUNDS = 3`; "There is no fourth
  round"); §3 (merge readiness; human merge).
- `crates/factory-orchestrator/src/flow.rs:36` — `MAX_PLAN_CYCLES = 3`;
  `flow.rs:1305` — `drive_implementation`; `flow.rs:1372-1379` — fix-batch
  packet, "Exactly ONE implementer run per round"; `flow.rs:3089` —
  `MAX_PLAN_CYCLES` pinned by test.
- `crates/factory-core/src/state.rs:30` — `MAX_REVIEW_ROUNDS = 3`.
- `crates/factory-agent/src/lib.rs:206-225` — `omp_argv`: `--no-session`
  (`:212`), `--no-extensions` (`:219`), `--no-skills`/`--no-lsp`/
  `--no-context-files` (`:217-221`).
- `crates/factory-orchestrator/src/review.rs:1140` — one
  `std::thread::spawn` per reviewer (concurrent, independent).
- `crates/factory-orchestrator/src/worker.rs:676` — `infra_fail_streak`
  (task-41 fix; commit `ee97575`).
- `crates/factory-core/src/budget.rs:75-90` — local-endpoint context
  re-send economics (task-10 escalation was cost, not shape).
- `docs/m4-exit-runs.md` — tasks 7/8/9: CI-fix loops, four protected-drift
  parks on task 9, live budget park.
- `docs/m5-exit-runs.md` — task 10: budget escalation from context re-send;
  merged `2819b0c`.
- Trilium note `3NTnU0lhLqki` (notes/factory) — task-41: 118-run spiral,
  root cause, fix, closure (PR #43 merged).
- `plans/cybernetic-factory-management.md` §3 (lines 140-145) and §9 (A6) —
  task-level S2/S3 deliberately absent; budget/lease recursion required
  before agents fan out.
- `research/software-factory-talk-gap-report-2026-12-14.md` — P2.5 (the gap
  this record closes; annotated with the resolution).