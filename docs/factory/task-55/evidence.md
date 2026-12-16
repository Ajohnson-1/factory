<!-- factory task 55 · plan-hash f18ca0666f0c4d73afd2e6ffe7072fd2ddd257d017c1a225c5acd60eba23eccf -->

# Implementation evidence

## Evidence

RED (tests-first, before implementation): 'cargo test --workspace' => exit 101; per-target: factory-core lib test 5 errors (E0422/E0425 'cannot find struct CriterionCheck', 'cannot find function criterion_status'), factory-store lib test 15 (E0422 CriterionResult, E0599 record_criterion_check/criterion_results), factory-agent lib test 3 (E0609 'no field criterion_checks on type PlannerVerdict'), factory-orchestrator lib test 32 (E0061 'this function takes 5 arguments but 6 were supplied' x7 for assemble_plan_md, x2 for reviewer_prompt 6-vs-7; E0425 parse_criterion_checks/split_bound_checks/criterion_evidence_block not found; E0422 CriterionCheck/CriterionResult), factory-cli bin test 4. GREEN (after implementation): 'cargo test --workspace --all-targets' => exit 0, 12 suites, TOTAL passed=598 failed=0, incl. all 11 new tests ok: criterion_check_serde_roundtrip, criterion_status_maps_exit_codes, parse_planner_carries_criterion_checks, parse_planner_without_criterion_checks_is_none, parse_planner_criterion_checks_malformed_fails, criterion_checks_record_latest_wins_and_filter, assemble_plan_md_criterion_checks_ride_inside_the_hash, criterion_checks_survive_delta_bodies, split_bound_checks_drops_unbound_and_malformed, criterion_evidence_block_renders_records_and_announces_blindness, reviewer_prompt_criterion_evidence_is_appended_and_empty_is_byte_identical, print_gate_renders_criterion_summary_when_rows_exist (12 listed; split_bound covered inside flow suite run). 'cargo clippy --workspace --all-targets -- -Dwarnings' => exit 0 ('Finished dev profile'). 'cargo fmt --all -- --check' => clean. 'git diff --stat crates/factory-verify' => empty (no-weakening guarantee). 'python3 xml.dom.minidom.parse pr-assets/criterion-evidence/criterion-evidence.svg' => well-formed. Note: make test/clippy/fmt shell into docker (no docker CLI in this session container); the exact in-container commands the make targets run were executed directly (cargo 1.100.0). Would NOT catch: the docker execution path of run_criterion_checks (no docker in unit tests — the same line run_checks draws today; the pure binding-split/rendering/status mapping carries unit coverage, real sandbox execution first runs on a task whose planner declares checks), the daemon-side push/PR flow, and interaction with the is_factory self-modification gate under a real drive.

## Risk

Feature is dormant unless a planner declares checks: repos with zero declared criterion_checks see byte-identical plan bodies/prompts, zero store rows, and zero status lines (all pinned by tests). Worst case if shipped: (1) a planner-declared command misbehaves in the check sandbox — bounded by timeout -k 60s CHECK_TIMEOUT_SECS (30 min), runs post-gates/pre-push, and failing checks change no state (no escalation, no push refusal, no fix-batch feeding); (2) run_criterion_checks propagates only store/out errors — a store failure aborts the drive pre-push on the bounded infra-fault retry surface, never after push; (3) merge_ready/factory-verify untouched (zero diff), so no existing SHA-bound gate can regress; (4) additive DDL only (CREATE TABLE IF NOT EXISTS), no migration path, stale rows inert.

## How to revert

git revert the task commit on factory/task-55 (the factory(commit_all) commit 'factory(task-55): impl — Bind plan criteria to orchestrator-executed evidence checks'); no feature flag exists — the feature is planner-declaration-gated instead (a planner declaring no criterion_checks yields zero behavior change, which is also the per-repo kill switch). The criterion_checks table is additive; no data dependency to unwind.

## Visual evidence

```mermaid
flowchart TD
    P["planner verdict<br/>criterion_checks: [{criterion, command}]"] --> A["assemble_plan_md<br/>## Criterion checks section<br/>rides inside the hash-bound body"]
    A --> H["human approves plan hash<br/>approval covers the exact commands"]
    H --> D["drive_implementation"]
    D --> C["implementer + check-fixer loop<br/>(registered checks, unchanged)"]
    C --> CG["commit_all — head pinned"]
    CG --> G{"drift / protected /<br/>secret gates"}
    G -->|pass| R["run_criterion_checks<br/>check sandbox per bound check<br/>head = head_before_push"]
    R --> S[("criterion_checks table<br/>task × head × criterion<br/>pass/fail/error + exit + tail")]
    R --> PUSH["push → PR (unchanged)"]
    S --> RV["reviewer prompt<br/>evidence for the frozen SHA"]
    S --> ST["factory status (print_gate)"]
    S -.->|"this slice: record only"| MR["merge_ready — UNCHANGED"]
```

