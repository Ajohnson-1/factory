<!-- factory task 46 · plan-hash 56d1a838d51f4d82ed0b49105e24bb13a2937054aca33a1188c5fbe021c13d13 · tier Tier3 -->

# Add an enforceable results-based spend gate for large-spend tasks

## Plan

# Close gap 2 (P1.2): enforceable results-based spend gate + planner-usage accounting corrected

## Context (what the code actually says)

Gap report P1.2 claims three things; two are stale, one is real:

- **"Planner tokens aren't counted at all (budget.rs:87)" — STALE.** Commit `7b0fc69` (2026-12-11, ancestor of HEAD) made `planner_once` book every planner run in `agent_runs` (role `"planner"`, `result.usage.tokens`/`tool_calls`, `next_attempt` run ids); `Store::usage()` (sqlite.rs:878, sums ALL `agent_runs` rows), `token_breakdown` (sqlite.rs:918), `overhead_stats` (planner classified verification, sqlite.rs:1250), and the laya export (`runs_for`, main.rs:1211) all include planner tokens. Store-level pins exist: `token_breakdown_separates_per_stage_usage` asserts `usage().tokens == 6800` including the planner's 1000 (sqlite.rs:3249) and the per-role split. The report cited the **stale doc comment** at budget.rs:87-89 ("Planner runs are still not counted in `usage` (they run CLI-side…)") — wrong on both counts (they ARE booked, and they run container-side via `planner_launch`). Remaining work: correct the comment and tie planner tokens to enforcement (a test below).
- **"Budget caps are disabled" — TRUE and stays so.** `budget_exhausted` (flow.rs:2149) returns `None` per the 2026-12-09 owner directive (task 23: a 14.97M-token run parked a DONE task behind the review gate). The directive is not relitigated: the raw-cap gate stays dormant as the restore point; this plan adds *different* enforcement beside it, per the talk's prescription ("require results for large spend rather than cap").
- **"No results gate at any spend level" — TRUE.** Nothing gates dispatch on whether spend produced anything. Operational evidence (Trilium): note `3NTnU0lhLqki` (task 41 — 135 implementer runs, 38 commits, **no PR, state `Implementing`, zero escalations**) and the host-memory durable defect "crash-loop with no automatic terminus" (`--home-factory-factory--`/raw_memories.md, `r0HC2DQnZ9jK`): disabled caps can't end a loop, and the infra-fault streak bound (fixed in `ee975757bb`, in HEAD) counts infra faults only. Task 41 is the acceptance scenario for this gate.

## Design

### 1. Planner usage (deliverable 1 = verify + correct + pin)

- Fix the stale budget.rs:87-89 comment: planner runs ARE counted since `7b0fc69` (`planner_once` books them; `usage`/`token_breakdown`/`overhead_stats`/laya include them). Keep the historical note that this was once a gap.
- No code change to counting — it exists and is store-level pinned. The new gate test below pins the part that matters now: **planner-role tokens count toward the spend gate** (a task whose only over-threshold spend is planner runs trips it).

### 2. Results-based spend gate (deliverable 2)

**Threshold** — `factory_core::budget::large_spend_tokens(tier) -> u64`: the tier's `tokens` cap from `default_budgets()` (5M/10M/20M). The tuned numbers stay the numbers; the *semantics* change from "stop" to "require a result". Documented as such in budget.rs.

**Predicate** — "result exists" = a PR was opened: `store.latest_head(task_id)?.is_some()` (the canonical PR-exists query, sqlite.rs:1916; `None` pre-PR). Deliberately NOT `merge_ready`: fix batches (red CI → Implementing) are by definition not merge-ready, and a merge_ready predicate would park the fix loop — the wrong target.

**Gate** — `flow::spend_gate(store, task_id, tier) -> Result<Option<&'static str>, FlowError>`, beside `budget_exhausted`:

```rust
let usage = store.usage(task_id)?;
if usage.tokens < large_spend_tokens(tier) { return Ok(None); }
if store.latest_head(task_id)?.is_some() { return Ok(None); } // result exists
Ok(Some("spend_without_results"))
```

**Wiring** — one site: `run_implementer_attempt` (flow.rs:2034), right after the dormant `budget_exhausted` call and **before `start_run`** (a refused dispatch leaves no run row), returning `AttemptOutcome::Escalated`. NOT wired at the reviewer-dispatch gate (review.rs:1104): review dispatch takes a head sha from `latest_head` — PR existence is a precondition, so the gate is structurally a no-op there; the comment at the implementer site states this. The pr-agent/checks paths are post-PR or non-token; untouched.

**Escalation** — new `EscalationReason::ResultsGate` variant (factory-core/event.rs) + `flow::escalate_results_gate(store, task_id, tier, planned_run_id)` mirroring `escalate_budget`'s discipline:
- `store.record(task_id, &TaskEvent::Escalated { reason: ResultsGate }, &format!("results_gate:{task_id}:{tail}"))` — tail-keyed dedup (the M5 task-10 lesson: post-resume re-escalation appends fresh; crashed-tick re-runs collide). No `budget_exhausted`/`AgentRunFailed` reuse — `Escalated{reason}` is legal from Approved/Implementing/ChecksAndReview in one arm (state.rs:266-277), records `pre_escalation`, and needs **no state-machine change**.
- `escalation_summary(EscalationReason::ResultsGate, &[spend fact], &events)` + `store.write_escalation(task_id, "results_gate", &summary)`. The spend fact: `tokens {used} ≥ {threshold} with no PR open — a result is required before further spend`. One new exhaustive-match arm in worker.rs:926 (the only match site; Discord park notifications are reason-agnostic — `NOTIFY_ESCALATED => state == Escalated`, bridge.rs:152 — and laya exports free-form reasons, so both flow automatically).
- Recommendation text (the arm): produce the missing result (open the PR) or `factory escalate abandon` (resubmit smaller); `factory escalate resume` without a result **re-parks** — same pinned discipline as `budget_re_escalation_after_resume_parks_instead_of_spinning` ("never a silent spin"); `factory takeover` is the human-drive path.

```mermaid
flowchart LR
    D[implementer dispatch] --> G{budget_exhausted}\n"dormant raw caps — unchanged"
    G -->|None| S{spend_gate}\n"tokens ≥ tier threshold?"
    S -->|below| L[launch]
    S -->|"at/over + PR open"| L
    S -->|"at/over + no PR"| E["Escalated{ResultsGate}\n+ results_gate packet"]
```

**What the gate catches / does not (honesty section, goes in the 12A §10 update):**
- Catches: task-41-shaped no-result loops (parked at the next dispatch once spend crosses the threshold instead of run 135), planner runaway, drift-replan churn without shipping.
- Does NOT catch: a single in-flight run blowing past any threshold (task-23 shape) — the gate is pre-dispatch; per-run loop caps/attempt-streak bounds remain the instruments there. And task-23's *done* task (PR open, CI green) passes the gate at any spend — by design: verification spend on a result is the prescription's point.
- Tokens dimension only; other budget dimensions stay metric-only (raw-cap machinery remains the restore point).

## Files to touch

| File | Change | Protected pattern |
|---|---|---|
| `crates/factory-core/src/budget.rs` | `large_spend_tokens(tier)` + test; fix stale planner comment (87-89); module-doc note: results gate is the live enforcement, caps stay disabled | `crates/factory-core/**` |
| `crates/factory-core/src/event.rs` | `EscalationReason::ResultsGate` variant + doc | `crates/factory-core/**` |
| `crates/factory-core/src/state.rs` | tests only (no production change needed) | `crates/factory-core/**` |
| `crates/factory-orchestrator/src/flow.rs` | `spend_gate`, `escalate_results_gate`, wiring in `run_implementer_attempt`, cross-ref in `budget_exhausted` doc, tests | `crates/factory-orchestrator/**` |
| `crates/factory-orchestrator/src/worker.rs` | one `escalation_summary` match arm | `crates/factory-orchestrator/**` |
| `docs/specs/12A-orchestration-recovery.md` | §10 paragraph: the gate, threshold source, predicate, escalation, coverage limits | `docs/specs/**` |

NOT touched: `config/repos.toml` (registry), factory-store (`latest_head` reused), review.rs, Discord/TUI/laya, Makefile (`make test` exists).

## Test strategy (failing-then-green, in-container `make test`)

Order: write tests first, run `make test`, **capture the failing output** (new code ⇒ the red is compile-level in Rust — that is the honest red; capture it verbatim), implement, re-run, capture green. Then `make clippy` + `make fmt` (the repo's required checks).

New tests:
1. `budget.rs`: `large_spend_tokens_matches_the_tier_token_caps` — equals 5M/10M/20M for Tier1/2/3 (pins the threshold source to the restore-point numbers).
2. `state.rs`: `results_gate_parks_from_every_dispatch_state_and_resumes` — `Escalated{ResultsGate}` legal from Approved/Implementing/ChecksAndReview → `Escalated` with `pre_escalation`; `EscalationResume` restores.
3. `flow.rs` `spend_gate_parks_large_spend_without_results` (uses `temp_store`/`to_implementing`/`clean` helpers, flow.rs:3119-3138): below threshold → `None`; ≥ threshold with no PR → `Some("spend_without_results")`; **planner-role run seeded at/over threshold → `Some`** (planner tokens count toward the gate — the accounting-to-enforcement tie); ≥ threshold + `PrCreated` recorded (sets `tasks.pr_number`, sqlite.rs:2157) → `None` (the task-23 done-task shape is never gated).
4. `flow.rs` `results_gate_escalation_parks_resumes_and_reparks` — mirrors `budget_re_escalation_after_resume_parks_instead_of_spinning`: gate fires → `escalate_results_gate` → project = `Escalated`, `Escalated{ResultsGate}` in the replay, escalation row reason `"results_gate"`, summary contains the tokens/threshold/no-result line; resume → prior state; re-gate → parks again (two fresh events, no swallowed collision).

Must stay green (contract pins): `budget_caps_disabled_usage_never_gates` (raw caps stay disabled — it tests `budget_exhausted` only, untouched), `token_breakdown_separates_per_stage_usage`, both budget re-escalation tests, `each_cap_is_detected_independently`.

## Assumptions (boring/safe picks)

- "Result" = PR existence (`latest_head`), not merge_ready — merge_ready would block legitimate red-CI fix batches.
- Threshold = the tier's existing token cap (data-tuned numbers, no invented knob); retuning with live data is a follow-up, not this slice.
- Raw caps stay disabled (2026-12-09 owner directive honored); "rather than raw caps" is the gate's philosophy, not a deletion order — `budget_exhausted` stays dormant and wired.
- Resume without a result re-parks (pinned budget-gate discipline); human resolutions are abandon/resubmit-smaller or takeover.
- Gate wired only at the implementer dispatch (reviewer dispatch has PR-existence by construction).
- Tokens-only dimension.
- The gap report itself is a point-in-time artifact and is not edited.

## Protected-path deltas (Tier 3)

Against the factory repo's own registry entry (config/repos.toml:127-150): `crates/factory-core/**` (budget.rs, event.rs, state.rs), `crates/factory-orchestrator/**` (flow.rs, worker.rs), `docs/specs/**` (12A §10). `config/repos.toml`, `Makefile`, and all other protected patterns are untouched.

## Verification evidence

1. Red `make test` output captured before implementation (new tests fail — compile-level, as stated).
2. Green `make test` (workspace), `make clippy`, `make fmt` in-container.
3. New test names listed above; existing budget/accounting tests unchanged and green.
4. Plan-level proof by test matrix: gate fires iff (tokens ≥ tier cap ∧ no PR); planner-role tokens included; PR-open tasks pass; escalation parks/resumes/re-parks with the packet.

## Scope

- `crates/factory-core/src/budget.rs`
- `crates/factory-core/src/event.rs`
- `crates/factory-core/src/state.rs`
- `crates/factory-orchestrator/src/flow.rs`
- `crates/factory-orchestrator/src/worker.rs`
- `docs/specs/12A-orchestration-recovery.md`

## Protected paths declared

- `crates/factory-core/**`
- `crates/factory-orchestrator/**`
- `docs/specs/**`

## Acceptance criteria

- `flow::spend_gate` returns Some("spend_without_results") iff `usage().tokens >= large_spend_tokens(tier)` and `store.latest_head(task_id)` is None; None below threshold or with a PR open — pinned by unit tests including a planner-role-token case
- `large_spend_tokens(tier)` equals the tier token caps (5M/10M/20M) for all three tiers (factory-core test)
- A gated implementer dispatch parks the task `Escalated` with an `Escalated { reason: ResultsGate }` event (tail-keyed dedup `results_gate:{task}:{tail}`) and an escalations row with reason "results_gate" whose summary states tokens spent, threshold, and the missing result; `EscalationResume` restores the prior state and a re-gate after resume parks again (no silent spin)
- Raw-cap gate stays dormant: `budget_exhausted` still returns None and `budget_caps_disabled_usage_never_gates` plus the existing budget re-escalation tests remain green unchanged
- Planner tokens count toward the gate (a task whose only at/over-threshold spend is role-"planner" agent_runs trips it), and the stale budget.rs comment claiming planner runs are uncounted is corrected
- docs/specs/12A §10 documents the gate: threshold source, PR-existence predicate, escalation shape, and what it does not cover (single-run blowouts, verification spend on an open PR)
- Red `make test` output (new tests failing) is captured before implementation; green `make test`, `make clippy`, and `make fmt` follow, all run in-container via the Makefile

## Scope extension (approved drift)

- `pr-assets/results-spend-gate/spend-gate.svg`

