<!-- factory task 46 · plan-hash 56d1a838d51f4d82ed0b49105e24bb13a2937054aca33a1188c5fbe021c13d13 -->

# Implementation evidence

## Evidence

(1) RED reproduced in-place: removed production fn budget::large_spend_tokens keeping its test → `cargo test -p factory-core` → EXIT=101, 'error[E0425]: cannot find function `large_spend_tokens` in this scope' ×3 (budget.rs:195-197) + unused-import warning; restored via git checkout, worktree verified clean. Original red-before-implementation capture on the branch: docs/factory/task-46/evidence.md records EXIT=101 E0004 (worker.rs:926 non-exhaustive ResultsGate) + E0425. (2) GREEN `cargo test --workspace` → EXIT=0: 586 passed / 0 failed / 23 test binaries; new tests observed ok: budget::tests::large_spend_tokens_matches_the_tier_token_caps, state::tests::results_gate_parks_from_every_dispatch_state_and_resumes, flow::tests::spend_gate_parks_large_spend_without_results, flow::tests::results_gate_escalation_parks_resumes_and_reparks; contract pins observed ok: budget_caps_disabled_usage_never_gates, sqlite::tests::token_breakdown_separates_per_stage_usage, flow::tests::budget_re_escalation_after_resume_parks_instead_of_spinning, any_state_budget_re_escalation_after_resume_appends_fresh, budget::tests::each_cap_is_detected_independently. (3) `cargo clippy --workspace --all-targets -- -Dwarnings` → EXIT=0, zero warnings/errors (factory-core + dependents re-checked after the red-repro mtime change; the 4 non-listed crates have no factory deps, cache valid). (4) `cargo fmt --all -- --check` → EXIT=0, no diff. (5) pr-assets/results-spend-gate/spend-gate.svg parses as well-formed XML (python3 xml.dom.minidom). Would NOT catch: live-daemon behavior against the production event pipeline (unit tests use temp SQLite stores, not real dispatches); container-vs-host toolchain differences (no docker here to compare images); end-to-end Discord/laya rendering of the new reason (those paths are reason-agnostic by construction but were not exercised).

## Risk

If merged: the gate parks a task Escalated{ResultsGate} at its next implementer dispatch once cumulative tokens cross the tier cap (5M/10M/20M) with no PR open. Worst case: a legitimate task that burns 5M+ tokens before opening its first PR is parked until a human opens the PR and resumes, or abandons/takes over — the plan accepts this; retuning with live data is a named follow-up. A single in-flight run blowing past a threshold stays uncovered (pre-dispatch gate, by design — per-run loop caps/attempt-streak bounds remain the instruments). Raw-cap gate untouched (still dormant, budget_exhausted returns None). No state-machine change (existing Escalated park arm); Discord/laya/TUI handle the new reason via reason-agnostic paths. Verification spend on an open PR passes at any spend, so no regression to done tasks (task-23 shape).

## How to revert

git revert 799487f — the single commit on factory/task-46 containing the entire change (code, tests, docs, SVG); or delete the branch before any PR is opened. No config flip or feature flag exists — the commit is the only switch.

## Visual evidence

```mermaid
flowchart LR
    D[implementer dispatch] --> G{budget_exhausted}
    G -->|None - dormant raw caps| S{spend_gate}
    S -->|below tier threshold| L[launch]
    S -->|at/over + PR open| L
    S -->|at/over + no PR| E[Escalated ResultsGate + results_gate packet, key results_gate:task:tail]
    E -->|resume without a result| E
    E -->|PR opened then resume| L
```

