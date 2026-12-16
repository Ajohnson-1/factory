<!-- factory task 46 · plan-hash 56d1a838d51f4d82ed0b49105e24bb13a2937054aca33a1188c5fbe021c13d13 -->

# Implementation evidence

## Evidence

RED (this session): removed production fn budget::large_spend_tokens keeping its test → `cargo test -p factory-core` EXIT=101, 3x error[E0425] cannot find function `large_spend_tokens` (budget.rs:195-197) + unused-import warning; restored via git checkout, tree clean (original red also recorded in the Trilium handoff: E0004 worker.rs:926 + E0425). GREEN (dedicated CARGO_TARGET_DIR=/tmp/task46-target, cargo 1.100.0): `cargo fmt --all -- --check` exit 0; `cargo clippy --workspace --all-targets -- -Dwarnings` exit 0 (1m23s); `cargo test --workspace` x3 → exit 0 x3, 586 passed / 0 failed / 23 test binaries; new tests observed ok by name (large_spend_tokens_matches_the_tier_token_caps, results_gate_parks_from_every_dispatch_state_and_resumes, spend_gate_parks_large_spend_without_results incl. planner-role-token and PR-open-pass cases, results_gate_escalation_parks_resumes_and_reparks incl. tail-keyed dedup, packet facts, resume, re-park); contract pins observed ok by name and untouched by the diff (budget_caps_disabled_usage_never_gates, budget_re_escalation_after_resume_parks_instead_of_spinning, each_cap_is_detected_independently, token_breakdown_separates_per_stage_usage). Flake attribution: shared /tmp/omp-target workspace runs intermittently aborted the factory-cli harness (exit 2, mid-run, 2 of 4 runs); base feaa3bc on dedicated /tmp/base-target ran 8/8 green and HEAD ran 3/3 green on its dedicated target → shared-target cross-contamination (documented task-44 hazard: same /work path-string across task containers), not this change. Tree audit: diff -rq base..HEAD differs in exactly the plan's files; pr-assets/results-spend-gate/spend-gate.svg is well-formed XML; HEAD c3d35c8 == factory/task-46 tip, git status clean. Would NOT catch: unit tests pin the gate predicate/packet/state transitions against SEEDED usage, not live daemon dispatch (no dockerd/GitHub in this container); real token accounting from live agent runs is not verified end-to-end.

## Risk

Worst case if merged: a legitimate task that burns 5M+/10M/20M tokens (tier cap) before opening its first PR is parked Escalated{ResultsGate} at its next implementer dispatch until a human opens the PR and resumes, or abandons/takes over — accepted by the plan, retuning with live data is a named follow-up. A single in-flight run blowing past a threshold stays ungated (pre-dispatch gate by design; per-run loop caps/attempt-streak bounds remain the instruments). Raw-cap machinery untouched (still dormant, budget_exhausted returns None); Discord/TUI/laya handle the new reason via reason-agnostic paths; no state-machine change.

## How to revert

git revert 799487f — the single commit on factory/task-46 containing the entire change (code, tests, docs, SVG); or delete the branch before a PR is opened. No config flip or feature flag exists — the commit is the only switch. (Not creatable from this container — read-only git object store — factory/host-side can.)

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

