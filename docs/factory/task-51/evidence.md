<!-- factory task 51 · plan-hash 076407fec40bf908fde9c567148a2cb6e5f1eb9a5f349f8f664f192f76a400d5 -->

# Implementation evidence

## Evidence

cargo fmt --all -- --check -> clean; cargo clippy --workspace --all-targets -- -D warnings -> 0 warnings; cargo test --workspace --all-targets -> 'TOTAL passed=588 failed=0' (factory-store 68 incl. new followup_task_is_one_per_source_at_priority_one + open_tasks_orders_followups_before_the_backlog + extended open_migrates_the_m2_task_shape; factory-orchestrator 106 incl. outcome_regression_creates_one_prioritized_followup, outcome_followup_survives_restart_without_duplication, outcome_second_distinct_sha_appends_event_no_second_task, tick_walk_claims_the_followup_before_the_backlog, extended outcome_window_expiry opt-out test; claim_cap_finishes_in_flight_rows_before_starting_new_ones passes unmodified; factory-cli cmd_status_prints_the_effective_spec_line updated). Commit attempts: eval commit.draft()->take('**') (688 lines selected) -> commit failed 'git apply write blob: Could not create named temp file in /home/factory/factory/.git/worktrees/task-51/../../objects'; 'git commit --allow-empty' -> 'error: insufficient permission for adding an object to repository database /home/factory/factory/.git/objects'; touch probes on .git/objects, objects/info, refs/heads/factory -> Permission denied; chown -> EPERM; cat /proc/self/uid_map -> '0 100000 65536' vs repo files owned uid 1000; docker/sudo absent, no uid-1000 account. git status shows exactly the 5 intended paths uncommitted; no partial git state (probe artifacts removed). Would-not-catch: live GitHub probe behavior (seam-tested only; detector unchanged), real-registry daemon end-to-end, host-side harvest of the dirty worktree.

## Risk

Nothing is committed, so shipping risk today is zero-code: worst case the pipeline proceeds on the stale base ref and the PR/embed step fails visibly (no silent content). If the work is later committed and misbehaves: auto follow-up tasks could spend planner budget on regressions the detector misclassifies (bounded — one task per regressed source, human plan-approval gate before any container, outcome_watch_days=0 opts a repo out entirely); priority ordering shifts only claim-boundary credit allocation, in-flight leases/completion are pinned untouched by the unmodified claim-cap test.

## How to revert

No commit exists to revert — discard the dirty worktree (git -C /home/factory/factory-worktrees/factory/task-51 checkout -- . && clean untracked pr-assets/) or drop branch factory/task-51 once committed. If committed and later found bad: git revert the factory(task-51) commit (factory owns branch lifecycle); per-repo behavior is also gated by the existing outcome_watch_days=0 registry knob.

## Visual evidence

```mermaid
flowchart TD; S["Merged task S"] -->|"daily within outcome_watch_days"| P["outcome probe"]
P -->|"Some sha + summary"| E["append OutcomeRegression event + packet — unchanged (dedup outcome:S:sha)"]
P -->|"Some sha + summary — every observation"| F["create_followup_task S→F: Received, priority 1, origin_task_id=S, seed event followup:S:sha, FOLLOWUP-CREATED log"]
F -->|"second call for same origin (any dedup key)"| G["UNIQUE index collision ⇒ Ok(None), nothing written — one follow-up per source"]
F --> W["tick walk: ORDER BY priority DESC, id — F claims before older priority-0 rows"]
W --> PL["daemon planner"] --> AP["AwaitingPlanApproval + NOTIFY_PLAN — human gate"]
AP -->|approve| IM["Implement → PR → merge"]
IM -.->|"F's own merge re-observed on S — guard blocks a 2nd task"| P
```

