<!-- factory task 53 · plan-hash f848a4f2321a31a64316f295fa1eb321008d735a5e61f5720766d38055adc53a · tier Tier2 -->

# Record the mission-shape decision: keep the current bounded shape

## Plan

# Mission shape — close gap 5 (design decision)

## Context

P2.5 of `research/software-factory-talk-gap-report-2026-12-14.md` (item 5, "Mission shape diverges by design") compares this factory's mission shape with Factory.com's talk (orchestrator agent + sequential fresh-context workers handing off partial product + parallel in-worker subagents + weeks-long runs). The report's own verdict is **"Different shape"**, and its text already concedes the orchestrator is deterministic "by design" and "arguably more reliable." This task: evaluate that divergence against current evidence and decide whether to close it. Read first, per the task.

## Current shape (grounded in code, not prose)

| Property | Where |
|---|---|
| Deterministic orchestrator; `apply` is pure, **agents never call it** | `factory_core::state::apply`, 12A §1; AGENTS.md iron rule 2 |
| One implementer per attempt; retries + fix batches are further implementer runs against the **same worktree** (durable-state handoff) | `drive_implementation` flow.rs:1305; fix-batch packet ~flow.rs:1378 "exactly ONE implementer run per round" |
| Bounded loops | `MAX_PLAN_CYCLES = 3` flow.rs:36; `MAX_REVIEW_ROUNDS = 3` `factory-core/src/state.rs:30` (8A §1) |
| Fresh context per run | ephemeral `--no-session` in a new container, `factory-agent/src/lib.rs:212` (`omp_argv`) |
| Concurrent independent reviewers | `review.rs:1140` — one `std::thread::spawn` per reviewer, frozen SHA |
| Weeks-resumable; interrupted ≠ failed | leases + parking, 12A §3/§9; `AgentRunInterrupted`/`LeaseExpired` are identity transitions |

## Evidence evaluation (per sub-gap)

**1. Orchestrator is deterministic Rust, not an agent.** Iron rule 2 pins this: "The orchestrator owns the workflow; agents never decide policy… new states/events go through the event enum, never side channels." The event-sourced state machine is the factory's strongest asset — 12A §5 crash recovery (M2 exit: `docker rm -f` mid-implementation resumes with **exactly one PR**), total `apply`, dedup-at-insert. An orchestrator *agent* would make state transitions non-deterministic and break "agents never call `apply`." The talk's agentic orchestrator is a different, weaker reliability trade. **Verdict: keep. Not a gap — a strength.**

**2. Single implementer; no chain of sequential workers.** The factory decomposes at the **task** level (one task = one PR = one human plan approval), not within a task. Within a task, the sequential-handoff mechanism *already exists*: fix batches and interrupted-run re-dispatch are successive fresh-context implementer runs handing off partial product via the git worktree + event log (12A §5 step 5: "the agent's prior partial diff is simply there in the worktree for it to continue from"). Evidence it works: M4 exit drove tasks 7/8/9 through live CI-fix loops, scope-drift replans (task 9 parked 4× on protected drift, each resumed after approval), and budget parks; M5 drove task 10 and merged. Task-41's 118-run spiral was a **bug** (worktree git corruption + an uncovered failure class), fixed by `infra_fail_streak` + making drive aborts visible — not a shape failure. Task-10's mid-implementation escalation was **cost** (local endpoint re-sends context), i.e. the economics gap P1.1/P1.2, not shape. **Verdict: keep. Decomposition stays at task level; the talk's per-step handoffs are for missions *without* per-step human approval, which this factory's governance (approve-per-plan, human-merge) deliberately has.**

**3. No factory-managed parallel subagents inside a worker.** `--no-extensions` is pinned (lib.rs:217). `plans/cybernetic-factory-management.md` §3 (A6) states the design intent: task-level S2/S3 (internal worker coordination) is **deliberately absent**, "coherent *until* agents run subagents… if implementer agents fan out, task-level budget/lease semantics must recurse too (per-run budgets inside one task)." Adding factory-managed subagents would require that recursion — a new, unbounded failure surface — with zero evidence any task needs it. The only in-worker parallelism present is reviewers, which is correct (independent verification, not production). **Verdict: keep off.**

**4. Runs bounded (≤3 plan cycles, ≤3 review rounds) vs weeks-long.** The caps are the anti-spiral feature; 8A §1 is explicit ("There is no fourth round"). Task-41 proved the real lesson — **every failure class in the implementer→PR chain must be bounded or escalating** — and that fix is already applied (`infra_fail_streak`, production-loop-shape test). The talk's "hours to weeks" duration is matched by the factory's *resumability* (leases, parking): runs are resumable across weeks, just bounded in loop count. **Verdict: keep. Raising a cap would be a config/economics decision (P1.2), not a shape change.**

## Recommendation

**Keep the current mission shape.** It is a deliberate, evidence-backed divergence from the talk's shape, and the divergence is a *category difference*: the talk describes autonomous weeks-long missions under light per-step supervision; this factory is a single-operator system with human plan-approval and human-merge on every task. Adopting the talk's shape would either violate iron rule 2 (agentic orchestrator) or add unbounded complexity (subagent budget/lease recursion, dynamic decomposition) with no evidence any handled task needs it. Every sub-gap resolves to "keep, by design." **Close gap 5 by recording this decision so it stops resurfacing as an open P2** — not by changing code.

## What would falsify it

Revisit the recommendation if **any** of these is observed with evidence:
1. **Single-implementer bottleneck:** a task fails or must be hand-split *purely* because one implementer run cannot complete the plan (not a bug, not budget, not context cost).
2. **Deterministic orchestration can't express needed decomposition:** tasks repeatedly require mid-run adaptive re-planning the fixed `TaskState` machine cannot represent, forcing an agentic orchestrator.
3. **Scope change to autonomous missions:** the owner directs the factory toward long runs *without* per-plan human approval — removing the governance anchor reopens the whole question.
4. **In-worker parallelism needed:** a task demonstrably requires parallel exploration inside one implementer stage, *and* the per-run budget/lease recursion is designed first.
5. **Caps too tight:** tasks legitimately need >3 plan cycles or >3 review rounds and are escalated where they would have succeeded. (Note: raising a cap is a config decision, not a shape change — it does not by itself falsify the shape.)

## Prototype decision

**No prototype slice is justified.** The design decision is "keep the shape," which has no code surface. A prototype would be warranted **only** if falsification trigger (1) or (2) is observed with evidence, and even then only after designing the budget/lease/state implications (trigger 4's recursion) — a shape change here is not a small slice. Contrived alternatives (a test pinning `MAX_*` constants, or asserting `--no-session` appears in argv) are tautological and rejected.

## Concrete change (docs-only)

1. **New decision record `docs/mission-shape-decision.md`** (non-protected — `docs/specs/**` and `RewritePlan.md` are protected and would force Tier 3; a direct `docs/*.md` file is not). Content: context; the current-shape table above; the per-sub-gap evidence evaluation with citations; the recommendation; the falsification list; the prototype decision; references. Header dated 2026-12-15.
2. **Annotate `research/software-factory-talk-gap-report-2026-12-14.md`** — a dated one-line resolution on P2.5 / gap item 5 marking it "resolved by design decision 2026-12-15: deliberate divergence, shape kept" with a pointer to `docs/mission-shape-decision.md`. Additive annotation, not a rewrite of the report body.

**References the decision record must cite:** AGENTS.md iron rule 2; `docs/specs/12A-orchestration-recovery.md`; `docs/specs/8A-verification-contracts.md`; `crates/factory-orchestrator/src/flow.rs:36` (`MAX_PLAN_CYCLES`); `crates/factory-core/src/state.rs:30` (`MAX_REVIEW_ROUNDS`); `crates/factory-agent/src/lib.rs:212` (`--no-session`); `crates/factory-orchestrator/src/review.rs:1140` (concurrent reviewers); `docs/m4-exit-runs.md`; `docs/m5-exit-runs.md`; Trilium note `3NTnU0lhLqki` (task-41); `plans/cybernetic-factory-management.md` §3 (A6).

## Test strategy

Docs-only change — no code, no behavior change, so no unit tests. Verification: confirm both files exist, every citation in the decision record resolves to a real path/line, the recommendation and falsification list are present and specific, and the gap-report annotation points at the decision record. `git diff` must show exactly the two doc files.

## Assumptions

- **Placement:** non-protected `docs/` (not `RewritePlan.md` §1 — a closed historical rewrite record — nor `docs/specs/`, protected). Keeps the change light for a no-behavior-change decision; the owner can elevate it to a protected spec later if desired.
- **Tier:** marked **tier2** for design-level scrutiny. The change is docs-only (no behavior change, no protected path touched), but it is an architectural design decision closing a P2 gap, so it warrants more than mechanical review; per "when unsure, pick the higher tier."
- **No ask needed:** the recommendation is settleable from the repo + evidence; placement/tier are boring-option calls recorded here, not human decisions.

## Scope

- `docs/mission-shape-decision.md`
- `research/software-factory-talk-gap-report-2026-12-14.md`

## Protected paths declared

- none

## Acceptance criteria

- docs/mission-shape-decision.md exists and contains: context, a per-sub-gap evidence evaluation with citations, an explicit recommendation to KEEP the current mission shape, and a concrete falsification list
- the decision record cites the evidence base: AGENTS.md iron rule 2, docs/specs/12A, docs/specs/8A, flow.rs:36 (MAX_PLAN_CYCLES=3), factory-core/src/state.rs:30 (MAX_REVIEW_ROUNDS=3), factory-agent/src/lib.rs:212 (--no-session), review.rs:1140 (concurrent reviewers), docs/m4-exit-runs.md, docs/m5-exit-runs.md, Trilium task-41 note, plans/cybernetic-factory-management.md A6
- the decision record states why no prototype slice is justified and names the trigger that would justify one
- research/software-factory-talk-gap-report-2026-12-14.md carries a dated resolution annotation on P2.5 / gap item 5 pointing to docs/mission-shape-decision.md
- docs-only: the diff touches exactly the two doc files; no code, spec, or behavior change

