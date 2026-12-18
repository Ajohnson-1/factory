<!-- factory task 55 · plan-hash ed5021e5bd925748ce81eede4ec4ed3b4204dc8c2803b4ed3d75753b135dca43 -->

# Implementation evidence

## Evidence

GREEN (this run, /work at f0fc753, tree clean): `cargo fmt --all --check` -> exit 0. `cargo test --workspace` -> exit 0, per-crate results summed 598 passed; 0 failed (factory-core 53, factory-agent 47+..., factory-orchestrator 109, factory-store 67, factory-cli bin tests, factory-verify 19, others; full-workspace awk total printed 'passed:598 failed:0'). All 12 new tests pass by name: criterion::tests::criterion_check_serde_roundtrip, criterion::tests::criterion_status_maps_exit_codes, parse_planner_carries_criterion_checks, parse_planner_without_criterion_checks_is_none, parse_planner_criterion_checks_malformed_fails, criterion_checks_record_latest_wins_and_filter, assemble_plan_md_criterion_checks_ride_inside_the_hash, criterion_checks_survive_delta_bodies, split_bound_checks_drops_unbound_and_malformed, criterion_evidence_block_renders_records_and_announces_blindness, reviewer_prompt_criterion_evidence_is_appended_and_empty_is_byte_identical, print_gate_renders_criterion_summary_when_rows_exist. `cargo clippy --workspace --all-targets -- -Dwarnings` -> exit 0. Backward-compat pins observed passing: reviewer_prompt with empty evidence asserted byte-equal to the pre-feature prompt (test quotes the exact expected bytes incl. constraint block); assemble_plan_md zero-checks body asserted byte-equal to itself and to the malformed-drops assembly; existing assembly tests pass with &[]. Zero-diff guarantee: `git diff --stat f5869e2 f0fc753 -- crates/factory-verify` -> empty output. RED (cited, committed record docs/factory/task-55/evidence.md, from the tests-first run of the same task): 'cargo test --workspace' => exit 101 with compile errors E0422/E0425 (cannot find CriterionCheck/criterion_status/CriterionResult/record_criterion_check/criterion_results/parse_criterion_checks/split_bound_checks/criterion_evidence_block), E0609 (no field criterion_checks on PlannerVerdict), E0061 (assemble_plan_md 5-vs-6 args, reviewer_prompt 6-vs-7) across factory-core/store/agent/orchestrator/cli. Mutation check (this run): criterion_status mutated to always return "pass" -> `cargo test -p factory-core criterion_status` => criterion_status_maps_exit_codes FAILED (assertion left==right at criterion.rs:50), 0 passed/1 failed; `git checkout --` revert -> tree clean, test ok 1 passed. Plan-body audit: committed docs/factory/task-55/plan.md body diffed against the approved plan body — only delta is the factory record-doc wrapper (title H1 + '## Plan') and the approved scope-extension section; insertion point confirmed in flow.rs step 5.7 (immediately after the 5.6 pre-push secret gate, before step 6 push_branch, head=head_before_push). Would NOT catch: no docker in this environment, so the DockerSandbox execution path of run_criterion_checks was never exercised end-to-end (unit coverage carries the pure split — binding validation, status mapping, rendering, store upsert — the same integration line run_checks draws today per the plan); no live planner LLM output was tested against the new verdict field (parse covered by captured fixtures); reviewer-prompt rendering was verified against a hand-built body, not a real dispatched review round.

## Risk

Feature is dormant unless a planner declares criterion_checks: repos with zero declared checks see byte-identical plan bodies/prompts, zero store rows, zero status lines (all pinned by tests; per-repo kill switch). Worst case if shipped: (1) a planner-declared command misbehaves in the check sandbox — bounded by timeout -k 60s CHECK_TIMEOUT_SECS (30 min), runs post-gates/pre-push, no credential, registry-only egress, and failing checks change no state (no escalation, no push refusal, no fix-batch feeding); (2) a store error inside run_criterion_checks propagates as a drive abort BEFORE push (bounded infra-fault retry surface), never after push; (3) crates/factory-verify has zero diff, so no existing SHA-bound gate (merge_ready/readiness/ready) can regress by construction; (4) additive DDL only (CREATE TABLE IF NOT EXISTS), no migration, no event-enum change — 12A recovery unaffected.

## How to revert

git revert f0fc7535174fc9874719bd4e3683947eb73d550a on factory/task-55 (the single task commit; parent f5869e2 is the pre-feature state) — or reset the branch to f5869e2. No feature flag exists; the planner-declaration gate is the kill switch (a planner declaring no criterion_checks yields zero behavior change). The criterion_checks table is additive with no data dependency to unwind.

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

