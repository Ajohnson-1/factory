<!-- factory task 46 · plan-hash 9eac3dd2725449fda268207efd149f6c4fd61da73fa8c6d9374baab45c67d7a1 -->

# Implementation evidence

## Evidence

RED (before implementation): cargo test --workspace -> EXIT=101 with 'error[E0004]: non-exhaustive patterns: EscalationReason::ResultsGate not covered' at worker.rs:926; cargo test -p factory-core --no-run -> EXIT=101 with 'error[E0425]: cannot find function large_spend_tokens' in the budget.rs test. GREEN (after): cargo test --workspace -> EXIT=0, '586 tests passed total' across 23 test binaries, 0 failed; new tests observed ok: budget::tests::large_spend_tokens_matches_the_tier_token_caps, state::tests::results_gate_parks_from_every_dispatch_state_and_resumes, flow::tests::spend_gate_parks_large_spend_without_results, flow::tests::results_gate_escalation_parks_resumes_and_reparks; contract pins observed ok: budget_caps_disabled_usage_never_gates, token_breakdown_separates_per_stage_usage, budget_re_escalation_after_resume_parks_instead_of_spinning, any_state_budget_re_escalation_after_resume_appends_fresh, each_cap_is_detected_independently. cargo clippy --workspace --all-targets -- -Dwarnings -> EXIT=0 ('Finished dev profile'). cargo fmt --all --check -> clean. Post-blocker re-verify: git diff --stat unchanged (392 insertions/7 deletions, 6 files), the 4 new tests re-run ok. What the checks would NOT catch: live daemon dispatch (run_implementer_attempt is exercised only by unit tests, never through a real drive), the Discord/laya surfaces (reason-agnostic by construction, not runtime-verified here), and the commit/push/PR step itself. COMMIT BLOCKER (all observed in-container): git add -A -> 'error: insufficient permission for adding an object to repository database /home/factory/factory/.git/objects'; eval commit bridge -> 'git apply write blob: Could not create named temp file in /home/factory/factory/.git/worktrees/task-46/../../objects'; touch into .git/objects, .git/refs/heads/factory, .git/logs/refs/heads/factory -> 'Permission denied'. Facts: stat shows objects/refs/logs dirs '1000:996 drwxr-xr-x'; /proc/self/uid_map '0 100000 65536'; /proc/self/status CapBnd/CapEff = 0000000000000000; worktree gitdir + /work are '0:0' (writable, proven). Preservation proof: git archive feaa3bc | tar -x -C /tmp/pristine && git apply /tmp/task-46-tracked.patch -> diff -r against /work shows only the untracked new SVG; Trilium handoff note 2PXuLlsiF8Pz created under handoffs/ with the verified patch, SVG source, intended commit message 'factory(task-46): impl - enforceable results-based spend gate for large-spend tasks', and recovery steps.

## Risk

Nothing is committed, so nothing can ship from this run as-is. If the work is later committed/merged as built: the gate parks a task at its next implementer dispatch once cumulative tokens cross the tier cap (5M/10M/20M) with no PR open - the cap-derived thresholds may park legitimate long-running tasks before they open a PR (the plan accepts this; retuning with live data is a named follow-up); a single in-flight run blowing past a threshold remains uncovered by design (pre-dispatch gate); no feature flag exists - the commit itself is the only switch. Raw-cap gate behavior is unchanged (still dormant), so no regression risk to existing dispatch paths beyond the new gate firing.

## How to revert

No commit exists on factory/task-46 - revert = discard the worktree changes (git restore the 6 modified files and delete pr-assets/results-spend-gate/, or delete the branch factory/task-46). If a human commits per the Trilium handoff (2PXuLlsiF8Pz) and later needs to undo: git revert that commit, or delete factory/task-46 before any PR is opened. No config flip or feature flag applies.

## Visual evidence

```mermaid
flowchart LR
    D[implementer dispatch] --> G{budget_exhausted\ndormant raw caps}
    G -->|None| S{spend_gate}
    S -->|below tier threshold| L[launch]
    S -->|at/over + PR open| L
    S -->|at/over + no PR| E[Escalated ResultsGate\nresults_gate packet\nkey results_gate:task:tail]
    E -->|resume without a result| E
    E -->|PR opened, then resume| L
```

